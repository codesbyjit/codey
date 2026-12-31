use serde_json::{Map, Value};

use super::compact::Digest;
use crate::config::{Config, DEFAULT_COMPACT_PERCENT, DEFAULT_CONTEXT_WINDOW};
use crate::provider::ChatMessage;

const CHARS_PER_TOKEN: usize = 4;

const MESSAGE_OVERHEAD: usize = 4;

/// Starts the messages with role "user" that Codey writes itself.
pub const NOTE_PREFIX: &str = "[Note from Codey, not a request: ";

/// The longest argument that is repeated in full with a tool result.
const MAX_ARGUMENT_BYTES: usize = 500;

/// Compaction lists files by path, so paths are kept whole.
const MAX_PATH_BYTES: usize = 4096;

/// Arguments of which the beginning still says something. Others are left out if long.
const SHORTENED_ARGUMENTS: [&str; 4] = ["command", "path", "pattern", "task"];

/// The size of the model's context window, and how full it may get.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub window: usize,
    pub compact_percent: usize,
}

impl Limits {
    /// The size in tokens at which the conversation is compacted.
    pub fn compact_at(&self) -> usize {
        self.window.saturating_mul(self.compact_percent) / 100
    }
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            window: DEFAULT_CONTEXT_WINDOW,
            compact_percent: DEFAULT_COMPACT_PERCENT,
        }
    }
}

impl From<&Config> for Limits {
    fn from(config: &Config) -> Self {
        Self {
            window: match config.context_window {
                0 => DEFAULT_CONTEXT_WINDOW,
                window => window,
            },
            compact_percent: config.compact_percent,
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct Context {
    messages: Vec<ChatMessage>,

    /// What is left of the messages that compaction removed. If there is one, the
    /// first message is its text.
    digest: Option<Digest>,

    limits: Limits,
}

impl Context {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }

    /// Restores a saved context, whose messages include the digest's text.
    pub fn restore(messages: Vec<ChatMessage>, digest: Option<Digest>, limits: Limits) -> Self {
        Self {
            messages,
            digest,
            limits,
        }
    }

    /// A context that starts with the digest and goes on with the messages.
    pub fn compacted(digest: Option<Digest>, rest: Vec<ChatMessage>, limits: Limits) -> Self {
        let mut messages: Vec<_> = digest.iter().map(|d| ChatMessage::user(d.text())).collect();
        messages.extend(rest);
        Self::restore(messages, digest, limits)
    }

    pub fn add(&mut self, message: ChatMessage) {
        self.messages.push(message);
    }

    pub fn add_user(&mut self, content: impl Into<String>) {
        self.add(ChatMessage::user(content));
    }

    pub fn add_assistant(&mut self, content: impl Into<String>) {
        self.add(ChatMessage::assistant(content));
    }

    /// Adds a tool's result, headed by the call it belongs to.
    pub fn add_tool_result(&mut self, tool: &str, arguments: &Value, output: &str, failed: bool) {
        let (arguments, left_out) = short_arguments(arguments);
        let outcome = if failed { "failed" } else { "result" };
        self.add(ChatMessage::tool(
            tool,
            format!("Tool `{tool}` {arguments}{left_out} {outcome}:\n{output}"),
        ));
    }

    pub fn messages(&self) -> &[ChatMessage] {
        &self.messages
    }

    pub fn digest(&self) -> Option<&Digest> {
        self.digest.as_ref()
    }

    /// The messages without the digest's text.
    pub fn messages_after_digest(&self) -> &[ChatMessage] {
        let skipped = usize::from(self.digest.is_some());
        self.messages.get(skipped..).unwrap_or_default()
    }

    pub fn clear(&mut self) {
        self.messages.clear();
        self.digest = None;
    }

    pub fn len(&self) -> usize {
        self.messages.len()
    }

    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    pub fn estimated_tokens(&self) -> usize {
        self.messages.iter().map(|m| tokens(&m.content)).sum()
    }

    pub fn limits(&self) -> Limits {
        self.limits
    }

    pub fn budget(&self) -> usize {
        self.limits.window
    }
}

/// Estimates the size of a message with this text.
pub fn tokens(text: &str) -> usize {
    text.len() / CHARS_PER_TOKEN + MESSAGE_OVERHEAD
}

/// Whether the user wrote this message, and not Codey in the user's name.
pub fn is_request(message: &ChatMessage) -> bool {
    message.role == "user" && !message.content.starts_with(NOTE_PREFIX)
}

pub fn is_note(message: &ChatMessage) -> bool {
    message.role == "user" && message.content.starts_with(NOTE_PREFIX)
}

/// The arguments without what would take too much space, and a remark on what is
/// missing. Codey's remarks stay outside the JSON, so that the model doesn't take them
/// for arguments and repeat them in a call.
fn short_arguments(arguments: &Value) -> (Value, String) {
    let Value::Object(all) = arguments else {
        let text = arguments.to_string();
        if text.len() <= MAX_ARGUMENT_BYTES {
            return (arguments.clone(), String::new());
        }
        return (Value::Null, format!(" (not shown: {} bytes)", text.len()));
    };
    let mut short = Map::new();
    let mut remarks = Vec::new();
    for (key, value) in all {
        let size = match value {
            Value::String(text) => text.len(),
            other => other.to_string().len(),
        };
        let max = match key.as_str() {
            "path" => MAX_PATH_BYTES,
            _ => MAX_ARGUMENT_BYTES,
        };
        if size <= max {
            short.insert(key.clone(), value.clone());
            continue;
        }
        let name = key.escape_debug();
        match value {
            Value::String(text) if SHORTENED_ARGUMENTS.contains(&key.as_str()) => {
                short.insert(key.clone(), clip_end(text, max).into());
                remarks.push(format!("the rest of {name}, {size} bytes in all"));
            }
            _ => remarks.push(format!("{name}, {size} bytes")),
        }
    }
    let remarks = match remarks.is_empty() {
        true => String::new(),
        false => format!(" (not shown: {})", remarks.join("; ")),
    };
    (Value::Object(short), remarks)
}

/// The arguments in the heading of a tool result, and whether the call failed. `None`
/// for messages of other kinds and for results saved before calls were recorded.
pub fn recorded_call(message: &ChatMessage) -> Option<(Value, bool)> {
    let tool = message.name.as_deref()?;
    let rest = message.content.strip_prefix(&format!("Tool `{tool}` "))?;
    // JSON on one line, since it escapes line breaks.
    let heading = rest.lines().next()?;
    let mut values = serde_json::Deserializer::from_str(heading).into_iter();
    let arguments = values.next()?.ok()?;
    Some((arguments, heading.ends_with(" failed:")))
}

/// Cuts a text to at most `max` bytes at its end, if it is longer.
pub fn clip_end(text: &str, max: usize) -> String {
    const MARK: &str = "…";
    if text.len() <= max {
        return text.to_string();
    }
    format!(
        "{}{MARK}",
        &text[..floor(text, max.max(MARK.len()) - MARK.len())]
    )
}

/// Cuts a text to at most `max` bytes, if it is longer, by taking out its middle.
pub fn clip_middle(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mark = format!(
        "\n[… cut by Codey to save space; it was {} bytes in all …]\n",
        text.len()
    );
    let keep = max.saturating_sub(mark.len());
    let head = floor(text, keep / 2);
    let mut tail = text.len() - keep / 2;
    while !text.is_char_boundary(tail) {
        tail += 1;
    }
    format!("{}{mark}{}", &text[..head], &text[tail..])
}

/// Cuts a text in the middle so that a message with it has at most `max` tokens.
pub fn clip_to_tokens(text: &str, max: usize) -> String {
    let max = max.saturating_sub(MESSAGE_OVERHEAD);
    clip_middle(text, max.saturating_mul(CHARS_PER_TOKEN))
}

/// The last character boundary at or before `index`.
fn floor(text: &str, mut index: usize) -> usize {
    while !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn estimates_tokens() {
        let mut ctx = Context::new();
        ctx.add_user("hello world");
        ctx.add_assistant("this is a response");
        assert!(ctx.estimated_tokens() > 0);
        assert_eq!(ctx.len(), 2);
    }

    /// The message for a call, and what `recorded_call` reads from it.
    fn record(tool: &str, arguments: Value, failed: bool) -> (String, Option<(Value, bool)>) {
        let mut ctx = Context::new();
        ctx.add_tool_result(tool, &arguments, "the output\nfailed:", failed);
        let message = &ctx.messages()[0];
        (message.content.clone(), recorded_call(message))
    }

    #[test]
    fn a_tool_result_says_what_was_called() {
        let (text, call) = record("read_file", json!({"path": "src/a.rs"}), false);
        assert_eq!(
            text,
            "Tool `read_file` {\"path\":\"src/a.rs\"} result:\nthe output\nfailed:"
        );
        assert_eq!(call, Some((json!({"path": "src/a.rs"}), false)));

        for arguments in [
            json!({"path": "a\n\"b\" failed:` {}"}),
            json!({}),
            json!("text"),
            json!(null),
        ] {
            for failed in [false, true] {
                let (_, call) = record("t", arguments.clone(), failed);
                assert_eq!(call, Some((arguments.clone(), failed)));
            }
        }
    }

    #[test]
    fn long_arguments_are_left_out_or_shortened() {
        let long = "é".repeat(5_000);
        let arguments = json!({"path": "a", "content": long, "list": vec![1; 5_000]});
        let (text, call) = record("write_file", arguments, false);
        assert_eq!(call, Some((json!({"path": "a"}), false)));
        assert!(text.contains("content, 10000 bytes; list, "), "{text}");
        assert!(text.len() < 200);

        let (text, call) = record("run_command", json!({"command": long}), true);
        let (arguments, failed) = call.unwrap();
        assert!(failed && text.len() < 700, "{text}");
        assert!(arguments["command"].as_str().unwrap().starts_with("éé"));
        assert!(text.contains("10000 bytes in all"), "{text}");

        let (text, call) = record("t", json!(vec![1; 5_000]), true);
        assert!(call.unwrap().1 && text.len() < 200, "{text}");
    }

    #[test]
    fn results_without_a_recorded_call_are_recognized() {
        for content in [
            "Tool `t` result:\n{\"path\": 1}",
            "Tool `u` {} result:\n",
            "",
        ] {
            assert_eq!(recorded_call(&ChatMessage::tool("t", content)), None);
        }
        assert_eq!(
            recorded_call(&ChatMessage::user("Tool `t` {} result:")),
            None
        );
    }

    #[test]
    fn clipping_respects_the_size_and_character_boundaries() {
        let text = "aé日🦀".repeat(100);
        for max in 0..text.len() + 5 {
            let end = clip_end(&text, max);
            assert!(end.len() <= max.max(3), "{max}");
            let middle = clip_middle(&text, max);
            assert!(middle.len() <= max.max(70), "{max}: {}", middle.len());
            assert_eq!(end == text && middle == text, max >= text.len());
        }
        for max in 40..200 {
            assert!(tokens(&clip_to_tokens(&text, max)) <= max);
        }
    }

    #[test]
    fn limits_come_from_the_config() {
        let mut config = Config::default();
        assert_eq!(Limits::from(&config), Limits::default());
        assert_eq!(Limits::default().compact_at(), 400_000);
        config.context_window = 1_000;
        config.compact_percent = 50;
        assert_eq!(Limits::from(&config).compact_at(), 500);
        config.context_window = 0;
        assert_eq!(Limits::from(&config).window, DEFAULT_CONTEXT_WINDOW);
        config.context_window = usize::MAX;
        assert!(Limits::from(&config).compact_at() > 0);
    }
}
