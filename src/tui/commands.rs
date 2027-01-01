use std::path::{Path, PathBuf};

use tokio::sync::oneshot;

use crate::agent::{checkpoint, skills, subagent, AgentEvent, SubagentInfo, SubagentStatus};
use crate::mcp;
use crate::tui::ui::one_line;
use crate::tui::App;

// The message pane formats all lines for every frame.
const MAX_DIFF_LINES: usize = 1000;
const MAX_DIFF_COLUMNS: usize = 500;

/// Commands that work while a run, `/undo`, `/diff` or `/compact` is in progress. All others are
/// refused then, so a new command starts out safe. Only list one that leaves the
/// session alone: a finished run or `/compact` replaces the current session.
const ALLOWED_WHILE_BUSY: [&str; 11] = [
    "/btw",
    "/cancel",
    "/help",
    "/quit",
    "/exit",
    "/sessions",
    "/context",
    "/skills",
    "/agents",
    "/tools",
    "/mcp",
];

/// Returns false if the command was refused for now, so that its text can stay in the
/// input line.
pub fn handle_command(app: &mut App, raw: &str) -> bool {
    let mut parts = raw.split_whitespace();
    let command = parts.next().unwrap_or("");
    let rest: Vec<&str> = parts.collect();

    let busy = if app.running {
        Some("Codey is working")
    } else if app.history_rx.is_some() {
        Some("/undo or /diff is in progress")
    } else if app.compaction.is_some() {
        Some("/compact is in progress")
    } else {
        None
    };
    if let Some(reason) = busy {
        if !ALLOWED_WHILE_BUSY.contains(&command) {
            app.push_system(format!(
                "{command} can't be used while {reason}. These can: {}",
                ALLOWED_WHILE_BUSY.join(" ")
            ));
            return false;
        }
    }

    match command {
        "/help" => {
            app.show_help = !app.show_help;
        }

        "/btw" => {
            let question = raw.trim_start().strip_prefix(command).unwrap_or("").trim();
            return crate::tui::ask_side_question(app, question);
        }

        "/new" => {
            let n = app.sessions.new_session() + 1;
            app.save_sessions();
            app.start_over(format!("Started session {n}."));
        }

        "/sessions" => {
            let current = app.sessions.current_index();
            let mut out = String::from("Sessions:\n");
            for (i, session) in app.sessions.sessions().iter().enumerate() {
                let marker = if i == current { "*" } else { " " };
                out.push_str(&format!(
                    "  {marker} {}  {}  ({})\n",
                    i + 1,
                    session.title(),
                    session.model()
                ));
            }
            app.push_system(out);
        }

        "/session" => {
            if let Some(arg) = rest.first() {
                if let Ok(num) = arg.parse::<usize>() {
                    if num == 0 {
                        app.push_system("Session numbers start at 1.".to_string());
                    } else if app.sessions.switch_to(num - 1) {
                        app.save_sessions();
                        app.start_over(format!("Switched to session {num}."));
                    } else {
                        app.push_system(format!("Session {num} does not exist."));
                    }
                } else {
                    app.push_system("Usage: /session <number>".to_string());
                }
            } else {
                app.push_system("Usage: /session <number>".to_string());
            }
        }

        "/prev" => {
            if app.sessions.previous() {
                app.save_sessions();
                app.start_over(format!(
                    "Switched to session {}.",
                    app.sessions.current_index() + 1
                ));
            } else {
                app.push_system("Already at the first session.".to_string());
            }
        }

        "/next" => {
            if app.sessions.next() {
                app.save_sessions();
                app.start_over(format!(
                    "Switched to session {}.",
                    app.sessions.current_index() + 1
                ));
            } else {
                app.push_system("Already at the latest session.".to_string());
            }
        }

        "/model" => {
            if let Some(name) = rest.first() {
                app.sessions.current_mut().set_model((*name).to_string());
                app.save_sessions();
                app.push_system(format!("Model set to `{name}`."));
            } else {
                app.push_system(format!("Current model: {}", app.sessions.current().model()));
            }
        }

        "/context" => {
            let session = app.sessions.current();
            let ctx = session.context();
            let tokens = ctx.estimated_tokens();
            let budget = ctx.budget();
            let percent = if budget == 0 {
                0.0
            } else {
                (tokens as f64 / budget as f64) * 100.0
            };
            app.push_system(format!(
                "Session: {}\nMessages: {}\nEstimated tokens: ~{tokens}\nBudget: {budget}\nUsage: {percent:.1}% (auto-compaction at {}%, which counts the system prompt too){}",
                app.sessions.current_index() + 1,
                ctx.len(),
                ctx.limits().compact_percent,
                if app.running {
                    "\n(Without the run in progress.)"
                } else {
                    ""
                }
            ));
        }

        "/compact" => match rest[..] {
            [] => crate::tui::start_compaction(app),
            _ => app.push_system("Usage: /compact"),
        },

        "/clear" => {
            app.sessions.current_mut().clear();
            app.save_sessions();
            app.start_over("Context cleared.".to_string());
        }

        "/undo" => match rest[..] {
            [] | ["force"] => {
                let force = !rest.is_empty();
                run_history(app, "undoing…", move |workspace| {
                    match checkpoint::undo(workspace, force) {
                        Ok(undone) => (undone.message, Some(undone.label)),
                        Err(message) => (message, None),
                    }
                });
            }
            _ => app.push_system("Usage: /undo [force]"),
        },

        "/diff" => run_history(app, "comparing…", |workspace| {
            match checkpoint::diff(workspace) {
                Ok(diff) => (cap_diff(&diff), None),
                Err(message) => (message, None),
            }
        }),

        "/skills" => {
            if app.skills.is_empty() {
                app.push_system("No skills discovered.".to_string());
            } else {
                let mut out = String::from("Skills:\n");
                for skill in &app.skills {
                    let command = format!("/{}", skill.name);
                    let runs =
                        !is_command(&command) && skills::invoked(&app.skills, &command).is_some();
                    let name = if runs { &command } else { &skill.name };
                    let loads = if skill.invoke_only { "" } else { " [auto]" };
                    out.push_str(&format!("  • {name}{loads} — {}\n", skill.description));
                }
                out.push_str(
                    "\nType /name, and any text after it, to run a skill. Those marked [auto] \
                     are also loaded when a request fits their description.",
                );
                app.push_system(out);
            }
        }

        "/agents" => {
            let mut out = String::from("Subagents (use delegate_subagent tool):\n");
            for agent in subagent::builtin_subagents() {
                out.push_str(&format!("  • {} — {}\n", agent.name, agent.purpose));
            }
            out.push('\n');
            out.push_str(&subagent_runs(app));
            app.push_system(out);
        }

        "/tools" => {
            let mut out = String::from("Available tools:\n");
            for def in app.registry.definitions() {
                out.push_str(&format!("  • {} — {}\n", def.name, def.description));
            }
            out.push_str("  • delegate_subagent — delegate to a subagent\n");
            app.push_system(out);
        }

        "/mcp" => match mcp::load_config() {
            Some(config) if !config.servers.is_empty() => {
                let mut out = String::from("MCP servers:\n");
                for server in &config.servers {
                    out.push_str(&format!(
                        "  • {} ({})\n",
                        server.name,
                        server.transport.transport_name()
                    ));
                }
                out.push_str("\nNote: MCP tool transport is a scaffold in this build.");
                app.push_system(out);
            }
            _ => app.push_system("No MCP servers configured.".to_string()),
        },

        "/quit" | "/exit" => {
            app.should_quit = true;
        }

        "/cancel" => {
            if app.running {
                crate::tui::cancel_run(app);
            } else if app.compaction.is_some() {
                crate::tui::cancel_compaction(app);
            } else if app.side.take().is_some() {
                app.push_system("The /btw question was dropped.");
            } else {
                app.push_system("Nothing to cancel.");
            }
        }

        other => {
            app.push_system(format!(
                "Unknown command: {other}\nType /help to see available commands."
            ));
        }
    }
    true
}

/// The subagent runs of this session, from its files and from the run in progress.
fn subagent_runs(app: &App) -> String {
    let saved = app.sessions.current().subagent_runs();
    let mut runs: Vec<(SubagentInfo, Option<PathBuf>)> = saved
        .into_iter()
        .map(|run| (run.info, Some(run.file)))
        .collect();
    // What the app knows is newer, and it is there even if nothing can be saved.
    let mut known = Vec::new();
    for view in &app.agents {
        known.push(&view.info.id);
        match runs.iter_mut().find(|(info, _)| info.id == view.info.id) {
            Some((info, _)) => *info = view.info.clone(),
            None => runs.push((view.info.clone(), None)),
        }
    }
    if runs.is_empty() {
        return "This session has used none so far.".into();
    }
    let mut out = String::from("Used in this session, oldest first:\n");
    for (info, file) in &runs {
        let status = match info.status {
            _ if app.is_asking(&info.id) => "waiting for permission",
            // Codey ended before the subagent did.
            SubagentStatus::Running if !known.contains(&&info.id) => "interrupted",
            status => status.label(),
        };
        let read_only = if info.read_only { ", read-only" } else { "" };
        out.push_str(&format!(
            "  • {} ({status}{read_only}): {}\n",
            info.id,
            one_line(&info.task, 100)
        ));
        if let (true, Some(changes)) = (status != "running", &info.changes) {
            let show = subagent::show_changes(changes);
            out.push_str(&format!("      changes not merged, if any: {show}\n"));
        }
        match file {
            Some(file) => out.push_str(&format!("      session: {}\n", file.display())),
            None => out.push_str("      session: not saved\n"),
        }
    }
    out
}

/// Runs `/undo` or `/diff` in the background. The job returns the text to show and
/// the turn it undid, if it did.
fn run_history(
    app: &mut App,
    status: &str,
    job: impl FnOnce(&Path) -> (String, Option<String>) + Send + 'static,
) {
    if app.running {
        app.push_system("Codey is busy. Cancel the run or wait for it to finish first.");
        return;
    }
    if app.history_rx.is_some() {
        app.push_system("Still working on the previous /undo or /diff.");
        return;
    }
    let workspace = app.sessions.current().workspace();
    let events = app.event_tx.clone();
    let (tx, rx) = oneshot::channel();
    app.history_rx = Some(rx);
    app.status = status.into();
    tokio::task::spawn_blocking(move || {
        let (message, undone) = job(&workspace);
        let _ = events.send(AgentEvent::Notice(message));
        let _ = tx.send(undone);
    });
}

/// Cuts a diff down to what the message pane can handle, and says so.
fn cap_diff(diff: &str) -> String {
    let total = diff.lines().count();
    let mut cut = total > MAX_DIFF_LINES;
    let mut out = String::new();
    for line in diff.lines().take(MAX_DIFF_LINES) {
        match line.char_indices().nth(MAX_DIFF_COLUMNS) {
            Some((end, _)) => {
                cut = true;
                out.push_str(&line[..end]);
                out.push('…');
            }
            None => out.push_str(line),
        }
        out.push('\n');
    }
    if cut {
        out.push_str(&format!(
            "[Cut to {MAX_DIFF_LINES} lines of {MAX_DIFF_COLUMNS} characters, of {total} lines. All: codey /diff]\n"
        ));
    }
    out
}

trait TransportName {
    fn transport_name(&self) -> String;
}
impl TransportName for mcp::McpTransport {
    fn transport_name(&self) -> String {
        match self {
            mcp::McpTransport::Stdio { .. } => "stdio".to_string(),
        }
    }
}

pub fn command_names() -> &'static [&'static str] {
    &[
        "/help",
        "/btw",
        "/cancel",
        "/new",
        "/sessions",
        "/session",
        "/prev",
        "/next",
        "/model",
        "/context",
        "/compact",
        "/clear",
        "/undo",
        "/diff",
        "/skills",
        "/agents",
        "/tools",
        "/mcp",
        "/quit",
        "/exit",
    ]
}

/// Whether the first word is a command, which then wins over a skill of that name.
pub fn is_command(input: &str) -> bool {
    let first = input.split_whitespace().next();
    first.is_some_and(|word| command_names().contains(&word))
}

/// What `codey "text"` is to do with its text.
#[derive(Debug, PartialEq)]
pub enum HeadlessInput<'a> {
    Task,
    /// The words of an `/undo` or a `/diff`.
    History(Vec<&'a str>),
    /// A command for the TUI. As a task it would run with every tool and no prompts.
    Refused(String),
}

impl<'a> HeadlessInput<'a> {
    pub fn parse(text: &'a str) -> Self {
        let words: Vec<&str> = text.split_whitespace().collect();
        match words.first() {
            Some(&"/undo" | &"/diff") => Self::History(words),
            Some(command) if is_command(command) => Self::Refused(format!(
                "{command} works only in the TUI. Start it with `codey`. \
                 `codey --help` shows what works here."
            )),
            _ => Self::Task,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::{testing, Entry};

    #[test]
    fn long_diffs_are_cut_and_say_so() {
        assert_eq!(cap_diff("a\nb\n"), "a\nb\n");

        let many = cap_diff(&"+x\n".repeat(70_000));
        assert_eq!(many.lines().count(), MAX_DIFF_LINES + 1);
        assert!(many.contains("of 70000 lines"));

        let wide = cap_diff(&"é".repeat(MAX_DIFF_COLUMNS + 1));
        assert!(wide.contains('…'));
        assert!(wide.contains("codey /diff"));
    }

    #[tokio::test]
    async fn commands_are_refused_during_a_run_unless_listed() {
        // Checked before anything is run, so that a failure can't touch real sessions.
        for command in [
            "/new", "/session", "/prev", "/next", "/clear", "/model", "/compact", "/undo",
        ] {
            assert!(!ALLOWED_WHILE_BUSY.contains(&command), "{command}");
        }
        for busy_with in ["a run", "/undo", "/compact"] {
            let mut app = testing::app();
            app.running = busy_with == "a run";
            let (_tx, rx) = oneshot::channel();
            app.history_rx = (busy_with == "/undo").then_some(rx);
            if busy_with == "/compact" {
                crate::tui::start_compaction(&mut app);
            }
            let model = app.sessions.current().model().to_string();
            let refused = command_names()
                .iter()
                .filter(|name| !ALLOWED_WHILE_BUSY.contains(name));
            for command in refused.chain(&["/added-later"]) {
                app.entries.clear();
                assert!(!handle_command(&mut app, &format!("{command} 1")));
                let Some(Entry::System(message)) = app.entries.last() else {
                    panic!("{command} said nothing");
                };
                assert!(message.contains("can't be used while"), "{message}");
            }
            assert_eq!(app.sessions.len(), 1);
            assert_eq!(app.sessions.current().model(), model);
        }
    }

    #[test]
    fn listed_commands_work_during_a_run() {
        let mut app = testing::app();
        app.running = true;
        for command in [
            "/sessions",
            "/context",
            "/skills",
            "/agents",
            "/tools",
            "/btw",
        ] {
            app.entries.clear();
            assert!(handle_command(&mut app, command));
            let Some(Entry::System(message)) = app.entries.last() else {
                panic!("{command} said nothing");
            };
            assert!(!message.contains("can't be used"), "{message}");
        }
        assert!(handle_command(&mut app, "/help") && app.show_help);
        assert!(handle_command(&mut app, "/cancel") && !app.running);
        assert!(handle_command(&mut app, "/quit") && app.should_quit);
    }

    #[test]
    fn agents_lists_the_runs_of_this_session() {
        let root = std::env::temp_dir().join(format!("codey-agents-{}", uuid::Uuid::new_v4()));
        let mut app = testing::app();
        let list = |app: &mut App| {
            handle_command(app, "/agents");
            let Some(Entry::System(list)) = app.entries.pop() else {
                panic!("no list");
            };
            list
        };
        assert!(list(&mut app).contains("has used none so far"));

        let session = app.sessions.current_mut();
        session.set_store(&root);
        let mut ids = Vec::new();
        for (status, changes) in [
            (SubagentStatus::Done, None),
            (SubagentStatus::Failed, Some("refs/codey/1/x".to_string())),
            (SubagentStatus::Running, None),
        ] {
            let mut run = session.for_subagent("coder", "fix\nit", false);
            let info = run.subagent_mut().unwrap();
            (info.status, info.changes) = (status, changes);
            ids.push(info.id.clone());
            run.save().unwrap();
        }
        crate::tui::handle_event(&mut app, testing::started("tester-1", "x"));
        let text = list(&mut app);
        std::fs::remove_dir_all(&root).unwrap();
        for expected in [
            format!("{} (done): fix it", ids[0]),
            format!("{} (failed): fix it", ids[1]),
            "git show refs/codey/1/x".into(),
            // Codey crashed.
            format!("{} (interrupted): fix it", ids[2]),
            "tester-1 (running): the task".into(),
            "session: not saved".into(),
        ] {
            assert!(text.contains(&expected), "{expected}\n{text}");
        }
        let files = text.matches(root.to_str().unwrap()).count();
        assert_eq!(files, 3, "{text}");
        assert_eq!(text.matches("not merged").count(), 1);
    }

    #[test]
    fn skills_are_listed_as_they_can_be_run() {
        let mut app = testing::app();
        app.skills = skills::builtins();
        for name in ["diff", "two words"] {
            let mut skill = app.skills[0].clone();
            (skill.name, skill.invoke_only) = (name.into(), false);
            app.skills.push(skill);
        }
        handle_command(&mut app, "/skills");
        let Some(Entry::System(list)) = app.entries.last() else {
            panic!("no list");
        };
        for text in [
            "• /review —",
            "• /test-fix —",
            "• diff [auto] —",
            "• two words [auto] —",
        ] {
            assert!(list.contains(text), "{text}\n{list}");
        }
    }

    #[test]
    fn headless_runs_only_what_is_not_a_command() {
        for name in command_names() {
            for text in [name.to_string(), format!(" {name}\nand more")] {
                match HeadlessInput::parse(&text) {
                    HeadlessInput::History(words) => {
                        assert!(["/undo", "/diff"].contains(&words[0]), "{text}")
                    }
                    HeadlessInput::Refused(message) => assert!(message.contains(name)),
                    HeadlessInput::Task => panic!("{text} would run as a task"),
                }
            }
        }
        let undo = HeadlessInput::parse("/undo force");
        assert_eq!(undo, HeadlessInput::History(vec!["/undo", "force"]));
        for text in [
            "/etc/hosts has a typo",
            "/compact/notes.md: fix it",
            "/help.txt",
            "explain /compact",
            "/unknown",
            "/review src",
            "/test-fix",
            "/",
            "",
        ] {
            assert_eq!(HeadlessInput::parse(text), HeadlessInput::Task, "{text}");
        }
    }
}
