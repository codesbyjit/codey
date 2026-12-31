pub mod openrouter;
pub mod types;

use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use regex::Regex;
use tokio::sync::mpsc::UnboundedSender;

pub use types::*;

use crate::config::Config;

pub type DeltaSink = UnboundedSender<StreamDelta>;

/// Any of these in a reply means that it is a tool call and not an answer.
const CALL_MARKERS: [&str; 6] = [
    "<tool_call",
    "<tool_use",
    "<|",
    "<invoke",
    "<function",
    "<dots",
];

/// Values of `type` for one call, and for several.
const CALL_KINDS: [&str; 2] = ["tool", "tool_call"];
const BATCH_KINDS: [&str; 3] = ["tools", "tool_calls", "batch"];

/// Free models wrap their answer in our JSON text-protocol. This finds the part of a
/// reply that can be shown while it arrives. Nothing of a tool call is.
#[derive(Default)]
pub struct StreamingAnswerExtractor {
    buf: String,
    emitted: String,
}

impl StreamingAnswerExtractor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, delta: &str) -> String {
        self.buf.push_str(delta);
        let current = self.current_answer();
        let same = current.chars().zip(self.emitted.chars());
        let same = same.take_while(|(a, b)| a == b);
        let same: usize = same.map(|(c, _)| c.len_utf8()).sum();
        let new = current[same..].to_string();
        self.emitted = current;
        new
    }

    fn current_answer(&self) -> String {
        if CALL_MARKERS.iter().any(|marker| self.buf.contains(marker)) {
            return String::new();
        }

        if self.buf.contains('{') || self.buf.contains("```") || self.buf.contains("~~~") {
            return growing_answer(&self.buf).unwrap_or_default();
        }
        self.buf[..self.buf.len() - possible_call(&self.buf)].to_string()
    }
}

/// The length of the end of the text that can still turn out to start a tool call.
fn possible_call(text: &str) -> usize {
    let starts = |end: &str, markers: &[&str]| {
        !end.is_empty() && markers.iter().any(|marker| marker.starts_with(end))
    };
    let trimmed = text.trim_end();
    let line = trimmed.rfind('\n').map_or(0, |i| i + 1);
    if starts(trimmed[line..].trim_start(), &["```", "~~~", "["]) {
        return text.len() - line;
    }
    match text.rfind('<') {
        Some(tag) if starts(&text[tag..], &CALL_MARKERS) => text.len() - tag,
        _ => 0,
    }
}

/// The `content` of the first JSON object, as far as it has arrived. Only the object's
/// own: the arguments of a tool call can have a `content` too.
fn growing_answer(buf: &str) -> Option<String> {
    let mut objects = buf.match_indices('{').map(|(i, _)| &buf[i + 1..]);
    let mut rest = objects.find(|rest| {
        let rest = rest.trim_start();
        rest.is_empty() || rest.starts_with('"')
    })?;
    let mut depth = 1;
    let mut key = None;
    while let Some(c) = rest.chars().next() {
        rest = &rest[c.len_utf8()..];
        match c {
            '"' => {
                let end = string_end(rest);
                let text = &rest[..end.unwrap_or(rest.len())];
                match key {
                    _ if depth > 1 => {}
                    None => key = Some(text),
                    Some("content") => return Some(decode_growing(text)),
                    Some("type" | "response_type")
                        if CALL_KINDS.contains(&text) || BATCH_KINDS.contains(&text) =>
                    {
                        return None
                    }
                    Some(_) => {}
                }
                rest = &rest[end? + 1..];
            }
            '{' | '[' => depth += 1,
            '}' | ']' if depth == 1 => return None,
            '}' | ']' => depth -= 1,
            ',' if depth == 1 => key = None,
            _ => {}
        }
    }
    None
}

/// The position of the quote that ends a JSON string, given what follows the first one.
fn string_end(text: &str) -> Option<usize> {
    let mut escaped = false;
    text.bytes().position(|b| {
        let end = b == b'"' && !escaped;
        escaped = b == b'\\' && !escaped;
        end
    })
}

/// Decodes a JSON string without its quotes. An escape at the end that isn't complete
/// yet is left out.
fn decode_growing(text: &str) -> String {
    let mut complete = 0;
    while let Some(escape) = text[complete..].find('\\') {
        let start = complete + escape;
        let length = match &text.as_bytes()[start..] {
            // The first half of a character that takes two of them.
            [_, b'u', b'd' | b'D', b'8' | b'9' | b'a' | b'b' | b'A' | b'B', ..] => 12,
            [_, b'u', ..] => 6,
            _ => 2,
        };
        if start + length > text.len() {
            return decode(&text[..start]);
        }
        complete = (start + length..)
            .find(|&i| text.is_char_boundary(i))
            .unwrap_or(text.len());
    }
    decode(text)
}

fn decode(text: &str) -> String {
    // Many models put line breaks into strings as they are.
    let strict = text
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t");
    serde_json::from_str(&format!("\"{strict}\"")).unwrap_or_else(|_| unescape_json(text))
}

fn unescape_json(s: &str) -> String {
    s.replace("\\n", "\n")
        .replace("\\t", "\t")
        .replace("\\\"", "\"")
        .replace("\\\\", "\\")
}

pub fn clean_answer(text: &str) -> String {
    let re = Regex::new(r"(?im)^\s*((user|response|content|prompt)\s*)?safety\s*[:=]\s*\w+\s*$")
        .expect("valid safety regex");
    text.lines()
        .filter(|line| !re.is_match(line))
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

#[cfg(test)]
mod extractor_tests {
    use super::*;

    #[test]
    fn grows_with_stream() {
        let mut ex = StreamingAnswerExtractor::new();
        assert_eq!(ex.push("{\"type\":\"final\",\"content\":\"Hel"), "Hel");
        assert_eq!(ex.push("lo\"}"), "lo");

        assert_eq!(ex.push(""), "");
    }

    #[test]
    fn plain_prose_streams() {
        let mut ex = StreamingAnswerExtractor::new();
        assert_eq!(ex.push("Hi"), "Hi");
        assert_eq!(ex.push(" there"), " there");
    }

    #[test]
    fn tool_call_yields_nothing() {
        let mut ex = StreamingAnswerExtractor::new();
        assert_eq!(
            ex.push("{\"type\":\"tool\",\"tool\":\"read_file\",\"arguments\":{\"path\":\"a\"}}"),
            ""
        );
    }

    #[test]
    fn tolerates_spaces_around_colon() {
        let mut ex = StreamingAnswerExtractor::new();
        assert_eq!(ex.push("{\"type\": \"final\", \"content\": \"Hel"), "Hel");
        assert_eq!(ex.push("lo\"}"), "lo");
    }

    #[test]
    fn does_not_leak_raw_json() {
        let mut ex = StreamingAnswerExtractor::new();

        assert_eq!(ex.push("{\"type\":\"final\",\"content\":\""), "");

        let mut ex2 = StreamingAnswerExtractor::new();
        assert_eq!(ex2.push("{\"2+2 equals 4."), "");
    }

    #[test]
    fn handles_fenced_json_without_leaking() {
        let mut ex = StreamingAnswerExtractor::new();
        assert_eq!(ex.push("```json\n"), "");
        assert_eq!(ex.push("{\"type\":\"final\",\"content\":\"Hel"), "Hel");
        assert_eq!(ex.push("lo\"}\n```"), "lo");
    }

    /// Everything that is shown when the reply arrives in pieces of this size.
    fn shown(reply: &str, size: usize) -> String {
        let mut extractor = StreamingAnswerExtractor::new();
        let chars: Vec<char> = reply.chars().collect();
        let pieces = chars.chunks(size).map(|c| c.iter().collect::<String>());
        pieces.map(|piece| extractor.push(&piece)).collect()
    }

    #[test]
    fn no_part_of_a_tool_call_is_shown() {
        let write = r#"{"tool":"write_file","arguments":{"path":"a","content":"SECRET\n{\"content\":\"x\"}"}}"#;
        let read = r#"{"type":"tool","tool":"read_file","arguments":{"path":"a"}}"#;
        let replies = [
            write.to_string(),
            write.replace("{\"tool\"", "{\"type\":\"tool\",\"tool\""),
            format!(r#"{{"type":"tools","calls":[{write},{write}]}}"#),
            format!(r#"{{"calls":[{write},{write}]}}"#),
            format!(r#"{{"type":"tools","content":"I will","calls":[{write}]}}"#),
            format!("```json\n{{\"type\": \"tools\", \"calls\": [\n{write}]}}\n```"),
            format!("```json\n{read}\n```\n```json\n{write}\n```"),
            format!("[{read},\n{write}]"),
            format!("[\n  {write}\n]"),
            format!("{read}\n{write}"),
            format!("<tool_call>{write}</tool_call>\n<tool_call>{write}</tool_call>"),
            "<tool_use name=\"write_file\"><parameter name=\"content\">x</parameter></tool_use>"
                .into(),
            "<invoke name=\"a\"></invoke>\n<invoke name=\"b\"></invoke>".into(),
            "<|tool_call_start|>[a(content='x'), b(content='y')]<|tool_call_end|>".into(),
        ];
        for reply in replies {
            for size in 1..reply.chars().count() + 1 {
                assert_eq!(shown(&reply, size), "", "{size}: {reply}");
            }
        }
        // What comes before it is shown, and the loop takes it back.
        for size in 1..10 {
            let reply = format!("Reading <both>:\n<tool_call>{read}</tool_call>");
            assert_eq!(shown(&reply, size), "Reading <both>:\n");
        }
    }

    #[test]
    fn an_answer_is_shown_whole_however_it_is_cut() {
        let answer = "a \"b\" \\n é 日 🦀 {x}\n\t<tag> [1] `c` end";
        let json = serde_json::json!({"type": "final", "content": answer}).to_string();
        let escaped = json.replace('é', "\\u00e9").replace('🦀', "\\uD83E\\uDD80");
        let raw = json.replace("\\n\\t", "\n\t");
        for reply in [json, escaped, raw] {
            for size in 1..reply.chars().count() + 1 {
                assert_eq!(shown(&reply, size), answer, "{size}: {reply}");
            }
        }
        for prose in ["[1] is a <b>link</b>\n[ok] a < b", "`a`\n- `b`."] {
            for size in 1..prose.chars().count() + 1 {
                assert_eq!(shown(prose, size), prose);
            }
        }
    }

    #[test]
    fn does_not_leak_pipe_tool_markers() {
        let mut ex = StreamingAnswerExtractor::new();
        assert_eq!(
            ex.push("<|tool_call_start|>[write_file(path='a')]<|tool_call_end|>"),
            ""
        );

        assert_eq!(ex.push(""), "");
    }
}

#[async_trait]
pub trait Provider: Send + Sync {
    fn name(&self) -> &str;

    fn model(&self) -> &str;

    async fn complete(&self, req: CompletionRequest) -> Result<CompletionResult, ProviderError>;

    async fn stream(
        &self,
        req: CompletionRequest,
        deltas: DeltaSink,
    ) -> Result<CompletionResult, ProviderError>;
}

pub fn create_provider(config: &Config) -> Result<Arc<dyn Provider>, ProviderError> {
    match config.provider.as_str() {
        "openrouter" | "openai" | "anthropic" => Ok(Arc::new(openrouter::OpenRouterProvider::new(
            config.provider.clone(),
            config.api_key.clone(),
            config.base_url.clone(),
            config.model.clone(),
        ))),
        other => Err(ProviderError::Config(format!(
            "unknown provider `{other}`; supported: openrouter, openai, anthropic"
        ))),
    }
}

pub fn parse_decision(text: &str) -> Result<FinishDecision, ProviderError> {
    let text = text.trim();

    if let Some(decision) = try_json(text)
        .or_else(|| try_call_list(text))
        .or_else(|| try_markup_batch(text))
        .or_else(|| try_code_block(text))
        .or_else(|| try_object(text))
        .or_else(|| try_broken_batch(text))
        .or_else(|| try_tool_call_xml(text))
        .or_else(|| try_invoke_xml(text))
        .or_else(|| try_tool_use_xml(text))
        .or_else(|| try_inline_content(text))
        .or_else(|| try_tool_marker(text))
    {
        return Ok(decision);
    }

    if text.is_empty() {
        return Err(ProviderError::Malformed(
            "model returned an empty response".into(),
        ));
    }

    Ok(FinishDecision::Final(text.to_string()))
}

fn try_json(text: &str) -> Option<FinishDecision> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    decision_from_value(value)
}

fn try_code_block(text: &str) -> Option<FinishDecision> {
    let start = text.find("```json")? + "```json".len();
    let rest = &text[start..];
    let end = rest.find("```")?;
    let json = rest[..end].trim();
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    decision_from_value(value)
}

fn try_object(text: &str) -> Option<FinishDecision> {
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    if start >= end {
        return None;
    }
    let json = &text[start..=end];
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    decision_from_value(value)
}

/// One call stays a `ToolCall`, unless there is something to say about it.
fn calls_decision(mut calls: Vec<ToolRequest>) -> FinishDecision {
    match calls.as_mut_slice() {
        [ToolRequest {
            name,
            arguments,
            problem: None,
        }] => FinishDecision::ToolCall {
            name: std::mem::take(name),
            arguments: arguments.take(),
        },
        _ => FinishDecision::ToolCalls(calls),
    }
}

/// Reads JSON calls that follow each other, as a list, on lines of their own, or each in
/// a fence of its own. Anything else between them ends the batch, since the calls after
/// it may be based on a result that the model made up. Only in a list, where everything
/// is meant to be a call, does something else count as a call that can't be read.
fn try_call_list(text: &str) -> Option<FinishDecision> {
    let start = text.find('{')?;
    let in_list = text[..start].trim_end().ends_with('[');
    let mut rest = &text[start..];
    let mut calls = Vec::new();
    while rest.starts_with(|c: char| c == '{' || in_list && c != ']') {
        match next_value(rest) {
            Ok((value, after)) => {
                if !is_call(&value) && (!in_list || calls.is_empty()) {
                    break;
                }
                calls.push(call_from_value(value));
                rest = after;
            }
            Err(problem) => {
                if in_list || rest.contains("\"tool\"") || rest.contains("\"arguments\"") {
                    calls.push(broken_json(problem, LOST));
                }
                break;
            }
        }
        rest = rest.trim_start_matches([' ', '\t', '\r', '\n', ',']);
        while !in_list && rest.starts_with("```") {
            rest = rest.trim_start_matches('`');
            rest = rest.strip_prefix("json").unwrap_or(rest).trim_start();
        }
    }
    (calls.len() > 1 && calls[0].problem.is_none()).then(|| calls_decision(calls))
}

/// Reads a batch whose JSON has a mistake in it, up to that mistake.
fn try_broken_batch(text: &str) -> Option<FinishDecision> {
    static OPENING: LazyLock<Regex> = LazyLock::new(|| {
        let kind = r#""(type|response_type)"\s*:\s*"\w*"\s*,\s*"#;
        let list = r#""(calls|tool_calls|tools)"\s*:\s*\["#;
        Regex::new(&format!(r"\A\{{\s*({kind})?{list}")).expect("valid batch regex")
    });
    let text = &text[text.find('{')?..];
    let mut rest = &text[OPENING.find(text)?.end()..];
    let mut calls = Vec::new();
    loop {
        // A brace too many is harmless.
        rest = rest.trim_start_matches([' ', '\t', '\r', '\n', ',', '}']);
        if rest.is_empty() || rest.starts_with(']') || rest.starts_with("```") {
            break;
        }
        match next_value(rest) {
            Ok((value, after)) => {
                calls.push(call_from_value(value));
                rest = after;
            }
            Err(problem) => {
                calls.push(broken_json(problem, LOST));
                break;
            }
        }
    }
    if calls.is_empty() {
        calls.push(no_calls());
    }
    Some(calls_decision(calls))
}

/// Reads the JSON value at the start of the text, and returns it with what follows.
fn next_value(text: &str) -> Result<(serde_json::Value, &str), serde_json::Error> {
    let mut values = serde_json::Deserializer::from_str(text).into_iter();
    match values.next() {
        Some(value) => value.map(|value| (value, &text[values.byte_offset()..])),
        None => Ok((serde_json::Value::Null, "")),
    }
}

const LOST: &str = "Any calls after it in the same reply were lost too. Send them again.";

fn broken_json(problem: serde_json::Error, advice: &str) -> ToolRequest {
    let problem = format!("it is not valid JSON ({problem}, counted from its start). {advice}");
    ToolRequest::unreadable(None, serde_json::Value::Null, problem)
}

fn no_calls() -> ToolRequest {
    let problem = "`calls` must be a list with at least one call.";
    ToolRequest::unreadable(None, serde_json::Value::Null, problem)
}

/// Whether this can only be meant as a call. Data can have a `name` too.
fn is_call(value: &serde_json::Value) -> bool {
    let has_arguments = value.get("arguments").or_else(|| value.get("parameters"));
    value["tool"].is_string()
        || value["name"].is_string() && has_arguments.is_some()
        || value["function"]["name"].is_string()
}

/// Reads one call of a batch.
fn call_from_value(value: serde_json::Value) -> ToolRequest {
    // OpenAI's format has the call in a `function` object, and its arguments as text.
    let call = match &value["function"] {
        function if function.is_object() => function,
        _ => &value,
    };
    let name = call["tool"].as_str().or_else(|| call["name"].as_str());
    let Some(name) = name.filter(|name| !name.trim().is_empty()) else {
        let problem = "it has no tool name. Each call must look like \
                       {\"tool\":\"read_file\",\"arguments\":{\"path\":\"src/main.rs\"}}";
        return ToolRequest::unreadable(None, value, problem);
    };
    let arguments = call.get("arguments").or_else(|| call.get("parameters"));
    let decoded = match arguments {
        None | Some(serde_json::Value::Null) => Some(serde_json::json!({})),
        Some(serde_json::Value::String(text)) => serde_json::from_str(text).ok(),
        Some(other) => Some(other.clone()),
    };
    match decoded.filter(serde_json::Value::is_object) {
        Some(arguments) => ToolRequest::new(name, arguments),
        None => {
            let arguments = arguments.cloned().unwrap_or_default();
            ToolRequest::unreadable(Some(name), arguments, "`arguments` must be a JSON object.")
        }
    }
}

/// Reads the first block of this markup, and those that follow it with nothing but space
/// between them. As with JSON, anything else ends the batch.
fn try_blocks(
    text: &str,
    open: &str,
    close: &str,
    read: impl Fn(&str) -> Option<Vec<ToolRequest>>,
) -> Option<FinishDecision> {
    let mut rest = &text[text.find(open)?..];
    let mut calls = Vec::new();
    let mut any = false;
    while rest.starts_with(open) {
        let unreadable = |problem: &str| {
            let name = None;
            ToolRequest::unreadable(name, serde_json::Value::Null, problem)
        };
        let Some(end) = rest.find(close) else {
            // A tag without anything after it is no call.
            if rest[open.len()..].trim_matches(['>', ' ', '\n']).is_empty() {
                break;
            }
            calls.push(unreadable(&format!(
                "it is cut off, without `{close}` at its end. Send it again."
            )));
            break;
        };
        let end = end + close.len();
        let read = read(&rest[..end]);
        any |= read.is_some();
        calls.extend(read.unwrap_or_else(|| {
            vec![unreadable(&format!(
                "`{}` can't be read. Use the JSON format.",
                crate::agent::context::clip_end(&rest[..end], 200)
            ))]
        }));
        rest = rest[end..].trim_start();
    }
    any.then(|| calls_decision(calls))
}

/// Finds batches in markup before JSON is looked for, because the arguments of the calls
/// can contain JSON. Markup inside of JSON is left alone.
fn try_markup_batch(text: &str) -> Option<FinishDecision> {
    let markup = text.find('<')?;
    if text.find('{').is_some_and(|brace| brace < markup) {
        return None;
    }
    try_tool_call_xml(text)
        .or_else(|| try_invoke_xml(text))
        .or_else(|| try_tool_use_xml(text))
        .or_else(|| try_tool_marker(text))
        .filter(|decision| matches!(decision, FinishDecision::ToolCalls(calls) if calls.len() > 1))
}

fn try_tool_marker(text: &str) -> Option<FinishDecision> {
    let (open, close) = ("<|tool_call_start|>", "<|tool_call_end|>");
    try_blocks(text, open, close, |block| {
        let call = block.strip_prefix(open)?.strip_suffix(close)?.trim();
        let call = call
            .strip_prefix('[')
            .and_then(|c| c.strip_suffix(']'))
            .unwrap_or(call)
            .trim();
        if let Some(call) = python_call(call) {
            return Some(vec![call]);
        }
        let calls = split_python_calls(call).into_iter();
        let calls = calls.map(|text| {
            python_call(text).ok_or_else(|| {
                let problem = "it can't be read. Use the JSON format.";
                ToolRequest::unreadable(None, text.into(), problem)
            })
        });
        let calls: Vec<_> = calls.collect();
        let any = calls.iter().any(Result::is_ok);
        any.then(|| calls.into_iter().map(|c| c.unwrap_or_else(|c| c)).collect())
    })
}

/// Reads `name(argument='text')`.
fn python_call(call: &str) -> Option<ToolRequest> {
    let open = call.find('(')?;
    let close = call.rfind(')')?;
    let arguments = parse_python_args(call.get(open + 1..close)?)?;
    Some(ToolRequest::new(call[..open].trim(), arguments))
}

/// Splits `a(x='1'), b(y='2')` at the commas between the calls.
fn split_python_calls(text: &str) -> Vec<&str> {
    let (mut quote, mut depth, mut start) = (None, 0, 0);
    let mut calls = Vec::new();
    for (i, c) in text.char_indices() {
        match c {
            '\'' | '"' if quote.is_none() => quote = Some(c),
            c if quote == Some(c) => quote = None,
            _ if quote.is_some() => {}
            '(' => depth += 1,
            ')' => depth -= 1,
            ',' if depth == 0 => {
                calls.push(text[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    calls.push(text[start..].trim());
    calls.retain(|call| !call.is_empty());
    calls
}

fn try_tool_call_xml(text: &str) -> Option<FinishDecision> {
    let (open, close) = ("<tool_call>", "</tool_call>");
    try_blocks(text, open, close, |block| {
        let inner = block.strip_prefix(open)?.strip_suffix(close)?;
        if inner.trim_start().starts_with('{') {
            let call = serde_json::from_str(inner).map(call_from_value);
            return Some(vec![
                call.unwrap_or_else(|e| broken_json(e, "Send it again."))
            ]);
        }
        tool_call_block(inner).map(|call| vec![call])
    })
}

fn tool_call_block(inner: &str) -> Option<ToolRequest> {
    let name_end = inner.find('<').unwrap_or(inner.len());
    let name = inner[..name_end].trim().to_string();
    if name.is_empty() {
        return None;
    }

    let mut arguments = serde_json::Map::new();
    let mut rest = &inner[name_end..];
    while let Some(ak_open) = rest.find("<arg_key>") {
        let key_start = ak_open + "<arg_key>".len();
        let key_end = rest[key_start..].find("</arg_key>")? + key_start;
        let key = rest[key_start..key_end].trim().to_string();

        let after_key = &rest[key_end + "</arg_key>".len()..];
        let av_open = after_key.find("<arg_value>")? + "<arg_value>".len();
        let av_end = after_key[av_open..].find("</arg_value>")? + av_open;
        let value = after_key[av_open..av_end].to_string();

        arguments.insert(key, serde_json::Value::String(value));
        rest = &after_key[av_end + "</arg_value>".len()..];
    }

    Some(ToolRequest::new(name, arguments.into()))
}

fn try_invoke_xml(text: &str) -> Option<FinishDecision> {
    try_blocks(text, "<invoke", "</invoke>", |block| {
        let name = attr_value(block, "name").filter(|name| !name.is_empty())?;
        Some(vec![parameters_block(name, block)?])
    })
}

/// Reads the `<parameter>` tags of a call.
fn parameters_block(name: String, block: &str) -> Option<ToolRequest> {
    let mut arguments = serde_json::Map::new();
    let mut rest = block;
    while let Some(p_open) = rest.find("<parameter") {
        let tag_end = rest[p_open..].find('>')? + p_open;
        let after_tag = &rest[tag_end + 1..];
        let close_pos = after_tag.find("</parameter>")?;
        let inner = after_tag[..close_pos].trim().to_string();
        let tag = &rest[p_open..=tag_end];

        let key = attr_value(tag, "name")
            .filter(|k| !k.is_empty())
            .unwrap_or_else(|| first_attr_name(tag).unwrap_or_else(|| "value".to_string()));

        let value = if inner.is_empty() {
            attr_value(tag, "command")
                .or_else(|| attr_value(tag, "namecommand"))
                .unwrap_or_default()
        } else {
            inner
        };

        arguments.insert(key, serde_json::Value::String(value));
        rest = &after_tag[close_pos + "</parameter>".len()..];
    }

    if name == "run_command" && !arguments.contains_key("command") {
        if let Some(v) = arguments.values().next().cloned() {
            arguments.insert("command".to_string(), v);
        }
    }

    Some(ToolRequest::new(name, arguments.into()))
}

fn attr_value(haystack: &str, attr: &str) -> Option<String> {
    let marker = format!("{attr}=\"");
    let s = haystack.find(&marker)? + marker.len();
    let end = haystack[s..].find('"')? + s;
    Some(haystack[s..end].to_string())
}

fn first_attr_name(tag: &str) -> Option<String> {
    let bytes = tag.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_alphabetic() {
            let start = i;
            let mut j = i;
            while j < bytes.len() && bytes[j] != b'=' && !bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            let name = &tag[start..j];
            if !name.is_empty() {
                return Some(name.to_string());
            }
            i = j;
        } else {
            i += 1;
        }
    }
    None
}

fn try_tool_use_xml(text: &str) -> Option<FinishDecision> {
    try_blocks(text, "<tool_use", "</tool_use>", |block| {
        let name = attr_value(block, "name")
            .filter(|n| !n.is_empty())
            .or_else(|| {
                let fn_pos = block.find("<function")?;
                let fn_tag_end = block[fn_pos..].find('>')? + fn_pos;
                attr_value(&block[fn_pos..=fn_tag_end], "name")
            })?;
        Some(vec![parameters_block(name, block)?])
    })
}

fn decision_from_value(value: serde_json::Value) -> Option<FinishDecision> {
    let obj = value.as_object()?;

    let kind = obj
        .get("type")
        .and_then(|v| v.as_str())
        .or_else(|| obj.get("response_type").and_then(|v| v.as_str()));

    let has_text = ["content", "text", "answer"]
        .iter()
        .any(|key| obj.get(*key).is_some_and(|v| v.is_string()));
    let is_batch = match kind {
        Some("final" | "answer") => false,
        Some(kind) if BATCH_KINDS.contains(&kind) => true,
        Some(kind) if CALL_KINDS.contains(&kind) => !value["tool"].is_string(),
        _ => !has_text && !is_call(&value),
    };
    let calls = ["calls", "tool_calls", "tools"]
        .iter()
        .find_map(|key| obj.get(*key).filter(|calls| !calls.is_null()));
    if let (true, Some(calls)) = (is_batch, calls) {
        let calls: Vec<_> = match calls {
            serde_json::Value::Array(calls) => calls.iter().cloned().map(call_from_value).collect(),
            serde_json::Value::Object(_) => vec![call_from_value(calls.clone())],
            _ => Vec::new(),
        };
        return Some(match calls.is_empty() {
            true => FinishDecision::ToolCalls(vec![no_calls()]),
            false => calls_decision(calls),
        });
    }

    match kind {
        Some("final" | "answer") => {
            let content = obj
                .get("content")
                .and_then(|v| v.as_str())
                .or_else(|| obj.get("text").and_then(|v| v.as_str()))
                .unwrap_or("Done.")
                .to_string();
            Some(FinishDecision::Final(content))
        }
        Some("tool" | "tool_call") => {
            let tool = obj.get("tool").and_then(|v| v.as_str())?.to_string();
            let arguments = obj
                .get("arguments")
                .cloned()
                .unwrap_or(serde_json::Value::Object(Default::default()));
            Some(FinishDecision::ToolCall {
                name: tool,
                arguments,
            })
        }

        _ => {
            if let Some(content) = obj
                .get("content")
                .and_then(|v| v.as_str())
                .or_else(|| obj.get("text").and_then(|v| v.as_str()))
                .or_else(|| obj.get("answer").and_then(|v| v.as_str()))
            {
                return Some(FinishDecision::Final(content.to_string()));
            }

            let tool = obj
                .get("tool")
                .and_then(|v| v.as_str())
                .or_else(|| obj.get("name").and_then(|v| v.as_str()));
            if let Some(tool) = tool {
                let arguments = obj
                    .get("arguments")
                    .or_else(|| obj.get("parameters"))
                    .cloned()
                    .unwrap_or(serde_json::Value::Object(Default::default()));
                return Some(FinishDecision::ToolCall {
                    name: tool.to_string(),
                    arguments,
                });
            }
            None
        }
    }
}

fn try_inline_content(text: &str) -> Option<FinishDecision> {
    for key in ["content", "text", "answer"] {
        let pat = format!("\"{key}\"");
        let kpos = text.find(&pat)?;
        let mut i = kpos + pat.len();
        while i < text.len() && (text.as_bytes()[i] == b':' || text.as_bytes()[i] == b' ') {
            i += 1;
        }
        if i >= text.len() || text.as_bytes()[i] != b'"' {
            continue;
        }
        let start = i + 1;
        if let Some(end) = text[start..].find('"') {
            if start + end > 0 && text.as_bytes()[start + end - 1] == b'\\' {
                continue;
            }
            return Some(FinishDecision::Final(unescape_json(
                &text[start..start + end],
            )));
        }
    }
    None
}

fn parse_python_args(input: &str) -> Option<serde_json::Value> {
    let mut object = serde_json::Map::new();
    let mut current = String::new();
    let mut parts = Vec::new();
    let mut quote = None;

    for character in input.chars() {
        match character {
            '\'' | '"' if quote.is_none() => {
                quote = Some(character);
                current.push(character);
            }
            '\'' | '"' if quote == Some(character) => {
                quote = None;
                current.push(character);
            }
            ',' if quote.is_none() => {
                parts.push(current.trim().to_string());
                current.clear();
            }
            _ => current.push(character),
        }
    }
    if !current.trim().is_empty() {
        parts.push(current.trim().to_string());
    }

    for part in parts {
        let (key, value) = part.split_once('=')?;
        let key = key.trim();
        let value = value.trim();
        let value = value
            .strip_prefix('\'')
            .and_then(|v| v.strip_suffix('\''))
            .or_else(|| value.strip_prefix('"').and_then(|v| v.strip_suffix('"')))?;
        object.insert(
            key.to_string(),
            serde_json::Value::String(value.to_string()),
        );
    }

    Some(serde_json::Value::Object(object))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_final_json() {
        let d = parse_decision(r#"{"type":"final","content":"hello"}"#).unwrap();
        assert!(matches!(d, FinishDecision::Final(s) if s == "hello"));
    }

    #[test]
    fn parses_tool_json() {
        let d = parse_decision(r#"{"type":"tool","tool":"read_file","arguments":{"path":"x"}}"#)
            .unwrap();
        match d {
            FinishDecision::ToolCall { name, .. } => assert_eq!(name, "read_file"),
            _ => panic!("expected tool call"),
        }
    }

    #[test]
    fn parses_fenced_block() {
        let d = parse_decision("```json\n{\"type\":\"final\",\"content\":\"yo\"}\n```").unwrap();
        assert!(matches!(d, FinishDecision::Final(s) if s == "yo"));
    }

    #[test]
    fn parses_prose_with_json() {
        let d = parse_decision("Sure! {\"type\":\"final\",\"content\":\"hi\"} done").unwrap();
        assert!(matches!(d, FinishDecision::Final(s) if s == "hi"));
    }

    #[test]
    fn treats_plain_text_as_final() {
        let d = parse_decision("Just do it").unwrap();
        assert!(matches!(d, FinishDecision::Final(s) if s == "Just do it"));
    }

    #[test]
    fn parses_claude_xml_tool_call() {
        let d = parse_decision(
            "<tool_call>list_files<arg_key>path</arg_key><arg_value>src</arg_value></tool_call>",
        )
        .unwrap();
        match d {
            FinishDecision::ToolCall { name, arguments } => {
                assert_eq!(name, "list_files");
                assert_eq!(arguments["path"], "src");
            }
            _ => panic!("expected tool call"),
        }
    }

    #[test]
    fn parses_xml_tool_call_with_multiple_args() {
        let d = parse_decision(
            "<tool_call>edit_file<arg_key>path</arg_key><arg_value>a.rs</arg_value>\
             <arg_key>old</arg_key><arg_value>foo</arg_value>\
             <arg_key>new</arg_key><arg_value>bar</arg_value></tool_call>",
        )
        .unwrap();
        match d {
            FinishDecision::ToolCall { name, arguments } => {
                assert_eq!(name, "edit_file");
                assert_eq!(arguments["path"], "a.rs");
                assert_eq!(arguments["old"], "foo");
                assert_eq!(arguments["new"], "bar");
            }
            _ => panic!("expected tool call"),
        }
    }

    #[test]
    fn parses_json_with_spaces_and_no_type() {
        let d = parse_decision("{\"content\": \"hello world\"}").unwrap();
        assert!(matches!(d, FinishDecision::Final(s) if s == "hello world"));
    }

    #[test]
    fn parses_typed_json_with_spaces() {
        let d = parse_decision("{\"type\": \"final\", \"content\": \"hi\"}").unwrap();
        assert!(matches!(d, FinishDecision::Final(s) if s == "hi"));
    }

    #[test]
    fn extracts_inline_content_from_loose_json() {
        let d = parse_decision("{\"answer\":\"the result\"}").unwrap();
        assert!(matches!(d, FinishDecision::Final(s) if s == "the result"));
    }

    #[test]
    fn parses_name_parameters_format() {
        let d = parse_decision(r#"{"name":"run_command","parameters":{"command":"ls"}}"#).unwrap();
        match d {
            FinishDecision::ToolCall { name, arguments } => {
                assert_eq!(name, "run_command");
                assert_eq!(arguments["command"], "ls");
            }
            _ => panic!("expected tool call"),
        }
    }

    #[test]
    fn parses_pipe_tool_call_markers() {
        let d = parse_decision(
            "<|tool_call_start|>[write_file(path='a.rs', content='x')]<|tool_call_end|>",
        )
        .unwrap();
        match d {
            FinishDecision::ToolCall { name, arguments } => {
                assert_eq!(name, "write_file");
                assert_eq!(arguments["path"], "a.rs");
            }
            _ => panic!("expected tool call"),
        }
    }

    #[test]
    fn parses_pipe_markers_without_brackets() {
        let d =
            parse_decision("<|tool_call_start|>read_file(path='b.rs')<|tool_call_end|>").unwrap();
        match d {
            FinishDecision::ToolCall { name, .. } => assert_eq!(name, "read_file"),
            _ => panic!("expected tool call"),
        }
    }

    #[test]
    fn parses_invoke_xml() {
        let d = parse_decision(
            "<invoke name=\"read_file\"><parameter name=\"path\">src/main.rs</parameter></invoke>",
        )
        .unwrap();
        match d {
            FinishDecision::ToolCall { name, arguments } => {
                assert_eq!(name, "read_file");
                assert_eq!(arguments["path"], "src/main.rs");
            }
            _ => panic!("expected tool call"),
        }
    }

    #[test]
    fn parses_malformed_invoke_with_attr_value() {
        let d = parse_decision(
            "<dots_function_call>\n<invoke name=\"run_command\">\n\
             <parameter namecommand=\"rustc test_dbg.rs -o test_dbg && ./test_dbg\" path=\".\" timeout_secs=30>\n\
             </parameter>\n</invoke>",
        )
        .unwrap();
        match d {
            FinishDecision::ToolCall { name, arguments } => {
                assert_eq!(name, "run_command");
                assert_eq!(
                    arguments["command"],
                    "rustc test_dbg.rs -o test_dbg && ./test_dbg"
                );
            }
            _ => panic!("expected tool call"),
        }
    }

    const A: &str = r#"{"type":"tool","tool":"read_file","arguments":{"path":"a"}}"#;
    const B: &str = r#"{"type":"tool","tool":"write_file","arguments":{"path":"b","content":"x"}}"#;

    /// The names of the calls, with "!" for one that can't be read. "final" for an answer.
    fn names(reply: &str) -> String {
        match parse_decision(reply).unwrap() {
            FinishDecision::Final(_) => "final".into(),
            FinishDecision::ToolCall { name, .. } => format!("one {name}"),
            FinishDecision::ToolCalls(calls) => {
                let names = calls.iter().map(|call| match call.problem {
                    None => call.name.as_str(),
                    Some(_) => "!",
                });
                names.collect::<Vec<_>>().join(" ")
            }
        }
    }

    #[test]
    fn parses_batches_in_all_formats() {
        let both = "read_file write_file";
        let (a, b) = (
            r#"<invoke name="read_file"><parameter name="path">a</parameter></invoke>"#,
            r#"<invoke name="write_file"><parameter name="path">b</parameter></invoke>"#,
        );
        for reply in [
            format!(r#"{{"type":"tools","calls":[{A},{B}]}}"#),
            format!(r#"{{"type":"tool","calls":[{A},{B}]}}"#),
            format!(r#"{{"type":"tools","content":"Both.","calls":[{A},{B}]}}"#),
            format!(r#"{{"calls":[{A},{B}]}}"#),
            format!("I'll do both.\n{{\"type\":\"tools\",\"calls\":[{A},{B}]}}\nOK?"),
            format!("```json\n{{\"type\":\"tools\",\"calls\":[{A},{B}]}}\n```"),
            format!("[{A},{B}]"),
            format!("```json\n[\n{A},\n{B}\n]\n```"),
            format!("{A}\n{B}"),
            format!("Both:\n{A}\n\n{B}\nDone."),
            format!("```json\n{A}\n```\n\n```json\n{B}\n```"),
            format!("<tool_call>{A}</tool_call>\n<tool_call>\n{B}\n</tool_call>"),
            "<tool_call>read_file<arg_key>path</arg_key><arg_value>a</arg_value></tool_call>\
             <tool_call>write_file<arg_key>path</arg_key><arg_value>b</arg_value></tool_call>"
                .into(),
            format!("<function_calls>\n{a}\n{b}\n</function_calls>"),
            format!("{a}{b}")
                .replace("<invoke", "<tool_use")
                .replace("</invoke", "</tool_use"),
            "<|tool_call_start|>[read_file(path='a'), write_file(path='b', content='(1, 2)')]\
             <|tool_call_end|>"
                .into(),
            "<|tool_call_start|>read_file(path='a')<|tool_call_end|>\n\
             <|tool_call_start|>write_file(path='b')<|tool_call_end|>"
                .into(),
            r#"{"tool_calls":[
                {"type":"function","function":{"name":"read_file","arguments":"{\"path\":\"a\"}"}},
                {"id":"1","function":{"name":"write_file","arguments":{"path":"b"}}}]}"#
                .into(),
        ] {
            assert_eq!(names(&reply), both, "{reply}");
            let FinishDecision::ToolCalls(calls) = parse_decision(&reply).unwrap() else {
                panic!();
            };
            assert_eq!(calls[0].arguments["path"], "a", "{reply}");
            assert_eq!(calls[1].arguments["path"], "b", "{reply}");
        }
        // One call is no batch.
        for reply in [
            format!(r#"{{"type":"tools","calls":[{A}]}}"#),
            format!("[{A}]"),
            format!("<tool_call>{A}</tool_call>"),
            format!("<tool_call>{A}</tool_call>\n<tool_call>\n"),
        ] {
            assert_eq!(names(&reply), "one read_file", "{reply}");
        }
    }

    #[test]
    fn calls_after_anything_else_are_not_part_of_the_batch() {
        for (reply, expected) in [
            // As before: only the first call counts.
            (
                format!(
                    "<tool_call>{A}</tool_call>\n<tool_response>ok</tool_response>\n\
                     <tool_call>{B}</tool_call>"
                ),
                "one read_file",
            ),
            (
                "<invoke name=\"a\"></invoke>\nIt says 1, so:\n<invoke name=\"b\"></invoke>".into(),
                "one a",
            ),
            (
                format!("```json\n{A}\n```\nResult:\n```\nold\n```\n```json\n{B}\n```"),
                "one read_file",
            ),
            (
                format!(
                    "```json\n{A}\n```\n```json\n{{\"result\":\"old\"}}\n```\n```json\n{B}\n```"
                ),
                "one read_file",
            ),
            (
                "<|tool_call_start|>a()<|tool_call_end|>1<|tool_call_start|>b()<|tool_call_end|>"
                    .into(),
                "one a",
            ),
            // The batch goes up to there.
            (
                format!(
                    "<tool_call>{A}</tool_call><tool_call>{A}</tool_call>\nOK.\n\
                     <tool_call>{B}</tool_call>"
                ),
                "read_file read_file",
            ),
            (
                format!("{A}\n{A}\n{{\"result\":1}}\n{B}"),
                "read_file read_file",
            ),
            (
                format!("{{\"type\":\"tools\",\"calls\":[{A},{A}]}}\n{{\"result\":1}}\n{B}"),
                "read_file read_file",
            ),
            // In a list, a made-up result is a call that can't be read.
            (
                format!(r#"{{"type":"tools","calls":[{A},{{"result":"old"}},{B}]}}"#),
                "read_file ! write_file",
            ),
            (
                format!(r#"[{A},{{"result":"old"}},{B}]"#),
                "read_file ! write_file",
            ),
        ] {
            assert_eq!(names(&reply), expected, "{reply}");
        }
    }

    #[test]
    fn json_in_the_arguments_of_a_batch_is_not_a_decision() {
        let json = r#"{"name":"pkg","content":"x"}"#;
        let call = |name: &str| {
            format!(
                "<invoke name=\"{name}\"><parameter name=\"content\">{json}</parameter></invoke>"
            )
        };
        let reply = call("a") + &call("b");
        assert_eq!(names(&reply), "a b");
    }

    #[test]
    fn answers_and_data_are_not_batches() {
        for reply in [
            format!("Lines such as `{A}` or `{B}` are calls."),
            r#"[{"name":"Bob","age":3},{"name":"Al"}]"#.into(),
            "{\"name\":\"Bob\"}\n{\"name\":\"Al\"}".into(),
            r#"{"type":"final","content":"see","calls":[]}"#.into(),
            format!(r#"{{"content":"see","calls":[{A}]}}"#),
            r#"<tool_call>{"type":"final","content":"see"}</tool_call>"#.into(),
            serde_json::json!({"type": "final", "content": format!("{A}\n{B}")}).to_string(),
        ] {
            assert_eq!(names(&reply), "final", "{reply}");
        }
        let single = r#"{"type":"tools","tool":"x","arguments":{},"calls":null}"#;
        assert_eq!(names(single), "one x");
    }

    #[test]
    fn a_call_that_cannot_be_read_is_reported() {
        for (reply, expected, problem) in [
            (
                format!(r#"{{"type":"tools","calls":[{A},{{"arguments":{{}}}}]}}"#),
                "read_file !",
                "no tool name",
            ),
            (
                format!(r#"{{"type":"tools","calls":[{A},{{"tool":"x","arguments":"y"}}]}}"#),
                "read_file !",
                "must be a JSON object",
            ),
            (
                format!(r#"{{"type":"tools","calls":[{A},"write_file",{B}]}}"#),
                "read_file ! write_file",
                "no tool name",
            ),
            // A brace is missing. The content must not become the answer.
            (
                format!(
                    r#"{{"type":"tools","calls":[{A},{{"tool":"x","arguments":{{"content":"y"}},{B}]}}"#
                ),
                "read_file !",
                "not valid JSON",
            ),
            // Cut off.
            (
                format!(r#"{{"type":"tools","calls":[{A},{{"tool":"x","arguments":{{"content":"y"#),
                "read_file !",
                "not valid JSON",
            ),
            (
                format!("{A}\n{}", &B[..40]),
                "read_file !",
                "not valid JSON",
            ),
            (
                format!("<tool_call>{A}</tool_call><tool_call>{}", &B[..40]),
                "read_file !",
                "cut off",
            ),
            (
                format!("<tool_call>{{oops}}</tool_call><tool_call>{A}</tool_call>"),
                "! read_file",
                "not valid JSON",
            ),
            (
                "<invoke name=\"a\"></invoke><invoke></invoke><invoke name=\"b\"></invoke>".into(),
                "a ! b",
                "`<invoke></invoke>`",
            ),
            (
                "<|tool_call_start|>[a(x='1'), b(y=2)]<|tool_call_end|>".into(),
                "a !",
                "can't be read",
            ),
            (r#"{"type":"tools","calls":[]}"#.into(), "!", "at least one"),
        ] {
            assert_eq!(names(&reply), expected, "{reply}");
            let FinishDecision::ToolCalls(calls) = parse_decision(&reply).unwrap() else {
                panic!("{reply}");
            };
            let problems: Vec<_> = calls.iter().filter_map(|c| c.problem.as_ref()).collect();
            assert_eq!(problems.len(), 1);
            assert!(problems[0].contains(problem), "{}", problems[0]);
        }
        // Too many or too few brackets at the end lose nothing.
        for end in ["]", "", "}]}", "],}"] {
            let reply = format!(r#"{{"type":"tools","calls":[{A},{B}{end}"#);
            assert_eq!(names(&reply), "read_file write_file", "{reply}");
        }
    }

    #[test]
    fn clean_answer_strips_safety_lines() {
        assert_eq!(clean_answer("User Safety: safe\nResponse Safety: safe"), "");
        assert_eq!(
            clean_answer("Here is the answer.\nResponse Safety: safe"),
            "Here is the answer."
        );
        assert_eq!(clean_answer("just normal text"), "just normal text");
    }
}
