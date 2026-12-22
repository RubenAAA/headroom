//! Checks the tool calls in the model's answer before the agent gets them.
//!
//! A stream is relayed frame by frame. The arguments of an Anthropic
//! `tool_use` pass through as they arrive, and only the
//! `content_block_stop` that completes the call waits for the rules: a
//! client runs a call once its block is complete, so withholding that frame
//! withholds the call, at no cost in latency. On a hit an `error` event takes
//! the frame's place and the stream ends.

use axum::body::{Body, Bytes};
use axum::http::{StatusCode, header};
use axum::response::Response;
use futures_util::StreamExt;
use serde_json::Value;

use super::{FleetGate, argument_text, check_rules, error_body, error_response, pause_on, scan};
use crate::sse::SseFramer;

/// Relay `response`, blocking it at the first tool call that breaks a rule.
pub(super) async fn guard(
    response: Response,
    gate: FleetGate,
    agent: String,
    max_body_bytes: usize,
) -> Response {
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if content_type.starts_with("text/event-stream") {
        let (parts, body) = response.into_parts();
        return Response::from_parts(parts, guard_stream(body, StreamGuard::new(gate, agent)));
    }
    if !content_type.starts_with("application/json") {
        return response;
    }
    let (parts, body) = response.into_parts();
    let bytes = match axum::body::to_bytes(body, max_body_bytes).await {
        Ok(bytes) => bytes,
        Err(error) => {
            return error_response(StatusCode::BAD_GATEWAY, format!("response body: {error}"));
        }
    };
    let findings = serde_json::from_slice(&bytes)
        .map(|parsed: Value| scan(&parsed))
        .unwrap_or_default();
    match pause_on(&gate, &agent, findings, "answer") {
        Some(blocked) => error_response(StatusCode::FORBIDDEN, blocked),
        None => Response::from_parts(parts, Body::from(bytes)),
    }
}

fn guard_stream(body: Body, guard: StreamGuard) -> Body {
    let state = Some((body.into_data_stream(), guard));
    Body::from_stream(futures_util::stream::unfold(state, |state| async move {
        let (mut inner, mut guard) = state?;
        loop {
            let (chunk, last) = match inner.next().await {
                Some(Ok(chunk)) => (chunk, false),
                Some(Err(error)) => return Some((Err(error), None)),
                None => (Bytes::new(), true),
            };
            let (out, blocked) = guard.relay(&chunk, last);
            if blocked || last {
                return (!out.is_empty()).then_some((Ok(Bytes::from(out)), None));
            }
            if !out.is_empty() {
                return Some((Ok(Bytes::from(out)), Some((inner, guard))));
            }
        }
    }))
}

/// An Anthropic `tool_use` block whose arguments are still arriving.
struct OpenCall {
    tool: String,
    /// The start frame's input: `{}` when deltas follow, else complete.
    input: Value,
    partial_json: String,
}

struct StreamGuard {
    gate: FleetGate,
    agent: String,
    framer: SseFramer,
    open: Option<OpenCall>,
}

impl StreamGuard {
    fn new(gate: FleetGate, agent: String) -> Self {
        Self {
            gate,
            agent,
            framer: SseFramer::new(),
            open: None,
        }
    }

    /// The bytes to send on for this chunk, and whether the stream was
    /// blocked and must end after them.
    fn relay(&mut self, chunk: &[u8], last: bool) -> (Vec<u8>, bool) {
        self.framer.push(chunk);
        let mut out = Vec::with_capacity(chunk.len());
        while let Some((raw, parse)) = self.framer.next_raw_block_with_parse() {
            if let Some(blocked) = self.check(&parse) {
                out.extend_from_slice(&blocked);
                return (out, true);
            }
            out.extend_from_slice(&raw);
        }
        if last {
            // A final frame without its blank line.
            let rest = self.framer.take_remaining();
            match self.check(&rest) {
                Some(blocked) => out.extend_from_slice(&blocked),
                None => out.extend_from_slice(&rest),
            }
        }
        (out, false)
    }

    /// The `error` frame to send instead of this one, if it completes a
    /// call that breaks a rule.
    fn check(&mut self, frame: &[u8]) -> Option<Vec<u8>> {
        let event = frame
            .split(|byte| matches!(byte, b'\n' | b'\r'))
            .filter_map(|line| line.strip_prefix(b"data:"))
            .find_map(|data| serde_json::from_slice::<Value>(data).ok())?;
        let text = |pointer: &str| event.pointer(pointer).and_then(Value::as_str);
        let findings = match text("/type") {
            Some("content_block_start") => {
                self.open = (text("/content_block/type") == Some("tool_use")).then(|| OpenCall {
                    tool: text("/content_block/name").unwrap_or_default().to_string(),
                    input: event["content_block"]["input"].clone(),
                    partial_json: String::new(),
                });
                return None;
            }
            Some("content_block_delta") => {
                if let (Some(call), Some(json)) = (&mut self.open, text("/delta/partial_json")) {
                    call.partial_json.push_str(json);
                }
                return None;
            }
            Some("content_block_stop") => {
                let call = self.open.take()?;
                let arguments = if call.partial_json.is_empty() {
                    call.input
                } else {
                    Value::String(call.partial_json)
                };
                check_rules(&call.tool, &argument_text(Some(&arguments)))
                    .into_iter()
                    .collect()
            }
            // Any other protocol: a frame that carries a whole call.
            _ => scan(&event),
        };
        let blocked = pause_on(&self.gate, &self.agent, findings, "answer")?;
        Some(format!("event: error\ndata: {}\n\n", error_body(&blocked)).into_bytes())
    }
}
