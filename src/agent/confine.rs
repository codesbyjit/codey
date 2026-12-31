//! Keeps a subagent that works in a copy of the workspace inside that copy.
//!
//! Tools accept absolute paths, `..`, and paths through links, any of which can lead to
//! the main workspace. [`Confine::arguments`] follows a path the way the file system
//! does. What leads to the main workspace is sent to the same place in the copy, and
//! writes that lead anywhere else are refused.

use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

use serde_json::Value;

use super::checkpoint::HISTORY_DIR;
use crate::tools::{resolve_path, ToolContext};

const MAX_LINKS: usize = 40;

#[derive(Debug, Clone)]
pub struct Confine {
    copy: PathBuf,
    main: PathBuf,
}

enum Place {
    /// A path relative to the copy, without links.
    Copy(PathBuf),
    Elsewhere,
}

impl Confine {
    pub fn new(copy: &Path, main: &Path) -> Self {
        let real = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        Self {
            copy: real(copy),
            main: real(main),
        }
    }

    /// The arguments with a path that is safe to use, or an error for the model. The
    /// path is relative to the copy and has no links in it, so the tool can't
    /// understand it in another way than this did.
    pub fn arguments(&self, tool: &str, arguments: &Value) -> Result<Value, String> {
        let writes = match tool {
            "write_file" | "edit_file" => true,
            "read_file" | "list_files" | "search_files" => false,
            _ => {
                return Err(format!(
                    "`{tool}` can't be used in a copy of the workspace."
                ))
            }
        };
        // Without a path the tool reports an error, or searches its own workspace.
        let Some(path) = arguments.get("path").and_then(Value::as_str) else {
            return Ok(arguments.clone());
        };
        let relative = match self.locate(path)? {
            Place::Copy(relative) => relative,
            Place::Elsewhere if writes => {
                return Err(format!(
                    "`{path}` is outside of your workspace, {}. You can change files only in \
                     there. Use a path relative to it. If the task needs a change elsewhere, \
                     say so in your final answer.",
                    self.copy.display()
                ))
            }
            Place::Elsewhere => return Ok(arguments.clone()),
        };
        let is_git = |c: Component| c.as_os_str().eq_ignore_ascii_case(".git");
        if writes && (relative.components().any(is_git) || relative.starts_with(HISTORY_DIR)) {
            return Err(format!(
                "`{path}` belongs to a repository. Don't change it."
            ));
        }
        let missing = |root: &Path| std::fs::symlink_metadata(root.join(&relative)).is_err();
        if tool != "write_file" && missing(&self.copy) && !missing(&self.main) {
            return Err(format!(
                "`{path}` isn't in your copy of the workspace, because git ignores it, or it \
                 is new, in a nested repository, or an empty directory. If the task needs it, say so in your final \
                 answer."
            ));
        }
        let mut arguments = arguments.clone();
        arguments["path"] = match relative.to_str() {
            Some("") => ".".into(),
            Some(relative) => relative.into(),
            None => return Err(format!("`{path}` leads to a name that isn't valid UTF-8.")),
        };
        Ok(arguments)
    }

    fn locate(&self, path: &str) -> Result<Place, String> {
        let mut target = resolve_path(&ToolContext::new(&self.copy), path);
        // A link in the copy can lead to the main workspace, so this can take a few turns.
        for _ in 0..MAX_LINKS {
            let Some(real) = follow_links(&target) else {
                break;
            };
            if let Ok(relative) = real.strip_prefix(&self.copy) {
                return Ok(Place::Copy(relative.to_path_buf()));
            }
            match real.strip_prefix(&self.main) {
                Ok(relative) if relative.starts_with(HISTORY_DIR) => {
                    return Err(format!(
                        "`{path}` leads out of your workspace, {}. Use a path relative to it, \
                         without `..`.",
                        self.copy.display()
                    ))
                }
                Ok(relative) => target = self.copy.join(relative),
                Err(_) => return Ok(Place::Elsewhere),
            }
        }
        Err(format!("`{path}` goes through too many symbolic links."))
    }

    /// Rewrites paths in the copy, which will be gone, as paths in the workspace.
    pub fn without_copy(&self, text: &str) -> String {
        let copy = self.copy.display().to_string();
        text.replace(&format!("{copy}/"), "").replace(&copy, ".")
    }
}

/// Resolves all links in an absolute path, also dangling ones, and keeps the parts that
/// don't exist. Returns `None` if there are too many links.
fn follow_links(path: &Path) -> Option<PathBuf> {
    fn push(pending: &mut Vec<OsString>, path: &Path) {
        let parts = path.components().rev();
        pending.extend(parts.map(|c| c.as_os_str().to_os_string()));
    }
    let mut pending = Vec::new();
    push(&mut pending, path);
    let mut real = PathBuf::new();
    let mut links = 0;
    while let Some(part) = pending.pop() {
        match Path::new(&part).components().next() {
            Some(Component::ParentDir) => {
                real.pop();
            }
            Some(Component::Normal(_)) => {
                real.push(&part);
                if let Ok(target) = std::fs::read_link(&real) {
                    links += 1;
                    if links > MAX_LINKS {
                        return None;
                    }
                    real.pop();
                    push(&mut pending, &target);
                }
            }
            // An absolute link starts again from the root.
            Some(Component::RootDir | Component::Prefix(_)) => real.push(&part),
            Some(Component::CurDir) | None => {}
        }
    }
    Some(real)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::tools::builtin_registry;
    use serde_json::json;
    use std::fs;
    use std::os::unix::fs::symlink;

    /// `ws` is the main workspace, with a copy where the real ones are.
    struct Fixture {
        root: PathBuf,
        confine: Confine,
    }

    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!("codey-confine-{}", uuid::Uuid::new_v4()));
            fs::create_dir_all(root.join("ws/src")).unwrap();
            let root = root.canonicalize().unwrap();
            let copy = root.join("ws/.codey/history/copies/1");
            fs::create_dir_all(copy.join("src")).unwrap();
            fs::create_dir_all(root.join("ws/.codey/history/copies/2")).unwrap();
            fs::create_dir_all(root.join("other")).unwrap();
            for dir in [root.join("ws"), copy.clone(), root.join("other")] {
                fs::write(dir.join("a.txt"), "old").unwrap();
            }
            let confine = Confine::new(&copy, &root.join("ws"));
            Self { root, confine }
        }

        fn copy(&self) -> &Path {
            &self.confine.copy
        }

        fn path(&self, tool: &str, path: &str) -> Result<String, String> {
            let arguments = json!({"path": path, "content": "new", "other": 1});
            self.confine.arguments(tool, &arguments).map(|new| {
                assert_eq!((&new["content"], &new["other"]), (&json!("new"), &json!(1)));
                new["path"].as_str().unwrap().to_string()
            })
        }

        /// Everything outside of the copy, with its content.
        fn outside(&self) -> Vec<(PathBuf, Vec<u8>)> {
            let entries = walkdir::WalkDir::new(&self.root).sort_by_file_name();
            entries
                .into_iter()
                .filter_entry(|e| e.path() != self.copy())
                .map(|e| e.unwrap().into_path())
                .map(|path| (path.clone(), fs::read(&path).unwrap_or_default()))
                .collect()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[tokio::test]
    async fn no_write_leaves_the_copy() {
        let f = Fixture::new();
        let ws = f.root.join("ws");
        let (ws, copy) = (ws.to_str().unwrap(), f.copy().to_str().unwrap());
        // Links as a checkout would make them, and some that lead to the main workspace.
        for (name, target) in [
            ("absolute", format!("{ws}/src")),
            ("up", "../../../../src".into()),
            ("root", ws.to_string()),
            ("file", format!("{ws}/a.txt")),
            ("dangling", format!("{ws}/src/none")),
            ("chain", "absolute/../a.txt".into()),
            ("sibling", "../2".into()),
            ("outside", f.root.join("other").display().to_string()),
            ("loop", "loop".into()),
            ("own", "src".into()),
        ] {
            symlink(target, f.copy().join(name)).unwrap();
        }
        // Where the path has to lead in the copy, or `None` if it must be refused.
        let cases = [
            ("new.txt".to_string(), Some("new.txt")),
            ("./src/../a.txt".into(), Some("a.txt")),
            ("deep/new/x".into(), Some("deep/new/x")),
            (format!("{copy}/a.txt"), Some("a.txt")),
            (format!("{ws}/a.txt"), Some("a.txt")),
            (format!("{ws}/src/../b/new"), Some("b/new")),
            (format!("{ws}//./src/x"), Some("src/x")),
            ("../../../../a.txt".into(), Some("a.txt")),
            ("missing/../../../../../src/x".into(), Some("src/x")),
            ("absolute/x".into(), Some("src/x")),
            ("up/x".into(), Some("src/x")),
            ("root/root/absolute/x".into(), Some("src/x")),
            ("root/.codey/history/copies/2/x".into(), None),
            ("file".into(), Some("a.txt")),
            ("dangling".into(), Some("src/none")),
            ("chain".into(), Some("a.txt")),
            ("own/x".into(), Some("src/x")),
            ("sibling/x".into(), None),
            ("../2/x".into(), None),
            ("../new".into(), None),
            ("loop".into(), None),
            ("outside/a.txt".into(), None),
            (f.root.join("other/a.txt").display().to_string(), None),
            ("../../../../../other/a.txt".into(), None),
            (format!("{ws}/.codey/history/turns/1.json"), None),
            (format!("{ws}/.git/config"), None),
            ("sub/.GIT/hooks/x".into(), None),
            (".codey/history/x".into(), None),
        ];
        let before = f.outside();
        let registry = builtin_registry();
        for (path, expected) in cases {
            for tool in ["write_file", "edit_file"] {
                let result = f.path(tool, &path);
                assert_eq!(result.as_deref().ok(), expected, "{path} {result:?}");
            }
            // The real tool agrees on where that is.
            let Some(expected) = expected else { continue };
            let arguments = json!({"path": path, "content": path});
            let arguments = f.confine.arguments("write_file", &arguments).unwrap();
            let context = ToolContext::new(f.copy());
            let result = registry.execute("write_file", &arguments, &context).await;
            result.unwrap();
            let written = fs::read_to_string(f.copy().join(expected)).unwrap();
            assert_eq!(written, path);
            assert_eq!(f.outside(), before, "{path}");
        }
    }

    #[test]
    fn reads_see_the_copy_and_say_what_it_lacks() {
        let f = Fixture::new();
        let ws = f.root.join("ws");
        fs::write(ws.join(".env"), "secret").unwrap();
        fs::write(f.copy().join("new"), "").unwrap();
        let at = |path: &str| ws.join(path).display().to_string();
        assert_eq!(f.path("read_file", &at("new")).unwrap(), "new");
        assert_eq!(f.path("list_files", &at("")).unwrap(), ".");
        assert_eq!(f.path("search_files", "").unwrap(), ".");
        for path in [".env".to_string(), at(".env")] {
            for tool in ["read_file", "edit_file"] {
                assert!(f.path(tool, &path).unwrap_err().contains("git ignores it"));
            }
            // This one becomes a conflict when the copy is merged.
            assert_eq!(f.path("write_file", &path).unwrap(), ".env");
        }
        // In neither: the tool says so.
        assert_eq!(f.path("read_file", "none").unwrap(), "none");
        // Elsewhere is up to the approval policy, as it is for every agent.
        let other = f.root.join("other/a.txt").display().to_string();
        assert_eq!(f.path("read_file", &other).unwrap(), other);

        let search = json!({"pattern": "x"});
        assert_eq!(
            f.confine.arguments("search_files", &search).unwrap(),
            search
        );
        assert!(f.confine.arguments("run_command", &json!({})).is_err());
    }

    #[test]
    fn paths_in_answers_are_those_of_the_workspace() {
        let f = Fixture::new();
        let copy = f.copy().display();
        let text = f
            .confine
            .without_copy(&format!("Changed {copy}/src/a.rs in {copy}."));
        assert_eq!(text, "Changed src/a.rs in ..");
    }
}
