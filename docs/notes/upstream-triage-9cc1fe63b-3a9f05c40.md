# Upstream triage: `9cc1fe63b` → `3a9f05c40` (4 commits)

Fetched 2026-12-22 from `upstream/main`. Classes as in
[`upstream-triage-b6d4a3a5c-9cc1fe63b.md`](upstream-triage-b6d4a3a5c-9cc1fe63b.md):
PORT, ALREADY-THERE, N/A. Python paths map to `upstream-python/headroom/`.

Totals: **all 4 commits are Python-only upstream; 4 Rust ports landed, the
rest N/A or deferred.**

Ports verified on `main`:
`cargo test -p headroom-core --lib` 2583 passed, `cargo test -p
headroom-proxy --lib` 3048 passed, parity-run all comparators matched
(0 diffed), `cargo clippy -p headroom-core -p headroom-proxy --all-targets
-- -D warnings` clean, `cargo fmt --check` clean.

Model-release check: nothing in this range (or on any upstream ref fetched
today) adds a Claude model. Our `pricing.rs` already lists the newest ones
(`claude-opus-4-8`, `claude-fable-5-2`, `claude-mythos-5-2`), so there is
nothing to bring over for a release.

## Rust from upstream

Ported:

- **`4372d7128` (#5250) psql pipe tables.** `parse_psql_table` +
  `psql_column_values` in `tabular_ingest.rs`, wired into `parse_tabular`
  when the detector's delimiter is `|`. Positively matches the psql envelope
  (separator on line 2 with the header's column count, padded cells, optional
  `(N rows)` footer whose count must agree), strips the display padding with
  the numeric right-align rule, and bails on continuation markers, a quote
  opened on the header line, or ambiguous padding. Seven upstream regression
  cases ported as tests (footer match and mismatch, continuations, quoted
  header, literal `C++`, last-column trailing spaces, CRLF). The
  constant-column hoisting half of the commit is N/A: Rust has the tabular
  parsers but no `TabularCompressor` SmartCrusher bridge to hoist into.
- **`774a2bd5c` (#5263) line-numbered code views.** `try_detect_code_view`
  in `content_detector.rs` (kept there, not `content_router.rs`: that file is
  at the 3000-line gate) and called from `detect_content_native` on a
  PLAIN_TEXT verdict only. Covers `12→`, `12<TAB>`, `12:`, `12-`, optionally
  behind `path:`; needs 80% of non-blank lines numbered (min 3); judges only
  text outside CommonMark fences, tries both readings of a first bare fence
  for mid-file views, and falls back to per-piece detection around fence
  markers. Only a SOURCE_CODE body changes the verdict. Seven tests:
  arrow/tab/colon code views are code; numbered Markdown (with examples),
  pytest output and logs stay prose; partial reads starting at a docstring
  fence and ending inside a log example stay code.
- **`3a9f05c40` (#5325) hook token accounting.** `run_request_hooks` now
  reports each hook's signed message and system deltas, measuring through
  `HookTokenCounters`; a successful post-hook count is the next hook's
  baseline, and a panic or failed count forces a fresh one. `TurnContext`
  gained `system` (Anthropic's top-level `system`, or on Responses
  `instructions` or a leading system/developer item; `Null` elsewhere), read
  and written back by `apply_request_hooks`, which counts through a
  request-scoped `MemoizingTokenizer` (the Rust form of `hook_token_counts`)
  and returns the deltas. `book_hook_token_delta` books a hook's net
  message+system fold into `tokens_saved` (attributed in
  `transforms_applied`) and takes growth off it, clamped at zero. Not taken:
  upstream's `system_forwarded` / `measured_messages` refinements, which
  exist because the Python Responses handler can overwrite or drop the system
  item independently; our write-back is the only writer, so system is always
  forwarded as the hooks left it.
- **`3a9f05c40` (#5325) savings state written compact.** `savings_tracker.rs`
  now serialises the persisted payload with `serde_json::to_string` instead
  of `to_string_pretty`: same payload as upstream's `json.dumps(...,
  separators=(",", ":"))`, and the file is machine state rewritten on every
  save. No test pinned the indentation.

N/A (no Rust counterpart):

- Gateway `compact_response` capability (`gateway_turn.py`, and the
  `_compress_response` helper in `handlers/openai.py`): Rust has no gateway
  extension surface.

Deferred (real Rust gap, not done in this sweep):

- **`33b1fbfd9` (#5314) remote Kompress batching.** `RemoteKompressBatch`
  (rendezvous per ratio/worker wave, shared busy-period accounting, batch
  endpoint config) is a large new layer over `kompress_remote.rs`; our remote
  client is the single-item contract. Take it as its own change.
- **`3a9f05c40` (#5325) Kompress fully-protected short-circuit.**
  `_fully_protected` needs `line_ids` and `_join_kept_words_by_line`
  bookkeeping that our `kompress.rs` does not have; adding it means carrying
  line ids through the chunk loop first.
