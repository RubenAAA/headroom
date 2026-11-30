//! Close out an Anthropic stream that dies after the client is committed.
//!
//! `stream_retry` covers the drops it can: while the opening bytes are still
//! held nothing has reached the client, so the request can simply be made
//! again. Once those bytes are flushed that door shuts. The old behaviour from
//! there on was to hand the transport error to the client, which kills the
//! response body mid-frame — the client sees a reset socket and reports the
//! turn as lost. Over one logged day that was 11 turns, against 6 the hold
//! caught.
//!
//! Nothing can recover the tokens the model never sent. What is recoverable is
//! the *shape* of the reply: a truncated message that is still well-formed ends
//! the turn, hands control back, and leaves the session usable. So on a drop
//! this synthesises the events the stream still owed — close the open block,
//! `message_delta` with a stop reason, `message_stop` — and ends the body
//! normally.
//!
//! Three things make that safe to do.
//!
//! **The reply says it was cut off.** A truncated answer dressed up as a
//! complete one is worse than an error, so the tail carries a marker in the
//! text. The user sees where the model stopped.
//!
//! **A `tool_use` block is never half-emitted.** Its input arrives as a stream
//! of JSON fragments, and a fragment closed off early is either unparseable or,
//! worse, parseable and wrong — `{"command":"rm -rf /home/user/proj` is a valid
//! prefix of a command nobody asked for. So `tool_use` blocks are withheld
//! until their `content_block_stop` arrives and released in one piece. A drop
//! part-way through discards them, and the client is left with the text, which
//! is exactly what it can safely act on. The cost is that tool input no longer
//! paints token by token.
//!
//! **A failure the provider reported is left alone.** Anthropic ends a failed
//! generation with `event: error`, and the in-band retry below acts on it.
//! Closing such a stream off as a finished turn would hide a real error and
//! strand the retry, so a stream that carried one gets no tail. The same goes
//! for a transport error that arrives after `message_stop`: the message is
//! complete, and the error is noise trailing it.
//!
//! The marker text is also what guarantees the message has content. An
//! assistant turn with no content blocks is rejected when the client sends the
//! history back, so a drop before any block opened would trade one dead turn
//! for a dead conversation.
//!
//! This sits closest to the client, above the telemetry tee, so cost and
//! savings accounting still sees the stream end short and books it as the
//! incomplete turn it was.

use bytes::Bytes;
use futures_util::{Stream, StreamExt};

use super::framing::SseFramer;

/// Depth of the hand-off queue to the client. Matches `stream_retry`.
const CLIENT_QUEUE_DEPTH: usize = 64;

/// Appended to the reply so a truncated answer never reads as a finished one.
const TRUNCATION_MARKER: &str = "\n\n[truncated: the connection to the API dropped mid-response]";

/// Request header a client sets to choose how a mid-message drop is closed.
/// Read on routed (translated) turns, where headless agents run; the direct
/// Anthropic path always closes with the tail. Absent or unrecognised means
/// the default ([`DropClose::Error`]); `tail` opts back into the marker.
pub(crate) const DROP_CLOSE_HEADER: &str = "x-headroom-on-drop";

/// How a stream that died mid-message is closed.
///
/// The default is [`DropClose::Error`]. A headless client has nobody to read
/// a marker: `claude -p` reports a tailed turn as a success (`is_error:
/// false`, the marker as the whole answer — measured 2026-10-05), so an
/// agent pipeline takes a dropped answer for a finished one. Ended with an
/// in-band `error` instead, the same client re-sends the turn unstreamed
/// and gets the full answer, or reports the failure if that fails too. The
/// tail stays for a person at a terminal who would rather see the partial
/// text and decide themselves.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum DropClose {
    /// Close the message well-formed, marked truncated. Opt in with
    /// `x-headroom-on-drop: tail`.
    Tail,
    /// End the stream with an in-band `api_error`. The default, and the
    /// `x-headroom-on-drop: error` value.
    #[default]
    Error,
}

impl DropClose {
    pub(crate) fn from_headers(headers: &axum::http::HeaderMap) -> Self {
        match headers.get(DROP_CLOSE_HEADER).and_then(|v| v.to_str().ok()) {
            Some(v) if v.trim().eq_ignore_ascii_case("tail") => Self::Tail,
            Some(v) if v.trim().eq_ignore_ascii_case("error") => Self::Error,
            _ => Self::default(),
        }
    }
}

/// The marker for a drop that took an unfinished tool call with it.
///
/// A discarded `tool_use` is the expensive case and it used to read exactly
/// like the cheap one. The turn ends well-formed, `stop_reason` is `end_turn`,
/// and the call never ran — so an `Agent` lost this way is indistinguishable
/// from a subagent that finished and chose to report nothing, and a lost
/// `SendMessage` looks like a teammate sitting idle. Measured 2026-08-26 at
/// 07:59:16: one dropped `Agent` block, 443 discarded blocks behind it, and
/// nothing in the reply that said so.
///
/// Naming the call is what makes it recoverable. The model reads this on its
/// next turn and re-issues the call itself, which is the only repair available
/// here — the tokens are gone and the block cannot be rebuilt from a fragment.
///
/// `target` is what the call was aimed at, when the fragment that reached us
/// already held it (see `call_target`). It saves the model, and whoever reads
/// the transcript, from re-deriving which of a worker's edits was lost.
fn tool_truncation_marker(tool_name: Option<&str>, target: Option<&str>) -> String {
    match (tool_name, target) {
        (Some(name), Some(target)) => format!(
            "\n\n[truncated: the connection to the API dropped mid-response. \
             A pending `{name}` tool call ({target}) was discarded and did NOT run. \
             Re-issue it if it is still wanted.]"
        ),
        (Some(name), None) => format!(
            "\n\n[truncated: the connection to the API dropped mid-response. \
             A pending `{name}` tool call was discarded and did NOT run. \
             Re-issue it if it is still wanted.]"
        ),
        (None, _) => "\n\n[truncated: the connection to the API dropped mid-response. \
             A pending tool call was discarded and did NOT run. \
             Re-issue it if it is still wanted.]"
            .to_string(),
    }
}

/// How much of a call's arguments is kept to name its target.
const TARGET_SCAN_BYTES: usize = 1024;
/// Longest target shown in the marker.
const TARGET_SHOWN_CHARS: usize = 120;

/// What a cut-off tool call was aimed at, read from the start of its arguments:
/// the first of `file_path`, `path`, `notebook_path`, `command`, `pattern`,
/// `url` whose string value had fully arrived. A value cut off mid-string is
/// left out, since half a path names the wrong file.
fn call_target(partial_json: &str) -> Option<String> {
    [
        "file_path",
        "path",
        "notebook_path",
        "command",
        "pattern",
        "url",
    ]
    .iter()
    .find_map(|key| {
        let rest = partial_json.split_once(&format!("\"{key}\":\""))?.1;
        let mut value = String::new();
        let mut chars = rest.chars();
        loop {
            match chars.next()? {
                '"' => break,
                '\\' => value.push(chars.next()?),
                c => value.push(c),
            }
        }
        (!value.is_empty()).then(|| {
            let shown: String = value.chars().take(TARGET_SHOWN_CHARS).collect();
            let cut = if shown.len() < value.len() { "..." } else { "" };
            format!("{key}: {shown}{cut}")
        })
    })
}

/// The kind of content block currently open on the wire.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Text,
    /// `tool_use`, withheld until complete.
    ToolUse,
    /// `thinking`, `redacted_thinking`, or anything a future model adds.
    /// Closable, but not something the marker can be appended to.
    Opaque,
}

/// What the client has been told about this message so far.
#[derive(Default)]
struct Wire {
    saw_message_start: bool,
    saw_message_stop: bool,
    /// Index and kind of the block currently open, on the wire or withheld.
    open: Option<(u64, Kind)>,
    /// Name of the open `tool_use` block, for the marker when it is discarded.
    open_tool_name: Option<String>,
    /// The start of the open `tool_use` block's arguments, to name its target.
    open_tool_args: String,
    /// Highest block index the client has seen, for placing a new tail block.
    max_index: u64,
    /// Whether any block index has been seen at all.
    any_block: bool,
    /// Running output-token count, for the synthetic `message_delta`.
    output_tokens: u64,
    /// Whether an in-band `error` event has gone to the client.
    saw_error: bool,
}

impl Wire {
    /// Fold one event into the picture.
    fn observe(&mut self, v: &serde_json::Value) {
        let ty = v.get("type").and_then(|t| t.as_str()).unwrap_or_default();
        match ty {
            "message_start" => {
                // A second `message_start` is a second message: the CCR layer
                // below can answer a retrieval and drive another round through
                // the same body. State from the finished one must not decide
                // how this one ends.
                *self = Self::default();
                self.saw_message_start = true;
                if let Some(n) = v
                    .pointer("/message/usage/output_tokens")
                    .and_then(|n| n.as_u64())
                {
                    self.output_tokens = n;
                }
            }
            // Anthropic ends a stream this way when generation fails part-way.
            // The client has been told the truth, and the in-band retry below
            // owns what happens next, so the tail stays out of it.
            "error" => {
                self.saw_error = true;
            }
            "content_block_start" => {
                let index = v.get("index").and_then(|i| i.as_u64()).unwrap_or(0);
                let kind = match v
                    .pointer("/content_block/type")
                    .and_then(|t| t.as_str())
                    .unwrap_or_default()
                {
                    "text" => Kind::Text,
                    "tool_use" | "server_tool_use" | "mcp_tool_use" => Kind::ToolUse,
                    _ => Kind::Opaque,
                };
                // The name arrives on the opening frame and nowhere else, so it
                // has to be taken here or it is gone by the time the block is
                // discarded.
                self.open_tool_name = (kind == Kind::ToolUse)
                    .then(|| {
                        v.pointer("/content_block/name")
                            .and_then(|n| n.as_str())
                            .map(str::to_owned)
                    })
                    .flatten();
                self.open_tool_args.clear();
                self.open = Some((index, kind));
                self.max_index = self.max_index.max(index);
                self.any_block = true;
            }
            "content_block_stop" => {
                self.open = None;
                // The block completed, so its name is no longer the name of
                // anything that was lost.
                self.open_tool_name = None;
                self.open_tool_args.clear();
            }
            "content_block_delta" => {
                if self.open_tool_name.is_some()
                    && self.open_tool_args.len() < TARGET_SCAN_BYTES
                    && let Some(part) = v.pointer("/delta/partial_json").and_then(|p| p.as_str())
                {
                    self.open_tool_args.push_str(part);
                }
            }
            "message_delta" => {
                if let Some(n) = v.pointer("/usage/output_tokens").and_then(|n| n.as_u64()) {
                    self.output_tokens = n;
                }
            }
            "message_stop" => {
                self.saw_message_stop = true;
            }
            _ => {}
        }
    }

    /// The events the stream still owed the client, in order.
    ///
    /// Empty when the message already ended properly, or when it never
    /// started — with no `message_start` on the wire there is no message to
    /// close, and the error belongs to the layer below.
    fn tail(&self, close: DropClose) -> Vec<Bytes> {
        if !self.saw_message_start || self.saw_message_stop || self.saw_error {
            return Vec::new();
        }
        if close == DropClose::Error {
            // Nothing is closed first: the client discards a message that ends
            // in an error, open blocks included, and a withheld tool block
            // never reached it.
            return vec![frame(
                "error",
                &serde_json::json!({
                    "type": "error",
                    "error": {
                        "type": "api_error",
                        "message": "the connection to the API dropped mid-response",
                    },
                }),
            )];
        }
        let mut out = Vec::new();
        // What the marker says. A drop that discarded a tool call has to name
        // it: that is the difference between a turn the model can repair and
        // one that reads as finished.
        let marker: String = match self.open {
            Some((_, Kind::ToolUse)) => tool_truncation_marker(
                self.open_tool_name.as_deref(),
                call_target(&self.open_tool_args).as_deref(),
            ),
            _ => TRUNCATION_MARKER.to_string(),
        };
        // Where the marker goes. An open text block can take it directly;
        // anything else has to be closed first and the marker given its own
        // block after it.
        let marker_index = match self.open {
            Some((index, Kind::Text)) => {
                out.push(delta_event(index, &marker));
                out.push(stop_event(index));
                None
            }
            Some((index, Kind::Opaque)) => {
                out.push(stop_event(index));
                Some(index + 1)
            }
            // A withheld `tool_use` block never reached the wire, so there is
            // nothing to close — its index is simply reused.
            Some((index, Kind::ToolUse)) => Some(index),
            None if self.any_block => Some(self.max_index + 1),
            None => Some(0),
        };
        if let Some(index) = marker_index {
            out.push(start_event(index));
            out.push(delta_event(index, marker.trim_start()));
            out.push(stop_event(index));
        }
        // `end_turn` rather than a truer-sounding reason: it is the one stop
        // reason every client reads as "the model is done, the human has the
        // floor again", which is the whole point of synthesising a tail.
        out.push(frame(
            "message_delta",
            &serde_json::json!({
                "type": "message_delta",
                "delta": {"stop_reason": "end_turn", "stop_sequence": null},
                "usage": {"output_tokens": self.output_tokens},
            }),
        ));
        out.push(frame(
            "message_stop",
            &serde_json::json!({"type": "message_stop"}),
        ));
        out
    }
}

/// Rewrite a `message_delta`'s `stop_reason`. The client refuses a whole turn
/// that claims a tool call it never received — "Content block not found" on
/// the far side — so when the tool block is dropped the claim has to go too.
fn rewrite_stop_reason(v: &serde_json::Value, reason: &str) -> Bytes {
    let mut v = v.clone();
    if let Some(delta) = v.get_mut("delta")
        && let Some(obj) = delta.as_object_mut()
    {
        obj.insert(
            "stop_reason".to_string(),
            serde_json::Value::String(reason.to_string()),
        );
    }
    frame("message_delta", &v)
}

fn frame(name: &str, data: &serde_json::Value) -> Bytes {
    Bytes::from(format!("event: {name}\ndata: {data}\n\n"))
}

fn start_event(index: u64) -> Bytes {
    frame(
        "content_block_start",
        &serde_json::json!({
            "type": "content_block_start",
            "index": index,
            "content_block": {"type": "text", "text": ""},
        }),
    )
}

fn delta_event(index: u64, text: &str) -> Bytes {
    frame(
        "content_block_delta",
        &serde_json::json!({
            "type": "content_block_delta",
            "index": index,
            "delta": {"type": "text_delta", "text": text},
        }),
    )
}

fn stop_event(index: u64) -> Bytes {
    frame(
        "content_block_stop",
        &serde_json::json!({"type": "content_block_stop", "index": index}),
    )
}

/// The JSON payload of a raw SSE block, if it has one.
///
/// Comments and keepalives have no `data:` line; they are forwarded untouched
/// and need no parsing.
fn payload(raw: &[u8]) -> Option<serde_json::Value> {
    raw.split(|b| *b == b'\n')
        .filter_map(|line| line.strip_prefix(b"data:"))
        .find_map(|rest| serde_json::from_slice(rest).ok())
}

/// The client stopped reading. Log it before unwinding: returning here drops
/// `inner`, so the rest of the turn — `message_stop` included — is never
/// pulled, and never crosses the telemetry tee either. Without this line the
/// only trace is a `stream_incomplete` warning that reads like a provider
/// fault when the hangup was on our side of the wire.
fn client_gone(request_id: &str) {
    tracing::warn!(
        request_id = %request_id,
        event = "stream_finisher_client_gone",
        "client stopped reading; upstream tail left unread"
    );
}

/// Wrap an Anthropic SSE body so it always ends as a well-formed message.
///
/// Generic over the stream's error type (same shape as `rewrite_anthropic_stream`):
/// the direct path feeds `reqwest::Error` straight from the upstream body, the
/// routed path feeds `std::io::Error` out of its OpenAI→Anthropic translator.
/// Errors are only ever logged and forwarded, never inspected.
pub(crate) fn finish_on_drop<S, E>(
    inner: S,
    request_id: String,
) -> impl Stream<Item = Result<Bytes, E>>
where
    S: Stream<Item = Result<Bytes, E>> + Send + 'static,
    E: std::fmt::Display + std::fmt::Debug + Send + 'static,
{
    finish_on_drop_with(inner, request_id, DropClose::Tail)
}

/// `finish_on_drop`, with the close the client asked for (see `DropClose`).
pub(crate) fn finish_on_drop_with<S, E>(
    inner: S,
    request_id: String,
    close: DropClose,
) -> impl Stream<Item = Result<Bytes, E>>
where
    S: Stream<Item = Result<Bytes, E>> + Send + 'static,
    E: std::fmt::Display + std::fmt::Debug + Send + 'static,
{
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, E>>(CLIENT_QUEUE_DEPTH);

    tokio::spawn(async move {
        let mut inner = Box::pin(inner);
        let mut framer = SseFramer::new();
        let mut wire = Wire::default();
        // Raw blocks of a `tool_use` block that has not yet completed.
        let mut withheld: Vec<Bytes> = Vec::new();
        // Whether a complete `tool_use` block has actually reached the client.
        // `stop_reason: tool_use` is only honest if this is true.
        let mut delivered_tool_use = false;
        // Set when an open tool block's buffer was thrown away. The rest of
        // that block is dropped too, rather than reaching the client without
        // the `content_block_start` that opened it.
        let mut abandoned = false;
        // Set when the body died. Held as the error, not a string: when there
        // is no message to close, the client is owed the error itself.
        let mut drop_err: Option<E> = None;

        loop {
            let chunk = match inner.next().await {
                Some(Ok(b)) => b,
                Some(Err(e)) => {
                    drop_err = Some(e);
                    break;
                }
                None => break,
            };
            framer.push(&chunk);
            while let Some((raw, parse)) = framer.next_raw_block_with_parse() {
                let Some(v) = payload(&parse) else {
                    // A keepalive or comment. It carries no data and no
                    // ordering, so it goes straight out even mid-tool-block —
                    // holding it back would risk spending the client's idle
                    // timeout on a block that may yet be discarded.
                    if tx.send(Ok(raw)).await.is_err() {
                        return client_gone(&request_id);
                    }
                    continue;
                };
                let ty = v.get("type").and_then(|t| t.as_str()).unwrap_or_default();
                let was_open = matches!(wire.open, Some((_, Kind::ToolUse)));
                wire.observe(&v);
                if ty == "message_start" {
                    // A second message through the same body. Whatever the
                    // previous one left open says nothing about this one —
                    // including whether a tool call completed: without the
                    // reset, a round-1 tool_use would let a round-2 partial
                    // through undowngraded and the client would run a
                    // truncated call.
                    withheld.clear();
                    abandoned = false;
                    delivered_tool_use = false;
                }
                if matches!(
                    ty,
                    "content_block_start" | "content_block_delta" | "content_block_stop"
                ) {
                    // Read the state *after* folding the event in, so the
                    // `content_block_start` that opens a tool block is withheld
                    // along with the deltas that follow it.
                    if matches!(wire.open, Some((_, Kind::ToolUse))) {
                        if abandoned {
                            // A later fragment of a block already given up on.
                            continue;
                        }
                        withheld.push(raw);
                        continue;
                    }
                    if was_open {
                        if abandoned {
                            // The block was given up on while it was open, so
                            // its start never reached the client. Its
                            // `content_block_stop` must not either: a stop for
                            // an index the client never opened is the one
                            // thing it cannot parse.
                            abandoned = false;
                            continue;
                        }
                        if ty == "content_block_stop" {
                            // Complete: release the block in one piece, then
                            // the stop that completed it.
                            for held in withheld.drain(..) {
                                if tx.send(Ok(held)).await.is_err() {
                                    return client_gone(&request_id);
                                }
                            }
                            delivered_tool_use = true;
                        } else {
                            // A new block started over the top of it. Whatever
                            // was buffered is a partial tool call.
                            withheld.clear();
                        }
                    }
                } else if was_open && matches!(ty, "message_delta" | "message_stop" | "error") {
                    // The message is ending, so the tool block will never
                    // complete and its buffer is dropped. The event itself must
                    // still go out: withholding a `message_stop` would leave the
                    // client hanging on exactly the truncated stream this exists
                    // to prevent.
                    //
                    // Only these three end a message. Everything else —
                    // `ping` above all, which Anthropic sends on a timer and so
                    // lands inside a tool block routinely — says nothing about
                    // the block and must leave the buffer alone.
                    withheld.clear();
                    abandoned = true;
                }
                // The gate. A `message_delta` promising a tool call the
                // client never got makes it throw the whole turn away, losing
                // the text it already received and the tokens that bought it.
                // Downgrading the claim keeps the turn valid and its content
                // intact; the model simply ends this turn without a call.
                let raw = if ty == "message_delta"
                    && !delivered_tool_use
                    && v.pointer("/delta/stop_reason").and_then(|r| r.as_str()) == Some("tool_use")
                {
                    tracing::warn!(
                        request_id = %request_id,
                        event = "stop_reason_downgraded",
                        "dropped an incomplete tool block; downgrading \
                         stop_reason to end_turn so the client keeps the turn"
                    );
                    // Downgrading alone leaves a turn that is well-formed,
                    // carries the text, and is missing only the call — which
                    // reads exactly like a model that decided not to make one.
                    // The marker is what tells the difference, and it goes in
                    // before the delta so it lands inside this message.
                    //
                    // A fresh index: the discarded block's own never reached
                    // the client, but a later block may have taken a higher
                    // one, and a stop for an index the client never opened is
                    // the one thing it cannot parse.
                    let index = wire.max_index + 1;
                    let marker = tool_truncation_marker(
                        wire.open_tool_name.as_deref(),
                        call_target(&wire.open_tool_args).as_deref(),
                    );
                    for frame in [
                        start_event(index),
                        delta_event(index, marker.trim_start()),
                        stop_event(index),
                    ] {
                        if tx.send(Ok(frame)).await.is_err() {
                            return client_gone(&request_id);
                        }
                    }
                    rewrite_stop_reason(&v, "end_turn")
                } else {
                    raw
                };
                if tx.send(Ok(raw)).await.is_err() {
                    return client_gone(&request_id);
                }
            }
        }

        // Anything still withheld belonged to a tool call the model never
        // finished describing. It is dropped on purpose. Count the calls,
        // not the frames: one call is a start plus its deltas, and the frame
        // count mislabeled the log line.
        let discarded = withheld
            .iter()
            .filter(|raw| {
                payload(raw).is_some_and(|v| {
                    v.get("type").and_then(|t| t.as_str()) == Some("content_block_start")
                        && v.get("content_block")
                            .and_then(|b| b.get("type"))
                            .and_then(|t| t.as_str())
                            == Some("tool_use")
                })
            })
            .count();
        let tail = wire.tail(close);
        if tail.is_empty() {
            let Some(e) = drop_err else {
                return;
            };
            if wire.saw_message_start {
                // The message already ended — `message_stop`, or an in-band
                // error the client has seen. A transport error trailing a
                // finished turn is noise, and forwarding it would break a
                // response that is actually complete.
                tracing::debug!(
                    request_id = %request_id,
                    error = %e,
                    cause = ?e,
                    "transport error after the message ended; not forwarded"
                );
                return;
            }
            // Nothing ever reached the client, so there is no message to close
            // and nothing to invent. An empty body would read as an empty
            // answer; the error at least says what happened, and it is what
            // this path handed down before.
            tracing::debug!(
                request_id = %request_id,
                error = %e,
                cause = ?e,
                "stream dropped before any message started; passing the error down"
            );
            let _ = tx.send(Err(e)).await;
            return;
        }
        tracing::warn!(
            request_id = %request_id,
            event = "stream_tail_synthesised",
            error = drop_err
                .as_ref()
                .map_or("body ended early".to_string(), |e| e.to_string()),
            // `Display` on these errors is terse ("error decoding response
            // body") — the source chain, which is the part that names the TLS
            // alert or the broken pipe, is `Debug`-only. Without this every
            // turn that actually reached the user truncated was the one turn
            // whose cause we could not read: 8 of 8 between 08-24 and 08-26.
            cause = ?drop_err,
            discarded_tool_blocks = discarded,
            output_tokens = wire.output_tokens,
            close = ?close,
            "upstream stream died mid-message; closing the turn so the session \
             survives — marked truncated (Tail) or as an in-band error (Error)"
        );
        for b in tail {
            if tx.send(Ok(b)).await.is_err() {
                return client_gone(&request_id);
            }
        }
    });

    futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Run `chunks` through the finisher and return what the client saw.
    ///
    /// The source ends without erroring, which the finisher treats exactly as
    /// a transport drop — both leave the message unfinished, and only the log
    /// line differs. That keeps the tests free of a hand-built `reqwest::Error`,
    /// which has no public constructor.
    fn drive(chunks: &[&str]) -> String {
        drive_with(chunks, DropClose::Tail)
    }

    fn drive_with(chunks: &[&str], close: DropClose) -> String {
        let owned: Vec<reqwest::Result<Bytes>> = chunks
            .iter()
            .map(|c| Ok(Bytes::from(c.to_string())))
            .collect();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let out = finish_on_drop_with(futures_util::stream::iter(owned), "test".into(), close);
            futures_util::pin_mut!(out);
            let mut s = String::new();
            while let Some(item) = out.next().await {
                s.push_str(std::str::from_utf8(&item.unwrap()).unwrap());
            }
            s
        })
    }

    const START: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"output_tokens\":0}}}\n\n";
    const TEXT_START: &str = "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n";
    const TEXT_DELTA: &str = "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n";
    const TOOL_START: &str = "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"Bash\"}}\n\n";
    const TOOL_DELTA: &str = "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"command\\\":\\\"rm -rf /ho\"}}\n\n";
    const TOOL_STOP: &str =
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":1}\n\n";

    #[test]
    fn complete_stream_passes_through_untouched() {
        const CLOSE: &str = "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":7}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
        let chunks = [START, TEXT_START, TEXT_DELTA, CLOSE];
        assert_eq!(drive(&chunks), chunks.concat());
    }

    /// A stream may open with a UTF-8 BOM. A `message_start` behind it must
    /// still be read, and the client still gets the BOM.
    #[test]
    fn bom_led_stream_is_read_and_forwarded_as_sent() {
        let start = "\u{FEFF}data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"output_tokens\":0}}}\n\n";
        let chunks = [start, TEXT_START, TEXT_DELTA];
        let out = drive(&chunks);
        assert!(out.starts_with(&chunks.concat()), "{out}");
        assert!(out.contains("[truncated"), "message_start unread: {out}");
    }

    #[test]
    fn drop_inside_text_closes_the_block_and_marks_it() {
        let out = drive(&[START, TEXT_START, TEXT_DELTA]);
        assert!(out.contains("[truncated"), "marker missing: {out}");
        assert!(out.contains("\"content_block_stop\",\"index\":0"));
        assert!(out.contains("\"stop_reason\":\"end_turn\""));
        assert!(out.ends_with("event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"));
    }

    #[test]
    fn partial_tool_block_never_reaches_the_client() {
        let out = drive(&[START, TEXT_START, TEXT_DELTA, TOOL_START, TOOL_DELTA]);
        assert!(!out.contains("rm -rf"), "partial tool input leaked: {out}");
        assert!(!out.contains("tool_use"), "tool block leaked: {out}");
        // The text before it survives, and the turn still ends properly.
        assert!(out.contains("hi"));
        assert!(out.ends_with("event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"));
    }

    #[test]
    fn completed_tool_block_is_released_whole() {
        let out = drive(&[
            START, TEXT_START, TEXT_DELTA, TOOL_START, TOOL_DELTA, TOOL_STOP,
        ]);
        assert!(
            out.contains("rm -rf"),
            "completed tool input withheld: {out}"
        );
        assert!(out.contains("\"tool_use\""));
        assert!(out.contains("\"content_block_stop\",\"index\":1"));
    }

    const PING: &str = "event: ping\ndata: {\"type\":\"ping\"}\n\n";

    /// Anthropic sends `ping` on a timer, so it lands inside a tool block on
    /// ordinary traffic. Treating it as the end of the message threw the
    /// block's opening away and let the rest through without it, which the
    /// client rejects with "Content block not found".
    #[test]
    fn a_ping_inside_a_tool_block_leaves_the_block_whole() {
        let out = drive(&[
            START, TOOL_START, TOOL_DELTA, PING, TOOL_STOP, MSG_DELTA, MSG_STOP,
        ]);
        let start_at = out.find("\"content_block_start\",\"index\":1");
        let delta_at = out.find("\"content_block_delta\",\"index\":1");
        let stop_at = out.find("\"content_block_stop\",\"index\":1");
        assert!(
            start_at.is_some() && start_at < delta_at && delta_at < stop_at,
            "tool block did not arrive in one piece, in order: {out}"
        );
        assert!(out.contains("rm -rf"), "tool input lost: {out}");
    }

    /// A block given up on mid-flight has no start on the wire, so its
    /// `content_block_stop` has nothing to close and must not be forwarded.
    #[test]
    fn an_abandoned_blocks_stop_is_not_forwarded_alone() {
        let out = drive(&[
            START, TOOL_START, TOOL_DELTA, MSG_DELTA, TOOL_STOP, MSG_STOP,
        ]);
        assert!(
            !out.contains("\"content_block_stop\",\"index\":1"),
            "orphan stop reached the client: {out}"
        );
        assert!(!out.contains("rm -rf"), "partial tool input leaked: {out}");
    }

    #[test]
    fn drop_before_any_block_still_yields_non_empty_content() {
        let out = drive(&[START]);
        assert!(out.contains("\"content_block_start\",\"index\":0"));
        assert!(out.contains("[truncated"));
        assert!(out.ends_with("event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"));
    }

    #[test]
    fn drop_before_message_start_synthesises_nothing() {
        assert_eq!(drive(&[]), "");
    }

    #[test]
    fn keepalives_are_forwarded() {
        let out = drive(&[START, ": ping\n\n", TEXT_START, TEXT_DELTA]);
        assert!(out.contains(": ping"), "keepalive dropped: {out}");
    }

    const ERROR_EV: &str = "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n";
    const MSG_STOP: &str = "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
    const CB_STOP0: &str =
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n";
    const MSG_DELTA: &str = "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":7}}\n\n";

    #[test]
    fn an_in_band_error_is_never_papered_over() {
        // Anthropic ends a failed generation with `event: error`, and the
        // in-band retry below acts on it. Dressing that up as a finished turn
        // would hide a real failure and strand the retry.
        let out = drive(&[START, TEXT_START, TEXT_DELTA, ERROR_EV]);
        assert!(
            out.contains("overloaded_error"),
            "the error must reach the client: {out}"
        );
        assert!(
            !out.contains("[truncated"),
            "no tail should be synthesised after an error: {out}"
        );
        assert!(!out.contains("message_stop"), "{out}");
    }

    #[test]
    fn a_message_level_event_is_never_swallowed_with_a_tool_block() {
        // The tool block never completes, so it is discarded — but the
        // `message_stop` that ended the turn still has to reach the client, or
        // the stream is truncated by the very code meant to prevent that.
        let out = drive(&[START, TOOL_START, TOOL_DELTA, MSG_STOP]);
        assert!(
            out.contains("message_stop"),
            "message_stop swallowed: {out}"
        );
        assert!(!out.contains("rm -rf"), "partial tool input leaked: {out}");
    }

    #[test]
    fn a_second_round_gets_its_own_ending() {
        // The CCR layer below can answer a retrieval and drive another round
        // through the same body. A `message_stop` from the first round must
        // not convince the finisher the second one already ended.
        let out = drive(&[
            START, TEXT_START, TEXT_DELTA, CB_STOP0, MSG_DELTA, MSG_STOP, START, TEXT_START,
            TEXT_DELTA,
        ]);
        assert_eq!(
            out.matches("event: message_stop").count(),
            2,
            "the second round was left unterminated: {out}"
        );
        assert!(out.contains("[truncated"), "{out}");
    }

    #[test]
    fn a_split_chunk_boundary_does_not_lose_an_event() {
        let joined = [START, TEXT_START, TEXT_DELTA].concat();
        let (a, b) = joined.split_at(joined.len() / 2);
        let out = drive(&[a, b]);
        assert!(out.contains("hi"), "event lost across the split: {out}");
        assert!(out.ends_with("event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"));
    }

    /// An incomplete tool block is dropped, so the `stop_reason` that promised
    /// it must not survive: a client told to expect a tool call it never got
    /// rejects the entire turn and the text already sent goes with it.
    #[test]
    fn stop_reason_downgraded_when_tool_block_dropped() {
        let out = drive(&[
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"output_tokens\":1}}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            // A tool block that never completes: withheld, then dropped.
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"x\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"a\"}}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        ]);
        assert!(
            !out.contains("\"stop_reason\":\"tool_use\""),
            "tool_use claim survived a dropped tool block:\n{out}"
        );
        assert!(
            out.contains("\"stop_reason\":\"end_turn\""),
            "no downgrade:\n{out}"
        );
        assert!(
            out.contains("hi"),
            "text the client already paid for was lost:\n{out}"
        );
        assert!(
            !out.contains("\"index\":1"),
            "partial tool block leaked:\n{out}"
        );
    }

    /// Two messages through one body: round 1 completes a tool (honest
    /// `tool_use`), round 2 drops a partial one. The round-1 completion must
    /// not license the round-2 fragment: without the `delivered_tool_use`
    /// reset on `message_start`, the partial call would reach the client
    /// runnable on truncated input.
    #[test]
    fn second_message_partial_tool_stays_downgraded() {
        let out = drive(&[
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"output_tokens\":1}}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"x\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{}\"}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"output_tokens\":2}}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t2\",\"name\":\"y\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"b\"}}\n\n",
            // The connection dies here, mid second tool.
        ]);
        assert_eq!(
            out.matches("\"stop_reason\":\"tool_use\"").count(),
            1,
            "round-2 partial must not keep tool_use (round 1 owns the one):\n{out}"
        );
        assert!(
            out.contains("\"stop_reason\":\"end_turn\""),
            "round 2 needs the downgrade:\n{out}"
        );
        assert!(
            !out.contains("{\\\"b"),
            "round-2 partial input leaked:\n{out}"
        );
    }

    /// A worker's `Edit` dropped mid-arguments: the marker says which file, so
    /// resuming does not start with forensics. A path cut off mid-string is not
    /// named, since half a path points at the wrong file.
    #[test]
    fn a_dropped_edit_names_its_file_only_when_the_path_arrived_whole() {
        let edit = |args: &str| {
            drive(&[
                START,
                "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"Edit\"}}\n\n",
                &format!(
                    "event: content_block_delta\ndata: {}\n\n",
                    serde_json::json!({"type":"content_block_delta","index":0,
                        "delta":{"type":"input_json_delta","partial_json":args}})
                ),
            ])
        };
        let whole = edit(r#"{"file_path":"/repo/src/lib.rs","old_string":"fn a("#);
        assert!(
            whole.contains("`Edit` tool call (file_path: /repo/src/lib.rs) was discarded"),
            "{whole}"
        );
        let cut = edit(r#"{"file_path":"/repo/src/li"#);
        assert!(cut.contains("`Edit` tool call was discarded"), "{cut}");
        assert!(!cut.contains("/repo/src/li"), "named half a path:\n{cut}");
    }

    /// The 2026-08-26 07:59:16 incident: a stream died with an `Agent` block
    /// open, and the turn came back well-formed, empty, and silent about it.
    #[test]
    fn a_dropped_tool_call_is_named_in_the_marker() {
        let out = drive(&[
            START,
            TEXT_START,
            TEXT_DELTA,
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"Agent\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"prompt\"}}\n\n",
            // The connection dies here.
        ]);
        assert!(
            out.contains("Agent"),
            "the discarded call must be named, or a lost subagent reads as a \
             silent one:\n{out}"
        );
        assert!(
            out.contains("did NOT run"),
            "the marker must say the call never happened:\n{out}"
        );
        assert!(out.contains("hi"), "text already paid for was lost:\n{out}");
        assert!(
            !out.contains("partial_json"),
            "a half-built tool call reached the client:\n{out}"
        );
    }

    /// A drop that took no tool call with it keeps the plain marker: there is
    /// nothing to re-issue, and saying otherwise would send the model chasing
    /// a call it never made.
    #[test]
    fn a_plain_text_drop_keeps_the_generic_marker() {
        let out = drive(&[START, TEXT_START, TEXT_DELTA]);
        assert!(
            out.contains("dropped mid-response]"),
            "generic marker missing:\n{out}"
        );
        assert!(
            !out.contains("did NOT run"),
            "invented a discarded tool call:\n{out}"
        );
    }

    /// The other route to the same silence: upstream finished the message and
    /// claimed `tool_use`, but the block was discarded on the way.
    #[test]
    fn a_downgraded_turn_says_the_call_was_discarded() {
        let out = drive(&[
            START,
            TEXT_START,
            TEXT_DELTA,
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"Agent\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"a\"}}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        ]);
        assert!(
            out.contains("Agent") && out.contains("did NOT run"),
            "a downgraded turn must still say what it lost:\n{out}"
        );
        assert!(
            out.contains("\"stop_reason\":\"end_turn\""),
            "the downgrade itself must survive:\n{out}"
        );
        assert!(
            !out.contains("\"index\":1,\"content_block\""),
            "partial tool block leaked:\n{out}"
        );
    }

    /// A tool call that completes must keep its `stop_reason` untouched.
    #[test]
    fn stop_reason_preserved_when_tool_block_completes() {
        let out = drive(&[
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"output_tokens\":1}}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"x\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{}\"}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        ]);
        assert!(
            out.contains("\"stop_reason\":\"tool_use\""),
            "downgraded a good turn:\n{out}"
        );
        assert!(out.contains("\"tool_use\""), "tool block missing:\n{out}");
    }

    /// A headless client reads a synthesised `end_turn` as success: measured
    /// 2026-10-05, `claude -p` returned `is_error: false` with the marker as its
    /// whole answer. Asked for it, the drop ends as an in-band `error` instead,
    /// which `claude -p` answers by re-sending the turn unstreamed.
    #[test]
    fn error_mode_ends_a_drop_with_an_in_band_error() {
        let out = drive_with(&[START, TEXT_START, TEXT_DELTA], DropClose::Error);
        assert!(out.contains("hi"), "text already sent was lost: {out}");
        assert!(
            out.ends_with("\n\n") && out.rfind("event: error") > out.rfind("hi"),
            "the drop must end in an error event: {out}"
        );
        assert!(out.contains("\"type\":\"api_error\""), "{out}");
        assert!(
            !out.contains("[truncated"),
            "no marker in error mode: {out}"
        );
        assert!(
            !out.contains("message_stop"),
            "turn must not read as finished: {out}"
        );
        assert!(!out.contains("end_turn"), "{out}");
    }

    #[test]
    fn error_mode_still_withholds_a_partial_tool_block() {
        let out = drive_with(
            &[START, TEXT_START, TEXT_DELTA, TOOL_START, TOOL_DELTA],
            DropClose::Error,
        );
        assert!(!out.contains("rm -rf"), "partial tool input leaked: {out}");
        assert!(!out.contains("tool_use"), "tool block leaked: {out}");
        assert!(out.contains("event: error"), "{out}");
    }

    #[test]
    fn error_mode_leaves_a_complete_stream_and_an_early_drop_alone() {
        let complete = [START, TEXT_START, TEXT_DELTA, CB_STOP0, MSG_DELTA, MSG_STOP];
        assert_eq!(drive_with(&complete, DropClose::Error), complete.concat());
        assert_eq!(drive_with(&[], DropClose::Error), "");
        // A provider error already on the wire is not doubled.
        let out = drive_with(&[START, TEXT_START, TEXT_DELTA, ERROR_EV], DropClose::Error);
        assert_eq!(out.matches("event: error").count(), 1, "{out}");
    }

    #[test]
    fn drop_close_is_read_from_the_request_header() {
        let mut h = axum::http::HeaderMap::new();
        assert_eq!(DropClose::from_headers(&h), DropClose::Error);
        h.insert(DROP_CLOSE_HEADER, "Error".parse().unwrap());
        assert_eq!(DropClose::from_headers(&h), DropClose::Error);
        h.insert(DROP_CLOSE_HEADER, "tail".parse().unwrap());
        assert_eq!(DropClose::from_headers(&h), DropClose::Tail);
        h.insert(DROP_CLOSE_HEADER, "bogus".parse().unwrap());
        assert_eq!(DropClose::from_headers(&h), DropClose::Error);
    }
}
