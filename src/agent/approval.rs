//! Decides whether a tool call needs the user's approval.
//!
//! [`decide`] runs no tool and changes nothing. It does read symlinks, so its
//! answer holds only for the file system as it was at the time of the call.

use std::collections::HashSet;
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use serde_json::Value;

use super::{summarize_args, DELEGATE_TOOL};
use crate::config::ConfirmationMode;
use crate::provider::string_arg;
use crate::tools::{resolve_path, ToolContext, ToolRegistry};

const MAX_SYMLINKS: usize = 40;

/// The user's answer to a permission prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalReply {
    AllowOnce,
    AllowForSession,
    Deny,
}

/// What "allow for this session" covers. Rules match exactly, never by prefix.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum AllowRule {
    /// This exact command string.
    Command(String),
    /// This tool, on any path inside this workspace.
    WorkspaceWrites { tool: String, workspace: PathBuf },
    /// This tool, on this exact resolved path.
    OutsidePath { tool: String, path: PathBuf },
    /// Every call to this tool.
    Network { tool: String },
}

/// One session's allow rules. Clones share the same set.
#[derive(Debug, Clone, Default)]
pub struct AllowRules(Arc<Mutex<HashSet<AllowRule>>>);

impl AllowRules {
    pub fn allow(&self, rule: AllowRule) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(rule);
    }

    pub fn allows(&self, rule: &AllowRule) -> bool {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(rule)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalRequest {
    /// Text for the prompt: the tool, the reason, what a session rule would
    /// cover, and last (because it can be long) the command, path, or arguments.
    pub description: String,
    /// The rule to add if the user allows this for the session.
    pub rule: AllowRule,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Approval {
    Allow,
    Ask(ApprovalRequest),
}

#[derive(Debug, PartialEq, Eq)]
enum Action {
    /// Reads inside the workspace, and calls that can't do anything.
    Harmless,
    WriteInside(PathBuf),
    Outside(PathBuf),
    Shell(String),
    Network,
}

/// Classifies a call by what the tool will really do, so this has to read path
/// arguments the same way the built-in tools do. A call missing a required
/// argument is harmless because the tool only returns an error.
fn classify(name: &str, arguments: &Value, workspace: &Path) -> Action {
    let path = match name {
        DELEGATE_TOOL => return Action::Harmless,
        "run_command" => {
            return match string_arg(arguments, "command") {
                Ok(command) => Action::Shell(command),
                Err(_) => Action::Harmless,
            }
        }
        "read_file" | "list_files" | "write_file" | "edit_file" => {
            match string_arg(arguments, "path") {
                Ok(path) => path,
                Err(_) => return Action::Harmless,
            }
        }
        "search_files" => string_arg(arguments, "path").unwrap_or_default(),
        _ => return Action::Network,
    };

    let target = resolve_path(&ToolContext::new(workspace), &path);
    let Some(real) = follow_symlinks(&target) else {
        return Action::Outside(target);
    };
    let inside = follow_symlinks(workspace)
        .is_some_and(|workspace| workspace.is_absolute() && real.starts_with(workspace));
    if !inside {
        Action::Outside(real)
    } else if matches!(name, "write_file" | "edit_file") {
        Action::WriteInside(real)
    } else {
        Action::Harmless
    }
}

/// Resolves every symlink in `path`, including dangling ones, and keeps the
/// components that don't exist yet. `canonicalize` fails on both of those, yet
/// writing to a dangling link creates its target. Returns `None` for a link loop.
fn follow_symlinks(path: &Path) -> Option<PathBuf> {
    fn push_reversed(pending: &mut Vec<OsString>, path: &Path) {
        pending.extend(
            path.components()
                .rev()
                .map(|c| c.as_os_str().to_os_string()),
        );
    }

    let mut pending = Vec::new();
    push_reversed(&mut pending, path);
    let mut resolved = PathBuf::new();
    let mut links = 0;
    while let Some(part) = pending.pop() {
        match Path::new(&part).components().next() {
            Some(Component::ParentDir) => {
                resolved.pop();
            }
            Some(Component::Normal(_)) => {
                let next = resolved.join(&part);
                match std::fs::read_link(&next) {
                    Ok(target) => {
                        links += 1;
                        if links > MAX_SYMLINKS {
                            return None;
                        }
                        // An absolute target replaces `resolved` when its root is pushed.
                        push_reversed(&mut pending, &target);
                    }
                    Err(_) => resolved = next,
                }
            }
            Some(Component::CurDir) | None => {}
            Some(Component::RootDir) | Some(Component::Prefix(_)) => resolved.push(&part),
        }
    }
    Some(resolved)
}

/// Applies the mode and the session's rules to one tool call.
pub fn decide(
    mode: ConfirmationMode,
    rules: &AllowRules,
    registry: &ToolRegistry,
    name: &str,
    arguments: &Value,
    workspace: &Path,
) -> Approval {
    // The registry answers an unknown name with an error, so there is nothing to approve.
    if mode == ConfirmationMode::AutoAll || !registry.contains(name) {
        return Approval::Allow;
    }

    let tool = name.to_string();
    let (rule, reason, scope, subject) = match classify(name, arguments, workspace) {
        Action::Harmless => return Approval::Allow,
        Action::WriteInside(_) if mode == ConfirmationMode::AutoSafe => return Approval::Allow,
        Action::WriteInside(path) => (
            AllowRule::WorkspaceWrites {
                tool,
                workspace: workspace.to_path_buf(),
            },
            "manual mode asks before every write",
            format!("`{name}` anywhere in the workspace"),
            printable_path(&path),
        ),
        Action::Outside(path) => (
            AllowRule::OutsidePath {
                tool,
                path: path.clone(),
            },
            "this path is outside the workspace",
            format!("`{name}` on exactly this path"),
            printable_path(&path),
        ),
        Action::Shell(command) => (
            AllowRule::Command(command.clone()),
            "shell commands need approval",
            "exactly this command".to_string(),
            printable(&command),
        ),
        Action::Network => (
            AllowRule::Network { tool },
            "external tools count as network access",
            format!("every `{name}` call"),
            printable(&summarize_args(arguments)),
        ),
    };
    if rules.allows(&rule) {
        return Approval::Allow;
    }
    Approval::Ask(ApprovalRequest {
        description: format!(
            "Codey wants to run `{name}`.\nWhy ask: {reason}\nSession rule: {scope}\n\n{subject}"
        ),
        rule,
    })
}

/// Escapes characters a terminal would hide or reorder, so that what the user
/// reads is what runs. Line breaks are kept.
fn printable(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\n' | '\'' | '"' | '\\' => out.push(c),
            _ => out.extend(c.escape_debug()),
        }
    }
    out
}

fn printable_path(path: &Path) -> String {
    printable(&path.display().to_string()).replace('\n', "\\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{builtin_registry, Tool};
    use serde_json::json;
    use ConfirmationMode::{AutoAll, AutoSafe, Manual};

    struct RemoteTool;

    #[async_trait::async_trait]
    impl Tool for RemoteTool {
        fn name(&self) -> &str {
            "mcp_remote"
        }
        fn description(&self) -> &str {
            ""
        }
        fn parameters(&self) -> Value {
            json!({})
        }
        async fn execute(&self, _: &Value, _: &ToolContext) -> Result<String, String> {
            Ok(String::new())
        }
    }

    /// A temporary directory holding `ws/` (the workspace) and `other/`.
    struct Fixture {
        root: PathBuf,
        registry: ToolRegistry,
        rules: AllowRules,
    }

    impl Fixture {
        fn new() -> Self {
            let root =
                std::env::temp_dir().join(format!("codey-approval-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(root.join("ws/src")).unwrap();
            std::fs::create_dir_all(root.join("other")).unwrap();
            std::fs::write(root.join("other/file"), "x").unwrap();
            let mut registry = builtin_registry();
            registry.register(Box::new(RemoteTool));
            Self {
                root: root.canonicalize().unwrap(),
                registry,
                rules: AllowRules::default(),
            }
        }

        fn decide(&self, mode: ConfirmationMode, name: &str, args: Value) -> Approval {
            let ws = self.root.join("ws");
            decide(mode, &self.rules, &self.registry, name, &args, &ws)
        }

        fn asks(&self, mode: ConfirmationMode, name: &str, args: Value) -> bool {
            self.decide(mode, name, args) != Approval::Allow
        }

        fn request(&self, name: &str, args: Value) -> ApprovalRequest {
            match self.decide(Manual, name, args) {
                Approval::Ask(request) => request,
                Approval::Allow => panic!("expected a prompt for {name}"),
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.root).ok();
        }
    }

    #[test]
    fn each_mode_asks_for_the_right_kinds_of_call() {
        let f = Fixture::new();
        let outside = f.root.join("other/file");
        let outside = outside.to_str().unwrap();
        // (tool, arguments, manual asks, auto-safe asks)
        let cases = [
            ("read_file", json!({"path": "src/a"}), false, false),
            ("list_files", json!({"path": "."}), false, false),
            ("search_files", json!({"pattern": "x"}), false, false),
            (
                "search_files",
                json!({"pattern": "x", "path": ""}),
                false,
                false,
            ),
            (
                "write_file",
                json!({"path": "src/a", "content": ""}),
                true,
                false,
            ),
            (
                "write_file",
                json!({"path": "new/dir/a", "content": ""}),
                true,
                false,
            ),
            ("edit_file", json!({"path": "src/a"}), true, false),
            ("read_file", json!({"path": outside}), true, true),
            ("list_files", json!({"path": ".."}), true, true),
            (
                "search_files",
                json!({"pattern": "x", "path": "/"}),
                true,
                true,
            ),
            (
                "write_file",
                json!({"path": outside, "content": ""}),
                true,
                true,
            ),
            ("edit_file", json!({"path": outside}), true, true),
            ("run_command", json!({"command": "ls"}), true, true),
            (
                "run_command",
                json!({"command": "ls && rm -rf x"}),
                true,
                true,
            ),
            ("mcp_remote", json!({}), true, true),
            ("no_such_tool", json!({"path": outside}), false, false),
            (
                DELEGATE_TOOL,
                json!({"agent": "coder", "task": "x"}),
                false,
                false,
            ),
        ];
        for (name, args, manual, auto_safe) in cases {
            assert_eq!(
                f.asks(Manual, name, args.clone()),
                manual,
                "manual {name} {args}"
            );
            assert_eq!(
                f.asks(AutoSafe, name, args.clone()),
                auto_safe,
                "auto-safe {name} {args}"
            );
            assert!(
                !f.asks(AutoAll, name, args.clone()),
                "auto-all {name} {args}"
            );
        }
    }

    /// A new built-in tool must be added to `classify`, or it counts as network.
    #[test]
    fn every_builtin_tool_is_classified() {
        for name in builtin_registry().names() {
            let args = json!({"path": "a", "command": "ls", "pattern": "x"});
            let action = classify(&name, &args, Path::new("/ws"));
            assert_ne!(action, Action::Network, "{name}");
        }
    }

    #[test]
    fn dot_dot_paths_are_judged_by_where_they_end_up() {
        let f = Fixture::new();
        for (path, asks) in [
            ("src/../src/new", false),
            ("missing/../new", false),
            ("../ws/src/new", false),
            ("../ws2/new", true),
            ("../other/new", true),
            ("src/../../other/file", true),
            ("missing/../../other/new", true),
        ] {
            let args = json!({"path": path, "content": ""});
            assert_eq!(f.asks(AutoSafe, "write_file", args), asks, "{path}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_judged_by_their_target() {
        use std::os::unix::fs::symlink;
        let f = Fixture::new();
        let ws = f.root.join("ws");
        symlink(f.root.join("other"), ws.join("link")).unwrap();
        symlink("link", ws.join("link2")).unwrap();
        symlink("../other/not-there-yet", ws.join("dangling")).unwrap();
        symlink("src", ws.join("inner")).unwrap();
        symlink("loop", ws.join("loop")).unwrap();
        for (path, asks) in [
            ("link/file", true),
            ("link/newfile", true),
            ("link/new/dir/file", true),
            ("link2/newfile", true),
            ("dangling", true),
            ("loop", true),
            ("inner/newfile", false),
        ] {
            let args = json!({"path": path, "content": ""});
            assert_eq!(f.asks(AutoSafe, "write_file", args), asks, "{path}");
        }

        let newfile = f.root.join("other/newfile");
        let request = f.request("write_file", json!({"path": "link/newfile"}));
        assert!(request.description.contains(newfile.to_str().unwrap()));
        assert!(request.description.contains("outside the workspace"));
    }

    #[cfg(unix)]
    #[test]
    fn a_workspace_reached_through_a_symlink_still_contains_its_files() {
        let f = Fixture::new();
        let alias = f.root.join("alias");
        std::os::unix::fs::symlink(f.root.join("ws"), &alias).unwrap();
        let args = json!({"path": "src/new"});
        let decision = decide(AutoSafe, &f.rules, &f.registry, "write_file", &args, &alias);
        assert_eq!(decision, Approval::Allow);
    }

    #[test]
    fn command_rules_match_only_the_exact_command() {
        let f = Fixture::new();
        f.rules.allow(
            f.request("run_command", json!({"command": "cargo test"}))
                .rule,
        );
        assert!(!f.asks(Manual, "run_command", json!({"command": "cargo test"})));
        for other in [
            "cargo test && rm -rf x",
            "cargo test ",
            "cargo",
            "cargo  test",
        ] {
            assert!(
                f.asks(Manual, "run_command", json!({"command": other})),
                "{other}"
            );
        }
    }

    #[test]
    fn write_rules_cover_one_tool_inside_the_workspace() {
        let f = Fixture::new();
        f.rules
            .allow(f.request("write_file", json!({"path": "a"})).rule);
        assert!(!f.asks(Manual, "write_file", json!({"path": "src/b"})));
        assert!(f.asks(Manual, "edit_file", json!({"path": "a"})));
        assert!(f.asks(Manual, "write_file", json!({"path": "../other/file"})));
    }

    #[test]
    fn outside_rules_cover_one_tool_on_one_path() {
        let f = Fixture::new();
        f.rules
            .allow(f.request("list_files", json!({"path": "../other"})).rule);
        // Another spelling of the same path is still the same path.
        assert!(!f.asks(Manual, "list_files", json!({"path": "src/../../other"})));
        assert!(f.asks(Manual, "list_files", json!({"path": ".."})));
        assert!(f.asks(Manual, "read_file", json!({"path": "../other/file"})));
        assert!(f.asks(
            Manual,
            "search_files",
            json!({"pattern": "x", "path": "../other"})
        ));
    }

    #[test]
    fn network_rules_cover_one_tool() {
        let f = Fixture::new();
        f.rules.allow(f.request("mcp_remote", json!({"q": 1})).rule);
        assert!(!f.asks(Manual, "mcp_remote", json!({"q": 2})));
        assert!(f.asks(Manual, "run_command", json!({"command": "mcp_remote"})));
    }

    #[test]
    fn prompts_show_what_is_being_approved() {
        let f = Fixture::new();
        let command = format!("echo {}; rm -rf x", "long ".repeat(200));
        let request = f.request("run_command", json!({"command": command}));
        assert!(request.description.ends_with(&command));

        let request = f.request("write_file", json!({"path": "src/a"}));
        let path = f.root.join("ws/src/a");
        assert!(request.description.ends_with(path.to_str().unwrap()));

        let request = f.request("mcp_remote", json!({"q": "secret plans"}));
        assert!(request.description.contains("mcp_remote"));
        assert!(request.description.contains("secret plans"));
    }

    #[test]
    fn prompts_make_invisible_characters_visible() {
        let f = Fixture::new();
        let command = "echo 'hi'\nrm\r\u{202e}x";
        let request = f.request("run_command", json!({"command": command}));
        assert!(request.description.ends_with("echo 'hi'\nrm\\r\\u{202e}x"));
        assert_eq!(request.rule, AllowRule::Command(command.into()));
    }
}
