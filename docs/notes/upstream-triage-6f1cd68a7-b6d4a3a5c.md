# Upstream triage: `6f1cd68a7` → `b6d4a3a5c` (66 commits)

Fetched 2026-12-16. Classes match
[`upstream-triage-403e2d4f-6f1cd68a7.md`](upstream-triage-403e2d4f-6f1cd68a7.md).
Python paths map to `upstream-python/headroom/`.

Totals: 6 Rust-touching (3 applied/ported, 3 CI/docs/test-only); 21 core Python
proxy/transform/cache/pricing/memory commits (4 PORT-HIGH/LOW landed, 3
ALREADY-THERE/IMMUNE, 14 N/A or Python-only); 39 CLI/SDK/learn/opencode/openclaw/
docs/npm/deps commits (N/A).

## Rust from upstream

- **Applied (`e058a0615`, #5132):** `LogCompressor` unclassified failure-line
  fallback (`select_unclassified_outliers`, `line_shape`, verbatim return when
  CCR marker overhead cannot be cleared) + full Rust unit tests in
  `crates/headroom-core/src/transforms/log_compressor.rs`.
- **Ported (`092df235f`, #5088):** Added `"abstract_class_declaration"` to
  TypeScript `class_nodes` and routed exported JS/TS classes (`export class`,
  `export abstract class`, `export default class {}`) through
  `compress_class_ast` in
  `crates/headroom-core/src/transforms/code_compressor.rs`, stripping the
  same-line column prefix before reattaching `export_prefix` so `export` is
  never doubled + regression test in
  `crates/headroom-core/src/transforms/code_compressor/tests/fork.rs`.
- **Ported (adapted from `9071b7e14`, #5095):** Wired reversible
  `lossless_compaction::compact_lossless` fallbacks (`lossless_log`,
  `lossless_search`) into
  `crates/headroom-core/src/transforms/live_zone/dispatch.rs` when
  `LogCompressor` or `SearchCompressor` declines/doesn't shrink, and skipped
  CCR marker injection for all lossless strategies (`is_lossless_strategy` in
  `live_zone.rs` / `live_zone/anthropic.rs`). Kept `smart_crusher/crusher.rs`
  below its 3,129-line pin (upstream `3c9bffd67` csv-schema remains deferred).
- **Test/docs/CI-only Rust touches (N/A):** `9f2d989a6` (e2e glob advisory),
  `5bb95a68` (stale comment), `d190efb53` (test determinism).

## Python-only commits ported to Rust

- **PORT-HIGH (`a41d46c32`, #5131):** Excluded Claude Code's leading
  `x-anthropic-billing-header:` metadata block from `forwarded_system_digest`
  in `crates/headroom-proxy/src/cache_stabilization/prefix_replay/store.rs`
  (preserving `cc_is_subagent=true` isolation) so `cc_workload=cron;` and
  `cc_version` churn never trip `PrefixMiss::SystemChanged` + unit test in
  `block_shape_tests.rs`. (`derive_session_key` in `drift_detector.rs` already
  excludes `system`.)
- **PORT-HIGH (`6dc021147`, #5249):** Replaced file-wide YAML block-scalar
  bailout in `crates/headroom-core/src/transforms/config_compressor.rs` with
  line-by-line block-scalar indentation tracking (`scan_yaml`,
  `yaml_block_header_baseline`, `yaml_mapping_value_after_colon`) and a CCR
  marker overhead gate before storing originals + regression tests.
- **PORT-LOW (`a09aec2fd`, #5152):** Enabled `PRAGMA secure_delete = ON` in
  `crates/headroom-core/src/ccr/backends/sqlite.rs` so deleted/expired CCR
  originals are overwritten in SQLite free pages + regression test.
- **PORT-LOW (`f52599ce0`, #5237):** Updated
  `apply_openai_chat_verbosity_steering` in
  `crates/headroom-proxy/src/output_shaper.rs` to skip `system`/`developer`
  messages carrying a dynamic `tools` field + regression test.
- **PORT-LOW (`da5d50d89`, #5185):** Parsed and validated the client-declared
  `x-headroom-model-context` header (`1_024..=100_000_000`) in
  `crates/headroom-proxy/src/proxy/context_guard.rs` and wired it through
  `crates/headroom-proxy/src/proxy/forward/response.rs` (streaming and buffered
  Anthropic context guard) + unit test.
- **PORT-LOW (`505eb1334`, #4888/#4889):** Rust already splices leading
  `[headroom memory]` receipts (`splice_memory_trace` in
  `crates/headroom-proxy/src/proxy/memory_continuation.rs`, avoiding trailing
  prefill 400s). Closed the remaining native-`memory` prose gap in
  `memory_trace_lines` so prose results report `memory <command> → ok` or
  `error: ...` instead of `no answer` + unit test.
- **PORT-LOW (`40063605f`, #5149):** Added `is_budget_only_billable_path` in
  `crates/headroom-proxy/src/admission.rs` so spent `--budget` also refuses
  POSTs to Anthropic/OpenAI/Gemini batch-create and billable passthrough
  endpoints (`/v1/completions`, `/v1/embeddings`, `/v1/images/*`, `/v1/audio/*`,
  `:embedContent`, `:batchEmbedContents`) + regression test.

## ALREADY-THERE / structurally immune

- **`69741e5fd` (#4995):** Unlisted model family cache ratios —
  `crates/headroom-core/src/pricing.rs` already provides `claude-`, `gpt-`, and
  `gemini-` family fallbacks with their published cache read/write ratios.
- **`cd76c62d1` (#5187):** Stop re-injecting old CCR proactive expansions —
  proactive expansion is disabled in production (`--ccr-proactive-expansion
  false` in `contrib/headroom-flags.sh`).
- **`bee6f514d` (#5022):** Python per-caller DNS blocking — Rust `reqwest`
  uses async DNS resolution with connect timeouts.

## Deferred / evaluate separately

- **`2f1a2c2f2` (#4979):** Deep-copy raw batch results across CCR
  continuations (Rust batch handler builds fresh values).

## N/A (Python proxy/CLI/SDK/learn/plugins/docs/deps)

- Python proxy / gateway / LiteLLM / Kompress PyTorch / memory sync / stats /
  healthcheck / readiness: `b6d4a3a5c`, `43a3fb447`, `e60d6f6ba`, `8df9f83bc`,
  `c47857286`, `64a723c32`, `05dbaa127`, `6706ea8fc`, `27c403174`, `ace15d07e`,
  `1b0ca26c9`, `fc882818a`, `aee859b71`, `f03bcd959`, `d3104a0c5`, `53a6a79bb`,
  `b3efcc954`, `fd4335ca3`, `361b69bd8`, `e4d4277dd`, `9ae254292`, `f987385c1`.
- CLI / learn / install / SDK / plugins (`opencode`, `openclaw`) / docs / CI /
  tests / npm & uv deps: `74a13aea5`, `7969f3b16`, `b96b106ca`, `3b2262699`,
  `103e365fb`, `6653dfb65`, `cdfd66823`, `ff663a156`, `6b05661fb`, `1dddd1c59`,
  `0d2aaaf9f`, `7cf9fee24`, `55b929d83`, `745e34d93`, `5a63ae222`, `8c816d5f7`,
  `3393154aa`, `25e673f38`, `692eebf2d`, `2557fee94`, `9b28a8a13`, `345db93e5`,
  `ccddccbb2`, `0c368c2ef`, `80afc07a5`, `af9f752c8`, `da0c5c524`.
