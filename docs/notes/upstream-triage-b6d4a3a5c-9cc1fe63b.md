# Upstream triage: `b6d4a3a5c` → `9cc1fe63b` (28 commits)

Fetched 2026-12-20 from `upstream/main`. Classes as in
[`upstream-triage-6f1cd68a7-b6d4a3a5c.md`](upstream-triage-6f1cd68a7-b6d4a3a5c.md):
PORT, ALREADY-THERE, N/A. Python paths map to `upstream-python/headroom/`.

Totals: **8 Rust-touching (7 applied/ported, 1 deferred); 20 Python-only
(2 PORT landed, 9 N/A, 9 deferred)**.

Ports verified in a worktree off `main`:
`cargo test -p headroom-core --lib` 2568 passed, `cargo test -p
headroom-proxy --lib` 3041 passed, `make test-parity` all comparators
matched (0 diffed), `cargo clippy -p headroom-core -p headroom-proxy -p
headroom-parity --all-targets -- -D warnings` clean.

## Rust from upstream

Applied or ported:

- **`ca8455036` (#5247) diff compressor: lockfiles, file priority, modes.**
  Ported onto our refactored `DiffCompressor`: lockfile/generated diffs
  (>20 changed lines) collapse to one placeholder hunk before `max_files`;
  `file_priority_tier` ranks source over tests/fixtures/docs/lockfiles;
  dropped files are listed in `[N files omitted by max_files: ...]`; the
  surviving files keep their original order and each dropped file's
  `git format-patch` envelope is handed to the next survivor; new/deleted
  file modes and the full `Binary files ...` line are emitted verbatim
  instead of the hardcoded `100644` / `Binary files differ`. `changes_dropped`
  was added to `DiffCompressionResult`, and a cut now always mints a CCR key
  even under the savings threshold. The `live_zone` half was ported as
  `advertised_key` on `DispatchResult::Compressed`, carried through the
  dispatch memo (`CompressionCache`), and persisted next to the
  `<<ccr:HASH>>` key so the diff's own `Retrieve full diff: hash=` marker
  resolves through the same store. Upstream's new `live_zone_ccr.rs` test
  file was not taken (our tests live in `live_zone/tests.rs`), but an
  equivalent test (`compressor_advertised_ccr_key_is_persisted_alongside_the_marker`)
  asserts both the advertised key and the `<<ccr>>` key resolve to the
  original; the diff-compressor regression tests were taken and pass.
- **`102224113` (#5023) inbound auth: rebound hosts.** Ported into our
  `proxy_auth.rs` (upstream's `inbound_auth.rs`; ours predates the bind-policy
  split). A loopback peer is local only under a loopback `Host` (a hostless
  request counts as local) and only when the client resolved through trusted
  gateways is loopback too, keeping the older guarantee that a remote caller
  behind a trusted loopback gateway cannot borrow its exemption with
  `Host: localhost`. A loopback peer under any other `Host` needs
  `HEADROOM_PROXY_TOKEN` (401) or is refused (403) when none is configured.
  Non-local callers get `NonLocalCaller`, `X-Headroom-Front-Remote: 1`, and,
  when they presented the token, a `RelayProof` (SHA-256 of a fixed context
  and the token). Client-sent proof/remote headers are always dropped.
  `--python-upstream` / `HEADROOM_PROXY_PYTHON_UPSTREAM` decides whether the
  proof is sent (only to a loopback/localhost/container-alias upstream) and
  whether the relayed `Host` becomes `headroom-remote.invalid`. The forward
  path (`proxy.rs`, `presend` Host restore), the WebSocket path, and the
  buffered chat/Responses handlers (extensions carried into the rebuilt
  request) are wired, and the proof travels on a separate no-proxy
  `relay_client`. Not taken: the startup warning (nice-to-have, no behavior)
  and upstream's integration test files (their harness paths differ; unit
  tests for the host/alias/proof rules were ported).
- **`c65e73ecf` (#5097) code compressor.** Our fork already had the syntax
  breaker and the input-valid gate; the remaining delta was the flag: a
  fragment that was invalid before compression now returns unchanged with
  `syntax_valid: false` instead of being reported valid. Ported.
- **`dc51f3e40` (#5098) code compressor: no-growth guard.** Added: a rewrite
  ships only when strictly shorter, and `cat -n`-style line-numbered Python
  is declined as invalid input. `expected_parity_output` was added for the
  parity comparator, with an `expected_output` hook on the comparator trait.
  Two regression tests ported to `code_compressor/tests/fork.rs`.
- **`dfe976f94` (#5246) log compressor.** Applied (three conflicts resolved by
  hand: kept the upstream inline-CR spare-quota loop and our extracted
  `select_stack_traces`; kept our `unclassified` tuple and `mod tests;`).
  All 51 log-compressor tests pass. Upstream's new inline tests were not
  merged into our separate `tests.rs`.
- **`9c13d1326` (#5248) TextCrusher fences/abbreviations.** Applied cleanly;
  `pulldown-cmark` added as a dev-dependency for the CommonMark oracle test.
- **`b0b0ad47d` (#5344) no cut without a retrievable marker.** The parity
  comparator's diff-ratio default stays 0.8: upstream moved it to 1.0 with
  newer fixtures, and the mirrored fixture set still records the 0.8 gate
  (checked: 1.0 diffs `diff_compressor/5d950a94b8c22480.json`). Follow when
  the mirror advances. The
  Rust live zone already stores every marked original after the token gate
  and, since `ca8455036`, the diff compressor mints a key for every cut; an
  unmarked cut remains possible only when no CCR store is wired, which on
  our side is the operator's no-marker mode (or tests).

Deferred:

- **`a58a6f6dc` (#5115) Kompress ONNX session options.** `ml`-feature only
  (`kompress.rs`), and our file already has its own thread env handling and
  is heavily diverged. The upstream change adds `PreferCPU`, arena/spinning
  knobs and Python's env parsing. Cannot be compiled or verified here
  without an ONNX Runtime; left in
  [`ideas/`](../ideas/) territory rather than half-merged into a file the
  default build never compiles.

## Python-only commits

Ported:

- **`fa30fa956` (#5340) `$defs` names are not annotations.**
  `crates/headroom-proxy/src/tool_schema_compaction.rs`: `$id` is no longer
  dropped (a `$ref` can point at it); `$defs`, `definitions`,
  `patternProperties` and `dependentSchemas` children are treated as names,
  not annotation keys; `const`/`default`/`enum` values are copied unchanged.
  Regression test added.

Ported:

- **`91dc25149` (#5347) explain the CCR marker.**
  `crates/headroom-core/src/ccr/tool_injection.rs` now says a marker means
  content was removed and is not shown, to retrieve before answering rather
  than guess, and that retrieval returns already-produced output (no re-run,
  no file read) and is cheap. The Rust tool also exposes a keyword query.

N/A (no Rust counterpart or Python-only surface):

- Gateway: `69cb835f0` (no in-request Kompress on `/v1/compress`),
  `72cce198d` (output-steering block on chat re-drives). Rust has no
  `/v1/compress` gateway.
- Learn: `a24b62cb1` (repo map), `4eafbd0ac` (rule writer). `headroom/learn`
  has no Rust module.
- Telemetry beacon: `5f793237c` (images), `3d871e2ff` (sub-agents).
- Extensions: `a9c6619c7` (observe Responses WS turns). Rust has no proxy
  extension API.
- npm/plugin: `11ec323da` (opencode vite advisory).
- Lite mode: `9cc1fe63b` (deterministic rule-based tool-output compression
  when Kompress is off). New Python CLI/rule engine; Rust's deterministic
  compressors already cover the routing path it plugs into.

Deferred (real Rust gap, not done in this sweep):

- **`824efbcb9` (#5219) `OPENAI_API_KEY` fallback on OpenAI HTTP paths.**
  Rust only falls back on the Codex WebSocket handshake. The HTTP port needs
  upstream's `upstream_trust` module (absent here) to keep the process key
  from following a request-controlled base URL, so it is not a one-line add.
- **`2fb5cbae7` (#5323) bound session prefix trackers by bytes and sessions.**
  Our `SessionReplayStore` is already an LRU capped at 1000 sessions
  (`REPLAY_STORE_CAPACITY`), but per-tracker bytes are unaccounted. Adding the
  byte budget means size accounting on every tracker mutation.
- **`738c3b3d6` (#5324) bound the in-memory CCR store and pending turns by
  bytes.** Our `InMemoryCcrStore` is bounded by entry count (1000) and TTL,
  not bytes; the "refuse a write that would evict an entry this pass points
  at" rule needs pass-scoped protection in the store.
- **`a9cd2f65b` (#5321) serve retrieval from request history on a store
  miss.** Real feature; needs the history index over inbound messages and
  both hash families (sha256 and md5 prefixes).
- **`87f4ce378` (#5319) `HEADROOM_STATE=full|no_content|none`.** Rust has
  `--stateless` / `HEADROOM_STATELESS`, not the leveled state model; the
  strict levels touch every disk/memory writer.
- **`c1872720f` (#5342) recompute the frozen prefix instead of storing it.**
  Large rewrite of the Python prefix tracker; Rust's replay store is a
  different structure and already persists only what it forwards.
- **`8d60d5a3c` (#5305) CCR saved output as local files.** New Python
  feature (`ccr_files.py`) with no Rust file backend.
- **`af6d75592` (#5326) `HEADROOM_PRESET`.** No Rust presets.
- **`2b31d689a` (#5311) operator-configured local tokenizer files.**
  `HEADROOM_MODEL_LIMITS` / `models.json` tokenizer map is not read by Rust.
