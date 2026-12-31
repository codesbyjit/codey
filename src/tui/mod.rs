pub mod commands;
pub mod input;
pub mod ui;

use std::cell::Cell;
use std::path::PathBuf;
use std::sync::atomic::AtomicUsize;
use std::sync::Arc;
use std::time::Instant;

use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::sync::oneshot::{self, error::TryRecvError};
use tokio::task::JoinHandle;
use tokio_util::task::AbortOnDropHandle;

use crossterm::{
    event::{self, Event, KeyCode, KeyEvent, KeyModifiers},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};

use crate::agent::context::NOTE_PREFIX;
use crate::agent::skills::{self, Skill};
use crate::agent::{self, AgentEvent, ApprovalReply, Limits, Session};
use crate::agent::{checkpoint, compact, side_query, subagent};
use crate::config::{Config, ConfirmationMode};
use crate::mcp;
use crate::provider::Provider;
use crate::tools::{builtin_registry, ToolRegistry};

#[derive(Debug, Clone)]
pub enum Entry {
    User(String),
    Assistant(String),
    Tool {
        name: String,
        summary: String,
        output: String,
        is_error: bool,
    },
    System(String),
    Error(String),
    SideQuestion(String),
    SideAnswer {
        question: String,
        answer: Result<String, String>,
    },
}

/// A `/btw` question that is being answered. Dropping it aborts the request, so the
/// answer can't turn up later.
pub struct PendingSide {
    question: String,
    answer: oneshot::Receiver<Result<String, String>>,
    _task: AbortOnDropHandle<()>,
}

/// A `/compact` in progress. It works on a copy of the session, so dropping this stops
/// it and leaves the session as it was.
pub struct PendingCompaction {
    result: oneshot::Receiver<(Session, String)>,
    _task: AbortOnDropHandle<()>,
}

pub struct PermissionPrompt {
    pub description: String,
    pub responder: tokio::sync::oneshot::Sender<ApprovalReply>,
    /// First visible line of the description. Drawing clamps it to the text.
    pub scroll: Cell<usize>,
    pub guard: input::TypingGuard,
}

pub struct App {
    pub sessions: agent::SessionManager,
    pub provider: Arc<dyn Provider>,
    pub registry: Arc<ToolRegistry>,
    pub workspace: PathBuf,
    pub confirmation_mode: ConfirmationMode,
    pub skills: Vec<Skill>,
    pub instructions: String,

    pub entries: Vec<Entry>,
    pub input: String,
    pub cursor: usize,
    pub history: Vec<String>,
    pub history_index: Option<usize>,
    /// First visible line, and its value at the end. Drawing keeps both up to date.
    pub scroll: Cell<usize>,
    pub max_scroll: Cell<usize>,
    pub auto_scroll: bool,

    pub running: bool,
    pub should_quit: bool,
    pub status: String,
    pub show_help: bool,

    pub event_tx: UnboundedSender<AgentEvent>,
    pub event_rx: UnboundedReceiver<AgentEvent>,
    pub result_rx: Option<UnboundedReceiver<Session>>,
    pub agent_task: Option<JoinHandle<()>>,
    /// Set while `/undo` or `/diff` works. Yields the undone turn, if any.
    pub history_rx: Option<oneshot::Receiver<Option<String>>>,
    pub permission: Option<PermissionPrompt>,

    pub active_subagents: Arc<AtomicUsize>,
    pub last_tool_index: Option<usize>,
    /// The entry that the answer being streamed goes to.
    pub answer_index: Option<usize>,
    /// First entry of a run that isn't in the session: one in progress or cancelled.
    pub run_start: Option<usize>,
    pub side: Option<PendingSide>,
    pub compaction: Option<PendingCompaction>,
}

impl App {
    /// Reads nothing from disk; `run` loads sessions, skills and instructions.
    fn new(
        provider: Arc<dyn Provider>,
        registry: Arc<ToolRegistry>,
        confirmation_mode: ConfirmationMode,
        workspace: PathBuf,
    ) -> Self {
        let (event_tx, event_rx) = mpsc::unbounded_channel();

        let mut app = Self {
            sessions: agent::SessionManager::new(),
            provider,
            registry,
            workspace: workspace.clone(),
            confirmation_mode,
            skills: Vec::new(),
            instructions: String::new(),
            entries: Vec::new(),
            input: String::new(),
            cursor: 0,
            history: Vec::new(),
            history_index: None,
            scroll: Cell::new(0),
            max_scroll: Cell::new(0),
            auto_scroll: true,
            running: false,
            should_quit: false,
            status: "ready".into(),
            show_help: false,
            event_tx,
            event_rx,
            result_rx: None,
            agent_task: None,
            history_rx: None,
            permission: None,
            active_subagents: Arc::new(AtomicUsize::new(0)),
            last_tool_index: None,
            answer_index: None,
            run_start: None,
            side: None,
            compaction: None,
        };
        app.push_system(format!(
            "Welcome to Codey. Type /help for commands. Workspace: {}",
            workspace.display()
        ));
        app
    }

    pub fn push_system(&mut self, content: impl Into<String>) {
        self.entries.push(Entry::System(content.into()));
        self.scroll_to_bottom();
    }

    pub fn scroll_to_bottom(&mut self) {
        self.auto_scroll = true;
    }

    /// Empties the conversation for another session. A pending side question belongs
    /// to the old one, so it goes too.
    pub fn start_over(&mut self, message: String) {
        self.entries.clear();
        self.last_tool_index = None;
        self.answer_index = None;
        self.run_start = None;
        self.push_system(message);
        if self.side.take().is_some() {
            self.push_system("The unanswered /btw question was dropped.");
        }
    }
}

pub async fn run() -> anyhow::Result<()> {
    let config = Config::load().or_else(|_| -> anyhow::Result<Config> {
        anyhow::bail!("Codey is not configured. Run `codey setup` first.");
    })?;

    let provider = crate::provider::create_provider(&config)?;
    let mut registry = builtin_registry();
    let mcp_count = mcp::register_mcp_tools(&mut registry);
    let registry = Arc::new(registry);

    let workspace = config.workspace_path();

    let mut app = App::new(provider, registry, config.confirmation_mode, workspace);
    app.sessions = agent::SessionManager::load_all(Limits::from(&config));
    app.skills = skills::discover_skills(&app.workspace);
    app.instructions = agent::instructions::discover_instructions(&app.workspace);
    if mcp_count > 0 {
        app.push_system(format!("Loaded {mcp_count} MCP server definition(s)."));
    }

    let mut terminal = setup_terminal()?;
    let result = app_loop(&mut terminal, &mut app).await;
    restore_terminal(&mut terminal)?;

    let _ = app.sessions.save_all();
    result
}

fn setup_terminal() -> anyhow::Result<Terminal<CrosstermBackend<std::io::Stdout>>> {
    enable_raw_mode()?;
    let mut stdout = std::io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;
    Ok(terminal)
}

fn restore_terminal(
    terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
) -> anyhow::Result<()> {
    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;
    Ok(())
}

async fn app_loop(
    terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
    app: &mut App,
) -> anyhow::Result<()> {
    loop {
        terminal.draw(|frame| ui::draw(frame, app))?;
        if let Some(prompt) = app.permission.as_mut() {
            prompt.guard.drawn(Instant::now());
        }

        if app.should_quit {
            if app.running {
                cancel_run(app);
            }
            break;
        }

        // Looked up before the events are read: a run sends its result last, so by
        // then all of its events are in the queue.
        let finished = app.result_rx.as_mut().and_then(|rx| rx.try_recv().ok());
        while let Ok(event) = app.event_rx.try_recv() {
            handle_event(app, event);
        }
        if let Some(session) = finished {
            finish_run(app, session);
            let _ = app.sessions.current().save();
        }
        collect_side_answer(app);
        if collect_compaction(app) {
            let _ = app.sessions.current().save();
        }

        if let Some(rx) = app.history_rx.as_mut() {
            let result = rx.try_recv();
            if result != Err(TryRecvError::Empty) {
                app.history_rx = None;
                app.status = "ready".into();
            }
            if let Ok(Some(label)) = result {
                note_undo(app.sessions.current_mut(), &label);
                let _ = app.sessions.current().save();
            }
        }

        if event::poll(std::time::Duration::from_millis(50))? {
            if let Event::Key(key) = event::read()? {
                if handle_key(app, key, Instant::now()) {
                    let input = app.input.clone();
                    submit_input(app, &input).await;
                }
            }
        } else if let Some(prompt) = app.permission.as_mut() {
            prompt.guard.no_key_waiting(Instant::now());
        }
    }
    Ok(())
}

/// Returns true if the input line is to be submitted.
fn handle_key(app: &mut App, key: KeyEvent, now: Instant) -> bool {
    let ctrl_c = key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL);
    if ctrl_c && app.compaction.is_some() {
        cancel_compaction(app);
        return false;
    }
    input::handle_key(app, key, now)
}

fn finish_run(app: &mut App, session: Session) {
    app.sessions.replace_current(session);
    app.running = false;
    app.run_start = None;
    app.status = "ready".into();
}

fn handle_event(app: &mut App, event: AgentEvent) {
    match event {
        AgentEvent::Status(s) => {
            app.status = s;
        }
        AgentEvent::UserMessage(s) => {
            app.entries.push(Entry::User(s));
            app.scroll_to_bottom();
        }
        // Other entries can come between two pieces of an answer, so it is found by
        // its index and not by being last.
        AgentEvent::AssistantText(t) => {
            let index = app.answer_index;
            if let Some(Entry::Assistant(existing)) = index.and_then(|i| app.entries.get_mut(i)) {
                existing.push_str(&t);
            } else {
                app.entries.push(Entry::Assistant(t));
                app.answer_index = Some(app.entries.len() - 1);
            }
        }
        AgentEvent::ClearAssistant => {
            // No other index needs to move: a tool call ends the answer before it, so
            // a call that is still waiting for its result is always above the answer.
            if let Some(index) = app.answer_index.take() {
                app.entries.remove(index);
            }
        }
        AgentEvent::ToolCall { name, summary } => {
            app.answer_index = None;
            app.entries.push(Entry::Tool {
                name,
                summary,
                output: String::new(),
                is_error: false,
            });
            app.last_tool_index = Some(app.entries.len() - 1);
        }
        AgentEvent::ToolResult {
            name,
            output,
            is_error,
        } => {
            app.answer_index = None;
            let index = app.last_tool_index.take();
            if let Some(Entry::Tool {
                output: o,
                is_error: e,
                ..
            }) = index.and_then(|i| app.entries.get_mut(i))
            {
                *o = output;
                *e = is_error;
            } else {
                app.entries.push(Entry::Tool {
                    name,
                    summary: String::new(),
                    output,
                    is_error,
                });
            }
        }
        AgentEvent::Error(s) => {
            app.answer_index = None;
            app.entries.push(Entry::Error(s));
            app.status = "error".into();
        }
        AgentEvent::Notice(s) => {
            // Tabs would not be drawn at all.
            app.push_system(s.replace('\t', "    "));
        }
        AgentEvent::Finished(_) => {
            app.answer_index = None;
            app.status = "ready".into();
        }
        AgentEvent::Cancelled => {
            app.answer_index = None;
            app.entries.push(Entry::System("Run cancelled.".into()));
            app.status = "ready".into();
            app.running = false;
        }
        AgentEvent::PermissionRequest {
            description,
            responder,
        } => {
            app.permission = Some(PermissionPrompt {
                description,
                responder,
                scroll: Cell::new(0),
                guard: input::TypingGuard::default(),
            });
            app.status = "awaiting permission…".into();
        }
    }
}

/// Sends a `/btw` question to the model in the background. Returns false if it wasn't
/// sent and the user may want to try the same text again.
pub fn ask_side_question(app: &mut App, question: &str) -> bool {
    if question.is_empty() {
        app.push_system("Usage: /btw <question>");
        return true;
    }
    if app.side.is_some() {
        app.push_system("Still answering the previous /btw question. Try again in a moment.");
        return false;
    }
    let session = app.sessions.current();
    let budget = session.context().budget();
    let messages = match side_query::build_messages(&transcript(app), app.running, question, budget)
    {
        Ok(messages) => messages,
        Err(message) => {
            app.push_system(message);
            return false;
        }
    };
    let (provider, model) = (app.provider.clone(), session.model().to_string());
    let (tx, rx) = oneshot::channel();
    let task = tokio::spawn(async move {
        let _ = tx.send(side_query::ask(provider, model, messages, side_query::TIME_LIMIT).await);
    });
    app.side = Some(PendingSide {
        question: question.to_string(),
        answer: rx,
        _task: AbortOnDropHandle::new(task),
    });
    app.entries.push(Entry::SideQuestion(question.to_string()));
    app.scroll_to_bottom();
    true
}

/// The conversation for a side question: the session's messages, and the entries of a
/// run that the session doesn't have.
fn transcript(app: &App) -> Vec<String> {
    let messages = app.sessions.current().context().messages();
    let mut parts: Vec<String> = messages
        .iter()
        .map(|m| match m.role.as_str() {
            "user" => format!("User: {}", m.content),
            "assistant" => format!("Codey: {}", m.content),
            _ => m.content.clone(),
        })
        .collect();
    let Some(start) = app.run_start else {
        return parts;
    };
    for entry in app.entries.iter().skip(start) {
        parts.push(match entry {
            Entry::User(text) => format!("User: {text}"),
            Entry::Assistant(text) => format!("Codey: {text}"),
            Entry::Error(text) => format!("Error: {text}"),
            Entry::Tool {
                name,
                summary,
                output,
                ..
            } => {
                let output = if output.is_empty() {
                    "(none so far)"
                } else {
                    output
                };
                format!("Codey used the tool `{name}` with {summary}\nResult: {output}")
            }
            Entry::System(_) | Entry::SideQuestion(_) | Entry::SideAnswer { .. } => continue,
        });
    }
    if !app.running {
        parts.push("[The user cancelled this run before it was done.]".into());
    }
    parts
}

fn collect_side_answer(app: &mut App) {
    let Some(side) = app.side.as_mut() else {
        return;
    };
    let answer = match side.answer.try_recv() {
        Ok(answer) => answer,
        Err(TryRecvError::Empty) => return,
        Err(TryRecvError::Closed) => Err("The side question failed unexpectedly.".into()),
    };
    if let Some(side) = app.side.take() {
        app.entries.push(Entry::SideAnswer {
            question: side.question,
            // Tabs would not be drawn at all.
            answer: answer.map(|text| text.replace('\t', "    ")),
        });
    }
}

/// Starts `/compact` in the background.
pub fn start_compaction(app: &mut App) {
    let mut session = app.sessions.current().clone();
    let provider = app.provider.clone();
    let (tx, rx) = oneshot::channel();
    let task = tokio::spawn(async move {
        let report = compact::compact(&mut session, &provider, 0, compact::TIME_LIMIT).await;
        let text = match report {
            Some(report) => report.text("The session"),
            None => format!(
                "There is nothing worth compacting. The session has ~{} tokens.",
                session.context().estimated_tokens()
            ),
        };
        let _ = tx.send((session, text));
    });
    app.compaction = Some(PendingCompaction {
        result: rx,
        _task: AbortOnDropHandle::new(task),
    });
    app.status = "compacting…".into();
}

/// Takes over the result of a `/compact` that is done. Returns true if there was one, so
/// that the session can be saved.
fn collect_compaction(app: &mut App) -> bool {
    let Some(pending) = app.compaction.as_mut() else {
        return false;
    };
    let result = pending.result.try_recv();
    if matches!(result, Err(TryRecvError::Empty)) {
        return false;
    }
    app.compaction = None;
    app.status = "ready".into();
    match result {
        Ok((session, text)) => {
            app.sessions.replace_current(session);
            handle_event(app, AgentEvent::Notice(text));
            true
        }
        Err(_) => {
            app.push_system("/compact failed unexpectedly. The session is as it was.");
            false
        }
    }
}

pub fn cancel_compaction(app: &mut App) {
    app.compaction = None;
    app.status = "ready".into();
    app.push_system("Stopped /compact. The session is as it was.");
}

/// Without this the model would believe that its edits are still in place.
fn note_undo(session: &mut Session, label: &str) {
    if !session.context().is_empty() {
        session.add_user_message(format!(
            "{NOTE_PREFIX}the user ran /undo, which reverted the file \
             changes of the turn \"{label}\". Those edits are no longer in place. Read the \
             files again before you rely on their content.]"
        ));
    }
}

/// The session with the user's message, and the system prompt.
fn prepare_run(app: &App, input: &str) -> (Session, String) {
    let mut tool_defs = app.registry.definitions();
    tool_defs.push(subagent::delegate_definition());
    let summaries = skills::summaries(&app.skills);
    let used = skills::for_input(&app.skills, input);
    let mut prompt = agent::prompt::build_system_prompt(&tool_defs, &app.instructions, &summaries);
    prompt.push_str(&used.instructions);

    let mut session = app.sessions.current().clone();
    session.add_user_message(used.message);
    (session, prompt)
}

async fn submit_input(app: &mut App, raw: &str) {
    let input = raw.trim();
    if input.is_empty() {
        return;
    }

    let is_skill = !commands::is_command(input) && skills::invoked(&app.skills, input).is_some();
    if input.starts_with('/') && !is_skill {
        if commands::handle_command(app, input) {
            app.input.clear();
            app.cursor = 0;
        }
        return;
    }

    if app.running {
        app.push_system(
            "Codey is busy. Your text stays in the input line: press Enter again when the run \
             is done, or Ctrl-C to cancel it. /btw <question> asks something on the side.",
        );
        return;
    }

    if app.history_rx.is_some() {
        app.push_system("Wait for /undo or /diff to finish, then press Enter again.");
        return;
    }

    if app.compaction.is_some() {
        app.push_system(
            "Codey is compacting the session. Press Enter again when it is done, or Ctrl-C to \
             stop it.",
        );
        return;
    }

    app.history.push(input.to_string());
    app.history_index = None;

    app.run_start = Some(app.entries.len());
    app.entries.push(Entry::User(input.to_string()));
    app.scroll_to_bottom();
    app.input.clear();
    app.cursor = 0;

    let (mut session, prompt) = prepare_run(app, input);
    let label = input.to_string();
    let tx = app.event_tx.clone();
    let provider = app.provider.clone();
    let registry = app.registry.clone();
    let active = app.active_subagents.clone();
    let mode = app.confirmation_mode;

    let (res_tx, res_rx) = mpsc::unbounded_channel();
    app.result_rx = Some(res_rx);

    app.agent_task = Some(tokio::spawn(async move {
        let turn = checkpoint::begin_turn(&session.workspace(), &label, &tx).await;
        let _ = agent::run_agent(
            &mut session,
            &provider,
            registry.as_ref(),
            &prompt,
            &tx,
            mode,
            false,
            0,
            active,
            None,
        )
        .await;
        checkpoint::end_turn(turn, &tx).await;
        let _ = res_tx.send(session);
    }));

    app.running = true;
    app.status = "thinking…".into();
}

/// Stops the run. A side question is separate and stays pending.
pub fn cancel_run(app: &mut App) {
    if let Some(task) = app.agent_task.take() {
        task.abort();
    }
    // Show what the run did up to now, then drop its channels: the task may still
    // send something before it stops, which must not reach the next run.
    while let Ok(event) = app.event_rx.try_recv() {
        handle_event(app, event);
    }
    (app.event_tx, app.event_rx) = mpsc::unbounded_channel();
    app.result_rx = None;
    app.running = false;
    app.permission = None;
    app.last_tool_index = None;
    app.answer_index = None;
    app.status = "ready".into();
    app.push_system("Cancelled.");
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use crate::agent::side_query::testing::FakeProvider;

    /// An app that touches neither the real sessions nor the real config.
    pub fn app() -> App {
        app_with(Arc::new(FakeProvider::default()))
    }

    pub fn app_with(provider: Arc<FakeProvider>) -> App {
        let mut app = App::new(
            provider,
            Arc::new(ToolRegistry::new()),
            ConfirmationMode::Manual,
            PathBuf::from("/nonexistent"),
        );
        app.entries.clear();
        app
    }

    pub fn text(text: &str) -> AgentEvent {
        AgentEvent::AssistantText(text.into())
    }

    pub fn call(name: &str) -> AgentEvent {
        AgentEvent::ToolCall {
            name: name.into(),
            summary: format!("args of {name}"),
        }
    }

    pub fn result(name: &str) -> AgentEvent {
        AgentEvent::ToolResult {
            name: name.into(),
            output: format!("output of {name}"),
            is_error: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_model_is_told_about_an_undo() {
        let mut session = Session::new();
        note_undo(&mut session, "fix it");
        assert!(session.context().is_empty(), "nothing to correct yet");

        session.add_user_message("fix it");
        session.add_assistant_message("Done.");
        note_undo(&mut session, "fix it");
        let last = session.context().messages().last().unwrap();
        assert!(last.content.contains("reverted"), "{}", last.content);
        assert!(last.content.contains("fix it"));
    }

    use super::testing::{app, app_with, call, result, text};
    use crate::agent::side_query::testing::FakeProvider;

    /// The entries as `kind:text`.
    fn shown(app: &App) -> Vec<String> {
        app.entries
            .iter()
            .map(|entry| match entry {
                Entry::User(t) => format!("user:{t}"),
                Entry::Assistant(t) => format!("codey:{t}"),
                Entry::Tool { name, output, .. } => format!("{name}:{output}"),
                Entry::System(t) => format!("system:{t}"),
                Entry::Error(t) => format!("error:{t}"),
                Entry::SideQuestion(q) => format!("btw:{q}"),
                Entry::SideAnswer { answer, .. } => match answer {
                    Ok(t) => format!("side:{t}"),
                    Err(t) => format!("side error:{t}"),
                },
            })
            .collect()
    }

    #[test]
    fn an_entry_in_the_middle_of_a_streamed_answer_does_not_split_it() {
        let mut app = app();
        handle_event(&mut app, text("one "));
        app.push_system("aside");
        handle_event(&mut app, text("two"));
        assert_eq!(shown(&app), ["codey:one two", "system:aside"]);
    }

    #[test]
    fn a_discarded_answer_is_removed_from_above_an_aside() {
        let mut app = app();
        handle_event(&mut app, text("stale"));
        app.push_system("aside");
        handle_event(&mut app, AgentEvent::ClearAssistant);
        handle_event(&mut app, call("read_file"));
        handle_event(&mut app, result("read_file"));
        assert_eq!(
            shown(&app),
            ["system:aside", "read_file:output of read_file"]
        );
    }

    /// Makes an answer to a pending side question arrive now.
    fn side_answer(app: &mut App) {
        let (tx, rx) = oneshot::channel();
        tx.send(Ok("side".into())).unwrap();
        app.side = Some(PendingSide {
            question: "why?".into(),
            answer: rx,
            _task: AbortOnDropHandle::new(tokio::spawn(async {})),
        });
        collect_side_answer(app);
        assert!(app.side.is_none());
    }

    async fn collected(app: &mut App) {
        for _ in 0..500 {
            collect_side_answer(app);
            if app.side.is_none() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        panic!("no answer arrived");
    }

    #[tokio::test]
    async fn side_answers_do_not_disturb_the_run() {
        // At every point of a run, with and without the question's own entry.
        let events = || {
            vec![
                text("Let me "),
                text("look."),
                AgentEvent::ClearAssistant,
                call("read_file"),
                result("read_file"),
                text("It is "),
                text("fine."),
                AgentEvent::Finished("It is fine.".into()),
            ]
        };
        for asked in 0..=events().len() {
            for answered in asked..=events().len() {
                let mut app = app();
                for (i, event) in events().into_iter().enumerate() {
                    if i == asked {
                        app.entries.push(Entry::SideQuestion("why?".into()));
                    }
                    if i == answered {
                        side_answer(&mut app);
                    }
                    handle_event(&mut app, event);
                }
                let mut run = shown(&app);
                run.retain(|entry| !entry.starts_with("side:") && !entry.starts_with("btw:"));
                assert_eq!(
                    run,
                    ["read_file:output of read_file", "codey:It is fine."],
                    "asked before event {asked}, answered before event {answered}"
                );
            }
        }
    }

    #[test]
    fn the_answer_after_a_subagents_answer_is_a_new_entry() {
        let mut app = app();
        handle_event(&mut app, call("delegate_subagent"));
        handle_event(&mut app, text("from the subagent"));
        handle_event(&mut app, AgentEvent::Finished(String::new()));
        handle_event(&mut app, result("delegate_subagent"));
        handle_event(&mut app, text("from Codey"));
        assert_eq!(
            shown(&app)[1..],
            ["codey:from the subagent", "codey:from Codey"]
        );
    }

    #[tokio::test]
    async fn a_side_question_knows_the_run_and_leaves_no_trace() {
        let provider = FakeProvider::replying(r#"{"type":"final","content":"soon"}"#);
        let mut app = app_with(provider.clone());
        app.sessions.current_mut().add_user_message("earlier task");
        app.sessions
            .current_mut()
            .add_assistant_message("earlier answer");
        let before = app.sessions.current().context().len();
        app.running = true;
        app.run_start = Some(app.entries.len());
        app.entries.push(Entry::User("current task".into()));
        handle_event(&mut app, call("read_file"));
        handle_event(&mut app, result("read_file"));
        handle_event(&mut app, call("run_command"));

        submit_input(&mut app, "/btw  how   long? ").await;
        assert!(app.running, "the run goes on");
        assert_eq!(shown(&app).last().unwrap(), "btw:how   long?");
        collected(&mut app).await;
        assert_eq!(shown(&app).last().unwrap(), "side:soon");

        assert_eq!(app.sessions.current().context().len(), before);
        let requests = provider.requests.lock().unwrap();
        let prompt = &requests[0].messages.last().unwrap().content;
        let mut rest = prompt.as_str();
        for part in [
            "User: earlier task",
            "Codey: earlier answer",
            "User: current task",
            "args of read_file",
            "output of read_file",
            "args of run_command\nResult: (none so far)",
            "still working",
            "how   long?",
        ] {
            let at = rest
                .find(part)
                .unwrap_or_else(|| panic!("{part}\n{prompt}"));
            rest = &rest[at..];
        }
    }

    #[tokio::test]
    async fn a_cancelled_run_is_still_known_to_side_questions() {
        let mut app = app();
        app.running = true;
        app.run_start = Some(0);
        app.entries.push(Entry::User("current task".into()));
        cancel_run(&mut app);
        let parts = transcript(&app);
        assert_eq!(parts[0], "User: current task");
        assert!(parts[1].contains("cancelled"));

        // A finished one is in the session, so it isn't repeated.
        app.running = true;
        let mut session = app.sessions.current().clone();
        session.add_user_message("current task");
        finish_run(&mut app, session);
        assert_eq!(transcript(&app), ["User: current task"]);
    }

    #[tokio::test]
    async fn a_pending_question_outlives_the_run_but_not_the_session() {
        let mut app = app();
        assert!(ask_side_question(&mut app, "why?"));
        app.running = true;
        cancel_run(&mut app);
        assert!(app.side.is_some());
        let session = app.sessions.current().clone();
        finish_run(&mut app, session);
        collect_side_answer(&mut app);
        assert!(app.side.is_some());

        // One at a time, and the second one isn't lost.
        app.input = "/btw and this?".into();
        submit_input(&mut app, "/btw and this?").await;
        assert_eq!(app.input, "/btw and this?");

        app.start_over("Started session 2.".into());
        assert!(app.side.is_none());
        collect_side_answer(&mut app);
        assert_eq!(shown(&app).len(), 2);
        assert!(shown(&app)[1].contains("dropped"));
    }

    #[tokio::test]
    async fn text_entered_during_a_run_stays_in_the_input_line() {
        let mut app = app();
        app.running = true;
        for input in ["fix the tests", "/new", "/nonsense"] {
            app.input = input.into();
            submit_input(&mut app, input).await;
            assert_eq!(app.input, input);
            assert_eq!(app.sessions.len(), 1);
        }
        assert!(shown(&app)[0].contains("busy"));
        assert!(app.history.is_empty());
    }

    /// An app with the built-in skills. It must not run what it starts: the runs would
    /// work on the current directory.
    fn app_with_skills() -> App {
        let mut app = app();
        app.skills = skills::builtins();
        app
    }

    #[test]
    fn an_invoked_skill_is_in_the_system_prompt_once() {
        let mut app = app_with_skills();
        app.instructions = "Project rules.".into();
        for name in ["review", "test-fix"] {
            let text = |app: &App, input: &str| {
                let (session, prompt) = prepare_run(app, input);
                let message = session.context().messages().last().unwrap().content.clone();
                (message, prompt)
            };
            let skill = app.skills.iter().find(|s| s.name == name).unwrap();
            let (message, prompt) = text(&app, &format!("/{name} src/tools"));
            assert_eq!(prompt.matches(&skill.instructions).count(), 1);
            assert_eq!(prompt.matches("SKILL: ").count(), 1);
            assert!(prompt.contains("Project rules."));
            assert!(message.starts_with(&format!("/{name} src/tools\n")));
            assert!(message.contains(&skill.description), "{message}");

            let (message, prompt) = text(&app, "review my changes and fix the tests");
            assert_eq!(message, "review my changes and fix the tests");
            assert!(!prompt.contains("SKILL: ") && !prompt.contains(&skill.description));
        }
    }

    #[tokio::test]
    async fn invoking_a_skill_starts_a_run() {
        let mut app = app_with_skills();
        app.input = "/review src".into();
        submit_input(&mut app, "/review src").await;
        assert!(app.running && app.agent_task.is_some());
        assert_eq!(app.input, "");
        assert_eq!(app.history, ["/review src"]);
        assert_eq!(app.run_start, Some(0));
        assert_eq!(shown(&app), ["user:/review src"]);
        cancel_run(&mut app);
    }

    #[tokio::test]
    async fn a_skill_waits_while_codey_is_busy() {
        for busy_with in ["a run", "/undo", "/compact"] {
            let mut app = app_with_skills();
            app.running = busy_with == "a run";
            let (_tx, rx) = oneshot::channel();
            app.history_rx = (busy_with == "/undo").then_some(rx);
            if busy_with == "/compact" {
                start_compaction(&mut app);
            }
            app.input = "/test-fix".into();
            submit_input(&mut app, "/test-fix").await;
            assert!(app.agent_task.is_none(), "{busy_with}");
            assert_eq!(app.input, "/test-fix");
            assert!(app.history.is_empty());
            assert_eq!(shown(&app).len(), 1);
        }
    }

    #[tokio::test]
    async fn commands_win_over_skills_and_other_names_are_unknown() {
        let mut app = app_with_skills();
        app.skills[0].name = "tools".into();
        submit_input(&mut app, "/tools").await;
        submit_input(&mut app, "/review").await;
        assert!(app.agent_task.is_none());
        assert!(shown(&app)[0].contains("Available tools"));
        assert!(shown(&app)[1].contains("Unknown command: /review"));
    }

    #[tokio::test]
    async fn nothing_from_a_cancelled_run_arrives_later() {
        let mut app = app();
        app.running = true;
        let run = app.event_tx.clone();
        run.send(text("before")).unwrap();
        cancel_run(&mut app);
        assert!(run.send(text("late")).is_err());
        assert!(app.event_rx.try_recv().is_err());
        assert_eq!(shown(&app), ["codey:before", "system:Cancelled."]);
    }

    /// An app whose session is long enough for `/compact`.
    fn app_to_compact(provider: Arc<FakeProvider>) -> App {
        let mut app = app_with(provider);
        let session = app.sessions.current_mut();
        for turn in 1..=10 {
            session.add_user_message(format!("request {turn}"));
            session.add_assistant_message("word ".repeat(1_000));
        }
        app.entries.push(Entry::User("on screen".into()));
        app
    }

    fn contents(app: &App) -> Vec<String> {
        let messages = app.sessions.current().context().messages();
        messages.iter().map(|m| m.content.clone()).collect()
    }

    #[tokio::test]
    async fn compact_shortens_the_session_and_keeps_the_screen() {
        let provider = FakeProvider::replying(r#"{"type":"final","content":"We chose B."}"#);
        let mut app = app_to_compact(provider.clone());
        let before = app.sessions.current().context().estimated_tokens();
        note_undo(app.sessions.current_mut(), "request 10");
        let note = contents(&app).pop().unwrap();

        submit_input(&mut app, "/compact").await;
        assert!(app.compaction.is_some());
        app.input = "next task".into();
        submit_input(&mut app, "next task").await;
        assert!(!app.running && app.input == "next task", "it must wait");
        for _ in 0..500 {
            if collect_compaction(&mut app) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        assert!(app.compaction.is_none());
        assert_eq!(app.status, "ready");

        let after = app.sessions.current().context().estimated_tokens();
        assert!(after < before / 2, "{after} of {before}");
        let contents = contents(&app);
        assert!(contents[0].contains("We chose B."), "{}", contents[0]);
        assert!(contents.contains(&"request 10".to_string()));
        assert_eq!(contents.last(), Some(&note));
        let shown = shown(&app);
        assert_eq!(shown[0], "user:on screen");
        assert!(shown.last().unwrap().contains(&format!("to ~{after} ")));
        assert!(!shown.iter().any(|entry| entry.contains("We chose B.")));
        assert_eq!(provider.requests.lock().unwrap().len(), 1);

        // Side questions know what was compacted.
        assert!(transcript(&app)[0].contains("We chose B."));
    }

    #[tokio::test]
    async fn compact_says_if_there_is_nothing_to_do() {
        let provider = FakeProvider::replying("unused");
        let mut app = app_with(provider.clone());
        app.sessions.current_mut().add_user_message("hello");
        submit_input(&mut app, "/compact").await;
        while !collect_compaction(&mut app) {
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        assert!(shown(&app)[0].contains("nothing worth compacting"));
        assert_eq!(contents(&app), ["hello"]);
        assert!(provider.requests.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn cancelling_compact_leaves_the_session_as_it_was() {
        for with_key in [true, false] {
            // This provider never answers.
            let provider = Arc::new(FakeProvider::default());
            let mut app = app_to_compact(provider.clone());
            let before = contents(&app);
            submit_input(&mut app, "/compact").await;
            while provider.requests.lock().unwrap().is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(2)).await;
            }
            assert!(!collect_compaction(&mut app), "the model is still writing");

            if with_key {
                let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
                assert!(!handle_key(&mut app, ctrl_c, Instant::now()));
            } else {
                submit_input(&mut app, "/cancel").await;
            }
            assert!(app.compaction.is_none() && !app.should_quit);
            assert!(!collect_compaction(&mut app));
            assert_eq!(contents(&app), before);
            assert_eq!(app.status, "ready");
            // The task holds the provider until it is gone.
            while Arc::strong_count(&provider) > 2 {
                tokio::time::sleep(std::time::Duration::from_millis(2)).await;
            }
        }
    }
}
