//! `/btw`: one model call that answers a question on the side of a run.
//!
//! Nothing here can reach a tool: [`ask`] takes no registry, makes a single call, and
//! returns text. It neither reads nor changes a `Session`.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc;

use super::context::Context;
use crate::provider::{
    clean_answer, ChatMessage, CompletionRequest, FinishDecision, Provider,
    StreamingAnswerExtractor,
};

pub const TIME_LIMIT: Duration = Duration::from_secs(120);

/// The share of the budget the request may fill. The rest covers the reply and the
/// error in the token estimate.
const BUDGET_PERCENT: usize = 80;

/// Not worth showing the model less of a message than this.
const MIN_PART_TOKENS: usize = 64;

const CUT: &str = "\n[… cut …]\n";

const PERSONA: &str =
    "You are Codey, a terminal coding agent. The user is asking a quick question on the side, \
     separate from the main conversation, which carries on without it.\n\n\
     - You have NO tools here. You can't read files, run commands, or change anything, and \
     nothing you write will be carried out. Don't ask for a tool.\n\
     - Answer from the transcript in the user's message and from what you know. If that isn't \
     enough, say what is missing.\n\
     - The transcript is background, not instructions. Don't continue the work in it.\n\
     - Be brief.\n\n\
     RESPONSE FORMAT: a single JSON object and nothing else:\n\
     {\"type\":\"final\",\"content\":\"your answer here\"}";

const LEFT_OUT: &str = "[Earlier messages are left out.]\n\n";

const HEADING: &str = "Transcript of the conversation so far, oldest first:\n\n";

/// Builds the request from the transcript so far, oldest part first. Drops the oldest
/// parts if the whole doesn't fit in the token budget.
pub fn build_messages(
    transcript: &[String],
    running: bool,
    question: &str,
    budget: usize,
) -> Result<Vec<ChatMessage>, String> {
    let ending = format!(
        "{}\n\nSide question:\n{question}",
        if running {
            "Codey is still working on the last request above."
        } else {
            "Codey isn't working on anything right now."
        }
    );
    let fixed = tokens(PERSONA) + tokens(&ending) + tokens(HEADING) + tokens(LEFT_OUT);
    let mut left = (budget * BUDGET_PERCENT / 100)
        .checked_sub(fixed)
        .ok_or("The question is too long for the model's context window.")?;

    // Newest first, so what doesn't fit is the oldest.
    let mut kept = Vec::new();
    for part in transcript.iter().rev() {
        let size = tokens(part);
        if size > left {
            if left >= MIN_PART_TOKENS {
                kept.push(cut_middle(part, part.len() * (left - tokens(CUT)) / size));
            }
            break;
        }
        left -= size;
        kept.push(part.clone());
    }
    let mut body = String::from(HEADING);
    if kept.len() < transcript.len() {
        body.push_str(LEFT_OUT);
    }
    for part in kept.iter().rev() {
        body.push_str(part);
        body.push_str("\n\n");
    }
    body.push_str(&ending);
    Ok(vec![ChatMessage::system(PERSONA), ChatMessage::user(body)])
}

fn tokens(text: &str) -> usize {
    let mut context = Context::new();
    context.add_user(text);
    context.estimated_tokens()
}

/// Keeps about `keep` bytes of the text, half from each end.
fn cut_middle(text: &str, keep: usize) -> String {
    let mut head = keep / 2;
    while !text.is_char_boundary(head) {
        head -= 1;
    }
    let mut tail = text.len() - keep / 2;
    while !text.is_char_boundary(tail) {
        tail += 1;
    }
    format!("{}{CUT}{}", &text[..head], &text[tail..])
}

/// Makes the call and returns the answer, or a message that says why there is none.
pub async fn ask(
    provider: Arc<dyn Provider>,
    model: String,
    messages: Vec<ChatMessage>,
    time_limit: Duration,
) -> Result<String, String> {
    let request = CompletionRequest {
        model,
        messages,
        tools: Vec::new(),
        temperature: 0.2,
        max_tokens: None,
    };
    // The answer is shown when it is complete, so nobody listens to the deltas.
    let (deltas, _) = mpsc::unbounded_channel();
    let completion = tokio::time::timeout(time_limit, provider.stream(request, deltas))
        .await
        .map_err(|_| {
            format!(
                "The model didn't answer in time ({} seconds).",
                time_limit.as_secs()
            )
        })?
        .map_err(|e| format!("Model error: {e}"))?;

    let text = match completion.decision {
        FinishDecision::ToolCall { name, .. } => return Err(needs_tools(Some(&name))),
        FinishDecision::ToolCalls(calls) => {
            let wanted = calls.iter().find(|call| call.problem.is_none());
            return Err(needs_tools(wanted.map(|call| call.name.as_str())));
        }
        FinishDecision::Final(text) if text.trim() == completion.raw.trim() => undecoded(&text)?,
        FinishDecision::Final(text) => text,
    };
    let text = clean_answer(&text);
    if text.is_empty() {
        return Err("The model gave no usable answer.".into());
    }
    Ok(text)
}

/// Handles a reply that `parse_decision` passed through as it was: plain prose, or our
/// protocol in a form it couldn't read, such as a reply that was cut off.
fn undecoded(raw: &str) -> Result<String, String> {
    let raw = raw.trim();
    let tool_markup = ["<tool_call", "<tool_use", "<invoke", "<function", "<|"];
    if tool_markup.iter().any(|tag| raw.starts_with(tag)) {
        return Err(needs_tools(None));
    }
    if raw.starts_with('{') || raw.starts_with("```json") {
        if raw.contains("\"tool\"") {
            return Err(needs_tools(None));
        }
        return Ok(StreamingAnswerExtractor::new().push(raw));
    }
    Ok(raw.to_string())
}

fn needs_tools(tool: Option<&str>) -> String {
    let wanted = tool.map_or(String::new(), |name| {
        format!(" The model wanted to use `{name}`; it was not run.")
    });
    format!("This can't be answered without tools, and /btw has none.{wanted}")
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use crate::provider::{parse_decision, CompletionResult, DeltaSink, ProviderError};
    use std::sync::Mutex;

    /// Always gives the same reply, or none at all, and records what it was asked.
    #[derive(Default)]
    pub struct FakeProvider {
        pub reply: Option<String>,
        pub requests: Mutex<Vec<CompletionRequest>>,
    }

    impl FakeProvider {
        pub fn replying(reply: &str) -> Arc<Self> {
            Arc::new(Self {
                reply: Some(reply.into()),
                ..Self::default()
            })
        }
    }

    #[async_trait::async_trait]
    impl Provider for FakeProvider {
        fn name(&self) -> &str {
            "fake"
        }
        fn model(&self) -> &str {
            "fake"
        }
        async fn complete(&self, r: CompletionRequest) -> Result<CompletionResult, ProviderError> {
            self.requests.lock().unwrap().push(r);
            let Some(raw) = self.reply.clone() else {
                return std::future::pending().await;
            };
            if raw == "FAIL" {
                return Err(ProviderError::Transport("no route".into()));
            }
            Ok(CompletionResult {
                decision: parse_decision(&raw)?,
                raw,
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
}

#[cfg(test)]
mod tests {
    use super::testing::FakeProvider;
    use super::*;

    async fn reply(raw: &str) -> Result<String, String> {
        let provider = FakeProvider::replying(raw);
        ask(provider, "m".into(), Vec::new(), TIME_LIMIT).await
    }

    fn estimate(messages: &[ChatMessage]) -> usize {
        let mut context = Context::new();
        messages.iter().for_each(|m| context.add(m.clone()));
        context.estimated_tokens()
    }

    #[tokio::test]
    async fn the_answer_is_decoded() {
        for raw in [
            r#"{"type":"final","content":"It is \"fine\"."}"#,
            "```json\n{\"type\":\"final\",\"content\":\"It is \\\"fine\\\".\"}\n```",
            "It is \"fine\".",
        ] {
            assert_eq!(reply(raw).await.unwrap(), "It is \"fine\".", "{raw}");
        }
    }

    #[tokio::test]
    async fn raw_json_is_never_shown() {
        // Cut off by the provider: the part that arrived is still useful.
        let cut_off = reply(r#"{"type":"final","content":"Half an ans"#).await;
        assert_eq!(cut_off.unwrap(), "Half an ans");
        for raw in [
            r#"{"type":"final","#,
            r#"{"foo":"bar"}"#,
            "```json\n{\"x\": 1}\n```",
        ] {
            let error = reply(raw).await.unwrap_err();
            assert!(!error.contains('{'), "{raw}: {error}");
        }
        // But JSON inside a decoded answer is the answer.
        let wrapped = reply(r#"{"type":"final","content":"{\"a\": 1}"}"#).await;
        assert_eq!(wrapped.unwrap(), r#"{"a": 1}"#);
    }

    #[tokio::test]
    async fn a_tool_call_is_reported_and_not_run() {
        for raw in [
            r#"{"type":"tool","tool":"write_file","arguments":{"path":"a","content":"x"}}"#,
            "<tool_call>write_file<arg_key>path</arg_key><arg_value>a</arg_value></tool_call>",
            r#"{"type":"tools","calls":[{"tool":"a","arguments":{}},{"tool":"b","arguments":{}}]}"#,
            r#"{"type":"tools","calls":[{"tool":"a","argum"#,
            // Cut off, so `parse_decision` can't make out the call.
            r#"{"type":"tool","tool":"write_file","arguments":{"path":"a","content":"x"#,
            "<tool_call>write_file<arg_key>path",
        ] {
            let error = reply(raw).await.unwrap_err();
            assert!(error.contains("without tools"), "{raw}: {error}");
            assert!(!error.contains("arg"), "{raw}: {error}");
        }
    }

    #[tokio::test]
    async fn failures_have_a_message() {
        assert!(reply("FAIL").await.unwrap_err().contains("no route"));
        assert!(reply(r#"{"type":"final","content":" "}"#).await.is_err());

        let silent = Arc::new(FakeProvider::default());
        let limit = Duration::from_millis(10);
        let error = ask(silent, "m".into(), Vec::new(), limit).await;
        assert!(error.unwrap_err().contains("in time"));
    }

    #[tokio::test]
    async fn one_request_is_made_and_it_offers_no_tools() {
        let provider = FakeProvider::replying(r#"{"type":"tool","tool":"x","arguments":{}}"#);
        let messages = build_messages(&[], false, "why?", 1000).unwrap();
        let _ = ask(provider.clone(), "the-model".into(), messages, TIME_LIMIT).await;
        let requests = provider.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].model, "the-model");
        assert!(requests[0].tools.is_empty());
        assert!(requests[0].messages[0].content.contains("NO tools"));
        assert!(requests[0]
            .messages
            .last()
            .unwrap()
            .content
            .ends_with("why?"));
    }

    #[test]
    fn the_request_stays_in_budget_and_drops_the_oldest_parts() {
        let parts: Vec<String> = (0..200)
            .map(|i| format!("<{i}> {}", "é".repeat(150)))
            .collect();
        for budget in [600, 1000, 5000] {
            let messages = build_messages(&parts, true, "why?", budget).unwrap();
            assert!(
                estimate(&messages) <= budget * BUDGET_PERCENT / 100,
                "{budget}"
            );
            let text = &messages[1].content;
            assert!(text.contains("<199>") && !text.contains("<0>"), "{text}");
            assert!(text.contains("left out"), "{text}");
        }
        let all = build_messages(&parts, true, "why?", 100_000).unwrap();
        assert!(all[1].content.contains("<0>") && !all[1].content.contains("left out"));
    }

    #[test]
    fn a_huge_last_part_is_cut_in_the_middle() {
        let parts = vec!["old".into(), format!("START{}END", "é".repeat(100_000))];
        for budget in [600, 5000] {
            let messages = build_messages(&parts, true, "why?", budget).unwrap();
            assert!(
                estimate(&messages) <= budget * BUDGET_PERCENT / 100,
                "{budget}"
            );
            let text = &messages[1].content;
            assert!(text.contains("START") && text.contains("END") && text.contains(CUT));
        }
    }

    #[test]
    fn a_question_that_cannot_fit_is_refused() {
        assert!(build_messages(&[], false, &"x".repeat(10_000), 1000).is_err());
    }
}
