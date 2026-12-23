//! Checks the tool calls in the model's answer before the agent gets them.
//!
//! A stream is relayed frame by frame. The arguments of an Anthropic
//! `tool_use` pass through as they arrive, and only the
//! `content_block_stop` that completes the call waits for the rules: a
//! client runs a call once its block is complete, so withholding that frame
//! withholds the call, at no cost in latency. On a hit an `error` event takes
//! the frame's place and the stream ends.
//!
//! A compressed answer is relayed unchecked, with one warning per process:
//! the proxy asks the upstream for plain bytes, so none should arrive.

use std::collections::HashMap;
use std::sync::Once;

use axum::body::{Body, Bytes};
use axum::http::{StatusCode, header};
use axum::response::Response;
use futures_util::StreamExt;
use serde_json::Value;

use super::{FleetGate, arguments, check_rules, error_body, error_response, pause_on, scan};
use crate::sse::SseFramer;

/// Relay `response`, blocking it at the first tool call that breaks a rule.
pub(super) async fn guard(
    response: Response,
    gate: FleetGate,
    agent: String,
    worktree: Option<String>,
    max_body_bytes: usize,
) -> Response {
    let encoding = header_text(&response, header::CONTENT_ENCODING);
    if !encoding.is_empty() && !encoding.eq_ignore_ascii_case("identity") {
        static WARNED: Once = Once::new();
        WARNED.call_once(|| warn_unchecked(&encoding, &agent));
        return response;
    }
    let content_type = header_text(&response, header::CONTENT_TYPE);
    if content_type.starts_with("text/event-stream") {
        let (parts, body) = response.into_parts();
        let guard = StreamGuard {
            gate,
            agent,
            worktree,
            framer: SseFramer::new(),
            open: HashMap::new(),
        };
        return Response::from_parts(parts, guard_stream(body, guard));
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
        .map(|parsed: Value| scan(&parsed, worktree.as_deref()))
        .unwrap_or_default();
    match pause_on(&gate, &agent, findings, "answer") {
        Some(blocked) => error_response(StatusCode::FORBIDDEN, blocked),
        None => Response::from_parts(parts, Body::from(bytes)),
    }
}

/// Owned, so that no borrow of the response is held across an await.
fn header_text(response: &Response, name: header::HeaderName) -> String {
    let value = response.headers().get(name);
    let text = value.and_then(|v| v.to_str().ok());
    text.unwrap_or_default().to_string()
}

fn warn_unchecked(encoding: &str, agent: &str) {
    tracing::warn!(
        event = "fleet_answer_unchecked",
        encoding,
        agent,
        "a compressed answer went to a fleet agent without its tool calls checked; logged once"
    );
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
    worktree: Option<String>,
    framer: SseFramer,
    /// By content block index: blocks may overlap.
    open: HashMap<u64, OpenCall>,
}

impl StreamGuard {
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
        let index = event["index"].as_u64().unwrap_or_default();
        let findings = match text("/type") {
            Some("content_block_start") => {
                if text("/content_block/type") == Some("tool_use") {
                    let call = OpenCall {
                        tool: text("/content_block/name").unwrap_or_default().to_string(),
                        input: event["content_block"]["input"].clone(),
                        partial_json: String::new(),
                    };
                    self.open.insert(index, call);
                }
                return None;
            }
            Some("content_block_delta") => {
                if let (Some(call), Some(json)) =
                    (self.open.get_mut(&index), text("/delta/partial_json"))
                {
                    call.partial_json.push_str(json);
                }
                return None;
            }
            Some("content_block_stop") => {
                let call = self.open.remove(&index)?;
                let input = if call.partial_json.is_empty() {
                    call.input
                } else {
                    arguments(Some(&Value::String(call.partial_json)))
                };
                check_rules(&call.tool, &input, self.worktree.as_deref())
                    .into_iter()
                    .collect()
            }
            // Any other protocol: a frame that carries a whole call.
            _ => scan(&event, self.worktree.as_deref()),
        };
        let blocked = pause_on(&self.gate, &self.agent, findings, "answer")?;
        Some(format!("event: error\ndata: {}\n\n", error_body(&blocked)).into_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tracing_subscriber::layer::{Context, Layer, SubscriberExt};

    /// Counts `fleet_answer_unchecked` events.
    struct Unchecked(Arc<Mutex<usize>>);

    impl<S: tracing::Subscriber> Layer<S> for Unchecked {
        fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
            struct Name(bool);
            impl tracing::field::Visit for Name {
                fn record_debug(&mut self, _: &tracing::field::Field, _: &dyn std::fmt::Debug) {}
                fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                    self.0 |= field.name() == "event" && value == "fleet_answer_unchecked";
                }
            }
            let mut name = Name(false);
            event.record(&mut name);
            *self.0.lock().unwrap() += usize::from(name.0);
        }
    }

    #[tokio::test]
    async fn compressed_answer_is_relayed_and_logged_once() {
        let count = Arc::new(Mutex::new(0));
        let _log = tracing::subscriber::set_default(
            tracing_subscriber::registry().with(Unchecked(count.clone())),
        );
        let gate = FleetGate::default();
        for _ in 0..2 {
            let answer = Response::builder()
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::CONTENT_ENCODING, "gzip")
                .body(Body::from(&b"\x1f\x8bnot read"[..]))
                .unwrap();
            let relayed = guard(answer, gate.clone(), "h1".into(), None, 1024).await;
            assert_eq!(relayed.headers()[header::CONTENT_ENCODING], "gzip");
            let body = axum::body::to_bytes(relayed.into_body(), 1024).await;
            assert_eq!(&body.unwrap()[..], b"\x1f\x8bnot read");
        }
        assert_eq!(*count.lock().unwrap(), 1);
        assert!(gate.pause_reason().is_none());
    }
}
