//! Byte-level Server-Sent Events (SSE) framing.
//!
//! # Why byte-level
//!
//! The Python proxy decoded each TCP chunk to UTF-8 with
//! `errors="ignore"`, which silently lost bytes whenever a multi-byte
//! codepoint (any emoji, any non-ASCII character) straddled a chunk
//! boundary. Production telemetry logged 1946 parse failures over 9
//! days from this single quirk — see
//! `~/Desktop/HEADROOM_PROXY_LOG_FINDINGS_2026_05_03.md` (P1-15).
//!
//! The Rust framer accumulates raw bytes into a `BytesMut` buffer and
//! finds event terminators (`\n\n`) in **bytes**. UTF-8 is decoded
//! exactly once, per complete event, so split-codepoint chunks rejoin
//! correctly. Per project invariants we never call `from_utf8_lossy`
//! on partial buffers — the buffer holds bytes until a full event is
//! framed, then a single `String::from_utf8` decodes the whole thing.
//!
//! # Wire format
//!
//! Per WHATWG SSE spec + provider extensions:
//! - Lines end with `\n` (CR is tolerated and stripped, but providers
//!   in practice send LF only).
//! - An event terminates on a blank line (i.e. consecutive `\n\n`).
//! - Lines starting with `:` are comments. Anthropic and OpenAI use
//!   `: ping` keepalives; we drop them silently (they convey no data).
//! - The literal `data: [DONE]` is a stream-end sentinel used by
//!   OpenAI Chat/Responses (Anthropic uses `event: message_stop`
//!   instead). Some providers append a trailing `\n\n` after `[DONE]`;
//!   we tolerate any number of trailing bytes.
//! - Multiple `data:` lines in one event concatenate with `\n` per
//!   the WHATWG spec. (Anthropic does not currently use this; OpenAI
//!   Responses occasionally does.)
//!
//! # Zero-copy where possible
//!
//! The framer is built on `bytes::Bytes` which is reference-counted;
//! `extract_event_payload` slices the underlying buffer rather than
//! copying. UTF-8 decoding is the one unavoidable allocation per
//! event (we need a `String`/`&str` for downstream parsing).

use bytes::{Bytes, BytesMut};

/// One framed SSE event ready for state-machine consumption.
///
/// `event_name` is the value of the `event:` field (e.g.
/// `message_start`, `content_block_delta`). It is `None` when the
/// event has no `event:` line — the OpenAI Chat Completions stream
/// does this for every chunk (only the `data:` field is present, and
/// the event type is encoded inside the JSON payload).
///
/// `data` is the concatenated value of all `data:` fields in the
/// event, joined by `\n` per the SSE spec. `data` is **not** UTF-8
/// validated here — the framer only guarantees that `data` is the
/// exact byte slice between the field prefix and the event
/// terminator. State-machine code that needs UTF-8 calls
/// `event.data_str()` which returns `Result<&str, Utf8Error>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    pub event_name: Option<String>,
    pub data: Bytes,
}

impl SseEvent {
    /// UTF-8 decode the data payload. Returns `Err` on invalid UTF-8;
    /// the framer never panics, so malformed bytes surface here as a
    /// recoverable error the state machine can log and skip.
    pub fn data_str(&self) -> Result<&str, std::str::Utf8Error> {
        std::str::from_utf8(&self.data)
    }

    /// True iff the data field is the literal `[DONE]` sentinel used
    /// by OpenAI Chat Completions and OpenAI Responses to mark end of
    /// stream. Anthropic does not use this — it terminates with an
    /// `event: message_stop`.
    pub fn is_done_sentinel(&self) -> bool {
        // Compare bytes directly so we never touch UTF-8 validation
        // on the hot path. `[DONE]` is pure ASCII, so any byte-equal
        // match is a genuine sentinel.
        self.data.as_ref() == b"[DONE]"
    }
}

/// Stateful byte-level SSE framer.
///
/// Feed `Bytes` chunks via [`SseFramer::push`]; pull complete framed
/// events via [`SseFramer::next_event`]. The framer never blocks and
/// never allocates on the input chunks (it appends to an internal
/// `BytesMut` and then slices that). On `take_remaining`, callers can
/// recover unparsed trailing bytes (used by tests; production code
/// just drops the framer at end-of-stream).
#[derive(Debug, Default)]
pub struct SseFramer {
    /// Accumulator for inbound bytes that have not yet been framed
    /// into a complete event. Always holds at most one in-flight
    /// event's worth of data plus any partial trailing bytes.
    buf: BytesMut,
    /// Hard ceiling on `buf`, or `None` for unbounded. Only telemetry
    /// tees (which can be fed a non-SSE body for the life of a stream)
    /// set this, via [`SseFramer::new_capped`]. Client-path framers
    /// stay unbounded: dropping bytes there would corrupt the stream
    /// the client sees.
    max_buffered_bytes: Option<usize>,
    /// Once we see `[DONE]` we still tolerate further events (some
    /// providers append a final empty `\n\n`), but the state machine
    /// can use this to gate "no more useful events expected".
    done_seen: bool,
    /// Set once the first block has left the buffer, by either drain
    /// method. Until then a leading UTF-8 BOM may sit at the head of
    /// `buf`; [`SseFramer::next_event`] skips it, as an SSE parser must
    /// (otherwise it hides the first `data:` field). Raw blocks keep it.
    past_first_block: bool,
}

impl SseFramer {
    pub fn new() -> Self {
        Self::default()
    }

    /// A framer that drops its buffer (and the triggering chunk) once
    /// more than [`SseFramer::MAX_BUFFERED_BYTES`] accumulate without
    /// an event terminator. Only for telemetry tees off the byte path:
    /// usage observers, savings-ledger state machines. Parsing resumes
    /// mid-stream at an arbitrary offset, so at most one truncated
    /// event per overflow — a wrong usage number for one stream, never
    /// client-visible corruption. Never use on the client path.
    pub fn new_capped() -> Self {
        Self {
            max_buffered_bytes: Some(Self::MAX_BUFFERED_BYTES),
            ..Self::default()
        }
    }

    /// Accumulator ceiling for capped framers. A real SSE event is a
    /// few KB; 4 MiB is orders of magnitude past any legitimate frame.
    /// A stream that never emits a blank-line terminator (a non-SSE
    /// body routed here, or a hostile upstream) trips this instead of
    /// growing the buffer for the life of the stream.
    pub const MAX_BUFFERED_BYTES: usize = 4 * 1024 * 1024;

    /// True after the framer has yielded an event whose `data` is the
    /// `[DONE]` sentinel. Once this is set, additional bytes pushed
    /// in are still framed (so trailing whitespace doesn't error),
    /// but state-machine code may stop attending to events.
    pub fn done_seen(&self) -> bool {
        self.done_seen
    }

    /// Append a chunk of inbound bytes to the framer's buffer.
    ///
    /// `chunk` may straddle event boundaries, line boundaries, or
    /// multi-byte UTF-8 codepoints. The framer makes no assumptions
    /// beyond "these bytes appear, in order, after the bytes we've
    /// already seen on this stream". Zero-length chunks are a no-op.
    pub fn push(&mut self, chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }
        // Capped framers (telemetry tees only — see `new_capped`)
        // drop the buffer and the triggering chunk on overflow, so
        // parsing resumes mid-stream at an arbitrary byte offset.
        // Usually that garbage forms a prefix-less line the parser
        // ignores; it CAN also resume on a syntactically valid
        // `data:` line and yield one truncated event. The worst case
        // is a wrong usage number for one stream, bounded further by
        // the ledger's own per-event token ceiling. Client bytes are
        // never touched because capped framers are never on the
        // client path.
        if let Some(max) = self.max_buffered_bytes
            && self.buf.len() + chunk.len() > max
        {
            tracing::warn!(
                event = "sse_framer_buffer_overflow",
                buffered = self.buf.len(),
                "no event terminator within 4 MiB; discarding buffered \
                     bytes (telemetry-only consumer — client stream unaffected)"
            );
            self.buf.clear();
            self.past_first_block = true;
            return;
        }
        self.buf.extend_from_slice(chunk);
    }

    /// Drain the next complete event from the buffer, if one is
    /// available. Returns `None` if the buffer doesn't yet contain a
    /// blank-line terminator (`\n\n`). Returns `Some(Ok(event))` for
    /// each complete event. Returns `Some(Err(...))` only on
    /// genuinely malformed event content (e.g. `data:` line with
    /// invalid UTF-8 in `event:` name — `event:` must be ASCII per
    /// spec). Comments (`: ping`) and empty events are silently
    /// skipped: the framer keeps consuming bytes until either a real
    /// event surfaces or the buffer is exhausted.
    pub fn next_event(&mut self) -> Option<Result<SseEvent, FramingError>> {
        loop {
            let term_len: usize;
            let block_end = match find_double_newline(&self.buf) {
                Some((end, len)) => {
                    term_len = len;
                    end
                }
                None => return None,
            };
            // The block is bytes [0, block_end); skip past the
            // terminator (1 or 2 bytes — see find_double_newline).
            // BytesMut::split_to is O(1): it advances the head
            // pointer without copying, so we keep zero-copy framing.
            let mut block = self.buf.split_to(block_end).freeze();
            let _term = self.buf.split_to(term_len);
            if !std::mem::replace(&mut self.past_first_block, true) && block.starts_with(UTF8_BOM) {
                block = block.slice(UTF8_BOM.len()..);
            }

            match parse_event_block(block) {
                Ok(Some(event)) => {
                    if event.is_done_sentinel() {
                        self.done_seen = true;
                    }
                    return Some(Ok(event));
                }
                // No data lines (comment-only / empty event /
                // pure ping). Skip and try the next block.
                Ok(None) => continue,
                Err(e) => return Some(Err(e)),
            }
        }
    }

    /// Number of bytes currently buffered (un-framed). Useful for
    /// tests asserting that no bytes were lost across chunk boundaries.
    pub fn buffered_len(&self) -> usize {
        self.buf.len()
    }

    /// Drain any remaining un-framed bytes. Used by tests to assert
    /// "no bytes left over"; production code drops the framer.
    pub fn take_remaining(&mut self) -> Bytes {
        std::mem::take(&mut self.buf).freeze()
    }

    /// Drain the next complete event as raw bytes, terminator included.
    ///
    /// [`SseFramer::next_event`] parses, and in doing so it drops anything
    /// with no `data:` line — comments, blank events, `: ping` keepalives.
    /// That is right for a state machine reading for telemetry and wrong for
    /// anything forwarding bytes on to a client, which owes the client its
    /// keepalives and the provider's exact spelling of every event. This
    /// returns the block untouched and leaves parsing to the caller.
    pub fn next_raw_block(&mut self) -> Option<Bytes> {
        let (block_end, term_len) = find_double_newline(&self.buf)?;
        self.past_first_block = true;
        // `split_to` is O(1) on BytesMut; freezing hands out a refcounted
        // view rather than copying the event.
        Some(self.buf.split_to(block_end + term_len).freeze())
    }

    /// [`SseFramer::next_raw_block`] plus the view a parser should read:
    /// `(raw, parse)`, where `parse` is `raw` without a UTF-8 BOM that opens
    /// the stream. Forward `raw`, parse `parse`; a BOM left in front of the
    /// first field name hides that event from the parser.
    pub fn next_raw_block_with_parse(&mut self) -> Option<(Bytes, Bytes)> {
        let first = !self.past_first_block;
        let raw = self.next_raw_block()?;
        let parse = if first && raw.starts_with(UTF8_BOM) {
            raw.slice(UTF8_BOM.len()..)
        } else {
            raw.clone()
        };
        Some((raw, parse))
    }
}

/// Errors the framer surfaces. Per project rules we do **not**
/// silently swallow these — callers must `tracing::warn!` and either
/// drop the event or close the stream. The framer itself never
/// panics; the property test in `tests/sse_framing.rs` enforces this.
#[derive(Debug, thiserror::Error)]
pub enum FramingError {
    /// `event:` field present but not valid UTF-8. The SSE spec
    /// requires the field name and value to be ASCII; binary in
    /// `event:` is a wire-format violation, not data we can recover
    /// from. Real providers never emit this.
    #[error("event field is not valid UTF-8: {0}")]
    EventNameNotUtf8(std::str::Utf8Error),
}

/// The UTF-8 byte-order mark a stream may open with.
pub(crate) const UTF8_BOM: &[u8] = b"\xEF\xBB\xBF";

/// Find the byte offset of the first `\n\n`, `\r\n\r\n`, or `\r\r` terminator
/// in `buf` (WHATWG SSE spec, upstream `11c08ca16`). Returns `(offset, terminator_len)`.
fn find_double_newline(buf: &[u8]) -> Option<(usize, usize)> {
    // Fast scan across `\n` and `\r` via `memchr2`.
    for pos in memchr::memchr2_iter(b'\n', b'\r', buf) {
        if pos == 0 {
            continue;
        }
        if buf[pos] == b'\n' {
            if buf[pos - 1] == b'\n' {
                return Some((pos - 1, 2));
            }
            // \r\n\r\n ending at pos.
            if pos >= 3 && buf[pos - 3] == b'\r' && buf[pos - 2] == b'\n' && buf[pos - 1] == b'\r' {
                return Some((pos - 3, 4));
            }
        } else if buf[pos - 1] == b'\r' {
            // Standalone CR-only event terminator `\r\r` (not the leading `\r`
            // of a `\r\n` pair inside `\r\r\n`? Even `\r\r\n` starts a blank
            // line at `\r\r`, matching WHATWG SSE).
            return Some((pos - 1, 2));
        }
    }
    None
}

/// Parse a single SSE event block (the bytes between two `\n\n`
/// terminators). Returns `Ok(None)` when the block contained no
/// `data:` lines (comment-only, empty, or pure ping).
fn parse_event_block(block: Bytes) -> Result<Option<SseEvent>, FramingError> {
    let mut event_name: Option<String> = None;
    // Fast path: 99% of provider events carry exactly one `data:` line.
    // Keep it as a single `Option<Bytes>` and spill to a `Vec` only on
    // the second line, saving one `Vec` alloc (24B) per event.
    let mut data_first: Option<Bytes> = None;
    let mut data_rest: Vec<Bytes> = Vec::new();

    let mut start = 0usize;
    while start < block.len() {
        // Find end of line (LF, CRLF, or standalone CR per WHATWG SSE).
        let line_end = memchr::memchr2(b'\n', b'\r', &block[start..])
            .map(|p| start + p)
            .unwrap_or(block.len());
        let line = &block[start..line_end];
        start = if line_end < block.len()
            && block[line_end] == b'\r'
            && line_end + 1 < block.len()
            && block[line_end + 1] == b'\n'
        {
            line_end + 2
        } else {
            line_end.saturating_add(1)
        };

        if line.is_empty() {
            continue;
        }
        if line[0] == b':' {
            // Comment line. Includes `: ping` keepalives and any
            // provider-specific debug comments. Drop silently.
            continue;
        }

        // Split field:value on the FIRST colon via memchr. Per SSE spec, a
        // single space following the colon is stripped from the value.
        // Byte-compare avoids the per-event `name.to_string()` alloc;
        // only `event:` (rare vs `data:`) allocates.
        let (field, value_with_space) = match memchr::memchr(b':', line) {
            Some(p) => (&line[..p], &line[p + 1..]),
            // No colon → entire line is the field name with empty value.
            None => (line, &line[line.len()..]),
        };
        let value = if value_with_space.first() == Some(&b' ') {
            &value_with_space[1..]
        } else {
            value_with_space
        };

        match field {
            b"event" => {
                let name = std::str::from_utf8(value).map_err(FramingError::EventNameNotUtf8)?;
                event_name = Some(name.to_string());
            }
            b"data" => {
                // We slice `block` (a `Bytes`) so the resulting
                // payload shares the underlying allocation. No copy.
                let abs_start = value.as_ptr() as usize - block.as_ptr() as usize;
                let abs_end = abs_start + value.len();
                let slice = block.slice(abs_start..abs_end);
                if let Some(first) = data_first.take() {
                    // Second line: spill both into the multi-line vec.
                    data_rest.reserve(2);
                    data_rest.push(first);
                    data_rest.push(slice);
                } else if !data_rest.is_empty() {
                    // Third+ lines: already spilled, append directly.
                    data_rest.push(slice);
                } else {
                    data_first = Some(slice);
                }
            }
            // `id:` and `retry:` are valid SSE fields but neither
            // Anthropic nor OpenAI uses them on streamed responses.
            // Track-and-ignore: future providers can be added.
            _ => continue,
        }
    }

    // Per WHATWG SSE: multiple data: lines are joined with '\n'.
    // The vast majority of provider events have exactly one data: line.
    let data = match (data_first, data_rest.is_empty()) {
        (None, true) => return Ok(None),
        (Some(single), true) => single,
        (first, _) => {
            let mut parts: Vec<Bytes> = Vec::with_capacity(data_rest.len() + 1);
            if let Some(f) = first {
                parts.push(f);
            }
            parts.extend(data_rest);
            let total: usize = parts.iter().map(|b| b.len()).sum::<usize>() + (parts.len() - 1);
            let mut out = BytesMut::with_capacity(total);
            for (i, part) in parts.iter().enumerate() {
                if i > 0 {
                    out.extend_from_slice(b"\n");
                }
                out.extend_from_slice(part);
            }
            out.freeze()
        }
    };

    Ok(Some(SseEvent { event_name, data }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_buffer_yields_nothing() {
        let mut f = SseFramer::new();
        assert!(f.next_event().is_none());
    }

    #[test]
    fn comment_skipped_no_event_yielded() {
        let mut f = SseFramer::new();
        f.push(b": ping\n\n");
        assert!(f.next_event().is_none());
    }

    #[test]
    fn data_line_only_yields_event_with_no_event_name() {
        let mut f = SseFramer::new();
        f.push(b"data: hello\n\n");
        let ev = f.next_event().unwrap().unwrap();
        assert_eq!(ev.event_name, None);
        assert_eq!(ev.data.as_ref(), b"hello");
    }

    #[test]
    fn event_name_and_data() {
        let mut f = SseFramer::new();
        f.push(b"event: message_start\ndata: {\"x\":1}\n\n");
        let ev = f.next_event().unwrap().unwrap();
        assert_eq!(ev.event_name.as_deref(), Some("message_start"));
        assert_eq!(ev.data.as_ref(), b"{\"x\":1}");
    }

    #[test]
    fn multiple_data_lines_joined_with_newline() {
        let mut f = SseFramer::new();
        f.push(b"data: a\ndata: b\n\n");
        let ev = f.next_event().unwrap().unwrap();
        assert_eq!(ev.data.as_ref(), b"a\nb");
    }

    #[test]
    fn done_sentinel_detected() {
        let mut f = SseFramer::new();
        f.push(b"data: [DONE]\n\n");
        let ev = f.next_event().unwrap().unwrap();
        assert!(ev.is_done_sentinel());
        assert!(f.done_seen());
    }

    #[test]
    fn unbounded_framer_keeps_oversize_buffer() {
        // Client path: a data line whose payload runs past 4 MiB
        // before its terminator arrives must still parse whole.
        let mut f = SseFramer::new();
        f.push(b"data: ");
        f.push(&vec![b'x'; SseFramer::MAX_BUFFERED_BYTES + 1]);
        f.push(b"\n\n");
        let ev = f.next_event().unwrap().unwrap();
        assert!(ev.data.len() > SseFramer::MAX_BUFFERED_BYTES);
    }

    #[test]
    fn capped_framer_drops_oversize_buffer() {
        // Telemetry tee: an unterminated flood is discarded, and the
        // framer recovers on the next well-formed event.
        let mut f = SseFramer::new_capped();
        f.push(&vec![b'x'; SseFramer::MAX_BUFFERED_BYTES + 1]);
        assert!(f.next_event().is_none());
        f.push(b"data: ok\n\n");
        let ev = f.next_event().unwrap().unwrap();
        assert_eq!(ev.data.as_ref(), b"ok");
    }

    #[test]
    fn leading_bom_is_skipped_when_parsing() {
        // The BOM arrives split across chunks; the first event must
        // still surface with its `event:` and `data:` fields.
        let mut f = SseFramer::new();
        f.push(b"\xEF\xBB");
        f.push(b"\xBFevent: message_start\ndata: {\"a\":1}\n\ndata: two\n\n");
        let ev = f.next_event().unwrap().unwrap();
        assert_eq!(ev.event_name.as_deref(), Some("message_start"));
        assert_eq!(ev.data.as_ref(), b"{\"a\":1}");
        assert_eq!(f.next_event().unwrap().unwrap().data.as_ref(), b"two");
    }

    #[test]
    fn bom_is_skipped_only_at_stream_start() {
        let mut f = SseFramer::new();
        f.push(b"data: one\n\n\xEF\xBB\xBFdata: two\n\n");
        assert_eq!(f.next_event().unwrap().unwrap().data.as_ref(), b"one");
        // Mid-stream, the BOM is just bytes in a field name: no event.
        assert!(f.next_event().is_none());
    }

    #[test]
    fn raw_blocks_keep_the_leading_bom() {
        let wire: &[u8] = b"\xEF\xBB\xBFdata: one\n\n";
        let mut f = SseFramer::new();
        f.push(wire);
        assert_eq!(f.next_raw_block().unwrap().as_ref(), wire);
    }

    #[test]
    fn raw_block_parse_view_drops_only_the_opening_bom() {
        let mut f = SseFramer::new();
        f.push(b"\xEF\xBB\xBFdata: one\n\n\xEF\xBB\xBFdata: two\n\n");
        let (raw, parse) = f.next_raw_block_with_parse().unwrap();
        assert_eq!(raw.as_ref(), b"\xEF\xBB\xBFdata: one\n\n");
        assert_eq!(parse.as_ref(), b"data: one\n\n");
        let (raw, parse) = f.next_raw_block_with_parse().unwrap();
        assert_eq!(raw, parse, "mid-stream bytes are not a BOM to skip");
    }

    #[test]
    fn cr_only_sse_framing_matches_whatwg_spec() {
        let mut f = SseFramer::new();
        f.push(b"event: message_start\rdata: {\"a\":1}\r\rdata: two\r\r");
        let ev1 = f.next_event().unwrap().unwrap();
        assert_eq!(ev1.event_name.as_deref(), Some("message_start"));
        assert_eq!(ev1.data.as_ref(), b"{\"a\":1}");
        let ev2 = f.next_event().unwrap().unwrap();
        assert_eq!(ev2.data.as_ref(), b"two");
        assert!(f.next_event().is_none());
    }
}
