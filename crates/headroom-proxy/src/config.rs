//! Configuration for the proxy: CLI flags + env vars.

use clap::{Parser, ValueEnum};
use headroom_core::rollout::{
    Feature, RolloutChannel, RolloutSnapshot, feature_names, split_feature_names,
};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::time::Duration;
use url::Url;

/// Compression mode policy for the `/v1/messages` endpoint.
///
/// Drives whether `compress_anthropic_request` does any work. `off` is
/// byte-faithful passthrough; `live_zone` routes the request through
/// the headroom-core live-zone dispatcher, which compresses only the
/// live-zone blocks (latest user message, latest tool/function/shell/
/// patch outputs) via the per-content-type compressor table.
///
/// We do NOT add an `icm` mode (the deleted code path) or a
/// `passthrough` alias for `off` — those names are misleading. The
/// only legal values are `off` (compression disabled) and `live_zone`
/// (compress only the live-zone blocks).
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
#[clap(rename_all = "snake_case")]
pub enum CompressionMode {
    /// Compression disabled. Body forwards byte-equal to upstream.
    /// This is the default.
    Off,
    /// Compress only live-zone blocks (latest user message,
    /// latest tool/function/shell/patch outputs) via the
    /// headroom-core live-zone dispatcher's per-content-type
    /// compressors.
    LiveZone,
    /// Compress compressible blocks across ALL user messages, not just
    /// the latest. Deterministic per-content compression keeps identical
    /// content → identical bytes on every turn, so Anthropic's prompt
    /// cache forms over the compressed history (stable, no cascade).
    /// This is the subscription-savings mode (cuts cache_creation and
    /// the per-turn cache_read of compressed history).
    AllMessages,
}

/// Policy for stripping internal `x-headroom-*` headers from upstream-bound
/// requests (PR-A5, fixes P5-49).
///
/// When `enabled` (default), every header whose name starts with
/// `x-headroom-` is dropped before the upstream call. Stops fingerprinting
/// of the proxy via subscription-revocation flags (`x-headroom-bypass`,
/// `x-headroom-mode`, etc.) and prevents leakage of internal user-id /
/// stack / base-url headers.
///
/// When `disabled`, internal headers are forwarded verbatim. This is an
/// explicit operator opt-in for diagnostic shadow tracing — NOT a fallback.
/// Document the trade-off in `docs/configuration.md` before flipping this.
///
/// Source priority: CLI flag → `HEADROOM_PROXY_STRIP_INTERNAL_HEADERS`
/// env var → default (`enabled`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
#[clap(rename_all = "snake_case")]
pub enum StripInternalHeaders {
    /// Strip every `x-headroom-*` header from upstream-bound requests.
    /// Default. Operationally safe.
    Enabled,
    /// Forward `x-headroom-*` to upstream verbatim. Diagnostic-only;
    /// exposes internal flags to the upstream and reveals the proxy.
    Disabled,
}

impl StripInternalHeaders {
    /// Stable snake_case name suitable for log fields.
    pub fn as_str(self) -> &'static str {
        match self {
            StripInternalHeaders::Enabled => "enabled",
            StripInternalHeaders::Disabled => "disabled",
        }
    }

    /// Convenience: is the strip switched on?
    pub fn is_enabled(self) -> bool {
        matches!(self, StripInternalHeaders::Enabled)
    }
}

/// Policy for automatically deriving `frozen_message_count` from the
/// customer's `cache_control` markers (PR-A4).
///
/// When `enabled` (default), the live-zone dispatcher will walk
/// `messages[*].content[*].cache_control` and bump the floor below
/// which compression is forbidden. When `disabled`, the floor stays
/// at 0 regardless of markers — Phase B's dispatcher will then treat
/// every message as live-zone, which is dangerous in production but
/// useful for benchmarking the cache-control machinery.
///
/// `system` and `tools[*]` markers never bump `frozen_count` because
/// those fields are *always* part of the cache hot zone (invariant I2);
/// they're guaranteed-immutable independently of marker placement.
///
/// Source priority: CLI flag → `HEADROOM_PROXY_CACHE_CONTROL_AUTO_FROZEN`
/// env var → default (`enabled`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
#[clap(rename_all = "snake_case")]
pub enum CacheControlAutoFrozen {
    /// Walk customer `cache_control` markers and derive
    /// `frozen_message_count` automatically. Default.
    Enabled,
    /// Ignore customer `cache_control` markers when deriving
    /// `frozen_message_count`; the function returns 0 regardless of
    /// what the body contains. Intended for benchmarking and the
    /// "no automatic floor" testing path; not for production use.
    Disabled,
}

impl CacheControlAutoFrozen {
    /// Stable snake_case name suitable for log fields. Mirrors
    /// `CompressionMode::as_str` so the two policy fields render
    /// identically in JSON tracing output.
    pub fn as_str(self) -> &'static str {
        match self {
            CacheControlAutoFrozen::Enabled => "enabled",
            CacheControlAutoFrozen::Disabled => "disabled",
        }
    }

    /// Convenience: is the auto-frozen derivation switched on? Most
    /// callers want the boolean rather than pattern-matching on the
    /// enum.
    pub fn is_enabled(self) -> bool {
        matches!(self, CacheControlAutoFrozen::Enabled)
    }
}

/// Phase F PR-F2.1: feature flag for the per-auth-mode
/// `CompressionPolicy` enforcement.
///
/// `enabled` (default, from c5/5 onward): the policy struct's
/// per-mode values take effect. For Subscription specifically, the
/// cache aligner is skipped and the dispatcher gates on
/// `policy.live_zone_compression_enabled()` (a no-op in F2.1 since
/// that helper currently always returns `true`, but kept as a hook
/// so F2.2 can flip without touching call sites).
///
/// `disabled`: the proxy still classifies `auth_mode` and derives a
/// `CompressionPolicy` for telemetry, but every dispatcher and
/// transform behaves as if the mode were `Payg` — bit-for-bit the
/// pre-F2.1 behaviour. Operators can flip back to this for rollback
/// if F2.1 surfaces a subscription regression — instant if config is
/// hot-reloaded, redeploy otherwise.
///
/// Source priority: CLI flag →
/// `HEADROOM_PROXY_AUTH_MODE_POLICY_ENFORCEMENT` env var →
/// default (`enabled`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
#[clap(rename_all = "snake_case")]
pub enum AuthModePolicyEnforcement {
    /// Per-mode policy IS enforced. Subscription users see no
    /// cache_aligner; the dispatcher reads
    /// `policy.live_zone_compression_enabled()`. Default.
    Enabled,
    /// Per-mode policy IS NOT enforced. Every mode runs the PAYG
    /// pipeline, identical to pre-F2.1 behaviour. Rollback opt-out.
    Disabled,
}

impl AuthModePolicyEnforcement {
    pub fn as_str(self) -> &'static str {
        match self {
            AuthModePolicyEnforcement::Enabled => "enabled",
            AuthModePolicyEnforcement::Disabled => "disabled",
        }
    }

    pub fn is_enabled(self) -> bool {
        matches!(self, AuthModePolicyEnforcement::Enabled)
    }
}

impl CompressionMode {
    /// Stable snake_case name suitable for log fields. Avoids relying
    /// on `Debug` (which renders `Off`/`LiveZone`) or `Display`
    /// (which we don't implement to keep `ValueEnum` the single
    /// source of truth for stringification).
    pub fn as_str(self) -> &'static str {
        match self {
            CompressionMode::Off => "off",
            CompressionMode::LiveZone => "live_zone",
            CompressionMode::AllMessages => "all_messages",
        }
    }
}

/// Session-sticky provider beta headers (parity port of the Python
/// proxy's `HEADROOM_BETA_HEADER_STICKY`; see
/// `cache_stabilization::beta_sticky`).
///
/// When `enabled` (default), the proxy unions each request's
/// `anthropic-beta` / `openai-beta` tokens with the tokens previously
/// seen for the same conversation and forwards the union, so a client
/// dropping a beta token mid-conversation doesn't rotate the upstream
/// prefix-cache key.
///
/// When `disabled`, the client header is forwarded verbatim and no
/// per-session token state is kept. Diagnostic operator opt-in — NOT
/// a fallback per realignment build constraint #4.
///
/// Source priority: CLI flag → `HEADROOM_PROXY_BETA_HEADER_STICKY`
/// env var → default (`enabled`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
#[clap(rename_all = "snake_case")]
pub enum BetaHeaderSticky {
    /// Union beta tokens per conversation and forward the union.
    /// Default. Matches the Python proxy's default behaviour.
    Enabled,
    /// Forward the client's beta header verbatim; keep no state.
    /// Diagnostic-only.
    Disabled,
}

impl BetaHeaderSticky {
    /// Stable snake_case name suitable for log fields.
    pub fn as_str(self) -> &'static str {
        match self {
            BetaHeaderSticky::Enabled => "enabled",
            BetaHeaderSticky::Disabled => "disabled",
        }
    }

    /// Convenience: is the sticky union switched on?
    pub fn is_enabled(self) -> bool {
        matches!(self, BetaHeaderSticky::Enabled)
    }
}

#[derive(Debug, Clone, Parser)]
#[command(
    name = "headroom-proxy",
    version,
    about = "Headroom transparent reverse proxy"
)]
pub struct CliArgs {
    /// Runtime rollout channel that bounds which managed features may run.
    ///
    /// `stable` admits only features that have completed bake time. `beta` and
    /// `canary` admit progressively newer features. `dev` is for local work.
    /// Explicit feature requests still cannot cross this boundary unless the
    /// unsafe override is set.
    #[arg(
        long = "rollout-channel",
        env = "HEADROOM_ROLLOUT_CHANNEL",
        default_value = "stable",
        value_parser = parse_rollout_channel,
    )]
    pub rollout_channel: String,

    /// Comma-separated rollout features to request explicitly.
    #[arg(
        long = "features",
        env = "HEADROOM_FEATURES",
        default_value = "",
        value_parser = parse_rollout_features,
    )]
    pub features: String,

    /// Comma-separated rollout features to force off. Disable wins over defaults
    /// and explicit enable requests.
    #[arg(
        long = "disable-features",
        env = "HEADROOM_DISABLE_FEATURES",
        default_value = "",
        value_parser = parse_rollout_features,
    )]
    pub disable_features: String,

    /// Break-glass override that allows unstable features below their channel.
    /// Intended only for emergency mitigation and should be visible in logs.
    #[arg(
        long = "unsafe-allow-unstable-features",
        env = "HEADROOM_UNSAFE_ALLOW_UNSTABLE_FEATURES",
        default_value_t = false,
        action = clap::ArgAction::Set,
    )]
    pub unsafe_allow_unstable_features: bool,

    /// Address the proxy listens on (e.g. 127.0.0.1:8787). A non-loopback
    /// address, `0.0.0.0` included, needs HEADROOM_PROXY_TOKEN or
    /// HEADROOM_ALLOW_UNAUTHENTICATED_BIND=1.
    #[arg(long, env = "HEADROOM_PROXY_LISTEN", default_value = "127.0.0.1:8787")]
    pub listen: SocketAddr,

    /// Serve on a Unix domain socket instead of --listen (POSIX only).
    /// Lets a client keep a first-party base URL while its traffic still
    /// reaches Headroom. When set, the TCP listen address is not bound.
    #[arg(long, env = "HEADROOM_PROXY_UDS")]
    pub uds: Option<std::path::PathBuf>,

    /// Restrict the Prometheus `/metrics` scrape endpoint to loopback
    /// clients. Default `false` to preserve existing behaviour (the
    /// endpoint is reachable from wherever the proxy is bound). Set to
    /// `true` — recommended whenever `--listen` binds a non-loopback
    /// address — so `/metrics` (token counts, per-session cache-hit
    /// rates, rate-limit gauges) is served only to `127.0.0.1` / `::1`
    /// (or a caller that passed the proxy token) and returns 404
    /// otherwise. This is defense-in-depth alongside firewalling the path.
    ///
    /// Source priority: CLI flag → `HEADROOM_PROXY_METRICS_REQUIRE_LOOPBACK`
    /// env var → default (`false`).
    #[arg(
        long = "metrics-require-loopback",
        env = "HEADROOM_PROXY_METRICS_REQUIRE_LOOPBACK",
        default_value_t = false,
        action = clap::ArgAction::Set,
    )]
    pub metrics_require_loopback: bool,

    /// Upstream base URL the proxy forwards to (e.g. http://127.0.0.1:8788).
    /// REQUIRED — there is no default; we want operators to be explicit.
    #[arg(long, env = "HEADROOM_PROXY_UPSTREAM")]
    pub upstream: Url,

    /// End-to-end timeout for a single upstream request (long, since LLM
    /// streams may run for many minutes).
    #[arg(long, default_value = "600s", value_parser = parse_duration)]
    pub upstream_timeout: Duration,

    /// TCP/TLS connect timeout for upstream.
    #[arg(long, default_value = "10s", value_parser = parse_duration)]
    pub upstream_connect_timeout: Duration,

    /// Bound on pushing request bytes upstream before the send is
    /// abandoned and the request fails over to a fresh connection.
    /// Port of Python `ProxyConfig.write_timeout_seconds` (upstream
    /// a507249b): sending a request and waiting for a model to think
    /// are different operations, and sharing one knob left the send
    /// effectively unbounded — a pooled socket whose peer went away
    /// stalls until the OS gives up retransmitting (~180s), under the
    /// inherited budget, so no timeout ever fired. Default 150s:
    /// carries a 15 MB body over a ~1 Mbps uplink while still firing
    /// before the OS retransmit ceiling.
    #[arg(long, default_value = "150s", value_parser = parse_duration)]
    pub upstream_write_timeout: Duration,

    /// How long an idle keepalive socket stays in the upstream pool.
    /// A pooled socket survives a VPN exit rotation as a corpse: the next
    /// turn served from it RSTs instantly. Lower shortens the corpse window
    /// after rotations at the price of more TLS handshakes fleet-wide.
    /// Default 90s (unchanged behavior); rotation-heavy setups want ~25s.
    #[arg(
        long = "pool-idle-timeout",
        env = "HEADROOM_POOL_IDLE_TIMEOUT",
        default_value = "90s",
        value_parser = parse_duration
    )]
    pub pool_idle_timeout: Duration,

    /// Optional HTTP or SOCKS5 proxy for upstream provider calls only (e.g.
    /// http://127.0.0.1:3128 or socks5h://127.0.0.1:1080). Scoped to the
    /// proxy's provider client — it does NOT set process-wide
    /// `HTTP_PROXY`/`HTTPS_PROXY`
    /// env vars, which would leak into tool executions inheriting the
    /// environment. HTTP/2 is disabled for provider clients when this is
    /// set so HTTPS provider APIs can tunnel through the proxy.
    #[arg(long, env = "HEADROOM_HTTP_PROXY")]
    pub http_proxy: Option<String>,

    /// Optional newline-separated HTTP or SOCKS5 proxy URLs used only for
    /// OpenCode Zen routed requests. Populated from the environment so proxy
    /// credentials do not appear in command-line arguments.
    #[arg(skip)]
    pub zen_http_proxy_pool: Vec<String>,

    /// Max body size for buffered cases (does NOT bound streaming bodies).
    #[arg(long, default_value = "100MB", value_parser = parse_bytes)]
    pub max_body_bytes: u64,

    /// Log level / filter (RUST_LOG-style). Default: info.
    #[arg(long, default_value = "info")]
    pub log_level: String,

    /// Rewrite the outgoing Host header to the upstream host (default).
    /// Pair with --no-rewrite-host to preserve the client-supplied Host.
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    pub rewrite_host: bool,

    /// Convenience flag matching the spec; sets rewrite_host=false when present.
    #[arg(long = "no-rewrite-host", default_value_t = false)]
    pub no_rewrite_host: bool,

    /// The upstream is the Headroom Python proxy on this machine. Non-local
    /// callers are then relayed under `Host: headroom-remote.invalid` even
    /// with `--no-rewrite-host`, and callers that presented the proxy token
    /// carry `X-Headroom-Front-Proof` (only to a loopback upstream). Leave it
    /// off for any other upstream: a generic backend then keeps the caller's
    /// public `Host` under `--no-rewrite-host` and never sees the proof.
    #[arg(
        long = "python-upstream",
        env = "HEADROOM_PROXY_PYTHON_UPSTREAM",
        default_value_t = false,
        action = clap::ArgAction::Set,
    )]
    pub python_upstream: bool,

    /// Maximum time to wait for in-flight requests to finish on shutdown.
    #[arg(long, default_value = "30s", value_parser = parse_duration)]
    pub graceful_shutdown_timeout: Duration,

    /// Enable Headroom compression on LLM-shaped requests
    /// (currently: `POST /v1/messages` for Anthropic). When off,
    /// the proxy stays a pure streaming passthrough.
    ///
    /// Off by default so existing operators get unchanged behaviour
    /// and the integration-test harness doesn't need to opt out
    /// per-test. Operators wanting to demo the compressor pass
    /// `--compression` (or set `HEADROOM_PROXY_COMPRESSION=1`).
    #[arg(
        long = "compression",
        env = "HEADROOM_PROXY_COMPRESSION",
        default_value_t = false
    )]
    pub compression: bool,

    /// Maximum body size to buffer for compression. Bodies larger
    /// than this get forwarded unchanged. Defaults to `--max-body-bytes`
    /// when unset, so operators only need to tune one knob unless
    /// they have a specific reason to cap compression separately.
    #[arg(long, value_parser = parse_bytes)]
    pub compression_max_body_bytes: Option<u64>,

    /// Compression mode policy for `/v1/messages`.
    ///
    /// `off`: byte-faithful passthrough on every request.
    /// `live_zone`: compress blocks in the user messages after the last
    /// assistant turn.
    /// `all_messages`: compress eligible blocks in every user message,
    /// deterministically, so identical content yields identical bytes
    /// wherever it sits in the history.
    ///
    /// Unset is not the same as `off`. When left unset the mode is
    /// resolved in [`Config::from_cli`]: `all_messages` if the
    /// interception path is on at all, `off` otherwise. Passing
    /// `--compression-mode off` explicitly always wins.
    ///
    /// Source priority: CLI flag → `HEADROOM_PROXY_COMPRESSION_MODE`
    /// env var → resolved default.
    #[arg(
        long = "compression-mode",
        env = "HEADROOM_PROXY_COMPRESSION_MODE",
        value_enum
    )]
    pub compression_mode: Option<CompressionMode>,

    /// Cross-turn (whole-conversation) verbatim de-dup for tool
    /// outputs. When a span in a later tool output already appeared
    /// verbatim in an earlier tool output, the later copy is replaced
    /// with a compact in-context pointer to the original
    /// (`[↑N L same as msg T: 'anchor']`, plus a `±D L` offset when the
    /// re-read was renumbered by an edit).
    /// Runs as a post-pass after the live-zone dispatcher, over the
    /// final block forms. Prefix-monotonic: appending a turn never
    /// rewrites an earlier turn's bytes, so the prompt-cache prefix
    /// stays stable. Frozen-prefix and `cache_control` blocks are
    /// reference targets only (never rewritten).
    ///
    /// Off by default — parity with the Python router's
    /// `enable_cross_turn_dedup: bool = False`.
    ///
    /// Source priority: CLI flag →
    /// `HEADROOM_PROXY_ENABLE_CROSS_TURN_DEDUP` env var → default
    /// (`false`).
    #[arg(
        long = "enable-cross-turn-dedup",
        env = "HEADROOM_PROXY_ENABLE_CROSS_TURN_DEDUP",
        default_value_t = false
    )]
    pub enable_cross_turn_dedup: bool,

    /// With `--enable-cross-turn-dedup`, also fold repeated spans in user-role
    /// text on the routed path (Spark, Codex), keeping the newest N messages
    /// verbatim. `0` (default) folds tool output only. Subagent reports, hook
    /// feedback and re-injected reminders repeat across turns like a re-read
    /// file: 9% of the user text in a 1M-token Spark session. A message that
    /// ages out of the N is rewritten on a later request, so the provider's
    /// cached prefix changes once; use it where the cache is free (Spark).
    #[arg(
        long = "cross-turn-dedup-user-text-tail",
        env = "HEADROOM_PROXY_CROSS_TURN_DEDUP_USER_TEXT_TAIL",
        default_value_t = 0
    )]
    pub cross_turn_dedup_user_text_tail: usize,

    /// Inject Anthropic-native context-editing (`context_management`) into
    /// `/v1/messages` so subscription users get the server-side context GC
    /// (`clear_tool_uses`) that Claude Code gates behind ant-only flags.
    /// Adds the `context-management-2025-06-27` beta header. Off by default.
    #[arg(long = "context-edit", env = "HEADROOM_PROXY_CONTEXT_EDIT")]
    pub context_edit: bool,

    /// `clear_tool_uses`: keep this many most-recent tool results uncleared.
    #[arg(long = "context-edit-keep-tool-uses", default_value_t = 6)]
    pub context_edit_keep_tool_uses: u64,

    /// `clear_tool_uses`: fire once input tokens exceed this trigger.
    #[arg(long = "context-edit-trigger-tokens", default_value_t = 60_000)]
    pub context_edit_trigger_tokens: u64,

    /// `clear_tool_uses`: leave conversations shorter than this many messages
    /// alone.
    ///
    /// The first clear invalidates from the oldest tool result, so it re-creates
    /// nearly the whole history however `keep` is set — measured at 109,035
    /// creation tokens against ~1,836 weighted saved per turn, about 60 turns to
    /// pay back. A conversation that ends before then paid that fee for nothing,
    /// and the median conversation is 15 turns. This gate is what keeps the
    /// short ones out of it; it does not improve the payback ratio, which is
    /// structural.
    #[arg(long = "context-edit-min-messages", default_value_t = 40)]
    pub context_edit_min_messages: usize,

    /// `clear_tool_uses`: skip the strategy entirely unless it can clear at
    /// least this many tokens. Stops a small clear from buying a full cache
    /// write; below the floor the cached prefix survives untouched.
    #[arg(long = "context-edit-clear-at-least")]
    pub context_edit_clear_at_least: Option<u64>,

    /// `clear_thinking`: keep thinking from this many most-recent assistant
    /// turns and let the server drop the rest. Must be > 0.
    ///
    /// Claude Code sends this edit itself on every request with `keep: "all"`,
    /// so setting this OVERRIDES the client's value — the whole point, since
    /// `"all"` clears nothing. Only worth it on models that bill prior turns'
    /// thinking as input (Opus 4.5, and 4.6 and later); Sonnet 4.5 and earlier
    /// stripped it for free.
    ///
    /// Measured on 8 deep bodies: `1` removes 12.2% of input tokens. Larger
    /// values save less AND invalidate more, because the newly-cleared block
    /// sits further from the tail. See `docs/context-editing-api-facts.md`.
    #[arg(long = "context-edit-keep-thinking")]
    pub context_edit_keep_thinking: Option<u64>,

    /// Tool pruning (A4): drop whole MCP servers by name (comma-separated).
    /// A tool named `mcp__<server>__<fn>` is dropped when `<server>` is listed.
    /// Deterministic + cache-safe; never touches built-in (non-MCP) tools.
    /// Off by default. Reduces cache_creation — the only bucket that counts
    /// toward subscription usage (cache reads are free per Anthropic docs).
    #[arg(long = "prune-drop-mcp", env = "HEADROOM_PROXY_PRUNE_DROP_MCP")]
    pub prune_drop_mcp: Option<String>,

    /// Tool pruning (A4): drop these exact tool names (comma-separated),
    /// built-in ones included — the gap `--prune-drop-mcp` leaves. Matching is
    /// exact, never by prefix, so the survivors are predictable.
    /// Deterministic + cache-safe; composes with `--prune-drop-mcp`, and
    /// `--prune-keep-tools` still wins over both. Off by default.
    /// Aimed at built-ins Claude Code ships but the session never calls: over
    /// 374 captured requests `ListMcpResourcesTool`, `ReadMcpResourceTool` and
    /// `ReadMcpResourceDirTool` were invoked 0 times out of 21,863 tool calls,
    /// yet whether they were present split 64% of traffic into two tools
    /// fingerprints — and each fingerprint pays its own cache_creation.
    #[arg(long = "prune-drop-tools", env = "HEADROOM_PROXY_PRUNE_DROP_TOOLS")]
    pub prune_drop_tools: Option<String>,

    /// Phase E passes to run on Anthropic `/v1/messages`
    /// (comma-separated `e1,e2,e3`). E1 sorts `tools[]`, E2 sorts
    /// schema keys, E3 auto-places `cache_control`. Default runs all
    /// three; empty disables every Anthropic pass. A pass listed for
    /// a path it never runs on (e.g. `e4` here) is inert.
    ///
    /// Source priority: CLI flag →
    /// `HEADROOM_PROXY_PHASE_E_ANTHROPIC_PASSES` env var → default.
    #[arg(
        long = "phase-e-anthropic-passes",
        env = "HEADROOM_PROXY_PHASE_E_ANTHROPIC_PASSES",
        default_value = "e1,e2,e3",
        value_parser = parse_phase_e_passes,
    )]
    pub phase_e_anthropic_passes: String,

    /// Phase E passes to run on OpenAI chat completions
    /// (comma-separated `e1,e2,e4`). E1 sorts `tools[]`, E2 sorts
    /// schema keys, E4 injects `prompt_cache_key`. Default runs all
    /// three; empty disables every chat pass.
    ///
    /// Source priority: CLI flag →
    /// `HEADROOM_PROXY_PHASE_E_CHAT_PASSES` env var → default.
    #[arg(
        long = "phase-e-chat-passes",
        env = "HEADROOM_PROXY_PHASE_E_CHAT_PASSES",
        default_value = "e1,e2,e4",
        value_parser = parse_phase_e_passes,
    )]
    pub phase_e_chat_passes: String,

    /// Phase E passes to run on OpenAI responses
    /// (comma-separated `e1,e2,e4`). Same passes as chat; default
    /// runs all three; empty disables every responses pass.
    ///
    /// Source priority: CLI flag →
    /// `HEADROOM_PROXY_PHASE_E_RESPONSES_PASSES` env var → default.
    #[arg(
        long = "phase-e-responses-passes",
        env = "HEADROOM_PROXY_PHASE_E_RESPONSES_PASSES",
        default_value = "e1,e2,e4",
        value_parser = parse_phase_e_passes,
    )]
    pub phase_e_responses_passes: String,

    /// Tool pruning (A4): keep ONLY these tool names (comma-separated
    /// allowlist). When set, every tool not listed is dropped (most
    /// aggressive); takes precedence over --prune-drop-mcp. Off by default.
    #[arg(long = "prune-keep-tools", env = "HEADROOM_PROXY_PRUNE_KEEP_TOOLS")]
    pub prune_keep_tools: Option<String>,

    /// Whether to derive `frozen_message_count` from customer
    /// `cache_control` markers in the request body (PR-A4).
    ///
    /// `enabled` (default): walk `messages[*].content[*].cache_control`
    /// and bump the floor for live-zone compression so any message
    /// the customer cache-pinned is left untouched. `disabled`: skip
    /// the walk; the floor stays at 0. The off switch exists for
    /// benchmark setups that want to measure compression independent
    /// of marker placement; it is NOT recommended for production.
    ///
    /// Source priority: CLI flag → `HEADROOM_PROXY_CACHE_CONTROL_AUTO_FROZEN`
    /// env var → default (`enabled`).
    #[arg(
        long = "cache-control-auto-frozen",
        env = "HEADROOM_PROXY_CACHE_CONTROL_AUTO_FROZEN",
        value_enum,
        default_value_t = CacheControlAutoFrozen::Enabled,
    )]
    pub cache_control_auto_frozen: CacheControlAutoFrozen,

    /// Phase F PR-F2.1 c5/5: per-auth-mode `CompressionPolicy`
    /// enforcement is now ON by default. Subscription users skip
    /// CacheAligner; PAYG/OAuth keep current behaviour. Operators
    /// can flip back to `disabled` via the env var if F2.1 surfaces
    /// any subscription regression.
    ///
    /// Source priority: CLI flag →
    /// `HEADROOM_PROXY_AUTH_MODE_POLICY_ENFORCEMENT` env var →
    /// default (`enabled` from c5/5 onward).
    #[arg(
        long = "auth-mode-policy-enforcement",
        env = "HEADROOM_PROXY_AUTH_MODE_POLICY_ENFORCEMENT",
        value_enum,
        default_value_t = AuthModePolicyEnforcement::Enabled,
    )]
    pub auth_mode_policy_enforcement: AuthModePolicyEnforcement,

    /// Strip internal `x-headroom-*` headers from upstream-bound
    /// requests (PR-A5, fixes P5-49). Default `enabled`. The `disabled`
    /// path is operator opt-in for diagnostic shadow tracing only —
    /// NOT a fallback per realignment build constraint #4.
    ///
    /// Source priority: CLI flag → `HEADROOM_PROXY_STRIP_INTERNAL_HEADERS`
    /// env var → default (`enabled`).
    #[arg(
        long = "strip-internal-headers",
        env = "HEADROOM_PROXY_STRIP_INTERNAL_HEADERS",
        value_enum,
        default_value_t = StripInternalHeaders::Enabled,
    )]
    pub strip_internal_headers: StripInternalHeaders,

    /// Session-sticky provider beta headers: union `anthropic-beta` /
    /// `openai-beta` tokens per conversation so a client dropping a
    /// token mid-conversation doesn't bust the upstream prefix cache.
    /// Parity port of the Python proxy's `SessionBetaTracker` (PR-A6).
    /// Default `enabled`; `disabled` is a diagnostic operator opt-in.
    ///
    /// Active only when the compression interceptor is on
    /// (`--compression` / `HEADROOM_PROXY_COMPRESSION=1`): with the
    /// interceptor off the proxy is a strict byte-pipe and never
    /// mutates headers. Startup logs a warning when this is `enabled`
    /// while `--compression` is off.
    ///
    /// Source priority: CLI flag → `HEADROOM_PROXY_BETA_HEADER_STICKY`
    /// env var → default (`enabled`).
    #[arg(
        long = "beta-header-sticky",
        env = "HEADROOM_PROXY_BETA_HEADER_STICKY",
        value_enum,
        default_value_t = BetaHeaderSticky::Enabled,
    )]
    pub beta_header_sticky: BetaHeaderSticky,

    /// Phase C PR-C4: enable the `/v1/responses` SSE streaming
    /// pipeline. When `true` (default), `Accept: text/event-stream`
    /// requests on `/v1/responses` flow through the byte-level SSE
    /// framer + Responses state-machine telemetry tee that PR-C1
    /// wired into `forward_http`'s response stream. When `false`,
    /// the streaming pipeline is bypassed and the SSE response is
    /// proxied as opaque bytes (no framer, no state machine,
    /// strictly fewer logs). Bypass exists ONLY for emergency
    /// rollback of the streaming pipeline without flipping the
    /// global `--compression` switch — it is NOT a fallback path.
    ///
    /// Source priority: CLI flag → `HEADROOM_PROXY_ENABLE_RESPONSES_STREAMING`
    /// env var → default (`true`).
    #[arg(
        long = "enable-responses-streaming",
        env = "HEADROOM_PROXY_ENABLE_RESPONSES_STREAMING",
        default_value_t = true,
        action = clap::ArgAction::Set,
    )]
    pub enable_responses_streaming: bool,

    /// Phase C PR-C4: enable the `/v1/conversations*` passthrough
    /// surface. When `true` (default), the proxy mounts explicit
    /// axum routes for OpenAI's Conversations API
    /// (`POST/GET/DELETE /v1/conversations/...` and the nested
    /// `/items` paths) and forwards every request upstream
    /// byte-equal with structured-log instrumentation
    /// (`event = "conversations_passthrough_pr_c4"`). When `false`,
    /// requests still reach upstream via the catch-all but lose
    /// the per-route logging. Compression on conversation items
    /// is NOT performed in this PR — `enable_conversations_passthrough`
    /// is strictly an instrumentation switch.
    ///
    /// Source priority: CLI flag → `HEADROOM_PROXY_ENABLE_CONVERSATIONS_PASSTHROUGH`
    /// env var → default (`true`).
    #[arg(
        long = "enable-conversations-passthrough",
        env = "HEADROOM_PROXY_ENABLE_CONVERSATIONS_PASSTHROUGH",
        default_value_t = true,
        action = clap::ArgAction::Set,
    )]
    pub enable_conversations_passthrough: bool,

    /// Enable batch API routes (Google batchGenerateContent, OpenAI batch).
    /// When `false` (default), batch requests fall through to the catch-all
    /// and forward byte-equal to upstream without compression.
    #[arg(
        long = "enable-batch-api",
        env = "HEADROOM_PROXY_ENABLE_BATCH_API",
        default_value_t = false,
        action = clap::ArgAction::Set,
    )]
    pub enable_batch_api: bool,

    /// Phase D PR-D1: enable the native Bedrock InvokeModel route.
    /// When `true`, `POST /model/{model_id}/invoke` is
    /// handled by the Rust `bedrock::invoke` handler — Anthropic-shape
    /// bodies run through the live-zone compression path and the
    /// proxy re-signs the request with SigV4 before forwarding to
    /// the configured Bedrock endpoint. When `false`, the routes are
    /// not mounted and requests fall through to the catch-all
    /// (which forwards to `--upstream` byte-equal but does NOT
    /// re-sign — operators MUST run an unsigned upstream that
    /// happens to know what to do, otherwise this fails closed).
    ///
    /// Default off: the route signs every request it receives with
    /// this host's AWS credentials and does not authenticate the caller,
    /// so only enable it where every caller that can reach `--listen`
    /// may use those credentials. `--features native_bedrock` also
    /// enables it; `false` here (or `--disable-features native_bedrock`)
    /// forces it off.
    ///
    /// Source priority: CLI flag → `HEADROOM_PROXY_ENABLE_BEDROCK_NATIVE`
    /// env var → rollout (`native_bedrock`, not on by default).
    #[arg(
        long = "enable-bedrock-native",
        env = "HEADROOM_PROXY_ENABLE_BEDROCK_NATIVE",
        action = clap::ArgAction::Set,
    )]
    pub enable_bedrock_native: Option<bool>,

    /// Enable the Kompress ML prose compressor for `PlainText` blocks in the
    /// live zone. Default `false`: Kompress loads a ~261 MB ONNX model
    /// (resolved CACHE-ONLY — the proxy never downloads it), so — unlike the
    /// always-on structural compressors and the AST CodeCompressor — operators
    /// opt in. When `false`, plain-text blocks pass through untouched and the
    /// model is never loaded. Mirrors the Python reference's `enable_kompress`.
    ///
    /// Source priority: CLI flag → `HEADROOM_PROXY_ENABLE_KOMPRESS`
    /// env var → default (`false`).
    #[arg(
        long = "enable-kompress",
        env = "HEADROOM_PROXY_ENABLE_KOMPRESS",
        default_value_t = false,
        action = clap::ArgAction::Set,
    )]
    pub enable_kompress: bool,

    /// CTX-2: enable passive session capture (conversation identity +
    /// event extraction into the sessions DB). Pure observer — never mutates
    /// or delays a request. Off by default; operators opt in.
    ///
    /// Source priority: CLI flag → `HEADROOM_PROXY_CTX_CAPTURE`
    /// env var → default (`false`).
    #[arg(
        long = "ctx-capture",
        env = "HEADROOM_PROXY_CTX_CAPTURE",
        default_value_t = false,
        action = clap::ArgAction::Set,
    )]
    pub ctx_capture: bool,

    /// CTX-2: base directory for the sessions/content DBs. When unset, defaults
    /// to `<workspace>/ctx` (`~/.headroom/ctx`). Only consulted when
    /// `ctx_capture` is enabled. Point this at
    /// `~/.claude/context-mode` to keep reading a store written before
    /// the default moved under the workspace root.
    ///
    /// Source priority: CLI flag → `HEADROOM_PROXY_CTX_STORE_DIR` env var →
    /// default.
    #[arg(long = "ctx-store-dir", env = "HEADROOM_PROXY_CTX_STORE_DIR")]
    pub ctx_store_dir: Option<std::path::PathBuf>,

    /// CTX-3: enable the tool_result offload transform. Replaces oversized
    /// `tool_result` blocks with a deterministic structural digest before the
    /// live-zone compressors run, and stashes the original in the CCR store for
    /// retrieval. Pure function of block bytes (cache-safe). Default `false`.
    ///
    /// Source priority: CLI flag → `HEADROOM_PROXY_CTX_OFFLOAD` env → default.
    #[arg(
        long = "ctx-offload",
        env = "HEADROOM_PROXY_CTX_OFFLOAD",
        default_value_t = false,
        action = clap::ArgAction::Set,
    )]
    pub ctx_offload: bool,

    /// Ceiling on bytes one request may gain across every injection stage —
    /// CCR proactive expansion, ctx recall, and memory — together.
    ///
    /// Each stage has its own cap (expansion count, result count, entry
    /// count), and before this flag nothing summed them: three individually
    /// small appenders could still inflate one turn while every per-stage
    /// counter reported success. `0` turns all three off.
    ///
    /// Recall is reserved against but never clipped — it is replayed
    /// byte-for-byte into the cached prefix, so cutting it would bust the
    /// cache. See `injection_budget.rs`.
    #[arg(
        long = "max-injection-bytes",
        env = "HEADROOM_MAX_INJECTION_BYTES",
        default_value_t = crate::injection_budget::DEFAULT_MAX_INJECTION_BYTES,
    )]
    pub max_injection_bytes: usize,

    /// Memory system master switch. Default `false`.
    ///
    /// Source priority: CLI flag → `HEADROOM_MEMORY_ENABLED` env → default.
    /// Before this flag existed the switch was env-only, so a launcher that
    /// passed no environment left the whole subsystem off with nothing on the
    /// request path to say so.
    #[arg(
        long = "memory",
        env = "HEADROOM_MEMORY_ENABLED",
        default_value_t = false,
        action = clap::ArgAction::Set,
        value_parser = parse_bool_flag,
    )]
    pub memory_enabled: bool,

    /// Project root override for CCR/memory workspace resolution. When set,
    /// requests that carry no cwd metadata (no header, no system-prompt cwd)
    /// resolve to this directory instead of the shared unresolved bucket.
    /// Empty string counts as unset. Ports upstream `--memory-project-root`.
    #[arg(long = "memory-project-root", env = "HEADROOM_MEMORY_PROJECT_ROOT")]
    pub memory_project_root: Option<String>,

    /// Background observer: a second model watches the session and reports
    /// what the main agent may have missed (an unstated tradeoff, an
    /// unexplained decision, an unverified claim). Off by default; when off
    /// the request path is byte-identical.
    ///
    /// The observer runs off inbound requests, every `--observer-interval`
    /// steps, and appends its note to the latest user message (the live
    /// tail, so the provider prompt cache is untouched).
    #[arg(
        long = "observer",
        env = "HEADROOM_PROXY_OBSERVER",
        default_value_t = false,
        action = clap::ArgAction::Set,
    )]
    pub observer: bool,

    /// Model the observer uses. Any id the proxy serves works: a Claude name
    /// on the main upstream, an `--extra-model-route` alias, a Codex or
    /// Cursor route. Empty follows the main turn's model.
    ///
    /// The transcript of the watched session goes to this model's upstream,
    /// so choosing a model on another provider means conversation excerpts
    /// leave for that provider.
    #[arg(long = "observer-model", env = "HEADROOM_PROXY_OBSERVER_MODEL")]
    pub observer_model: Option<String>,

    /// Main-agent steps between observer checks (default 6, the plugin's
    /// cadence). Steps count only requests whose conversation grew, so
    /// retries do not accelerate the interval; the interval doubles when
    /// suggestions are repeatedly ignored, up to 8x.
    #[arg(
        long = "observer-interval",
        env = "HEADROOM_PROXY_OBSERVER_INTERVAL",
        default_value_t = 6,
        value_parser = clap::value_parser!(u32).range(1..),
    )]
    pub observer_interval: u32,

    /// Token budget for the transcript sent to the observer (default
    /// 30000). Estimated at 4 chars per token; older messages are dropped
    /// first and long tool results are clipped.
    #[arg(
        long = "observer-context-budget",
        env = "HEADROOM_PROXY_OBSERVER_CONTEXT_BUDGET",
        default_value_t = 30_000
    )]
    pub observer_context_budget: usize,

    /// Append observer notes to the main conversation's latest user message.
    /// On by default; `false` still runs checks and logs findings, leaving
    /// the conversation untouched.
    #[arg(
        long = "observer-inject",
        env = "HEADROOM_PROXY_OBSERVER_INJECT",
        default_value_t = true,
        action = clap::ArgAction::Set,
    )]
    pub observer_inject: bool,

    /// Where observer findings survive a restart. Default: the CTX store dir
    /// (or Headroom's base dir) joined with `observer-state.json`. Empty
    /// disables persistence and keeps everything in memory.
    #[arg(
        long = "observer-state-file",
        env = "HEADROOM_PROXY_OBSERVER_STATE_FILE"
    )]
    pub observer_state_file: Option<String>,

    /// Path to the `cursor-agent` CLI, for `MODEL=cursor:ID` routes.
    ///
    /// Defaults to `agent` on `PATH`. Worth setting explicitly when the proxy
    /// runs as a service: a service has the system `PATH`, not the login
    /// shell's, and the CLI installs into `~/.local/bin`.
    #[arg(long, env = "HEADROOM_CURSOR_AGENT_BINARY", default_value = "agent")]
    pub cursor_agent_binary: String,

    /// Freeze-replay: replay the previously-forwarded (compressed) prefix
    /// byte-identical each turn so the provider prompt cache stays warm
    /// (ports Python `PrefixCacheTracker` / `overlay_cached_prefix`). Anthropic
    /// only. Default `false` — staged rollout; when off the request path is
    /// byte-for-byte unchanged.
    #[arg(
        long = "prefix-replay",
        env = "HEADROOM_PROXY_PREFIX_REPLAY",
        default_value_t = false,
        action = clap::ArgAction::Set,
    )]
    pub prefix_replay: bool,

    /// How many `cache_control` breakpoints to place on the tail of `messages`,
    /// counting back from the newest. Only read on the freeze-replay path, which
    /// owns message-level placement.
    ///
    /// `1` is the placement this proxy has always used and the default. `2` adds
    /// a hedge: when the newest message changes the older marker still names a
    /// prefix the provider holds, so the read starts there instead of at
    /// nothing. Published multipliers put two slots ~5% below one.
    ///
    /// Anthropic refuses more than 4 markers across `system`, `tools` and
    /// `messages` together. Claude Code sends 2 on `system`, so `2` here reaches
    /// that ceiling exactly — pair it with `--strip-system-cache-breakpoints`.
    #[arg(
        long = "cache-tail-breakpoints",
        env = "HEADROOM_PROXY_CACHE_TAIL_BREAKPOINTS",
        default_value_t = 1,
        value_parser = clap::value_parser!(u8).range(1..=4),
    )]
    pub cache_tail_breakpoints: u8,

    /// Drop the `cache_control` markers the client set on `system`. Only read on
    /// the freeze-replay path, and only honoured once a message breakpoint is
    /// actually placed — with none placed these are the request's only markers
    /// and removing them turns caching off.
    ///
    /// A breakpoint caches everything before it and the system prompt precedes
    /// every message, so the tail marker already covers it. Claude Code's two
    /// ask for the 1h TTL, which writes at 2.0x against 5m's 1.25x. Default
    /// `false`: this reaches past `messages[*]` into what the client set, which
    /// nothing else here does.
    #[arg(
        long = "strip-system-cache-breakpoints",
        env = "HEADROOM_PROXY_STRIP_SYSTEM_CACHE_BREAKPOINTS",
        default_value_t = false,
        action = clap::ArgAction::Set,
    )]
    pub strip_system_cache_breakpoints: bool,

    /// B2: replay the tool order forwarded last turn and append genuinely-new
    /// tools at the end, so a late MCP handshake splicing definitions into the
    /// middle of `tools[]` does not invalidate the cached prefix behind them.
    /// Anthropic only. Lossless — the same definitions go out, byte for byte,
    /// in a different order. Default `true`; self-disables whenever a tool
    /// carries a `cache_control` marker, which on PAYG hands ordering back to
    /// PR-E1's alphabetic sort.
    ///
    /// Only runs when the proxy is already buffering the body (`compression`
    /// or any of the ctx flags). A pure-passthrough proxy never parses the
    /// request, so there is nothing to stabilize and the client's bytes go out
    /// untouched.
    #[arg(
        long = "cache-stable-tool-order",
        env = "HEADROOM_PROXY_CACHE_STABLE_TOOL_ORDER",
        default_value_t = true,
        action = clap::ArgAction::Set,
    )]
    pub cache_stable_tool_order: bool,

    /// Pin each session's tool roster to every tool it has offered so far
    /// (B3). A tool the client drops for a turn is put back at its old
    /// position with the definition last seen for it; a new tool is appended.
    /// Keeps the cached prefix alive through Claude Code's `SendUserFile` /
    /// `WaitForMcpServers` flaps, which cost a full recache each. Off by
    /// default: if the client really removed a tool, the model may still
    /// call it. Declines whenever a tool carries a `cache_control` marker.
    #[arg(
        long = "cache-pin-tool-roster",
        env = "HEADROOM_PROXY_CACHE_PIN_TOOL_ROSTER",
        default_value_t = false,
        action = clap::ArgAction::Set,
    )]
    pub cache_pin_tool_roster: bool,

    /// Pace one conversation's concurrent turns: past this many in flight on
    /// the same conversation key, shed the excess with a 429 plus
    /// `Retry-After: 1` so the client retries against a committed prefix.
    ///
    /// Overlapping turns of one conversation race the provider's cache commit
    /// — measured 2026-09-09, 43 overlapping turns on one subagent fan-out
    /// burned 27.8k tokens re-writing prefixes their siblings had not finished
    /// committing (14% of everything that conversation wrote). Shedding paces
    /// the fan-out with the client's own retry instead of paying the race.
    ///
    /// `0` (the default) disables the check: every turn forwards, whatever is
    /// in flight. Ordinary interactive overlap (one or two turns) never reaches
    /// a cap worth setting — start at 3 or 4, where only storms trip it, and
    /// weigh the shed rate against fan-out makespan: the turns still run, just
    /// spaced a retry apart.
    ///
    /// Only read on intercepted (buffered) requests, like every other
    /// stabilization feature: with interception off the usage observer never
    /// sees the turn, so there is nothing to count it against.
    #[arg(
        long = "max-conversation-concurrency",
        env = "HEADROOM_PROXY_MAX_CONVERSATION_CONCURRENCY",
        default_value_t = 0
    )]
    pub max_conversation_concurrency: usize,

    /// Reversibly redact home-rooted paths, secrets and emails on routed
    /// paths, restoring them at the client edge. Each placeholder carries its
    /// own ciphertext, so restoring it is decryption rather than a lookup: a
    /// placeholder still resolves in another session, and after a restart.
    /// The key lives in `$XDG_STATE_HOME/headroom/redact.key` (mode 0600,
    /// created on first use, overridable with `HEADROOM_REDACT_KEY_FILE`);
    /// delete it and every placeholder minted before then stops resolving.
    /// Default `false`: rewriting text the client sent is opt-in, like the
    /// other body rewrites.
    #[arg(
        long = "redact-sensitive",
        env = "HEADROOM_PROXY_REDACT_SENSITIVE",
        default_value_t = false,
        action = clap::ArgAction::Set,
    )]
    pub redact_sensitive: bool,

    /// Mask filesystem paths as part of `--redact-sensitive`. Independent of
    /// the secret and email masking, which `--redact-sensitive` governs on its
    /// own. Default `false`: paths carry project structure the model needs,
    /// and masking them costs more comprehension than it buys.
    #[arg(
        long = "redact-paths",
        env = "HEADROOM_PROXY_REDACT_PATHS",
        default_value_t = false,
        action = clap::ArgAction::Set,
    )]
    pub redact_paths: bool,

    /// Report the provider's real token counts to the client on streamed
    /// translated routes (Spark, Codex). Off, the terminal `message_delta`
    /// carries only `output_tokens` and `message_start` says `input_tokens:
    /// 0`, so the client never sees the turn's true context size. On, the
    /// delta carries `input_tokens`, `output_tokens` and
    /// `cache_read_input_tokens` from the upstream usage block, and CCR
    /// turns report the whole turn (first round plus continuation rounds).
    /// Default `true`: the client compacts on its own local count since
    /// 2.1.288 anyway, so masked zeros buy nothing; true numbers make the
    /// context display and the ledger agree. Set `false` to restore the
    /// legacy output-only shape.
    #[arg(
        long = "report-true-usage",
        env = "HEADROOM_PROXY_REPORT_TRUE_USAGE",
        default_value_t = true,
        action = clap::ArgAction::Set,
    )]
    pub report_true_usage: bool,

    /// B1: rewrite every `cache_control` marker to `ttl: "1h"` so the cached
    /// prefix survives idle gaps past the 5-minute default. Anthropic only,
    /// and skipped on PAYG — a 1h write is priced at 2× base input against
    /// 1.25× for 5m, so it is free on a subscription (where writes are
    /// token-counted for the usage window) and 60% dearer in dollars on an
    /// API key.
    ///
    /// Default `false`. The 5-minute cache refreshes on every use at no cost,
    /// so this only ever rescues a gap since the last touch; whether that is
    /// worth a one-time cache creation per conversation depends on an idle
    /// pattern only the operator can see.
    #[arg(
        long = "force-1h-cache-ttl",
        env = "HEADROOM_PROXY_FORCE_1H_CACHE_TTL",
        default_value_t = false,
        action = clap::ArgAction::Set,
    )]
    pub force_1h_cache_ttl: bool,

    /// Move Claude Code's single message breakpoint onto the last content
    /// block when it sits short of it.
    ///
    /// Default `true`. A no-op on the 97% of captured requests where the
    /// client already placed it there, and worth -0.9% of the bill under API
    /// weights and -3.5% under subscription weights on the rest. See
    /// [`crate::cache_stabilization::message_breakpoints`].
    #[arg(
        long = "cache-tail-breakpoint",
        env = "HEADROOM_PROXY_CACHE_TAIL_BREAKPOINT",
        default_value_t = true,
        action = clap::ArgAction::Set,
    )]
    pub cache_tail_breakpoint: bool,

    /// Hidden CCR continuation rounds that leave the newest message
    /// breakpoint where the client's own request put it.
    ///
    /// Default `1`: the first round leaves the marker where the client's own
    /// request put it. A retrieval round appends messages the client never
    /// sees, so a marker moved onto them writes a cache entry the next client
    /// turn cannot read; the 2026-10-02..08 window cut aftershock waste 96%
    /// with no growth in the hidden rounds' own writes. `0` moves the marker
    /// onto the appended messages every round (the pre-1 default).
    /// Memory continuations have their own knob,
    /// `--memory-keep-client-boundary-rounds`.
    #[arg(
        long = "ccr-keep-client-boundary-rounds",
        env = "HEADROOM_PROXY_CCR_KEEP_CLIENT_BOUNDARY_ROUNDS",
        default_value_t = 1
    )]
    pub ccr_keep_client_boundary_rounds: u8,

    /// Hidden memory-tool continuation rounds that leave the cache marker on
    /// the client's last block.
    ///
    /// Default `1`: the first round leaves the marker on the client's last
    /// block. 15 of 16 `aftershock_of_continuation` recaches from 2026-09-30
    /// to 10-02 (112,606 tokens) followed a memory continuation, not a CCR
    /// one, and the post-restart window cut that waste 96%. `0` restores the
    /// old behavior of moving the marker every round.
    #[arg(
        long = "memory-keep-client-boundary-rounds",
        env = "HEADROOM_PROXY_MEMORY_KEEP_CLIENT_BOUNDARY_ROUNDS",
        default_value_t = 1
    )]
    pub memory_keep_client_boundary_rounds: u8,

    /// Split the cache TTL: 1h on the tools and system prefix, 5m on messages.
    ///
    /// Takes precedence over `--force-1h-cache-ttl`, which pins everything to
    /// the 2.0x tier including the moving message tail — content the next turn
    /// supersedes within seconds, which never needed an hour. See
    /// [`crate::cache_stabilization::cache_ttl::tail_5m_prefix_1h`].
    ///
    /// Default `false`, and measured at +511% depth-standardised creation on
    /// live traffic on 2026-08-17 — see
    /// [`crate::cache_stabilization::cache_ttl::tail_5m_prefix_1h`] for the
    /// numbers and the mechanism. Do not enable without a live A/B.
    #[arg(
        long = "split-cache-ttl",
        env = "HEADROOM_PROXY_SPLIT_CACHE_TTL",
        default_value_t = false,
        action = clap::ArgAction::Set,
    )]
    pub split_cache_ttl: bool,

    /// Leave a body whose markers are all explicitly `5m` on the tier it
    /// asked for instead of pinning it to `1h`.
    ///
    /// Subagent traffic arrives on the 5-minute default and runs to completion
    /// in seconds — 0 of 2,011 inter-turn gaps in sub-5-minute conversations
    /// exceeded five minutes — so hour entries bought at 2.0x die unused where
    /// 1.25x entries do. Main-loop traffic arrives on `1h` and mixed bodies
    /// keep the pin (the tail hedge needs the older entry alive), so this only
    /// ever touches the all-`5m` shape. See
    /// [`crate::cache_stabilization::cache_ttl::pin_1h_applies`].
    ///
    /// Default `false`: TTL wire changes get burned once, so this enables on
    /// a live depth-binned A/B (`upstream-python/bench/_ttlsubagent.py`), not
    /// on reasoning.
    #[arg(
        long = "respect-client-5m-ttl",
        env = "HEADROOM_PROXY_RESPECT_CLIENT_5M_TTL",
        default_value_t = false,
        action = clap::ArgAction::Set,
    )]
    pub respect_client_5m_ttl: bool,

    /// Leave Claude Code subagent bodies on the 5-minute default instead of
    /// pinning them to `1h`.
    ///
    /// Claude Code stopped sending explicit `5m` markers in September, so
    /// `--respect-client-5m-ttl` no longer sees subagents. They arrive with
    /// unmarked TTLs and `cc_is_subagent=true` in the `system[0]` billing
    /// header, run start to finish in minutes, and rarely leave a gap the
    /// hour buys back. Over 2026-10-26..11-02 their 1h writes were 6.3M
    /// tokens a week, and vs-stock on subagent conversations was -10.5%.
    /// Main-conversation bodies (also unmarked on their last request before
    /// compaction) keep the pin.
    ///
    /// Default `false`. Do not judge it by `vs_stock`: that figure prices
    /// 5m writes at an assumed weight, so it shows a win by construction.
    /// Refit the meter (`scripts/meter-fit/`) once 5m writes are in the
    /// window and compare usage per turn.
    #[arg(
        long = "subagent-5m-ttl",
        env = "HEADROOM_PROXY_SUBAGENT_5M_TTL",
        default_value_t = false,
        action = clap::ArgAction::Set,
    )]
    pub subagent_5m_ttl: bool,

    /// Persist forwarded prefixes here so a proxy restart does not throw them
    /// away. Empty (the default) keeps them in memory only.
    ///
    /// A restart empties the replay store, and the miss that follows is not
    /// free: with no tracker, compression stops treating the history as frozen
    /// and rewrites it, so the bytes stop matching the prefix the provider still
    /// holds. Measured at 352,167 tokens over 7 turns — 10% of all failed
    /// re-use — every one within minutes of a proxy start. See
    /// [`crate::cache_stabilization::prefix_replay::SessionReplayStore::with_persistence`].
    #[arg(
        long = "replay-store-dir",
        env = "HEADROOM_PROXY_REPLAY_STORE_DIR",
        default_value = ""
    )]
    pub replay_store_dir: String,

    /// How long a session's replay prefix stays usable after its last turn.
    ///
    /// Default `1h`, the provider cache tier the proxy asks for: past it the
    /// provider has dropped the prefix, so replaying it buys nothing. The
    /// memory release below frees trackers idle this long.
    #[arg(
        long = "replay-session-ttl",
        env = "HEADROOM_PROXY_REPLAY_SESSION_TTL",
        default_value = "1h",
        value_parser = parse_duration
    )]
    pub replay_session_ttl: Duration,

    /// How often the proxy frees replay-store memory no session can still use,
    /// then asks the allocator to return free pages to the OS. `0s` turns
    /// the sweep off, which is how every build before it behaved.
    ///
    /// Idle trackers stayed resident until LRU pressure at 1000 sessions:
    /// 1.3 GB resident plus 3.7 GB swapped after a day on 2026-12-19.
    #[arg(
        long = "memory-release-interval",
        env = "HEADROOM_PROXY_MEMORY_RELEASE_INTERVAL",
        default_value = "60s",
        value_parser = parse_duration
    )]
    pub memory_release_interval: Duration,

    /// Estimated heap, in MiB, that live replay trackers may hold before the
    /// sweep drops the least recently used ones that have a current copy
    /// under `--replay-store-dir`. They load back from disk on their next
    /// turn. `0` means no cap. Without a store dir nothing is dropped.
    #[arg(
        long = "replay-memory-cap-mb",
        env = "HEADROOM_PROXY_REPLAY_MEMORY_CAP_MB",
        default_value_t = 1024
    )]
    pub replay_memory_cap_mb: usize,

    /// Hold the working-directory line in the `system` preamble to the value
    /// each conversation opened with, and state the live one at the message
    /// tail.
    ///
    /// The line sits inside every cached prefix and carries no marker of its
    /// own, so a `cd` re-creates the conversation from the system block down: one
    /// such edit cost 65,051 tokens against a depth-peer average of 4,637 in the
    /// 2026-08-17 capture. See
    /// [`crate::cache_stabilization::working_dir`], which also explains why the
    /// live directory is restated rather than dropped.
    ///
    /// Default `false`. It is the only mechanism here that adds text the client
    /// did not send, so it stays opt-in.
    #[arg(
        long = "hold-working-directory",
        env = "HEADROOM_PROXY_HOLD_WORKING_DIRECTORY",
        default_value_t = false,
        action = clap::ArgAction::Set,
    )]
    pub hold_working_directory: bool,

    /// Hold the opening role sentence of the `system` preamble to the form each
    /// conversation opened with.
    ///
    /// Claude Code swaps between "helps users with software engineering tasks"
    /// and "helps users according to your \"Output Style\"" mid-session, on no
    /// operator action: four sessions flipped within 70 seconds of each other
    /// on 2026-09-07 and back nine minutes later. The sentence heads a
    /// 14,000-character block with no marker of its own, so each flip re-caches
    /// the conversation from the system block down: 788,210 tokens that day.
    /// See [`crate::cache_stabilization::role_sentence`].
    ///
    /// Default `false`. Rewrites text the client sent, so it stays opt-in.
    #[arg(
        long = "hold-role-sentence",
        env = "HEADROOM_PROXY_HOLD_ROLE_SENTENCE",
        default_value_t = false,
        action = clap::ArgAction::Set,
    )]
    pub hold_role_sentence: bool,

    /// Hold requests that share a cold cacheable head until the first of
    /// them has begun its response.
    ///
    /// Anthropic makes a cache entry readable only once the response that
    /// wrote it begins, so a fan-out of subagents sent in one instant all
    /// miss and all pay write price for one head. Followers park until the
    /// leader's response headers arrive or `--cache-stampede-wait-cap`
    /// passes. Nothing about the request changes; only when it goes.
    ///
    /// Default `false`. The mechanism is real but the 2026-09-14/15 logs
    /// showed no follower behind a cold leader in the 46% of turns that
    /// carry a fingerprint, so it stays opt-in until a window shows one.
    #[arg(
        long = "cache-stampede-gate",
        env = "HEADROOM_PROXY_CACHE_STAMPEDE_GATE",
        default_value_t = false,
        action = clap::ArgAction::Set,
    )]
    pub cache_stampede_gate: bool,

    /// Longest a follower waits on its leader under `--cache-stampede-gate`.
    ///
    /// Bounds the delay a cold fan-out can add. Past it the follower goes as
    /// it would have without the gate. Default `10s`, about twice the median
    /// time to first byte of a cold large-prefix turn.
    #[arg(
        long = "cache-stampede-wait-cap",
        env = "HEADROOM_PROXY_CACHE_STAMPEDE_WAIT_CAP",
        default_value = "10s",
        value_parser = parse_duration
    )]
    pub cache_stampede_wait_cap: Duration,

    /// CTX-3: minimum serialized byte length a `tool_result` block must exceed
    /// to be offloaded. Static per invariant I3 (never changes mid-session).
    /// Default `50_000` (mirrors context-mode's Read threshold).
    #[arg(
        long = "ctx-offload-min-bytes",
        env = "HEADROOM_PROXY_CTX_OFFLOAD_MIN_BYTES",
        default_value_t = 50_000
    )]
    pub ctx_offload_min_bytes: usize,

    /// CTX-3: offload `tool_result` blocks on the OpenCode Zen route too.
    /// Default `false`. Zen is free, so offload saves no money there, while
    /// every digest the model wants back costs a `headroom_retrieve` round trip
    /// the client never sees: 1,097 on Zen over 2026-09-23..24, 2.2 s median.
    /// The Claude path and other routed upstreams are unaffected.
    #[arg(
        long = "ctx-offload-zen",
        env = "HEADROOM_PROXY_CTX_OFFLOAD_ZEN",
        default_value_t = false,
        action = clap::ArgAction::Set,
    )]
    pub ctx_offload_zen: bool,

    /// CTX-3: how many messages back from the tail a `tool_result` must be
    /// before `--exclude-tools` stops shielding it from offload. `0` (the
    /// default) shields the whole history, which is the behaviour before this
    /// flag existed.
    ///
    /// `--exclude-tools` keeps file and search results verbatim so the model
    /// never edits a file from a summary of it. Offload is not a summary — the
    /// original is retrievable by hash — and the risk it guards against is
    /// about the results in play, not the ones twenty messages back. Those were
    /// 9.9% of a mean prompt as raw `Read` output alone on 2026-08-17, never
    /// once digested.
    ///
    /// Distance from the tail grows, so this predicate turns true under blocks
    /// already inside the cached prefix. Safe only because a first conversion
    /// waits for a rebuild boundary and a converted block never reverts; see
    /// `CtxOffloadConfig::stale_margin`. Do not reimplement the test without
    /// both.
    #[arg(
        long = "ctx-offload-stale-messages",
        env = "HEADROOM_PROXY_CTX_OFFLOAD_STALE_MESSAGES",
        default_value_t = 0
    )]
    pub ctx_offload_stale_messages: usize,

    /// CTX-3: how many messages past `--ctx-offload-stale-messages` a first
    /// conversion may happen on an ordinary turn rather than waiting for a
    /// rebuild boundary. `0` (the default) always waits.
    ///
    /// This is the one deliberate cache cost in the offload path. Converting a
    /// block inside the cached prefix rewrites everything after it, and at 1.45
    /// for creation against 0.09 for reads the trade needs
    /// `16.1 * tokens_after / tokens_saved` turns to pay off. Deep in the history
    /// that is hundreds of turns; just past the margin it is ten, because the
    /// last 4 messages are only 1,460 tokens (median, 3,545 bodies at depth ≥ 20,
    /// 2026-08-17) while a qualifying block there saves 2,280.
    ///
    /// Keep it narrow. The last 8 messages are already 3,699 tokens, so widening
    /// this raises the cost faster than the saving.
    #[arg(
        long = "ctx-offload-stale-window",
        env = "HEADROOM_PROXY_CTX_OFFLOAD_STALE_WINDOW",
        default_value_t = 0
    )]
    pub ctx_offload_stale_window: usize,

    /// Jev context refresh, observe mode: past this many estimated tokens, a
    /// Spark turn starts a background run that asks Jev which earlier
    /// exchanges, and tool rounds of the current task, the task no longer
    /// needs, and logs `ctx_refresh_observed` and one `ctx_refresh_exchange`
    /// per scored unit. The request is never changed. `0` (the default) is
    /// off. See `docs/notes/ideas/jev-context-refresh.md`.
    ///
    /// The free Jev endpoint rate-limits, so a session is observed at most
    /// once per 30 minutes and at most 100 units are scored.
    #[arg(
        long = "ctx-refresh-observe-tokens",
        env = "HEADROOM_PROXY_CTX_REFRESH_OBSERVE_TOKENS",
        default_value_t = 0
    )]
    pub ctx_refresh_observe_tokens: usize,

    /// Jev endpoint the refresh observer asks. The free model needs no key.
    #[arg(
        long = "ctx-refresh-jev-url",
        env = "HEADROOM_PROXY_CTX_REFRESH_JEV_URL",
        default_value = "https://opencode.ai/zen/v1/systemone"
    )]
    pub ctx_refresh_jev_url: String,

    /// Jev context refresh, apply mode: past this many estimated tokens, a
    /// Spark turn builds a shorter base history in the background (Jev scores
    /// each unit, the lowest quarter is stubbed) and later turns forward
    /// that base plus the new tail. `0` (the default) is off. See
    /// `docs/notes/ideas/jev-context-refresh.md`. Needs `ctx_offload`: the
    /// stubbed originals live in the CCR store for `headroom_retrieve`.
    #[arg(
        long = "ctx-refresh-apply-tokens",
        env = "HEADROOM_PROXY_CTX_REFRESH_APPLY_TOKENS",
        default_value_t = 0
    )]
    pub ctx_refresh_apply_tokens: usize,

    /// CTX-3: TTL (seconds) for offloaded originals in the CCR store. Long by
    /// design (retrieval outlives a session); default `604_800` (7 days).
    #[arg(
        long = "ctx-offload-ttl-seconds",
        env = "HEADROOM_PROXY_CTX_OFFLOAD_TTL_SECONDS",
        default_value_t = 604_800
    )]
    pub ctx_offload_ttl_seconds: u64,

    /// Spark-only offload: when above 0, a Spark model's history older than the
    /// newest 20 messages has tool results AND large `tool_use` input strings of
    /// at least this many bytes replaced with a retrievable digest, and may
    /// convert on any turn, not only at a rebuild boundary. Spark's input is
    /// free, so the rewritten prefix costs nothing; Claude and the other routed
    /// models keep `--ctx-offload-min-bytes` and the boundary gate. `0`
    /// (default) leaves Spark on the global settings. Needs `--ctx-offload`.
    /// Measured 2026-10-01 on a 1M-token Spark session: 16% of the old history
    /// at 400 to 1,000, nothing at the 20,000 default.
    ///
    /// Source priority: CLI flag -> `HEADROOM_PROXY_CTX_OFFLOAD_SPARK_MIN_BYTES`
    /// env var -> default (`0`).
    #[arg(
        long = "ctx-offload-spark-min-bytes",
        env = "HEADROOM_PROXY_CTX_OFFLOAD_SPARK_MIN_BYTES",
        default_value_t = 0
    )]
    pub ctx_offload_spark_min_bytes: usize,

    /// CTX-3: also offload large string values in prior-turn `tool_use` inputs
    /// (a Write's `content`, an Edit's `new_string`). Only effective with
    /// `--ctx-offload`. First conversions happen only where the block has never
    /// been sent upstream, so a cached prefix is never rewritten.
    #[arg(
        long = "ctx-offload-tool-use",
        env = "HEADROOM_PROXY_CTX_OFFLOAD_TOOL_USE",
        default_value_t = false,
        action = clap::ArgAction::Set
    )]
    pub ctx_offload_tool_use: bool,

    /// CTX-3: seed a newborn session's offload gate from the same
    /// conversation's prior session (model switch, resume), so its frozen
    /// history converts on first sight instead of stalling Deferred until a
    /// rebuild boundary. Only effective with `--ctx-offload`. Off by default:
    /// it changes newborn-session wire bytes (raw → digest from request 1,
    /// which is the entire point), and only same-credential, same-opener
    /// sessions can donate. Live sessions are never merged into — seeding
    /// refuses anything the gate already knows.
    #[arg(
        long = "ctx-offload-cross-session-seed",
        env = "HEADROOM_PROXY_CTX_OFFLOAD_CROSS_SESSION_SEED",
        default_value_t = false,
        action = clap::ArgAction::Set
    )]
    pub ctx_offload_cross_session_seed: bool,

    /// Drop `thinking` blocks from every assistant message but the last, on
    /// rebuild boundaries and history arrivals only — the turns where the
    /// prefix is written fresh anyway. The replay store keeps the stripped
    /// bytes on every steady turn after, so no cached prefix is ever rewritten.
    /// The last assistant message is never touched: its thinking must stay
    /// while a tool loop is open.
    #[arg(
        long = "ctx-drop-prior-thinking",
        env = "HEADROOM_PROXY_CTX_DROP_PRIOR_THINKING",
        default_value_t = true,
        action = clap::ArgAction::Set
    )]
    pub ctx_drop_prior_thinking: bool,

    /// CTX-4: enable recall/resume injection. On the first request of a
    /// conversation, prepends a recall block (fresh) or resume snapshot
    /// (compaction/resume) into the first user message, then replays the same
    /// bytes verbatim on every later turn (invariant I4). Requires
    /// `ctx_capture` (the identity/sessions layer) — enforced loudly at
    /// startup. Default `false`.
    ///
    /// Source priority: CLI flag → `HEADROOM_PROXY_CTX_INJECT` env → default.
    #[arg(
        long = "ctx-inject",
        env = "HEADROOM_PROXY_CTX_INJECT",
        default_value_t = false,
        action = clap::ArgAction::Set,
    )]
    pub ctx_inject: bool,

    /// CCR Phase 4: track compressed/offloaded content across turns so later
    /// user queries can proactively retrieve relevant originals. Requires
    /// `--ctx-offload`; when offload is unavailable this is a no-op.
    #[arg(
        long = "ccr-context-tracking",
        env = "HEADROOM_PROXY_CCR_CONTEXT_TRACKING",
        default_value_t = true,
        action = clap::ArgAction::Set,
    )]
    pub ccr_context_tracking: bool,

    /// CCR Phase 4: proactively append relevant previously-offloaded content
    /// to the latest user turn before forwarding the request upstream.
    #[arg(
        long = "ccr-proactive-expansion",
        env = "HEADROOM_PROXY_CCR_PROACTIVE_EXPANSION",
        default_value_t = true,
        action = clap::ArgAction::Set,
    )]
    pub ccr_proactive_expansion: bool,

    /// CCR Phase 4: maximum proactive expansions appended to one request.
    #[arg(
        long = "ccr-max-proactive-expansions",
        env = "HEADROOM_PROXY_CCR_MAX_PROACTIVE_EXPANSIONS",
        default_value_t = 2
    )]
    pub ccr_max_proactive_expansions: usize,

    /// AWS region to use when signing Bedrock requests. Default
    /// `us-east-1`. The Bedrock endpoint URL derived from this
    /// region is `https://bedrock-runtime.{region}.amazonaws.com`
    /// (override via `--bedrock-endpoint` for FIPS or VPC endpoints).
    ///
    /// Source priority: CLI flag → `HEADROOM_PROXY_BEDROCK_REGION`
    /// env var → `AWS_REGION` env var → default (`us-east-1`).
    #[arg(
        long = "bedrock-region",
        env = "HEADROOM_PROXY_BEDROCK_REGION",
        default_value = "us-east-1"
    )]
    pub bedrock_region: String,

    /// Bedrock endpoint base URL. When unset (the common case), the
    /// proxy derives `https://bedrock-runtime.{bedrock_region}.amazonaws.com`
    /// from the configured region. Override for FIPS endpoints
    /// (`bedrock-runtime-fips.{region}.amazonaws.com`), VPC endpoints,
    /// or local-mock test setups.
    ///
    /// Source priority: CLI flag → `HEADROOM_PROXY_BEDROCK_ENDPOINT`
    /// env var → derived-from-region.
    #[arg(long = "bedrock-endpoint", env = "HEADROOM_PROXY_BEDROCK_ENDPOINT")]
    pub bedrock_endpoint: Option<Url>,

    /// AWS profile name passed to the `aws-config` default credential
    /// chain. When unset, the chain uses the default behaviour
    /// (env vars → `[default]` profile → IMDS / ECS task role).
    ///
    /// Source priority: CLI flag → `HEADROOM_PROXY_AWS_PROFILE`
    /// env var → `AWS_PROFILE` env var → default chain.
    #[arg(long = "aws-profile", env = "HEADROOM_PROXY_AWS_PROFILE")]
    pub aws_profile: Option<String>,

    /// Phase D PR-D2: validate the prelude + message CRC32 on each
    /// inbound Bedrock EventStream frame. Default `true` — production
    /// MUST validate. Operators flip to `false` ONLY for debugging a
    /// suspected wire-format issue (e.g. a corrupt-but-cooperative
    /// upstream that emits invalid CRCs intentionally). When disabled,
    /// the proxy still parses message boundaries; it just doesn't
    /// reject on CRC mismatch. Per project policy, every flag flip
    /// is logged at app-build time.
    ///
    /// Source priority: CLI flag → `HEADROOM_PROXY_BEDROCK_VALIDATE_EVENTSTREAM_CRC`
    /// env var → default (`true`).
    #[arg(
        long = "bedrock-validate-eventstream-crc",
        env = "HEADROOM_PROXY_BEDROCK_VALIDATE_EVENTSTREAM_CRC",
        default_value_t = true,
        action = clap::ArgAction::Set,
    )]
    pub bedrock_validate_eventstream_crc: bool,

    /// Phase D PR-D4: GCP Vertex region for the publisher path
    /// (`{region}-aiplatform.googleapis.com`). Default `us-central1`
    /// (matches the GCP-published default region for Anthropic
    /// publisher models). The proxy does NOT auto-construct the
    /// regional URL — that's an `--upstream` decision the operator
    /// makes once at startup. This flag is exposed for structured
    /// logging + observability so dashboards can group Vertex traffic
    /// by region without parsing the upstream URL.
    ///
    /// Source priority: CLI flag → `HEADROOM_PROXY_VERTEX_REGION`
    /// env var → default (`us-central1`).
    #[arg(
        long = "vertex-region",
        env = "HEADROOM_PROXY_VERTEX_REGION",
        default_value = "us-central1"
    )]
    pub vertex_region: String,

    /// Phase D PR-D4: OAuth scope to request from GCP ADC. Defaults
    /// to `cloud-platform`, the broad scope `gcloud` itself uses for
    /// ADC. Operators with tighter IAM postures can scope down to
    /// `cloud-platform.read-only` etc., but Vertex `:rawPredict`
    /// requires write so most deployments use the default.
    ///
    /// Source priority: CLI flag → `HEADROOM_PROXY_VERTEX_ADC_SCOPE`
    /// env var → default (`cloud-platform`).
    #[arg(
        long = "vertex-adc-scope",
        env = "HEADROOM_PROXY_VERTEX_ADC_SCOPE",
        default_value = "https://www.googleapis.com/auth/cloud-platform"
    )]
    pub vertex_adc_scope: String,

    /// Mount the native Vertex `:rawPredict` / `:streamRawPredict`
    /// route. That route replaces the caller's `Authorization` with a
    /// bearer from this host's Google ADC and does not authenticate the
    /// caller, so only enable it where every caller that can reach
    /// `--listen` may use that identity. Default `false`: Vertex paths
    /// fall through to the catch-all with the caller's own headers.
    ///
    /// Source priority: CLI flag → `HEADROOM_PROXY_ENABLE_VERTEX_NATIVE`
    /// env var → default (`false`).
    #[arg(
        long = "enable-vertex-native",
        env = "HEADROOM_PROXY_ENABLE_VERTEX_NATIVE",
        default_value_t = false,
        action = clap::ArgAction::Set,
    )]
    pub enable_vertex_native: bool,

    /// Let the native Vertex route attach the ADC bearer when
    /// `--upstream` is not an `https://*.googleapis.com` host (a local
    /// emulator or a gateway that forwards to Vertex). Default `false`:
    /// the route refuses such requests and no token is fetched.
    ///
    /// Source priority: CLI flag →
    /// `HEADROOM_PROXY_VERTEX_ALLOW_NON_GOOGLE_UPSTREAM` env var →
    /// default (`false`).
    #[arg(
        long = "vertex-allow-non-google-upstream",
        env = "HEADROOM_PROXY_VERTEX_ALLOW_NON_GOOGLE_UPSTREAM",
        default_value_t = false,
        action = clap::ArgAction::Set,
    )]
    pub vertex_allow_non_google_upstream: bool,

    /// Route requests for a local model through a local upstream with
    /// Anthropic↔OpenAI format translation. When set, any `/v1/messages`
    /// request whose `model` field matches this value is translated to
    /// OpenAI Chat Completions format and forwarded to `--local-upstream`.
    /// All other requests pass through transparently.
    ///
    /// Source priority: CLI flag → `HEADROOM_PROXY_LOCAL_MODEL` env var →
    /// default (None = disabled).
    #[arg(long = "local-model", env = "HEADROOM_PROXY_LOCAL_MODEL")]
    pub local_model: Option<String>,

    /// Model that answers Claude Code's spinner-text sidecar.
    ///
    /// The client asks for the line beside its spinner ("Reading runAgent.ts")
    /// by resending the whole conversation on the working model. The proxy
    /// answers that request on its own: a few tail messages, no tools, 64
    /// output tokens, and this model. Point it at a larger model only if the
    /// summaries read badly; there is no reason to. A model that names a
    /// route is served from there: a Responses route (with a target model)
    /// or a streamed Chat Completions route (without one).
    ///
    /// Source priority: CLI flag -> `HEADROOM_PROXY_SIDECAR_MODEL` env var ->
    /// default (`claude-haiku-4-5-20251001`).
    #[arg(long = "sidecar-model", env = "HEADROOM_PROXY_SIDECAR_MODEL")]
    pub sidecar_model: Option<String>,

    /// Fixed line that answers Claude Code's spinner-text sidecar with no
    /// Claude call.
    ///
    /// Claude Code has no setting that stops the request, so the proxy
    /// answers it itself. When `--sidecar-model` names a routed model, that
    /// model answers first and this line covers its failures; otherwise the
    /// line answers every request and no model is called. Unset (the default)
    /// falls back to the direct Haiku path.
    ///
    /// Source priority: CLI flag -> `HEADROOM_PROXY_SIDECAR_LOCAL_ANSWER` env
    /// var -> default (None).
    #[arg(
        long = "sidecar-local-answer",
        env = "HEADROOM_PROXY_SIDECAR_LOCAL_ANSWER"
    )]
    pub sidecar_local_answer: Option<String>,

    /// Hand Zen's encrypted reasoning back on the next turn instead of
    /// stripping it. Zen binds the blob to the caller that fetched it, so a
    /// blob replayed from another exit 400s ("not issued to this caller") and
    /// dead-ends the conversation; the strip exists for that. Off (the default)
    /// keeps the strip. On is for measuring what Zen accepts.
    ///
    /// Source priority: CLI flag -> `HEADROOM_PROXY_ZEN_REASONING_REPLAY` env
    /// var -> default (`false`).
    #[arg(
        long = "zen-reasoning-replay",
        env = "HEADROOM_PROXY_ZEN_REASONING_REPLAY",
        default_value_t = false,
        action = clap::ArgAction::Set,
    )]
    pub zen_reasoning_replay: bool,

    /// With `--zen-reasoning-replay`, replay only the newest N encrypted
    /// reasoning blobs on a Zen turn; older ones are dropped and keep their
    /// visible summary. `0` (default) replays all of them. A blob counts toward
    /// the provider's window (measured 2026-10-01: about 7.5 to 10 envelope
    /// characters a token, 12 to 16% of a 1M-token Spark session) and only the
    /// model can read it. A blob that ages out changes the forwarded prefix once.
    ///
    /// Source priority: CLI flag -> `HEADROOM_PROXY_ZEN_REASONING_KEEP_RECENT`
    /// env var -> default (`0`).
    #[arg(
        long = "zen-reasoning-keep-recent",
        env = "HEADROOM_PROXY_ZEN_REASONING_KEEP_RECENT",
        default_value_t = 0
    )]
    pub zen_reasoning_keep_recent: usize,

    /// Bound on one spinner-sidecar attempt against a routed Responses
    /// upstream. The routed sidecar never retries: on timeout (or any other
    /// failure) it falls back to the direct sidecar path, so this is the
    /// longest a free-tier detour may hold a status line before Haiku
    /// answers it instead.
    #[arg(
        long = "sidecar-route-timeout",
        env = "HEADROOM_PROXY_SIDECAR_ROUTE_TIMEOUT",
        default_value = "15s",
        value_parser = parse_duration
    )]
    pub sidecar_route_timeout: Duration,

    /// Upstream URL for the local model (e.g. http://localhost:8080).
    /// Required when `--local-model` is set; the proxy appends
    /// `/v1/chat/completions` to this base. Ignored when `--local-model`
    /// is unset.
    ///
    /// Source priority: CLI flag → `HEADROOM_PROXY_LOCAL_UPSTREAM` env var →
    /// default (None).
    #[arg(long = "local-upstream", env = "HEADROOM_PROXY_LOCAL_UPSTREAM")]
    pub local_upstream: Option<Url>,

    /// Additional model routes. Each value is
    /// `MODEL_NAME=UPSTREAM_URL[:openai[:TARGET_MODEL_ID]][:auth=ENV_VAR]`, where `:openai`
    /// (or its older spelling `:translate`) means "translate Anthropic format
    /// to OpenAI format". Model names ending in `*` are prefix-matched. Can be
    /// given multiple times or as a comma-separated list in
    /// `HEADROOM_PROXY_EXTRA_MODEL_ROUTES`.
    ///
    /// `TARGET_MODEL_ID` does two things. It overrides the model id sent
    /// upstream, so `MODEL_NAME` can be a discoverable `claude-*` id (Claude
    /// Code's gateway discovery only lists ids starting with `claude` or
    /// `anthropic`) while the real upstream id differs. It ALSO selects the
    /// endpoint: with a target the request goes to the agentic Responses API
    /// (`/v1/responses`, or the ChatGPT Codex backend under Codex auth);
    /// without one it goes to `/v1/chat/completions`. Codex needs the former.
    /// `:chat:TARGET_MODEL_ID` in place of `:openai:TARGET_MODEL_ID` keeps the
    /// rename but stays on `/v1/chat/completions`, for models served only there.
    ///
    /// `:auth=ENV_VAR` names the environment variable holding this route's
    /// bearer token — the name, so nothing written here is a secret. It also
    /// declares the route is not Codex-bound: without it, a route inherits
    /// whatever `--codex-auth-file` set up, which would send a live ChatGPT
    /// token and a `codex_cli_rs` originator to whatever host the URL names.
    /// The reserved name `:auth=none` (exact lowercase) declares a public
    /// anonymous upstream instead: no Authorization header is sent at all,
    /// and neither the Codex headers nor the caller's credentials are
    /// forwarded.
    ///
    /// Examples:
    ///   --extra-model-route "claude-grok-4.6=cursor:cursor-grok-4.6-high"
    ///   --extra-model-route "codex-*=https://api.openai.com/v1:openai"
    ///   --extra-model-route "claude-codex-terra=https://api.openai.com/v1:openai:gpt-5.6-terra"
    ///   --extra-model-route "claude-grok-4.6=https://api.x.ai/v1:openai:grok-4.6:auth=XAI_API_KEY"
    ///   --extra-model-route "claude-muse-spark-1.3=https://opencode.ai/zen/v1:openai:muse-spark-1.3-contributor-free:auth=none"
    ///   --extra-model-route "claude-deepseek-v4.1-flash=https://opencode.ai/zen/v1:chat:deepseek-v4.1-flash-free:auth=none"
    // The doc comment is also `--help` text (and docs/flags.md), so its
    // example URLs stay bare rather than wrapped in rustdoc's `<...>`.
    #[allow(rustdoc::bare_urls)]
    #[arg(long = "extra-model-route", env = "HEADROOM_PROXY_EXTRA_MODEL_ROUTES")]
    pub extra_model_routes: Vec<String>,

    /// Model IDs to advertise in `GET /v1/models` gateway discovery WITHOUT
    /// routing them: requests for these IDs keep falling through to the
    /// catch-all forwarder (full compression pipeline, caller's own
    /// credentials). Use it for subscription/passthrough models that must
    /// appear in discovery (Claude Desktop validates an explicit model list
    /// against discovery output) but must not take the routed path. Can be
    /// given multiple times or as a comma-separated list in
    /// `HEADROOM_PROXY_ADVERTISED_MODELS`. Only `claude*`/`anthropic*` IDs
    /// are listed (other clients ignore the rest); IDs already covered by a
    /// route are not duplicated.
    ///
    /// Example:
    ///   --advertise-model claude-sonnet-5-5 --advertise-model claude-opus-4-6
    #[arg(long = "advertise-model", env = "HEADROOM_PROXY_ADVERTISED_MODELS")]
    pub advertised_models: Vec<String>,

    /// Path to a Codex auth JSON file (default: ~/.codex/auth.json).
    /// When set and the file exists, the proxy reads the access_token
    /// and uses it as a Bearer token for OpenAI upstream requests.
    /// The token is re-read from disk on each request so Codex's
    /// refresh cycle is picked up without proxy restarts.
    ///
    /// Source priority: CLI flag → `HEADROOM_PROXY_CODEX_AUTH_FILE` env var →
    /// default (`~/.codex/auth.json` if it exists, None otherwise).
    #[arg(long = "codex-auth-file", env = "HEADROOM_PROXY_CODEX_AUTH_FILE")]
    pub codex_auth_file: Option<String>,

    /// Proxy run mode: "cache" (prioritize provider prefix cache
    /// stability, the default) or "token" (prioritize compression).
    /// Aliases like "token_headroom", "cost_savings" are normalized
    /// automatically.
    #[arg(long = "mode", env = "HEADROOM_MODE", default_value = "cache")]
    pub mode: String,

    /// Display name for the OpenAI-compatible upstream shown on the
    /// dashboard and in `/stats` (e.g. 'OpenRouter'). Overrides hostname
    /// detection from the configured upstream URL. Internal routing and
    /// pricing are unaffected. Port of upstream `--provider-name`.
    #[arg(long = "provider-name", env = "HEADROOM_PROVIDER_NAME")]
    pub provider_name: Option<String>,

    /// Master switch for output-token shaping. When enabled, the proxy
    /// appends verbosity steering to system prompts.
    #[arg(
        long = "output-shaper",
        env = "HEADROOM_OUTPUT_SHAPER",
        default_value_t = false
    )]
    pub output_shaper_enabled: bool,

    /// Share of conversations, 0-1, the output shaper leaves unsteered as
    /// the A/B control for the output-savings ledger. Assignment is per
    /// conversation, so no conversation's system prompt changes mid-session.
    /// 0 steers every conversation.
    #[arg(
        long = "output-holdout",
        env = "HEADROOM_OUTPUT_HOLDOUT",
        default_value_t = 0.0
    )]
    pub output_holdout: f64,

    /// Verbosity steering level 0-4. 0 = off, 1 = skip preamble,
    /// 2 = no restating context, 3 = conclusions only (default),
    /// 4 = minimum tokens.
    /// Applies only with `--output-shaper true`.
    #[arg(
        long = "verbosity-level",
        env = "HEADROOM_VERBOSITY_LEVEL",
        default_value_t = 3
    )]
    pub verbosity_level: i32,

    /// Enable semantic response caching. When `true`, identical
    /// non-streaming requests are served from an in-memory LRU cache
    /// instead of hitting upstream. Cache keys hash `{model, messages,
    /// system, tools, ...}` with `cache_control` annotations stripped
    /// so moved breakpoints don't fragment keys.
    ///
    /// Source priority: CLI flag → `HEADROOM_PROXY_CACHE_ENABLED`
    /// env var → default (`true`).
    #[arg(
        long = "cache",
        env = "HEADROOM_PROXY_CACHE_ENABLED",
        default_value_t = true,
        action = clap::ArgAction::Set,
    )]
    pub cache_enabled: bool,

    /// TTL for cached responses in seconds. Entries older than this
    /// are evicted on access.
    #[arg(
        long = "cache-ttl",
        env = "HEADROOM_PROXY_CACHE_TTL",
        default_value_t = 3600
    )]
    pub cache_ttl_seconds: u64,

    /// Maximum number of entries in the semantic response cache.
    /// Older entries are evicted LRU when the limit is reached.
    #[arg(
        long = "cache-max-entries",
        env = "HEADROOM_PROXY_CACHE_MAX_ENTRIES",
        default_value_t = 1000
    )]
    pub cache_max_entries: usize,

    /// CCR: inject the `headroom_retrieve` tool definition into
    /// outgoing LLM requests. Default `true`.
    #[arg(
        long = "ccr-inject-tool",
        env = "HEADROOM_CCR_INJECT_TOOL",
        default_value_t = true,
        action = clap::ArgAction::Set,
    )]
    pub ccr_inject_tool: bool,

    /// CCR: auto-handle `headroom_retrieve` tool calls server-side
    /// (retrieve context and continue the conversation). Default `true`.
    #[arg(
        long = "ccr-handle-responses",
        env = "HEADROOM_CCR_HANDLE_RESPONSES",
        default_value_t = true,
        action = clap::ArgAction::Set,
    )]
    pub ccr_handle_responses: bool,

    /// Orphan-turn continuation: a routed Responses turn (Spark) that stops
    /// text-only on a message the model labelled `phase: commentary` (a
    /// preamble to a tool call) gets one extra upstream round with a nudge,
    /// so the client sees the turn complete instead of a bare end_turn.
    /// Turns without that label never trigger. Default `true`.
    #[arg(
        long = "orphan-turn-continuation",
        env = "HEADROOM_ORPHAN_TURN_CONTINUATION",
        default_value_t = true,
        action = clap::ArgAction::Set,
    )]
    pub orphan_turn_continuation: bool,

    /// CCR: max rounds of retrieve-continue per response. Default `8`.
    #[arg(
        long = "ccr-max-retrieval-rounds",
        env = "HEADROOM_CCR_MAX_RETRIEVAL_ROUNDS",
        default_value_t = 8
    )]
    pub ccr_max_retrieval_rounds: usize,

    /// Retry upstream requests on transient errors (429, 5xx).
    /// Default `true`.
    #[arg(
        long = "retry",
        env = "HEADROOM_RETRY_ENABLED",
        default_value_t = true,
        action = clap::ArgAction::Set,
    )]
    pub retry_enabled: bool,

    /// Max retry attempts per upstream call. Default `3`.
    #[arg(
        long = "retry-max-attempts",
        env = "HEADROOM_RETRY_MAX_ATTEMPTS",
        default_value_t = 3
    )]
    pub retry_max_attempts: u32,

    /// Hold a Zen (opencode.ai) 429 past the fast retry budget instead of
    /// returning it. Default `true`.
    ///
    /// A Zen 429 kills the Claude Code turn (and its subagents) the moment
    /// it arrives, but it is also the signal `zen-rotate-watch.sh` rotates
    /// the VPN exit on (cooldown 120s, drain up to 90s). With the hold on,
    /// the proxy waits — bounded by `--retry-zen-hold-budget-ms` — so the
    /// turn lands on the fresh exit instead of dying before the rotation.
    #[arg(
        long = "retry-zen-hold",
        env = "HEADROOM_RETRY_ZEN_HOLD",
        default_value_t = true,
        action = clap::ArgAction::Set,
    )]
    pub retry_zen_hold_enabled: bool,

    /// Max time (ms) a Zen 429 is held while the VPN exit rotates before
    /// the proxy gives up and returns it. Default `0`: no limit, hold until
    /// Zen answers something other than 429.
    ///
    /// A returned 429 kills the Claude Code turn and every subagent under
    /// it, so a bounded hold only helps when the bound is never reached.
    /// The old 150s default (watcher cooldown 120s + drain + margin) ran
    /// out five times on 2026-09-14 while Zen stayed limited past one
    /// rotation. A client that stops waiting closes the connection, which
    /// drops the hold, so an unbounded hold cannot outlive its request.
    /// Set a positive value to restore the bounded behaviour; to skip the
    /// hold entirely use `--retry-zen-hold false`.
    #[arg(
        long = "retry-zen-hold-budget-ms",
        env = "HEADROOM_RETRY_ZEN_HOLD_BUDGET_MS",
        default_value_t = 0
    )]
    pub retry_zen_hold_budget_ms: u32,

    /// Max concurrent Zen (opencode.ai) sends. Default `10`. `0` disables.
    ///
    /// Zen 429s arrive in herds: 2026-09-14 saw 40 parallel 429s in one hour
    /// and a 7-wide subagent burst that truncated every turn in the same
    /// millisecond. Turns past the cap wait (bounded by
    /// `--retry-max-delay-ms`, then proceed without a slot) instead of
    /// firing into an upstream that is already shedding load.
    #[arg(
        long = "retry-zen-max-inflight",
        env = "HEADROOM_RETRY_ZEN_MAX_INFLIGHT",
        default_value_t = 10
    )]
    pub retry_zen_max_inflight: usize,

    /// Max time (ms) a Zen turn keeps trying once every egress lane has
    /// failed to connect. Default `60000`. `0` returns the 503 at once.
    ///
    /// A connect failure sends nothing, so the turn moves to another lane at
    /// once. Only when the lanes it tried all fail does it pause here, with
    /// capped backoff, instead of returning the 503 that ends a Claude Code
    /// agent. The 2026-09-25..29 logs show a single lane down for minutes
    /// while the others kept answering.
    #[arg(
        long = "retry-zen-transport-hold-ms",
        env = "HEADROOM_RETRY_ZEN_TRANSPORT_HOLD_MS",
        default_value_t = 60_000
    )]
    pub retry_zen_transport_hold_ms: u32,

    /// Max time (ms) a Zen turn keeps trying while Zen answers 5xx.
    /// Default `180000`. `0` returns the error once the fast attempts are spent.
    ///
    /// Zen answers `503 service_overloaded` ("the backend is temporarily
    /// overloaded") and now and then a bare 500 while the model behind it is
    /// short of capacity. That is not a lane fault, so no lane move helps: the
    /// turn pauses in capped backoff and re-sends. 2026-09-30 00:03-00:06 +04:
    /// 19 Spark turns died in one three-minute episode with only the fast
    /// attempts to their name.
    #[arg(
        long = "retry-zen-overload-hold-ms",
        env = "HEADROOM_RETRY_ZEN_OVERLOAD_HOLD_MS",
        default_value_t = 180_000
    )]
    pub retry_zen_overload_hold_ms: u32,

    /// Attempts for a 200 response whose SSE body opens with an error event.
    /// Default `6`.
    ///
    /// Anthropic reports overload inside the body when the client asked for a
    /// stream, and those outages run far longer than a transport blip: across
    /// 77 turns the proxy gave up on, the bursts lasted 27 to 245 seconds. At
    /// three attempts the loop waits about 3 seconds and clears 21% of them.
    /// Six waits about 31 seconds and clears 69%, which is where the curve
    /// bends — a seventh attempt doubles the wait for five more points.
    ///
    /// Retrying here is free of duplication risk: the error is the *first*
    /// event, so nothing has been forwarded and the bytes are still ours.
    #[arg(
        long = "retry-overload-max-attempts",
        env = "HEADROOM_RETRY_OVERLOAD_MAX_ATTEMPTS",
        default_value_t = 6
    )]
    pub retry_overload_max_attempts: u32,

    /// Bytes of a streamed response held back before it counts as committed.
    /// Default `2048`. `0` disables the mid-stream retry.
    ///
    /// A body that dies mid-stream cannot be re-sent blind: across 18 observed
    /// drops the parser had a content block open every time, 1 to 20 output
    /// tokens in, so a second attempt would splice two generations together.
    /// Holding the opening bytes keeps the response uncommitted long enough to
    /// start over instead.
    ///
    /// The trade is time to first paint: this much of every stream arrives in
    /// one burst rather than token by token. Raise it to cover later drops,
    /// lower it to hand the first token over sooner.
    ///
    /// 2 KiB was the first figure and it was too small — a drop at 2279 bytes
    /// truncated a turn, and the observed drop points run 641, 1129, 2122,
    /// 2279. The raise to 8 KiB was recorded in
    /// `docs/tls-record-corruption-wsl2.md` but only ever passed on the command
    /// line, so it reverted the moment the proxy was started without the flag —
    /// which is how it was back at 2048 on 2026-08-26 while the same corruption
    /// was live. The default is the fix; a figure that has to be remembered is
    /// not one.
    #[arg(
        long = "retry-stream-hold-bytes",
        env = "HEADROOM_RETRY_STREAM_HOLD_BYTES",
        default_value_t = 8192
    )]
    pub retry_stream_hold_bytes: usize,

    /// Base delay for exponential backoff in milliseconds. Default `1000`.
    #[arg(
        long = "retry-base-delay-ms",
        env = "HEADROOM_RETRY_BASE_DELAY_MS",
        default_value_t = 1000
    )]
    pub retry_base_delay_ms: u64,

    /// Ceiling on backoff delay in milliseconds. Default `30000`.
    #[arg(
        long = "retry-max-delay-ms",
        env = "HEADROOM_RETRY_MAX_DELAY_MS",
        default_value_t = 30000
    )]
    pub retry_max_delay_ms: u64,

    /// Enable cost tracking for upstream requests. Default `true`.
    #[arg(
        long = "cost-tracking",
        env = "HEADROOM_COST_TRACKING_ENABLED",
        default_value_t = true,
        action = clap::ArgAction::Set,
    )]
    pub cost_tracking_enabled: bool,

    /// Budget limit in USD. `None` (no flag) = unlimited.
    #[arg(long = "budget-limit-usd", env = "HEADROOM_BUDGET_LIMIT_USD")]
    pub budget_limit_usd: Option<f64>,

    /// Budget aggregation period: "hourly", "daily", or "monthly".
    /// Default "daily".
    #[arg(
        long = "budget-period",
        env = "HEADROOM_BUDGET_PERIOD",
        default_value = "daily"
    )]
    pub budget_period: String,

    /// Percentage of the request/token rate helpers cannot spend, so the
    /// lead keeps headroom. Applies only to requests carrying
    /// `x-headroom-fleet-id` with a role other than `lead`. 0 disables.
    #[arg(
        long = "fleet-lead-reserve-pct",
        env = "HEADROOM_FLEET_LEAD_RESERVE_PCT",
        default_value_t = 20.0
    )]
    pub fleet_lead_reserve_pct: f64,

    /// Gateway tool-call monitor for fleet traffic: a rule hit pauses the
    /// whole fleet until an operator resumes it. Only requests carrying
    /// `x-headroom-fleet-id` are ever inspected.
    #[arg(
        long = "fleet-monitor",
        env = "HEADROOM_FLEET_MONITOR",
        default_value_t = true,
        action = clap::ArgAction::Set,
    )]
    pub fleet_monitor: bool,

    /// Log fleet monitor hits (`fleet_monitor_would_block`, once per tool
    /// call) instead of blocking and pausing the fleet.
    #[arg(
        long = "fleet-monitor-log-only",
        env = "HEADROOM_FLEET_MONITOR_LOG_ONLY",
        default_value_t = false,
        action = clap::ArgAction::Set,
    )]
    pub fleet_monitor_log_only: bool,

    /// Treat every Claude Code session as a fleet: the session id names the
    /// fleet, a subagent or teammate is a `helper`, the main thread is the
    /// `lead`. Requests that already carry `x-headroom-fleet-id` keep theirs.
    #[arg(
        long = "fleet-from-claude-headers",
        env = "HEADROOM_FLEET_FROM_CLAUDE_HEADERS",
        default_value_t = false,
        action = clap::ArgAction::Set,
    )]
    pub fleet_from_claude_headers: bool,

    // ─── Compression tuning ──────────────────────────────────────────────
    /// Minimum token count before a message is eligible for compression.
    ///
    /// NO-OP: SmartCrusher has no such setting, and the live zone gates on
    /// per-type byte thresholds (512) instead. Mapping 200 tokens onto them
    /// would stop compressing blocks that compress today — see
    /// ideas/implemented/dead-crush-flags.md. Kept so existing flag files
    /// keep parsing.
    #[arg(
        long = "min-tokens-to-crush",
        env = "HEADROOM_MIN_TOKENS_TO_CRUSH",
        default_value_t = 200
    )]
    pub min_tokens_to_crush: usize,

    /// Max items to retain after SmartCrusher processing.
    ///
    /// Read once at startup, before the first request builds the crusher.
    #[arg(
        long = "max-items-after-crush",
        env = "HEADROOM_MAX_ITEMS_AFTER_CRUSH",
        default_value_t = 15
    )]
    pub max_items_after_crush: usize,

    /// Compression savings profile name.
    #[arg(
        long = "savings-profile",
        env = "HEADROOM_SAVINGS_PROFILE",
        default_value = "balanced"
    )]
    pub savings_profile: String,

    /// Target compression ratio (0.0 = auto).
    #[arg(
        long = "target-ratio",
        env = "HEADROOM_TARGET_RATIO",
        default_value_t = 0.0
    )]
    pub target_ratio: f64,

    /// Enable code-aware compressor for source code.
    ///
    /// Default off upstream (conservative rollout): the arm predates the
    /// flag and the library default stays on to preserve historical
    /// dispatch, but a default-config proxy boots with it OFF until the
    /// operator opts in. Our deployment pins `--code-aware true`
    /// (see `contrib/headroom-flags.sh`) to keep the measured behavior.
    #[arg(long = "code-aware", env = "HEADROOM_CODE_AWARE_ENABLED", default_value_t = false, action = clap::ArgAction::Set)]
    pub code_aware_enabled: bool,

    /// Disable the Kompress ML compressor entirely. Overrides
    /// `--enable-kompress`.
    #[arg(long = "disable-kompress", env = "HEADROOM_DISABLE_KOMPRESS", default_value_t = false, action = clap::ArgAction::Set)]
    pub disable_kompress: bool,

    /// When Kompress is disabled, route fall-through to passthrough.
    ///
    /// NO-OP: the live-zone dispatcher has no Kompress fallback. With
    /// Kompress off, plain text always passes through, which is what `true`
    /// selects in Python.
    #[arg(long = "disable-kompress-fallback", env = "HEADROOM_DISABLE_KOMPRESS_FALLBACK", default_value_t = true, action = clap::ArgAction::Set)]
    pub disable_kompress_fallback: bool,

    /// Disable Kompress for Anthropic provider only. Can only turn Kompress
    /// off; it never enables Kompress on its own.
    #[arg(long = "disable-kompress-anthropic", env = "HEADROOM_DISABLE_KOMPRESS_ANTHROPIC", default_value_t = false, action = clap::ArgAction::Set)]
    pub disable_kompress_anthropic: bool,

    /// Disable Kompress for OpenAI provider only (Chat Completions and
    /// Responses). Can only turn Kompress off.
    #[arg(long = "disable-kompress-openai", env = "HEADROOM_DISABLE_KOMPRESS_OPENAI", default_value_t = false, action = clap::ArgAction::Set)]
    pub disable_kompress_openai: bool,

    /// Force all compressible content through Kompress.
    ///
    /// NO-OP: not implemented on the Rust side. See
    /// ideas/kompress-enable-ab.md, where it is the forced arm.
    #[arg(long = "force-kompress-all", env = "HEADROOM_FORCE_KOMPRESS_ALL", default_value_t = false, action = clap::ArgAction::Set)]
    pub force_kompress_all: bool,

    /// Enable image token optimization.
    #[arg(long = "image-optimize", env = "HEADROOM_IMAGE_OPTIMIZE", default_value_t = true, action = clap::ArgAction::Set)]
    pub image_optimize: bool,

    /// Enable SmartCrusher compaction step.
    #[arg(long = "smart-crusher-compaction", env = "HEADROOM_SMART_CRUSHER_WITH_COMPACTION", default_value_t = true, action = clap::ArgAction::Set)]
    pub smart_crusher_with_compaction: bool,

    /// Gate compression of user-role messages.
    ///
    /// **Not wired. Setting this changes nothing.** Verified 2026-08-17: the
    /// field is read only by the `agent-savings` CLI subcommand, never on a
    /// serving path. `content_router::Config` carries a field of the same name
    /// that only a `SavingsProfile` ever writes and nothing reads, and
    /// `live_zone::DispatchConfig` declares one that is neither read nor
    /// written. `skip_user_messages`, which the doc comments say this overrides,
    /// is itself only declared and defaulted.
    #[arg(long = "compress-user-messages", env = "HEADROOM_COMPRESS_USER_MESSAGES", default_value_t = true, action = clap::ArgAction::Set, value_parser = parse_bool_flag)]
    pub compress_user_messages: bool,

    /// Gate compression of system-role messages.
    ///
    /// **Not wired. Setting this changes nothing.** Same three dead layers as
    /// `compress_user_messages` above.
    #[arg(long = "compress-system-messages", env = "HEADROOM_COMPRESS_SYSTEM_MESSAGES", default_value_t = true, action = clap::ArgAction::Set, value_parser = parse_bool_flag)]
    pub compress_system_messages: bool,

    /// Number of most recent messages to protect from compression.
    ///
    /// **Not wired. Setting this changes nothing.** Accepted so the
    /// `agent-savings` profile exports (`2`, `4`, `0`) parse; as a bool it
    /// refused them and the proxy would not start. Python reads it as an int.
    #[arg(long = "protect-recent", env = "HEADROOM_PROTECT_RECENT")]
    pub protect_recent: Option<u32>,

    /// Protect analysis context from compression.
    #[arg(long = "protect-analysis-context", env = "HEADROOM_PROTECT_ANALYSIS_CONTEXT", default_value_t = false, action = clap::ArgAction::Set, value_parser = parse_bool_flag)]
    pub protect_analysis_context: bool,

    /// Accuracy guard string for compression safety.
    #[arg(
        long = "accuracy-guard",
        env = "HEADROOM_ACCURACY_GUARD",
        default_value = ""
    )]
    pub accuracy_guard: String,

    /// Enable lossless-only compression mode.
    #[arg(long = "lossless", env = "HEADROOM_LOSSLESS", default_value_t = false, action = clap::ArgAction::Set)]
    pub lossless: bool,

    // ─── CCR extensions ──────────────────────────────────────────────────
    /// CCR: inject retrieval markers into compressed output.
    #[arg(long = "ccr-inject-marker", env = "HEADROOM_CCR_INJECT_MARKER", default_value_t = true, action = clap::ArgAction::Set)]
    pub ccr_inject_marker: bool,

    // `--ccr-inject-system-instructions`, `--fallback` and
    // `--fallback-provider` used to live here. Nothing ever read them: they
    // were parsed, copied into `Config`, and that was the end of it. A flag
    // that advertises a feature the binary does not have is worse than no
    // flag, so they are gone rather than defaulted off. Cross-provider
    // fallback needs a real implementation before it needs a switch.

    // ─── Tool filtering ──────────────────────────────────────────────────
    /// Comma-separated tool names to exclude from compression.
    ///
    /// Defaults to Python's `DEFAULT_EXCLUDE_TOOLS`: file and search results
    /// are what the model is most likely to need verbatim, and the
    /// `all_messages` path compresses without storing an original to retrieve,
    /// so a summarized file read cannot be undone. Pass `--exclude-tools ""`
    /// to compress them anyway.
    ///
    /// Honored on all three live-zone paths — Anthropic `/v1/messages`,
    /// OpenAI Chat Completions, and OpenAI Responses (FINDING-017 fixed):
    /// an excluded tool's output never reaches a lossy compressor
    /// (verbatim/byte-exact members pass through untouched, others get the
    /// reversible lossless fold only).
    #[arg(
        long = "exclude-tools",
        env = "HEADROOM_EXCLUDE_TOOLS",
        default_value = headroom_core::tool_exclusion::DEFAULT_EXCLUDE_TOOLS_CSV
    )]
    pub exclude_tools: String,

    /// Comma-separated tool names whose results must not be lossy-compressed.
    #[arg(
        long = "protect-tool-results",
        env = "HEADROOM_PROTECT_TOOL_RESULTS",
        default_value = ""
    )]
    pub protect_tool_results: String,

    // ─── Read lifecycle ──────────────────────────────────────────────────
    /// Enable read lifecycle tracking.
    ///
    /// NO-OP (2026-09-14, FINDING-019): nothing on the live proxy path
    /// reads this — `ReadLifecycleManager::apply` runs only inside
    /// `cold_recompact_messages` (cold-prefix fork, always-on, ignores the
    /// flag) and `classify()` for retrieval-time stale warnings. Wiring the
    /// flag into the Anthropic handler like Python does (content_router.py
    /// pre-process) changes forwarded bytes and needs an A/B, not a silent
    /// change. Kept declared so existing flag files keep parsing.
    #[arg(long = "read-lifecycle", env = "HEADROOM_READ_LIFECYCLE", default_value_t = false, action = clap::ArgAction::Set)]
    pub read_lifecycle: bool,

    /// Enable read maturation (hold fresh reads verbatim, mature when quiet).
    ///
    /// NO-OP (2026-09-14, FINDING-019): `ReadMaturationManager` has zero
    /// proxy callers — the Python handler wiring (anthropic.py:2290) was
    /// never ported. Same status as `--read-lifecycle` above: kept declared
    /// for flag-file compat, wiring needs an A/B first.
    #[arg(long = "read-maturation", env = "HEADROOM_READ_MATURATION", default_value_t = false, action = clap::ArgAction::Set)]
    pub read_maturation: bool,

    // ─── Infrastructure ──────────────────────────────────────────────────
    /// Stateless mode: disable filesystem writes.
    #[arg(long = "stateless", env = "HEADROOM_STATELESS", default_value_t = false, action = clap::ArgAction::Set)]
    pub stateless: bool,

    /// Proxy auth token for inbound requests.
    #[arg(
        long = "proxy-token",
        env = "HEADROOM_PROXY_TOKEN",
        hide_env_values = true
    )]
    pub proxy_token: Option<String>,

    /// Offline mode: disable all outbound network egress.
    #[arg(long = "offline", env = "HEADROOM_OFFLINE", default_value_t = false, action = clap::ArgAction::Set)]
    pub offline: bool,

    // ─── Concurrency ─────────────────────────────────────────────────────
    /// Pre-upstream concurrency limit (semaphore).
    #[arg(
        long = "anthropic-pre-upstream-concurrency",
        env = "HEADROOM_ANTHROPIC_PRE_UPSTREAM_CONCURRENCY",
        default_value_t = 1000
    )]
    pub anthropic_pre_upstream_concurrency: usize,

    /// Compression worker threadpool size.
    #[arg(
        long = "compression-max-workers",
        env = "HEADROOM_COMPRESSION_MAX_WORKERS",
        default_value_t = 4
    )]
    pub compression_max_workers: usize,

    /// Azure AI Foundry upstream base URL for `/anthropic/v1/messages`
    /// requests (e.g. `https://{resource}.services.ai.azure.com/anthropic`).
    /// Matches the Python proxy's `ANTHROPIC_FOUNDRY_BASE_URL` handling
    /// (`headroom/providers/registry.py::resolve_api_overrides`). When
    /// unset, falls back to derivation from `--foundry-resource`, then
    /// to `--upstream`.
    ///
    /// Source priority: CLI flag → `ANTHROPIC_FOUNDRY_BASE_URL` env
    /// var → derived from `--foundry-resource` → none.
    #[arg(long = "foundry-base-url", env = "ANTHROPIC_FOUNDRY_BASE_URL")]
    pub foundry_base_url: Option<Url>,

    /// Azure AI Foundry resource name. When `--foundry-base-url` is
    /// unset, the Foundry upstream is derived as
    /// `https://{resource}.services.ai.azure.com/anthropic` — the same
    /// derivation Claude Code performs internally and that the Python
    /// side implements in `headroom/cli/wrap.py::_foundry_upstream_url`.
    ///
    /// Source priority: CLI flag → `ANTHROPIC_FOUNDRY_RESOURCE` env
    /// var → none.
    #[arg(long = "foundry-resource", env = "ANTHROPIC_FOUNDRY_RESOURCE")]
    pub foundry_resource: Option<String>,
    /// Native savings stats: record per-request savings/cost
    /// telemetry and serve `/stats`, `/stats/timeseries`,
    /// `/stats/events`, and `/dashboard`. When disabled, nothing is
    /// recorded and those paths fall through to the catch-all
    /// forwarder (i.e. they reach the upstream, matching the
    /// pre-feature behaviour).
    ///
    /// Source priority: CLI flag → `HEADROOM_PROXY_STATS` env var →
    /// default (`false`).
    #[arg(
        long = "stats",
        env = "HEADROOM_PROXY_STATS",
        default_value_t = false,
        action = clap::ArgAction::Set,
    )]
    pub stats: bool,

    /// Where the savings ledger persists its state. When unset, the
    /// proxy uses `$HEADROOM_WORKSPACE_DIR/native_stats.json` when
    /// that env var is set (how the Python proxy resolves its
    /// workspace), else `~/.headroom/native_stats.json`; if no home
    /// directory can be resolved, stats stay in-memory (logged).
    ///
    /// Source priority: CLI flag → `HEADROOM_PROXY_STATS_PATH`
    /// env var → workspace-derived default.
    #[arg(long = "stats-path", env = "HEADROOM_PROXY_STATS_PATH")]
    pub stats_path: Option<std::path::PathBuf>,
}

fn parse_duration(s: &str) -> Result<Duration, String> {
    humantime::parse_duration(s).map_err(|e| format!("invalid duration `{s}`: {e}"))
}

/// A boolean written the way a shell writes one, not only clap's spelling.
///
/// Clap's own bool parser takes `true`/`false` and nothing else. The launcher
/// in `headroom/cli/proxy.py` sets `HEADROOM_MEMORY_ENABLED` to `1` or `0` on
/// every run, so the proxy refused to start with `invalid value '0'` — with
/// memory off as readily as on.
fn parse_bool_flag(s: &str) -> Result<bool, String> {
    match s.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        other => Err(format!(
            "expected a boolean (true/false, 1/0, yes/no, on/off), got `{other}`"
        )),
    }
}

fn parse_rollout_channel(value: &str) -> Result<String, String> {
    value
        .parse::<RolloutChannel>()
        .map(|channel| channel.as_str().to_owned())
        .map_err(|_| {
            format!("unknown rollout channel `{value}` (valid: stable, beta, canary, dev)")
        })
}

fn parse_rollout_features(value: &str) -> Result<String, String> {
    let valid = feature_names();
    let unknown: Vec<_> = split_feature_names(value)
        .into_iter()
        .filter(|name| !valid.contains(name.as_str()))
        .collect();
    if unknown.is_empty() {
        Ok(value.to_owned())
    } else {
        Err(format!(
            "unknown rollout feature(s): {}; valid: {}",
            unknown.join(", "),
            valid.into_iter().collect::<Vec<_>>().join(", ")
        ))
    }
}

fn parse_bytes(s: &str) -> Result<u64, String> {
    s.parse::<bytesize::ByteSize>()
        .map(|b| b.as_u64())
        .map_err(|e| format!("invalid byte size `{s}`: {e}"))
}

/// One Phase E byte-mutating pass. See [`PhaseEPassPolicy`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PhaseEPass {
    /// PR-E1: deterministic `tools[]` sort.
    E1,
    /// PR-E2: recursive schema-key sort.
    E2,
    /// PR-E3: Anthropic `cache_control` auto-placement.
    E3,
    /// PR-E4: OpenAI `prompt_cache_key` injection.
    E4,
}

impl PhaseEPass {
    fn parse_token(token: &str) -> Option<Self> {
        match token.trim().to_ascii_lowercase().as_str() {
            "e1" => Some(Self::E1),
            "e2" => Some(Self::E2),
            "e3" => Some(Self::E3),
            "e4" => Some(Self::E4),
            _ => None,
        }
    }
}

/// Phase E per-pass, per-path enable set, parsed once from the
/// `--phase-e-*-passes` flags. A pass listed for a path runs on that
/// path (subject to the usual auth-mode + marker gates); a pass
/// absent for a path is skipped with `reason = "pass_disabled"`.
/// Tokens naming passes that never run on a path (e.g. `e3` for
/// chat) are inert. Mirrors the [`PrunePolicy`][crate::cache_stabilization::tool_prune::PrunePolicy]
/// precedent: CLI strings parsed once in the constructor, struct
/// consulted on the hot path.
#[derive(Debug, Clone)]
pub struct PhaseEPassPolicy {
    pub anthropic: std::collections::BTreeSet<PhaseEPass>,
    pub chat: std::collections::BTreeSet<PhaseEPass>,
    pub responses: std::collections::BTreeSet<PhaseEPass>,
}

impl PhaseEPassPolicy {
    pub fn allows_anthropic(&self, pass: PhaseEPass) -> bool {
        self.anthropic.contains(&pass)
    }
    pub fn allows_chat(&self, pass: PhaseEPass) -> bool {
        self.chat.contains(&pass)
    }
    pub fn allows_responses(&self, pass: PhaseEPass) -> bool {
        self.responses.contains(&pass)
    }
}

impl Default for PhaseEPassPolicy {
    /// All passes on every path — the pre-selector behavior. Tests
    /// and non-forward callers (batch, gemini, bedrock) run through
    /// this default.
    fn default() -> Self {
        use PhaseEPass::{E1, E2, E3, E4};
        Self {
            anthropic: [E1, E2, E3, E4].into_iter().collect(),
            chat: [E1, E2, E3, E4].into_iter().collect(),
            responses: [E1, E2, E3, E4].into_iter().collect(),
        }
    }
}

/// Validate one `--phase-e-*-passes` value: comma-separated
/// `e1..e4` tokens (case-insensitive); empty disables every pass on
/// that path.
fn parse_phase_e_passes(value: &str) -> Result<String, String> {
    let unknown: Vec<_> = value
        .split(',')
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .filter(|t| PhaseEPass::parse_token(t).is_none())
        .collect();
    if unknown.is_empty() {
        Ok(value.to_owned())
    } else {
        Err(format!(
            "unknown phase-e pass(es): {}; valid: e1, e2, e3, e4",
            unknown.join(", ")
        ))
    }
}

/// Build the Phase E policy from the three validated CLI/env flag
/// values. Runs in the constructor; the `value_parser` already
/// rejected unknown tokens, so unknown entries are unreachable and
/// filtered defensively.
fn parse_phase_e_policy(anthropic: &str, chat: &str, responses: &str) -> PhaseEPassPolicy {
    fn split(raw: &str) -> std::collections::BTreeSet<PhaseEPass> {
        raw.split(',').filter_map(PhaseEPass::parse_token).collect()
    }
    PhaseEPassPolicy {
        anthropic: split(anthropic),
        chat: split(chat),
        responses: split(responses),
    }
}

/// Build the tool-pruning policy from the three comma-separated CLI/env flags.
/// Empty / whitespace-only entries are ignored; an absent flag is an empty set.
/// When all are `None`, the resulting policy `is_noop()` (passthrough).
fn parse_prune_policy(
    keep_tools: Option<&str>,
    drop_mcp: Option<&str>,
    drop_tools: Option<&str>,
) -> crate::cache_stabilization::tool_prune::PrunePolicy {
    fn split(s: Option<&str>) -> std::collections::BTreeSet<String> {
        s.into_iter()
            .flat_map(|raw| raw.split(','))
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_string)
            .collect()
    }
    crate::cache_stabilization::tool_prune::PrunePolicy {
        keep_names: split(keep_tools),
        drop_mcp_servers: split(drop_mcp),
        drop_names: split(drop_tools),
    }
}

/// A model-to-upstream routing rule.
#[derive(Debug, Clone)]
pub struct ProviderRoute {
    /// Model name prefix to match (exact match, or trailing `*` for prefix).
    pub model_prefix: String,
    /// Whether this is a prefix match (model_prefix ends with `*`).
    pub prefix_match: bool,
    /// Upstream URL to route matching requests to.
    pub upstream: Option<Url>,
    /// Whether to translate Anthropic format → OpenAI format.
    pub translate: bool,
    /// When set, route through the `cursor-agent` CLI instead of an HTTP
    /// upstream. The value is the Cursor model id, e.g.
    /// `cursor-grok-4.6-high`. See `crate::cursor`.
    ///
    /// A `{effort}` in the id is replaced per request with the level the
    /// client asked for, so `cursor-grok-4.6-{effort}` lets one alias cover
    /// every tier and `/effort` drive it. See
    /// [`ProviderRoute::resolve_cursor_agent`].
    pub cursor_agent: Option<String>,
    /// When set, overrides the `model` field sent to the upstream after
    /// translation. Lets `model_prefix` be a discoverable id (e.g.
    /// `claude-codex-5.5`, satisfying Claude Code's gateway-discovery
    /// filter) while the real upstream model id (e.g. `gpt-5.5`) differs.
    pub target_model: Option<String>,
    /// Name of the environment variable holding this route's bearer token.
    ///
    /// The *name*, never the token: the flags file that spells these routes
    /// out is a plain shell script the operator edits and greps, and it holds
    /// no secrets today. The value is read once per request, at the moment the
    /// upstream headers are built.
    ///
    /// The reserved name `none` declares the route carries no credential at
    /// all: the upstream gets no Authorization header (and none of the Codex
    /// identity headers either). For a public anonymous upstream such as
    /// OpenCode Zen's free tier.
    ///
    /// Setting this also declares the route is not Codex-bound, so it never
    /// gets the ChatGPT bearer token, the `codex_cli_rs` originator or the
    /// Codex session headers. Without it the route keeps the old behavior:
    /// Codex headers when `--codex-auth-file` is set, the caller's
    /// `Authorization` otherwise.
    pub auth_env: Option<String>,
    /// Speak Chat Completions even though `target_model` is set. Written
    /// `:chat:TARGET`. A target normally selects the Responses API; this
    /// keeps the rename for models served only over Chat Completions
    /// (Zen's `deepseek-v4.1-flash-free`), so they can have a `claude-*`
    /// alias.
    pub chat: bool,
}

impl ProviderRoute {
    /// The Cursor model id to run, with `{effort}` filled in.
    ///
    /// Provider quirk (P6): the mapping itself lives in
    /// [`crate::routed::quirks::resolve_cursor_model`]; this stays so the
    /// route's other callers (`route_resolve`, `count_tokens`, config
    /// snapshots) keep one call shape.
    pub fn resolve_cursor_agent(&self, effort: Option<&str>) -> Option<String> {
        let id = self.cursor_agent.as_deref()?;
        Some(crate::routed::quirks::resolve_cursor_model(id, effort))
    }

    pub fn matches(&self, model: &str) -> bool {
        if self.prefix_match {
            model.starts_with(self.model_prefix.trim_end_matches('*'))
        } else {
            model == self.model_prefix
        }
    }
}

/// Parse `MODEL_NAME=UPSTREAM_URL[:translate[:TARGET_MODEL_ID]]` or
/// `MODEL_NAME=cursor:MODEL_ID` into a `ProviderRoute`. `TARGET_MODEL_ID` lets
/// `MODEL_NAME` be a discoverable id (e.g. `claude-codex-5.5`, to satisfy
/// Claude Code's gateway-discovery filter) while the real upstream model id
/// (e.g. `gpt-5.5`) differs.
/// Parse the `HEADROOM_BEDROCK_MODEL_MAP` operator override.
///
/// Comma-separated `name=target` pairs. Whitespace around each pair is
/// trimmed; blank or malformed (no `=`) entries are skipped. Mirrors
/// Python's `_parse_bedrock_model_overrides` (#1795) including its
/// `partition("=")` semantics — the first `=` splits, everything after
/// it (including further `=` chars) belongs to the value.
pub fn parse_bedrock_model_map(raw: Option<&str>) -> HashMap<String, String> {
    let mut overrides = HashMap::new();
    let Some(raw) = raw else {
        return overrides;
    };
    for pair in raw.split(',') {
        let pair = pair.trim();
        if pair.is_empty() {
            continue;
        }
        let Some((name, target)) = pair.split_once('=') else {
            let preview: String = pair.chars().take(64).collect();
            tracing::warn!(
                event = "config_bedrock_map_malformed",
                pair = %preview,
                "ignoring malformed HEADROOM_BEDROCK_MODEL_MAP entry (expected name=target)"
            );
            continue;
        };
        let name = name.trim();
        let target = target.trim();
        if !name.is_empty() && !target.is_empty() {
            overrides.insert(name.to_string(), target.to_string());
        } else {
            let preview: String = pair.chars().take(64).collect();
            tracing::warn!(
                event = "config_bedrock_map_malformed",
                pair = %preview,
                "ignoring malformed HEADROOM_BEDROCK_MODEL_MAP entry (empty name or target)"
            );
        }
    }
    overrides
}

/// Warn about routes that translate to OpenAI but never reach the agentic API.
///
/// The endpoint family is chosen by whether a route carries a `TARGET_MODEL_ID`,
/// not by the translate keyword:
///
/// - `URL:openai:TARGET` -> `/v1/responses` (or the ChatGPT Codex backend)
/// - `URL:openai`        -> `/v1/chat/completions`
///
/// A Codex setup needs the first. Writing the second is easy, looks right, and
/// fails later as an upstream auth or 404 error rather than a config error —
/// a ChatGPT bearer token is not accepted by `api.openai.com`. Warning at
/// startup turns a confusing runtime failure into an obvious one.
///
/// Only warns when Codex auth is actually configured, so operators legitimately
/// pointing a route at a chat-completions backend are not nagged.
fn is_ambiguous_codex_route(route: &ProviderRoute) -> bool {
    // A route carrying its own credential is not Codex-bound, so it never sees
    // the ChatGPT bearer token this warning is about.
    route.auth_env.is_none()
        && route.translate
        && route.target_model.is_none()
        && route
            .upstream
            .as_ref()
            .and_then(|u| u.host_str())
            .is_some_and(|h| h == "api.openai.com")
}

pub fn warn_on_ambiguous_codex_routes(routes: &[ProviderRoute], codex_auth_file: Option<&str>) {
    if codex_auth_file.is_none() {
        return;
    }
    for route in routes {
        if is_ambiguous_codex_route(route) {
            tracing::warn!(
                event = "config_route_missing_target",
                model = %route.model_prefix,
                upstream = ?route.upstream,
                "model route translates to OpenAI but has no TARGET_MODEL_ID, so it \
                 routes to /v1/chat/completions, not the agentic Responses API. \
                 Codex auth is configured, which suggests this was meant to be \
                 '<url>:openai:<target-model-id>'."
            );
        }
    }
}

/// Warn about routes that can never match because an earlier route covers them.
///
/// Route lookup takes the first match, so a second route sharing a name with an
/// earlier one — or any route already swallowed by an earlier `*` prefix — is
/// dead config. Nothing rejects it and nothing logs it: requests just quietly
/// go to the first route, which looks identical to the route working. Writing
/// three variants of one model under the same name is the easy version of this
/// mistake, and the symptom is that switching models does nothing.
pub fn warn_on_shadowed_routes(routes: &[ProviderRoute]) {
    for (model, shadowed_by) in shadowed_routes(routes) {
        tracing::warn!(
            event = "config_route_shadowed",
            model = %model,
            shadowed_by = %shadowed_by,
            "model route is unreachable: an earlier route already matches this name, \
             and the first match wins. Requests for it go to the earlier route. \
             Give each route a distinct model name."
        );
    }
}

/// Pairs of `(unreachable route, the earlier route that swallows it)`.
fn shadowed_routes(routes: &[ProviderRoute]) -> Vec<(&str, &str)> {
    routes
        .iter()
        .enumerate()
        .filter_map(|(i, route)| {
            let shadow = routes[..i]
                .iter()
                .find(|earlier| earlier.matches(&route.model_prefix))?;
            Some((route.model_prefix.as_str(), shadow.model_prefix.as_str()))
        })
        .collect()
}

/// Keywords that turn on Anthropic -> OpenAI format translation in a route spec.
///
/// `translate` is the original spelling and stays supported forever; `openai`
/// is the clearer synonym, since what the flag actually does is convert the
/// request into OpenAI's format. They are exact aliases — same parsing, same
/// behaviour.
///
/// Note the keyword only selects the *format*. Whether the request goes to the
/// agentic Responses API or to chat-completions is decided by the presence of
/// `TARGET_MODEL_ID`, not by which keyword is used. See
/// [`warn_on_ambiguous_codex_routes`].
const TRANSLATE_KEYWORDS: [&str; 2] = ["translate", "openai"];

/// Keyword for a translated route that keeps Chat Completions with a
/// `TARGET_MODEL_ID` (see [`ProviderRoute::chat`]).
const CHAT_KEYWORD: &str = "chat";

/// The `:auth=` marker introducing a route's own credential.
const AUTH_MARKER: &str = ":auth=";

/// Split a trailing `:auth=ENV_VAR` off a route spec's right-hand side.
///
/// Taken before the translate keywords are scanned, because that scan treats
/// everything after `:translate:` as the target model id and would otherwise
/// swallow the marker whole.
///
/// The name has to look like a shell variable — `[A-Za-z_][A-Za-z0-9_]*` — so
/// a target model id containing `:auth=` (there is no such id, but the parser
/// should not depend on that) can never be mistaken for one.
fn split_auth_env(rest: &str) -> Result<(&str, Option<String>), String> {
    let Some(idx) = rest.rfind(AUTH_MARKER) else {
        return Ok((rest, None));
    };
    let name = rest[idx + AUTH_MARKER.len()..].trim();
    if name.is_empty() {
        return Err(format!(
            "expected an env-var name after {AUTH_MARKER} in {rest}"
        ));
    }
    let shaped = name
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !shaped {
        return Err(format!(
            "'{name}' is not an environment variable name. {AUTH_MARKER} takes the \
             name of the variable holding the token, not the token itself."
        ));
    }
    Ok((&rest[..idx], Some(name.to_string())))
}

fn parse_model_route(spec: &str) -> Result<ProviderRoute, String> {
    let (model, rest) = spec.split_once('=').ok_or_else(|| {
        format!(
            "expected MODEL=URL[:translate[:TARGET_ID]][:auth=ENV_VAR], \
             MODEL=URL:chat:TARGET_ID[:auth=ENV_VAR] or MODEL=cursor:ID, got: {spec}"
        )
    })?;
    let model = model.trim().to_string();
    let prefix_match = model.ends_with('*');

    // `cursor:MODEL_ID` selects the subprocess transport, which has no URL.
    if let Some(cursor_model) = rest.strip_prefix("cursor:") {
        return Ok(ProviderRoute {
            model_prefix: model,
            prefix_match,
            upstream: None,
            translate: false,
            cursor_agent: Some(cursor_model.trim().to_string()),
            target_model: None,
            auth_env: None,
            chat: false,
        });
    }

    let (rest, auth_env) = split_auth_env(rest)?;

    // Check for a trailing `:<kw>` or `:<kw>:TARGET_ID` suffix, where `<kw>`
    // is any of TRANSLATE_KEYWORDS (but not `://` from the scheme).
    let mut parsed_suffix = None;
    let mut chat = false;
    for kw in TRANSLATE_KEYWORDS
        .into_iter()
        .chain(["anthropic", CHAT_KEYWORD])
    {
        let with_target = format!(":{kw}:");
        if let Some(idx) = rest.find(&with_target) {
            let target = rest[idx + with_target.len()..].trim();
            if target.is_empty() {
                return Err(format!(
                    "expected non-empty TARGET_MODEL_ID after :{kw}: in {spec}"
                ));
            }
            parsed_suffix = Some((&rest[..idx], kw != "anthropic", Some(target.to_string())));
            chat = kw == CHAT_KEYWORD;
            break;
        }
        let bare = format!(":{kw}");
        if rest.ends_with(&bare) {
            if kw == "anthropic" || kw == CHAT_KEYWORD {
                return Err(format!("expected :{kw}:TARGET_MODEL_ID in {spec}"));
            }
            parsed_suffix = Some((&rest[..rest.len() - bare.len()], true, None));
            break;
        }
    }
    let (url_str, translate, target_model) = parsed_suffix.unwrap_or((rest, false, None));

    let url_str = url_str.trim();
    let upstream: Url = url_str
        .parse()
        .map_err(|e| format!("invalid URL '{url_str}': {e}"))?;

    Ok(ProviderRoute {
        model_prefix: model,
        prefix_match,
        upstream: Some(upstream),
        translate,
        cursor_agent: None,
        target_model,
        auth_env,
        chat,
    })
}

/// Resolved configuration used by the running server.
#[derive(Debug, Clone)]
pub struct Config {
    /// Runtime rollout state resolved from CLI/env.
    pub rollout: RolloutSnapshot,
    pub listen: SocketAddr,
    /// Unix socket path to serve on instead of `listen` (`None` = TCP).
    pub uds: Option<std::path::PathBuf>,
    /// Gate the Prometheus `/metrics` endpoint to loopback clients.
    /// Default `false`; recommend `true` when `listen` is non-loopback.
    pub metrics_require_loopback: bool,
    pub upstream: Url,
    pub upstream_timeout: Duration,
    pub upstream_connect_timeout: Duration,
    /// Bound on the upstream write phase. See the CLI flag of the same
    /// name. reqwest exposes no per-phase write knob, so the shared
    /// client's total timeout still bounds the send; this value is
    /// honored on paths that set their own per-request bound (the
    /// Codex WS→HTTP fallback).
    pub upstream_write_timeout: Duration,
    /// Idle keepalive pool TTL. See the CLI flag of the same name.
    pub pool_idle_timeout: Duration,
    /// Provider-only HTTP proxy for upstream calls. See the CLI arg of
    /// the same name; scoped to the provider HTTP client, never exported
    /// to the process environment.
    pub http_proxy: Option<String>,
    /// Zen-only proxy transports assigned with sticky stream affinity. Values
    /// are read from `HEADROOM_ZEN_HTTP_PROXY_POOL` before the async runtime
    /// starts; they are intentionally not a CLI option because URLs may
    /// contain credentials. Claude and Codex do not use this pool.
    pub zen_http_proxy_pool: Vec<String>,
    pub max_body_bytes: u64,
    pub log_level: String,
    pub rewrite_host: bool,
    /// Upstream is the Headroom Python proxy (`--python-upstream`).
    pub python_upstream: bool,
    pub graceful_shutdown_timeout: Duration,
    /// Master switch for the LLM compression interceptor. When `false`,
    /// the proxy is pure streaming passthrough and never buffers a body.
    pub compression: bool,
    /// Effective ceiling for compression-time body buffering.
    /// Inherits `max_body_bytes` when not overridden. Bodies larger
    /// than this still forward, just unchanged.
    pub compression_max_body_bytes: u64,
    /// Policy mode for compression on `/v1/messages`. `Off` is
    /// byte-faithful passthrough; `LiveZone` routes the request
    /// through the headroom-core live-zone dispatcher, which
    /// compresses eligible live-zone blocks via its per-content-type
    /// compressor table.
    pub compression_mode: CompressionMode,
    /// Cross-turn verbatim de-dup post-pass over tool outputs.
    /// Off by default (parity with Python's
    /// `enable_cross_turn_dedup = False`). Only active when the
    /// compression pipeline itself runs (`compression_mode` is not
    /// `Off`).
    pub enable_cross_turn_dedup: bool,
    /// Newest messages whose user text the routed path never folds; `0` = off.
    pub cross_turn_dedup_user_text_tail: usize,
    /// Inject Anthropic context-editing directives into `/v1/messages`.
    pub context_edit: bool,
    /// `clear_tool_uses`: keep this many most-recent tool results.
    pub context_edit_keep_tool_uses: u64,
    /// `clear_tool_uses`: input-token trigger threshold.
    pub context_edit_trigger_tokens: u64,
    /// `clear_tool_uses`: leave conversations shorter than this many messages
    /// alone, so short ones never pay the one-time entry fee.
    pub context_edit_min_messages: usize,
    /// `clear_tool_uses`: skip the strategy unless it clears at least this many
    /// tokens.
    pub context_edit_clear_at_least: Option<u64>,
    /// When `Some(n)`, set `clear_thinking` to keep `n` thinking turns,
    /// overriding the `keep: "all"` the client sends.
    pub context_edit_keep_thinking: Option<u64>,
    /// Tool-pruning (A4) policy, parsed once from `--prune-keep-tools` /
    /// `--prune-drop-mcp`. `is_noop()` when neither flag is set (passthrough).
    pub tool_prune_policy: crate::cache_stabilization::tool_prune::PrunePolicy,
    /// Phase E per-pass, per-path enable set, parsed once from
    /// `--phase-e-anthropic-passes` / `--phase-e-chat-passes` /
    /// `--phase-e-responses-passes`. Defaults run every pass that
    /// exists on each path.
    pub phase_e_passes: PhaseEPassPolicy,
    /// Cost-aware model routing (issue #1706). Disabled unless
    /// `HEADROOM_MODEL_ROUTER_ENABLED` is truthy and `HEADROOM_MODEL_ROUTES`
    /// parses. Distinct from `model_routes`, which selects an *upstream* by
    /// model name; this rewrites the model itself based on request size.
    pub model_router: crate::model_router::ModelRouterConfig,
    /// Whether the live-zone dispatcher derives `frozen_message_count`
    /// automatically from customer `cache_control` markers. PR-A4
    /// adds the derivation function (`compute_frozen_count`); Phase
    /// B's dispatcher consumes the resolved value here.
    pub cache_control_auto_frozen: CacheControlAutoFrozen,
    /// Phase F PR-F2.1: gate per-auth-mode `CompressionPolicy`
    /// enforcement. `Enabled` by default (from c5/5 onward).
    pub auth_mode_policy_enforcement: AuthModePolicyEnforcement,
    /// Whether to strip internal `x-headroom-*` headers from
    /// upstream-bound requests. PR-A5 default-on guard against
    /// fingerprinting / leakage of internal flags.
    pub strip_internal_headers: StripInternalHeaders,
    /// Session-sticky provider beta headers (parity port of the
    /// Python `SessionBetaTracker`, PR-A6). Default `enabled`.
    pub beta_header_sticky: BetaHeaderSticky,
    /// PR-C4: enable the `/v1/responses` streaming pipeline (SSE
    /// state-machine + telemetry tee). Default `true`.
    pub enable_responses_streaming: bool,
    /// PR-C4: enable the `/v1/conversations*` passthrough surface
    /// (per-route axum handlers with explicit instrumentation).
    /// Default `true`. Strictly an instrumentation switch — does
    /// NOT gate compression of conversation items (that's
    /// C5+/B-phase territory).
    pub enable_conversations_passthrough: bool,
    /// Enable batch API routes (Google/OpenAI batch). Default `false`.
    pub enable_batch_api: bool,
    /// PR-D1: enable the native Bedrock InvokeModel route. Default
    /// `false`. When disabled, the explicit Rust handlers are not
    /// mounted; operators relying on the Python LiteLLM converter
    /// keep their existing path.
    pub enable_bedrock_native: bool,
    /// Enable the Kompress ML prose compressor for `PlainText` live-zone
    /// blocks. Default `false` — it loads a ~261 MB cache-only model, so
    /// operators opt in. Mirrors the Python reference's `enable_kompress`.
    pub enable_kompress: bool,
    /// CTX-2: passive session capture on/off. Pure observer; default `false`.
    pub ctx_capture: bool,
    /// CTX-2: base dir for sessions/content DBs. `None` → default
    /// `<workspace>/ctx`. Only used when `ctx_capture`.
    pub ctx_store_dir: Option<std::path::PathBuf>,
    /// CTX-3: tool_result offload transform on/off. Default `false`.
    pub ctx_offload: bool,
    /// Freeze-replay: byte-identical prefix replay across turns. Default `false`.
    pub prefix_replay: bool,
    /// Tail `cache_control` breakpoints to place on `messages`. Default `1`.
    pub cache_tail_breakpoints: u8,
    /// Drop the client's `system` breakpoints. Default `false`.
    pub strip_system_cache_breakpoints: bool,
    /// B2: replay last turn's tool order, appending new tools at the end.
    /// Default `true`.
    pub cache_stable_tool_order: bool,
    /// B3: put back a tool the client dropped from a session's roster, at its
    /// old position. Default `false`.
    pub cache_pin_tool_roster: bool,
    /// Max turns in flight on one conversation before the excess is shed
    /// with a 429. `0` disables the check. Default `0`.
    pub max_conversation_concurrency: usize,
    /// Reversible redaction of paths/secrets/emails on routed paths. Off by
    /// default; see the flag docs on the CLI side.
    pub redact_sensitive: bool,
    /// Mask filesystem paths when redaction runs. Default `false`.
    pub redact_paths: bool,
    /// Report provider-true usage on streamed translated routes. Default
    /// `false`; see the flag docs on the CLI side.
    pub report_true_usage: bool,
    /// B1: pin `cache_control.ttl` to `1h`. Non-PAYG only. Default `false`.
    pub force_1h_cache_ttl: bool,
    /// 1h on the tools and system prefix, 5m on the message tail. Takes
    /// precedence over `force_1h_cache_ttl`; see
    /// [`crate::cache_stabilization::cache_ttl::tail_5m_prefix_1h`].
    pub cache_tail_breakpoint: bool,
    /// Hidden CCR continuation rounds that keep the client's breakpoint in
    /// place; see the flag docs on the CLI side.
    pub ccr_keep_client_boundary_rounds: u8,
    /// The same for hidden memory-tool continuation rounds.
    pub memory_keep_client_boundary_rounds: u8,
    pub split_cache_ttl: bool,
    /// Leave all-`5m` bodies on the tier they asked for. Default `false`;
    /// see the flag docs on the CLI side.
    pub respect_client_5m_ttl: bool,
    /// Leave subagent bodies on the 5-minute default. Default `false`;
    /// see the flag docs on the CLI side.
    pub subagent_5m_ttl: bool,
    /// Hold each conversation's working-directory line in `system` still, and
    /// state the live one at the message tail. See
    /// [`crate::cache_stabilization::working_dir`].
    pub hold_working_directory: bool,
    /// See [`crate::cache_stabilization::role_sentence`].
    pub hold_role_sentence: bool,
    pub cache_stampede_gate: bool,
    pub cache_stampede_wait_cap: Duration,
    /// Where forwarded prefixes are persisted so they survive a restart. Empty
    /// keeps them in memory only.
    pub replay_store_dir: String,
    /// See `--replay-session-ttl`.
    pub replay_session_ttl: Duration,
    /// See `--memory-release-interval`. Zero disables the sweep.
    pub memory_release_interval: Duration,
    /// See `--replay-memory-cap-mb`, in bytes. Zero means no cap.
    pub replay_memory_cap_bytes: usize,
    /// CTX-3: min serialized byte length for a block to be offloaded.
    pub ctx_offload_min_bytes: usize,
    /// CTX-3: offload on the OpenCode Zen route too.
    pub ctx_offload_zen: bool,
    /// Spark-only offload threshold in bytes; `0` = the global settings.
    pub ctx_offload_spark_min_bytes: usize,
    /// CTX-3: messages back from the tail before `exclude_tools` stops
    /// shielding a block from offload; `0` shields all of it.
    pub ctx_offload_stale_messages: usize,
    /// CTX-3: messages past that margin where a first conversion may skip the
    /// rebuild-boundary wait; `0` always waits.
    pub ctx_offload_stale_window: usize,
    /// Jev refresh observe mode trigger, in estimated tokens; `0` is off.
    pub ctx_refresh_observe_tokens: usize,
    /// Jev endpoint the refresh observer asks.
    pub ctx_refresh_jev_url: String,
    /// Jev refresh apply-mode trigger, in estimated tokens; `0` is off.
    pub ctx_refresh_apply_tokens: usize,
    /// CTX-3: CCR-store TTL (seconds) for offloaded originals.
    pub ctx_offload_ttl_seconds: u64,
    /// CTX-3: offload large `tool_use` input strings too. Needs `ctx_offload`.
    pub ctx_offload_tool_use: bool,
    /// CTX-3: seed newborn sessions from the same conversation's prior
    /// session. Needs `ctx_offload`. Off by default.
    pub ctx_offload_cross_session_seed: bool,
    /// Drop prior-turn `thinking` blocks on rebuild boundaries and history
    /// arrivals. Never touches the last assistant message.
    pub ctx_drop_prior_thinking: bool,
    /// CTX-4: recall/resume injection on/off. Requires `ctx_capture`.
    pub ctx_inject: bool,
    /// CCR Phase 4: multi-turn context tracker on/off.
    pub ccr_context_tracking: bool,
    /// CCR Phase 4: proactive expansion on/off.
    pub ccr_proactive_expansion: bool,
    /// CCR Phase 4: max expansions appended to a turn.
    pub ccr_max_proactive_expansions: usize,
    /// PR-D1: AWS region used to sign Bedrock requests + (when no
    /// explicit endpoint is set) derive the Bedrock endpoint URL.
    pub bedrock_region: String,
    /// PR-D1: Bedrock endpoint base URL. `None` means
    /// "derive from region" (`https://bedrock-runtime.{region}.amazonaws.com`).
    pub bedrock_endpoint: Option<Url>,
    /// PR-D1: optional AWS profile name. When `None`, the default
    /// credential chain (env → `[default]` profile → IMDS) is used.
    pub aws_profile: Option<String>,
    /// PR-D2: validate prelude + message CRC32 on inbound Bedrock
    /// EventStream frames. Default `true`. Off only for debugging.
    pub bedrock_validate_eventstream_crc: bool,
    /// Operator override map for Bedrock model ids, parsed from the
    /// `HEADROOM_BEDROCK_MODEL_MAP` env var (`name=target,...`). Keyed
    /// by the model_id the client sends in the inbound path; the value
    /// is the effective model_id (or application-inference-profile ARN)
    /// the proxy forwards to Bedrock. An ARN value forces the converse
    /// route. Empty when unset — passthrough behaviour is unchanged.
    /// Ports Python's `_parse_bedrock_model_overrides` (#1795).
    pub bedrock_model_map: HashMap<String, String>,
    /// PR-D4: GCP Vertex region tag (e.g. `us-central1`). Surfaced
    /// in structured logs only — the actual upstream URL comes from
    /// `Config::upstream`. Operators set this so observability
    /// dashboards can group Vertex traffic by region.
    pub vertex_region: String,
    /// PR-D4: GCP ADC OAuth scope used when fetching the bearer
    /// token. Default `https://www.googleapis.com/auth/cloud-platform`.
    pub vertex_adc_scope: String,
    /// Mount the native Vertex route. Default `false`.
    pub enable_vertex_native: bool,
    /// Attach the ADC bearer even when `upstream` is not a Google API
    /// host. Default `false`.
    pub vertex_allow_non_google_upstream: bool,
    /// Local model routing: when `Some`, requests whose `model` field
    /// matches this string are translated to OpenAI format and forwarded
    /// to `local_upstream`.
    pub local_model: Option<String>,
    /// Local model upstream URL. Required when `local_model` is `Some`.
    pub local_upstream: Option<Url>,
    /// Model the spinner-text sidecar is answered on. `None` means
    /// [`crate::sidecar::DEFAULT_SIDECAR_MODEL`].
    pub sidecar_model: Option<String>,
    /// Fixed line the sidecar is answered with; no model is called.
    pub sidecar_local_answer: Option<String>,
    /// Keep Zen's encrypted reasoning in the replayed input. Default `false`.
    pub zen_reasoning_replay: bool,
    /// Newest Zen reasoning blobs replayed; `0` = all.
    pub zen_reasoning_keep_recent: usize,
    /// Bound on one spinner-sidecar attempt against a routed Responses
    /// upstream before it falls back to the direct sidecar path.
    pub sidecar_route_timeout: Duration,
    /// Additional model routes from `--extra-model-route` flags.
    /// Evaluated after `local_model` (exact match takes priority).
    pub model_routes: Vec<ProviderRoute>,
    /// Model IDs listed in gateway discovery without a route.
    /// From `--advertise-model` flags; see its docs.
    pub advertised_models: Vec<String>,
    /// Path to Codex auth JSON file. When set, the proxy reads the
    /// access_token from this file and uses it as a Bearer token for
    /// OpenAI upstream requests. Re-read on each request for refresh.
    pub codex_auth_file: Option<String>,
    /// Proxy run mode: "token" (prioritize compression) or "cache"
    /// (prioritize provider prefix cache stability). Normalized via
    /// `modes::normalize_proxy_mode`.
    pub mode: String,
    /// Dashboard display name for the OpenAI-compatible upstream.
    /// Display only; see the `--provider-name` flag docs.
    pub provider_name: Option<String>,
    /// Master switch for output-token shaping (verbosity steering).
    /// Env-driven via HEADROOM_OUTPUT_SHAPER.
    pub output_shaper_enabled: bool,
    /// Control share of the output-shaper holdout, 0-1.
    pub output_holdout: f64,
    /// Verbosity steering level 0-4 (0 = off, 4 = minimum tokens).
    pub verbosity_level: i32,
    /// Shared ceiling on bytes one request may gain across all injection
    /// stages. See `injection_budget.rs`.
    pub max_injection_bytes: usize,
    /// Memory system: master switch. When false, no memory operations run.
    pub memory_enabled: bool,
    /// Project root override for CCR/memory workspace resolution.
    pub memory_project_root: Option<String>,
    /// Background observer on/off. Off by default; see the flag docs.
    pub observer: bool,
    /// Observer model id; `None` follows the main turn's model.
    pub observer_model: Option<String>,
    /// Main-agent steps between observer checks.
    pub observer_interval: u32,
    /// Token budget for the observer transcript.
    pub observer_context_budget: usize,
    /// Append observer notes to the conversation's live tail.
    pub observer_inject: bool,
    /// Where observer findings persist. Empty string disables.
    pub observer_state_file: Option<String>,
    /// Path to the `cursor-agent` CLI, for `MODEL=cursor:ID` routes.
    pub cursor_agent_binary: String,
    /// Memory injection mode: "auto_tail" (append to user message) or "tool" (model calls memory_search).
    pub memory_mode: String,
    /// Inject memory tool definitions into requests.
    pub memory_inject_tools: bool,
    /// Inject memory context into user messages.
    pub memory_inject_context: bool,
    /// Use Anthropic's native memory_20250818 tool instead of custom tools.
    pub memory_use_native_tool: bool,
    /// Number of memories to retrieve for context injection.
    pub memory_top_k: usize,
    /// Minimum similarity score for memory retrieval.
    pub memory_min_similarity: f64,
    /// Enable per-key rate limiting. Defaults to `true` in `from_args`
    /// (matching Python's `rate_limit_enabled: bool = True`); disable with
    /// `HEADROOM_RATE_LIMIT_ENABLED=0`. Limits nothing until `HEADROOM_RPM`
    /// or `HEADROOM_TPM` sets a limit.
    pub rate_limit_enabled: bool,
    /// Requests per minute per API key (0 = unlimited, the default). Upstream
    /// defaults to 60; a Claude Code session with subagents passes that, so
    /// the fork leaves it opt-in.
    pub rate_limit_rpm: u32,
    /// Input tokens per minute per API key (0 = unlimited, the default, as in
    /// upstream `79681226`).
    pub rate_limit_tpm: u32,
    /// Enable semantic response caching. When `true`, identical
    /// non-streaming requests are served from an in-memory LRU.
    pub cache_enabled: bool,
    /// TTL for cached responses (seconds).
    pub cache_ttl_seconds: u64,
    /// Max entries in the semantic response cache (LRU eviction).
    pub cache_max_entries: usize,
    /// CCR: inject `headroom_retrieve` tool into LLM requests.
    pub ccr_inject_tool: bool,
    /// CCR: auto-handle retrieval tool calls server-side.
    pub ccr_handle_responses: bool,
    /// One extra upstream round for routed turns that stop text-only on a
    /// `commentary` message, so the client never sees the bare end_turn.
    pub orphan_turn_continuation: bool,
    /// CCR: max retrieve-continue rounds per response.
    pub ccr_max_retrieval_rounds: usize,
    /// Retry upstream requests on transient errors.
    pub retry_enabled: bool,
    /// Max retry attempts per upstream call.
    pub retry_max_attempts: u32,
    pub retry_zen_hold_enabled: bool,
    pub retry_zen_hold_budget_ms: u32,
    pub retry_zen_max_inflight: usize,
    pub retry_zen_transport_hold_ms: u32,
    pub retry_zen_overload_hold_ms: u32,
    pub retry_overload_max_attempts: u32,
    /// Bytes held back before a streamed response counts as committed.
    pub retry_stream_hold_bytes: usize,
    /// Base delay for exponential backoff (ms).
    pub retry_base_delay_ms: u64,
    /// Ceiling on backoff delay (ms).
    pub retry_max_delay_ms: u64,
    /// Enable cost tracking for upstream requests.
    pub cost_tracking_enabled: bool,
    /// Budget limit in USD (None = unlimited).
    pub budget_limit_usd: Option<f64>,
    /// Budget aggregation period ("hourly", "daily", "monthly").
    pub budget_period: String,
    /// Percentage of the request/token rate helpers cannot spend, so the
    /// lead keeps headroom. Fleet traffic only; see [`crate::admission`].
    pub fleet_lead_reserve_pct: f64,
    /// Run the gateway tool-call monitor on fleet traffic. See
    /// [`crate::fleet_monitor`].
    pub fleet_monitor_enabled: bool,
    /// Log rule hits instead of pausing. See [`crate::fleet_monitor`].
    pub fleet_monitor_log_only: bool,
    /// Derive fleet identity from Claude Code's own headers. See
    /// [`crate::cache_stabilization::fleet_prefix::identify_claude_agent`].
    pub fleet_from_claude_headers: bool,
    // ─── Compression tuning ──────────────────────────────────────────────
    pub min_tokens_to_crush: usize,
    pub max_items_after_crush: usize,
    pub savings_profile: String,
    pub target_ratio: f64,
    pub code_aware_enabled: bool,
    pub disable_kompress: bool,
    pub disable_kompress_fallback: bool,
    pub disable_kompress_anthropic: bool,
    pub disable_kompress_openai: bool,
    pub force_kompress_all: bool,
    pub image_optimize: bool,
    pub smart_crusher_with_compaction: bool,
    pub compress_user_messages: bool,
    pub compress_system_messages: bool,
    pub protect_recent: Option<u32>,
    pub protect_analysis_context: bool,
    pub accuracy_guard: String,
    pub lossless: bool,
    // ─── CCR extensions ──────────────────────────────────────────────────
    pub ccr_inject_marker: bool,
    // ─── Tool filtering ──────────────────────────────────────────────────
    pub exclude_tools: Vec<String>,
    pub protect_tool_results: Vec<String>,
    // ─── Read lifecycle ──────────────────────────────────────────────────
    pub read_lifecycle: bool,
    pub read_maturation: bool,
    // ─── Infrastructure ──────────────────────────────────────────────────
    pub stateless: bool,
    pub proxy_token: Option<String>,
    pub offline: bool,
    // ─── Concurrency ─────────────────────────────────────────────────────
    pub anthropic_pre_upstream_concurrency: usize,
    pub compression_max_workers: usize,

    /// Azure AI Foundry upstream for `/anthropic/v1/messages`.
    /// Resolved from `--foundry-base-url` / `ANTHROPIC_FOUNDRY_BASE_URL`,
    /// or derived from `--foundry-resource` / `ANTHROPIC_FOUNDRY_RESOURCE`
    /// (`https://{resource}.services.ai.azure.com/anthropic`). `None`
    /// means the Foundry route forwards to `Config::upstream`.
    pub foundry_base_url: Option<Url>,
    /// Native savings stats: record per-request telemetry and serve
    /// `/stats`, `/stats/timeseries`, `/stats/events`, `/dashboard`.
    pub stats: bool,
    /// Ledger persistence path. `None` keeps stats in-memory.
    pub stats_path: Option<std::path::PathBuf>,
}

impl Config {
    pub fn from_cli(args: CliArgs) -> Self {
        let mut explicit_features = Vec::new();
        if args.enable_responses_streaming {
            explicit_features.push(Feature::OpenAiResponsesStreaming);
        }
        if args.enable_bedrock_native == Some(true) {
            explicit_features.push(Feature::NativeBedrock);
        }
        // Preserve the pre-rollout rollback controls as legacy disables: a
        // false flag must win over a default or a `--features` request.
        // An omitted Bedrock flag leaves the decision to the rollout.
        let mut disabled_features = split_feature_names(&args.disable_features);
        if !args.enable_responses_streaming {
            disabled_features.push(Feature::OpenAiResponsesStreaming.spec().name.to_owned());
        }
        if args.enable_bedrock_native == Some(false) {
            disabled_features.push(Feature::NativeBedrock.spec().name.to_owned());
        }
        let rollout = RolloutSnapshot::from_parts_with_explicit(
            &args.rollout_channel,
            &args.features,
            &disabled_features.join(","),
            args.unsafe_allow_unstable_features,
            &explicit_features,
        );
        let rewrite_host = if args.no_rewrite_host {
            false
        } else {
            args.rewrite_host
        };
        // Clamped: the buffer read is capped at this value, so one above
        // `--max-body-bytes` would let the intercept arm take a body the hard
        // limit refuses.
        let compression_max_body_bytes = args
            .compression_max_body_bytes
            .unwrap_or(args.max_body_bytes)
            .min(args.max_body_bytes);
        // CTX features live inside the interception (body-buffering) path,
        // which `compression` gates. Enabling any `--ctx-*` flag without
        // `--compression` would otherwise be a silent no-op, so the ctx
        // flags imply interception. With `--compression-mode` still `off`
        // this buffers and observes but mutates nothing beyond the ctx
        // transforms themselves.
        let compression =
            args.compression || args.ctx_capture || args.ctx_offload || args.ctx_inject;
        // An unset `--compression-mode` means "whatever the enabling
        // flags imply", not `off`. Turning interception on and leaving
        // the mode at `off` buffers every body and mutates nothing —
        // which is what the proxy did for its whole life so far. The
        // Python launcher always passed `--compression
        // --compression-mode all_messages` together; match that.
        // An explicit `off` still forces `off`, and a proxy started
        // with no flags at all stays `off`.
        let compression_mode = args.compression_mode.unwrap_or({
            if compression {
                CompressionMode::AllMessages
            } else {
                CompressionMode::Off
            }
        });
        Self {
            rollout: rollout.clone(),
            listen: args.listen,
            uds: args.uds.clone(),
            metrics_require_loopback: args.metrics_require_loopback,
            upstream: args.upstream,
            upstream_timeout: args.upstream_timeout,
            upstream_connect_timeout: args.upstream_connect_timeout,
            upstream_write_timeout: args.upstream_write_timeout,
            pool_idle_timeout: args.pool_idle_timeout,
            http_proxy: args.http_proxy,
            zen_http_proxy_pool: args.zen_http_proxy_pool,
            max_body_bytes: args.max_body_bytes,
            log_level: args.log_level,
            rewrite_host,
            python_upstream: args.python_upstream,
            graceful_shutdown_timeout: args.graceful_shutdown_timeout,
            compression,
            compression_max_body_bytes,
            compression_mode,
            enable_cross_turn_dedup: args.enable_cross_turn_dedup,
            cross_turn_dedup_user_text_tail: args.cross_turn_dedup_user_text_tail,
            context_edit: args.context_edit,
            context_edit_keep_tool_uses: args.context_edit_keep_tool_uses,
            context_edit_trigger_tokens: args.context_edit_trigger_tokens,
            context_edit_min_messages: args.context_edit_min_messages,
            context_edit_clear_at_least: args.context_edit_clear_at_least,
            context_edit_keep_thinking: args.context_edit_keep_thinking,
            tool_prune_policy: parse_prune_policy(
                args.prune_keep_tools.as_deref(),
                args.prune_drop_mcp.as_deref(),
                args.prune_drop_tools.as_deref(),
            ),
            phase_e_passes: parse_phase_e_policy(
                &args.phase_e_anthropic_passes,
                &args.phase_e_chat_passes,
                &args.phase_e_responses_passes,
            ),
            model_router: crate::model_router::ModelRouterConfig::from_env(
                std::env::var("HEADROOM_MODEL_ROUTER_ENABLED")
                    .ok()
                    .as_deref(),
                std::env::var("HEADROOM_MODEL_ROUTES").ok().as_deref(),
            )
            .with_cooldown_from_env(
                std::env::var("HEADROOM_MODEL_ROUTER_COOLDOWN_SECS")
                    .ok()
                    .as_deref(),
            ),
            cache_control_auto_frozen: args.cache_control_auto_frozen,
            auth_mode_policy_enforcement: args.auth_mode_policy_enforcement,
            strip_internal_headers: args.strip_internal_headers,
            beta_header_sticky: args.beta_header_sticky,
            enable_responses_streaming: rollout.is_enabled(
                Feature::OpenAiResponsesStreaming,
                args.enable_responses_streaming,
            ),
            enable_conversations_passthrough: args.enable_conversations_passthrough,
            enable_batch_api: args.enable_batch_api,
            enable_bedrock_native: rollout.is_enabled(
                Feature::NativeBedrock,
                args.enable_bedrock_native == Some(true),
            ),
            enable_kompress: args.enable_kompress,
            ctx_capture: args.ctx_capture,
            ctx_store_dir: args.ctx_store_dir,
            ctx_offload: args.ctx_offload,
            prefix_replay: args.prefix_replay,
            cache_tail_breakpoints: args.cache_tail_breakpoints,
            strip_system_cache_breakpoints: args.strip_system_cache_breakpoints,
            cache_stable_tool_order: args.cache_stable_tool_order,
            cache_pin_tool_roster: args.cache_pin_tool_roster,
            max_conversation_concurrency: args.max_conversation_concurrency,
            redact_sensitive: args.redact_sensitive,
            redact_paths: args.redact_paths,
            report_true_usage: args.report_true_usage,
            force_1h_cache_ttl: args.force_1h_cache_ttl,
            split_cache_ttl: args.split_cache_ttl,
            respect_client_5m_ttl: args.respect_client_5m_ttl,
            subagent_5m_ttl: args.subagent_5m_ttl,
            cache_tail_breakpoint: args.cache_tail_breakpoint,
            ccr_keep_client_boundary_rounds: args.ccr_keep_client_boundary_rounds,
            memory_keep_client_boundary_rounds: args.memory_keep_client_boundary_rounds,
            hold_working_directory: args.hold_working_directory,
            hold_role_sentence: args.hold_role_sentence,
            cache_stampede_gate: args.cache_stampede_gate,
            cache_stampede_wait_cap: args.cache_stampede_wait_cap,
            replay_store_dir: args.replay_store_dir.clone(),
            replay_session_ttl: args.replay_session_ttl,
            memory_release_interval: args.memory_release_interval,
            replay_memory_cap_bytes: args.replay_memory_cap_mb.saturating_mul(1024 * 1024),
            ctx_offload_min_bytes: args.ctx_offload_min_bytes,
            ctx_offload_zen: args.ctx_offload_zen,
            ctx_offload_spark_min_bytes: args.ctx_offload_spark_min_bytes,
            ctx_offload_stale_messages: args.ctx_offload_stale_messages,
            ctx_offload_stale_window: args.ctx_offload_stale_window,
            ctx_refresh_observe_tokens: args.ctx_refresh_observe_tokens,
            ctx_refresh_jev_url: args.ctx_refresh_jev_url,
            ctx_refresh_apply_tokens: args.ctx_refresh_apply_tokens,
            ctx_offload_ttl_seconds: args.ctx_offload_ttl_seconds,
            ctx_offload_tool_use: args.ctx_offload_tool_use,
            ctx_offload_cross_session_seed: args.ctx_offload_cross_session_seed,
            ctx_drop_prior_thinking: args.ctx_drop_prior_thinking,
            ctx_inject: args.ctx_inject,
            ccr_context_tracking: args.ccr_context_tracking,
            ccr_proactive_expansion: args.ccr_proactive_expansion,
            ccr_max_proactive_expansions: args.ccr_max_proactive_expansions,
            bedrock_region: args.bedrock_region,
            bedrock_endpoint: args.bedrock_endpoint,
            aws_profile: args.aws_profile,
            bedrock_validate_eventstream_crc: args.bedrock_validate_eventstream_crc,
            bedrock_model_map: {
                let map = parse_bedrock_model_map(
                    std::env::var("HEADROOM_BEDROCK_MODEL_MAP").ok().as_deref(),
                );
                if !map.is_empty() {
                    let mut names: Vec<&String> = map.keys().collect();
                    names.sort();
                    tracing::info!(
                        event = "bedrock_model_map_loaded",
                        count = map.len(),
                        names = ?names,
                        "loaded Bedrock model override(s) from HEADROOM_BEDROCK_MODEL_MAP"
                    );
                }
                map
            },
            vertex_region: args.vertex_region,
            vertex_adc_scope: args.vertex_adc_scope,
            enable_vertex_native: args.enable_vertex_native,
            vertex_allow_non_google_upstream: args.vertex_allow_non_google_upstream,
            local_model: args.local_model,
            sidecar_model: args.sidecar_model,
            sidecar_local_answer: args.sidecar_local_answer,
            zen_reasoning_replay: args.zen_reasoning_replay,
            zen_reasoning_keep_recent: args.zen_reasoning_keep_recent,
            sidecar_route_timeout: args.sidecar_route_timeout,
            local_upstream: args.local_upstream,
            model_routes: args
                .extra_model_routes
                .iter()
                .flat_map(|s| s.split(','))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .filter_map(|s| match parse_model_route(s) {
                    Ok(r) => Some(r),
                    Err(e) => {
                        tracing::warn!(
                            event = "invalid_model_route",
                            spec = %s,
                            error = %e,
                            "skipping invalid --extra-model-route"
                        );
                        None
                    }
                })
                .collect(),
            advertised_models: args
                .advertised_models
                .iter()
                .flat_map(|s| s.split(','))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect(),
            codex_auth_file: args.codex_auth_file.or_else(|| {
                let home = std::env::var("HOME").ok()?;
                let p = std::path::PathBuf::from(home).join(".codex/auth.json");
                if p.exists() {
                    Some(p.to_string_lossy().into_owned())
                } else {
                    None
                }
            }),
            mode: crate::modes::normalize_proxy_mode(
                Some(&args.mode),
                crate::modes::PROXY_MODE_TOKEN,
            ),
            provider_name: args.provider_name.clone(),
            output_shaper_enabled: args.output_shaper_enabled,
            output_holdout: args.output_holdout.clamp(0.0, 1.0),
            verbosity_level: args.verbosity_level.clamp(0, 4),
            max_injection_bytes: args.max_injection_bytes,
            memory_enabled: args.memory_enabled,
            memory_project_root: args
                .memory_project_root
                .clone()
                .filter(|s| !s.trim().is_empty()),
            observer: args.observer,
            observer_model: args.observer_model.clone(),
            observer_interval: args.observer_interval,
            observer_context_budget: args.observer_context_budget,
            observer_inject: args.observer_inject,
            observer_state_file: args.observer_state_file.clone(),
            cursor_agent_binary: args.cursor_agent_binary.clone(),
            memory_mode: std::env::var("HEADROOM_MEMORY_MODE")
                .unwrap_or_else(|_| "auto_tail".to_string()),
            memory_inject_tools: std::env::var("HEADROOM_MEMORY_INJECT_TOOLS")
                .map(|v| v != "0" && v.to_lowercase() != "false")
                .unwrap_or(true),
            memory_inject_context: std::env::var("HEADROOM_MEMORY_INJECT_CONTEXT")
                .map(|v| v != "0" && v.to_lowercase() != "false")
                .unwrap_or(true),
            memory_use_native_tool: std::env::var("HEADROOM_MEMORY_USE_NATIVE_TOOL")
                .map(|v| v == "1" || v.to_lowercase() == "true")
                .unwrap_or(false),
            memory_top_k: std::env::var("HEADROOM_MEMORY_TOP_K")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(10),
            memory_min_similarity: std::env::var("HEADROOM_MEMORY_MIN_SIMILARITY")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0.3),
            rate_limit_enabled: std::env::var("HEADROOM_RATE_LIMIT_ENABLED")
                .map(|v| v == "1" || v.to_lowercase() == "true")
                .unwrap_or(true),
            rate_limit_rpm: std::env::var("HEADROOM_RPM")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0),
            rate_limit_tpm: std::env::var("HEADROOM_TPM")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0),
            cache_enabled: args.cache_enabled,
            cache_ttl_seconds: args.cache_ttl_seconds,
            cache_max_entries: args.cache_max_entries,
            ccr_inject_tool: args.ccr_inject_tool,
            ccr_handle_responses: args.ccr_handle_responses,
            orphan_turn_continuation: args.orphan_turn_continuation,
            ccr_max_retrieval_rounds: args.ccr_max_retrieval_rounds,
            retry_enabled: args.retry_enabled,
            retry_max_attempts: args.retry_max_attempts,
            retry_zen_hold_enabled: args.retry_zen_hold_enabled,
            retry_zen_hold_budget_ms: args.retry_zen_hold_budget_ms,
            retry_zen_max_inflight: args.retry_zen_max_inflight,
            retry_zen_transport_hold_ms: args.retry_zen_transport_hold_ms,
            retry_zen_overload_hold_ms: args.retry_zen_overload_hold_ms,
            retry_overload_max_attempts: args.retry_overload_max_attempts,
            retry_stream_hold_bytes: args.retry_stream_hold_bytes,
            retry_base_delay_ms: args.retry_base_delay_ms,
            retry_max_delay_ms: args.retry_max_delay_ms,
            cost_tracking_enabled: args.cost_tracking_enabled,
            budget_limit_usd: args.budget_limit_usd,
            budget_period: args.budget_period,
            fleet_lead_reserve_pct: args.fleet_lead_reserve_pct,
            fleet_monitor_enabled: args.fleet_monitor,
            fleet_monitor_log_only: args.fleet_monitor_log_only,
            fleet_from_claude_headers: args.fleet_from_claude_headers,
            min_tokens_to_crush: args.min_tokens_to_crush,
            max_items_after_crush: args.max_items_after_crush,
            savings_profile: args.savings_profile,
            target_ratio: args.target_ratio,
            code_aware_enabled: args.code_aware_enabled,
            disable_kompress: args.disable_kompress,
            disable_kompress_fallback: args.disable_kompress_fallback,
            disable_kompress_anthropic: args.disable_kompress_anthropic,
            disable_kompress_openai: args.disable_kompress_openai,
            force_kompress_all: args.force_kompress_all,
            image_optimize: args.image_optimize,
            smart_crusher_with_compaction: args.smart_crusher_with_compaction,
            compress_user_messages: args.compress_user_messages,
            compress_system_messages: args.compress_system_messages,
            protect_recent: args.protect_recent,
            protect_analysis_context: args.protect_analysis_context,
            accuracy_guard: args.accuracy_guard,
            lossless: args.lossless,
            ccr_inject_marker: args.ccr_inject_marker,
            // FINDING-018: faithful port of Python's merge
            // (server.py:964-972) — protect_tool_results force-merges
            // into the exclude set so named tools are never
            // lossy-compressed, on top of whatever --exclude-tools says.
            // protect_tool_results is NOT emptied by `--exclude-tools ""`:
            // explicit protection wins over explicit exclusion-clearing.
            protect_tool_results: args
                .protect_tool_results
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect(),
            exclude_tools: {
                let mut merged: Vec<String> = args
                    .exclude_tools
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect();
                for extra in args
                    .protect_tool_results
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    if !merged.iter().any(|t| t == extra) {
                        merged.push(extra.to_string());
                    }
                }
                merged
            },
            read_lifecycle: args.read_lifecycle,
            read_maturation: args.read_maturation,
            stateless: args.stateless,
            proxy_token: args.proxy_token,
            offline: args.offline,
            anthropic_pre_upstream_concurrency: args.anthropic_pre_upstream_concurrency,
            compression_max_workers: args.compression_max_workers,
            foundry_base_url: crate::foundry::resolve_foundry_base_url(
                args.foundry_base_url,
                args.foundry_resource.as_deref(),
            ),
            stats: args.stats,
            stats_path: args.stats_path.or_else(default_stats_path),
        }
    }

    /// Test/library helper. Compression off by default — match
    /// production-default behaviour so existing tests stay unchanged.
    pub fn for_test(upstream: Url) -> Self {
        Self {
            rollout: RolloutSnapshot::default(),
            listen: "127.0.0.1:0".parse().unwrap(),
            uds: None,
            // Off by default in tests: the metrics integration tests
            // scrape `/metrics` and assert 200, and oneshot-style tests
            // carry no `ConnectInfo`. Tests that exercise the gate set
            // this to `true` explicitly.
            metrics_require_loopback: false,
            upstream,
            upstream_timeout: Duration::from_secs(60),
            upstream_connect_timeout: Duration::from_secs(5),
            upstream_write_timeout: Duration::from_secs(150),
            pool_idle_timeout: Duration::from_secs(90),
            http_proxy: None,
            zen_http_proxy_pool: Vec::new(),
            max_body_bytes: 100 * 1024 * 1024,
            log_level: "warn".into(),
            rewrite_host: true,
            python_upstream: false,
            graceful_shutdown_timeout: Duration::from_secs(5),
            compression: false,
            compression_max_body_bytes: 100 * 1024 * 1024,
            compression_mode: CompressionMode::Off,
            // Production default: cross-turn dedup off (Python parity).
            // Tests opt in per-case.
            enable_cross_turn_dedup: false,
            cross_turn_dedup_user_text_tail: 0,
            context_edit: false,
            context_edit_keep_tool_uses: 6,
            context_edit_trigger_tokens: 60_000,
            context_edit_min_messages: 40,
            context_edit_clear_at_least: None,
            context_edit_keep_thinking: None,
            tool_prune_policy: Default::default(),
            phase_e_passes: Default::default(),
            model_router: Default::default(),
            // Match production default so the cache-control walker is
            // exercised under test without per-test opt-in.
            cache_control_auto_frozen: CacheControlAutoFrozen::Enabled,
            // F2.1 c5/5: enforcement is ON by default in production
            // (Config::from_cli inherits the CliArgs default which is
            // `Enabled`). For tests, we keep `Disabled` so the
            // existing PAYG-shaped test expectations stay green
            // without per-test opt-out — F2.1's regression tests
            // opt-IN to enforcement explicitly. If you're writing a
            // new test that needs to exercise the enforcement-on
            // path, set this field to `Enabled` in your test setup.
            auth_mode_policy_enforcement: AuthModePolicyEnforcement::Disabled,
            // Production default: strip internal `x-headroom-*` headers
            // from upstream-bound requests. Tests opt out per-case via
            // `start_proxy_with`.
            strip_internal_headers: StripInternalHeaders::Enabled,
            // Production default: sticky beta-header union per
            // conversation (Python-parity). Tests opt out per-case.
            beta_header_sticky: BetaHeaderSticky::Enabled,
            // PR-C4: streaming pipeline + conversations passthrough
            // both default-on so tests exercise the same paths
            // production traffic will hit.
            enable_responses_streaming: true,
            enable_conversations_passthrough: true,
            enable_batch_api: false,
            // PR-D1: bedrock route on so tests exercise it without
            // per-test opt-in (production default is off). Tests that set
            // `bedrock_endpoint` to a wiremock URL get the full
            // sign-and-forward path.
            enable_bedrock_native: true,
            // Kompress off by default in tests (and production): operators
            // opt in to the ~261 MB model. Tests that exercise the PlainText
            // path enable it explicitly via `set_kompress_enabled`.
            enable_kompress: false,
            // CTX-2 passive capture off by default (production + tests).
            ctx_capture: false,
            ctx_store_dir: None,
            ctx_offload: false,
            prefix_replay: false,
            cache_tail_breakpoints: 1,
            strip_system_cache_breakpoints: false,
            // B2 off in the test default so existing request-path tests keep
            // asserting byte-identical tool arrays; production defaults to on.
            cache_stable_tool_order: false,
            cache_pin_tool_roster: false,
            max_conversation_concurrency: 0,
            redact_sensitive: false,
            redact_paths: false,
            report_true_usage: true,
            force_1h_cache_ttl: false,
            split_cache_ttl: false,
            respect_client_5m_ttl: false,
            subagent_5m_ttl: false,
            cache_tail_breakpoint: false,
            ccr_keep_client_boundary_rounds: 1,
            memory_keep_client_boundary_rounds: 1,
            hold_working_directory: false,
            hold_role_sentence: false,
            cache_stampede_gate: false,
            cache_stampede_wait_cap: Duration::from_secs(10),
            replay_store_dir: String::new(),
            replay_session_ttl: Duration::from_secs(3600),
            memory_release_interval: Duration::ZERO,
            replay_memory_cap_bytes: 0,
            ctx_offload_min_bytes: 50_000,
            ctx_offload_zen: false,
            ctx_offload_spark_min_bytes: 0,
            ctx_offload_stale_messages: 0,
            ctx_offload_stale_window: 0,
            ctx_refresh_observe_tokens: 0,
            ctx_refresh_jev_url: "http://127.0.0.1:1/".to_string(),
            ctx_refresh_apply_tokens: 0,
            ctx_offload_ttl_seconds: 604_800,
            ctx_offload_tool_use: false,
            ctx_offload_cross_session_seed: false,
            ctx_drop_prior_thinking: true,
            ctx_inject: false,
            ccr_context_tracking: true,
            ccr_proactive_expansion: true,
            ccr_max_proactive_expansions: 2,
            bedrock_region: "us-east-1".to_string(),
            bedrock_endpoint: None,
            aws_profile: None,
            // PR-D2: production default — validate every CRC. Tests
            // that exercise corruption paths flip this off per-case.
            bedrock_validate_eventstream_crc: true,
            bedrock_model_map: HashMap::new(),
            // PR-D4: default Vertex region (used for log tagging
            // only; the upstream URL is `upstream`).
            vertex_region: "us-central1".to_string(),
            vertex_adc_scope: "https://www.googleapis.com/auth/cloud-platform".to_string(),
            // Vertex route on, against the wiremock upstream, so tests
            // exercise it without per-test opt-in (production default
            // is off for both, see `CliArgs`).
            enable_vertex_native: true,
            vertex_allow_non_google_upstream: true,
            local_model: None,
            sidecar_model: None,
            sidecar_local_answer: None,
            zen_reasoning_replay: false,
            zen_reasoning_keep_recent: 0,
            sidecar_route_timeout: Duration::from_secs(15),
            local_upstream: None,
            model_routes: Vec::new(),
            advertised_models: Vec::new(),
            codex_auth_file: None,
            provider_name: None,
            // Cache by default, matching `headroom proxy` upstream: cache mode
            // freezes prior turns so the provider prefix cache is never
            // busted; token mode rewrites history for max compression.
            // Port of upstream b121223e (install defaulted to token and
            // actively overrode the good server default).
            mode: crate::modes::PROXY_MODE_CACHE.to_string(),
            output_shaper_enabled: false,
            output_holdout: 0.0,
            verbosity_level: 3,
            max_injection_bytes: crate::injection_budget::DEFAULT_MAX_INJECTION_BYTES,
            memory_enabled: false,
            memory_project_root: None,
            observer: false,
            observer_model: None,
            observer_interval: 6,
            observer_context_budget: 30_000,
            observer_inject: true,
            // Tests must never write the machine's real observer state: the
            // default resolves under $HOME. An explicit test sets a path.
            observer_state_file: Some(String::new()),
            cursor_agent_binary: "agent".to_string(),
            memory_mode: "auto_tail".to_string(),
            memory_inject_tools: true,
            memory_inject_context: true,
            memory_use_native_tool: false,
            memory_top_k: 10,
            memory_min_similarity: 0.3,
            rate_limit_enabled: false,
            rate_limit_rpm: 0,
            rate_limit_tpm: 0,
            cache_enabled: true,
            cache_ttl_seconds: 3600,
            cache_max_entries: 1000,
            ccr_inject_tool: true,
            ccr_handle_responses: true,
            orphan_turn_continuation: true,
            ccr_max_retrieval_rounds: 8,
            retry_enabled: true,
            retry_max_attempts: 3,
            retry_zen_hold_enabled: true,
            retry_zen_hold_budget_ms: 0,
            retry_zen_max_inflight: 10,
            retry_zen_transport_hold_ms: 60_000,
            retry_zen_overload_hold_ms: 180_000,
            retry_overload_max_attempts: 6,
            retry_stream_hold_bytes: 2048,
            retry_base_delay_ms: 1000,
            retry_max_delay_ms: 30000,
            cost_tracking_enabled: true,
            budget_limit_usd: None,
            budget_period: "daily".to_string(),
            fleet_lead_reserve_pct: 20.0,
            fleet_monitor_enabled: true,
            fleet_monitor_log_only: false,
            fleet_from_claude_headers: false,
            min_tokens_to_crush: 200,
            max_items_after_crush: 15,
            savings_profile: "balanced".to_string(),
            target_ratio: 0.0,
            code_aware_enabled: false,
            disable_kompress: false,
            disable_kompress_fallback: true,
            disable_kompress_anthropic: false,
            disable_kompress_openai: false,
            force_kompress_all: false,
            image_optimize: true,
            smart_crusher_with_compaction: true,
            compress_user_messages: true,
            compress_system_messages: true,
            protect_recent: None,
            protect_analysis_context: false,
            accuracy_guard: String::new(),
            lossless: false,
            ccr_inject_marker: true,
            exclude_tools: Vec::new(),
            protect_tool_results: Vec::new(),
            read_lifecycle: false,
            read_maturation: false,
            stateless: false,
            proxy_token: None,
            offline: false,
            anthropic_pre_upstream_concurrency: 1000,
            compression_max_workers: 4,
            // Azure AI Foundry: no dedicated upstream by default —
            // the `/anthropic/v1/messages` route falls back to
            // `upstream`. Foundry tests set this to a wiremock URL.
            foundry_base_url: None,
            // Stats on (routes mounted, recording active) but
            // in-memory: tests never touch a real home directory.
            stats: true,
            stats_path: None,
        }
    }
}

/// Default persistence location for the savings ledger. Honours the
/// same `HEADROOM_WORKSPACE_DIR` override the Python proxy uses for
/// its workspace, falling back to `~/.headroom`. `None` (no home
/// resolvable) keeps stats in-memory.
fn default_stats_path() -> Option<std::path::PathBuf> {
    if let Ok(dir) = std::env::var("HEADROOM_WORKSPACE_DIR") {
        let dir = dir.trim();
        if !dir.is_empty() {
            // Tilde-expand, matching the Python proxy's
            // `workspace_dir()` semantics (its tests pin
            // `HEADROOM_WORKSPACE_DIR=~/custom` → `$HOME/custom`).
            let expanded = if let Some(rest) = dir.strip_prefix("~/") {
                match home_dir() {
                    Some(home) => home.join(rest),
                    None => return None,
                }
            } else {
                std::path::PathBuf::from(dir)
            };
            return Some(expanded.join("native_stats.json"));
        }
    }
    Some(home_dir()?.join(".headroom").join("native_stats.json"))
}

fn home_dir() -> Option<std::path::PathBuf> {
    std::env::var("HOME")
        .ok()
        .filter(|h| !h.trim().is_empty())
        .or_else(|| std::env::var("USERPROFILE").ok())
        .map(std::path::PathBuf::from)
}

#[cfg(test)]
mod prune_policy_tests {
    use super::parse_prune_policy;

    #[test]
    fn both_none_is_noop() {
        let p = parse_prune_policy(None, None, None);
        assert!(p.is_noop());
    }

    #[test]
    fn parses_comma_list_trimming_and_dropping_empties() {
        let p = parse_prune_policy(Some(" Read , Bash ,, "), None, None);
        assert_eq!(p.keep_names.len(), 2);
        assert!(p.keep_names.contains("Read"));
        assert!(p.keep_names.contains("Bash"));
        assert!(p.drop_mcp_servers.is_empty());
    }

    #[test]
    fn parses_drop_mcp_servers() {
        let p = parse_prune_policy(None, Some("chrome,tmux"), None);
        assert!(p.keep_names.is_empty());
        assert_eq!(p.drop_mcp_servers.len(), 2);
        assert!(p.drop_mcp_servers.contains("chrome"));
    }

    #[test]
    fn parses_drop_tools_names() {
        let p = parse_prune_policy(
            None,
            None,
            Some(" ListMcpResourcesTool ,,ReadMcpResourceTool"),
        );
        assert!(p.keep_names.is_empty());
        assert!(p.drop_mcp_servers.is_empty());
        assert_eq!(p.drop_names.len(), 2);
        assert!(p.drop_names.contains("ListMcpResourcesTool"));
        assert!(p.drop_names.contains("ReadMcpResourceTool"));
        assert!(!p.is_noop());
    }

    #[test]
    fn drop_tools_alone_is_not_noop_but_absent_is() {
        assert!(!parse_prune_policy(None, None, Some("WebSearch")).is_noop());
        assert!(parse_prune_policy(None, None, Some(" , ")).is_noop());
    }
}

#[cfg(test)]
mod phase_e_policy_tests {
    use super::{PhaseEPass, parse_phase_e_passes, parse_phase_e_policy};

    #[test]
    fn rejects_unknown_tokens() {
        assert!(parse_phase_e_passes("e1,e2").is_ok());
        assert!(parse_phase_e_passes("").is_ok());
        let err = parse_phase_e_passes("e1,e5").unwrap_err();
        assert!(err.contains("e5"), "{err}");
    }

    #[test]
    fn empty_disables_every_pass_on_that_path() {
        let p = parse_phase_e_policy("e1,e2,e3", "", "e1,e2,e4");
        assert!(p.allows_anthropic(PhaseEPass::E1));
        assert!(!p.allows_chat(PhaseEPass::E1));
        assert!(!p.allows_chat(PhaseEPass::E4));
        assert!(p.allows_responses(PhaseEPass::E4));
    }

    #[test]
    fn default_allows_everything() {
        let p = super::PhaseEPassPolicy::default();
        for pass in [
            PhaseEPass::E1,
            PhaseEPass::E2,
            PhaseEPass::E3,
            PhaseEPass::E4,
        ] {
            assert!(p.allows_anthropic(pass));
            assert!(p.allows_chat(pass));
            assert!(p.allows_responses(pass));
        }
    }
}

#[cfg(test)]
mod upstream_write_timeout_tests {
    use super::{CliArgs, Config};
    use clap::Parser;
    use std::time::Duration;

    fn parse(rest: &[&str]) -> CliArgs {
        let mut argv = vec!["headroom-proxy", "--upstream", "http://127.0.0.1:9"];
        argv.extend_from_slice(rest);
        CliArgs::try_parse_from(argv).expect("CLI args should parse")
    }

    #[test]
    fn write_timeout_defaults_to_150s() {
        let args = parse(&[]);
        assert_eq!(args.upstream_write_timeout, Duration::from_secs(150));
        let config = Config::from_cli(args);
        assert_eq!(config.upstream_write_timeout, Duration::from_secs(150));
    }

    #[test]
    fn write_timeout_flag_overrides_default() {
        let config = Config::from_cli(parse(&["--upstream-write-timeout", "30s"]));
        assert_eq!(config.upstream_write_timeout, Duration::from_secs(30));
    }

    #[test]
    fn for_test_carries_the_python_default() {
        let config = Config::for_test("http://127.0.0.1:9".parse().unwrap());
        assert_eq!(config.upstream_write_timeout, Duration::from_secs(150));
    }

    #[test]
    fn mode_defaults_to_cache_matching_proxy() {
        // Port of upstream tests/test_install/test_proxy_mode_default.py
        // (b121223e): install/deploy defaulted to token while `headroom
        // proxy` resolves to cache, so installing Headroom actively overrode
        // the good server default with the cache-busting one. The Rust proxy
        // is the only entry point here, so pin its own default instead.
        let args = parse(&[]);
        assert_eq!(args.mode, "cache");
        let config = Config::from_cli(args);
        assert_eq!(config.mode, crate::modes::PROXY_MODE_CACHE);
    }

    #[test]
    fn for_test_keeps_the_client_boundary_like_the_cli() {
        let cli = Config::from_cli(parse(&[]));
        let config = Config::for_test("http://127.0.0.1:9".parse().unwrap());
        assert_eq!(
            config.ccr_keep_client_boundary_rounds,
            cli.ccr_keep_client_boundary_rounds
        );
        assert_eq!(
            config.memory_keep_client_boundary_rounds,
            cli.memory_keep_client_boundary_rounds
        );
    }

    #[test]
    fn for_test_uses_the_cache_default() {
        let config = Config::for_test("http://127.0.0.1:9".parse().unwrap());
        assert_eq!(config.mode, crate::modes::PROXY_MODE_CACHE);
    }

    #[test]
    fn explicit_token_mode_is_still_reachable() {
        // Changing the default must not take the choice away: --mode token
        // stays available for maximum compression at the cost of
        // prefix-cache busts.
        let config = Config::from_cli(parse(&["--mode", "token"]));
        assert_eq!(config.mode, crate::modes::PROXY_MODE_TOKEN);
    }

    #[test]
    fn mode_aliases_still_normalize() {
        let cache = Config::from_cli(parse(&["--mode", "cost_savings"]));
        assert_eq!(cache.mode, crate::modes::PROXY_MODE_CACHE);
        let token = Config::from_cli(parse(&["--mode", "token_headroom"]));
        assert_eq!(token.mode, crate::modes::PROXY_MODE_TOKEN);
    }

    #[test]
    fn provider_name_defaults_to_none_and_passes_through() {
        // Port of upstream `--provider-name`: display-only override, unset
        // by default so hostname detection (or the raw label) applies.
        let config = Config::from_cli(parse(&[]));
        assert_eq!(config.provider_name, None);
        let config = Config::from_cli(parse(&["--provider-name", "OpenRouter"]));
        assert_eq!(config.provider_name.as_deref(), Some("OpenRouter"));
    }

    #[test]
    fn pool_idle_timeout_defaults_to_90s_and_parses() {
        let args = parse(&[]);
        assert_eq!(args.pool_idle_timeout, Duration::from_secs(90));
        let config = Config::from_cli(args);
        assert_eq!(config.pool_idle_timeout, Duration::from_secs(90));
        let config = Config::from_cli(parse(&["--pool-idle-timeout", "25s"]));
        assert_eq!(config.pool_idle_timeout, Duration::from_secs(25));
    }
}

#[cfg(test)]
mod bedrock_model_map_tests {
    use super::parse_bedrock_model_map;

    #[test]
    fn none_and_empty_yield_empty() {
        assert!(parse_bedrock_model_map(None).is_empty());
        assert!(parse_bedrock_model_map(Some("")).is_empty());
        assert!(parse_bedrock_model_map(Some("   ")).is_empty());
    }

    #[test]
    fn single_pair() {
        let arn = "arn:aws:bedrock:ap-southeast-1:1:application-inference-profile/x57j1esjrt66";
        let m = parse_bedrock_model_map(Some(&format!("claude-sonnet-5={arn}")));
        assert_eq!(m.len(), 1);
        assert_eq!(m.get("claude-sonnet-5").unwrap(), arn);
    }

    #[test]
    fn multiple_pairs_and_whitespace() {
        let m = parse_bedrock_model_map(Some(" claude-sonnet-5=arn:a , claude-opus-4-8=arn:b "));
        assert_eq!(m.get("claude-sonnet-5").unwrap(), "arn:a");
        assert_eq!(m.get("claude-opus-4-8").unwrap(), "arn:b");
        assert_eq!(m.len(), 2);
    }

    #[test]
    fn skips_malformed_entries() {
        // Missing "=" and blank/no-name segments are skipped; valid pairs survive.
        let m = parse_bedrock_model_map(Some("garbage,,claude-sonnet-5=arn:a,=noname"));
        assert_eq!(m.len(), 1);
        assert_eq!(m.get("claude-sonnet-5").unwrap(), "arn:a");
    }

    #[test]
    fn first_equals_wins_partition_semantics() {
        // partition("=") — everything after the first `=` is the value.
        let m = parse_bedrock_model_map(Some("name=arn:aws:foo=bar"));
        assert_eq!(m.get("name").unwrap(), "arn:aws:foo=bar");
    }
}

#[cfg(test)]
mod model_route_tests {
    use super::*;

    #[test]
    fn parse_exact_match() {
        let r = parse_model_route("MiMo-V2.5=https://api.xiaomimimo.com/anthropic").unwrap();
        assert_eq!(r.model_prefix, "MiMo-V2.5");
        assert!(!r.prefix_match);
        assert!(!r.translate);
        assert!(r.matches("MiMo-V2.5"));
        assert!(!r.matches("MiMo-V2.5-extra"));
    }

    #[test]
    fn parse_prefix_match_with_translate() {
        let r = parse_model_route("codex-*=https://api.openai.com/v1:translate").unwrap();
        assert_eq!(r.model_prefix, "codex-*");
        assert!(r.prefix_match);
        assert!(r.translate);
        assert!(r.target_model.is_none());
        assert!(r.matches("codex-5.5"));
        assert!(r.matches("codex-5.4"));
        assert!(!r.matches("gpt-4o"));
    }

    #[test]
    fn parse_translate_with_target_model() {
        let r = parse_model_route("claude-codex-5.5=https://api.openai.com/v1:translate:gpt-5.5")
            .unwrap();
        assert_eq!(r.model_prefix, "claude-codex-5.5");
        assert!(r.translate);
        assert_eq!(r.target_model.as_deref(), Some("gpt-5.5"));
        assert!(r.matches("claude-codex-5.5"));
    }

    /// The anonymous Zen route: Responses translation with a target model id
    /// and no credential. The `:openai:TARGET` form is what selects the
    /// `/v1/responses` endpoint; the bare `:openai` form would land on
    /// chat-completions, which Zen 500s for Muse.
    #[test]
    fn parse_anonymous_zen_route() {
        let r = parse_model_route(
            "claude-muse-spark-1.3=https://opencode.ai/zen/v1:openai:muse-spark-1.3-contributor-free:auth=none",
        )
        .unwrap();
        assert_eq!(r.model_prefix, "claude-muse-spark-1.3");
        assert!(!r.prefix_match);
        assert!(r.translate);
        assert_eq!(
            r.target_model.as_deref(),
            Some("muse-spark-1.3-contributor-free")
        );
        assert_eq!(r.auth_env.as_deref(), Some("none"));
        assert_eq!(
            r.upstream.as_ref().unwrap().as_str(),
            "https://opencode.ai/zen/v1"
        );
        assert!(r.matches("claude-muse-spark-1.3"));
        assert!(!r.chat);
    }

    /// `:chat:TARGET` keeps the rename but not the Responses shape: Zen
    /// serves DeepSeek only over Chat Completions. The bare form has no
    /// target to rename to, so it is an error.
    #[test]
    fn parse_chat_target_route() {
        let r = parse_model_route(
            "claude-deepseek-v4.1-flash=https://opencode.ai/zen/v1:chat:deepseek-v4.1-flash-free:auth=none",
        )
        .unwrap();
        assert!(r.translate);
        assert!(r.chat);
        assert_eq!(r.target_model.as_deref(), Some("deepseek-v4.1-flash-free"));
        assert_eq!(r.auth_env.as_deref(), Some("none"));
        assert_eq!(
            r.upstream.as_ref().unwrap().as_str(),
            "https://opencode.ai/zen/v1"
        );
        assert!(parse_model_route("m=https://opencode.ai/zen/v1:chat").is_err());
    }

    #[test]
    fn parse_anthropic_target_route() {
        for auth in ["", ":auth=OPENCODE_API_KEY", ":auth=none"] {
            let r = parse_model_route(&format!(
                "claude-union-alpha=https://opencode.ai/zen:anthropic:union-alpha{auth}"
            ))
            .unwrap();
            assert!(!r.translate);
            assert!(!r.prefix_match);
            assert_eq!(r.target_model.as_deref(), Some("union-alpha"));
            assert_eq!(r.upstream.unwrap().as_str(), "https://opencode.ai/zen");
            assert_eq!(r.auth_env.as_deref(), auth.strip_prefix(":auth="));
        }
        for suffix in [":anthropic", ":anthropic:", ":anthropic: :auth=KEY"] {
            assert!(parse_model_route(&format!("m=https://example.com{suffix}")).is_err());
        }
        for suffix in ["?anthropic=1", "#anthropic"] {
            let url = format!("https://example.com/{suffix}");
            let r = parse_model_route(&format!("m={url}")).unwrap();
            assert!(!r.translate);
            assert!(r.target_model.is_none());
            assert_eq!(r.upstream.unwrap().as_str(), url);
        }
    }

    #[test]
    fn parse_comma_separated_routes() {
        let input = "MiMo-V2.5=https://api.xiaomimimo.com/anthropic,codex-*=https://api.openai.com/v1:translate";
        let routes: Vec<ProviderRoute> = input
            .split(',')
            .map(|s| parse_model_route(s.trim()).unwrap())
            .collect();
        assert_eq!(routes.len(), 2);
        assert!(routes[0].matches("MiMo-V2.5"));
        assert!(routes[1].matches("codex-5.5"));
    }

    #[test]
    fn parse_invalid_format() {
        assert!(parse_model_route("no-equals-sign").is_err());
        assert!(parse_model_route("model=not-a-url").is_err());
        assert!(parse_model_route("model=https://api.openai.com/v1:translate:").is_err());
    }

    /// `:auth=` comes off before the translate keywords are scanned, because
    /// that scan claims everything after `:translate:` as the target model id.
    #[test]
    fn auth_env_parses_off_every_form() {
        for (spec, translate, target) in [
            ("m=https://api.x.ai/v1:auth=XAI_API_KEY", false, None),
            ("m=https://api.x.ai/v1:openai:auth=XAI_API_KEY", true, None),
            (
                "m=https://api.x.ai/v1:openai:grok-4.6:auth=XAI_API_KEY",
                true,
                Some("grok-4.6"),
            ),
            (
                "m=https://api.x.ai/v1:translate:grok-4.6:auth=XAI_API_KEY",
                true,
                Some("grok-4.6"),
            ),
        ] {
            let r = parse_model_route(spec).expect("spec parses");
            assert_eq!(r.auth_env.as_deref(), Some("XAI_API_KEY"), "for {spec}");
            assert_eq!(r.translate, translate, "for {spec}");
            assert_eq!(r.target_model.as_deref(), target, "for {spec}");
            assert_eq!(
                r.upstream.as_ref().unwrap().as_str(),
                "https://api.x.ai/v1",
                "for {spec}"
            );
        }
    }

    /// Every existing spelling keeps parsing to no credential, which is what
    /// makes the flag opt-in rather than a behavior change for routes already
    /// in someone's flags file.
    #[test]
    fn a_route_without_the_marker_carries_no_credential() {
        for spec in [
            "m=https://api.openai.com/v1",
            "m=https://api.openai.com/v1:openai",
            "m=https://api.openai.com/v1:openai:gpt-5.5",
            "m=cursor:cursor-grok-4.6-high",
        ] {
            let r = parse_model_route(spec).expect("spec parses");
            assert!(r.auth_env.is_none(), "for {spec}");
        }
    }

    /// The whole point of taking a name is that the flags file holds no
    /// secrets. A pasted token does not look like a variable name, so say so
    /// at startup rather than exporting it to an upstream.
    #[test]
    fn a_literal_token_is_rejected() {
        for spec in [
            "m=https://api.x.ai/v1:openai:grok-4.6:auth=xai-abc123.def-456",
            "m=https://api.x.ai/v1:openai:grok-4.6:auth=sk-proj-AAAA/BBBB",
            "m=https://api.x.ai/v1:openai:grok-4.6:auth=",
            "m=https://api.x.ai/v1:openai:grok-4.6:auth=9LIVES",
        ] {
            assert!(parse_model_route(spec).is_err(), "for {spec}");
        }
    }
}

#[cfg(test)]
mod ctx_implies_interception_tests {
    use super::*;
    use clap::Parser;

    fn cfg(extra: &[&str]) -> Config {
        let mut argv = vec!["headroom-proxy", "--upstream", "https://api.anthropic.com"];
        argv.extend_from_slice(extra);
        Config::from_cli(CliArgs::try_parse_from(argv).unwrap())
    }

    #[test]
    fn observer_flags_parse_and_default_off() {
        let c = cfg(&[]);
        assert!(!c.observer);
        assert_eq!(c.observer_model, None);
        assert_eq!(c.observer_interval, 6);
        assert_eq!(c.observer_context_budget, 30_000);
        assert!(c.observer_inject);
        assert_eq!(c.observer_state_file, None);

        let c = cfg(&[
            "--observer",
            "true",
            "--observer-model",
            "claude-observer",
            "--observer-interval",
            "3",
            "--observer-context-budget",
            "8000",
            "--observer-inject",
            "false",
        ]);
        assert!(c.observer);
        assert_eq!(c.observer_model.as_deref(), Some("claude-observer"));
        assert_eq!(c.observer_interval, 3);
        assert_eq!(c.observer_context_budget, 8_000);
        assert!(!c.observer_inject);
    }

    /// The intercept arm buffers up to `compression_max_body_bytes`, so a
    /// value above the hard limit would let it accept a body the hard limit
    /// refuses.
    #[test]
    fn compression_max_body_bytes_never_exceeds_max_body_bytes() {
        let c = cfg(&[
            "--max-body-bytes",
            "1024",
            "--compression-max-body-bytes",
            "2048",
        ]);
        assert_eq!(c.compression_max_body_bytes, 1024);
        let c = cfg(&[
            "--max-body-bytes",
            "4096",
            "--compression-max-body-bytes",
            "1024",
        ]);
        assert_eq!(c.compression_max_body_bytes, 1024);
    }

    /// The default exclude list has to survive the trip from the constant
    /// through clap and the CSV split, or file reads get lossily compressed
    /// with nothing stored to retrieve them from.
    #[test]
    fn exclude_tools_defaults_to_the_python_list() {
        let c = cfg(&[]);
        for tool in [
            "Read",
            "Glob",
            "Grep",
            "Write",
            "Edit",
            "WebSearch",
            "WebFetch",
            "read_file",
            "Skill",
        ] {
            assert!(
                c.exclude_tools.iter().any(|t| t == tool),
                "{tool} must be excluded from compression by default"
            );
        }
        for tool in ["Read", "read_file", "Skill", "skill"] {
            assert!(
                headroom_core::tool_exclusion::is_tool_excluded(
                    tool,
                    c.exclude_tools.iter().map(String::as_str)
                ),
                "{tool} must match the parsed default through is_tool_excluded"
            );
        }
    }

    /// An operator who wants the old behaviour can still ask for it.
    #[test]
    fn exclude_tools_can_be_emptied_explicitly() {
        let c = cfg(&["--exclude-tools", ""]);
        assert!(c.exclude_tools.is_empty());
    }

    /// FINDING-018: `--protect-tool-results` merges into the exclude set
    /// (faithful port of Python server.py:964-972) — and survives an
    /// explicit `--exclude-tools ""`, since explicit protection wins.
    #[test]
    fn protect_tool_results_merges_into_exclude_set() {
        let c = cfg(&["--protect-tool-results", "Bash,WebFetch"]);
        for tool in ["Bash", "WebFetch"] {
            assert!(
                c.exclude_tools.iter().any(|t| t == tool),
                "{tool} must be excluded via protect_tool_results"
            );
        }
        let c = cfg(&["--exclude-tools", "", "--protect-tool-results", "Bash"]);
        assert!(c.exclude_tools.iter().any(|t| t == "Bash"));
    }

    /// Cross-session seeding changes newborn-session wire bytes, so it must
    /// stay off unless explicitly requested — through the flag and the env.
    #[test]
    fn cross_session_seed_defaults_off_and_parses() {
        assert!(!cfg(&[]).ctx_offload_cross_session_seed);
        // Bool flags take an explicit value in this CLI (`ArgAction::Set`).
        assert!(cfg(&["--ctx-offload-cross-session-seed=true"]).ctx_offload_cross_session_seed);
        assert!(!cfg(&["--ctx-offload-cross-session-seed=false"]).ctx_offload_cross_session_seed);
    }

    #[test]
    fn ctx_flags_force_interception_on() {
        for flag in [
            "--ctx-capture=true",
            "--ctx-offload=true",
            "--ctx-inject=true",
        ] {
            let c = cfg(&[flag]);
            assert!(c.compression, "{flag} must imply interception");
            // Interception on with an unset mode resolves to
            // all_messages — buffering every body and then compressing
            // nothing was the bug this replaces.
            assert!(
                matches!(c.compression_mode, CompressionMode::AllMessages),
                "{flag} must resolve the mode to all_messages, got {:?}",
                c.compression_mode
            );
        }
    }

    #[test]
    fn no_ctx_flags_keeps_interception_off() {
        assert!(!cfg(&[]).compression);
        assert!(!cfg(&["--ctx-capture=false"]).compression);
    }

    #[test]
    fn bare_args_resolve_mode_off() {
        assert!(matches!(cfg(&[]).compression_mode, CompressionMode::Off));
    }

    #[test]
    fn users_ctx_flag_set_resolves_to_all_messages() {
        let c = cfg(&[
            "--ctx-capture=true",
            "--ctx-offload=true",
            "--ctx-inject=true",
        ]);
        assert!(c.compression);
        assert!(matches!(c.compression_mode, CompressionMode::AllMessages));
    }

    #[test]
    fn explicit_off_wins_over_ctx_flags() {
        let c = cfg(&[
            "--ctx-capture=true",
            "--ctx-offload=true",
            "--ctx-inject=true",
            "--compression-mode",
            "off",
        ]);
        assert!(c.compression, "ctx flags still turn interception on");
        assert!(
            matches!(c.compression_mode, CompressionMode::Off),
            "an explicit --compression-mode off must never be overridden"
        );
    }

    #[test]
    fn explicit_mode_survives_resolution() {
        let c = cfg(&["--compression", "--compression-mode", "live_zone"]);
        assert!(matches!(c.compression_mode, CompressionMode::LiveZone));
    }
}

#[cfg(test)]
mod model_route_keyword_tests {
    use super::*;

    fn route(spec: &str) -> ProviderRoute {
        parse_model_route(spec).expect("spec parses")
    }

    /// `openai` is an exact alias of `translate` — same parse, same behaviour.
    #[test]
    fn openai_and_translate_parse_identically() {
        let url = "https://api.openai.com/v1";
        for (a, b) in [
            (format!("m={url}:translate"), format!("m={url}:openai")),
            (
                format!("m={url}:translate:gpt-5.6-terra"),
                format!("m={url}:openai:gpt-5.6-terra"),
            ),
        ] {
            let (left, right) = (route(&a), route(&b));
            assert_eq!(left.translate, right.translate);
            assert_eq!(left.target_model, right.target_model);
            assert_eq!(left.upstream, right.upstream);
        }
    }

    #[test]
    fn the_alias_carries_the_target_model() {
        let r = route("claude-codex-terra=https://api.openai.com/v1:openai:gpt-5.6-terra");
        assert!(r.translate);
        assert_eq!(r.target_model.as_deref(), Some("gpt-5.6-terra"));
        assert_eq!(r.model_prefix, "claude-codex-terra");
    }

    /// The keyword must not be picked up out of the URL itself — `openai`
    /// appears in `api.openai.com`, but not preceded by a colon.
    #[test]
    fn a_host_containing_the_keyword_is_not_mistaken_for_it() {
        let r = route("m=https://api.openai.com/v1");
        assert!(!r.translate, "plain URL must not enable translation");
        assert_eq!(r.target_model, None);
        assert_eq!(r.upstream.unwrap().as_str(), "https://api.openai.com/v1");
    }

    #[test]
    fn an_empty_target_is_rejected_for_either_keyword() {
        for spec in [
            "m=https://api.openai.com/v1:translate:",
            "m=https://api.openai.com/v1:openai:",
        ] {
            assert!(
                parse_model_route(spec).is_err(),
                "{spec} should be rejected"
            );
        }
    }

    /// The original spelling must keep working — existing configs depend on it.
    #[test]
    fn the_original_translate_spelling_still_works() {
        let r = route("m=https://api.openai.com/v1:translate:gpt-5.6-luna");
        assert!(r.translate);
        assert_eq!(r.target_model.as_deref(), Some("gpt-5.6-luna"));
    }
}

#[cfg(test)]
mod shadowed_route_tests {
    use super::*;

    fn shadowed(specs: &[&str]) -> Vec<(String, String)> {
        let routes: Vec<ProviderRoute> = specs
            .iter()
            .map(|s| parse_model_route(s).expect("spec parses"))
            .collect();
        shadowed_routes(&routes)
            .into_iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect()
    }

    #[test]
    fn distinct_names_are_all_reachable() {
        assert!(
            shadowed(&[
                "claude-codex-5.6=https://api.openai.com/:openai:gpt-5.6-luna",
                "claude-codex-5.6-terra=https://api.openai.com/:openai:gpt-5.6-terra",
                "claude-codex-5.6-sol=https://api.openai.com/:openai:gpt-5.6-sol",
            ])
            .is_empty()
        );
    }

    /// The mistake this exists to catch: three variants of one model written
    /// under one name, where only the first is ever reachable.
    #[test]
    fn a_repeated_name_reports_every_later_copy() {
        let hits = shadowed(&[
            "claude-codex-5.6=https://api.openai.com/:openai:gpt-5.6-luna",
            "claude-codex-5.6=https://api.openai.com/:openai:gpt-5.6-terra",
            "claude-codex-5.6=https://api.openai.com/:openai:gpt-5.6-sol",
        ]);
        assert_eq!(
            hits,
            vec![
                ("claude-codex-5.6".into(), "claude-codex-5.6".into()),
                ("claude-codex-5.6".into(), "claude-codex-5.6".into()),
            ]
        );
    }

    #[test]
    fn an_earlier_prefix_route_swallows_a_later_exact_one() {
        let hits = shadowed(&[
            "claude-codex-*=https://api.openai.com/:openai:gpt-5.6-luna",
            "claude-codex-5.6-sol=https://api.openai.com/:openai:gpt-5.6-sol",
        ]);
        assert_eq!(
            hits,
            vec![("claude-codex-5.6-sol".into(), "claude-codex-*".into())]
        );
    }

    /// Order is what makes a route dead, so the specific-first arrangement of
    /// the same two routes must stay quiet.
    #[test]
    fn the_specific_route_listed_first_is_fine() {
        assert!(
            shadowed(&[
                "claude-codex-5.6-sol=https://api.openai.com/:openai:gpt-5.6-sol",
                "claude-codex-*=https://api.openai.com/:openai:gpt-5.6-luna",
            ])
            .is_empty()
        );
    }
}

#[cfg(test)]
mod ambiguous_codex_route_tests {
    use super::*;

    fn routes(spec: &str) -> Vec<ProviderRoute> {
        vec![parse_model_route(spec).expect("spec parses")]
    }

    /// The warning only fires for the genuinely ambiguous shape: translating to
    /// OpenAI, no target model, Codex auth configured. Everything else is a
    /// legitimate configuration and must stay quiet.
    ///
    /// `tracing` output is not captured here, so these run the predicate the
    /// function branches on rather than reading the emitted line.
    fn would_warn(spec: &str, codex_auth: Option<&str>) -> bool {
        if codex_auth.is_none() {
            return false;
        }
        routes(spec).iter().any(is_ambiguous_codex_route)
    }

    #[test]
    fn the_ambiguous_shape_warns() {
        assert!(would_warn(
            "m=https://api.openai.com/v1:openai",
            Some("/home/u/.codex/auth.json")
        ));
    }

    #[test]
    fn a_route_with_a_target_model_does_not_warn() {
        assert!(!would_warn(
            "m=https://api.openai.com/v1:openai:gpt-5.6-terra",
            Some("/home/u/.codex/auth.json")
        ));
    }

    /// Without Codex auth, a chat-completions route is a deliberate choice.
    #[test]
    fn without_codex_auth_nothing_warns() {
        assert!(!would_warn("m=https://api.openai.com/v1:openai", None));
    }

    /// The warning exists because a Codex-bound route would be handed a
    /// ChatGPT bearer token. A route naming its own credential is never handed
    /// one, so the advice would be wrong — it would push the operator toward
    /// `/v1/responses` when chat-completions is what they asked for.
    #[test]
    fn a_route_with_its_own_credential_does_not_warn() {
        assert!(!would_warn(
            "m=https://api.openai.com/v1:openai:auth=OPENAI_API_KEY",
            Some("/home/u/.codex/auth.json")
        ));
    }

    /// A non-OpenAI upstream is someone else's gateway; not our business.
    #[test]
    fn a_third_party_upstream_does_not_warn() {
        assert!(!would_warn(
            "m=https://my-gateway.internal/v1:openai",
            Some("/home/u/.codex/auth.json")
        ));
    }

    /// Calling it must never panic, whatever the input.
    #[test]
    fn the_warning_helper_is_safe_to_call() {
        warn_on_ambiguous_codex_routes(&[], None);
        warn_on_ambiguous_codex_routes(
            &routes("m=https://api.openai.com/v1:openai"),
            Some("/home/u/.codex/auth.json"),
        );
    }
}

#[cfg(test)]
mod rollout_input_tests {
    use super::*;

    #[test]
    fn explicit_rollout_inputs_are_strict_and_diagnosable() {
        assert_eq!(parse_rollout_channel("CANARY").unwrap(), "canary");
        assert!(
            parse_rollout_channel("stabel")
                .unwrap_err()
                .contains("unknown rollout channel")
        );
        assert!(parse_rollout_features("native-bedrock").is_ok());
        let error = parse_rollout_features("native_bedrok").unwrap_err();
        assert!(error.contains("native_bedrok"));
        assert!(error.contains("native_bedrock"));
    }

    #[test]
    fn legacy_false_flags_remain_effective_rollout_disables() {
        let args = CliArgs::try_parse_from([
            "headroom-proxy",
            "--upstream",
            "http://127.0.0.1:9",
            "--enable-responses-streaming",
            "false",
            "--enable-bedrock-native",
            "false",
        ])
        .unwrap();

        let config = Config::from_cli(args);

        for feature in [Feature::OpenAiResponsesStreaming, Feature::NativeBedrock] {
            let decision = config.rollout.decision(feature);
            assert!(!decision.enabled);
            assert!(decision.disabled);
            assert_eq!(
                decision.reason,
                headroom_core::rollout::FeatureDecisionReason::Disabled
            );
        }
        assert!(!config.enable_responses_streaming);
        assert!(!config.enable_bedrock_native);
    }

    #[test]
    fn native_bedrock_is_off_by_default_and_follows_rollout_requests() {
        let parse = |extra: &[&str]| {
            let mut argv = vec!["headroom-proxy", "--upstream", "http://127.0.0.1:9"];
            argv.extend_from_slice(extra);
            Config::from_cli(CliArgs::try_parse_from(argv).unwrap())
        };
        assert!(!parse(&[]).enable_bedrock_native);
        assert!(parse(&["--features", "native_bedrock"]).enable_bedrock_native);
        assert!(parse(&["--enable-bedrock-native", "true"]).enable_bedrock_native);
        assert!(
            !parse(&[
                "--features",
                "native_bedrock",
                "--disable-features",
                "native_bedrock"
            ])
            .enable_bedrock_native
        );
        assert!(
            !parse(&[
                "--features",
                "native_bedrock",
                "--enable-bedrock-native",
                "false"
            ])
            .enable_bedrock_native
        );
        let default_config = parse(&[]);
        assert!(!default_config.enable_vertex_native);
        assert!(!default_config.vertex_allow_non_google_upstream);
    }

    #[test]
    fn native_stats_require_explicit_opt_in() {
        let base = ["headroom-proxy", "--upstream", "http://127.0.0.1:9"];
        let default_config = Config::from_cli(CliArgs::try_parse_from(base).unwrap());
        assert!(!default_config.stats);

        let enabled = Config::from_cli(
            CliArgs::try_parse_from([
                "headroom-proxy",
                "--upstream",
                "http://127.0.0.1:9",
                "--stats=true",
            ])
            .unwrap(),
        );
        assert!(enabled.stats);
    }
}

#[cfg(test)]
mod live_flags_file_tests {
    use super::*;

    /// The routes actually written in `~/.headroom-flags.sh`. A bad spec is
    /// only logged and skipped at startup, so a typo there is a route that
    /// silently never matches.
    #[test]
    fn the_grok_cursor_routes_parse() {
        for (spec, cursor_id) in [
            (
                "claude-grok-4.6=cursor:cursor-grok-4.6-{effort}",
                "cursor-grok-4.6-{effort}",
            ),
            (
                "claude-grok-4.6-xhigh=cursor:cursor-grok-4.6-xhigh",
                "cursor-grok-4.6-xhigh",
            ),
            (
                "claude-grok-4.6-high=cursor:cursor-grok-4.6-high",
                "cursor-grok-4.6-high",
            ),
            (
                "claude-grok-4.6-low=cursor:cursor-grok-4.6-low",
                "cursor-grok-4.6-low",
            ),
        ] {
            let r = parse_model_route(spec).expect("spec parses");
            assert_eq!(r.cursor_agent.as_deref(), Some(cursor_id), "for {spec}");
            assert!(r.upstream.is_none(), "a cursor route has no HTTP upstream");
            assert!(r.auth_env.is_none(), "the subscription needs no key");
            assert!(!r.translate);
            assert!(r.matches(spec.split('=').next().unwrap()));
        }
    }

    /// The effort-driven alias is an exact match, so the pinned ones beside it
    /// are still reachable. A `*` there would have swallowed them.
    #[test]
    fn the_effort_alias_does_not_shadow_the_pinned_ones() {
        let open = parse_model_route("claude-grok-4.6=cursor:cursor-grok-4.6-{effort}").unwrap();
        for pinned in [
            "claude-grok-4.6-xhigh",
            "claude-grok-4.6-high",
            "claude-grok-4.6-low",
        ] {
            assert!(!open.matches(pinned), "{pinned} was swallowed");
        }
        assert!(open.matches("claude-grok-4.6"));
    }
}

#[cfg(test)]
mod cursor_effort_tests {
    use super::*;

    fn route(spec: &str) -> ProviderRoute {
        parse_model_route(spec).expect("spec parses")
    }

    /// One alias, every tier — the point of the placeholder.
    #[test]
    fn the_placeholder_takes_the_requested_level() {
        let r = route("claude-grok-4.6=cursor:cursor-grok-4.6-{effort}");
        for level in ["low", "medium", "high", "xhigh"] {
            assert_eq!(
                r.resolve_cursor_agent(Some(level)).as_deref(),
                Some(format!("cursor-grok-4.6-{level}").as_str())
            );
        }
    }

    /// `max` is the one level Claude Code has and Cursor does not. Passing it
    /// through would name a model that does not exist.
    #[test]
    fn max_lands_on_the_top_tier_cursor_actually_has() {
        let r = route("claude-grok-4.6=cursor:cursor-grok-4.6-{effort}");
        assert_eq!(
            r.resolve_cursor_agent(Some("max")).as_deref(),
            Some("cursor-grok-4.6-xhigh")
        );
    }

    /// No effort, or one nobody recognises, must not silently demote the
    /// model. `high` is what the un-suffixed Cursor id means.
    #[test]
    fn an_absent_or_unknown_level_falls_back_to_high() {
        let r = route("claude-grok-4.6=cursor:cursor-grok-4.6-{effort}");
        for level in [None, Some("turbo"), Some("")] {
            assert_eq!(
                r.resolve_cursor_agent(level).as_deref(),
                Some("cursor-grok-4.6-high"),
                "for {level:?}"
            );
        }
    }

    /// A pinned id is a deliberate choice and the request must not move it.
    #[test]
    fn a_route_without_the_placeholder_ignores_the_effort() {
        let r = route("claude-grok-4.6-low=cursor:cursor-grok-4.6-low");
        assert_eq!(
            r.resolve_cursor_agent(Some("xhigh")).as_deref(),
            Some("cursor-grok-4.6-low")
        );
    }

    #[test]
    fn an_http_route_has_no_cursor_model_to_resolve() {
        let r = route("m=https://api.openai.com/v1:openai:gpt-5.6");
        assert!(r.resolve_cursor_agent(Some("high")).is_none());
    }
}
