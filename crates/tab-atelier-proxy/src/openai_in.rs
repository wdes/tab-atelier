// SPDX-License-Identifier: MPL-2.0

//! The inbound `OpenAI` Chat Completions wire, for `codex`.
//!
//! `claude` and `catbus-agent` speak the Anthropic Messages API; `codex` speaks
//! `OpenAI` Chat Completions (`/v1/chat/completions`). The proxy accepts both
//! shapes, translates the `OpenAI` request into the internal Anthropic body,
//! runs it through the same routing, shaping and inspection path, and
//! translates the Anthropic answer back into the `OpenAI` shape the client
//! expects.
//!
//! Both halves are deliberately lossy in the same direction as
//! [`crate::openai`]: tool definitions and tool results round-trip, thinking
//! blocks do not (the `OpenAI` client has no field for them), and malformed
//! input degrades rather than panicking — a dropped request in the middle of a
//! coding turn is worse than a degraded one.

use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use serde_json::{Value, json};

/// The default `max_tokens` for an Anthropic request: `OpenAI` does not require
/// the field, Anthropic does.
const DEFAULT_MAX_TOKENS: u64 = 8192;

/// Rewrite an `OpenAI` chat-completions request as an Anthropic Messages one.
///
/// Used before the proxy's normal Anthropic request pipeline, so routing,
/// provider switching, shaping and capture all see one shape.
#[must_use]
pub fn request_to_anthropic(chat: &Value) -> Value {
    let (system_parts, messages) = messages_to_anthropic(chat);
    let mut out = json!({
        "model": chat.get("model").cloned().unwrap_or(Value::Null),
        "messages": messages,
    });
    let max = chat
        .get("max_completion_tokens")
        .or_else(|| chat.get("max_tokens"))
        .and_then(Value::as_u64);
    out["max_tokens"] = json!(max.unwrap_or(DEFAULT_MAX_TOKENS));
    if chat.get("stream").and_then(Value::as_bool).unwrap_or(false) {
        out["stream"] = json!(true);
    }
    for field in ["temperature", "top_p"] {
        if let Some(value) = chat.get(field) {
            out[field] = value.clone();
        }
    }
    if let Some(stop) = chat.get("stop") {
        let stops: Vec<Value> = match stop {
            Value::String(s) => vec![json!(s)],
            Value::Array(a) => a.clone(),
            _ => Vec::new(),
        };
        if !stops.is_empty() {
            out["stop_sequences"] = json!(stops);
        }
    }
    if let Some(user) = chat.get("user").and_then(Value::as_str) {
        out["metadata"] = json!({"user_id": user});
    }
    convert_tools(chat, &mut out);
    if let Some(choice) = chat.get("tool_choice").and_then(tool_choice_to_anthropic) {
        out["tool_choice"] = choice;
    }
    if !system_parts.is_empty() {
        out["system"] = json!(system_parts);
    }
    out
}

fn messages_to_anthropic(chat: &Value) -> (Vec<Value>, Vec<Value>) {
    let mut system_parts: Vec<Value> = Vec::new();
    let mut messages: Vec<Value> = Vec::new();
    let mut pending_tool_results: Vec<Value> = Vec::new();
    if let Some(instructions) = chat.get("instructions").and_then(Value::as_str) {
        push_system(&mut system_parts, instructions);
    }
    if let Some(turns) = chat.get("messages").and_then(Value::as_array) {
        for turn in turns {
            let role = turn.get("role").and_then(Value::as_str).unwrap_or("user");
            match role {
                "system" | "developer" => {
                    flush_tool_results(&mut messages, &mut pending_tool_results);
                    push_system(&mut system_parts, &text_of(turn.get("content")));
                }
                "tool" => {
                    let content = text_of(turn.get("content"));
                    pending_tool_results.push(json!({
                        "type": "tool_result",
                        "tool_use_id": turn.get("tool_call_id").cloned().unwrap_or(Value::Null),
                        "content": content,
                    }));
                }
                "assistant" => {
                    flush_tool_results(&mut messages, &mut pending_tool_results);
                    push_message(&mut messages, "assistant", assistant_blocks(turn));
                }
                _ => {
                    flush_tool_results(&mut messages, &mut pending_tool_results);
                    let mut blocks = Vec::new();
                    push_user_blocks(&mut blocks, turn.get("content"));
                    push_message(&mut messages, "user", blocks);
                }
            }
        }
    }
    flush_tool_results(&mut messages, &mut pending_tool_results);
    (system_parts, messages)
}

fn assistant_blocks(turn: &Value) -> Vec<Value> {
    let mut blocks = Vec::new();
    push_text_blocks(&mut blocks, turn.get("content"));
    if let Some(calls) = turn.get("tool_calls").and_then(Value::as_array) {
        for call in calls {
            let function = call.get("function").unwrap_or(&Value::Null);
            let arguments = function.get("arguments").and_then(Value::as_str).unwrap_or("{}");
            let input = serde_json::from_str::<Value>(arguments).unwrap_or_else(|_| json!({}));
            blocks.push(json!({
                "type": "tool_use",
                "id": call.get("id").cloned().unwrap_or_else(|| json!("toolu_unknown")),
                "name": function.get("name").cloned().unwrap_or_else(|| json!("tool")),
                "input": input,
            }));
        }
    }
    blocks
}

fn convert_tools(chat: &Value, out: &mut Value) {
    let Some(parts) = chat.get("tools").and_then(Value::as_array) else {
        return;
    };
    let tools: Vec<Value> = parts
        .iter()
        .filter_map(|tool| {
            if tool.get("name").is_some() || tool.get("input_schema").is_some() {
                return Some(tool.clone());
            }
            let function = tool.get("function")?;
            let name = function.get("name")?.as_str()?;
            let mut converted = json!({
                "name": name,
                "input_schema": function.get("parameters").cloned().unwrap_or_else(|| json!({"type": "object", "properties": {}})),
            });
            if let Some(description) = function.get("description").and_then(Value::as_str) {
                converted["description"] = json!(description);
            }
            Some(converted)
        })
        .collect();
    if !tools.is_empty() {
        out["tools"] = json!(tools);
    }
}

fn tool_choice_to_anthropic(choice: &Value) -> Option<Value> {
    match choice {
        Value::String(s) => match s.as_str() {
            "none" => Some(json!({"type": "none"})),
            "required" => Some(json!({"type": "any"})),
            "auto" => Some(json!({"type": "auto"})),
            _ => None,
        },
        Value::Object(_) => {
            let name = choice
                .get("function")
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
                .or_else(|| choice.get("name").and_then(Value::as_str));
            name.map(|name| json!({"type": "tool", "name": name}))
        }
        _ => None,
    }
}

fn push_system(parts: &mut Vec<Value>, text: &str) {
    if !text.is_empty() {
        parts.push(json!({"type": "text", "text": text}));
    }
}

fn text_of(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| {
                part.get("text")
                    .and_then(Value::as_str)
                    .or_else(|| part.get("content").and_then(Value::as_str))
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn push_text_blocks(blocks: &mut Vec<Value>, content: Option<&Value>) {
    match content {
        Some(Value::String(s)) if !s.is_empty() => blocks.push(json!({"type": "text", "text": s})),
        Some(Value::Array(parts)) => {
            for part in parts {
                if let Some(text) = part.get("text").and_then(Value::as_str) {
                    if !text.is_empty() {
                        blocks.push(json!({"type": "text", "text": text}));
                    }
                } else if let Some(refusal) = part.get("refusal").and_then(Value::as_str) {
                    blocks.push(json!({"type": "text", "text": refusal}));
                }
            }
        }
        _ => {}
    }
}

fn push_user_blocks(blocks: &mut Vec<Value>, content: Option<&Value>) {
    match content {
        Some(Value::String(s)) => blocks.push(json!({"type": "text", "text": s})),
        Some(Value::Array(parts)) => {
            for part in parts {
                let kind = part.get("type").and_then(Value::as_str).unwrap_or("");
                match kind {
                    "text" | "input_text" => {
                        if let Some(text) = part.get("text").and_then(Value::as_str) {
                            blocks.push(json!({"type": "text", "text": text}));
                        }
                    }
                    "image_url" | "input_image" => {
                        let url = part
                            .get("image_url")
                            .and_then(|u| u.as_str().or_else(|| u.get("url").and_then(Value::as_str)))
                            .or_else(|| part.get("image_url").and_then(Value::as_str));
                        if let Some(block) = image_block(url) {
                            blocks.push(block);
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

fn image_block(url: Option<&str>) -> Option<Value> {
    let url = url?;
    if let Some(rest) = url.strip_prefix("data:") {
        let (meta, data) = rest.split_once(',')?;
        let media_type = meta.strip_suffix(";base64").unwrap_or("image/png");
        Some(json!({
            "type": "image",
            "source": {"type": "base64", "media_type": media_type, "data": data},
        }))
    } else {
        Some(json!({"type": "image", "source": {"type": "url", "url": url}}))
    }
}

fn flush_tool_results(messages: &mut Vec<Value>, pending: &mut Vec<Value>) {
    if pending.is_empty() {
        return;
    }
    let blocks = std::mem::take(pending);
    push_message(messages, "user", blocks);
}

fn push_message(messages: &mut Vec<Value>, role: &str, blocks: Vec<Value>) {
    if blocks.is_empty() {
        return;
    }
    if let Some(last) = messages.last_mut()
        && last.get("role").and_then(Value::as_str) == Some(role)
        && let Some(content) = last.get_mut("content").and_then(Value::as_array_mut)
    {
        content.extend(blocks);
        return;
    }
    messages.push(json!({"role": role, "content": blocks}));
}

/// Translate an Anthropic Messages response into an `OpenAI` Chat Completion.
#[must_use]
pub fn response_to_chat(anthropic: &Value) -> Value {
    let mut text = String::new();
    let mut tool_calls = Vec::new();
    if let Some(blocks) = anthropic.get("content").and_then(Value::as_array) {
        for block in blocks {
            match block.get("type").and_then(Value::as_str) {
                Some("text") => {
                    if let Some(chunk) = block.get("text").and_then(Value::as_str) {
                        text.push_str(chunk);
                    }
                }
                Some("tool_use") => {
                    let arguments = block.get("input").map_or_else(
                        || "{}".to_owned(),
                        |input| serde_json::to_string(input).unwrap_or_else(|_| "{}".to_owned()),
                    );
                    tool_calls.push(json!({
                        "id": block.get("id").cloned().unwrap_or_else(|| json!("toolu_unknown")),
                        "type": "function",
                        "function": {
                            "name": block.get("name").cloned().unwrap_or_else(|| json!("tool")),
                            "arguments": arguments,
                        },
                    }));
                }
                _ => {}
            }
        }
    }
    let mut message = json!({
        "role": "assistant",
        "content": if text.is_empty() { Value::Null } else { Value::String(text) },
    });
    if !tool_calls.is_empty() {
        message["tool_calls"] = json!(tool_calls);
    }
    let prompt = anthropic
        .get("usage")
        .and_then(|u| u.get("input_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let completion = anthropic
        .get("usage")
        .and_then(|u| u.get("output_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    json!({
        "id": anthropic.get("id").cloned().unwrap_or_else(|| json!(format!("chatcmpl-{}", now()))),
        "object": "chat.completion",
        "created": now(),
        "model": anthropic.get("model").cloned().unwrap_or(Value::Null),
        "choices": [{
            "index": 0,
            "message": message,
            "finish_reason": finish_reason(anthropic.get("stop_reason").and_then(Value::as_str)),
        }],
        "usage": {
            "prompt_tokens": prompt,
            "completion_tokens": completion,
            "total_tokens": prompt + completion,
        },
    })
}

/// Translate a non-2xx Anthropic error body into the `OpenAI` error envelope.
#[must_use]
pub fn error_to_chat(status: u16, body: &[u8]) -> Value {
    let message = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|v| {
            v.get("error")
                .and_then(|e| e.get("message").and_then(Value::as_str).map(str::to_owned))
                .or_else(|| v.get("message").and_then(Value::as_str).map(str::to_owned))
        })
        .unwrap_or_else(|| String::from_utf8_lossy(body).trim().to_owned());
    json!({
        "error": {
            "message": message,
            "type": "api_error",
            "code": status,
        }
    })
}

fn finish_reason(stop: Option<&str>) -> &'static str {
    match stop {
        Some("tool_use") => "tool_calls",
        Some("max_tokens") => "length",
        Some("content_filter") => "content_filter",
        _ => "stop",
    }
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Turns an Anthropic SSE stream into `OpenAI` `chat.completion.chunk` SSE.
///
/// Line-buffered like [`crate::openai::Translator`]: a chunk boundary can fall
/// anywhere, including inside a frame.
#[derive(Debug, Default)]
pub struct ToChat {
    pending: Vec<u8>,
    id: String,
    model: String,
    created: u64,
    phase: Phase,
    blocks: BTreeMap<u64, Block>,
    next_tool: u64,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Phase {
    #[default]
    Idle,
    Streaming,
    Finished,
    Done,
}

#[derive(Debug, Clone, Copy)]
enum Block {
    Text,
    Tool(u64),
    Ignored,
}

impl ToChat {
    #[must_use]
    pub fn new() -> Self {
        Self {
            created: now(),
            ..Self::default()
        }
    }

    /// Feed raw bytes and get back `OpenAI` SSE frames for whatever completed.
    pub fn feed(&mut self, chunk: &[u8]) -> Vec<Bytes> {
        self.pending.extend_from_slice(chunk);
        let mut out = Vec::new();
        while let Some(cut) = self.pending.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.pending.drain(..=cut).collect();
            let line = String::from_utf8_lossy(&line[..line.len() - 1]);
            let line = line.trim_end_matches('\r');
            if let Some(data) = line.strip_prefix("data:") {
                self.data(data.trim(), &mut out);
            }
        }
        out
    }

    /// Flush at EOF: make sure the client sees a finish reason and `[DONE]`.
    pub fn finish(&mut self) -> Vec<Bytes> {
        let mut out = Vec::new();
        if self.phase == Phase::Streaming {
            self.send_finish("stop", &mut out);
        }
        if self.phase != Phase::Done {
            self.phase = Phase::Done;
            out.push(Bytes::from_static(b"data: [DONE]\n\n"));
        }
        out
    }

    fn data(&mut self, data: &str, out: &mut Vec<Bytes>) {
        let Ok(value) = serde_json::from_str::<Value>(data) else {
            return;
        };
        match value.get("type").and_then(Value::as_str).unwrap_or("") {
            "message_start" => self.on_message_start(&value, out),
            "content_block_start" => self.on_block_start(&value, out),
            "content_block_delta" => self.on_block_delta(&value, out),
            "message_delta" => self.on_message_delta(&value, out),
            "message_stop" => self.on_message_stop(out),
            "error" => {
                let error = error_to_chat(500, data.as_bytes());
                out.push(sse(&error));
            }
            _ => {}
        }
    }

    fn on_message_start(&mut self, value: &Value, out: &mut Vec<Bytes>) {
        let message = value.get("message").unwrap_or(&Value::Null);
        message
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("chatcmpl")
            .clone_into(&mut self.id);
        message
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or("")
            .clone_into(&mut self.model);
        if self.phase == Phase::Idle {
            self.phase = Phase::Streaming;
            self.emit(&json!({"role": "assistant", "content": ""}), None, out);
        }
    }

    fn on_block_start(&mut self, value: &Value, out: &mut Vec<Bytes>) {
        let index = value.get("index").and_then(Value::as_u64).unwrap_or(0);
        let block = value.get("content_block").unwrap_or(&Value::Null);
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                self.blocks.insert(index, Block::Text);
            }
            Some("tool_use") => {
                let tool_index = self.next_tool;
                self.next_tool += 1;
                self.blocks.insert(index, Block::Tool(tool_index));
                let delta = json!({
                    "tool_calls": [{
                        "index": tool_index,
                        "id": block.get("id").cloned().unwrap_or_else(|| json!("toolu_unknown")),
                        "type": "function",
                        "function": {
                            "name": block.get("name").cloned().unwrap_or_else(|| json!("tool")),
                            "arguments": "",
                        },
                    }],
                });
                self.emit(&delta, None, out);
            }
            _ => {
                self.blocks.insert(index, Block::Ignored);
            }
        }
    }

    fn on_block_delta(&self, value: &Value, out: &mut Vec<Bytes>) {
        let index = value.get("index").and_then(Value::as_u64).unwrap_or(0);
        let delta = value.get("delta").unwrap_or(&Value::Null);
        match delta.get("type").and_then(Value::as_str).unwrap_or("") {
            "text_delta" => {
                let text = delta.get("text").and_then(Value::as_str).unwrap_or("");
                if !text.is_empty() {
                    self.emit(&json!({"content": text}), None, out);
                }
            }
            "input_json_delta" => {
                let partial = delta.get("partial_json").and_then(Value::as_str).unwrap_or("");
                if let Some(Block::Tool(tool_index)) = self.blocks.get(&index)
                    && !partial.is_empty()
                {
                    let delta = json!({
                        "tool_calls": [{
                            "index": tool_index,
                            "function": {"arguments": partial},
                        }],
                    });
                    self.emit(&delta, None, out);
                }
            }
            _ => {}
        }
    }

    fn on_message_delta(&mut self, value: &Value, out: &mut Vec<Bytes>) {
        let stop = value
            .get("delta")
            .and_then(|d| d.get("stop_reason"))
            .and_then(Value::as_str);
        let reason = finish_reason(stop);
        let usage = value
            .get("usage")
            .and_then(|u| u.get("output_tokens"))
            .and_then(Value::as_u64)
            .map(|output| {
                json!({
                    "prompt_tokens": 0,
                    "completion_tokens": output,
                    "total_tokens": output,
                })
            });
        if self.phase == Phase::Streaming {
            self.send_finish(reason, out);
        }
        if let Some(usage) = usage {
            // Usage is sent on a trailing chunk with empty choices, which is
            // the shape `OpenAI` uses when `include_usage` is set.
            let chunk = json!({
                "id": self.id,
                "object": "chat.completion.chunk",
                "created": self.created,
                "model": self.model,
                "choices": [],
                "usage": usage,
            });
            out.push(sse(&chunk));
        }
    }

    fn on_message_stop(&mut self, out: &mut Vec<Bytes>) {
        if self.phase == Phase::Streaming {
            self.send_finish("stop", out);
        }
        if self.phase != Phase::Done {
            self.phase = Phase::Done;
            out.push(Bytes::from_static(b"data: [DONE]\n\n"));
        }
    }

    fn send_finish(&mut self, reason: &str, out: &mut Vec<Bytes>) {
        self.phase = Phase::Finished;
        self.emit(&json!({}), Some(reason), out);
    }

    fn emit(&self, delta: &Value, finish: Option<&str>, out: &mut Vec<Bytes>) {
        let chunk = json!({
            "id": self.id,
            "object": "chat.completion.chunk",
            "created": self.created,
            "model": self.model,
            "choices": [{
                "index": 0,
                "delta": delta,
                "finish_reason": finish,
            }],
        });
        out.push(sse(&chunk));
    }
}

fn sse(value: &Value) -> Bytes {
    let body = serde_json::to_string(value).unwrap_or_else(|_| "{}".to_owned());
    Bytes::from(format!("data: {body}\n\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chat_request_becomes_an_anthropic_one() {
        let chat = json!({
            "model": "gpt-5.1-codex",
            "stream": true,
            "max_completion_tokens": 4096,
            "messages": [
                {"role": "system", "content": "you are codex"},
                {"role": "user", "content": "fix the test"},
                {"role": "assistant", "content": null, "tool_calls": [{
                    "id": "call_1", "type": "function",
                    "function": {"name": "shell", "arguments": "{\"cmd\":\"ls\"}"}
                }]},
                {"role": "tool", "tool_call_id": "call_1", "content": "file.rs"}
            ],
            "tools": [{"type": "function", "function": {
                "name": "shell", "description": "run a command",
                "parameters": {"type": "object", "properties": {"cmd": {"type": "string"}}}
            }}],
            "tool_choice": "auto"
        });
        let anthropic = request_to_anthropic(&chat);
        assert_eq!(anthropic["model"], "gpt-5.1-codex");
        assert_eq!(anthropic["max_tokens"], 4096);
        assert_eq!(anthropic["stream"], true);
        assert_eq!(anthropic["system"][0]["text"], "you are codex");
        assert_eq!(anthropic["messages"][0]["role"], "user");
        assert_eq!(anthropic["messages"][1]["content"][0]["type"], "tool_use");
        assert_eq!(anthropic["messages"][1]["content"][0]["input"]["cmd"], "ls");
        assert_eq!(anthropic["messages"][2]["content"][0]["type"], "tool_result");
        assert_eq!(anthropic["tools"][0]["name"], "shell");
        assert_eq!(anthropic["tool_choice"]["type"], "auto");
    }

    #[test]
    fn an_anthropic_response_becomes_a_chat_completion() {
        let anthropic = json!({
            "id": "msg_1", "model": "deepseek-flash", "stop_reason": "tool_use",
            "content": [
                {"type": "text", "text": "running"},
                {"type": "tool_use", "id": "toolu_1", "name": "shell", "input": {"cmd": "ls"}}
            ],
            "usage": {"input_tokens": 10, "output_tokens": 4}
        });
        let chat = response_to_chat(&anthropic);
        assert_eq!(chat["object"], "chat.completion");
        assert_eq!(chat["choices"][0]["message"]["content"], "running");
        assert_eq!(
            chat["choices"][0]["message"]["tool_calls"][0]["function"]["name"],
            "shell"
        );
        assert_eq!(chat["choices"][0]["finish_reason"], "tool_calls");
        assert_eq!(chat["usage"]["total_tokens"], 14);
    }

    #[test]
    fn a_streamed_answer_becomes_chat_chunks() {
        let mut to_chat = ToChat::new();
        let input = concat!(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"model\":\"deepseek-flash\"}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
        );
        let mut out = Vec::new();
        for part in input.as_bytes().chunks(17) {
            out.extend(to_chat.feed(part));
        }
        out.extend(to_chat.finish());
        let text: String = out.iter().map(|b| String::from_utf8_lossy(b).into_owned()).collect();
        assert!(text.contains("\"content\":\"hi\""), "{text}");
        assert!(text.contains("\"finish_reason\":\"stop\""), "{text}");
        assert!(text.contains("data: [DONE]"), "{text}");
    }
}
