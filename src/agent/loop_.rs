use std::any::Any;
use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::sync::atomic::AtomicUsize;
use std::sync::Arc;

use futures::future::BoxFuture;
use futures::{stream, FutureExt, StreamExt};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};
use tokio_util::task::AbortOnDropHandle;

use super::approval::{self, Approval, ApprovalReply};
use super::compact::AutoCompactor;
use super::context::{clip_end, NOTE_PREFIX};
use super::subagent::{self, run_subagent, Delegation, Parent, MAX_SUBAGENT_DEPTH};
use super::{
    next_call_id, summarize_args, AgentEvent, EventSink, Session, DELEGATE_TOOL, MAX_ITERATIONS,
};
use crate::config::ConfirmationMode;
use crate::provider::{
    ChatMessage, CompletionRequest, FinishDecision, Provider, StreamDelta, ToolRequest,
};
use crate::tools::{ToolContext, ToolRegistry};

const MAX_MODEL_RETRIES: usize = 2;

/// The most calls of one reply that are run.
pub const MAX_BATCH_CALLS: usize = 8;

/// The most calls of one run that work at the same time.
const MAX_PARALLEL_CALLS: usize = 4;

/// Goes out with the last request of a run, but not into the session.
const LAST_STEP: &str = "this is your last step, so no more tools will run. Give your final \
     answer now: what you did, what you found, and what is left to do. Reply with \
     {\"type\":\"final\",\"content\":\"your answer here\"}]";

#[allow(clippy::too_many_arguments)]
pub async fn run_agent(
    session: &mut Session,
    provider: &Arc<dyn Provider>,
    registry: &Arc<ToolRegistry>,
    system_prompt: &str,
    events: &EventSink,
    confirmation_mode: ConfirmationMode,
    headless: bool,
    depth: usize,
    active_subagents: Arc<AtomicUsize>,
    allowed_tools: Option<Vec<String>>,
) -> Result<String, String> {
    let calls = Calls {
        provider,
        registry,
        events,
        confirmation_mode,
        headless,
        depth,
        active: &active_subagents,
        allowed: allowed_tools.as_deref(),
        context: ToolContext::new(session.workspace()),
    };

    let mut tool_defs = registry.definitions();
    if depth == 0 {
        tool_defs.push(subagent::delegate_definition());
    }

    let request_tools = tool_defs;

    let mut compactor = AutoCompactor::new(provider.clone(), system_prompt, depth);

    let mut iteration = 0usize;
    let mut attempt = 0usize;
    loop {
        iteration += 1;
        attempt += 1;
        let last_step = iteration >= MAX_ITERATIONS;

        compactor.run_if_due(session, events).await;
        subagent::report_progress(session, events);

        let _ = events.send(AgentEvent::Status("thinking…".into()));

        let mut messages = vec![ChatMessage::system(system_prompt)];
        messages.extend(session.context().messages().iter().cloned());
        if last_step {
            messages.push(ChatMessage::user(format!("{NOTE_PREFIX}{LAST_STEP}")));
        }

        let req = CompletionRequest {
            model: session.model().to_string(),
            messages,
            tools: request_tools.clone(),
            temperature: 0.2,
            max_tokens: None,
        };

        let (delta_tx, mut delta_rx) = mpsc::unbounded_channel::<StreamDelta>();

        let mut streamed_answer = String::new();

        let stream_fut = provider.stream(req.clone(), delta_tx.clone());
        drop(delta_tx);

        let drain_fut = async {
            while let Some(delta) = delta_rx.recv().await {
                match delta {
                    StreamDelta::Text(t) => {
                        streamed_answer.push_str(&t);
                        let _ = events.send(AgentEvent::AssistantText(t));
                    }
                    StreamDelta::Status(s) => {
                        let _ = events.send(AgentEvent::Status(s));
                    }
                }
            }
        };

        let result = tokio::join!(stream_fut, drain_fut).0;

        let decision = match result {
            Ok(completion) => completion.decision,
            Err(e) => {
                let msg = format!("Model error: {e}");

                // Retry once with a nudge before giving up.
                if attempt < MAX_MODEL_RETRIES
                    && (msg.contains("empty response") || msg.contains("unusable"))
                {
                    let _ = events.send(AgentEvent::Status("retrying…".into()));
                    continue;
                }
                let _ = events.send(AgentEvent::Error(msg.clone()));
                return Err(msg);
            }
        };

        match decision {
            FinishDecision::Final(text) => {
                let text = crate::provider::clean_answer(&text);

                if text.trim().is_empty() {
                    if attempt < MAX_MODEL_RETRIES {
                        let _ = events.send(AgentEvent::Status(
                            "model gave no usable answer, retrying…".into(),
                        ));
                        continue;
                    }
                    let msg = "model returned an empty response".to_string();
                    let _ = events.send(AgentEvent::Error(msg.clone()));
                    return Err(msg);
                }
                session.add_assistant_message(text.clone());

                if streamed_answer.trim().is_empty() {
                    let _ = events.send(AgentEvent::AssistantText(text.clone()));
                }
                let _ = events.send(AgentEvent::Finished(text.clone()));
                return Ok(text);
            }

            tools => {
                if !streamed_answer.trim().is_empty() {
                    let _ = events.send(AgentEvent::ClearAssistant);
                }
                if last_step {
                    let msg = format!(
                        "Codey stopped after reaching the maximum of {MAX_ITERATIONS} agent steps."
                    );
                    let _ = events.send(AgentEvent::Error(msg.clone()));
                    return Err(msg);
                }
                let requests = match tools {
                    FinishDecision::ToolCalls(requests) => requests,
                    FinishDecision::ToolCall { name, arguments } => {
                        vec![ToolRequest::new(name, arguments)]
                    }
                    FinishDecision::Final(_) => unreachable!("handled above"),
                };
                calls.run(session, requests).await;
            }
        }
    }
}

type Output = Result<String, String>;

/// One call of a reply.
struct Call {
    id: String,
    request: ToolRequest,
}

impl Call {
    fn is_read_only(&self) -> bool {
        subagent::is_read_only_call(&self.request.name, &self.request.arguments)
    }
}

/// Runs the tool calls of a reply, with all that they need from the run.
struct Calls<'a> {
    provider: &'a Arc<dyn Provider>,
    registry: &'a Arc<ToolRegistry>,
    events: &'a EventSink,
    confirmation_mode: ConfirmationMode,
    headless: bool,
    depth: usize,
    active: &'a Arc<AtomicUsize>,
    allowed: Option<&'a [String]>,
    /// Has the one directory that tools run in and that approvals are decided for.
    context: ToolContext,
}

impl Calls<'_> {
    /// Runs the calls in order and adds one result for each to the session, also in
    /// order. Read-only calls next to each other run at the same time. If any other call
    /// is denied or fails, the ones after it are not run, since they may count on it.
    async fn run(&self, session: &mut Session, requests: Vec<ToolRequest>) {
        let calls = within_limit(requests).into_iter().map(|request| Call {
            id: next_call_id(),
            request,
        });
        let mut calls: Vec<Call> = calls.collect();
        let mut rest = calls.as_mut_slice();
        let mut stopped: Option<String> = None;
        while !rest.is_empty() {
            let reads = rest.iter().take_while(|call| call.is_read_only()).count();
            let (group, later) = rest.split_at_mut(reads.max(1));
            rest = later;
            for call in group.iter() {
                let _ = self.events.send(AgentEvent::ToolCall {
                    id: call.id.clone(),
                    name: call.request.name.clone(),
                    summary: summarize_args(&call.request.arguments),
                });
            }
            let outputs = match (&stopped, group.iter_mut().next()) {
                (Some(reason), _) => group
                    .iter()
                    .map(|call| {
                        let problem = call.request.problem.clone();
                        self.report(call, Err(problem.unwrap_or_else(|| reason.clone())))
                    })
                    .collect(),
                (None, Some(call)) if reads == 0 => vec![self.run_alone(session, call).await],
                _ => self.run_together(session, group).await,
            };
            for (call, output) in group.iter().zip(&outputs) {
                let ToolRequest {
                    name, arguments, ..
                } = &call.request;
                let (text, failed) = match output {
                    Ok(text) => (text, false),
                    Err(text) => (text, true),
                };
                session.add_tool_result(name, arguments, text, failed);
                if reads == 0 && stopped.is_none() && !succeeded(name, output) {
                    stopped = Some(format!(
                        "Not run, because `{name}`, which came before it in the same reply, \
                         didn't succeed. Request it again if it still makes sense."
                    ));
                }
            }
        }
    }

    /// Runs a call that may change something. It runs in the task of the agent itself, so
    /// that nothing goes on after the run was cancelled.
    async fn run_alone(&self, session: &Session, call: &mut Call) -> Output {
        let output = match self.permit(session, call).await {
            Ok(()) if call.request.name == DELEGATE_TOOL => self.delegate(session, call).await,
            Ok(()) => {
                let ToolRequest {
                    name, arguments, ..
                } = &call.request;
                self.registry.execute(name, arguments, &self.context).await
            }
            Err(refusal) => Err(refusal),
        };
        self.report(call, output)
    }

    /// Runs read-only calls at the same time, after asking for all that need approval.
    /// The limit is for this group alone: a subagent's calls have their own, so they
    /// never wait for the place that the subagent itself takes.
    async fn run_together(&self, session: &Session, group: &mut [Call]) -> Vec<Output> {
        let mut outputs: Vec<Option<Output>> = Vec::new();
        for call in group.iter_mut() {
            let refusal = self.permit(session, call).await.err();
            outputs.push(refusal.map(|refusal| self.report(call, Err(refusal))));
        }
        let mut work: Vec<BoxFuture<'_, (usize, Output)>> = Vec::new();
        for (i, call) in group.iter().enumerate() {
            if outputs[i].is_none() {
                work.push(Box::pin(async move { (i, self.read(session, call).await) }));
            }
        }
        let mut work = stream::iter(work).buffer_unordered(MAX_PARALLEL_CALLS);
        while let Some((i, output)) = work.next().await {
            outputs[i] = Some(self.report(&group[i], output));
        }
        let outputs = outputs.into_iter();
        outputs.map(|o| o.expect("every call has ended")).collect()
    }

    /// Runs a read-only call. The file tools block their thread, so they get one that is
    /// there for that. If the run is cancelled, a tool that has started finishes unheard,
    /// and one that hasn't never starts.
    async fn read(&self, session: &Session, call: &Call) -> Output {
        let name = call.request.name.clone();
        if name == DELEGATE_TOOL {
            let work = AssertUnwindSafe(self.delegate(session, call));
            let output = work.catch_unwind().await;
            return output.unwrap_or_else(|panic| Err(crashed(&name, panic.as_ref())));
        }
        let (registry, context) = (self.registry.clone(), self.context.clone());
        let arguments = call.request.arguments.clone();
        let runtime = tokio::runtime::Handle::current();
        let tool = name.clone();
        let work = tokio::task::spawn_blocking(move || {
            runtime.block_on(registry.execute(&tool, &arguments, &context))
        });
        match AbortOnDropHandle::new(work).await {
            Ok(output) => output,
            Err(e) if e.is_panic() => Err(crashed(&name, e.into_panic().as_ref())),
            Err(e) => Err(format!("`{name}` was stopped: {e}")),
        }
    }

    /// Checks whether a call may run, and asks the user if necessary. Returns what to
    /// tell the model if not. The answer holds for the file system as it is now.
    async fn permit(&self, session: &Session, call: &mut Call) -> Result<(), String> {
        let request = &mut call.request;
        if let Some(problem) = &request.problem {
            return Err(problem.clone());
        }
        let name = request.name.as_str();
        if let Some(allowed) = self.allowed {
            if !allowed.contains(&request.name) {
                return Err(format!(
                    "Tool `{name}` is not permitted for this subagent (allowed: {}).",
                    allowed.join(", ")
                ));
            }
        }

        // Before the approval, which has to be about the path that is really used.
        if let Some(confine) = session.confine() {
            request.arguments = confine.arguments(name, &request.arguments)?;
        }
        if self.headless {
            return Ok(());
        }
        let workspace: &Path = &self.context.workspace;
        let approval = approval::decide(
            self.confirmation_mode,
            session.allow_rules(),
            self.registry,
            name,
            &request.arguments,
            workspace,
        );
        if let Approval::Ask(question) = approval {
            match request_permission(self.events, question.description).await {
                ApprovalReply::AllowOnce => {}
                ApprovalReply::AllowForSession => session.allow_rules().allow(question.rule),
                ApprovalReply::Deny => return Err(format!("Permission denied for `{name}`.")),
            }
        }
        Ok(())
    }

    /// Boxed, because a subagent's run comes back to here.
    fn delegate<'a>(&'a self, session: &'a Session, call: &'a Call) -> BoxFuture<'a, Output> {
        let parent = Parent {
            session,
            provider: self.provider,
            events: self.events,
            confirmation_mode: self.confirmation_mode,
            headless: self.headless,
            depth: self.depth,
            active: self.active,
        };
        Box::pin(execute_delegate(&call.request.arguments, &call.id, parent))
    }

    /// Tells the user how a call ended.
    fn report(&self, call: &Call, output: Output) -> Output {
        let (Ok(text) | Err(text)) = &output;
        let _ = self.events.send(AgentEvent::ToolResult {
            id: call.id.clone(),
            name: call.request.name.clone(),
            output: text.clone(),
            is_error: output.is_err(),
        });
        output
    }
}

/// Replaces the calls over the limit by a single one, which tells the model about them.
fn within_limit(mut requests: Vec<ToolRequest>) -> Vec<ToolRequest> {
    if requests.len() <= MAX_BATCH_CALLS {
        return requests;
    }
    let dropped = requests.split_off(MAX_BATCH_CALLS);
    let mut list = String::new();
    for request in dropped.iter().take(MAX_BATCH_CALLS) {
        let arguments = clip_end(&request.arguments.to_string(), 200);
        list.push_str(&format!("\n- {} {arguments}", request.name));
    }
    let more = dropped.len().saturating_sub(MAX_BATCH_CALLS);
    if more > 0 {
        list.push_str(&format!("\n- and {more} more"));
    }
    let problem = format!(
        "one reply can have at most {MAX_BATCH_CALLS} calls. These were left out, so request them \
         again if you still need them:{list}"
    );
    let first = dropped.into_iter().next().expect("there is one");
    let (name, arguments) = (Some(first.name.as_str()), first.arguments);
    requests.push(ToolRequest::unreadable(name, arguments, problem));
    requests
}

/// Whether what comes after this call can count on it. A command that ends with an error
/// is a result like any other for the shell tool.
fn succeeded(name: &str, output: &Output) -> bool {
    match output {
        Ok(text) => name != "run_command" || text.ends_with("exit code: 0"),
        Err(_) => false,
    }
}

fn crashed(name: &str, panic: &(dyn Any + Send)) -> String {
    let text = panic.downcast_ref::<String>().map(String::as_str);
    let text = text.or_else(|| panic.downcast_ref::<&str>().copied());
    format!("`{name}` crashed: {}", text.unwrap_or("unknown reason"))
}

async fn request_permission(events: &EventSink, description: String) -> ApprovalReply {
    let (tx, rx) = oneshot::channel();
    if events
        .send(AgentEvent::PermissionRequest {
            description,
            responder: tx,
        })
        .is_err()
    {
        return ApprovalReply::Deny;
    }
    rx.await.unwrap_or(ApprovalReply::Deny)
}

async fn execute_delegate(
    arguments: &Value,
    call: &str,
    parent: Parent<'_>,
) -> Result<String, String> {
    let delegation = Delegation::parse(arguments)?;
    if parent.depth >= MAX_SUBAGENT_DEPTH {
        return Err(format!(
            "Maximum subagent depth ({MAX_SUBAGENT_DEPTH}) reached; cannot delegate further."
        ));
    }
    let agent = delegation.def.name;
    let status = AgentEvent::Status(format!("delegating to `{agent}`…"));
    let _ = parent.events.send(status);
    run_subagent(&delegation, call, parent).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{CompletionResult, DeltaSink, ProviderError};
    use crate::tools::builtin_registry;
    use serde_json::json;
    use std::collections::VecDeque;
    use std::path::PathBuf;
    use std::sync::Mutex;

    /// Replies with the next scripted decision on each request.
    struct ScriptedProvider(Mutex<VecDeque<FinishDecision>>);

    #[async_trait::async_trait]
    impl Provider for ScriptedProvider {
        fn name(&self) -> &str {
            "scripted"
        }
        fn model(&self) -> &str {
            "scripted"
        }
        async fn complete(&self, _: CompletionRequest) -> Result<CompletionResult, ProviderError> {
            let decision = self.0.lock().unwrap().pop_front().expect("script ran out");
            Ok(CompletionResult {
                decision,
                raw: String::new(),
            })
        }
        async fn stream(
            &self,
            req: CompletionRequest,
            _: DeltaSink,
        ) -> Result<CompletionResult, ProviderError> {
            self.complete(req).await
        }
    }

    fn call(name: &str, arguments: Value) -> FinishDecision {
        FinishDecision::ToolCall {
            name: name.into(),
            arguments,
        }
    }

    fn done() -> FinishDecision {
        FinishDecision::Final("done".into())
    }

    /// Runs the script with the built-in tools, giving `replies` to the prompts in
    /// order. Returns the text of every prompt; an unexpected one is denied.
    async fn run(
        session: &mut Session,
        mode: ConfirmationMode,
        headless: bool,
        script: Vec<FinishDecision>,
        replies: &[ApprovalReply],
    ) -> Vec<String> {
        let provider: Arc<dyn Provider> = Arc::new(ScriptedProvider(Mutex::new(script.into())));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut replies: VecDeque<_> = replies.iter().copied().collect();
        let user = tokio::spawn(async move {
            let mut prompts = Vec::new();
            while let Some(event) = rx.recv().await {
                if let AgentEvent::PermissionRequest {
                    description,
                    responder,
                } = event
                {
                    prompts.push(description);
                    let _ = responder.send(replies.pop_front().unwrap_or(ApprovalReply::Deny));
                }
            }
            prompts
        });
        run_agent(
            session,
            &provider,
            &Arc::new(builtin_registry()),
            "",
            &tx,
            mode,
            headless,
            0,
            Arc::new(AtomicUsize::new(0)),
            None,
        )
        .await
        .unwrap();
        drop(tx);
        user.await.unwrap()
    }

    /// A temporary directory. The workspace is the process's current directory, so
    /// these files are outside it.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("codey-loop-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir.canonicalize().unwrap())
        }

        fn write_call(&self, content: &str) -> FinishDecision {
            call(
                "write_file",
                json!({"path": self.0.join("f").to_str().unwrap(), "content": content}),
            )
        }

        fn content(&self) -> Option<String> {
            std::fs::read_to_string(self.0.join("f")).ok()
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    #[tokio::test]
    async fn denying_a_prompt_prevents_the_write() {
        let dir = TempDir::new();
        let mut session = Session::new();
        let prompts = run(
            &mut session,
            ConfirmationMode::Manual,
            false,
            vec![dir.write_call("one"), done()],
            &[ApprovalReply::Deny],
        )
        .await;
        assert_eq!(prompts.len(), 1);
        assert!(prompts[0].contains(dir.0.join("f").to_str().unwrap()));
        assert_eq!(dir.content(), None);
        let messages = session.context().messages();
        assert!(messages
            .iter()
            .any(|m| m.content.contains("Permission denied")));
    }

    #[tokio::test]
    async fn allowing_once_asks_again_next_time() {
        let dir = TempDir::new();
        let prompts = run(
            &mut Session::new(),
            ConfirmationMode::Manual,
            false,
            vec![dir.write_call("one"), dir.write_call("two"), done()],
            &[ApprovalReply::AllowOnce, ApprovalReply::Deny],
        )
        .await;
        assert_eq!(prompts.len(), 2);
        assert_eq!(dir.content().as_deref(), Some("one"));
    }

    #[tokio::test]
    async fn allowing_for_the_session_stops_later_prompts() {
        let dir = TempDir::new();
        let mut session = Session::new();
        let script = vec![dir.write_call("one"), dir.write_call("two"), done()];
        let mode = ConfirmationMode::Manual;
        let prompts = run(
            &mut session,
            mode,
            false,
            script,
            &[ApprovalReply::AllowForSession],
        )
        .await;
        assert_eq!(prompts.len(), 1);
        assert_eq!(dir.content().as_deref(), Some("two"));

        // The rule lasts into the next turn, but not into another session.
        let script = || vec![dir.write_call("three"), done()];
        assert!(run(&mut session, mode, false, script(), &[])
            .await
            .is_empty());
        assert_eq!(dir.content().as_deref(), Some("three"));
        let prompts = run(&mut Session::new(), mode, false, script(), &[]).await;
        assert_eq!(prompts.len(), 1);
    }

    #[tokio::test]
    async fn subagents_share_the_parent_sessions_rules() {
        let dir = TempDir::new();
        let delegate = || {
            call(
                super::super::DELEGATE_TOOL,
                json!({"agent": "coder", "task": "write"}),
            )
        };
        // Allowed inside the first subagent, then used by the parent and a second one.
        let prompts = run(
            &mut Session::new(),
            ConfirmationMode::AutoSafe,
            false,
            vec![
                delegate(),
                dir.write_call("sub"),
                done(),
                dir.write_call("parent"),
                delegate(),
                dir.write_call("second sub"),
                done(),
                done(),
            ],
            &[ApprovalReply::AllowForSession],
        )
        .await;
        assert_eq!(prompts.len(), 1);
        assert_eq!(dir.content().as_deref(), Some("second sub"));
    }

    #[tokio::test]
    async fn auto_all_and_headless_runs_never_ask() {
        for (mode, headless) in [
            (ConfirmationMode::AutoAll, false),
            (ConfirmationMode::Manual, true),
        ] {
            let dir = TempDir::new();
            let script = vec![dir.write_call("one"), done()];
            let prompts = run(&mut Session::new(), mode, headless, script, &[]).await;
            assert!(prompts.is_empty());
            assert_eq!(dir.content().as_deref(), Some("one"));
        }
    }
}

#[cfg(all(test, unix))]
mod batch_tests {
    use super::super::checkpoint::tests::Dir;
    use super::super::{checkpoint, SubagentEvent};
    use super::*;
    use crate::agent::context::recorded_call;
    use crate::provider::{CompletionResult, DeltaSink, ProviderError};
    use crate::tools::{builtin_registry, Tool};
    use serde_json::json;
    use std::collections::{HashMap, VecDeque};
    use std::sync::{Condvar, Mutex};
    use std::time::Duration;
    use tokio::sync::mpsc::UnboundedReceiver;

    const WAIT: Duration = Duration::from_secs(10);

    /// Follows a script for each task, so that it can serve several subagents at once.
    #[derive(Default)]
    struct Model {
        scripts: Mutex<HashMap<String, VecDeque<FinishDecision>>>,
        requests: Mutex<Vec<CompletionRequest>>,
        /// The first requests of subagents wait until there are this many of them.
        meet: usize,
        meeting: Meeting,
    }

    #[async_trait::async_trait]
    impl Provider for Model {
        fn name(&self) -> &str {
            "model"
        }
        fn model(&self) -> &str {
            "model"
        }
        async fn complete(
            &self,
            request: CompletionRequest,
        ) -> Result<CompletionResult, ProviderError> {
            let task = request.messages[1].content.clone();
            let first = request.messages.len() == 2 && task != "go";
            self.requests.lock().unwrap().push(request);
            if first {
                self.meeting.enter();
                let deadline = tokio::time::Instant::now() + WAIT;
                while self.meeting.most() < self.meet {
                    assert!(tokio::time::Instant::now() < deadline, "nobody else came");
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            }
            let next = self
                .scripts
                .lock()
                .unwrap()
                .get_mut(&task)
                .unwrap()
                .pop_front();
            Ok(CompletionResult {
                decision: next.expect("script ran out"),
                raw: String::new(),
            })
        }
        async fn stream(
            &self,
            request: CompletionRequest,
            _: DeltaSink,
        ) -> Result<CompletionResult, ProviderError> {
            self.complete(request).await
        }
    }

    /// Counts who is inside, and lets them wait for each other.
    #[derive(Default)]
    struct Meeting {
        /// How many are inside now, the most there were, and how many came in all.
        state: Mutex<(usize, usize, usize)>,
        changed: Condvar,
    }

    impl Meeting {
        fn enter(&self) {
            let mut state = self.state.lock().unwrap();
            *state = (state.0 + 1, state.1.max(state.0 + 1), state.2 + 1);
            self.changed.notify_all();
        }
        fn leave(&self) {
            self.state.lock().unwrap().0 -= 1;
        }
        fn most(&self) -> usize {
            self.state.lock().unwrap().1
        }
        fn came(&self) -> usize {
            self.state.lock().unwrap().2
        }
        /// Blocks the thread until this many came. Fails if they never do.
        fn wait_for(&self, count: usize) -> Result<(), String> {
            let state = self.state.lock().unwrap();
            let few = |state: &mut (usize, usize, usize)| state.2 < count;
            let waited = self.changed.wait_timeout_while(state, WAIT, few);
            match waited.unwrap().1.timed_out() {
                true => Err("nobody else came".into()),
                false => Ok(()),
            }
        }
    }

    type Work = Box<dyn Fn(&str) -> Output + Send + Sync>;

    /// Blocks its thread, as the file tools do. Its work gets the `path` of the call.
    struct Blocking(&'static str, Work);

    #[async_trait::async_trait]
    impl Tool for Blocking {
        fn name(&self) -> &str {
            self.0
        }
        fn description(&self) -> &str {
            ""
        }
        fn parameters(&self) -> Value {
            json!({})
        }
        async fn execute(&self, args: &Value, _: &ToolContext) -> Output {
            (self.1)(args["path"].as_str().unwrap_or_default())
        }
    }

    /// A workspace, a session in it, and a model.
    struct Fixture {
        ws: Dir,
        /// Outside of the workspace. Holds the saved sessions.
        other: Dir,
        session: Session,
        model: Model,
        registry: ToolRegistry,
        /// Never asks if this is `None`.
        mode: Option<ConfirmationMode>,
    }

    /// What a run leaves behind.
    struct Ran {
        result: Output,
        events: Vec<AgentEvent>,
        /// The results in the session: arguments, text and whether the call failed.
        results: Vec<(Value, String, bool)>,
        requests: Vec<CompletionRequest>,
        ws: Dir,
        other: Dir,
    }

    impl Fixture {
        fn new(batch: Vec<ToolRequest>) -> Self {
            let (ws, other) = (Dir::new(), Dir::new());
            let mut session = Session::new();
            session.set_workspace(&ws.0);
            session.set_store(&other.0);
            session.add_user_message("go");
            let fixture = Self {
                ws,
                other,
                session,
                model: Model::default(),
                registry: builtin_registry(),
                mode: None,
            };
            fixture.script("go", vec![FinishDecision::ToolCalls(batch), done()]);
            fixture
        }

        fn script(&self, task: &str, script: Vec<FinishDecision>) {
            let mut scripts = self.model.scripts.lock().unwrap();
            scripts.insert(task.into(), script.into());
        }

        fn tool(mut self, name: &'static str, work: Work) -> Self {
            self.registry.register(Box::new(Blocking(name, work)));
            self
        }

        /// Starts the run in a task of its own.
        fn start(mut self) -> (tokio::task::JoinHandle<Ran>, UnboundedReceiver<AgentEvent>) {
            let (events, sent) = mpsc::unbounded_channel();
            let task = tokio::spawn(async move {
                let model = Arc::new(self.model);
                let provider: Arc<dyn Provider> = model.clone();
                let result = run_agent(
                    &mut self.session,
                    &provider,
                    &Arc::new(self.registry),
                    "system",
                    &events,
                    self.mode.unwrap_or_default(),
                    self.mode.is_none(),
                    0,
                    Arc::default(),
                    None,
                )
                .await;
                let messages = self.session.context().messages().iter();
                let tools = messages.filter(|m| m.role == "tool");
                let results = tools.map(|m| {
                    let (arguments, failed) = recorded_call(m).unwrap();
                    let text = m.content.split_once('\n').unwrap().1;
                    (arguments, text.to_string(), failed)
                });
                let requests = model.requests.lock().unwrap().clone();
                Ran {
                    result,
                    events: Vec::new(),
                    results: results.collect(),
                    requests,
                    ws: self.ws,
                    other: self.other,
                }
            });
            (task, sent)
        }

        /// Runs to the end, giving these answers to prompts. Any more are denied.
        async fn run(self, replies: &[ApprovalReply]) -> Ran {
            let mut replies = replies.iter().copied();
            let (task, mut sent) = self.start();
            let mut events = Vec::new();
            while let Some(event) = sent.recv().await {
                let AgentEvent::PermissionRequest {
                    description,
                    responder,
                } = event
                else {
                    events.push(event);
                    continue;
                };
                // Time for whatever wrongly doesn't wait for the answer.
                tokio::time::sleep(Duration::from_millis(20)).await;
                let early = sent.try_recv();
                assert!(early.is_err(), "{early:?} before the answer");
                let _ = responder.send(replies.next().unwrap_or(ApprovalReply::Deny));
                events.push(AgentEvent::Notice(description));
            }
            let mut ran = task.await.unwrap();
            ran.events = events;
            ran
        }
    }

    impl Ran {
        fn texts(&self) -> Vec<&str> {
            self.results.iter().map(|r| r.1.as_str()).collect()
        }

        fn failed(&self) -> Vec<bool> {
            self.results.iter().map(|r| r.2).collect()
        }

        /// The prompts, which `run` turned into notices.
        fn prompts(&self) -> Vec<&str> {
            let events = self.events.iter();
            events
                .filter_map(|event| match event {
                    AgentEvent::Notice(text) => Some(text.as_str()),
                    _ => None,
                })
                .collect()
        }

        /// Checks that each call has one result with its ID, and that they say the same
        /// as the session. Returns the numbers of the calls in the order they ended.
        fn check_events(&self) -> Vec<usize> {
            let mut calls = Vec::new();
            let mut ended = Vec::new();
            for event in &self.events {
                match event {
                    AgentEvent::ToolCall { id, .. } => calls.push(id.clone()),
                    AgentEvent::ToolResult {
                        id,
                        output,
                        is_error,
                        ..
                    } => {
                        let i = calls.iter().position(|call| call == id).unwrap();
                        assert_eq!((output, *is_error), (&self.results[i].1, self.results[i].2));
                        ended.push(i);
                    }
                    _ => {}
                }
            }
            let mut sorted = ended.clone();
            sorted.sort();
            assert_eq!(sorted, (0..self.results.len()).collect::<Vec<_>>());
            assert_eq!(calls.len(), self.results.len());
            ended
        }
    }

    fn done() -> FinishDecision {
        FinishDecision::Final("done".into())
    }

    fn read(path: &str) -> ToolRequest {
        ToolRequest::new("read_file", json!({"path": path}))
    }

    fn write(path: &str, content: &str) -> ToolRequest {
        ToolRequest::new("write_file", json!({"path": path, "content": content}))
    }

    fn shell(command: &str) -> ToolRequest {
        ToolRequest::new("run_command", json!({"command": command}))
    }

    fn delegate(agent: &str, task: &str) -> ToolRequest {
        ToolRequest::new(DELEGATE_TOOL, json!({"agent": agent, "task": task}))
    }

    #[tokio::test]
    async fn a_mixed_batch_runs_in_order() {
        let f = Fixture::new(vec![
            read("a"),
            read("b"),
            write("a", "new"),
            read("a"),
            shell("cat a b"),
        ]);
        f.ws.write("a", "old");
        f.ws.write("b", "bee");
        let ran = f.run(&[]).await;
        assert_eq!(ran.result.as_deref(), Ok("done"));
        let texts = ran.texts();
        assert_eq!((texts[0], texts[1], texts[3]), ("old", "bee", "new"));
        assert!(texts[2].starts_with("Wrote 3 bytes"));
        assert_eq!(texts[4], "newbee\nexit code: 0");
        assert_eq!(ran.results[1].0, json!({"path": "b"}));
        let ended = ran.check_events();
        assert_eq!(ended[2..], [2, 3, 4]);
        // The model sees all of them in its second request, and that was one step.
        assert_eq!(ran.requests.len(), 2);
        assert_eq!(ran.requests[1].messages.len(), 7);
    }

    /// Both wait for each other, so this fails if one runs after the other.
    async fn reads_overlap() {
        let meeting = Meeting::default();
        let f = Fixture::new(vec![read("0"), read("1")]);
        let f = f.tool(
            "read_file",
            Box::new(move |path| {
                meeting.enter();
                meeting.wait_for(2).map(|()| path.into())
            }),
        );
        let ran = f.run(&[]).await;
        assert_eq!(ran.texts(), ["0", "1"]);
        assert_eq!(ran.failed(), [false, false]);
    }

    #[tokio::test]
    async fn reads_overlap_on_a_single_thread() {
        reads_overlap().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn reads_overlap_on_the_runtime_of_the_app() {
        reads_overlap().await;
    }

    #[tokio::test]
    async fn a_blocking_read_leaves_the_async_worker_free() {
        let meeting = Arc::new(Meeting::default());
        let seen = meeting.clone();
        let f = Fixture::new(vec![read("0")]);
        let work = move |_: &str| seen.wait_for(1).map(|()| "ok".into());
        let (task, _sent) = f.tool("read_file", Box::new(work)).start();
        // This test has one thread. It gets here only if the read doesn't block it.
        tokio::time::sleep(Duration::from_millis(20)).await;
        meeting.enter();
        assert_eq!(task.await.unwrap().texts(), ["ok"]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn at_most_four_run_at_once() {
        let meeting = Arc::new(Meeting::default());
        let inside = meeting.clone();
        let f = Fixture::new((0..8).map(|i| read(&i.to_string())).collect());
        let f = f.tool(
            "read_file",
            Box::new(move |path| {
                inside.enter();
                // The first four are inside together. Time for a fifth to come.
                let met = inside.wait_for(4);
                std::thread::sleep(Duration::from_millis(30));
                inside.leave();
                met.map(|()| path.into())
            }),
        );
        let ran = f.run(&[]).await;
        assert_eq!(ran.texts(), ["0", "1", "2", "3", "4", "5", "6", "7"]);
        assert_eq!(ran.failed(), [false; 8]);
        assert_eq!((meeting.most(), meeting.came()), (4, 8));
    }

    #[tokio::test]
    async fn results_stay_in_order_when_calls_end_out_of_order() {
        let ended = Meeting::default();
        let f = Fixture::new(vec![read("0"), read("1"), read("2")]);
        let f = f.tool(
            "read_file",
            Box::new(move |path| {
                let before = 2 - path.parse::<usize>().unwrap();
                ended.wait_for(before)?;
                std::thread::sleep(Duration::from_millis(20));
                ended.enter();
                Ok(path.into())
            }),
        );
        let ran = f.run(&[]).await;
        assert_eq!(ran.texts(), ["0", "1", "2"]);
        assert_eq!(ran.check_events(), [2, 1, 0]);
    }

    #[tokio::test]
    async fn only_reads_share_their_time() {
        for other in ["mcp_x", "write_file"] {
            let inside = Arc::new(Meeting::default());
            let work = |inside: &Arc<Meeting>, alone: bool| -> Work {
                let inside = inside.clone();
                Box::new(move |path| {
                    inside.enter();
                    std::thread::sleep(Duration::from_millis(20));
                    let count = inside.state.lock().unwrap().0;
                    inside.leave();
                    match alone && count > 1 {
                        true => Err("not alone".into()),
                        false => Ok(path.into()),
                    }
                })
            };
            let alone = |path: &str| ToolRequest::new(other, json!({"path": path}));
            let f = Fixture::new(vec![
                read("0"),
                alone("1"),
                alone("2"),
                read("3"),
                read("4"),
            ]);
            let f = f.tool("read_file", work(&inside, false));
            let f = f.tool(other, work(&inside, true));
            let ran = f.run(&[]).await;
            assert_eq!(ran.texts(), ["0", "1", "2", "3", "4"]);
            assert_eq!(ran.failed(), [false; 5]);
            assert_eq!(ran.check_events()[..3], [0, 1, 2]);
        }
    }

    #[tokio::test]
    async fn a_read_that_fails_or_crashes_stops_nothing() {
        let f = Fixture::new(vec![
            read("ok"),
            read("bad"),
            read("panic"),
            shell("echo hi"),
        ]);
        let f = f.tool(
            "read_file",
            Box::new(|path| match path {
                "ok" => Ok("ok".into()),
                "bad" => Err("no such file".into()),
                _ => panic!("the tool has a bug"),
            }),
        );
        let ran = f.run(&[]).await;
        assert_eq!(ran.failed(), [false, true, true, false]);
        let texts = ran.texts();
        assert_eq!(texts[1], "no such file");
        assert_eq!(texts[2], "`read_file` crashed: the tool has a bug");
        assert_eq!(texts[3], "hi\nexit code: 0");
        ran.check_events();
        assert!(ran.result.is_ok());
    }

    #[tokio::test]
    async fn nothing_runs_after_a_write_or_command_that_failed() {
        let unreadable = ToolRequest::unreadable(None, json!({"result": 1}), "it has no name.");
        let unknown = ToolRequest::new("no_such_tool", json!({}));
        let bad_edit = json!({"path": "none", "old_string": "a", "new_string": "b"});
        for (call, name) in [
            (ToolRequest::new("edit_file", bad_edit), "edit_file"),
            (shell("echo oops; exit 3"), "run_command"),
            (shell("exit 10"), "run_command"),
            (unreadable, "unknown"),
            (unknown, "no_such_tool"),
            (delegate("nobody", "x"), DELEGATE_TOOL),
        ] {
            let batch = vec![
                write("a", "a"),
                call,
                read("a"),
                write("b", "b"),
                shell("ls"),
            ];
            let ran = Fixture::new(batch).run(&[]).await;
            assert!(ran.ws.read("a").is_some() && ran.ws.read("b").is_none());
            assert_eq!(ran.failed()[2..], [true; 3]);
            for text in &ran.texts()[2..] {
                assert!(text.contains(&format!("because `{name}`")), "{text}");
            }
            assert!(!ran.texts()[1].contains("because"));
            ran.check_events();
        }
    }

    #[tokio::test]
    async fn denying_a_call_stops_only_what_depends_on_it() {
        let outside = Dir::new();
        outside.write("f", "secret");
        let path = outside.0.join("f");
        let batch = vec![
            read("a"),
            read(path.to_str().unwrap()),
            read("a"),
            write("b", "b"),
            write("c", "c"),
            read("a"),
        ];
        let mut f = Fixture::new(batch);
        f.mode = Some(ConfirmationMode::Manual);
        f.ws.write("a", "a");
        let replies = [
            ApprovalReply::Deny,
            ApprovalReply::AllowOnce,
            ApprovalReply::Deny,
        ];
        let ran = f.run(&replies).await;
        assert_eq!(ran.failed(), [false, true, false, false, true, true]);
        let texts = ran.texts();
        assert!(texts[1].contains("Permission denied") && texts[4].contains("Permission denied"));
        assert!(texts[5].contains("because `write_file`"));
        assert_eq!(ran.prompts().len(), 3);
        assert_eq!(
            (ran.ws.read("b"), ran.ws.read("c")),
            (Some("b".into()), None)
        );
        ran.check_events();
    }

    #[tokio::test]
    async fn all_reads_of_a_group_are_approved_before_the_first_one_starts() {
        let outside = Dir::new();
        for name in ["x", "y"] {
            outside.write(name, name);
        }
        let path = |name: &str| outside.0.join(name).to_str().unwrap().to_string();
        let mut f = Fixture::new(vec![read("a"), read(&path("x")), read(&path("y"))]);
        f.mode = Some(ConfirmationMode::AutoSafe);
        f.ws.write("a", "a");
        let ran = f.run(&[ApprovalReply::AllowOnce; 2]).await;
        assert_eq!(ran.texts(), ["a", "x", "y"]);
        let place = |found: fn(&AgentEvent) -> bool| ran.events.iter().position(found).unwrap();
        let events = ran.events.iter();
        let prompt = events
            .clone()
            .rposition(|e| matches!(e, AgentEvent::Notice(_)));
        assert_eq!(ran.prompts().len(), 2);
        assert!(prompt.unwrap() < place(|e| matches!(e, AgentEvent::ToolResult { .. })));
    }

    #[tokio::test]
    async fn a_write_is_decided_on_right_before_it_runs() {
        // When the reply comes, `link` doesn't exist and the write seems to be inside.
        let outside = Dir::new();
        let link = format!("ln -s {} link", outside.0.display());
        let mut f = Fixture::new(vec![shell(&link), write("link/f", "x")]);
        f.mode = Some(ConfirmationMode::AutoSafe);
        let ran = f.run(&[ApprovalReply::AllowOnce]).await;
        assert_eq!(ran.prompts().len(), 2, "{:?}", ran.prompts());
        assert!(ran.prompts()[1].contains("outside the workspace"));
        assert_eq!(outside.read("f"), None);
        assert_eq!(ran.failed(), [false, true]);
    }

    #[tokio::test]
    async fn a_session_rule_holds_for_the_rest_of_the_batch() {
        let mut f = Fixture::new(vec![write("a", "1"), write("b", "2"), write("c", "3")]);
        f.mode = Some(ConfirmationMode::Manual);
        let ran = f.run(&[ApprovalReply::AllowForSession]).await;
        assert_eq!(ran.prompts().len(), 1);
        assert_eq!(ran.ws.read("c").as_deref(), Some("3"));
    }

    #[tokio::test]
    async fn a_batch_has_a_limit() {
        let calls = |count: usize| (0..count).map(|i| write(&i.to_string(), "x")).collect();
        let ran = Fixture::new(calls(MAX_BATCH_CALLS)).run(&[]).await;
        assert_eq!(ran.failed(), [false; MAX_BATCH_CALLS]);

        let ran = Fixture::new(calls(500)).run(&[]).await;
        assert_eq!(ran.results.len(), MAX_BATCH_CALLS + 1);
        assert!(ran.ws.read("7").is_some() && ran.ws.read("8").is_none());
        let (_, text, failed) = ran.results.last().unwrap();
        assert!(*failed && text.contains("at most 8 calls"), "{text}");
        assert!(
            text.contains("write_file {\"content\":\"x\",\"path\":\"9\"}"),
            "{text}"
        );
        assert!(
            text.ends_with("and 484 more") && text.len() < 1000,
            "{text}"
        );
        ran.check_events();
    }

    #[test]
    fn cancelling_stops_calls_that_have_not_started() {
        // Calls also wait if the runtime has no thread left for them.
        for (threads, running) in [(20, 4), (2, 2)] {
            let mut runtime = tokio::runtime::Builder::new_multi_thread();
            let runtime = runtime.worker_threads(2).max_blocking_threads(threads);
            let runtime = runtime.enable_all().build().unwrap();
            runtime.block_on(cancelling(running));
        }
    }

    async fn cancelling(running: usize) {
        let started = Arc::new(Meeting::default());
        let release = Arc::new(Meeting::default());
        let f = Fixture::new((0..8).map(|i| read(&i.to_string())).collect());
        let (inside, gate) = (started.clone(), release.clone());
        let f = f.tool(
            "read_file",
            Box::new(move |path| {
                inside.enter();
                gate.wait_for(1).map(|()| path.into())
            }),
        );
        let (task, mut sent) = f.start();
        while started.came() < running {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        task.abort();
        assert!(task.await.is_err_and(|e| e.is_cancelled()));
        // Nobody can send events any more, although some calls are still at work.
        let rest = async { while sent.recv().await.is_some() {} };
        tokio::time::timeout(WAIT, rest).await.unwrap();
        release.enter();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(started.came(), running);
    }

    #[tokio::test]
    async fn read_only_subagents_work_at_the_same_time_and_read_in_batches() {
        // Four at once take all places, and each has more reads than there are places.
        let tasks = ["one", "two", "three", "four"];
        let mut batch: Vec<_> = tasks[..3].iter().map(|t| delegate("explorer", t)).collect();
        let arguments = json!({"agent": "coder", "task": "four", "read_only": true});
        batch.push(ToolRequest::new(DELEGATE_TOOL, arguments));
        let mut f = Fixture::new(batch);
        f.model.meet = tasks.len();
        for i in 0..8 {
            f.ws.write(&i.to_string(), format!("content {i}"));
        }
        for task in tasks {
            let reads = (0..8).map(|i| read(&i.to_string())).collect();
            let answer = FinishDecision::Final(format!("answer of {task}"));
            f.script(task, vec![FinishDecision::ToolCalls(reads), answer]);
        }
        let ran = tokio::time::timeout(3 * WAIT, f.run(&[])).await.unwrap();
        assert_eq!(ran.failed(), [false; 4]);
        for (text, task) in ran.texts().iter().zip(tasks) {
            assert!(text.ends_with(&format!("answer of {task}")), "{text}");
        }
        ran.check_events();
        let last = |task: &str| {
            let mut requests = ran.requests.iter().rev();
            requests.find(|r| r.messages[1].content == task).unwrap()
        };
        for task in tasks {
            let messages = &last(task).messages;
            assert_eq!(messages.len(), 10);
            for (i, message) in messages[2..].iter().enumerate() {
                assert!(message.content.ends_with(&format!("content {i}")));
            }
        }
        // Each subagent belongs to its own call.
        let started = ran.events.iter().filter_map(|event| match event {
            AgentEvent::Subagent {
                event: SubagentEvent::Started { call, .. },
                ..
            } => Some(call),
            _ => None,
        });
        let started: std::collections::HashSet<_> = started.collect();
        assert_eq!(started.len(), 4);
    }

    #[tokio::test]
    async fn undo_covers_all_writes_of_a_batch() {
        let f = Fixture::new(vec![
            write("a", "1"),
            write("a", "2"),
            write("dir/new", "3"),
            write(".env", "FAKE"),
            shell("echo 4 > shell"),
            delegate("coder", "sub"),
        ]);
        let writes = vec![write("b", "sub"), write("c", "sub"), read("b")];
        f.script("sub", vec![FinishDecision::ToolCalls(writes), done()]);
        f.ws.write(".gitignore", ".env\n");
        f.ws.write(".env", "SECRET");
        f.ws.write("a", "old");
        let before = f.ws.state("");
        let turn = checkpoint::begin(&f.ws.0, "go").unwrap();
        let ran = f.run(&[]).await;
        turn.finish().unwrap();
        assert_eq!(ran.failed(), [false; 6], "{:?}", ran.texts());
        for (path, content) in [("a", "2"), (".env", "FAKE"), ("b", "sub"), ("c", "sub")] {
            assert_eq!(ran.ws.read(path).as_deref(), Some(content));
        }
        ran.ws.undo();
        assert_eq!(ran.ws.state(""), before);
        assert!(ran.other.0.exists());
    }

    #[tokio::test]
    async fn the_last_request_asks_for_the_answer() {
        let run = |steps: usize| async move {
            let f = Fixture::new(Vec::new());
            let batch = || FinishDecision::ToolCalls(vec![shell("echo x >> log"), read("log")]);
            let mut script: Vec<_> = (0..steps).map(|_| batch()).collect();
            script.push(done());
            f.script("go", script);
            f.run(&[]).await
        };
        let ran = run(MAX_ITERATIONS - 1).await;
        assert_eq!(ran.result.as_deref(), Ok("done"));
        assert_eq!(ran.requests.len(), MAX_ITERATIONS);
        for (i, request) in ran.requests.iter().enumerate() {
            let last = request.messages.last().unwrap();
            let asked = last.role == "user" && last.content.contains("your last step");
            assert_eq!(asked, i == MAX_ITERATIONS - 1);
            let messages = request.messages.iter();
            let all = messages.filter(|m| m.content.contains("your last step"));
            assert_eq!(all.count(), usize::from(asked));
        }

        // A tool that is requested all the same is not run.
        let ran = run(MAX_ITERATIONS).await;
        assert!(ran.result.unwrap_err().contains("maximum of 16"));
        assert!(matches!(ran.events.last(), Some(AgentEvent::Error(_))));
        assert_eq!(ran.requests.len(), MAX_ITERATIONS);
        let log = ran.ws.read("log").unwrap();
        assert_eq!(log.lines().count(), MAX_ITERATIONS - 1);
    }
}
