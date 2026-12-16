# Upstream triage: `403e2d4f` → `6f1cd68a7` (60 commits)

Fetched 2026-12-09. Classes match
[`upstream-triage-bb8d18a5-403e2d4f.md`](upstream-triage-bb8d18a5-403e2d4f.md).
Python paths map to `upstream-python/headroom/`.

Totals: 8 Rust (2 applied directly, 3 already present or heavily diverged, 2
dep/advisory bumps applied, 1 unwired Phase-1 feature deferred); 40 Python-only
(3 PORT-HIGH, 7 PORT-LOW, 4 ALREADY-THERE/IMMUNE, 26 N/A); 12 docs, CI, SDK,
evals, npm/uv deps.

## PORT-HIGH (all landed)

- `ff1851a95` `CORE_TOOLS` in `crates/headroom-proxy/src/tool_search_deferral.rs`
  omitted `"agent"`, so Claude Code's `Agent` subagent tool was deferred behind
  `tool_search` when `--defer-tools` ran. Added `"agent"` + regression test.
- `5f9896339` `cross_turn_dedup` folded old file-read tool results into
  `[Same as earlier …]` pointers even for verbatim/byte-exact read tools
  (`Read`, `cat`, `head`, `tail`, `sed`, `git show REV:PATH`, etc.). Added
  `collect_tool_call_meta` + `is_protected_read` guard in
  `crates/headroom-core/src/transforms/cross_turn_dedup.rs` + unit test; updated
  doc in `crates/headroom-core/src/tool_exclusion.rs`.
- `7499ff421` (`+ 48e109a61` companion) Savings replayed from earlier turns
  were priced at full uncached input rate instead of cached-read rate. Added
  `replayed_tokens_saved` to `RequestOutcome`, split novel vs replayed pricing
  (read-first) in `compression_savings_cost_usd_for` /
  `compression_savings_meter_pct_for`, added `saved_replayed` to
  `SavingsEvent`/`SavingsSplit`/`Row` in `savings_ledger.rs` (excluded from
  `new_input_saved`), and wired through `proxy/outcome.rs` and
  `websocket_codex.rs`.

## Rust from upstream

- **Applied (`5dabdeb04`):** Added 31 Fable 5.2 / Mythos 5.x model entries to
  `crates/headroom-proxy/data/model_prices_and_context_window.json`, added
  Fable 5.1/5.2 & Mythos 5.1/5.2 pricing tiers plus token-boundary matching in
  `crates/headroom-core/src/pricing.rs`, and added 6 limit assertions in
  `crates/headroom-proxy/src/compression/model_limits.rs`.
- **Applied (advisory + dep bumps):**
  - `42d681b67` `serde_json` `1.0.154` → `1.0.157` (RUSTSEC-2026-0649,
    RUSTSEC-2026-0650).
  - `cf1307298` `anyhow` `1.0.104` → `1.0.105`.
- **Already present / heavily diverged (not cherry-picked):**
  - `e97608e62` (Perl/C#/PHP/Bash detection + language coercion in
    `code_compressor.rs`): already present in local `code_compressor.rs` (which
    is +1,600 lines ahead of upstream).
  - `13f37144a` + `9e2e43d8a` (Rust `code_compressor` catch-up): local
    `code_compressor.rs` has diverged significantly; requires targeted review
    rather than direct patch application.
  - `fbb35151c` (`kompress.rs` safety checks): local `kompress.rs` is ~3,000
    lines larger than upstream and behind `--features ml` (not enabled in
    default builds).
- **Deferred:**
  - `3c9bffd67` (Phase 1 lossless reformats + csv-schema compaction): adds +564
    lines to `smart_crusher/crusher.rs` (pinned at 3,129 lines in
    `scripts/file-size-baseline.txt`) and is not yet wired into live routing.

## PORT-LOW (landed)

- `692260978` Protect `git show REV:PATH` blob reads from lossy compression,
  plus `\n` command separators and `#` comment masking in
  `crates/headroom-core/src/transforms/read_protection.rs`.
- `3277f5037` Skip YAML comment elision when a multi-line quoted scalar opens
  across lines (`yaml_open_quote_re` in
  `crates/headroom-core/src/transforms/config_compressor.rs`).
- `11c08ca16` Support `\r\r` CR-only SSE event framing and line splitting per
  WHATWG SSE spec in `crates/headroom-proxy/src/sse/framing.rs` and
  `crates/headroom-proxy/src/proxy/context_guard.rs`.
- `3758742dd` Keep clocks behind an opener (`git blame`, Java logging,
  `worker[14:10:10]`, `ts=14:10:10`) whole in `search_heading_with` /
  `search_unheading_with` / `compact_lossless(..., "search")` in
  `crates/headroom-core/src/transforms/lossless_compaction.rs`.
- `bb3cacd23` Support Windows backslash paths and `OutputBudget`-bounded
  unheading in `path_heading_with` / `path_unheading_with` /
  `compact_lossless_with(..., "paths", listing)` in
  `crates/headroom-core/src/transforms/lossless_compaction.rs`.
- `70217f953` Add `CompressionStrategy::Lossless` and `executed_strategy` helper
  in `crates/headroom-core/src/transforms/content_router.rs`.
- `2b0e98f58` Offload `waste_signals_for_request` (and request body JSON parse)
  in `build_outcome_context` to `tokio::task::spawn_blocking` in
  `crates/headroom-proxy/src/proxy/forward/response.rs` and `proxy.rs` so large
  requests never stall the Tokio event loop.
- Backlog carryover from `upstream-triage-bb8d18a5-403e2d4f.md`: added
  `"trailer"` and `"proxy-connection"` to `HOP_BY_HOP` in
  `crates/headroom-proxy/src/headers.rs`.

## ALREADY-THERE / structurally immune

- `db9d21b95` (drop cached results whose CCR markers were evicted): Rust's
  `DISPATCH_CACHE` (`live_zone/dispatch.rs`) caches raw compressed output
  *before* `maybe_inject_ccr_marker` runs, and `live_zone` stores the original
  in `ccr_store` on each marker injection, so dead markers are not served from
  the dispatch cache.
- `4a03e4d1b` (Anthropic response cache key on output-shaping fields): already
  covered by the denylist cache key landed in `e30061d0`.
- `d271d416a` (request header allow-list logging): Rust proxy never logs raw
  request headers.
- `5b8f8d86e` (keep lossless fold when relevance split saves less): Rust
  `live_zone` does not use Python's relevance-split post-pass.

## N/A (Python-only / unrelated surface, 38 commits)

- Python proxy / wrap / CLI / Copilot / VS Code / Bedrock / LiteLLM / LangChain
  / Gemini batch / Kiro / MCP / memory / SDK / telemetry: `6f1cd68a7`,
  `b1c19a9d4`, `b627ae43c`, `8a42e58a4`, `d55456f77`, `59d320484`, `ed7712c2c`,
  `8f37053de`, `6be93a423`, `030be3a05`, `0b5489c26`, `e4f182d2f`, `dc8f898b2`,
  `5e93a501e`, `b212819c7`, `f5cef86ef`, `0eec794b7`, `93a5d5dc4`, `7771a7e27`,
  `c482c1da5`, `ce8e06cdf`, `acab981a6`, `89dce1bb2`, `b4e6553ef`, `3fc26bae0`,
  `040662202`.
- Python/npm/CI/docs/test-only housekeeping: `f9a0d3a55`, `d72e56fbb`,
  `fb4c96275`, `aa327b058`, `30b09e4b6`, `fd5e1f5c8`, `127a0732b`, `feb5dc714`,
  `cdfb94c7e`, `deb2ae874`, `f29d50c91`, `48e109a61` (covered with `7499ff421`).
