# Upstream triage: `bb8d18a5` → `403e2d4f` (197 commits)

Fetched 2026-11-30; covers v0.44.0 and v0.45.0. Merged as `68dc04a0` on
`upstream-sync-2026-11-30`; PORT-HIGH and the `99021af2` port landed after it
(`bd75eb2b`, `e30061d0`, `2fb170c6`, `ae2665a7`, `8f3592ff`). PORT-LOW
landed too; see the table at the end of that section. Classes as in
[`upstream-triage-fc1ba891-bb8d18a5.md`](upstream-triage-fc1ba891-bb8d18a5.md).
Python paths map to `upstream-python/headroom/`. Line numbers are at `b9ecd8e9`.

Totals: 13 Rust (4 merge clean, 4 by hand, 4 ALREADY-THERE, 1 N/A);
127 Python-only (7 PORT-HIGH, 29 PORT-LOW, 28 ALREADY-THERE, 63 N/A);
57 docs, CI, deps, tests, SDKs and plugins (2 advisory bumps apply).

## PORT-HIGH

Checked by hand against our code, not only by the triage agents. All landed:
origin gate and XFF in `ae2665a7` (new `browser_origin.rs`), lossless bounds
and path fold in `bd75eb2b`, cache key in `e30061d0` (now a denylist: every
top-level field but the turn array, `model` and transport fields), batch
system prompt in `2fb170c6`.

- `ab1d0292` HTTP has no Origin or `Sec-Fetch-Site` gate. Only the WS route
  (`websocket_codex.rs:1232`), `/stats` reset and retrieve check it.
  Loopback skips the token (`proxy_auth.rs:183`), and routed models get
  proxy-held Codex credentials (`routed/auth.rs:27`), so a web page can send
  a no-preflight `text/plain` POST that spends the user's subscription.
  Port with `d9ae7ad7` (`*` in the origin list waives the WS check) as one
  shared helper.
- `5503383b` (lossless half) `expand_runs` and `unfold_repeated_blocks` repeat
  N times with N read from the text and no cap. `compact_lossless` runs them
  to verify its round trip (`lossless_compaction.rs:616,660,682`) on tool
  output, which can already hold `... (repeated 99999999999 times)`.
  Memory exhaustion on the default path. Brotli half ALREADY-THERE
  (`body.rs:217`).
- Response-cache key (`3510d80e`, `327d9241`, and wider than both):
  `KEY_EXTRA_FIELDS` (`semantic_cache.rs:220`) lacks `thinking`,
  `output_config`, `stop_sequences`, `response_format`, `reasoning`,
  `reasoning_effort`, `text`, `seed`, `n`, `modalities`, `audio`,
  `max_output_tokens`, `max_completion_tokens`. `--cache` is on
  (`contrib/headroom-flags.sh:691`), so two non-streaming requests that
  differ only there share a reply. Literal `cache_control` keys inside tool
  `input`/`enum`/`default` are stripped from the key too (`:155`).
- `e15e342d` `header_first` takes the leftmost `X-Forwarded-For` element,
  which the client writes (`forwarded_headers.rs:190,213`). With
  `HEADROOM_PROXY_TRUSTED_GATEWAY_CIDRS` set, `X-Forwarded-For: 127.0.0.1`
  passes as loopback and skips the token. Read from the right, skip trusted
  hops. Settings-write half N/A.
- `0ccd559d` `path_heading` folds any text with two or more path-shaped
  lines (`lossless_compaction.rs:102-107,335-338`), so `</body>`, `{{/if}}`
  and `N/A` rows reach the model as fragments. `regex` has no lookahead:
  check each directory segment for a word character by hand, drop `<>;` from
  both classes, return early on the first non-path line.
- `6f9291f7` Batch CCR continuations drop the system prompt: captured at
  `handlers/batch_anthropic.rs:445`, omitted from the body built at `:752-765`.

## Rust from upstream

- Clean: `d5644cba` then `c8b3d677` (tag protector; slash in an unquoted
  attribute, then linear time; apply in that order), `e6e2ebb6` (smart
  crusher keeps the row the question names; every `prioritize_indices`
  caller gets the anchor set), `d70a8b76` (bound the Bedrock model label).
- By hand: `99021af2`. Bedrock native defaults on, the Vertex route is
  always mounted, and `raw_predict.rs:406` sends the host's Google ADC token
  to whatever `--upstream` is (api.anthropic.com here). Mount Vertex only when
  enabled, Bedrock off by default, check for a googleapis host before
  attaching, build the token source from `--vertex-adc-scope` (parsed but
  unused, `state.rs:771`). Counts as PORT-HIGH. Turning Bedrock off also stops
  the startup walk of the AWS credential chain
  (`bedrock_credentials_unavailable` in the log). Landed in `8f3592ff`:
  `--enable-vertex-native` (default off), `native_bedrock` rollout off by
  default, `--vertex-allow-non-google-upstream` (default off).
- `crusher.rs` re-pinned at 3129 lines (`06b5c59c`): `e6e2ebb6` added a test
  to its inline module.
- By hand: `303f5218` container-shaped strings (`"[]"`) kept as strings in
  lossless tables (`compaction/compactor.rs:259`); conflict is only the
  edition-2024 reformat.
- Deps by hand: `f0bdcfc9` (re-lock, tree-sitter pinned `=0.27.2`; rerun code
  compressor parity), `b463d59e` (rusqlite 0.41 → 0.43 at root
  `Cargo.toml:105`; needs a build).
- ALREADY-THERE: `f5c42176` (token gate, loopback default; only missing
  `hide_env_values` on `--proxy-token`, so `--help` prints the env value),
  `3aafdf2d`, `98ba445d` (came in with `0f46df44`), `45713906` (pins match).
- N/A: `5438f003` Bedrock credential recovery.

Forwarded bytes change with `d5644cba`, `e6e2ebb6`, `303f5218` and `0ccd559d`:
expect one cache miss per affected conversation after the restart.

## Deps (advisories)

`url` 2.5.8 → 2.5.9 (RUSTSEC-2026-0592, `c0591105`) and `cookie` 0.18.1 →
0.18.3 (RUSTSEC-2026-0594, `0d629307`). `0368a872` bumps `quinn-udp` and
`rustix` for advisories too (ours: 0.5.14, 1.1.4). `pyo3` 0.30 is optional.

## PORT-LOW

Security-shaped, cheap:

- `3bae009c` cc-switch reconciler `atomic_write` loses the 0600 mode and
  turns a symlinked `settings.json` into a file
  (`cc_switch_reconciler.rs:307-317`). Opt-in.
- `491afe98` + `5023c84e` an unsafe `x-headroom-base-url` falls back to the
  default upstream with the client's auth (`forward/stages.rs:713-725`);
  Gemini already answers 400 (`gemini.rs:911`). Do the same.
- `48df6df4` memory update and delete do not check the owner
  (`memory/handler.rs:1346,1396`, `ctx_backend.rs:611,626`).
- `fda75de5` memory interception matches the tool name even when the client,
  not the proxy, declared it (`memory_continuation.rs:1510`).
- `dffc4dcc` Gemini logs reqwest errors whose URL carries `?key=`
  (`gemini.rs:670,1073`).
- `5d44855c` `/stats` serves per-project savings and Codex quota to any
  caller (`stats.rs:36,111,152`).
- `7a0f15f5` tool lookups accept relative `PATH` entries
  (`headroom_cli/tools.rs:216`, `astgrep.rs:319,328`).

Correctness, minor:

- `dcd03b9b` Claude Code's "Tool loaded." note becomes the query for memory
  search and CCR expansion (`memory/handler.rs:1688`, `ccr_expansion.rs:72`).
- `cf328467` + `4a945007` + `3e0b099d` grep fold: Go/nginx, klog, access-log
  and Ruby Logger timestamps, Windows paths (`lossless_compaction.rs:67-77,268`).
- `d58b3ef1` `put()` leaves an older skip mark (`content_router.rs:2813`).
- `18067b1d` `cache_control` nested in `tool_result` list content is invisible
  to `compute_frozen_count` (`cache_control.rs:163`) and dedup
  (`cross_turn_dedup.rs:511`).
- `92165d26` `strip_v1_base` stacks `/v1` on versioned bases
  (`routed/quirks.rs:55-60`, `upstream_path.rs:82`).
- `854a6965` every `is_request()` error is retried, including after the body
  was written (`proxy/upstream.rs:27-29`). reqwest exposes no write phase.
- `00436a8b` (bug half) an unsteered treatment-arm request still books a
  baseline saving (`output_savings.rs:879-897`).
- `403e2d4f` WS `transforms_applied` is never cleared per turn
  (`websocket_codex.rs:629,676,946`).
- `0511bcd3` earlier `tool_result`s after the last assistant turn go
  uncompressed (savings only). `0f3b0d8a` no pi `<cwd>` parsing.
  `c21b0813` stale-Read notice cites a hash with no store.
  `d29c4621` memory project root trimmed. `53a25216` Responses error frame
  lacks `type`. `c2292ed0` `countTokens` not admission-gated.
  `f2132710` SSE framer keeps a leading BOM. `ae9d4587` no length check on
  model label. `c489b5f8` WS close codes unlogged, and upstream gets
  `Close(None)` (`websocket_codex.rs:1816`). `cb8414cc` BM25 batch memory.

Landed:

| Upstream | Ours |
| --- | --- |
| `3bae009c` | `e82748b2` |
| `491afe98`, `5023c84e`, `dffc4dcc`, `854a6965` | `3a8f4ce1` |
| `48df6df4`, `dcd03b9b`, `0f3b0d8a`, `d29c4621` | `b4246894` |
| `fda75de5` | `0ec70a21` |
| `5d44855c` | `29d0061c`, `535559aa` (also hides `storage_path`, gates `/codex-limits`) |
| `7a0f15f5` | `c9c2afd8` |
| `cf328467`, `4a945007`, `3e0b099d` | `58514af0` |
| `d58b3ef1` | `f60bc33b` |
| `18067b1d` | `ebee3d05` |
| `92165d26` | `d2b3ecc8` (routed lanes only, as upstream) |
| `00436a8b` | `8b7bd70e` (bug half; the dollar range is not ported) |
| `403e2d4f`, `c489b5f8` | `3f88705c` |
| `0511bcd3` | `ed9bc94a` |
| `c21b0813` | `e11e00f5` (retrieval-hash half; the lossless half is not ported) |
| `53a25216` | `fee34049` |
| `c2292ed0` | `efcec0eb` |
| `f2132710` | `f8770918` |
| `ae9d4587` | `345d28a7` |
| `cb8414cc` | `84cca9bf` |

`854a6965`: reqwest cannot tell whether the body went out, so ours retries
no TLS error at all, where upstream retries those before the write.

## Review after porting

Two reviews of the ported commits, then fixes:

- `8210bd5d`: a loopback peer whose request carries `Sec-Fetch-*` and a
  non-loopback `Host` is refused (DNS rebinding); a loopback
  `X-Forwarded-For` entry counts only when the peer and every hop are
  loopback. `e414a26b` narrows the first rule to `Sec-Fetch-Site` or
  `Sec-Fetch-Dest`, because Node's fetch sends `Sec-Fetch-Mode` and SDK
  clients were refused, and accepts `*.localhost`.
- `2c478181`: the response cache keys on `store`.
- `3672bf3a`: the Codex WS path now books the output shaper's labels per
  turn; raw-block SSE readers parse past a leading BOM.
- `06c7dba0` makes the TLS no-retry rule fire
  on HTTP/2 (h2 keeps only io kind `InvalidData`), puts `/v1` back for
  passthrough joins, makes the routed memory continuation agree with the
  main path, keeps an update fallback in the owner's partition, follows a
  dangling cc-switch symlink, and gives the `/codex-limits` test teeth.
- `9d6add56`: `into_response` kept under the complexity bar; the
  `--compression-mode` help describes the wider live zone.

Second round, on the items left open after the first:

- `ff590908`: a non-ASCII `x-headroom-base-url` on Gemini routes answers
  400 instead of falling back to the default upstream with the client's
  key. A TLS error after the request went out answers 502 with no
  `Retry-After`, as upstream `854a6965`; `096d95b6` does the same for the
  routed replay and Zen-hold re-sends. The Vertex non-Google refusal names
  `--vertex-allow-non-google-upstream`, and startup warns when it would
  refuse.
- `01fd9fe2`: tail placement and the client-marker count see
  `cache_control` nested in `tool_result` content, so such a client stays
  within four markers. Claude Code sends none; its bytes are unchanged.
  Also the lossless half of `c21b0813`: cold recompaction skips read
  lifecycle under `--lossless`; read maturation knows the hashless notice.
  Upstream's cold recompaction now never runs read lifecycle (its router
  is lossless); ours still does when not `--lossless`, to keep cold-turn
  bytes as they were.
- `682c2343`: the `aws-*` part of upstream's cargo group `8c206ddf`, which
  the merge had missed.
- `0ef117ab`: `cargo deny` ignores RUSTSEC-2026-0543/0542 (`chrono`,
  `humantime` unmaintained, no vulnerability, no fixed release; `chrono`
  also comes through `calamine` and `gcp_auth`). They failed the pre-push
  gate on `main` too.
- `32d88852`: port of `cbcf8d8d`, the pre-push gate skips a delete-only
  push.

- Taken later on request: `66695b3f` the dollar-range half of `00436a8b`
  (`lifetime.output_tokens_saved_high`, `output_savings_usd_high`);
  `5115f33e` `pyo3` 0.30.1 (`5df3d946`, no code change); `65b61182`
  steering default L3 (`a3afd43e`, flags file pins 3; inert while
  `--output-shaper` is off). The extension hooks of `a3afd43e` are N/A.

Declined, with reason:

- A failed or incomplete WS turn's usage lands in the next turn's outcome.
  Upstream does the same on purpose: the tokens were billed.
- One ML deadline per request is spent oldest message first in
  `live_zone`. Production runs `all_messages`.
- The origin list is read from the environment per request (cheap); a
  listed origin cannot make preflighted requests (no client needs it).
- `e15e342d`'s header is 102 characters, so `make ci-precheck`'s commitlint
  step fails on this merge range. Upstream history.
- `45713906` partial: `HfTokenizer::from_pretrained`
  (`tokenizer/hf_impl.rs:128`) downloads `main` unpinned, but nothing in
  the proxy calls it.
- `cache_key_fingerprint` in `proxy/replay.rs` counts only top-level
  markers; logging only.

An independent audit confirmed all 32 ALREADY-THERE calls (one partial,
above) and 110 of the 116 commits this doc does not name as N/A; the rest
are `cbcf8d8d`, `a3afd43e`, `5df3d946`, `8c206ddf` (handled above), and
`d320ad53`, `70ba7213` (already there). `f5c42176`'s `hide_env_values`
landed in `8f3592ff`.

## ALREADY-THERE

`1be54c0b`, `3ba42236`, `a6f180ae`, `292b9053`, `4eb742ab`, `8f47a864`,
`5f820803`, `b9f62553`, `904e56a3`, `2f588777`, `93331f28`, `bae62bc8`,
`0d915501`, `f4e3ad4b`, `c8168a0a`, `f4691e8a`, `ec2ab218`, `3c0fc1ce`,
`385474c4`, `6495e601`, `5ddd347c`, `4c611567`, `2c17627e`, `8eedfc68`,
`d2d4e0e6`, `df4477f2`, `d2014cb9`, `de9915f2`.

`3c0fc1ce`: ours judges the IPv4 inside 6to4 rather than refusing the prefix.

## N/A

Learned-TTL estimator, TOIN, learn, wrap, install, tray, OpenCode, OpenClaw,
Copilot, Antigravity, MCP serve, SDKs, mem0, Neo4j, memory file sync, evals,
beacon, ASGI middleware, anyllm and litellm backends, `/v1/compress`, docs,
CI, npm and pip bumps, release commits.

## Found on the way

- `cclaude` ignores `CLAUDE_CODE_USE_BEDROCK`, so a Bedrock user would bypass
  the proxy with no error (upstream fixed this in `wrap`, `aa2093b4`).
- No production callers: `google_batch_results` (`batch.rs:518`, unmounted,
  carries the old `/v1beta/{id}` bug), `split_into_sections` and
  `extract_json_block` (`content_router.rs`), `create_system_instructions`
  (`ccr/tool_injection.rs:153`). Left alone.
- Hop-by-hop list has `trailers` where RFC 9110 names `Trailer`, and lacks
  `proxy-connection` (`headers.rs:94-103`). Cosmetic.
