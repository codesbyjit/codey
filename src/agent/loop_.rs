use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use tokio::sync::{mpsc, oneshot};

use super::approval::{self, AllowRules, Approval, ApprovalReply};
use super::subagent::{self, parse_delegate_args, run_subagent, MAX_SUBAGENTS, MAX_SUBAGENT_DEPTH};
use super::{summarize_args, AgentEvent, EventSink, Session};
use crate::config::ConfirmationMode;
use crate::provider::{CompletionRequest, FinishDecision, Provider, StreamDelta};
use crate::tools::{ToolContext, ToolRegistry};

const MAX_MODEL_RETRIES: usize = 2;

#[allow(clippy::too_many_arguments)]
pub async fn run_agent(
    session: &mut Session,
    provider: &Arc<dyn Provider>,
    registry: &ToolRegistry,
    system_prompt: &str,
    events: &EventSink,
    confirmation_mode: ConfirmationMode,
    headless: bool,
    depth: usize,
    active_subagents: Arc<AtomicUsize>,
    allowed_tools: Option<Vec<String>>,
) -> Result<String, String> {
    let workspace = session.workspace();
    let tool_ctx = ToolContext::new(workspace.clone());

    let mut tool_defs = registry.definitions();
    if depth == 0 {
        tool_defs.push(subagent::delegate_definition());
    }

    let request_tools = tool_defs;

    let mut iteration = 0usize;
    let mut attempt = 0usize;
    loop {
        iteration += 1;
        attempt += 1;
        if iteration > super::MAX_ITERATIONS {
            let msg = format!(
                "Codey stopped after reaching the maximum of {} agent steps.",
                super::MAX_ITERATIONS
            );
            let _ = events.send(AgentEvent::Error(msg.clone()));
            return Err(msg);
        }

        let _ = events.send(AgentEvent::Status("thinking…".into()));

        let mut messages = vec![crate::provider::ChatMessage::system(system_prompt)];
        messages.extend(session.context().messages().iter().cloned());

        if session.context().usage_percent() > 90.0 {
            let removed = session.context_mut().truncate_to_budget(80.0);
            if removed > 0 {
                let _ = events.send(AgentEvent::Status(format!(
                    "compacted context (removed {removed} old messages)"
                )));
            }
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

            FinishDecision::ToolCall { name, arguments } => {
                if !streamed_answer.trim().is_empty() {
                    let _ = events.send(AgentEvent::ClearAssistant);
                }

                let _ = events.send(AgentEvent::ToolCall {
                    name: name.clone(),
                    summary: summarize_args(&arguments),
                });

                if let Some(allowed) = &allowed_tools {
                    if !allowed.contains(&name) {
                        let msg = format!(
                            "Tool `{name}` is not permitted for this subagent (allowed: {}).",
                            allowed.join(", ")
                        );
                        let _ = events.send(AgentEvent::ToolResult {
                            name: name.clone(),
                            output: msg.clone(),
                            is_error: true,
                        });
                        session.add_tool_result(name.clone(), msg);
                        continue;
                    }
                }

                let approval = if headless {
                    Approval::Allow
                } else {
                    approval::decide(
                        confirmation_mode,
                        session.allow_rules(),
                        registry,
                        &name,
                        &arguments,
                        &workspace,
                    )
                };
                if let Approval::Ask(request) = approval {
                    match request_permission(events, request.description).await {
                        ApprovalReply::AllowOnce => {}
                        ApprovalReply::AllowForSession => session.allow_rules().allow(request.rule),
                        ApprovalReply::Deny => {
                            let msg = format!("Permission denied for `{name}`.");
                            let _ = events.send(AgentEvent::ToolResult {
                                name: name.clone(),
                                output: msg.clone(),
                                is_error: true,
                            });
                            session.add_tool_result(name.clone(), msg);
                            continue;
                        }
                    }
                }

                let output = if name == super::DELEGATE_TOOL {
                    execute_delegate(
                        &name,
                        &arguments,
                        provider,
                        events,
                        confirmation_mode,
                        headless,
                        &workspace,
                        depth,
                        active_subagents.clone(),
                        session.allow_rules().clone(),
                    )
                    .await
                } else {
                    registry.execute(&name, &arguments, &tool_ctx).await
                };

                let (out, is_error) = match output {
                    Ok(o) => (o, false),
                    Err(e) => (e, true),
                };

                let _ = events.send(AgentEvent::ToolResult {
                    name: name.clone(),
                    output: out.clone(),
                    is_error,
                });
                session.add_tool_result(name.clone(), out);
            }
        }
    }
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

#[allow(clippy::too_many_arguments)]
async fn execute_delegate(
    _name: &str,
    arguments: &serde_json::Value,
    provider: &Arc<dyn Provider>,
    events: &EventSink,
    confirmation_mode: ConfirmationMode,
    headless: bool,
    workspace: &std::path::Path,
    depth: usize,
    active_subagents: Arc<AtomicUsize>,
    allow_rules: AllowRules,
) -> Result<String, String> {
    let (agent_name, task) = parse_delegate_args(arguments)
        .ok_or_else(|| "delegate_subagent requires `agent` and `task` arguments.".to_string())?;

    if depth >= MAX_SUBAGENT_DEPTH {
        return Err(format!(
            "Maximum subagent depth ({MAX_SUBAGENT_DEPTH}) reached; cannot delegate further."
        ));
    }
    if active_subagents.load(Ordering::SeqCst) >= MAX_SUBAGENTS {
        return Err(format!(
            "Maximum concurrent subagents ({MAX_SUBAGENTS}) reached."
        ));
    }

    let defs = subagent::builtin_subagents();
    let def = defs
        .iter()
        .find(|d| d.name == agent_name)
        .ok_or_else(|| format!("Unknown subagent `{agent_name}`."))?;

    let _ = events.send(AgentEvent::Status(format!("delegating to `{agent_name}`…")));
    run_subagent(
        provider,
        def,
        &task,
        depth,
        events,
        confirmation_mode,
        headless,
        workspace,
        active_subagents,
        allow_rules,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{CompletionResult, DeltaSink, ProviderError};
    use crate::tools::builtin_registry;
    use serde_json::{json, Value};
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
            &builtin_registry(),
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
