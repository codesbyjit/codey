use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use serde_json::{json, Value};
use tokio::sync::{mpsc, OwnedMutexGuard};

use super::checkpoint::{self, copy::WorkCopy, HISTORY_DIR};
use super::{
    prompt, run_agent, AgentEvent, EventSink, Session, SubagentEvent, SubagentStatus, DELEGATE_TOOL,
};
use crate::config::ConfirmationMode;
use crate::provider::Provider;

pub const MAX_SUBAGENT_DEPTH: usize = 4;
pub const MAX_SUBAGENTS: usize = 8;

const READ_ONLY_TOOLS: &[&str] = &["read_file", "list_files", "search_files"];

#[derive(Debug, Clone)]
pub struct SubagentDef {
    pub name: &'static str,
    pub purpose: &'static str,
    pub persona: &'static str,
    pub allowed_tools: &'static [&'static str],
}

impl SubagentDef {
    /// The tools it gets. `read_only` takes away all that can change something.
    fn tools(&self, read_only: bool) -> Vec<String> {
        let allowed = self.allowed_tools.iter();
        allowed
            .filter(|tool| !read_only || READ_ONLY_TOOLS.contains(tool))
            .map(|tool| tool.to_string())
            .collect()
    }

    fn is_read_only(&self) -> bool {
        self.tools(true).len() == self.allowed_tools.len()
    }

    /// Whether it can work in a copy of the workspace. A shell can't: it needs ignored
    /// files such as `target/` and `node_modules`, and could leave the copy.
    fn can_use_copy(&self) -> bool {
        !self.allowed_tools.contains(&"run_command")
    }
}

pub fn builtin_subagents() -> Vec<SubagentDef> {
    vec![
        SubagentDef {
            name: "explorer",
            purpose: "Explore and understand the codebase using read-only tools.",
            persona: "You are the Explorer subagent. Investigate the codebase and report findings. Use read_file, list_files, and search_files only. Do not modify anything. Be thorough and cite file paths and line numbers.",
            allowed_tools: READ_ONLY_TOOLS,
        },
        SubagentDef {
            name: "coder",
            purpose: "Implement changes using read and write tools.",
            persona: "You are the Coder subagent. Implement the requested change precisely. Prefer targeted edits. Use tools to read before writing. Return a concise summary of what you changed.",
            allowed_tools: &["read_file", "list_files", "search_files", "write_file", "edit_file"],
        },
        SubagentDef {
            name: "reviewer",
            purpose: "Review code and changes for correctness and style.",
            persona: "You are the Reviewer subagent. Read the relevant code and review it for bugs, security issues, and style problems. Report a prioritized list of findings with file:line references. Do not modify files.",
            allowed_tools: READ_ONLY_TOOLS,
        },
        SubagentDef {
            name: "tester",
            purpose: "Run tests and report results.",
            persona: "You are the Tester subagent. Run the relevant test commands and report pass/fail results and any errors. Use read-only and shell tools. Summarize clearly.",
            allowed_tools: &["read_file", "list_files", "search_files", "run_command"],
        },
    ]
}

pub fn delegate_definition() -> crate::provider::ToolDefinition {
    crate::provider::ToolDefinition {
        name: DELEGATE_TOOL.to_string(),
        description: "Delegate a specialized task to a subagent (explorer, coder, reviewer, tester). Returns the subagent's findings, and which files a coder changed.".to_string(),
        parameters: json!({
            "type": "object",
            "properties": {
                "agent": {"type": "string", "description": "Subagent name: explorer, coder, reviewer, or tester"},
                "task": {"type": "string", "description": "The task to delegate. The subagent doesn't see this conversation."},
                "read_only": {"type": "boolean", "description": "Give the subagent no tool that writes files or runs commands. Explorer and reviewer never have one.", "default": false}
            },
            "required": ["agent", "task"]
        }),
    }
}

/// The arguments of a `delegate_subagent` call.
#[derive(Debug, Clone)]
pub struct Delegation {
    pub def: SubagentDef,
    pub task: String,
    pub read_only: bool,
}

impl Delegation {
    pub fn parse(arguments: &Value) -> Result<Self, String> {
        let text = |name: &str| arguments.get(name).and_then(Value::as_str);
        let (Some(agent), Some(task)) = (text("agent"), text("task")) else {
            return Err("delegate_subagent requires `agent` and `task` arguments.".into());
        };
        let def = builtin_subagents()
            .into_iter()
            .find(|def| def.name == agent)
            .ok_or_else(|| format!("Unknown subagent `{agent}`."))?;
        // Some reply formats turn every value into text. Anything unclear is read-only.
        let asked = match arguments.get("read_only") {
            None | Some(Value::Null | Value::Bool(false)) => false,
            Some(Value::String(text)) => !text.trim().eq_ignore_ascii_case("false"),
            Some(_) => true,
        };
        Ok(Self {
            read_only: asked || def.is_read_only(),
            task: task.to_string(),
            def,
        })
    }
}

/// Whether a `delegate_subagent` call with these arguments can't change anything. False if
/// the arguments are wrong.
pub fn is_read_only(arguments: &Value) -> bool {
    Delegation::parse(arguments).is_ok_and(|delegation| delegation.read_only)
}

/// Whether a tool call can't change anything, so that it can run at the same time as others.
pub fn is_read_only_call(tool: &str, arguments: &Value) -> bool {
    READ_ONLY_TOOLS.contains(&tool) || tool == DELEGATE_TOOL && is_read_only(arguments)
}

/// One of the places for subagents that work at the same time.
struct Slot(Arc<AtomicUsize>);

impl Slot {
    fn take(active: &Arc<AtomicUsize>) -> Result<Self, String> {
        active
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                (n < MAX_SUBAGENTS).then_some(n + 1)
            })
            .map(|_| Self(active.clone()))
            .map_err(|_| format!("Maximum concurrent subagents ({MAX_SUBAGENTS}) reached."))
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

type Lease = OwnedMutexGuard<()>;

/// Waits until no other subagent writes to this workspace, merges included.
async fn lease(workspace: &Path) -> Lease {
    static LEASES: Mutex<Option<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>> = Mutex::new(None);
    let workspace = workspace
        .canonicalize()
        .unwrap_or_else(|_| workspace.to_path_buf());
    let lock = {
        let mut leases = LEASES.lock().unwrap_or_else(PoisonError::into_inner);
        let leases = leases.get_or_insert_default();
        leases.entry(workspace).or_default().clone()
    };
    lock.lock_owned().await
}

/// What a subagent takes over from the run that starts it.
#[derive(Clone, Copy)]
pub struct Parent<'a> {
    pub session: &'a Session,
    pub provider: &'a Arc<dyn Provider>,
    pub events: &'a EventSink,
    pub confirmation_mode: ConfirmationMode,
    pub headless: bool,
    pub depth: usize,
    pub active: &'a Arc<AtomicUsize>,
}

/// A subagent's session and its identity. Dropping it before `end`, as cancelling a run
/// does, still saves the session and reports the end.
struct Run {
    session: Session,
    id: String,
    events: EventSink,
}

impl Run {
    fn start(parent: Parent, delegation: &Delegation, call: &str) -> Self {
        let Delegation {
            def,
            task,
            read_only,
        } = delegation;
        let session = parent.session.for_subagent(def.name, task, *read_only);
        let info = session.subagent().cloned();
        let run = Self {
            id: info.as_ref().map(|i| i.id.clone()).unwrap_or_default(),
            events: parent.events.clone(),
            session,
        };
        if let Some(info) = info {
            run.send(SubagentEvent::Started {
                info,
                call: call.to_string(),
                file: run.session.file(),
            });
        }
        run
    }

    fn send(&self, event: SubagentEvent) {
        let _ = self.events.send(AgentEvent::Subagent {
            id: self.id.clone(),
            event,
        });
    }

    fn set_changes(&mut self, changes: Option<String>) {
        if let Some(info) = self.session.subagent_mut() {
            info.changes = changes;
        }
    }

    fn end(&mut self, status: SubagentStatus) {
        let info = self.session.subagent_mut().map(|info| {
            info.status = status;
            info.clone()
        });
        save(&mut self.session, &self.events);
        if let Some(info) = info {
            self.send(SubagentEvent::Ended(info));
        }
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        if self.session.subagent().is_some_and(|i| !i.status.is_over()) {
            self.end(SubagentStatus::Cancelled);
        }
    }
}

fn save(session: &mut Session, events: &EventSink) {
    if let Err(e) = session.save() {
        let _ = events.send(AgentEvent::SaveFailed(format!("{e:#}")));
    }
}

/// Called by the loop before each step. Does nothing for the main agent.
pub(super) fn report_progress(session: &mut Session, events: &EventSink) {
    let Some(id) = session.subagent().map(|info| info.id.clone()) else {
        return;
    };
    save(session, events);
    let tokens = session.context().estimated_tokens();
    let event = SubagentEvent::Tokens(tokens);
    let _ = events.send(AgentEvent::Subagent { id, event });
}

/// How the user and the model can look at changes that were kept.
pub fn show_changes(changes: &str) -> String {
    format!("git --git-dir={HISTORY_DIR}/git show {changes}")
}

/// Runs a subagent and returns its answer for the parent. A `coder` works in its own copy
/// of the workspace, and its changes are merged when it succeeds. All others that can
/// write work in the workspace itself, one at a time. `call` is the ID of the tool call.
pub async fn run_subagent(
    delegation: &Delegation,
    call: &str,
    parent: Parent<'_>,
) -> Result<String, String> {
    let _slot = Slot::take(parent.active)?;
    let def = &delegation.def;
    let main = parent.session.workspace();
    let mut run = Run::start(parent, delegation, call);
    let id = run.id.clone();
    let notice = |text: String| {
        let _ = parent.events.send(AgentEvent::Notice(text));
    };

    let mut copy = None;
    let mut _lease = None;
    if !delegation.read_only {
        if def.can_use_copy() {
            let (main, name) = (main.clone(), id.clone());
            match checkpoint::blocking(move || WorkCopy::create(&main, &name)).await {
                Ok(new) => {
                    run.session.set_copy(new.dir());
                    let changes = new.changes_ref();
                    run.set_changes(Some(changes.clone()));
                    run.send(SubagentEvent::HasCopy { changes });
                    copy = Some(new);
                }
                Err(reason) => notice(format!(
                    "Subagent {id} changes the workspace directly, without a copy of its own: \
                     {reason}."
                )),
            }
        }
        if copy.is_none() {
            let status = AgentEvent::Status("waiting for its turn to write…".into());
            run.send(SubagentEvent::Run(Box::new(status)));
            _lease = Some(lease(&main).await);
        }
    }

    let tools = def.tools(delegation.read_only);
    let system_prompt = system_prompt(delegation, &tools, &run.session, copy.is_some());
    let result = {
        let (events, mut own_events) = mpsc::unbounded_channel();
        let session = &mut run.session;
        let work = async move {
            Box::pin(run_agent(
                session,
                parent.provider,
                &Arc::new(crate::tools::builtin_registry()),
                &system_prompt,
                &events,
                parent.confirmation_mode,
                parent.headless,
                parent.depth + 1,
                parent.active.clone(),
                Some(tools),
            ))
            .await
        };
        // Until `work` drops its end of the channel.
        let forward = async {
            while let Some(event) = own_events.recv().await {
                let event = match event {
                    // Already says who it is from, or doesn't matter.
                    AgentEvent::Subagent { .. } | AgentEvent::SaveFailed(_) => event,
                    event => AgentEvent::Subagent {
                        id: id.clone(),
                        event: SubagentEvent::Run(Box::new(event)),
                    },
                };
                let _ = parent.events.send(event);
            }
        };
        tokio::join!(work, forward).0
    };

    let without_copy = |text: String| match run.session.confine() {
        Some(confine) => confine.without_copy(&text),
        None => text,
    };
    let result = result.map(without_copy).map_err(without_copy);
    let Settled {
        report,
        problem,
        changes,
    } = match copy {
        Some(copy) => settle(copy, &id, result.is_ok(), &main).await,
        None => Settled::default(),
    };
    if let (Some(problem), Some(changes)) = (problem, &changes) {
        let show = show_changes(changes);
        notice(format!("Subagent {id}: {problem} It is kept: {show}"));
    }
    run.set_changes(changes);
    match result {
        Ok(answer) => {
            run.end(SubagentStatus::Done);
            let heading = format!("Subagent {id} is done. {report}");
            Ok(format!("{}\n\n{answer}", heading.trim_end()))
        }
        Err(e) => {
            run.end(SubagentStatus::Failed);
            let text = format!("Subagent {id} failed: {e}\n{report}");
            Err(text.trim_end().to_string())
        }
    }
}

/// What became of a copy.
#[derive(Default)]
struct Settled {
    /// For the model, and the start of what the user sees as the result.
    report: String,
    /// A short sentence for the user on what isn't merged.
    problem: Option<String>,
    /// The ref with the changes, if any of them aren't merged.
    changes: Option<String>,
}

/// Merges a copy or, if the subagent failed, only keeps its changes.
async fn settle(copy: WorkCopy, id: &str, succeeded: bool, main: &Path) -> Settled {
    let changes = copy.changes_ref();
    let show = show_changes(&changes);
    let dir = copy.dir();
    let unmerged = |report: String, problem: String| Settled {
        report,
        problem: Some(problem),
        changes: Some(changes.clone()),
    };
    let nothing = |report: &str| Settled {
        report: report.into(),
        ..Settled::default()
    };
    let lost = |reason: String| {
        let report = format!(
            "Its changes are not merged: {reason}. If it made any, `{show}` shows them, at the \
             latest when the next turn has started. Until then they may still be in {}.",
            dir.display()
        );
        unmerged(report, format!("its work is not merged: {reason}."))
    };
    if !succeeded {
        return match checkpoint::blocking(move || copy.keep()).await {
            Ok(false) => nothing("It had changed no files."),
            Ok(true) => unmerged(
                format!("What it had changed is not merged. To see it: `{show}`"),
                "it failed, so its work is not merged.".into(),
            ),
            Err(reason) => lost(reason),
        };
    }

    let lease = lease(main).await;
    // Tells the merge, which can't be aborted, if this future is dropped.
    let alive = Arc::new(());
    let watch = Arc::downgrade(&alive);
    let merged = checkpoint::blocking(move || {
        let _lease = lease;
        copy.merge(&watch)
    })
    .await;
    drop(alive);
    let merged = match merged {
        Ok(merged) => merged,
        Err(reason) => return lost(reason),
    };
    let mut report = match merged.merged.is_empty() {
        true if merged.conflicts.is_empty() => return nothing("It changed no files."),
        true => "None of its changes were merged into the workspace.".to_string(),
        false => format!("Merged into the workspace: {}.", merged.merged.join(", ")),
    };
    if merged.conflicts.is_empty() {
        return nothing(&report);
    }
    report.push_str("\nNOT merged, and unchanged in the workspace:\n");
    for (path, reason) in &merged.conflicts {
        report.push_str(&format!("- {path}: {reason}\n"));
    }
    report.push_str(&format!(
        "The version of {id} is kept. All its changes: `{show}`. One file: `{show}:PATH`."
    ));
    let paths: Vec<&str> = merged.conflicts.iter().map(|(p, _)| p.as_str()).collect();
    let problem = format!("its version of {} is not merged.", paths.join(", "));
    unmerged(report, problem)
}

fn system_prompt(
    delegation: &Delegation,
    tools: &[String],
    session: &Session,
    is_copy: bool,
) -> String {
    let mut prompt = format!(
        "{}\n\nYOUR ROLE:\n{}\n\nOnly use these tools: {}.",
        prompt::base_persona(),
        delegation.def.persona,
        tools.join(", ")
    );
    if delegation.read_only && !delegation.def.is_read_only() {
        prompt.push_str(
            " This task is read-only: you can't change files or run commands. Report what you \
             find, and what you would do.",
        );
    }
    prompt.push_str(&format!(
        "\n\nYour workspace is {}. Use paths relative to it.",
        session.workspace().display()
    ));
    if is_copy {
        prompt.push_str(
            " It is your own copy of the user's workspace, without the files that git ignores. \
             Your changes in it are merged into the original when you give your final answer. \
             You can't change files outside of it.",
        );
    }
    prompt
}

#[cfg(all(test, unix))]
mod tests {
    use super::super::checkpoint::tests::Dir;
    use super::super::checkpoint::{begin, diff, Turn};
    use super::*;
    use crate::agent::ApprovalReply;
    use crate::provider::{
        CompletionRequest, CompletionResult, DeltaSink, FinishDecision, ProviderError,
    };
    use std::collections::VecDeque;
    use std::time::Duration;
    use tokio::sync::mpsc::UnboundedReceiver;

    /// What the model replies in a conversation.
    enum Reply {
        Do(&'static str, Value),
        Say(&'static str),
        /// Waits until two subagents are at work before the next reply.
        Meet,
        /// Never answers.
        Hang,
    }
    use Reply::{Do, Hang, Meet, Say};

    /// Follows a script for each task, so that it can serve several subagents at once.
    #[derive(Default)]
    struct Scripts {
        replies: Mutex<HashMap<String, VecDeque<Reply>>>,
        requests: Mutex<Vec<CompletionRequest>>,
        /// The conversations that are open, and the most there were at once.
        open: Mutex<(usize, usize)>,
    }

    impl Scripts {
        fn add(&self, task: &str, replies: impl IntoIterator<Item = Reply>) {
            let replies = replies.into_iter().collect();
            self.replies.lock().unwrap().insert(task.into(), replies);
        }

        fn most_open(&self) -> usize {
            self.open.lock().unwrap().1
        }
    }

    #[async_trait::async_trait]
    impl Provider for Scripts {
        fn name(&self) -> &str {
            "scripts"
        }
        fn model(&self) -> &str {
            "scripts"
        }
        async fn complete(
            &self,
            request: CompletionRequest,
        ) -> Result<CompletionResult, ProviderError> {
            let task = request.messages[1].content.clone();
            if request.messages.len() == 2 {
                let mut open = self.open.lock().unwrap();
                open.0 += 1;
                open.1 = open.1.max(open.0);
            }
            self.requests.lock().unwrap().push(request);
            // Lets the others get ahead.
            tokio::time::sleep(Duration::from_millis(10)).await;
            let next = || {
                let mut replies = self.replies.lock().unwrap();
                replies.get_mut(&task).and_then(VecDeque::pop_front)
            };
            let mut reply = next();
            if matches!(reply, Some(Meet)) {
                while self.most_open() < 2 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                reply = next();
            }
            let decision = match reply {
                Some(Do(name, arguments)) => FinishDecision::ToolCall {
                    name: name.into(),
                    arguments,
                },
                Some(Hang | Meet) => std::future::pending().await,
                Some(Say(text)) => {
                    self.open.lock().unwrap().0 -= 1;
                    FinishDecision::Final(text.into())
                }
                None => {
                    self.open.lock().unwrap().0 -= 1;
                    return Err(ProviderError::Transport("no reply".into()));
                }
            };
            let raw = String::new();
            Ok(CompletionResult { decision, raw })
        }
        async fn stream(
            &self,
            request: CompletionRequest,
            _: DeltaSink,
        ) -> Result<CompletionResult, ProviderError> {
            self.complete(request).await
        }
    }

    fn write(path: &str, content: &str) -> Reply {
        Do("write_file", json!({"path": path, "content": content}))
    }

    /// A workspace, a session in it, and a model.
    struct Fixture {
        ws: Dir,
        /// Holds the saved sessions.
        data: Dir,
        session: Session,
        scripts: Arc<Scripts>,
        provider: Arc<dyn Provider>,
        active: Arc<AtomicUsize>,
        events: EventSink,
        sent: UnboundedReceiver<AgentEvent>,
        mode: ConfirmationMode,
        headless: bool,
    }

    impl Fixture {
        fn new() -> Self {
            let (ws, data) = (Dir::new(), Dir::new());
            let mut session = Session::new();
            session.set_workspace(&ws.0);
            session.set_store(&data.0);
            let scripts = Arc::new(Scripts::default());
            let (events, sent) = mpsc::unbounded_channel();
            Self {
                ws,
                data,
                session,
                provider: scripts.clone(),
                scripts,
                active: Arc::default(),
                events,
                sent,
                mode: ConfirmationMode::Manual,
                headless: true,
            }
        }

        fn turn(&self) -> Turn {
            begin(&self.ws.0, "the turn").unwrap()
        }

        async fn delegate(&self, arguments: Value) -> Result<String, String> {
            let parent = Parent {
                session: &self.session,
                provider: &self.provider,
                events: &self.events,
                confirmation_mode: self.mode,
                headless: self.headless,
                depth: 0,
                active: &self.active,
            };
            run_subagent(&Delegation::parse(&arguments)?, "call", parent).await
        }

        async fn run(&self, agent: &str, task: &str) -> Result<String, String> {
            self.delegate(json!({"agent": agent, "task": task})).await
        }

        fn events(&mut self) -> Vec<AgentEvent> {
            std::iter::from_fn(|| self.sent.try_recv().ok()).collect()
        }

        fn notices(&mut self) -> Vec<String> {
            let events = self.events().into_iter();
            events
                .filter_map(|event| match event {
                    AgentEvent::Notice(text) => Some(text),
                    _ => None,
                })
                .collect()
        }

        fn copies(&self) -> usize {
            let copies = self.ws.0.join(HISTORY_DIR).join("copies");
            std::fs::read_dir(copies).map_or(0, |entries| entries.count())
        }

        /// The changes of a subagent as the command it was told shows them.
        fn shown(&self, text: &str) -> String {
            let command = text.split('`').find(|part| part.starts_with("git "));
            let mut words = command.expect(text).split(' ');
            let out = std::process::Command::new(words.next().unwrap())
                .args(words)
                .current_dir(&self.ws.0)
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            String::from_utf8(out.stdout).unwrap()
        }
    }

    #[tokio::test]
    async fn a_coders_changes_belong_to_the_turn() {
        let mut f = Fixture::new();
        f.ws.write("src/a.rs", "old");
        let turn = f.turn();
        f.ws.write("src/a.rs", "edited earlier in the turn");
        let read = Do("read_file", json!({"path": "src/a.rs"}));
        let main_path = f.ws.0.join("src/new.rs");
        f.scripts.add(
            "go",
            [
                read,
                write("src/a.rs", "new"),
                write(main_path.to_str().unwrap(), "made"),
                Say("Changed it."),
            ],
        );
        let answer = f.run("coder", "go").await.unwrap();
        assert!(answer.contains("src/a.rs, src/new.rs"), "{answer}");
        assert!(answer.ends_with("\n\nChanged it."), "{answer}");
        assert_eq!(f.ws.read("src/a.rs").unwrap(), "new");
        assert_eq!(f.ws.read("src/new.rs").unwrap(), "made");
        assert_eq!(f.copies(), 0);
        assert!(f.notices().is_empty());
        {
            let requests = f.scripts.requests.lock().unwrap();
            let last = &requests.last().unwrap().messages;
            assert!(last[2].content.contains("edited earlier"), "{last:?}");
            assert!(last[0].content.contains("/.codey/history/copies/"));
        }

        turn.finish().unwrap();
        assert!(diff(&f.ws.0).unwrap().contains("src/new.rs"));
        f.ws.undo();
        assert_eq!(f.ws.read("src/a.rs").unwrap(), "old");
        assert_eq!(f.ws.read("src/new.rs"), None);
    }

    #[tokio::test]
    async fn two_coders_at_once_do_not_overwrite_each_other() {
        let mut f = Fixture::new();
        f.ws.write("shared", "1\n2\n3\n4\n5\n6\n7\n");
        f.ws.write("fought", "old\n");
        let turn = f.turn();
        let script = |name: &'static str, shared: &str| {
            [
                Meet,
                write("shared", shared),
                write(name, name),
                write("fought", name),
                Say("ok"),
            ]
        };
        f.scripts
            .add("one", script("one", "ONE\n2\n3\n4\n5\n6\n7\n"));
        f.scripts
            .add("two", script("two", "1\n2\n3\n4\n5\n6\nTWO\n"));
        let (one, two) = tokio::join!(f.run("coder", "one"), f.run("coder", "two"));
        let answers = [one.unwrap(), two.unwrap()];

        assert_eq!(f.ws.read("shared").unwrap(), "ONE\n2\n3\n4\n5\n6\nTWO\n");
        assert_eq!(f.ws.read("one").unwrap(), "one");
        assert_eq!(f.ws.read("two").unwrap(), "two");
        // One of them won, and the other one's version is kept.
        let winner = f.ws.read("fought").unwrap();
        let (lost, loser) = match winner.as_str() {
            "one" => (&answers[1], "two"),
            "two" => (&answers[0], "one"),
            other => panic!("{other}"),
        };
        assert!(lost.contains("- fought: it was changed"), "{lost}");
        assert!(f.shown(lost).contains(&format!("+{loser}")));
        let notices = f.notices();
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(notices[0].contains("version of fought is not merged"));
        turn.finish().unwrap();
        f.ws.undo();
        assert_eq!(f.ws.read("fought").unwrap(), "old\n");
        assert_eq!(f.ws.read("one"), None);
    }

    #[tokio::test]
    async fn an_ignored_file_is_never_overwritten() {
        let mut f = Fixture::new();
        f.ws.write(".gitignore", ".env\n");
        f.ws.write(".env", "SECRET");
        let _turn = f.turn();
        let script = [write(".env", "FAKE"), write("a", "a"), Say("ok")];
        f.scripts.add("go", script);
        let answer = f.run("coder", "go").await.unwrap();
        assert_eq!(f.ws.read(".env").unwrap(), "SECRET");
        assert_eq!(f.ws.read("a").unwrap(), "a", "the rest is merged");
        assert!(answer.contains("- .env: "), "{answer}");
        assert!(f.shown(&answer).contains("+FAKE"));
        let runs = f.session.subagent_runs();
        assert!(runs[0].info.changes.is_some());
        assert_eq!(f.notices().len(), 1);
    }

    #[tokio::test]
    async fn a_failed_coders_changes_are_kept_but_not_merged() {
        let mut f = Fixture::new();
        f.ws.write("a", "old\n");
        let _turn = f.turn();
        f.scripts.add("go", [write("a", "half done\n")]);
        let error = f.run("coder", "go").await.unwrap_err();
        assert_eq!(f.ws.read("a").unwrap(), "old\n");
        assert_eq!(f.copies(), 0);
        assert!(error.contains("no reply"), "{error}");
        assert!(f.shown(&error).contains("+half done"));
        assert_eq!(f.notices().len(), 1);
        let info = &f.session.subagent_runs()[0].info;
        assert_eq!(info.status, SubagentStatus::Failed);

        // Without changes there is nothing to tell the user.
        f.scripts.add("nothing", []);
        let error = f.run("coder", "nothing").await.unwrap_err();
        assert!(error.contains("no files"), "{error}");
        assert!(f.notices().is_empty());
    }

    #[tokio::test]
    async fn a_cancelled_subagent_is_saved() {
        let mut f = Fixture::new();
        f.ws.write("a", "old\n");
        let _turn = f.turn();
        f.scripts.add("go", [write("a", "half done\n"), Hang]);
        tokio::select! {
            _ = f.run("coder", "go") => panic!("it can't end"),
            _ = async {
                while f.scripts.requests.lock().unwrap().len() < 2 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                // It is on disk while it runs.
                let runs = f.session.subagent_runs();
                assert_eq!(runs[0].info.status, SubagentStatus::Running);
                let saved = std::fs::read_to_string(&runs[0].file).unwrap();
                assert!(saved.contains("write_file") && saved.contains(f.session.id()));
            } => {}
        }
        assert_eq!(f.active.load(Ordering::SeqCst), 0);
        let info = f.session.subagent_runs()[0].info.clone();
        assert_eq!(info.status, SubagentStatus::Cancelled);
        let last = f.events().pop();
        assert!(
            matches!(&last, Some(AgentEvent::Subagent { event: SubagentEvent::Ended(end), .. }) if *end == info),
            "{last:?}"
        );
        for _ in 0..1000 {
            if f.copies() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(f.copies(), 0);
        assert_eq!(f.ws.read("a").unwrap(), "old\n");
        let show = format!("`{}`", show_changes(&info.changes.unwrap()));
        assert!(f.shown(&show).contains("+half done"));
    }

    #[tokio::test]
    async fn a_coder_cannot_write_outside_of_its_copy() {
        let mut f = Fixture::new();
        // Not even in the mode that never asks.
        f.mode = ConfirmationMode::AutoAll;
        f.headless = false;
        f.ws.write("src/a.rs", "old");
        let absolute = f.ws.0.join("src");
        std::os::unix::fs::symlink(&absolute, f.ws.0.join("link")).unwrap();
        let outside = f.data.0.join("outside");
        let _turn = f.turn();
        let edit = json!({"path": absolute.join("a.rs"), "old_string": "old", "new_string": "new"});
        f.scripts.add(
            "go",
            [
                Do("edit_file", edit),
                write("link/b.rs", "b"),
                write("../../../../src/c.rs", "c"),
                write(outside.to_str().unwrap(), "x"),
                write("../../turns/x", "x"),
                Hang,
            ],
        );
        let before = f.ws.state("");
        tokio::select! {
            _ = f.run("coder", "go") => panic!("it can't end"),
            _ = async {
                while f.scripts.requests.lock().unwrap().len() < 6 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                assert_eq!(f.ws.state(""), before);
                assert!(!outside.exists());
                assert!(!f.ws.0.join(HISTORY_DIR).join("turns/x").exists());
                let copies = f.ws.0.join(HISTORY_DIR).join("copies");
                let dirs = std::fs::read_dir(copies).unwrap().flatten();
                let copy = dirs.map(|e| e.path()).find(|path| path.is_dir()).unwrap();
                let read = |path: &str| std::fs::read_to_string(copy.join(path)).unwrap();
                assert_eq!(read("src/a.rs"), "new");
                assert_eq!(read("src/b.rs"), "b");
                assert_eq!(read("src/c.rs"), "c");
            } => {}
        }
        let requests = f.scripts.requests.lock().unwrap();
        let results = &requests.last().unwrap().messages[2..];
        let failed = |i: usize| results[i].content.contains(" failed:\n");
        assert_eq!(
            [0, 1, 2, 3, 4].map(failed),
            [false, false, false, true, true]
        );
        assert!(results[3].content.contains("say so in your final answer"));
    }

    #[tokio::test]
    async fn prompts_are_about_the_path_in_the_copy() {
        let mut f = Fixture::new();
        f.headless = false;
        f.ws.write("a", "old");
        let _turn = f.turn();
        let main_path = f.ws.0.join("a");
        let script = [write(main_path.to_str().unwrap(), "new"), Say("ok")];
        f.scripts.add("go", script);
        let mut sent = std::mem::replace(&mut f.sent, mpsc::unbounded_channel().1);
        let user = async {
            while let Some(event) = sent.recv().await {
                let AgentEvent::Subagent { event, .. } = event else {
                    panic!("without an identity: {event:?}");
                };
                let SubagentEvent::Run(event) = event else {
                    continue;
                };
                if let AgentEvent::PermissionRequest {
                    description,
                    responder,
                } = *event
                {
                    responder.send(ApprovalReply::AllowOnce).unwrap();
                    return description;
                }
            }
            panic!("no prompt");
        };
        let (answer, prompt) = tokio::join!(f.run("coder", "go"), user);
        answer.unwrap();
        assert!(prompt.contains("/.codey/history/copies/"), "{prompt}");
        assert!(prompt.contains("anywhere in the workspace"), "{prompt}");
        assert_eq!(f.ws.read("a").unwrap(), "new");
    }

    /// Fails if another command that also uses `busy` runs at the same time.
    fn exclusive(name: &str) -> Reply {
        let command = format!("mkdir busy && sleep 0.05 && rmdir busy && touch {name}");
        Do("run_command", json!({"command": command}))
    }

    #[tokio::test]
    async fn only_one_writer_at_a_time_works_in_the_workspace() {
        let f = Fixture::new();
        let _turn = f.turn();
        for name in ["one", "two", "three"] {
            f.scripts
                .add(name, [exclusive(name), exclusive(name), Say("ok")]);
        }
        f.scripts.add("coder", [write("coded", "x"), Say("ok")]);
        f.scripts.add("look", [Say("ok")]);
        let results = tokio::join!(
            f.run("tester", "one"),
            f.run("tester", "two"),
            f.run("tester", "three"),
            f.run("coder", "coder"),
            f.run("explorer", "look"),
        );
        for result in [results.0, results.1, results.2, results.3, results.4] {
            result.unwrap();
        }
        for name in ["one", "two", "three", "coded"] {
            assert!(f.ws.read(name).is_some(), "{name}");
        }
        for request in f.scripts.requests.lock().unwrap().iter() {
            for message in &request.messages {
                assert!(!message.content.contains("mkdir: "), "{}", message.content);
            }
        }
    }

    #[tokio::test]
    async fn a_merge_waits_for_the_one_who_works_in_the_workspace() {
        let f = Fixture::new();
        let _turn = f.turn();
        f.scripts.add("go", [write("a", "a"), Say("ok")]);
        let held = lease(&f.ws.0).await;
        let (answer, ()) = tokio::join!(f.run("coder", "go"), async {
            while f.scripts.requests.lock().unwrap().len() < 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(f.ws.read("a"), None);
            drop(held);
        });
        answer.unwrap();
        assert_eq!(f.ws.read("a").unwrap(), "a");
    }

    #[tokio::test]
    async fn without_a_checkpoint_coders_take_turns_in_the_workspace() {
        let mut f = Fixture::new();
        for name in ["one", "two"] {
            f.scripts.add(name, [write(name, name), Say("ok")]);
        }
        let (one, two) = tokio::join!(f.run("coder", "one"), f.run("coder", "two"));
        assert!(one.is_ok() && two.is_ok());
        assert_eq!(f.scripts.most_open(), 1);
        assert_eq!(
            f.ws.read("one").unwrap() + &f.ws.read("two").unwrap(),
            "onetwo"
        );
        let notices = f.notices();
        assert_eq!(notices.len(), 2);
        assert!(notices[0].contains("no checkpoint"), "{notices:?}");
    }

    #[test]
    fn delegations_know_whether_they_are_read_only() {
        for (agent, read_only, expected) in [
            ("explorer", json!(null), true),
            ("explorer", json!(false), true),
            ("reviewer", json!(false), true),
            ("coder", json!(null), false),
            ("coder", json!(false), false),
            ("coder", json!("False"), false),
            ("coder", json!(true), true),
            ("tester", json!("true"), true),
            ("tester", json!("yes"), true),
            ("tester", json!(1), true),
            ("tester", json!(null), false),
            ("nobody", json!(true), false),
        ] {
            let arguments = json!({"agent": agent, "task": "t", "read_only": read_only});
            assert_eq!(is_read_only(&arguments), expected, "{arguments}");
        }
        assert!(!is_read_only(&json!({"agent": "tester", "task": "t"})));
        assert!(!is_read_only(&json!({"agent": "explorer"})));
    }

    #[tokio::test]
    async fn a_read_only_subagent_has_no_other_tools() {
        let f = Fixture::new();
        f.ws.write("a", "old");
        let _turn = f.turn();
        let tools = || {
            [
                write("a", "new"),
                Do("run_command", json!({"command": "echo new > a"})),
                Do(DELEGATE_TOOL, json!({"agent": "coder", "task": "go"})),
                Do("read_file", json!({"path": "a"})),
                Say("ok"),
            ]
        };
        for agent in ["explorer", "reviewer", "coder", "tester"] {
            f.scripts.add(agent, tools());
            let arguments = json!({"agent": agent, "task": agent, "read_only": true});
            f.delegate(arguments).await.unwrap();
            assert_eq!(f.ws.read("a").unwrap(), "old");
            let requests = f.scripts.requests.lock().unwrap();
            let messages = &requests.last().unwrap().messages;
            let permitted: Vec<bool> = messages[2..]
                .iter()
                .map(|m| !m.content.contains("not permitted"))
                .collect();
            assert_eq!(permitted, [false, false, false, true], "{agent}");
        }
    }

    #[tokio::test]
    async fn no_subagent_can_delegate() {
        let f = Fixture::new();
        let _turn = f.turn();
        let delegate = || Do(DELEGATE_TOOL, json!({"agent": "explorer", "task": "x"}));
        for agent in ["coder", "tester"] {
            f.scripts.add(agent, [delegate(), Say("ok")]);
            f.run(agent, agent).await.unwrap();
        }
        assert_eq!(f.scripts.requests.lock().unwrap().len(), 4);
        assert_eq!(f.session.subagent_runs().len(), 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_limit_holds_when_all_start_at_once() {
        let f = Arc::new(Fixture::new());
        let tasks: Vec<_> = (0..20)
            .map(|i| {
                let f = f.clone();
                f.scripts.add(&i.to_string(), [Hang]);
                tokio::spawn(async move { f.run("explorer", &i.to_string()).await })
            })
            .collect();
        for _ in 0..1000 {
            if f.scripts.requests.lock().unwrap().len() == MAX_SUBAGENTS {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let mut refused = 0;
        for task in tasks {
            if !task.is_finished() {
                task.abort();
                continue;
            }
            let error = task.await.unwrap().unwrap_err();
            assert!(error.contains("Maximum concurrent"), "{error}");
            refused += 1;
        }
        assert_eq!(refused, 20 - MAX_SUBAGENTS);
        for _ in 0..1000 {
            if f.active.load(Ordering::SeqCst) == 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("a slot was lost");
    }

    #[tokio::test]
    async fn every_event_says_which_subagent_it_is_from() {
        let mut f = Fixture::new();
        let _turn = f.turn();
        for task in ["one", "two"] {
            let read = Do("list_files", json!({"path": "."}));
            f.scripts.add(task, [read, Say("found it")]);
        }
        let (one, two) = tokio::join!(f.run("explorer", "one"), f.run("explorer", "two"));
        let answers = one.unwrap() + &two.unwrap();
        let mut by_agent: HashMap<String, Vec<SubagentEvent>> = HashMap::new();
        for event in f.events() {
            let AgentEvent::Subagent { id, event } = event else {
                panic!("without an identity: {event:?}");
            };
            by_agent.entry(id).or_default().push(event);
        }
        assert_eq!(by_agent.len(), 2);
        for (id, events) in by_agent {
            assert!(answers.contains(&id));
            let Some(SubagentEvent::Started { info, call, file }) = events.first() else {
                panic!("{events:?}");
            };
            assert_eq!((&info.id, call.as_str()), (&id, "call"));
            assert!(file.as_ref().unwrap().exists());
            let Some(SubagentEvent::Ended(end)) = events.last() else {
                panic!("{events:?}");
            };
            assert_eq!(end.status, SubagentStatus::Done);
            let has = |found: fn(&AgentEvent) -> bool| {
                let run = |e: &SubagentEvent| matches!(e, SubagentEvent::Run(e) if found(e));
                events.iter().any(run)
            };
            assert!(has(|e| matches!(e, AgentEvent::Finished(_))));
            assert!(has(|e| matches!(e, AgentEvent::ToolCall { .. })));
            let tokens = events.iter().filter_map(|event| match event {
                SubagentEvent::Tokens(n) => Some(*n),
                _ => None,
            });
            let tokens: Vec<_> = tokens.collect();
            assert!(tokens[0] > 0 && tokens[1] > tokens[0], "{tokens:?}");
        }
    }
}
