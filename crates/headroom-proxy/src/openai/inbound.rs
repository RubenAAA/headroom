//! Inbound OpenAI Chat Completions support: request, response and stream
//! translation to and from the Anthropic Messages wire format.
//!
//! The proxy's native path is Anthropic-in (Claude Code). OpenCode and other
//! OpenAI-speaking clients POST `/v1/chat/completions`; when such a turn
//! resolves to an Anthropic-shaped upstream the handler translates the
//! request to `/v1/messages`, then translates the reply back to the OpenAI
//! shape the client expects. The opposite direction (Anthropic client →
//! OpenAI upstream) lives in [`super::request`], [`super::stream`] and
//! [`crate::routed`].

use axum::body::Body;
use bytes::Bytes;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, VecDeque};

use crate::sse::framing::{SseEvent, SseFramer};

// ── request: OpenAI Chat Completions → Anthropic Messages ──────────────

/// Translate an OpenAI Chat Completions request body into an Anthropic
/// Messages request body.
///
/// Only fields with an Anthropic equivalent are carried over. Sampling knobs
/// Anthropic does not have (penalties, logprobs, seed, ...) are dropped rather
/// than forwarded, because Anthropic rejects unknown fields.
pub(crate) fn openai_chat_to_anthropic(openai: &Value) -> Result<Value, String> {
    let obj = openai
        .as_object()
        .ok_or_else(|| "request body must be a JSON object".to_string())?;
    let model = obj
        .get("model")
        .and_then(Value::as_str)
        .filter(|m| !m.is_empty())
        .ok_or_else(|| "missing required field: model".to_string())?;
    let messages = obj
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| "missing required field: messages".to_string())?;

    let mut system: Vec<String> = Vec::new();
    let mut translated: Vec<Value> = Vec::new();

    for message in messages {
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("user");
        match role {
            "system" | "developer" => {
                if let Some(text) = content_text(message.get("content"))
                    && !text.is_empty()
                {
                    system.push(text);
                }
            }
            "user" => push_blocks(
                &mut translated,
                "user",
                content_blocks(message.get("content")),
            ),
            "assistant" => push_blocks(&mut translated, "assistant", assistant_blocks(message)),
            "tool" | "function" => {
                let tool_use_id = message
                    .get("tool_call_id")
                    .or_else(|| message.get("tool_use_id"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let content = message
                    .get("content")
                    .map(tool_result_content)
                    .unwrap_or_else(|| Value::String(String::new()));
                push_blocks(
                    &mut translated,
                    "user",
                    vec![json!({
                        "type": "tool_result",
                        "tool_use_id": tool_use_id,
                        "content": content,
                    })],
                );
            }
            _ => {}
        }
    }

    let mut out = Map::new();
    out.insert("model".to_string(), Value::String(model.to_string()));
    // Anthropic requires max_tokens. Clients that omit it get a conservative
    // ceiling rather than a 400; the model can still stop earlier.
    let max_tokens = obj
        .get("max_completion_tokens")
        .or_else(|| obj.get("max_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(8192);
    out.insert("max_tokens".to_string(), json!(max_tokens));
    out.insert("messages".to_string(), Value::Array(translated));
    if !system.is_empty() {
        out.insert("system".to_string(), Value::String(system.join("\n\n")));
    }

    if let Some(tools) = openai_tools_to_anthropic(obj.get("tools")) {
        out.insert("tools".to_string(), tools);
    }
    if let Some(choice) = tool_choice(obj) {
        out.insert("tool_choice".to_string(), choice);
    }
    for name in ["temperature", "top_p"] {
        if let Some(value) = obj.get(name).filter(|v| v.is_number()) {
            out.insert(name.to_string(), value.clone());
        }
    }
    if let Some(stops) = stop_sequences(obj.get("stop")) {
        out.insert("stop_sequences".to_string(), stops);
    }
    if obj.get("stream").and_then(Value::as_bool).unwrap_or(false) {
        out.insert("stream".to_string(), json!(true));
    }
    if let Some(user) = obj.get("user").and_then(Value::as_str) {
        out.insert("metadata".to_string(), json!({ "user_id": user }));
    }
    Ok(Value::Object(out))
}

fn push_blocks(out: &mut Vec<Value>, role: &str, blocks: Vec<Value>) {
    if blocks.is_empty() {
        return;
    }
    if let Some(last) = out.last_mut()
        && last.get("role").and_then(Value::as_str) == Some(role)
        && let Some(content) = last.get_mut("content").and_then(Value::as_array_mut)
    {
        content.extend(blocks);
        return;
    }
    out.push(json!({ "role": role, "content": blocks }));
}

/// Plain text of a string-or-parts content value, for system prompts and
/// tool results.
fn content_text(content: Option<&Value>) -> Option<String> {
    match content? {
        Value::String(s) => Some(s.clone()),
        Value::Array(parts) => {
            let text: Vec<&str> = parts
                .iter()
                .filter_map(|p| match p {
                    Value::String(s) => Some(s.as_str()),
                    Value::Object(o) => o.get("text").and_then(Value::as_str),
                    _ => None,
                })
                .collect();
            (!text.is_empty()).then(|| text.join("\n"))
        }
        _ => None,
    }
}

fn tool_result_content(content: &Value) -> Value {
    match content {
        Value::String(_) => content.clone(),
        Value::Array(parts) => {
            let blocks: Vec<Value> = parts.iter().flat_map(part_blocks).collect();
            if blocks.iter().all(|b| b["type"] == "text") {
                let text: Vec<&str> = blocks
                    .iter()
                    .filter_map(|b| b.get("text").and_then(Value::as_str))
                    .collect();
                Value::String(text.join("\n"))
            } else {
                Value::Array(blocks)
            }
        }
        Value::Null => Value::String(String::new()),
        other => Value::String(other.to_string()),
    }
}

fn content_blocks(content: Option<&Value>) -> Vec<Value> {
    match content {
        Some(Value::String(s)) => vec![json!({ "type": "text", "text": s })],
        Some(Value::Array(parts)) => parts.iter().flat_map(part_blocks).collect(),
        Some(Value::Null) | None => Vec::new(),
        Some(other) => vec![json!({ "type": "text", "text": other.to_string() })],
    }
}

fn part_blocks(part: &Value) -> Vec<Value> {
    match part.get("type").and_then(Value::as_str) {
        Some("text") => part
            .get("text")
            .and_then(Value::as_str)
            .map(|t| vec![json!({ "type": "text", "text": t })])
            .unwrap_or_default(),
        Some("image_url") | Some("image") => image_block(part).into_iter().collect(),
        // A bare string part, or an unknown part carrying text, keeps its text.
        _ => part
            .get("text")
            .and_then(Value::as_str)
            .map(|t| vec![json!({ "type": "text", "text": t })])
            .unwrap_or_default(),
    }
}

fn image_block(part: &Value) -> Option<Value> {
    // Chat parts nest the URL (`image_url.url`); Responses parts send it as a
    // plain string (`image_url`).
    let url = part
        .get("image_url")
        .and_then(|i| i.get("url").and_then(Value::as_str).or_else(|| i.as_str()))
        .or_else(|| part.get("url").and_then(Value::as_str))?;
    if let Some(rest) = url.strip_prefix("data:") {
        let (meta, data) = rest.split_once(',')?;
        let media_type = meta.split(';').next().unwrap_or("image/png");
        Some(json!({
            "type": "image",
            "source": { "type": "base64", "media_type": media_type, "data": data },
        }))
    } else if url.starts_with("http://") || url.starts_with("https://") {
        Some(json!({
            "type": "image",
            "source": { "type": "url", "url": url },
        }))
    } else {
        None
    }
}

fn assistant_blocks(message: &Value) -> Vec<Value> {
    let mut blocks = content_blocks(message.get("content"));
    if let Some(refusal) = message.get("refusal").and_then(Value::as_str)
        && !refusal.is_empty()
    {
        blocks.push(json!({ "type": "text", "text": refusal }));
    }
    if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
        for call in calls {
            let id = call.get("id").and_then(Value::as_str).unwrap_or("");
            let name = call
                .pointer("/function/name")
                .and_then(Value::as_str)
                .unwrap_or("");
            // A call without identity cannot round-trip: the next request's
            // tool_result would name nothing.
            if id.is_empty() || name.is_empty() {
                continue;
            }
            let arguments = call
                .pointer("/function/arguments")
                .and_then(Value::as_str)
                .unwrap_or("{}");
            let input: Value = serde_json::from_str(arguments).unwrap_or_else(|_| json!({}));
            blocks.push(json!({
                "type": "tool_use",
                "id": id,
                "name": name,
                "input": input,
            }));
        }
    }
    blocks
}

fn openai_tools_to_anthropic(tools: Option<&Value>) -> Option<Value> {
    let tools = tools?.as_array()?;
    let mapped: Vec<Value> = tools
        .iter()
        .filter_map(|tool| {
            let function = tool.get("function")?;
            let name = function.get("name")?.as_str()?;
            let mut entry = Map::new();
            entry.insert("name".to_string(), json!(name));
            if let Some(description) = function.get("description") {
                entry.insert("description".to_string(), description.clone());
            }
            entry.insert(
                "input_schema".to_string(),
                function
                    .get("parameters")
                    .cloned()
                    .unwrap_or_else(|| json!({ "type": "object", "properties": {} })),
            );
            Some(Value::Object(entry))
        })
        .collect();
    (!mapped.is_empty()).then(|| Value::Array(mapped))
}

fn tool_choice(obj: &Map<String, Value>) -> Option<Value> {
    let mut choice = match obj.get("tool_choice") {
        Some(Value::String(s)) => match s.as_str() {
            "auto" => Some(json!({ "type": "auto" })),
            "required" | "any" => Some(json!({ "type": "any" })),
            "none" => Some(json!({ "type": "none" })),
            _ => None,
        },
        Some(Value::Object(o)) => o
            .get("function")
            .and_then(|f| f.get("name"))
            .and_then(Value::as_str)
            .map(|name| json!({ "type": "tool", "name": name })),
        _ => None,
    };
    // parallel_tool_calls stands on its own: Anthropic spells it as a field
    // of tool_choice, so with no explicit choice the implicit `auto` carries
    // it. Returning early on a missing tool_choice dropped it silently.
    if obj.get("parallel_tool_calls").and_then(Value::as_bool) == Some(false) {
        let choice = choice.get_or_insert_with(|| json!({ "type": "auto" }));
        if let Some(choice) = choice.as_object_mut() {
            choice.insert("disable_parallel_tool_use".to_string(), json!(true));
        }
    }
    choice
}

fn stop_sequences(stop: Option<&Value>) -> Option<Value> {
    match stop? {
        Value::String(s) => Some(json!([s])),
        Value::Array(items) => {
            let stops: Vec<&str> = items.iter().filter_map(Value::as_str).collect();
            (!stops.is_empty()).then(|| json!(stops))
        }
        _ => None,
    }
}

// ── response: Anthropic Messages → OpenAI Chat Completions ─────────────

/// Translate one Anthropic message into an OpenAI `chat.completion`.
pub(crate) fn anthropic_message_to_openai_chat(message: &Value, request_model: &str) -> Value {
    let mut text = String::new();
    let mut tool_calls: Vec<Value> = Vec::new();
    if let Some(blocks) = message.get("content").and_then(Value::as_array) {
        for block in blocks {
            match block.get("type").and_then(Value::as_str) {
                Some("text") => {
                    if let Some(t) = block.get("text").and_then(Value::as_str) {
                        text.push_str(t);
                    }
                }
                Some("tool_use") => {
                    let id = block.get("id").and_then(Value::as_str).unwrap_or("");
                    let name = block.get("name").and_then(Value::as_str).unwrap_or("");
                    let arguments = block
                        .get("input")
                        .map(|input| serde_json::to_string(input).unwrap_or_else(|_| "{}".into()))
                        .unwrap_or_else(|| "{}".into());
                    tool_calls.push(json!({
                        "id": id,
                        "type": "function",
                        "function": { "name": name, "arguments": arguments },
                    }));
                }
                _ => {}
            }
        }
    }
    let has_tools = !tool_calls.is_empty();
    let content = if text.is_empty() && has_tools {
        Value::Null
    } else {
        Value::String(text)
    };
    let mut message_obj = Map::new();
    message_obj.insert("role".to_string(), json!("assistant"));
    message_obj.insert("content".to_string(), content);
    if has_tools {
        message_obj.insert("tool_calls".to_string(), Value::Array(tool_calls));
    }
    let finish = finish_reason(message.get("stop_reason").and_then(Value::as_str));
    json!({
        "id": chat_id(message.get("id").and_then(Value::as_str)),
        "object": "chat.completion",
        "created": now_secs(),
        "model": request_model,
        "choices": [{
            "index": 0,
            "message": Value::Object(message_obj),
            "finish_reason": finish,
        }],
        "usage": openai_usage(message.get("usage")),
    })
}

fn finish_reason(stop_reason: Option<&str>) -> &'static str {
    match stop_reason {
        Some("max_tokens") => "length",
        Some("tool_use") => "tool_calls",
        Some("refusal") => "content_filter",
        _ => "stop",
    }
}

fn openai_usage(usage: Option<&Value>) -> Value {
    let (prompt, cached, output) = usage_parts(usage);
    json!({
        "prompt_tokens": prompt,
        "completion_tokens": output,
        "total_tokens": prompt + output,
        "prompt_tokens_details": { "cached_tokens": cached },
    })
}

/// Translate an Anthropic error body to the OpenAI error envelope. `None`
/// when the body is not JSON with an `error` object, so the caller can pass
/// the original bytes through.
pub(crate) fn error_body_to_openai(body: &[u8]) -> Option<Value> {
    let parsed: Value = serde_json::from_slice(body).ok()?;
    let error = parsed.get("error")?;
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("upstream error");
    let kind = error
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("api_error");
    Some(json!({
        "error": { "message": message, "type": kind, "code": kind },
    }))
}

// ── stream: Anthropic SSE events → OpenAI chat.completion.chunk ────────

/// Streaming translator. Feed upstream bytes with [`Self::push`] and drain
/// whole OpenAI SSE frames from the returned vector; [`Self::finish`] closes
/// the stream when the upstream ends.
pub(crate) struct ChatStreamTranslator {
    framer: SseFramer,
    model: String,
    include_usage: bool,
    id: String,
    created: u64,
    prompt_tokens: u64,
    cached_tokens: u64,
    completion_tokens: u64,
    next_tool_index: u64,
    block_tools: HashMap<u64, u64>,
    finish_reason: Option<&'static str>,
    finish_sent: bool,
    done: bool,
}

impl ChatStreamTranslator {
    pub(crate) fn new(model: &str, include_usage: bool) -> Self {
        Self {
            framer: SseFramer::new(),
            model: model.to_string(),
            include_usage,
            id: chat_id(None),
            created: now_secs(),
            prompt_tokens: 0,
            cached_tokens: 0,
            completion_tokens: 0,
            next_tool_index: 0,
            block_tools: HashMap::new(),
            finish_reason: None,
            finish_sent: false,
            done: false,
        }
    }

    pub(crate) fn push(&mut self, chunk: &[u8]) -> Vec<String> {
        self.framer.push(chunk);
        let mut out = Vec::new();
        while let Some(event) = self.framer.next_event() {
            let Ok(event) = event else { continue };
            out.extend(self.translate(&event));
        }
        out
    }

    /// Close the stream: a missing `message_delta`/`message_stop` still gets
    /// a finish chunk and `[DONE]`, so the client never hangs on a truncated
    /// upstream. A stream already closed (normally, or by an error event)
    /// emits nothing more.
    pub(crate) fn finish(&mut self) -> Vec<String> {
        if self.done {
            return Vec::new();
        }
        let mut out = Vec::new();
        self.emit_finish(&mut out);
        self.done = true;
        out.push(done_frame());
        out
    }

    fn translate(&mut self, event: &SseEvent) -> Vec<String> {
        if self.done {
            return Vec::new();
        }
        let Ok(data) = event.data_str() else {
            return Vec::new();
        };
        if data == "[DONE]" {
            return self.finish();
        }
        let Ok(value) = serde_json::from_str::<Value>(data) else {
            return Vec::new();
        };
        let kind = value
            .get("type")
            .and_then(Value::as_str)
            .or(event.event_name.as_deref())
            .unwrap_or("");
        let mut out = Vec::new();
        match kind {
            "message_start" => {
                let message = value.get("message").unwrap_or(&Value::Null);
                if let Some(id) = message.get("id").and_then(Value::as_str) {
                    self.id = chat_id(Some(id));
                }
                let usage = message.get("usage");
                self.prompt_tokens = usage
                    .and_then(|u| u.get("input_tokens"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let cached = usage
                    .and_then(|u| u.get("cache_read_input_tokens"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let created = usage
                    .and_then(|u| u.get("cache_creation_input_tokens"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                self.prompt_tokens += cached + created;
                self.cached_tokens = cached;
                self.emit_chunk(
                    &mut out,
                    json!({ "role": "assistant", "content": "" }),
                    None,
                );
            }
            "content_block_start" => {
                let index = value.get("index").and_then(Value::as_u64).unwrap_or(0);
                let block = value.get("content_block").unwrap_or(&Value::Null);
                if block.get("type").and_then(Value::as_str) == Some("tool_use") {
                    let tool_index = self.next_tool_index;
                    self.next_tool_index += 1;
                    self.block_tools.insert(index, tool_index);
                    let id = block.get("id").and_then(Value::as_str).unwrap_or("");
                    let name = block.get("name").and_then(Value::as_str).unwrap_or("");
                    self.emit_chunk(
                        &mut out,
                        json!({ "tool_calls": [{
                            "index": tool_index,
                            "id": id,
                            "type": "function",
                            "function": { "name": name, "arguments": "" },
                        }] }),
                        None,
                    );
                }
            }
            "content_block_delta" => {
                let index = value.get("index").and_then(Value::as_u64).unwrap_or(0);
                let delta = value.get("delta").unwrap_or(&Value::Null);
                match delta.get("type").and_then(Value::as_str) {
                    Some("text_delta") => {
                        if let Some(text) = delta.get("text").and_then(Value::as_str) {
                            self.emit_chunk(&mut out, json!({ "content": text }), None);
                        }
                    }
                    Some("input_json_delta") => {
                        if let Some(partial) = delta.get("partial_json").and_then(Value::as_str)
                            && let Some(tool_index) = self.block_tools.get(&index).copied()
                        {
                            self.emit_chunk(
                                &mut out,
                                json!({ "tool_calls": [{
                                    "index": tool_index,
                                    "function": { "arguments": partial },
                                }] }),
                                None,
                            );
                        }
                    }
                    _ => {}
                }
            }
            "message_delta" => {
                if let Some(stop) = value.pointer("/delta/stop_reason").and_then(Value::as_str) {
                    self.finish_reason = Some(finish_reason(Some(stop)));
                }
                if let Some(tokens) = value
                    .pointer("/usage/output_tokens")
                    .and_then(Value::as_u64)
                {
                    self.completion_tokens = tokens;
                }
                self.emit_finish(&mut out);
            }
            "message_stop" => {
                self.emit_finish(&mut out);
                if !self.done {
                    self.done = true;
                    out.push(done_frame());
                }
            }
            "error" => {
                let error = value.get("error").cloned().unwrap_or(value.clone());
                out.push(data_frame(&json!({ "error": error })));
                if !self.done {
                    self.done = true;
                    out.push(done_frame());
                }
            }
            _ => {}
        }
        out
    }

    fn emit_chunk(&self, out: &mut Vec<String>, delta: Value, finish_reason: Option<&'static str>) {
        out.push(data_frame(&json!({
            "id": self.id,
            "object": "chat.completion.chunk",
            "created": self.created,
            "model": self.model,
            "choices": [{
                "index": 0,
                "delta": delta,
                "finish_reason": finish_reason,
            }],
        })));
    }

    fn emit_finish(&mut self, out: &mut Vec<String>) {
        if self.finish_sent {
            return;
        }
        self.finish_sent = true;
        let reason = self.finish_reason.unwrap_or("stop");
        self.emit_chunk(out, json!({}), Some(reason));
        if self.include_usage {
            let prompt = self.prompt_tokens;
            let completion = self.completion_tokens;
            out.push(data_frame(&json!({
                "id": self.id,
                "object": "chat.completion.chunk",
                "created": self.created,
                "model": self.model,
                "choices": [],
                "usage": {
                    "prompt_tokens": prompt,
                    "completion_tokens": completion,
                    "total_tokens": prompt + completion,
                    "prompt_tokens_details": { "cached_tokens": self.cached_tokens },
                },
            })));
        }
    }
}

fn data_frame(value: &Value) -> String {
    format!(
        "data: {}\n\n",
        serde_json::to_string(value).unwrap_or_default()
    )
}

fn done_frame() -> String {
    "data: [DONE]\n\n".to_string()
}

fn chat_id(anthropic_id: Option<&str>) -> String {
    match anthropic_id {
        Some(id) if !id.is_empty() => format!("chatcmpl-{}", id.trim_start_matches("msg_")),
        _ => format!("chatcmpl-{}", uuid::Uuid::new_v4().simple()),
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Anything that turns upstream Anthropic SSE bytes into whole frames for
/// the client's own wire shape.
pub(crate) trait FrameTranslator: Send + 'static {
    fn push(&mut self, chunk: &[u8]) -> Vec<String>;
    fn finish(&mut self) -> Vec<String>;
}

impl FrameTranslator for ChatStreamTranslator {
    fn push(&mut self, chunk: &[u8]) -> Vec<String> {
        ChatStreamTranslator::push(self, chunk)
    }

    fn finish(&mut self) -> Vec<String> {
        ChatStreamTranslator::finish(self)
    }
}

fn translate_body_with<T: FrameTranslator>(body: Body, translator: T) -> Body {
    use futures_util::StreamExt;

    struct State<T> {
        stream:
            std::pin::Pin<Box<dyn futures_util::Stream<Item = Result<Bytes, axum::Error>> + Send>>,
        translator: T,
        queue: VecDeque<Bytes>,
        finished: bool,
    }

    let state = State {
        stream: Box::pin(body.into_data_stream()),
        translator,
        queue: VecDeque::new(),
        finished: false,
    };
    let out = futures_util::stream::unfold(state, |mut st| async move {
        loop {
            if let Some(bytes) = st.queue.pop_front() {
                return Some((Ok::<_, axum::Error>(bytes), st));
            }
            if st.finished {
                return None;
            }
            match st.stream.next().await {
                Some(Ok(chunk)) => {
                    for frame in st.translator.push(&chunk) {
                        st.queue.push_back(Bytes::from(frame));
                    }
                }
                Some(Err(e)) => {
                    st.finished = true;
                    return Some((Err(e), st));
                }
                None => {
                    st.finished = true;
                    for frame in st.translator.finish() {
                        st.queue.push_back(Bytes::from(frame));
                    }
                }
            }
        }
    });
    Body::from_stream(out)
}

/// Wrap an Anthropic SSE response body so the client reads OpenAI
/// `chat.completion.chunk` frames (and a trailing `[DONE]`).
pub(crate) fn translate_sse_body(body: Body, model: &str, include_usage: bool) -> Body {
    translate_body_with(body, ChatStreamTranslator::new(model, include_usage))
}

// ── responses: OpenAI Responses API → Anthropic Messages ──────────────

/// Translate an OpenAI Responses request body into an Anthropic Messages
/// request body.
pub(crate) fn openai_responses_to_anthropic(openai: &Value) -> Result<Value, String> {
    let obj = openai
        .as_object()
        .ok_or_else(|| "request body must be a JSON object".to_string())?;
    let model = obj
        .get("model")
        .and_then(Value::as_str)
        .filter(|m| !m.is_empty())
        .ok_or_else(|| "missing required field: model".to_string())?;
    let mut system = obj
        .get("instructions")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();

    let items: Vec<Value> = match obj.get("input") {
        Some(Value::String(text)) => {
            vec![json!({ "type": "message", "role": "user", "content": text })]
        }
        Some(Value::Array(items)) => items.clone(),
        None => Vec::new(),
        _ => return Err("input must be a string or an array of items".to_string()),
    };
    let mut translated: Vec<Value> = Vec::new();
    for item in &items {
        match item
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("message")
        {
            "message" => {
                let role = item.get("role").and_then(Value::as_str).unwrap_or("user");
                match role {
                    "system" | "developer" => {
                        if let Some(text) = content_text(item.get("content")) {
                            if !system.is_empty() {
                                system.push_str("\n\n");
                            }
                            system.push_str(&text);
                        }
                    }
                    "assistant" => push_blocks(
                        &mut translated,
                        "assistant",
                        responses_content_blocks(item.get("content")),
                    ),
                    _ => push_blocks(
                        &mut translated,
                        "user",
                        responses_content_blocks(item.get("content")),
                    ),
                }
            }
            "function_call" => {
                let call_id = item
                    .get("call_id")
                    .or_else(|| item.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let name = item.get("name").and_then(Value::as_str).unwrap_or("");
                let arguments = item
                    .get("arguments")
                    .and_then(Value::as_str)
                    .unwrap_or("{}");
                let input: Value = serde_json::from_str(arguments).unwrap_or_else(|_| json!({}));
                if !call_id.is_empty() && !name.is_empty() {
                    push_blocks(
                        &mut translated,
                        "assistant",
                        vec![json!({
                            "type": "tool_use",
                            "id": call_id,
                            "name": name,
                            "input": input,
                        })],
                    );
                }
            }
            "function_call_output" => {
                let call_id = item.get("call_id").and_then(Value::as_str).unwrap_or("");
                let output = item
                    .get("output")
                    .map(tool_result_content)
                    .unwrap_or_else(|| Value::String(String::new()));
                push_blocks(
                    &mut translated,
                    "user",
                    vec![json!({
                        "type": "tool_result",
                        "tool_use_id": call_id,
                        "content": output,
                    })],
                );
            }
            // reasoning, item_reference, web_search_call and the hosted tools
            // have no Anthropic message slot; the model's text and tool calls
            // are what the next turn needs.
            _ => {}
        }
    }

    let mut out = Map::new();
    out.insert("model".to_string(), Value::String(model.to_string()));
    let max_tokens = obj
        .get("max_output_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(8192);
    out.insert("max_tokens".to_string(), json!(max_tokens));
    out.insert("messages".to_string(), Value::Array(translated));
    if !system.is_empty() {
        out.insert("system".to_string(), Value::String(system));
    }
    if let Some(tools) = responses_tools_to_anthropic(obj.get("tools")) {
        out.insert("tools".to_string(), tools);
    }
    if let Some(choice) = responses_tool_choice(obj) {
        out.insert("tool_choice".to_string(), choice);
    }
    for name in ["temperature", "top_p"] {
        if let Some(value) = obj.get(name).filter(|v| v.is_number()) {
            out.insert(name.to_string(), value.clone());
        }
    }
    if obj.get("stream").and_then(Value::as_bool).unwrap_or(false) {
        out.insert("stream".to_string(), json!(true));
    }
    Ok(Value::Object(out))
}

fn responses_content_blocks(content: Option<&Value>) -> Vec<Value> {
    match content {
        Some(Value::String(s)) => vec![json!({ "type": "text", "text": s })],
        Some(Value::Array(parts)) => parts
            .iter()
            .flat_map(|part| match part.get("type").and_then(Value::as_str) {
                Some("input_image") | Some("image_url") | Some("image") => {
                    image_block(part).into_iter().collect()
                }
                _ => part
                    .get("text")
                    .and_then(Value::as_str)
                    .map(|t| vec![json!({ "type": "text", "text": t })])
                    .unwrap_or_default(),
            })
            .collect(),
        Some(Value::Null) | None => Vec::new(),
        Some(other) => vec![json!({ "type": "text", "text": other.to_string() })],
    }
}

fn responses_tools_to_anthropic(tools: Option<&Value>) -> Option<Value> {
    let tools = tools?.as_array()?;
    let mapped: Vec<Value> = tools
        .iter()
        .filter_map(|tool| {
            let ty = tool
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("function");
            if ty != "function" {
                // Hosted tools (web_search, file_search, ...) have no
                // Anthropic equivalent here.
                return None;
            }
            let function = tool.get("function").unwrap_or(tool);
            let name = function.get("name")?.as_str()?;
            let mut entry = Map::new();
            entry.insert("name".to_string(), json!(name));
            if let Some(description) = function.get("description") {
                entry.insert("description".to_string(), description.clone());
            }
            entry.insert(
                "input_schema".to_string(),
                function
                    .get("parameters")
                    .cloned()
                    .unwrap_or_else(|| json!({ "type": "object", "properties": {} })),
            );
            Some(Value::Object(entry))
        })
        .collect();
    (!mapped.is_empty()).then(|| Value::Array(mapped))
}

fn responses_tool_choice(obj: &Map<String, Value>) -> Option<Value> {
    let mut choice = match obj.get("tool_choice") {
        Some(Value::String(s)) => match s.as_str() {
            "auto" => Some(json!({ "type": "auto" })),
            "required" => Some(json!({ "type": "any" })),
            "none" => Some(json!({ "type": "none" })),
            _ => None,
        },
        Some(Value::Object(o)) => (o.get("type").and_then(Value::as_str) == Some("function"))
            .then(|| o.get("name").and_then(Value::as_str))
            .flatten()
            .map(|name| json!({ "type": "tool", "name": name })),
        _ => None,
    };
    if obj.get("parallel_tool_calls").and_then(Value::as_bool) == Some(false) {
        let choice = choice.get_or_insert_with(|| json!({ "type": "auto" }));
        if let Some(choice) = choice.as_object_mut() {
            choice.insert("disable_parallel_tool_use".to_string(), json!(true));
        }
    }
    choice
}

/// Output items for one Anthropic message in the Responses shape: one
/// assistant message item for its text, then a `function_call` per tool use.
fn responses_output_items(message: &Value) -> Vec<Value> {
    let mut items = Vec::new();
    let mut text = String::new();
    let mut tool_items = Vec::new();
    if let Some(blocks) = message.get("content").and_then(Value::as_array) {
        for block in blocks {
            match block.get("type").and_then(Value::as_str) {
                Some("text") => {
                    if let Some(t) = block.get("text").and_then(Value::as_str) {
                        text.push_str(t);
                    }
                }
                Some("tool_use") => {
                    let call_id = block.get("id").and_then(Value::as_str).unwrap_or("");
                    let name = block.get("name").and_then(Value::as_str).unwrap_or("");
                    let arguments = block
                        .get("input")
                        .map(|input| serde_json::to_string(input).unwrap_or_else(|_| "{}".into()))
                        .unwrap_or_else(|| "{}".into());
                    tool_items.push(json!({
                        "type": "function_call",
                        "id": format!("fc_{}", uuid::Uuid::new_v4().simple()),
                        "call_id": call_id,
                        "name": name,
                        "arguments": arguments,
                        "status": "completed",
                    }));
                }
                _ => {}
            }
        }
    }
    if !text.is_empty() {
        items.push(json!({
            "type": "message",
            "id": format!("msg_{}", uuid::Uuid::new_v4().simple()),
            "role": "assistant",
            "status": "completed",
            "content": [{ "type": "output_text", "text": text, "annotations": [] }],
        }));
    }
    items.extend(tool_items);
    items
}

fn responses_usage(usage: Option<&Value>) -> Value {
    let (prompt, cached, output) = usage_parts(usage);
    json!({
        "input_tokens": prompt,
        "input_tokens_details": { "cached_tokens": cached },
        "output_tokens": output,
        "output_tokens_details": { "reasoning_tokens": 0 },
        "total_tokens": prompt + output,
    })
}

/// Translate one Anthropic message into an OpenAI Responses object.
pub(crate) fn anthropic_message_to_openai_responses(message: &Value, request_model: &str) -> Value {
    let incomplete = message.get("stop_reason").and_then(Value::as_str) == Some("max_tokens");
    let status = if incomplete {
        "incomplete"
    } else {
        "completed"
    };
    json!({
        "id": responses_id(message.get("id").and_then(Value::as_str)),
        "object": "response",
        "created_at": now_secs(),
        "status": status,
        "model": request_model,
        "output": responses_output_items(message),
        "usage": responses_usage(message.get("usage")),
        "error": Value::Null,
        "incomplete_details": if incomplete {
            json!({ "reason": "max_output_tokens" })
        } else {
            Value::Null
        },
    })
}

fn responses_id(anthropic_id: Option<&str>) -> String {
    match anthropic_id {
        Some(id) if !id.is_empty() => format!("resp_{}", id.trim_start_matches("msg_")),
        _ => format!("resp_{}", uuid::Uuid::new_v4().simple()),
    }
}

/// Streaming translator from Anthropic SSE events to the OpenAI Responses
/// event sequence (`response.created`, item/content events, then
/// `response.completed`).
pub(crate) struct ResponsesStreamTranslator {
    framer: SseFramer,
    model: String,
    id: String,
    created: u64,
    seq: u64,
    next_output_index: u64,
    blocks: HashMap<u64, ResponsesBlock>,
    items: Vec<Value>,
    prompt_tokens: u64,
    cached_tokens: u64,
    completion_tokens: u64,
    status: &'static str,
    finished: bool,
}

struct ResponsesBlock {
    output_index: u64,
    item_id: String,
    is_tool: bool,
    text: String,
    call_id: String,
    name: String,
}

impl ResponsesStreamTranslator {
    pub(crate) fn new(model: &str) -> Self {
        Self {
            framer: SseFramer::new(),
            model: model.to_string(),
            id: responses_id(None),
            created: now_secs(),
            seq: 0,
            next_output_index: 0,
            blocks: HashMap::new(),
            items: Vec::new(),
            prompt_tokens: 0,
            cached_tokens: 0,
            completion_tokens: 0,
            status: "completed",
            finished: false,
        }
    }

    pub(crate) fn push(&mut self, chunk: &[u8]) -> Vec<String> {
        self.framer.push(chunk);
        let mut out = Vec::new();
        while let Some(event) = self.framer.next_event() {
            let Ok(event) = event else { continue };
            out.extend(self.translate(&event));
        }
        out
    }

    pub(crate) fn finish(&mut self) -> Vec<String> {
        if self.finished {
            return Vec::new();
        }
        let mut out = Vec::new();
        self.emit_terminal(&mut out);
        out
    }

    fn emit(&mut self, mut payload: Value) -> String {
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("sequence_number".to_string(), json!(self.seq));
        }
        self.seq += 1;
        data_frame(&payload)
    }

    fn response_object(&self, status: &str, output: Value, usage: Value) -> Value {
        json!({
            "id": self.id,
            "object": "response",
            "created_at": self.created,
            "status": status,
            "model": self.model,
            "output": output,
            "usage": usage,
            "error": Value::Null,
            "incomplete_details": Value::Null,
        })
    }

    fn emit_terminal(&mut self, out: &mut Vec<String>) {
        self.finished = true;
        let response = self.response_object(
            self.status,
            Value::Array(self.items.clone()),
            responses_usage_from_parts(
                self.prompt_tokens,
                self.cached_tokens,
                self.completion_tokens,
            ),
        );
        let event = if self.status == "completed" {
            "response.completed"
        } else {
            "response.incomplete"
        };
        out.push(self.emit(json!({ "type": event, "response": response })));
    }

    fn translate(&mut self, event: &SseEvent) -> Vec<String> {
        if self.finished {
            return Vec::new();
        }
        let Ok(data) = event.data_str() else {
            return Vec::new();
        };
        if data == "[DONE]" {
            return self.finish();
        }
        let Ok(value) = serde_json::from_str::<Value>(data) else {
            return Vec::new();
        };
        let kind = value
            .get("type")
            .and_then(Value::as_str)
            .or(event.event_name.as_deref())
            .unwrap_or("");
        let mut out = Vec::new();
        match kind {
            "message_start" => {
                let message = value.get("message").unwrap_or(&Value::Null);
                if let Some(id) = message.get("id").and_then(Value::as_str) {
                    self.id = responses_id(Some(id));
                }
                let (prompt, cached, _) = usage_parts(message.get("usage"));
                self.prompt_tokens = prompt;
                self.cached_tokens = cached;
                let skeleton = self.response_object("in_progress", json!([]), Value::Null);
                out.push(self.emit(json!({ "type": "response.created", "response": skeleton })));
                let skeleton = self.response_object("in_progress", json!([]), Value::Null);
                out.push(
                    self.emit(json!({ "type": "response.in_progress", "response": skeleton })),
                );
            }
            "content_block_start" => {
                let index = value.get("index").and_then(Value::as_u64).unwrap_or(0);
                let block = value.get("content_block").unwrap_or(&Value::Null);
                let output_index = self.next_output_index;
                self.next_output_index += 1;
                match block.get("type").and_then(Value::as_str) {
                    Some("tool_use") => {
                        let item_id = format!("fc_{}", uuid::Uuid::new_v4().simple());
                        let call_id = block
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let name = block
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        out.push(self.emit(json!({
                            "type": "response.output_item.added",
                            "output_index": output_index,
                            "item": {
                                "type": "function_call",
                                "id": item_id,
                                "call_id": call_id,
                                "name": name,
                                "arguments": "",
                                "status": "in_progress",
                            },
                        })));
                        self.blocks.insert(
                            index,
                            ResponsesBlock {
                                output_index,
                                item_id,
                                is_tool: true,
                                text: String::new(),
                                call_id,
                                name,
                            },
                        );
                    }
                    Some("text") => {
                        let item_id = format!("msg_{}", uuid::Uuid::new_v4().simple());
                        out.push(self.emit(json!({
                            "type": "response.output_item.added",
                            "output_index": output_index,
                            "item": {
                                "type": "message",
                                "id": item_id,
                                "role": "assistant",
                                "status": "in_progress",
                                "content": [],
                            },
                        })));
                        out.push(self.emit(json!({
                            "type": "response.content_part.added",
                            "item_id": item_id,
                            "output_index": output_index,
                            "content_index": 0,
                            "part": { "type": "output_text", "text": "", "annotations": [] },
                        })));
                        self.blocks.insert(
                            index,
                            ResponsesBlock {
                                output_index,
                                item_id,
                                is_tool: false,
                                text: String::new(),
                                call_id: String::new(),
                                name: String::new(),
                            },
                        );
                    }
                    _ => {}
                }
            }
            "content_block_delta" => {
                let index = value.get("index").and_then(Value::as_u64).unwrap_or(0);
                let delta = value.get("delta").unwrap_or(&Value::Null);
                let Some(block) = self.blocks.get_mut(&index) else {
                    return out;
                };
                match delta.get("type").and_then(Value::as_str) {
                    Some("text_delta") => {
                        if let Some(text) = delta.get("text").and_then(Value::as_str) {
                            block.text.push_str(text);
                            let (output_index, item_id) =
                                (block.output_index, block.item_id.clone());
                            out.push(self.emit(json!({
                                "type": "response.output_text.delta",
                                "item_id": item_id,
                                "output_index": output_index,
                                "content_index": 0,
                                "delta": text,
                            })));
                        }
                    }
                    Some("input_json_delta") => {
                        if let Some(partial) = delta.get("partial_json").and_then(Value::as_str) {
                            block.text.push_str(partial);
                            let (output_index, item_id) =
                                (block.output_index, block.item_id.clone());
                            out.push(self.emit(json!({
                                "type": "response.function_call_arguments.delta",
                                "item_id": item_id,
                                "output_index": output_index,
                                "delta": partial,
                            })));
                        }
                    }
                    _ => {}
                }
            }
            "content_block_stop" => {
                let index = value.get("index").and_then(Value::as_u64).unwrap_or(0);
                let Some(block) = self.blocks.remove(&index) else {
                    return out;
                };
                if block.is_tool {
                    out.push(self.emit(json!({
                        "type": "response.function_call_arguments.done",
                        "item_id": block.item_id,
                        "output_index": block.output_index,
                        "arguments": block.text,
                    })));
                    let item = json!({
                        "type": "function_call",
                        "id": block.item_id,
                        "call_id": block.call_id,
                        "name": block.name,
                        "arguments": block.text,
                        "status": "completed",
                    });
                    out.push(self.emit(json!({
                        "type": "response.output_item.done",
                        "output_index": block.output_index,
                        "item": item,
                    })));
                    self.items.push(item);
                } else {
                    out.push(self.emit(json!({
                        "type": "response.output_text.done",
                        "item_id": block.item_id,
                        "output_index": block.output_index,
                        "content_index": 0,
                        "text": block.text,
                    })));
                    let part =
                        json!({ "type": "output_text", "text": block.text, "annotations": [] });
                    out.push(self.emit(json!({
                        "type": "response.content_part.done",
                        "item_id": block.item_id,
                        "output_index": block.output_index,
                        "content_index": 0,
                        "part": part,
                    })));
                    let item = json!({
                        "type": "message",
                        "id": block.item_id,
                        "role": "assistant",
                        "status": "completed",
                        "content": [part],
                    });
                    out.push(self.emit(json!({
                        "type": "response.output_item.done",
                        "output_index": block.output_index,
                        "item": item,
                    })));
                    self.items.push(item);
                }
            }
            "message_delta" => {
                if value.pointer("/delta/stop_reason").and_then(Value::as_str) == Some("max_tokens")
                {
                    self.status = "incomplete";
                }
                self.completion_tokens = value
                    .pointer("/usage/output_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(self.completion_tokens);
            }
            "message_stop" => self.emit_terminal(&mut out),
            "error" => {
                let error = value.get("error").cloned().unwrap_or(value.clone());
                let mut response =
                    self.response_object("failed", Value::Array(self.items.clone()), Value::Null);
                response["error"] = error;
                out.push(self.emit(json!({ "type": "response.failed", "response": response })));
                self.finished = true;
            }
            _ => {}
        }
        out
    }
}

impl FrameTranslator for ResponsesStreamTranslator {
    fn push(&mut self, chunk: &[u8]) -> Vec<String> {
        ResponsesStreamTranslator::push(self, chunk)
    }

    fn finish(&mut self) -> Vec<String> {
        ResponsesStreamTranslator::finish(self)
    }
}

/// Wrap an Anthropic SSE response body so the client reads OpenAI Responses
/// events.
pub(crate) fn translate_responses_sse_body(body: Body, model: &str) -> Body {
    translate_body_with(body, ResponsesStreamTranslator::new(model))
}

fn usage_parts(usage: Option<&Value>) -> (u64, u64, u64) {
    let usage = usage.unwrap_or(&Value::Null);
    let input = usage
        .get("input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cached = usage
        .get("cache_read_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let created = usage
        .get("cache_creation_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output = usage
        .get("output_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    (input + cached + created, cached, output)
}

fn responses_usage_from_parts(prompt: u64, cached: u64, output: u64) -> Value {
    json!({
        "input_tokens": prompt,
        "input_tokens_details": { "cached_tokens": cached },
        "output_tokens": output,
        "output_tokens_details": { "reasoning_tokens": 0 },
        "total_tokens": prompt + output,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_carries_system_tools_and_sampling() {
        let openai = json!({
            "model": "claude-sonnet-4-5",
            "messages": [
                {"role": "system", "content": "Be brief."},
                {"role": "user", "content": "Hi"},
                {"role": "assistant", "content": "Hello"},
            ],
            "max_tokens": 64,
            "temperature": 0.2,
            "stop": "END",
            "tools": [{
                "type": "function",
                "function": {
                    "name": "search",
                    "description": "Search",
                    "parameters": {"type": "object", "properties": {"q": {"type": "string"}}}
                }
            }],
            "tool_choice": "required",
        });
        let out = openai_chat_to_anthropic(&openai).expect("translates");
        assert_eq!(out["model"], json!("claude-sonnet-4-5"));
        assert_eq!(out["system"], json!("Be brief."));
        assert_eq!(out["max_tokens"], json!(64));
        assert_eq!(out["temperature"], json!(0.2));
        assert_eq!(out["stop_sequences"], json!(["END"]));
        assert_eq!(out["tool_choice"], json!({"type": "any"}));
        assert_eq!(out["tools"][0]["name"], json!("search"));
        assert_eq!(out["tools"][0]["input_schema"]["type"], json!("object"));
        assert_eq!(out["messages"][0]["role"], json!("user"));
        assert_eq!(out["messages"][0]["content"][0]["text"], json!("Hi"));
    }

    #[test]
    fn tool_calls_become_tool_use_and_results_group_into_one_user_turn() {
        let openai = json!({
            "model": "claude-sonnet-4-5",
            "messages": [
                {"role": "user", "content": "run both"},
                {"role": "assistant", "content": null, "tool_calls": [
                    {"id": "call_a", "type": "function", "function": {"name": "a", "arguments": "{\"x\":1}"}},
                    {"id": "call_b", "type": "function", "function": {"name": "b", "arguments": "not json"}},
                ]},
                {"role": "tool", "tool_call_id": "call_a", "content": "one"},
                {"role": "tool", "tool_call_id": "call_b", "content": "two"},
            ],
        });
        let out = openai_chat_to_anthropic(&openai).expect("translates");
        let messages = out["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3, "{messages:?}");
        assert_eq!(messages[1]["content"][0]["type"], json!("tool_use"));
        assert_eq!(messages[1]["content"][0]["input"], json!({"x": 1}));
        // The unparseable arguments still produce a playable tool_use block.
        assert_eq!(messages[1]["content"][1]["input"], json!({}));
        assert_eq!(messages[2]["content"].as_array().unwrap().len(), 2);
        assert_eq!(messages[2]["content"][0]["type"], json!("tool_result"));
        assert_eq!(messages[2]["content"][1]["tool_use_id"], json!("call_b"));
    }

    #[test]
    fn image_data_url_becomes_base64_source() {
        let openai = json!({
            "model": "claude-sonnet-4-5",
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "what is this"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}},
            ]}],
        });
        let out = openai_chat_to_anthropic(&openai).expect("translates");
        assert_eq!(
            out["messages"][0]["content"][1],
            json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}})
        );
    }

    #[test]
    fn missing_model_is_a_clear_error() {
        let err = openai_chat_to_anthropic(&json!({"messages": []})).unwrap_err();
        assert!(err.contains("model"), "{err}");
    }

    #[test]
    fn response_text_tools_and_usage() {
        let message = json!({
            "id": "msg_123",
            "type": "message",
            "role": "assistant",
            "content": [
                {"type": "text", "text": "Let me check."},
                {"type": "tool_use", "id": "toolu_1", "name": "search", "input": {"q": "x"}},
            ],
            "stop_reason": "tool_use",
            "usage": {"input_tokens": 10, "cache_read_input_tokens": 5,
                      "cache_creation_input_tokens": 2, "output_tokens": 7},
        });
        let out = anthropic_message_to_openai_chat(&message, "claude-alias");
        assert_eq!(out["model"], json!("claude-alias"));
        assert_eq!(out["choices"][0]["finish_reason"], json!("tool_calls"));
        assert_eq!(
            out["choices"][0]["message"]["content"],
            json!("Let me check.")
        );
        assert_eq!(
            out["choices"][0]["message"]["tool_calls"][0]["id"],
            json!("toolu_1")
        );
        assert_eq!(
            out["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"],
            json!("{\"q\":\"x\"}")
        );
        assert_eq!(out["usage"]["prompt_tokens"], json!(17));
        assert_eq!(out["usage"]["completion_tokens"], json!(7));
        assert_eq!(
            out["usage"]["prompt_tokens_details"]["cached_tokens"],
            json!(5)
        );
    }

    fn frames_to_json(frames: &[String]) -> Vec<Value> {
        frames
            .iter()
            .filter_map(|f| {
                let data = f.trim().strip_prefix("data: ")?;
                if data == "[DONE]" {
                    return Some(json!("[DONE]"));
                }
                serde_json::from_str(data).ok()
            })
            .collect()
    }

    fn sse(name: &str, data: Value) -> String {
        format!("event: {name}\ndata: {data}\n\n")
    }

    #[test]
    fn stream_translates_text_then_finishes() {
        let mut tr = ChatStreamTranslator::new("claude-alias", false);
        let mut frames = Vec::new();
        frames.extend(
            tr.push(
                sse(
                    "message_start",
                    json!({"type": "message_start", "message": {
                        "id": "msg_abc", "usage": {"input_tokens": 3, "cache_read_input_tokens": 2}
                    }}),
                )
                .as_bytes(),
            ),
        );
        frames.extend(tr.push(
            sse(
                "content_block_start",
                json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
            )
            .as_bytes(),
        ));
        frames.extend(tr.push(
            sse(
                "content_block_delta",
                json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Hi"}}),
            )
            .as_bytes(),
        ));
        frames.extend(tr.push(
            sse(
                "message_delta",
                json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 4}}),
            )
            .as_bytes(),
        ));
        frames.extend(tr.push(sse("message_stop", json!({"type": "message_stop"})).as_bytes()));
        let parsed = frames_to_json(&frames);
        let text: String = parsed
            .iter()
            .filter_map(|v| {
                v.pointer("/choices/0/delta/content")
                    .and_then(Value::as_str)
            })
            .collect();
        assert_eq!(text, "Hi");
        let finish = parsed.iter().find_map(|v| {
            v.pointer("/choices/0/finish_reason")
                .and_then(Value::as_str)
        });
        assert_eq!(finish, Some("stop"));
        assert_eq!(parsed.last(), Some(&json!("[DONE]")));
        assert!(
            parsed[0]["id"]
                .as_str()
                .unwrap()
                .starts_with("chatcmpl-abc")
        );
    }

    #[test]
    fn stream_translates_tool_arguments() {
        let mut tr = ChatStreamTranslator::new("m", false);
        let mut frames = Vec::new();
        frames.extend(tr.push(
            sse(
                "content_block_start",
                json!({"type": "content_block_start", "index": 1,
                       "content_block": {"type": "tool_use", "id": "toolu_9", "name": "search", "input": {}}}),
            )
            .as_bytes(),
        ));
        frames.extend(
            tr.push(
                sse(
                    "content_block_delta",
                    json!({"type": "content_block_delta", "index": 1,
                       "delta": {"type": "input_json_delta", "partial_json": "{\"q\":"}}),
                )
                .as_bytes(),
            ),
        );
        frames.extend(
            tr.push(
                sse(
                    "content_block_delta",
                    json!({"type": "content_block_delta", "index": 1,
                       "delta": {"type": "input_json_delta", "partial_json": "\"x\"}"}}),
                )
                .as_bytes(),
            ),
        );
        let parsed = frames_to_json(&frames);
        assert_eq!(
            parsed[0]["choices"][0]["delta"]["tool_calls"][0]["id"],
            json!("toolu_9")
        );
        let args: String = parsed
            .iter()
            .filter_map(|v| {
                v.pointer("/choices/0/delta/tool_calls/0/function/arguments")
                    .and_then(Value::as_str)
            })
            .collect();
        assert_eq!(args, "{\"q\":\"x\"}");
    }

    #[test]
    fn truncated_stream_still_finishes() {
        let mut tr = ChatStreamTranslator::new("m", false);
        let _ = tr.push(
            sse(
                "content_block_delta",
                json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "partial"}}),
            )
            .as_bytes(),
        );
        let frames = tr.finish();
        let parsed = frames_to_json(&frames);
        assert_eq!(parsed.last(), Some(&json!("[DONE]")));
        assert_eq!(parsed[0]["choices"][0]["finish_reason"], json!("stop"));
    }

    #[test]
    fn error_event_becomes_an_openai_error_frame() {
        let mut tr = ChatStreamTranslator::new("m", false);
        let frames = tr.push(
            sse(
                "error",
                json!({"type": "error", "error": {"type": "overloaded_error", "message": "busy"}}),
            )
            .as_bytes(),
        );
        let parsed = frames_to_json(&frames);
        assert_eq!(parsed[0]["error"]["message"], json!("busy"));
        assert_eq!(parsed[1], json!("[DONE]"));
        // EOF after an error must not append a finish chunk after [DONE].
        let tail = tr.finish();
        assert!(
            tail.is_empty(),
            "error stream emitted more frames: {tail:?}"
        );
    }

    #[test]
    fn parallel_tool_calls_without_tool_choice_still_disables_parallel_use() {
        let openai = json!({
            "model": "claude-sonnet-4-5",
            "messages": [{"role": "user", "content": "hi"}],
            "parallel_tool_calls": false,
        });
        let out = openai_chat_to_anthropic(&openai).expect("translates");
        assert_eq!(
            out["tool_choice"],
            json!({"type": "auto", "disable_parallel_tool_use": true})
        );
    }

    #[test]
    fn error_body_maps_to_openai_envelope() {
        let out = error_body_to_openai(
            br#"{"type":"error","error":{"type":"invalid_request_error","message":"bad"}}"#,
        )
        .expect("json error");
        assert_eq!(out["error"]["message"], json!("bad"));
        assert_eq!(out["error"]["type"], json!("invalid_request_error"));
        assert!(error_body_to_openai(b"not json").is_none());
    }

    #[test]
    fn responses_request_maps_instructions_items_and_tools() {
        let openai = json!({
            "model": "claude-sonnet-4-5",
            "instructions": "Be brief.",
            "max_output_tokens": 128,
            "input": [
                {"type": "message", "role": "user",
                 "content": [{"type": "input_text", "text": "check"}]},
                {"type": "function_call", "call_id": "call_1",
                 "name": "search", "arguments": "{\"q\":\"x\"}"},
                {"type": "function_call_output", "call_id": "call_1", "output": "found"},
            ],
            "tools": [{"type": "function", "name": "search",
                       "parameters": {"type": "object"}}],
            "tool_choice": {"type": "function", "name": "search"},
            "parallel_tool_calls": false,
        });
        let out = openai_responses_to_anthropic(&openai).expect("translates");
        assert_eq!(out["system"], json!("Be brief."));
        assert_eq!(out["max_tokens"], json!(128));
        assert_eq!(out["messages"][0]["content"][0]["text"], json!("check"));
        assert_eq!(out["messages"][1]["content"][0]["type"], json!("tool_use"));
        assert_eq!(
            out["messages"][2]["content"][0]["type"],
            json!("tool_result")
        );
        assert_eq!(out["tools"][0]["name"], json!("search"));
        assert_eq!(
            out["tool_choice"],
            json!({"type": "tool", "name": "search", "disable_parallel_tool_use": true})
        );
    }

    #[test]
    fn responses_response_lists_message_and_function_calls() {
        let message = json!({
            "id": "msg_1",
            "content": [
                {"type": "text", "text": "hi"},
                {"type": "tool_use", "id": "toolu_1", "name": "search", "input": {"q": "x"}},
            ],
            "stop_reason": "tool_use",
            "usage": {"input_tokens": 4, "output_tokens": 2},
        });
        let out = anthropic_message_to_openai_responses(&message, "alias");
        assert_eq!(out["object"], json!("response"));
        assert_eq!(out["status"], json!("completed"));
        assert_eq!(out["model"], json!("alias"));
        assert_eq!(out["output"][0]["type"], json!("message"));
        assert_eq!(out["output"][0]["content"][0]["text"], json!("hi"));
        assert_eq!(out["output"][1]["type"], json!("function_call"));
        assert_eq!(out["output"][1]["arguments"], json!("{\"q\":\"x\"}"));
        assert_eq!(out["usage"]["input_tokens"], json!(4));
        assert_eq!(out["usage"]["total_tokens"], json!(6));
    }

    #[test]
    fn responses_stream_emits_created_deltas_and_completed() {
        let mut tr = ResponsesStreamTranslator::new("alias");
        let mut frames = Vec::new();
        for (name, data) in [
            (
                "message_start",
                json!({"type": "message_start", "message": {"id": "msg_a", "usage": {"input_tokens": 2}}}),
            ),
            (
                "content_block_start",
                json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
            ),
            (
                "content_block_delta",
                json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Hello"}}),
            ),
            (
                "content_block_stop",
                json!({"type": "content_block_stop", "index": 0}),
            ),
            (
                "message_delta",
                json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 1}}),
            ),
            ("message_stop", json!({"type": "message_stop"})),
        ] {
            frames.extend(tr.push(sse(name, data).as_bytes()));
        }
        let parsed = frames_to_json(&frames);
        let types: Vec<&str> = parsed
            .iter()
            .filter_map(|v| v.get("type").and_then(Value::as_str))
            .collect();
        assert!(types.contains(&"response.created"), "{types:?}");
        assert!(types.contains(&"response.output_text.delta"), "{types:?}");
        assert_eq!(types.last(), Some(&"response.completed"));
        let delta = parsed
            .iter()
            .find(|v| v["type"] == "response.output_text.delta")
            .unwrap();
        assert_eq!(delta["delta"], json!("Hello"));
        let completed = parsed.last().unwrap();
        assert_eq!(
            completed["response"]["output"][0]["content"][0]["text"],
            json!("Hello")
        );
        assert_eq!(completed["response"]["usage"]["output_tokens"], json!(1));
        let seqs: Vec<u64> = parsed
            .iter()
            .filter_map(|v| v["sequence_number"].as_u64())
            .collect();
        assert!(seqs.windows(2).all(|w| w[0] < w[1]), "{seqs:?}");
    }

    #[test]
    fn responses_stream_translates_tool_arguments_and_closes_on_truncation() {
        let mut tr = ResponsesStreamTranslator::new("m");
        let mut frames = Vec::new();
        for (name, data) in [
            (
                "content_block_start",
                json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": "toolu_1", "name": "search", "input": {}}}),
            ),
            (
                "content_block_delta",
                json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": "{\"q\":"}}),
            ),
            (
                "content_block_stop",
                json!({"type": "content_block_stop", "index": 0}),
            ),
        ] {
            frames.extend(tr.push(sse(name, data).as_bytes()));
        }
        // EOF without message_stop still closes the response.
        frames.extend(tr.finish());
        let parsed = frames_to_json(&frames);
        let arg_delta = parsed
            .iter()
            .find(|v| v["type"] == "response.function_call_arguments.delta")
            .unwrap();
        assert_eq!(arg_delta["delta"], json!("{\"q\":"));
        assert_eq!(parsed.last().unwrap()["type"], json!("response.completed"));
        assert_eq!(
            parsed.last().unwrap()["response"]["output"][0]["type"],
            json!("function_call")
        );
    }
}
