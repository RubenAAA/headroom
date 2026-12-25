# Proxy flags

Every option `headroom-proxy` accepts, with its environment variable and its
default. Generated from the binary. Regenerate after adding or renaming a flag:

```bash
cargo build --release -p headroom-proxy
sed -n '1,/^<!-- BEGIN HELP -->$/p' docs/flags.md > /tmp/flags.md
{ echo '```'
  ./target/release/headroom-proxy --help | sed -e 's/\x1b\[[0-9;]*m//g'
  echo '```'
} >> /tmp/flags.md
mv /tmp/flags.md docs/flags.md
```

Flags may also be set through the environment. Each entry names its variable, so
`--cache-tail-breakpoints 2` is the same as
`HEADROOM_PROXY_CACHE_TAIL_BREAKPOINTS=2`. There is no config file. The set the
maintainer runs is [`contrib/headroom-flags.sh`](../contrib/headroom-flags.sh),
which `install.sh` copies to `~/.headroom-flags.sh`.

<!-- BEGIN HELP -->
```
Headroom transparent reverse proxy

Usage: headroom-proxy [OPTIONS] --upstream <UPSTREAM>

Options:
      --rollout-channel <ROLLOUT_CHANNEL>
          Runtime rollout channel that bounds which managed features may run.
          
          `stable` admits only features that have completed bake time. `beta` and `canary` admit progressively newer features. `dev` is for local work. Explicit feature requests still cannot cross this boundary unless the unsafe override is set.
          
          [env: HEADROOM_ROLLOUT_CHANNEL=]
          [default: stable]

      --features <FEATURES>
          Comma-separated rollout features to request explicitly
          
          [env: HEADROOM_FEATURES=]
          [default: ""]

      --disable-features <DISABLE_FEATURES>
          Comma-separated rollout features to force off. Disable wins over defaults and explicit enable requests
          
          [env: HEADROOM_DISABLE_FEATURES=]
          [default: ""]

      --unsafe-allow-unstable-features <UNSAFE_ALLOW_UNSTABLE_FEATURES>
          Break-glass override that allows unstable features below their channel. Intended only for emergency mitigation and should be visible in logs
          
          [env: HEADROOM_UNSAFE_ALLOW_UNSTABLE_FEATURES=]
          [default: false]
          [possible values: true, false]

      --listen <LISTEN>
          Address the proxy listens on (e.g. 127.0.0.1:8787). A non-loopback address, `0.0.0.0` included, needs HEADROOM_PROXY_TOKEN or HEADROOM_ALLOW_UNAUTHENTICATED_BIND=1
          
          [env: HEADROOM_PROXY_LISTEN=]
          [default: 127.0.0.1:8787]

      --uds <UDS>
          Serve on a Unix domain socket instead of --listen (POSIX only). Lets a client keep a first-party base URL while its traffic still reaches Headroom. When set, the TCP listen address is not bound
          
          [env: HEADROOM_PROXY_UDS=]

      --metrics-require-loopback <METRICS_REQUIRE_LOOPBACK>
          Restrict the Prometheus `/metrics` scrape endpoint to loopback clients. Default `false` to preserve existing behaviour (the endpoint is reachable from wherever the proxy is bound). Set to `true` — recommended whenever `--listen` binds a non-loopback address — so `/metrics` (token counts, per-session cache-hit rates, rate-limit gauges) is served only to `127.0.0.1` / `::1` (or a caller that passed the proxy token) and returns 404 otherwise. This is defense-in-depth alongside firewalling the path.
          
          Source priority: CLI flag → `HEADROOM_PROXY_METRICS_REQUIRE_LOOPBACK` env var → default (`false`).
          
          [env: HEADROOM_PROXY_METRICS_REQUIRE_LOOPBACK=]
          [default: false]
          [possible values: true, false]

      --upstream <UPSTREAM>
          Upstream base URL the proxy forwards to (e.g. http://127.0.0.1:8788). REQUIRED — there is no default; we want operators to be explicit
          
          [env: HEADROOM_PROXY_UPSTREAM=]

      --upstream-timeout <UPSTREAM_TIMEOUT>
          End-to-end timeout for a single upstream request (long, since LLM streams may run for many minutes)
          
          [default: 600s]

      --upstream-connect-timeout <UPSTREAM_CONNECT_TIMEOUT>
          TCP/TLS connect timeout for upstream
          
          [default: 10s]

      --upstream-write-timeout <UPSTREAM_WRITE_TIMEOUT>
          Bound on pushing request bytes upstream before the send is abandoned and the request fails over to a fresh connection. Port of Python `ProxyConfig.write_timeout_seconds` (upstream a507249b): sending a request and waiting for a model to think are different operations, and sharing one knob left the send effectively unbounded — a pooled socket whose peer went away stalls until the OS gives up retransmitting (~180s), under the inherited budget, so no timeout ever fired. Default 150s: carries a 15 MB body over a ~1 Mbps uplink while still firing before the OS retransmit ceiling
          
          [default: 150s]

      --pool-idle-timeout <POOL_IDLE_TIMEOUT>
          How long an idle keepalive socket stays in the upstream pool. A pooled socket survives a VPN exit rotation as a corpse: the next turn served from it RSTs instantly. Lower shortens the corpse window after rotations at the price of more TLS handshakes fleet-wide. Default 90s (unchanged behavior); rotation-heavy setups want ~25s
          
          [env: HEADROOM_POOL_IDLE_TIMEOUT=]
          [default: 90s]

      --http-proxy <HTTP_PROXY>
          Optional HTTP or SOCKS5 proxy for upstream provider calls only (e.g. http://127.0.0.1:3128 or socks5h://127.0.0.1:1080). Scoped to the proxy's provider client — it does NOT set process-wide `HTTP_PROXY`/`HTTPS_PROXY` env vars, which would leak into tool executions inheriting the environment. HTTP/2 is disabled for provider clients when this is set so HTTPS provider APIs can tunnel through the proxy
          
          [env: HEADROOM_HTTP_PROXY=]

      --max-body-bytes <MAX_BODY_BYTES>
          Max body size for buffered cases (does NOT bound streaming bodies)
          
          [default: 100MB]

      --log-level <LOG_LEVEL>
          Log level / filter (RUST_LOG-style). Default: info
          
          [default: info]

      --rewrite-host <REWRITE_HOST>
          Rewrite the outgoing Host header to the upstream host (default). Pair with --no-rewrite-host to preserve the client-supplied Host
          
          [default: true]
          [possible values: true, false]

      --no-rewrite-host
          Convenience flag matching the spec; sets rewrite_host=false when present

      --python-upstream <PYTHON_UPSTREAM>
          The upstream is the Headroom Python proxy on this machine. Non-local callers are then relayed under `Host: headroom-remote.invalid` even with `--no-rewrite-host`, and callers that presented the proxy token carry `X-Headroom-Front-Proof` (only to a loopback upstream). Leave it off for any other upstream: a generic backend then keeps the caller's public `Host` under `--no-rewrite-host` and never sees the proof
          
          [env: HEADROOM_PROXY_PYTHON_UPSTREAM=]
          [default: false]
          [possible values: true, false]

      --graceful-shutdown-timeout <GRACEFUL_SHUTDOWN_TIMEOUT>
          Maximum time to wait for in-flight requests to finish on shutdown
          
          [default: 30s]

      --compression
          Enable Headroom compression on LLM-shaped requests (currently: `POST /v1/messages` for Anthropic). When off, the proxy stays a pure streaming passthrough.
          
          Off by default so existing operators get unchanged behaviour and the integration-test harness doesn't need to opt out per-test. Operators wanting to demo the compressor pass `--compression` (or set `HEADROOM_PROXY_COMPRESSION=1`).
          
          [env: HEADROOM_PROXY_COMPRESSION=]

      --compression-max-body-bytes <COMPRESSION_MAX_BODY_BYTES>
          Maximum body size to buffer for compression. Bodies larger than this get forwarded unchanged. Defaults to `--max-body-bytes` when unset, so operators only need to tune one knob unless they have a specific reason to cap compression separately

      --compression-mode <COMPRESSION_MODE>
          Compression mode policy for `/v1/messages`.
          
          `off`: byte-faithful passthrough on every request. `live_zone`: compress blocks in the user messages after the last assistant turn. `all_messages`: compress eligible blocks in every user message, deterministically, so identical content yields identical bytes wherever it sits in the history.
          
          Unset is not the same as `off`. When left unset the mode is resolved in [`Config::from_cli`]: `all_messages` if the interception path is on at all, `off` otherwise. Passing `--compression-mode off` explicitly always wins.
          
          Source priority: CLI flag → `HEADROOM_PROXY_COMPRESSION_MODE` env var → resolved default.

          Possible values:
          - off:          Compression disabled. Body forwards byte-equal to upstream. This is the default
          - live_zone:    Compress only live-zone blocks (latest user message, latest tool/function/shell/patch outputs) via the headroom-core live-zone dispatcher's per-content-type compressors
          - all_messages: Compress compressible blocks across ALL user messages, not just the latest. Deterministic per-content compression keeps identical content → identical bytes on every turn, so Anthropic's prompt cache forms over the compressed history (stable, no cascade). This is the subscription-savings mode (cuts cache_creation and the per-turn cache_read of compressed history)
          
          [env: HEADROOM_PROXY_COMPRESSION_MODE=]

      --enable-cross-turn-dedup
          Cross-turn (whole-conversation) verbatim de-dup for tool outputs. When a span in a later tool output already appeared verbatim in an earlier tool output, the later copy is replaced with a compact in-context pointer to the original (`[↑N L same as msg T: 'anchor']`, plus a `±D L` offset when the re-read was renumbered by an edit). Runs as a post-pass after the live-zone dispatcher, over the final block forms. Prefix-monotonic: appending a turn never rewrites an earlier turn's bytes, so the prompt-cache prefix stays stable. Frozen-prefix and `cache_control` blocks are reference targets only (never rewritten).
          
          Off by default — parity with the Python router's `enable_cross_turn_dedup: bool = False`.
          
          Source priority: CLI flag → `HEADROOM_PROXY_ENABLE_CROSS_TURN_DEDUP` env var → default (`false`).
          
          [env: HEADROOM_PROXY_ENABLE_CROSS_TURN_DEDUP=]

      --cross-turn-dedup-user-text-tail <CROSS_TURN_DEDUP_USER_TEXT_TAIL>
          With `--enable-cross-turn-dedup`, also fold repeated spans in user-role text on the routed path (Spark, Codex), keeping the newest N messages verbatim. `0` (default) folds tool output only. Subagent reports, hook feedback and re-injected reminders repeat across turns like a re-read file: 9% of the user text in a 1M-token Spark session. A message that ages out of the N is rewritten on a later request, so the provider's cached prefix changes once; use it where the cache is free (Spark)
          
          [env: HEADROOM_PROXY_CROSS_TURN_DEDUP_USER_TEXT_TAIL=]
          [default: 0]

      --context-edit
          Inject Anthropic-native context-editing (`context_management`) into `/v1/messages` so subscription users get the server-side context GC (`clear_tool_uses`) that Claude Code gates behind ant-only flags. Adds the `context-management-2025-06-27` beta header. Off by default
          
          [env: HEADROOM_PROXY_CONTEXT_EDIT=]

      --context-edit-keep-tool-uses <CONTEXT_EDIT_KEEP_TOOL_USES>
          `clear_tool_uses`: keep this many most-recent tool results uncleared
          
          [default: 6]

      --context-edit-trigger-tokens <CONTEXT_EDIT_TRIGGER_TOKENS>
          `clear_tool_uses`: fire once input tokens exceed this trigger
          
          [default: 60000]

      --context-edit-min-messages <CONTEXT_EDIT_MIN_MESSAGES>
          `clear_tool_uses`: leave conversations shorter than this many messages alone.
          
          The first clear invalidates from the oldest tool result, so it re-creates nearly the whole history however `keep` is set — measured at 109,035 creation tokens against ~1,836 weighted saved per turn, about 60 turns to pay back. A conversation that ends before then paid that fee for nothing, and the median conversation is 15 turns. This gate is what keeps the short ones out of it; it does not improve the payback ratio, which is structural.
          
          [default: 40]

      --context-edit-clear-at-least <CONTEXT_EDIT_CLEAR_AT_LEAST>
          `clear_tool_uses`: skip the strategy entirely unless it can clear at least this many tokens. Stops a small clear from buying a full cache write; below the floor the cached prefix survives untouched

      --context-edit-keep-thinking <CONTEXT_EDIT_KEEP_THINKING>
          `clear_thinking`: keep thinking from this many most-recent assistant turns and let the server drop the rest. Must be > 0.
          
          Claude Code sends this edit itself on every request with `keep: "all"`, so setting this OVERRIDES the client's value — the whole point, since `"all"` clears nothing. Only worth it on models that bill prior turns' thinking as input (Opus 4.5, and 4.6 and later); Sonnet 4.5 and earlier stripped it for free.
          
          Measured on 8 deep bodies: `1` removes 12.2% of input tokens. Larger values save less AND invalidate more, because the newly-cleared block sits further from the tail. See `docs/context-editing-api-facts.md`.

      --prune-drop-mcp <PRUNE_DROP_MCP>
          Tool pruning (A4): drop whole MCP servers by name (comma-separated). A tool named `mcp__<server>__<fn>` is dropped when `<server>` is listed. Deterministic + cache-safe; never touches built-in (non-MCP) tools. Off by default. Reduces cache_creation — the only bucket that counts toward subscription usage (cache reads are free per Anthropic docs)
          
          [env: HEADROOM_PROXY_PRUNE_DROP_MCP=]

      --prune-drop-tools <PRUNE_DROP_TOOLS>
          Tool pruning (A4): drop these exact tool names (comma-separated), built-in ones included — the gap `--prune-drop-mcp` leaves. Matching is exact, never by prefix, so the survivors are predictable. Deterministic + cache-safe; composes with `--prune-drop-mcp`, and `--prune-keep-tools` still wins over both. Off by default. Aimed at built-ins Claude Code ships but the session never calls: over 374 captured requests `ListMcpResourcesTool`, `ReadMcpResourceTool` and `ReadMcpResourceDirTool` were invoked 0 times out of 21,863 tool calls, yet whether they were present split 64% of traffic into two tools fingerprints — and each fingerprint pays its own cache_creation
          
          [env: HEADROOM_PROXY_PRUNE_DROP_TOOLS=]

      --phase-e-anthropic-passes <PHASE_E_ANTHROPIC_PASSES>
          Phase E passes to run on Anthropic `/v1/messages` (comma-separated `e1,e2,e3`). E1 sorts `tools[]`, E2 sorts schema keys, E3 auto-places `cache_control`. Default runs all three; empty disables every Anthropic pass. A pass listed for a path it never runs on (e.g. `e4` here) is inert.
          
          Source priority: CLI flag → `HEADROOM_PROXY_PHASE_E_ANTHROPIC_PASSES` env var → default.
          
          [env: HEADROOM_PROXY_PHASE_E_ANTHROPIC_PASSES=]
          [default: e1,e2,e3]

      --phase-e-chat-passes <PHASE_E_CHAT_PASSES>
          Phase E passes to run on OpenAI chat completions (comma-separated `e1,e2,e4`). E1 sorts `tools[]`, E2 sorts schema keys, E4 injects `prompt_cache_key`. Default runs all three; empty disables every chat pass.
          
          Source priority: CLI flag → `HEADROOM_PROXY_PHASE_E_CHAT_PASSES` env var → default.
          
          [env: HEADROOM_PROXY_PHASE_E_CHAT_PASSES=]
          [default: e1,e2,e4]

      --phase-e-responses-passes <PHASE_E_RESPONSES_PASSES>
          Phase E passes to run on OpenAI responses (comma-separated `e1,e2,e4`). Same passes as chat; default runs all three; empty disables every responses pass.
          
          Source priority: CLI flag → `HEADROOM_PROXY_PHASE_E_RESPONSES_PASSES` env var → default.
          
          [env: HEADROOM_PROXY_PHASE_E_RESPONSES_PASSES=]
          [default: e1,e2,e4]

      --prune-keep-tools <PRUNE_KEEP_TOOLS>
          Tool pruning (A4): keep ONLY these tool names (comma-separated allowlist). When set, every tool not listed is dropped (most aggressive); takes precedence over --prune-drop-mcp. Off by default
          
          [env: HEADROOM_PROXY_PRUNE_KEEP_TOOLS=]

      --cache-control-auto-frozen <CACHE_CONTROL_AUTO_FROZEN>
          Whether to derive `frozen_message_count` from customer `cache_control` markers in the request body (PR-A4).
          
          `enabled` (default): walk `messages[*].content[*].cache_control` and bump the floor for live-zone compression so any message the customer cache-pinned is left untouched. `disabled`: skip the walk; the floor stays at 0. The off switch exists for benchmark setups that want to measure compression independent of marker placement; it is NOT recommended for production.
          
          Source priority: CLI flag → `HEADROOM_PROXY_CACHE_CONTROL_AUTO_FROZEN` env var → default (`enabled`).

          Possible values:
          - enabled:  Walk customer `cache_control` markers and derive `frozen_message_count` automatically. Default
          - disabled: Ignore customer `cache_control` markers when deriving `frozen_message_count`; the function returns 0 regardless of what the body contains. Intended for benchmarking and the "no automatic floor" testing path; not for production use
          
          [env: HEADROOM_PROXY_CACHE_CONTROL_AUTO_FROZEN=]
          [default: enabled]

      --auth-mode-policy-enforcement <AUTH_MODE_POLICY_ENFORCEMENT>
          Phase F PR-F2.1 c5/5: per-auth-mode `CompressionPolicy` enforcement is now ON by default. Subscription users skip CacheAligner; PAYG/OAuth keep current behaviour. Operators can flip back to `disabled` via the env var if F2.1 surfaces any subscription regression.
          
          Source priority: CLI flag → `HEADROOM_PROXY_AUTH_MODE_POLICY_ENFORCEMENT` env var → default (`enabled` from c5/5 onward).

          Possible values:
          - enabled:  Per-mode policy IS enforced. Subscription users see no cache_aligner; the dispatcher reads `policy.live_zone_compression_enabled()`. Default
          - disabled: Per-mode policy IS NOT enforced. Every mode runs the PAYG pipeline, identical to pre-F2.1 behaviour. Rollback opt-out
          
          [env: HEADROOM_PROXY_AUTH_MODE_POLICY_ENFORCEMENT=]
          [default: enabled]

      --strip-internal-headers <STRIP_INTERNAL_HEADERS>
          Strip internal `x-headroom-*` headers from upstream-bound requests (PR-A5, fixes P5-49). Default `enabled`. The `disabled` path is operator opt-in for diagnostic shadow tracing only — NOT a fallback per realignment build constraint #4.
          
          Source priority: CLI flag → `HEADROOM_PROXY_STRIP_INTERNAL_HEADERS` env var → default (`enabled`).

          Possible values:
          - enabled:  Strip every `x-headroom-*` header from upstream-bound requests. Default. Operationally safe
          - disabled: Forward `x-headroom-*` to upstream verbatim. Diagnostic-only; exposes internal flags to the upstream and reveals the proxy
          
          [env: HEADROOM_PROXY_STRIP_INTERNAL_HEADERS=]
          [default: enabled]

      --beta-header-sticky <BETA_HEADER_STICKY>
          Session-sticky provider beta headers: union `anthropic-beta` / `openai-beta` tokens per conversation so a client dropping a token mid-conversation doesn't bust the upstream prefix cache. Parity port of the Python proxy's `SessionBetaTracker` (PR-A6). Default `enabled`; `disabled` is a diagnostic operator opt-in.
          
          Active only when the compression interceptor is on (`--compression` / `HEADROOM_PROXY_COMPRESSION=1`): with the interceptor off the proxy is a strict byte-pipe and never mutates headers. Startup logs a warning when this is `enabled` while `--compression` is off.
          
          Source priority: CLI flag → `HEADROOM_PROXY_BETA_HEADER_STICKY` env var → default (`enabled`).

          Possible values:
          - enabled:  Union beta tokens per conversation and forward the union. Default. Matches the Python proxy's default behaviour
          - disabled: Forward the client's beta header verbatim; keep no state. Diagnostic-only
          
          [env: HEADROOM_PROXY_BETA_HEADER_STICKY=]
          [default: enabled]

      --enable-responses-streaming <ENABLE_RESPONSES_STREAMING>
          Phase C PR-C4: enable the `/v1/responses` SSE streaming pipeline. When `true` (default), `Accept: text/event-stream` requests on `/v1/responses` flow through the byte-level SSE framer + Responses state-machine telemetry tee that PR-C1 wired into `forward_http`'s response stream. When `false`, the streaming pipeline is bypassed and the SSE response is proxied as opaque bytes (no framer, no state machine, strictly fewer logs). Bypass exists ONLY for emergency rollback of the streaming pipeline without flipping the global `--compression` switch — it is NOT a fallback path.
          
          Source priority: CLI flag → `HEADROOM_PROXY_ENABLE_RESPONSES_STREAMING` env var → default (`true`).
          
          [env: HEADROOM_PROXY_ENABLE_RESPONSES_STREAMING=]
          [default: true]
          [possible values: true, false]

      --enable-conversations-passthrough <ENABLE_CONVERSATIONS_PASSTHROUGH>
          Phase C PR-C4: enable the `/v1/conversations*` passthrough surface. When `true` (default), the proxy mounts explicit axum routes for OpenAI's Conversations API (`POST/GET/DELETE /v1/conversations/...` and the nested `/items` paths) and forwards every request upstream byte-equal with structured-log instrumentation (`event = "conversations_passthrough_pr_c4"`). When `false`, requests still reach upstream via the catch-all but lose the per-route logging. Compression on conversation items is NOT performed in this PR — `enable_conversations_passthrough` is strictly an instrumentation switch.
          
          Source priority: CLI flag → `HEADROOM_PROXY_ENABLE_CONVERSATIONS_PASSTHROUGH` env var → default (`true`).
          
          [env: HEADROOM_PROXY_ENABLE_CONVERSATIONS_PASSTHROUGH=]
          [default: true]
          [possible values: true, false]

      --enable-batch-api <ENABLE_BATCH_API>
          Enable batch API routes (Google batchGenerateContent, OpenAI batch). When `false` (default), batch requests fall through to the catch-all and forward byte-equal to upstream without compression
          
          [env: HEADROOM_PROXY_ENABLE_BATCH_API=]
          [default: false]
          [possible values: true, false]

      --enable-bedrock-native <ENABLE_BEDROCK_NATIVE>
          Phase D PR-D1: enable the native Bedrock InvokeModel route. When `true`, `POST /model/{model_id}/invoke` is handled by the Rust `bedrock::invoke` handler — Anthropic-shape bodies run through the live-zone compression path and the proxy re-signs the request with SigV4 before forwarding to the configured Bedrock endpoint. When `false`, the routes are not mounted and requests fall through to the catch-all (which forwards to `--upstream` byte-equal but does NOT re-sign — operators MUST run an unsigned upstream that happens to know what to do, otherwise this fails closed).
          
          Default off: the route signs every request it receives with this host's AWS credentials and does not authenticate the caller, so only enable it where every caller that can reach `--listen` may use those credentials. `--features native_bedrock` also enables it; `false` here (or `--disable-features native_bedrock`) forces it off.
          
          Source priority: CLI flag → `HEADROOM_PROXY_ENABLE_BEDROCK_NATIVE` env var → rollout (`native_bedrock`, not on by default).
          
          [env: HEADROOM_PROXY_ENABLE_BEDROCK_NATIVE=]
          [possible values: true, false]

      --enable-kompress <ENABLE_KOMPRESS>
          Enable the Kompress ML prose compressor for `PlainText` blocks in the live zone. Default `false`: Kompress loads a ~261 MB ONNX model (resolved CACHE-ONLY — the proxy never downloads it), so — unlike the always-on structural compressors and the AST CodeCompressor — operators opt in. When `false`, plain-text blocks pass through untouched and the model is never loaded. Mirrors the Python reference's `enable_kompress`.
          
          Source priority: CLI flag → `HEADROOM_PROXY_ENABLE_KOMPRESS` env var → default (`false`).
          
          [env: HEADROOM_PROXY_ENABLE_KOMPRESS=]
          [default: false]
          [possible values: true, false]

      --ctx-capture <CTX_CAPTURE>
          CTX-2: enable passive session capture (conversation identity + event extraction into the sessions DB). Pure observer — never mutates or delays a request. Off by default; operators opt in.
          
          Source priority: CLI flag → `HEADROOM_PROXY_CTX_CAPTURE` env var → default (`false`).
          
          [env: HEADROOM_PROXY_CTX_CAPTURE=]
          [default: false]
          [possible values: true, false]

      --ctx-store-dir <CTX_STORE_DIR>
          CTX-2: base directory for the sessions/content DBs. When unset, defaults to `<workspace>/ctx` (`~/.headroom/ctx`). Only consulted when `ctx_capture` is enabled. Point this at `~/.claude/context-mode` to keep reading a store written before the default moved under the workspace root.
          
          Source priority: CLI flag → `HEADROOM_PROXY_CTX_STORE_DIR` env var → default.
          
          [env: HEADROOM_PROXY_CTX_STORE_DIR=]

      --ctx-offload <CTX_OFFLOAD>
          CTX-3: enable the tool_result offload transform. Replaces oversized `tool_result` blocks with a deterministic structural digest before the live-zone compressors run, and stashes the original in the CCR store for retrieval. Pure function of block bytes (cache-safe). Default `false`.
          
          Source priority: CLI flag → `HEADROOM_PROXY_CTX_OFFLOAD` env → default.
          
          [env: HEADROOM_PROXY_CTX_OFFLOAD=]
          [default: false]
          [possible values: true, false]

      --max-injection-bytes <MAX_INJECTION_BYTES>
          Ceiling on bytes one request may gain across every injection stage — CCR proactive expansion, ctx recall, and memory — together.
          
          Each stage has its own cap (expansion count, result count, entry count), and before this flag nothing summed them: three individually small appenders could still inflate one turn while every per-stage counter reported success. `0` turns all three off.
          
          Recall is reserved against but never clipped — it is replayed byte-for-byte into the cached prefix, so cutting it would bust the cache. See `injection_budget.rs`.
          
          [env: HEADROOM_MAX_INJECTION_BYTES=]
          [default: 32768]

      --memory <MEMORY_ENABLED>
          Memory system master switch. Default `false`.
          
          Source priority: CLI flag → `HEADROOM_MEMORY_ENABLED` env → default. Before this flag existed the switch was env-only, so a launcher that passed no environment left the whole subsystem off with nothing on the request path to say so.
          
          [env: HEADROOM_MEMORY_ENABLED=]
          [default: false]

      --memory-project-root <MEMORY_PROJECT_ROOT>
          Project root override for CCR/memory workspace resolution. When set, requests that carry no cwd metadata (no header, no system-prompt cwd) resolve to this directory instead of the shared unresolved bucket. Empty string counts as unset. Ports upstream `--memory-project-root`
          
          [env: HEADROOM_MEMORY_PROJECT_ROOT=]

      --observer <OBSERVER>
          Background observer: a second model watches the session and reports what the main agent may have missed (an unstated tradeoff, an unexplained decision, an unverified claim). Off by default; when off the request path is byte-identical.
          
          The observer runs off inbound requests, every `--observer-interval` steps, and appends its note to the latest user message (the live tail, so the provider prompt cache is untouched).
          
          [env: HEADROOM_PROXY_OBSERVER=]
          [default: false]
          [possible values: true, false]

      --observer-model <OBSERVER_MODEL>
          Model the observer uses. Any id the proxy serves works: a Claude name on the main upstream, an `--extra-model-route` alias, a Codex or Cursor route. Empty follows the main turn's model.
          
          The transcript of the watched session goes to this model's upstream, so choosing a model on another provider means conversation excerpts leave for that provider.
          
          [env: HEADROOM_PROXY_OBSERVER_MODEL=]

      --observer-interval <OBSERVER_INTERVAL>
          Main-agent steps between observer checks (default 6, the plugin's cadence). Steps count only requests whose conversation grew, so retries do not accelerate the interval; the interval doubles when suggestions are repeatedly ignored, up to 8x
          
          [env: HEADROOM_PROXY_OBSERVER_INTERVAL=]
          [default: 6]

      --observer-context-budget <OBSERVER_CONTEXT_BUDGET>
          Token budget for the transcript sent to the observer (default 30000). Estimated at 4 chars per token; older messages are dropped first and long tool results are clipped
          
          [env: HEADROOM_PROXY_OBSERVER_CONTEXT_BUDGET=]
          [default: 30000]

      --observer-inject <OBSERVER_INJECT>
          Append observer notes to the main conversation's latest user message. On by default; `false` still runs checks and logs findings, leaving the conversation untouched
          
          [env: HEADROOM_PROXY_OBSERVER_INJECT=]
          [default: true]
          [possible values: true, false]

      --observer-state-file <OBSERVER_STATE_FILE>
          Where observer findings survive a restart. Default: the CTX store dir (or Headroom's base dir) joined with `observer-state.json`. Empty disables persistence and keeps everything in memory
          
          [env: HEADROOM_PROXY_OBSERVER_STATE_FILE=]

      --cursor-agent-binary <CURSOR_AGENT_BINARY>
          Path to the `cursor-agent` CLI, for `MODEL=cursor:ID` routes.
          
          Defaults to `agent` on `PATH`. Worth setting explicitly when the proxy runs as a service: a service has the system `PATH`, not the login shell's, and the CLI installs into `~/.local/bin`.
          
          [env: HEADROOM_CURSOR_AGENT_BINARY=]
          [default: agent]

      --prefix-replay <PREFIX_REPLAY>
          Freeze-replay: replay the previously-forwarded (compressed) prefix byte-identical each turn so the provider prompt cache stays warm (ports Python `PrefixCacheTracker` / `overlay_cached_prefix`). Anthropic only. Default `false` — staged rollout; when off the request path is byte-for-byte unchanged
          
          [env: HEADROOM_PROXY_PREFIX_REPLAY=]
          [default: false]
          [possible values: true, false]

      --cache-tail-breakpoints <CACHE_TAIL_BREAKPOINTS>
          How many `cache_control` breakpoints to place on the tail of `messages`, counting back from the newest. Only read on the freeze-replay path, which owns message-level placement.
          
          `1` is the placement this proxy has always used and the default. `2` adds a hedge: when the newest message changes the older marker still names a prefix the provider holds, so the read starts there instead of at nothing. Published multipliers put two slots ~5% below one.
          
          Anthropic refuses more than 4 markers across `system`, `tools` and `messages` together. Claude Code sends 2 on `system`, so `2` here reaches that ceiling exactly — pair it with `--strip-system-cache-breakpoints`.
          
          [env: HEADROOM_PROXY_CACHE_TAIL_BREAKPOINTS=]
          [default: 1]

      --strip-system-cache-breakpoints <STRIP_SYSTEM_CACHE_BREAKPOINTS>
          Drop the `cache_control` markers the client set on `system`. Only read on the freeze-replay path, and only honoured once a message breakpoint is actually placed — with none placed these are the request's only markers and removing them turns caching off.
          
          A breakpoint caches everything before it and the system prompt precedes every message, so the tail marker already covers it. Claude Code's two ask for the 1h TTL, which writes at 2.0x against 5m's 1.25x. Default `false`: this reaches past `messages[*]` into what the client set, which nothing else here does.
          
          [env: HEADROOM_PROXY_STRIP_SYSTEM_CACHE_BREAKPOINTS=]
          [default: false]
          [possible values: true, false]

      --cache-stable-tool-order <CACHE_STABLE_TOOL_ORDER>
          B2: replay the tool order forwarded last turn and append genuinely-new tools at the end, so a late MCP handshake splicing definitions into the middle of `tools[]` does not invalidate the cached prefix behind them. Anthropic only. Lossless — the same definitions go out, byte for byte, in a different order. Default `true`; self-disables whenever a tool carries a `cache_control` marker, which on PAYG hands ordering back to PR-E1's alphabetic sort.
          
          Only runs when the proxy is already buffering the body (`compression` or any of the ctx flags). A pure-passthrough proxy never parses the request, so there is nothing to stabilize and the client's bytes go out untouched.
          
          [env: HEADROOM_PROXY_CACHE_STABLE_TOOL_ORDER=]
          [default: true]
          [possible values: true, false]

      --cache-pin-tool-roster <CACHE_PIN_TOOL_ROSTER>
          Pin each session's tool roster to every tool it has offered so far (B3). A tool the client drops for a turn is put back at its old position with the definition last seen for it; a new tool is appended. Keeps the cached prefix alive through Claude Code's `SendUserFile` / `WaitForMcpServers` flaps, which cost a full recache each. Off by default: if the client really removed a tool, the model may still call it. Declines whenever a tool carries a `cache_control` marker
          
          [env: HEADROOM_PROXY_CACHE_PIN_TOOL_ROSTER=]
          [default: false]
          [possible values: true, false]

      --max-conversation-concurrency <MAX_CONVERSATION_CONCURRENCY>
          Pace one conversation's concurrent turns: past this many in flight on the same conversation key, shed the excess with a 429 plus `Retry-After: 1` so the client retries against a committed prefix.
          
          Overlapping turns of one conversation race the provider's cache commit — measured 2026-09-09, 43 overlapping turns on one subagent fan-out burned 27.8k tokens re-writing prefixes their siblings had not finished committing (14% of everything that conversation wrote). Shedding paces the fan-out with the client's own retry instead of paying the race.
          
          `0` (the default) disables the check: every turn forwards, whatever is in flight. Ordinary interactive overlap (one or two turns) never reaches a cap worth setting — start at 3 or 4, where only storms trip it, and weigh the shed rate against fan-out makespan: the turns still run, just spaced a retry apart.
          
          Only read on intercepted (buffered) requests, like every other stabilization feature: with interception off the usage observer never sees the turn, so there is nothing to count it against.
          
          [env: HEADROOM_PROXY_MAX_CONVERSATION_CONCURRENCY=]
          [default: 0]

      --redact-sensitive <REDACT_SENSITIVE>
          Reversibly redact home-rooted paths, secrets and emails on routed paths, restoring them at the client edge. Each placeholder carries its own ciphertext, so restoring it is decryption rather than a lookup: a placeholder still resolves in another session, and after a restart. The key lives in `$XDG_STATE_HOME/headroom/redact.key` (mode 0600, created on first use, overridable with `HEADROOM_REDACT_KEY_FILE`); delete it and every placeholder minted before then stops resolving. Default `false`: rewriting text the client sent is opt-in, like the other body rewrites
          
          [env: HEADROOM_PROXY_REDACT_SENSITIVE=]
          [default: false]
          [possible values: true, false]

      --redact-paths <REDACT_PATHS>
          Mask filesystem paths as part of `--redact-sensitive`. Independent of the secret and email masking, which `--redact-sensitive` governs on its own. Default `false`: paths carry project structure the model needs, and masking them costs more comprehension than it buys
          
          [env: HEADROOM_PROXY_REDACT_PATHS=]
          [default: false]
          [possible values: true, false]

      --report-true-usage <REPORT_TRUE_USAGE>
          Report the provider's real token counts to the client on streamed translated routes (Spark, Codex). Off, the terminal `message_delta` carries only `output_tokens` and `message_start` says `input_tokens: 0`, so the client never sees the turn's true context size. On, the delta carries `input_tokens`, `output_tokens` and `cache_read_input_tokens` from the upstream usage block, and CCR turns report the whole turn (first round plus continuation rounds). Default `true`: the client compacts on its own local count since 2.1.288 anyway, so masked zeros buy nothing; true numbers make the context display and the ledger agree. Set `false` to restore the legacy output-only shape
          
          [env: HEADROOM_PROXY_REPORT_TRUE_USAGE=]
          [default: true]
          [possible values: true, false]

      --force-1h-cache-ttl <FORCE_1H_CACHE_TTL>
          B1: rewrite every `cache_control` marker to `ttl: "1h"` so the cached prefix survives idle gaps past the 5-minute default. Anthropic only, and skipped on PAYG — a 1h write is priced at 2× base input against 1.25× for 5m, so it is free on a subscription (where writes are token-counted for the usage window) and 60% dearer in dollars on an API key.
          
          Default `false`. The 5-minute cache refreshes on every use at no cost, so this only ever rescues a gap since the last touch; whether that is worth a one-time cache creation per conversation depends on an idle pattern only the operator can see.
          
          [env: HEADROOM_PROXY_FORCE_1H_CACHE_TTL=]
          [default: false]
          [possible values: true, false]

      --cache-tail-breakpoint <CACHE_TAIL_BREAKPOINT>
          Move Claude Code's single message breakpoint onto the last content block when it sits short of it.
          
          Default `true`. A no-op on the 97% of captured requests where the client already placed it there, and worth -0.9% of the bill under API weights and -3.5% under subscription weights on the rest. See [`crate::cache_stabilization::message_breakpoints`].
          
          [env: HEADROOM_PROXY_CACHE_TAIL_BREAKPOINT=]
          [default: true]
          [possible values: true, false]

      --ccr-keep-client-boundary-rounds <CCR_KEEP_CLIENT_BOUNDARY_ROUNDS>
          Hidden CCR continuation rounds that leave the newest message breakpoint where the client's own request put it.
          
          Default `1`: the first round leaves the marker where the client's own request put it. A retrieval round appends messages the client never sees, so a marker moved onto them writes a cache entry the next client turn cannot read; the 2026-10-02..08 window cut aftershock waste 96% with no growth in the hidden rounds' own writes. `0` moves the marker onto the appended messages every round (the pre-1 default). Memory continuations have their own knob, `--memory-keep-client-boundary-rounds`.
          
          [env: HEADROOM_PROXY_CCR_KEEP_CLIENT_BOUNDARY_ROUNDS=]
          [default: 1]

      --memory-keep-client-boundary-rounds <MEMORY_KEEP_CLIENT_BOUNDARY_ROUNDS>
          Hidden memory-tool continuation rounds that leave the cache marker on the client's last block.
          
          Default `1`: the first round leaves the marker on the client's last block. 15 of 16 `aftershock_of_continuation` recaches from 2026-09-30 to 10-02 (112,606 tokens) followed a memory continuation, not a CCR one, and the post-restart window cut that waste 96%. `0` restores the old behavior of moving the marker every round.
          
          [env: HEADROOM_PROXY_MEMORY_KEEP_CLIENT_BOUNDARY_ROUNDS=]
          [default: 1]

      --split-cache-ttl <SPLIT_CACHE_TTL>
          Split the cache TTL: 1h on the tools and system prefix, 5m on messages.
          
          Takes precedence over `--force-1h-cache-ttl`, which pins everything to the 2.0x tier including the moving message tail — content the next turn supersedes within seconds, which never needed an hour. See [`crate::cache_stabilization::cache_ttl::tail_5m_prefix_1h`].
          
          Default `false`, and measured at +511% depth-standardised creation on live traffic on 2026-08-17 — see [`crate::cache_stabilization::cache_ttl::tail_5m_prefix_1h`] for the numbers and the mechanism. Do not enable without a live A/B.
          
          [env: HEADROOM_PROXY_SPLIT_CACHE_TTL=]
          [default: false]
          [possible values: true, false]

      --respect-client-5m-ttl <RESPECT_CLIENT_5M_TTL>
          Leave a body whose markers are all explicitly `5m` on the tier it asked for instead of pinning it to `1h`.
          
          Subagent traffic arrives on the 5-minute default and runs to completion in seconds — 0 of 2,011 inter-turn gaps in sub-5-minute conversations exceeded five minutes — so hour entries bought at 2.0x die unused where 1.25x entries do. Main-loop traffic arrives on `1h` and mixed bodies keep the pin (the tail hedge needs the older entry alive), so this only ever touches the all-`5m` shape. See [`crate::cache_stabilization::cache_ttl::pin_1h_applies`].
          
          Default `false`: TTL wire changes get burned once, so this enables on a live depth-binned A/B (`upstream-python/bench/_ttlsubagent.py`), not on reasoning.
          
          [env: HEADROOM_PROXY_RESPECT_CLIENT_5M_TTL=]
          [default: false]
          [possible values: true, false]

      --subagent-5m-ttl <SUBAGENT_5M_TTL>
          Leave Claude Code subagent bodies on the 5-minute default instead of pinning them to `1h`.
          
          Claude Code stopped sending explicit `5m` markers in September, so `--respect-client-5m-ttl` no longer sees subagents. They arrive with unmarked TTLs and `cc_is_subagent=true` in the `system[0]` billing header, run start to finish in minutes, and rarely leave a gap the hour buys back. Over 2026-10-26..11-02 their 1h writes were 6.3M tokens a week, and vs-stock on subagent conversations was -10.5%. Main-conversation bodies (also unmarked on their last request before compaction) keep the pin.
          
          Default `false`. Do not judge it by `vs_stock`: that figure prices 5m writes at an assumed weight, so it shows a win by construction. Refit the meter (`scripts/meter-fit/`) once 5m writes are in the window and compare usage per turn.
          
          [env: HEADROOM_PROXY_SUBAGENT_5M_TTL=]
          [default: false]
          [possible values: true, false]

      --replay-store-dir <REPLAY_STORE_DIR>
          Persist forwarded prefixes here so a proxy restart does not throw them away. Empty (the default) keeps them in memory only.
          
          A restart empties the replay store, and the miss that follows is not free: with no tracker, compression stops treating the history as frozen and rewrites it, so the bytes stop matching the prefix the provider still holds. Measured at 352,167 tokens over 7 turns — 10% of all failed re-use — every one within minutes of a proxy start. See [`crate::cache_stabilization::prefix_replay::SessionReplayStore::with_persistence`].
          
          [env: HEADROOM_PROXY_REPLAY_STORE_DIR=]
          [default: ""]

      --replay-session-ttl <REPLAY_SESSION_TTL>
          How long a session's replay prefix stays usable after its last turn.
          
          Default `1h`, the provider cache tier the proxy asks for: past it the provider has dropped the prefix, so replaying it buys nothing. The memory release below frees trackers idle this long.
          
          [env: HEADROOM_PROXY_REPLAY_SESSION_TTL=]
          [default: 1h]

      --memory-release-interval <MEMORY_RELEASE_INTERVAL>
          How often the proxy frees replay-store memory no session can still use, then asks the allocator to return free pages to the OS. `0s` turns the sweep off, which is how every build before it behaved.
          
          Idle trackers stayed resident until LRU pressure at 1000 sessions: 1.3 GB resident plus 3.7 GB swapped after a day on 2026-12-19.
          
          [env: HEADROOM_PROXY_MEMORY_RELEASE_INTERVAL=]
          [default: 60s]

      --replay-memory-cap-mb <REPLAY_MEMORY_CAP_MB>
          Estimated heap, in MiB, that live replay trackers may hold before the sweep drops the least recently used ones that have a current copy under `--replay-store-dir`. They load back from disk on their next turn. `0` means no cap. Without a store dir nothing is dropped
          
          [env: HEADROOM_PROXY_REPLAY_MEMORY_CAP_MB=]
          [default: 1024]

      --hold-working-directory <HOLD_WORKING_DIRECTORY>
          Hold the working-directory line in the `system` preamble to the value each conversation opened with, and state the live one at the message tail.
          
          The line sits inside every cached prefix and carries no marker of its own, so a `cd` re-creates the conversation from the system block down: one such edit cost 65,051 tokens against a depth-peer average of 4,637 in the 2026-08-17 capture. See [`crate::cache_stabilization::working_dir`], which also explains why the live directory is restated rather than dropped.
          
          Default `false`. It is the only mechanism here that adds text the client did not send, so it stays opt-in.
          
          [env: HEADROOM_PROXY_HOLD_WORKING_DIRECTORY=]
          [default: false]
          [possible values: true, false]

      --hold-role-sentence <HOLD_ROLE_SENTENCE>
          Hold the opening role sentence of the `system` preamble to the form each conversation opened with.
          
          Claude Code swaps between "helps users with software engineering tasks" and "helps users according to your \"Output Style\"" mid-session, on no operator action: four sessions flipped within 70 seconds of each other on 2026-09-07 and back nine minutes later. The sentence heads a 14,000-character block with no marker of its own, so each flip re-caches the conversation from the system block down: 788,210 tokens that day. See [`crate::cache_stabilization::role_sentence`].
          
          Default `false`. Rewrites text the client sent, so it stays opt-in.
          
          [env: HEADROOM_PROXY_HOLD_ROLE_SENTENCE=]
          [default: false]
          [possible values: true, false]

      --cache-stampede-gate <CACHE_STAMPEDE_GATE>
          Hold requests that share a cold cacheable head until the first of them has begun its response.
          
          Anthropic makes a cache entry readable only once the response that wrote it begins, so a fan-out of subagents sent in one instant all miss and all pay write price for one head. Followers park until the leader's response headers arrive or `--cache-stampede-wait-cap` passes. Nothing about the request changes; only when it goes.
          
          Default `false`. The mechanism is real but the 2026-09-14/15 logs showed no follower behind a cold leader in the 46% of turns that carry a fingerprint, so it stays opt-in until a window shows one.
          
          [env: HEADROOM_PROXY_CACHE_STAMPEDE_GATE=]
          [default: false]
          [possible values: true, false]

      --cache-stampede-wait-cap <CACHE_STAMPEDE_WAIT_CAP>
          Longest a follower waits on its leader under `--cache-stampede-gate`.
          
          Bounds the delay a cold fan-out can add. Past it the follower goes as it would have without the gate. Default `10s`, about twice the median time to first byte of a cold large-prefix turn.
          
          [env: HEADROOM_PROXY_CACHE_STAMPEDE_WAIT_CAP=]
          [default: 10s]

      --ctx-offload-min-bytes <CTX_OFFLOAD_MIN_BYTES>
          CTX-3: minimum serialized byte length a `tool_result` block must exceed to be offloaded. Static per invariant I3 (never changes mid-session). Default `50_000` (mirrors context-mode's Read threshold)
          
          [env: HEADROOM_PROXY_CTX_OFFLOAD_MIN_BYTES=]
          [default: 50000]

      --ctx-offload-zen <CTX_OFFLOAD_ZEN>
          CTX-3: offload `tool_result` blocks on the OpenCode Zen route too. Default `false`. Zen is free, so offload saves no money there, while every digest the model wants back costs a `headroom_retrieve` round trip the client never sees: 1,097 on Zen over 2026-09-23..24, 2.2 s median. The Claude path and other routed upstreams are unaffected
          
          [env: HEADROOM_PROXY_CTX_OFFLOAD_ZEN=]
          [default: false]
          [possible values: true, false]

      --ctx-offload-stale-messages <CTX_OFFLOAD_STALE_MESSAGES>
          CTX-3: how many messages back from the tail a `tool_result` must be before `--exclude-tools` stops shielding it from offload. `0` (the default) shields the whole history, which is the behaviour before this flag existed.
          
          `--exclude-tools` keeps file and search results verbatim so the model never edits a file from a summary of it. Offload is not a summary — the original is retrievable by hash — and the risk it guards against is about the results in play, not the ones twenty messages back. Those were 9.9% of a mean prompt as raw `Read` output alone on 2026-08-17, never once digested.
          
          Distance from the tail grows, so this predicate turns true under blocks already inside the cached prefix. Safe only because a first conversion waits for a rebuild boundary and a converted block never reverts; see `CtxOffloadConfig::stale_margin`. Do not reimplement the test without both.
          
          [env: HEADROOM_PROXY_CTX_OFFLOAD_STALE_MESSAGES=]
          [default: 0]

      --ctx-offload-stale-window <CTX_OFFLOAD_STALE_WINDOW>
          CTX-3: how many messages past `--ctx-offload-stale-messages` a first conversion may happen on an ordinary turn rather than waiting for a rebuild boundary. `0` (the default) always waits.
          
          This is the one deliberate cache cost in the offload path. Converting a block inside the cached prefix rewrites everything after it, and at 1.45 for creation against 0.09 for reads the trade needs `16.1 * tokens_after / tokens_saved` turns to pay off. Deep in the history that is hundreds of turns; just past the margin it is ten, because the last 4 messages are only 1,460 tokens (median, 3,545 bodies at depth ≥ 20, 2026-08-17) while a qualifying block there saves 2,280.
          
          Keep it narrow. The last 8 messages are already 3,699 tokens, so widening this raises the cost faster than the saving.
          
          [env: HEADROOM_PROXY_CTX_OFFLOAD_STALE_WINDOW=]
          [default: 0]

      --ctx-refresh-observe-tokens <CTX_REFRESH_OBSERVE_TOKENS>
          Jev context refresh, observe mode: past this many estimated tokens, a Spark turn starts a background run that asks Jev which earlier exchanges, and tool rounds of the current task, the task no longer needs, and logs `ctx_refresh_observed` and one `ctx_refresh_exchange` per scored unit. The request is never changed. `0` (the default) is off. See `docs/notes/ideas/jev-context-refresh.md`.
          
          The free Jev endpoint rate-limits, so a session is observed at most once per 30 minutes and at most 100 units are scored.
          
          [env: HEADROOM_PROXY_CTX_REFRESH_OBSERVE_TOKENS=]
          [default: 0]

      --ctx-refresh-jev-url <CTX_REFRESH_JEV_URL>
          Jev endpoint the refresh observer asks. The free model needs no key
          
          [env: HEADROOM_PROXY_CTX_REFRESH_JEV_URL=]
          [default: https://opencode.ai/zen/v1/systemone]

      --ctx-refresh-apply-tokens <CTX_REFRESH_APPLY_TOKENS>
          Jev context refresh, apply mode: past this many estimated tokens, a Spark turn builds a shorter base history in the background (Jev scores each unit, the lowest quarter is stubbed) and later turns forward that base plus the new tail. `0` (the default) is off. See `docs/notes/ideas/jev-context-refresh.md`. Needs `ctx_offload`: the stubbed originals live in the CCR store for `headroom_retrieve`
          
          [env: HEADROOM_PROXY_CTX_REFRESH_APPLY_TOKENS=]
          [default: 0]

      --ctx-offload-ttl-seconds <CTX_OFFLOAD_TTL_SECONDS>
          CTX-3: TTL (seconds) for offloaded originals in the CCR store. Long by design (retrieval outlives a session); default `604_800` (7 days)
          
          [env: HEADROOM_PROXY_CTX_OFFLOAD_TTL_SECONDS=]
          [default: 604800]

      --ctx-offload-spark-min-bytes <CTX_OFFLOAD_SPARK_MIN_BYTES>
          Spark-only offload: when above 0, a Spark model's history older than the newest 20 messages has tool results AND large `tool_use` input strings of at least this many bytes replaced with a retrievable digest, and may convert on any turn, not only at a rebuild boundary. Spark's input is free, so the rewritten prefix costs nothing; Claude and the other routed models keep `--ctx-offload-min-bytes` and the boundary gate. `0` (default) leaves Spark on the global settings. Needs `--ctx-offload`. Measured 2026-10-01 on a 1M-token Spark session: 16% of the old history at 400 to 1,000, nothing at the 20,000 default.
          
          Source priority: CLI flag -> `HEADROOM_PROXY_CTX_OFFLOAD_SPARK_MIN_BYTES` env var -> default (`0`).
          
          [env: HEADROOM_PROXY_CTX_OFFLOAD_SPARK_MIN_BYTES=]
          [default: 0]

      --ctx-offload-tool-use <CTX_OFFLOAD_TOOL_USE>
          CTX-3: also offload large string values in prior-turn `tool_use` inputs (a Write's `content`, an Edit's `new_string`). Only effective with `--ctx-offload`. First conversions happen only where the block has never been sent upstream, so a cached prefix is never rewritten
          
          [env: HEADROOM_PROXY_CTX_OFFLOAD_TOOL_USE=]
          [default: false]
          [possible values: true, false]

      --ctx-offload-cross-session-seed <CTX_OFFLOAD_CROSS_SESSION_SEED>
          CTX-3: seed a newborn session's offload gate from the same conversation's prior session (model switch, resume), so its frozen history converts on first sight instead of stalling Deferred until a rebuild boundary. Only effective with `--ctx-offload`. Off by default: it changes newborn-session wire bytes (raw → digest from request 1, which is the entire point), and only same-credential, same-opener sessions can donate. Live sessions are never merged into — seeding refuses anything the gate already knows
          
          [env: HEADROOM_PROXY_CTX_OFFLOAD_CROSS_SESSION_SEED=]
          [default: false]
          [possible values: true, false]

      --ctx-drop-prior-thinking <CTX_DROP_PRIOR_THINKING>
          Drop `thinking` blocks from every assistant message but the last, on rebuild boundaries and history arrivals only — the turns where the prefix is written fresh anyway. The replay store keeps the stripped bytes on every steady turn after, so no cached prefix is ever rewritten. The last assistant message is never touched: its thinking must stay while a tool loop is open
          
          [env: HEADROOM_PROXY_CTX_DROP_PRIOR_THINKING=]
          [default: true]
          [possible values: true, false]

      --ctx-inject <CTX_INJECT>
          CTX-4: enable recall/resume injection. On the first request of a conversation, prepends a recall block (fresh) or resume snapshot (compaction/resume) into the first user message, then replays the same bytes verbatim on every later turn (invariant I4). Requires `ctx_capture` (the identity/sessions layer) — enforced loudly at startup. Default `false`.
          
          Source priority: CLI flag → `HEADROOM_PROXY_CTX_INJECT` env → default.
          
          [env: HEADROOM_PROXY_CTX_INJECT=]
          [default: false]
          [possible values: true, false]

      --ccr-context-tracking <CCR_CONTEXT_TRACKING>
          CCR Phase 4: track compressed/offloaded content across turns so later user queries can proactively retrieve relevant originals. Requires `--ctx-offload`; when offload is unavailable this is a no-op
          
          [env: HEADROOM_PROXY_CCR_CONTEXT_TRACKING=]
          [default: true]
          [possible values: true, false]

      --ccr-proactive-expansion <CCR_PROACTIVE_EXPANSION>
          CCR Phase 4: proactively append relevant previously-offloaded content to the latest user turn before forwarding the request upstream
          
          [env: HEADROOM_PROXY_CCR_PROACTIVE_EXPANSION=]
          [default: true]
          [possible values: true, false]

      --ccr-max-proactive-expansions <CCR_MAX_PROACTIVE_EXPANSIONS>
          CCR Phase 4: maximum proactive expansions appended to one request
          
          [env: HEADROOM_PROXY_CCR_MAX_PROACTIVE_EXPANSIONS=]
          [default: 2]

      --bedrock-region <BEDROCK_REGION>
          AWS region to use when signing Bedrock requests. Default `us-east-1`. The Bedrock endpoint URL derived from this region is `https://bedrock-runtime.{region}.amazonaws.com` (override via `--bedrock-endpoint` for FIPS or VPC endpoints).
          
          Source priority: CLI flag → `HEADROOM_PROXY_BEDROCK_REGION` env var → `AWS_REGION` env var → default (`us-east-1`).
          
          [env: HEADROOM_PROXY_BEDROCK_REGION=]
          [default: us-east-1]

      --bedrock-endpoint <BEDROCK_ENDPOINT>
          Bedrock endpoint base URL. When unset (the common case), the proxy derives `https://bedrock-runtime.{bedrock_region}.amazonaws.com` from the configured region. Override for FIPS endpoints (`bedrock-runtime-fips.{region}.amazonaws.com`), VPC endpoints, or local-mock test setups.
          
          Source priority: CLI flag → `HEADROOM_PROXY_BEDROCK_ENDPOINT` env var → derived-from-region.
          
          [env: HEADROOM_PROXY_BEDROCK_ENDPOINT=]

      --aws-profile <AWS_PROFILE>
          AWS profile name passed to the `aws-config` default credential chain. When unset, the chain uses the default behaviour (env vars → `[default]` profile → IMDS / ECS task role).
          
          Source priority: CLI flag → `HEADROOM_PROXY_AWS_PROFILE` env var → `AWS_PROFILE` env var → default chain.
          
          [env: HEADROOM_PROXY_AWS_PROFILE=]

      --bedrock-validate-eventstream-crc <BEDROCK_VALIDATE_EVENTSTREAM_CRC>
          Phase D PR-D2: validate the prelude + message CRC32 on each inbound Bedrock EventStream frame. Default `true` — production MUST validate. Operators flip to `false` ONLY for debugging a suspected wire-format issue (e.g. a corrupt-but-cooperative upstream that emits invalid CRCs intentionally). When disabled, the proxy still parses message boundaries; it just doesn't reject on CRC mismatch. Per project policy, every flag flip is logged at app-build time.
          
          Source priority: CLI flag → `HEADROOM_PROXY_BEDROCK_VALIDATE_EVENTSTREAM_CRC` env var → default (`true`).
          
          [env: HEADROOM_PROXY_BEDROCK_VALIDATE_EVENTSTREAM_CRC=]
          [default: true]
          [possible values: true, false]

      --vertex-region <VERTEX_REGION>
          Phase D PR-D4: GCP Vertex region for the publisher path (`{region}-aiplatform.googleapis.com`). Default `us-central1` (matches the GCP-published default region for Anthropic publisher models). The proxy does NOT auto-construct the regional URL — that's an `--upstream` decision the operator makes once at startup. This flag is exposed for structured logging + observability so dashboards can group Vertex traffic by region without parsing the upstream URL.
          
          Source priority: CLI flag → `HEADROOM_PROXY_VERTEX_REGION` env var → default (`us-central1`).
          
          [env: HEADROOM_PROXY_VERTEX_REGION=]
          [default: us-central1]

      --vertex-adc-scope <VERTEX_ADC_SCOPE>
          Phase D PR-D4: OAuth scope to request from GCP ADC. Defaults to `cloud-platform`, the broad scope `gcloud` itself uses for ADC. Operators with tighter IAM postures can scope down to `cloud-platform.read-only` etc., but Vertex `:rawPredict` requires write so most deployments use the default.
          
          Source priority: CLI flag → `HEADROOM_PROXY_VERTEX_ADC_SCOPE` env var → default (`cloud-platform`).
          
          [env: HEADROOM_PROXY_VERTEX_ADC_SCOPE=]
          [default: https://www.googleapis.com/auth/cloud-platform]

      --enable-vertex-native <ENABLE_VERTEX_NATIVE>
          Mount the native Vertex `:rawPredict` / `:streamRawPredict` route. That route replaces the caller's `Authorization` with a bearer from this host's Google ADC and does not authenticate the caller, so only enable it where every caller that can reach `--listen` may use that identity. Default `false`: Vertex paths fall through to the catch-all with the caller's own headers.
          
          Source priority: CLI flag → `HEADROOM_PROXY_ENABLE_VERTEX_NATIVE` env var → default (`false`).
          
          [env: HEADROOM_PROXY_ENABLE_VERTEX_NATIVE=]
          [default: false]
          [possible values: true, false]

      --vertex-allow-non-google-upstream <VERTEX_ALLOW_NON_GOOGLE_UPSTREAM>
          Let the native Vertex route attach the ADC bearer when `--upstream` is not an `https://*.googleapis.com` host (a local emulator or a gateway that forwards to Vertex). Default `false`: the route refuses such requests and no token is fetched.
          
          Source priority: CLI flag → `HEADROOM_PROXY_VERTEX_ALLOW_NON_GOOGLE_UPSTREAM` env var → default (`false`).
          
          [env: HEADROOM_PROXY_VERTEX_ALLOW_NON_GOOGLE_UPSTREAM=]
          [default: false]
          [possible values: true, false]

      --local-model <LOCAL_MODEL>
          Route requests for a local model through a local upstream with Anthropic↔OpenAI format translation. When set, any `/v1/messages` request whose `model` field matches this value is translated to OpenAI Chat Completions format and forwarded to `--local-upstream`. All other requests pass through transparently.
          
          Source priority: CLI flag → `HEADROOM_PROXY_LOCAL_MODEL` env var → default (None = disabled).
          
          [env: HEADROOM_PROXY_LOCAL_MODEL=]

      --sidecar-model <SIDECAR_MODEL>
          Model that answers Claude Code's spinner-text sidecar.
          
          The client asks for the line beside its spinner ("Reading runAgent.ts") by resending the whole conversation on the working model. The proxy answers that request on its own: a few tail messages, no tools, 64 output tokens, and this model. Point it at a larger model only if the summaries read badly; there is no reason to. A model that names a route is served from there: a Responses route (with a target model) or a streamed Chat Completions route (without one).
          
          Source priority: CLI flag -> `HEADROOM_PROXY_SIDECAR_MODEL` env var -> default (`claude-haiku-4-5-20251001`).
          
          [env: HEADROOM_PROXY_SIDECAR_MODEL=]

      --sidecar-local-answer <SIDECAR_LOCAL_ANSWER>
          Fixed line that answers Claude Code's spinner-text sidecar with no Claude call.
          
          Claude Code has no setting that stops the request, so the proxy answers it itself. When `--sidecar-model` names a routed model, that model answers first and this line covers its failures; otherwise the line answers every request and no model is called. Unset (the default) falls back to the direct Haiku path.
          
          Source priority: CLI flag -> `HEADROOM_PROXY_SIDECAR_LOCAL_ANSWER` env var -> default (None).
          
          [env: HEADROOM_PROXY_SIDECAR_LOCAL_ANSWER=]

      --zen-reasoning-replay <ZEN_REASONING_REPLAY>
          Hand Zen's encrypted reasoning back on the next turn instead of stripping it. Zen binds the blob to the caller that fetched it, so a blob replayed from another exit 400s ("not issued to this caller") and dead-ends the conversation; the strip exists for that. Off (the default) keeps the strip. On is for measuring what Zen accepts.
          
          Source priority: CLI flag -> `HEADROOM_PROXY_ZEN_REASONING_REPLAY` env var -> default (`false`).
          
          [env: HEADROOM_PROXY_ZEN_REASONING_REPLAY=]
          [default: false]
          [possible values: true, false]

      --zen-reasoning-keep-recent <ZEN_REASONING_KEEP_RECENT>
          With `--zen-reasoning-replay`, replay only the newest N encrypted reasoning blobs on a Zen turn; older ones are dropped and keep their visible summary. `0` (default) replays all of them. A blob counts toward the provider's window (measured 2026-10-01: about 7.5 to 10 envelope characters a token, 12 to 16% of a 1M-token Spark session) and only the model can read it. A blob that ages out changes the forwarded prefix once.
          
          Source priority: CLI flag -> `HEADROOM_PROXY_ZEN_REASONING_KEEP_RECENT` env var -> default (`0`).
          
          [env: HEADROOM_PROXY_ZEN_REASONING_KEEP_RECENT=]
          [default: 0]

      --sidecar-route-timeout <SIDECAR_ROUTE_TIMEOUT>
          Bound on one spinner-sidecar attempt against a routed Responses upstream. The routed sidecar never retries: on timeout (or any other failure) it falls back to the direct sidecar path, so this is the longest a free-tier detour may hold a status line before Haiku answers it instead
          
          [env: HEADROOM_PROXY_SIDECAR_ROUTE_TIMEOUT=]
          [default: 15s]

      --local-upstream <LOCAL_UPSTREAM>
          Upstream URL for the local model (e.g. http://localhost:8080). Required when `--local-model` is set; the proxy appends `/v1/chat/completions` to this base. Ignored when `--local-model` is unset.
          
          Source priority: CLI flag → `HEADROOM_PROXY_LOCAL_UPSTREAM` env var → default (None).
          
          [env: HEADROOM_PROXY_LOCAL_UPSTREAM=]

      --extra-model-route <EXTRA_MODEL_ROUTES>
          Additional model routes. Each value is `MODEL_NAME=UPSTREAM_URL[:openai[:TARGET_MODEL_ID]][:auth=ENV_VAR]`, where `:openai` (or its older spelling `:translate`) means "translate Anthropic format to OpenAI format". Model names ending in `*` are prefix-matched. Can be given multiple times or as a comma-separated list in `HEADROOM_PROXY_EXTRA_MODEL_ROUTES`.
          
          `TARGET_MODEL_ID` does two things. It overrides the model id sent upstream, so `MODEL_NAME` can be a discoverable `claude-*` id (Claude Code's gateway discovery only lists ids starting with `claude` or `anthropic`) while the real upstream id differs. It ALSO selects the endpoint: with a target the request goes to the agentic Responses API (`/v1/responses`, or the ChatGPT Codex backend under Codex auth); without one it goes to `/v1/chat/completions`. Codex needs the former. `:chat:TARGET_MODEL_ID` in place of `:openai:TARGET_MODEL_ID` keeps the rename but stays on `/v1/chat/completions`, for models served only there.
          
          `:auth=ENV_VAR` names the environment variable holding this route's bearer token — the name, so nothing written here is a secret. It also declares the route is not Codex-bound: without it, a route inherits whatever `--codex-auth-file` set up, which would send a live ChatGPT token and a `codex_cli_rs` originator to whatever host the URL names. The reserved name `:auth=none` (exact lowercase) declares a public anonymous upstream instead: no Authorization header is sent at all, and neither the Codex headers nor the caller's credentials are forwarded.
          
          Examples: --extra-model-route "claude-grok-4.6=cursor:cursor-grok-4.6-high" --extra-model-route "codex-*=https://api.openai.com/v1:openai" --extra-model-route "claude-codex-terra=https://api.openai.com/v1:openai:gpt-5.6-terra" --extra-model-route "claude-grok-4.6=https://api.x.ai/v1:openai:grok-4.6:auth=XAI_API_KEY" --extra-model-route "claude-muse-spark-1.3=https://opencode.ai/zen/v1:openai:muse-spark-1.3-contributor-free:auth=none" --extra-model-route "claude-deepseek-v4.1-flash=https://opencode.ai/zen/v1:chat:deepseek-v4.1-flash-free:auth=none"
          
          [env: HEADROOM_PROXY_EXTRA_MODEL_ROUTES=]

      --advertise-model <ADVERTISED_MODELS>
          Model IDs to advertise in `GET /v1/models` gateway discovery WITHOUT routing them: requests for these IDs keep falling through to the catch-all forwarder (full compression pipeline, caller's own credentials). Use it for subscription/passthrough models that must appear in discovery (Claude Desktop validates an explicit model list against discovery output) but must not take the routed path. Can be given multiple times or as a comma-separated list in `HEADROOM_PROXY_ADVERTISED_MODELS`. Only `claude*`/`anthropic*` IDs are listed (other clients ignore the rest); IDs already covered by a route are not duplicated.
          
          Example: --advertise-model claude-sonnet-5-5 --advertise-model claude-opus-4-6
          
          [env: HEADROOM_PROXY_ADVERTISED_MODELS=]

      --codex-auth-file <CODEX_AUTH_FILE>
          Path to a Codex auth JSON file (default: ~/.codex/auth.json). When set and the file exists, the proxy reads the access_token and uses it as a Bearer token for OpenAI upstream requests. The token is re-read from disk on each request so Codex's refresh cycle is picked up without proxy restarts.
          
          Source priority: CLI flag → `HEADROOM_PROXY_CODEX_AUTH_FILE` env var → default (`~/.codex/auth.json` if it exists, None otherwise).
          
          [env: HEADROOM_PROXY_CODEX_AUTH_FILE=]

      --mode <MODE>
          Proxy run mode: "cache" (prioritize provider prefix cache stability, the default) or "token" (prioritize compression). Aliases like "token_headroom", "cost_savings" are normalized automatically
          
          [env: HEADROOM_MODE=]
          [default: cache]

      --provider-name <PROVIDER_NAME>
          Display name for the OpenAI-compatible upstream shown on the dashboard and in `/stats` (e.g. 'OpenRouter'). Overrides hostname detection from the configured upstream URL. Internal routing and pricing are unaffected. Port of upstream `--provider-name`
          
          [env: HEADROOM_PROVIDER_NAME=]

      --output-shaper
          Master switch for output-token shaping. When enabled, the proxy appends verbosity steering to system prompts
          
          [env: HEADROOM_OUTPUT_SHAPER=]

      --output-holdout <OUTPUT_HOLDOUT>
          Share of conversations, 0-1, the output shaper leaves unsteered as the A/B control for the output-savings ledger. Assignment is per conversation, so no conversation's system prompt changes mid-session. 0 steers every conversation
          
          [env: HEADROOM_OUTPUT_HOLDOUT=]
          [default: 0]

      --verbosity-level <VERBOSITY_LEVEL>
          Verbosity steering level 0-4. 0 = off, 1 = skip preamble, 2 = no restating context, 3 = conclusions only (default), 4 = minimum tokens. Applies only with `--output-shaper true`
          
          [env: HEADROOM_VERBOSITY_LEVEL=]
          [default: 3]

      --cache <CACHE_ENABLED>
          Enable semantic response caching. When `true`, identical non-streaming requests are served from an in-memory LRU cache instead of hitting upstream. Cache keys hash `{model, messages, system, tools, ...}` with `cache_control` annotations stripped so moved breakpoints don't fragment keys.
          
          Source priority: CLI flag → `HEADROOM_PROXY_CACHE_ENABLED` env var → default (`true`).
          
          [env: HEADROOM_PROXY_CACHE_ENABLED=]
          [default: true]
          [possible values: true, false]

      --cache-ttl <CACHE_TTL_SECONDS>
          TTL for cached responses in seconds. Entries older than this are evicted on access
          
          [env: HEADROOM_PROXY_CACHE_TTL=]
          [default: 3600]

      --cache-max-entries <CACHE_MAX_ENTRIES>
          Maximum number of entries in the semantic response cache. Older entries are evicted LRU when the limit is reached
          
          [env: HEADROOM_PROXY_CACHE_MAX_ENTRIES=]
          [default: 1000]

      --ccr-inject-tool <CCR_INJECT_TOOL>
          CCR: inject the `headroom_retrieve` tool definition into outgoing LLM requests. Default `true`
          
          [env: HEADROOM_CCR_INJECT_TOOL=]
          [default: true]
          [possible values: true, false]

      --ccr-handle-responses <CCR_HANDLE_RESPONSES>
          CCR: auto-handle `headroom_retrieve` tool calls server-side (retrieve context and continue the conversation). Default `true`
          
          [env: HEADROOM_CCR_HANDLE_RESPONSES=]
          [default: true]
          [possible values: true, false]

      --orphan-turn-continuation <ORPHAN_TURN_CONTINUATION>
          Orphan-turn continuation: a routed Responses turn (Spark) that stops text-only on a message the model labelled `phase: commentary` (a preamble to a tool call) gets one extra upstream round with a nudge, so the client sees the turn complete instead of a bare end_turn. Turns without that label never trigger. Default `true`
          
          [env: HEADROOM_ORPHAN_TURN_CONTINUATION=]
          [default: true]
          [possible values: true, false]

      --ccr-max-retrieval-rounds <CCR_MAX_RETRIEVAL_ROUNDS>
          CCR: max rounds of retrieve-continue per response. Default `8`
          
          [env: HEADROOM_CCR_MAX_RETRIEVAL_ROUNDS=]
          [default: 8]

      --retry <RETRY_ENABLED>
          Retry upstream requests on transient errors (429, 5xx). Default `true`
          
          [env: HEADROOM_RETRY_ENABLED=]
          [default: true]
          [possible values: true, false]

      --retry-max-attempts <RETRY_MAX_ATTEMPTS>
          Max retry attempts per upstream call. Default `3`
          
          [env: HEADROOM_RETRY_MAX_ATTEMPTS=]
          [default: 3]

      --retry-zen-hold <RETRY_ZEN_HOLD_ENABLED>
          Hold a Zen (opencode.ai) 429 past the fast retry budget instead of returning it. Default `true`.
          
          A Zen 429 kills the Claude Code turn (and its subagents) the moment it arrives, but it is also the signal `zen-rotate-watch.sh` rotates the VPN exit on (cooldown 120s, drain up to 90s). With the hold on, the proxy waits — bounded by `--retry-zen-hold-budget-ms` — so the turn lands on the fresh exit instead of dying before the rotation.
          
          [env: HEADROOM_RETRY_ZEN_HOLD=]
          [default: true]
          [possible values: true, false]

      --retry-zen-hold-budget-ms <RETRY_ZEN_HOLD_BUDGET_MS>
          Max time (ms) a Zen 429 is held while the VPN exit rotates before the proxy gives up and returns it. Default `0`: no limit, hold until Zen answers something other than 429.
          
          A returned 429 kills the Claude Code turn and every subagent under it, so a bounded hold only helps when the bound is never reached. The old 150s default (watcher cooldown 120s + drain + margin) ran out five times on 2026-09-14 while Zen stayed limited past one rotation. A client that stops waiting closes the connection, which drops the hold, so an unbounded hold cannot outlive its request. Set a positive value to restore the bounded behaviour; to skip the hold entirely use `--retry-zen-hold false`.
          
          [env: HEADROOM_RETRY_ZEN_HOLD_BUDGET_MS=]
          [default: 0]

      --retry-zen-max-inflight <RETRY_ZEN_MAX_INFLIGHT>
          Max concurrent Zen (opencode.ai) sends. Default `10`. `0` disables.
          
          Zen 429s arrive in herds: 2026-09-14 saw 40 parallel 429s in one hour and a 7-wide subagent burst that truncated every turn in the same millisecond. Turns past the cap wait (bounded by `--retry-max-delay-ms`, then proceed without a slot) instead of firing into an upstream that is already shedding load.
          
          [env: HEADROOM_RETRY_ZEN_MAX_INFLIGHT=]
          [default: 10]

      --retry-zen-transport-hold-ms <RETRY_ZEN_TRANSPORT_HOLD_MS>
          Max time (ms) a Zen turn keeps trying once every egress lane has failed to connect. Default `60000`. `0` returns the 503 at once.
          
          A connect failure sends nothing, so the turn moves to another lane at once. Only when the lanes it tried all fail does it pause here, with capped backoff, instead of returning the 503 that ends a Claude Code agent. The 2026-09-25..29 logs show a single lane down for minutes while the others kept answering.
          
          [env: HEADROOM_RETRY_ZEN_TRANSPORT_HOLD_MS=]
          [default: 60000]

      --retry-zen-overload-hold-ms <RETRY_ZEN_OVERLOAD_HOLD_MS>
          Max time (ms) a Zen turn keeps trying while Zen answers 5xx. Default `180000`. `0` returns the error once the fast attempts are spent.
          
          Zen answers `503 service_overloaded` ("the backend is temporarily overloaded") and now and then a bare 500 while the model behind it is short of capacity. That is not a lane fault, so no lane move helps: the turn pauses in capped backoff and re-sends. 2026-09-30 00:03-00:06 +04: 19 Spark turns died in one three-minute episode with only the fast attempts to their name.
          
          [env: HEADROOM_RETRY_ZEN_OVERLOAD_HOLD_MS=]
          [default: 180000]

      --retry-overload-max-attempts <RETRY_OVERLOAD_MAX_ATTEMPTS>
          Attempts for a 200 response whose SSE body opens with an error event. Default `6`.
          
          Anthropic reports overload inside the body when the client asked for a stream, and those outages run far longer than a transport blip: across 77 turns the proxy gave up on, the bursts lasted 27 to 245 seconds. At three attempts the loop waits about 3 seconds and clears 21% of them. Six waits about 31 seconds and clears 69%, which is where the curve bends — a seventh attempt doubles the wait for five more points.
          
          Retrying here is free of duplication risk: the error is the *first* event, so nothing has been forwarded and the bytes are still ours.
          
          [env: HEADROOM_RETRY_OVERLOAD_MAX_ATTEMPTS=]
          [default: 6]

      --retry-stream-hold-bytes <RETRY_STREAM_HOLD_BYTES>
          Bytes of a streamed response held back before it counts as committed. Default `2048`. `0` disables the mid-stream retry.
          
          A body that dies mid-stream cannot be re-sent blind: across 18 observed drops the parser had a content block open every time, 1 to 20 output tokens in, so a second attempt would splice two generations together. Holding the opening bytes keeps the response uncommitted long enough to start over instead.
          
          The trade is time to first paint: this much of every stream arrives in one burst rather than token by token. Raise it to cover later drops, lower it to hand the first token over sooner.
          
          2 KiB was the first figure and it was too small — a drop at 2279 bytes truncated a turn, and the observed drop points run 641, 1129, 2122, 2279. The raise to 8 KiB was recorded in `docs/tls-record-corruption-wsl2.md` but only ever passed on the command line, so it reverted the moment the proxy was started without the flag — which is how it was back at 2048 on 2026-08-26 while the same corruption was live. The default is the fix; a figure that has to be remembered is not one.
          
          [env: HEADROOM_RETRY_STREAM_HOLD_BYTES=]
          [default: 8192]

      --retry-base-delay-ms <RETRY_BASE_DELAY_MS>
          Base delay for exponential backoff in milliseconds. Default `1000`
          
          [env: HEADROOM_RETRY_BASE_DELAY_MS=]
          [default: 1000]

      --retry-max-delay-ms <RETRY_MAX_DELAY_MS>
          Ceiling on backoff delay in milliseconds. Default `30000`
          
          [env: HEADROOM_RETRY_MAX_DELAY_MS=]
          [default: 30000]

      --cost-tracking <COST_TRACKING_ENABLED>
          Enable cost tracking for upstream requests. Default `true`
          
          [env: HEADROOM_COST_TRACKING_ENABLED=]
          [default: true]
          [possible values: true, false]

      --budget-limit-usd <BUDGET_LIMIT_USD>
          Budget limit in USD. `None` (no flag) = unlimited
          
          [env: HEADROOM_BUDGET_LIMIT_USD=]

      --budget-period <BUDGET_PERIOD>
          Budget aggregation period: "hourly", "daily", or "monthly". Default "daily"
          
          [env: HEADROOM_BUDGET_PERIOD=]
          [default: daily]

      --fleet-lead-reserve-pct <FLEET_LEAD_RESERVE_PCT>
          Percentage of the request/token rate helpers cannot spend, so the lead keeps headroom. Applies only to requests carrying `x-headroom-fleet-id` with a role other than `lead`. 0 disables
          
          [env: HEADROOM_FLEET_LEAD_RESERVE_PCT=]
          [default: 20]

      --fleet-monitor <FLEET_MONITOR>
          Gateway tool-call monitor for fleet traffic: a rule hit pauses the whole fleet until an operator resumes it. Only requests carrying `x-headroom-fleet-id` are ever inspected
          
          [env: HEADROOM_FLEET_MONITOR=]
          [default: true]
          [possible values: true, false]

      --fleet-monitor-log-only <FLEET_MONITOR_LOG_ONLY>
          Log fleet monitor hits (`fleet_monitor_would_block`, once per tool call) instead of blocking and pausing the fleet
          
          [env: HEADROOM_FLEET_MONITOR_LOG_ONLY=]
          [default: false]
          [possible values: true, false]

      --fleet-from-claude-headers <FLEET_FROM_CLAUDE_HEADERS>
          Treat every Claude Code session as a fleet: the session id names the fleet, a subagent or teammate is a `helper`, the main thread is the `lead`. Requests that already carry `x-headroom-fleet-id` keep theirs
          
          [env: HEADROOM_FLEET_FROM_CLAUDE_HEADERS=]
          [default: false]
          [possible values: true, false]

      --min-tokens-to-crush <MIN_TOKENS_TO_CRUSH>
          Minimum token count before a message is eligible for compression.
          
          NO-OP: SmartCrusher has no such setting, and the live zone gates on per-type byte thresholds (512) instead. Mapping 200 tokens onto them would stop compressing blocks that compress today — see ideas/implemented/dead-crush-flags.md. Kept so existing flag files keep parsing.
          
          [env: HEADROOM_MIN_TOKENS_TO_CRUSH=]
          [default: 200]

      --max-items-after-crush <MAX_ITEMS_AFTER_CRUSH>
          Max items to retain after SmartCrusher processing.
          
          Read once at startup, before the first request builds the crusher.
          
          [env: HEADROOM_MAX_ITEMS_AFTER_CRUSH=]
          [default: 15]

      --savings-profile <SAVINGS_PROFILE>
          Compression savings profile name
          
          [env: HEADROOM_SAVINGS_PROFILE=]
          [default: balanced]

      --target-ratio <TARGET_RATIO>
          Target compression ratio (0.0 = auto)
          
          [env: HEADROOM_TARGET_RATIO=]
          [default: 0]

      --code-aware <CODE_AWARE_ENABLED>
          Enable code-aware compressor for source code.
          
          Default off upstream (conservative rollout): the arm predates the flag and the library default stays on to preserve historical dispatch, but a default-config proxy boots with it OFF until the operator opts in. Our deployment pins `--code-aware true` (see `contrib/headroom-flags.sh`) to keep the measured behavior.
          
          [env: HEADROOM_CODE_AWARE_ENABLED=]
          [default: false]
          [possible values: true, false]

      --disable-kompress <DISABLE_KOMPRESS>
          Disable the Kompress ML compressor entirely. Overrides `--enable-kompress`
          
          [env: HEADROOM_DISABLE_KOMPRESS=]
          [default: false]
          [possible values: true, false]

      --disable-kompress-fallback <DISABLE_KOMPRESS_FALLBACK>
          When Kompress is disabled, route fall-through to passthrough.
          
          NO-OP: the live-zone dispatcher has no Kompress fallback. With Kompress off, plain text always passes through, which is what `true` selects in Python.
          
          [env: HEADROOM_DISABLE_KOMPRESS_FALLBACK=]
          [default: true]
          [possible values: true, false]

      --disable-kompress-anthropic <DISABLE_KOMPRESS_ANTHROPIC>
          Disable Kompress for Anthropic provider only. Can only turn Kompress off; it never enables Kompress on its own
          
          [env: HEADROOM_DISABLE_KOMPRESS_ANTHROPIC=]
          [default: false]
          [possible values: true, false]

      --disable-kompress-openai <DISABLE_KOMPRESS_OPENAI>
          Disable Kompress for OpenAI provider only (Chat Completions and Responses). Can only turn Kompress off
          
          [env: HEADROOM_DISABLE_KOMPRESS_OPENAI=]
          [default: false]
          [possible values: true, false]

      --force-kompress-all <FORCE_KOMPRESS_ALL>
          Force all compressible content through Kompress.
          
          NO-OP: not implemented on the Rust side. See ideas/kompress-enable-ab.md, where it is the forced arm.
          
          [env: HEADROOM_FORCE_KOMPRESS_ALL=]
          [default: false]
          [possible values: true, false]

      --image-optimize <IMAGE_OPTIMIZE>
          Enable image token optimization
          
          [env: HEADROOM_IMAGE_OPTIMIZE=]
          [default: true]
          [possible values: true, false]

      --smart-crusher-compaction <SMART_CRUSHER_WITH_COMPACTION>
          Enable SmartCrusher compaction step
          
          [env: HEADROOM_SMART_CRUSHER_WITH_COMPACTION=]
          [default: true]
          [possible values: true, false]

      --compress-user-messages <COMPRESS_USER_MESSAGES>
          Gate compression of user-role messages.
          
          **Not wired. Setting this changes nothing.** Verified 2026-08-17: the field is read only by the `agent-savings` CLI subcommand, never on a serving path. `content_router::Config` carries a field of the same name that only a `SavingsProfile` ever writes and nothing reads, and `live_zone::DispatchConfig` declares one that is neither read nor written. `skip_user_messages`, which the doc comments say this overrides, is itself only declared and defaulted.
          
          [env: HEADROOM_COMPRESS_USER_MESSAGES=]
          [default: true]

      --compress-system-messages <COMPRESS_SYSTEM_MESSAGES>
          Gate compression of system-role messages.
          
          **Not wired. Setting this changes nothing.** Same three dead layers as `compress_user_messages` above.
          
          [env: HEADROOM_COMPRESS_SYSTEM_MESSAGES=]
          [default: true]

      --protect-recent <PROTECT_RECENT>
          Number of most recent messages to protect from compression.
          
          **Not wired. Setting this changes nothing.** Accepted so the `agent-savings` profile exports (`2`, `4`, `0`) parse; as a bool it refused them and the proxy would not start. Python reads it as an int.
          
          [env: HEADROOM_PROTECT_RECENT=]

      --protect-analysis-context <PROTECT_ANALYSIS_CONTEXT>
          Protect analysis context from compression
          
          [env: HEADROOM_PROTECT_ANALYSIS_CONTEXT=]
          [default: false]

      --accuracy-guard <ACCURACY_GUARD>
          Accuracy guard string for compression safety
          
          [env: HEADROOM_ACCURACY_GUARD=]
          [default: ""]

      --lossless <LOSSLESS>
          Enable lossless-only compression mode
          
          [env: HEADROOM_LOSSLESS=]
          [default: false]
          [possible values: true, false]

      --ccr-inject-marker <CCR_INJECT_MARKER>
          CCR: inject retrieval markers into compressed output
          
          [env: HEADROOM_CCR_INJECT_MARKER=]
          [default: true]
          [possible values: true, false]

      --exclude-tools <EXCLUDE_TOOLS>
          Comma-separated tool names to exclude from compression.
          
          Defaults to Python's `DEFAULT_EXCLUDE_TOOLS`: file and search results are what the model is most likely to need verbatim, and the `all_messages` path compresses without storing an original to retrieve, so a summarized file read cannot be undone. Pass `--exclude-tools ""` to compress them anyway.
          
          Honored on all three live-zone paths — Anthropic `/v1/messages`, OpenAI Chat Completions, and OpenAI Responses (FINDING-017 fixed): an excluded tool's output never reaches a lossy compressor (verbatim/byte-exact members pass through untouched, others get the reversible lossless fold only).
          
          [env: HEADROOM_EXCLUDE_TOOLS=]
          [default: Read,Glob,Grep,Write,Edit,WebSearch,WebFetch,view,read_file,Skill,headroom_retrieve,caveman_retrieve]

      --protect-tool-results <PROTECT_TOOL_RESULTS>
          Comma-separated tool names whose results must not be lossy-compressed
          
          [env: HEADROOM_PROTECT_TOOL_RESULTS=]
          [default: ""]

      --read-lifecycle <READ_LIFECYCLE>
          Enable read lifecycle tracking.
          
          NO-OP (2026-09-14, FINDING-019): nothing on the live proxy path reads this — `ReadLifecycleManager::apply` runs only inside `cold_recompact_messages` (cold-prefix fork, always-on, ignores the flag) and `classify()` for retrieval-time stale warnings. Wiring the flag into the Anthropic handler like Python does (content_router.py pre-process) changes forwarded bytes and needs an A/B, not a silent change. Kept declared so existing flag files keep parsing.
          
          [env: HEADROOM_READ_LIFECYCLE=]
          [default: false]
          [possible values: true, false]

      --read-maturation <READ_MATURATION>
          Enable read maturation (hold fresh reads verbatim, mature when quiet).
          
          NO-OP (2026-09-14, FINDING-019): `ReadMaturationManager` has zero proxy callers — the Python handler wiring (anthropic.py:2290) was never ported. Same status as `--read-lifecycle` above: kept declared for flag-file compat, wiring needs an A/B first.
          
          [env: HEADROOM_READ_MATURATION=]
          [default: false]
          [possible values: true, false]

      --stateless <STATELESS>
          Stateless mode: disable filesystem writes
          
          [env: HEADROOM_STATELESS=]
          [default: false]
          [possible values: true, false]

      --proxy-token <PROXY_TOKEN>
          Proxy auth token for inbound requests
          
          [env: HEADROOM_PROXY_TOKEN]

      --offline <OFFLINE>
          Offline mode: disable all outbound network egress
          
          [env: HEADROOM_OFFLINE=]
          [default: false]
          [possible values: true, false]

      --anthropic-pre-upstream-concurrency <ANTHROPIC_PRE_UPSTREAM_CONCURRENCY>
          Pre-upstream concurrency limit (semaphore)
          
          [env: HEADROOM_ANTHROPIC_PRE_UPSTREAM_CONCURRENCY=]
          [default: 1000]

      --compression-max-workers <COMPRESSION_MAX_WORKERS>
          Compression worker threadpool size
          
          [env: HEADROOM_COMPRESSION_MAX_WORKERS=]
          [default: 4]

      --foundry-base-url <FOUNDRY_BASE_URL>
          Azure AI Foundry upstream base URL for `/anthropic/v1/messages` requests (e.g. `https://{resource}.services.ai.azure.com/anthropic`). Matches the Python proxy's `ANTHROPIC_FOUNDRY_BASE_URL` handling (`headroom/providers/registry.py::resolve_api_overrides`). When unset, falls back to derivation from `--foundry-resource`, then to `--upstream`.
          
          Source priority: CLI flag → `ANTHROPIC_FOUNDRY_BASE_URL` env var → derived from `--foundry-resource` → none.
          
          [env: ANTHROPIC_FOUNDRY_BASE_URL=]

      --foundry-resource <FOUNDRY_RESOURCE>
          Azure AI Foundry resource name. When `--foundry-base-url` is unset, the Foundry upstream is derived as `https://{resource}.services.ai.azure.com/anthropic` — the same derivation Claude Code performs internally and that the Python side implements in `headroom/cli/wrap.py::_foundry_upstream_url`.
          
          Source priority: CLI flag → `ANTHROPIC_FOUNDRY_RESOURCE` env var → none.
          
          [env: ANTHROPIC_FOUNDRY_RESOURCE=]

      --stats <STATS>
          Native savings stats: record per-request savings/cost telemetry and serve `/stats`, `/stats/timeseries`, `/stats/events`, and `/dashboard`. When disabled, nothing is recorded and those paths fall through to the catch-all forwarder (i.e. they reach the upstream, matching the pre-feature behaviour).
          
          Source priority: CLI flag → `HEADROOM_PROXY_STATS` env var → default (`false`).
          
          [env: HEADROOM_PROXY_STATS=]
          [default: false]
          [possible values: true, false]

      --stats-path <STATS_PATH>
          Where the savings ledger persists its state. When unset, the proxy uses `$HEADROOM_WORKSPACE_DIR/native_stats.json` when that env var is set (how the Python proxy resolves its workspace), else `~/.headroom/native_stats.json`; if no home directory can be resolved, stats stay in-memory (logged).
          
          Source priority: CLI flag → `HEADROOM_PROXY_STATS_PATH` env var → workspace-derived default.
          
          [env: HEADROOM_PROXY_STATS_PATH=]

  -h, --help
          Print help (see a summary with '-h')

  -V, --version
          Print version
```
