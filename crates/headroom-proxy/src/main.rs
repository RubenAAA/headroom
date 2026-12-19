//! headroom-proxy: transparent reverse proxy binary.
//!
//! Drops in front of the existing Python proxy. End-users hit the public
//! port; this binary forwards every HTTP/SSE/WebSocket request verbatim to
//! `--upstream`. See docs/notes/rust-dev.md for the operator runbook.

// Edition 2024 makes std::env::set_var and remove_var unsafe. Tests call them
// to set up config; non-test code stays free of unsafe.
#![cfg_attr(test, allow(unsafe_code, clippy::undocumented_unsafe_blocks))]

use std::net::SocketAddr;
use std::time::UNIX_EPOCH;

use clap::Parser;
use headroom_proxy::config::CliArgs;
use headroom_proxy::{AppState, Config, build_app};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

/// Process-wide allocator for the proxy binary. The request path is
/// allocation-heavy (a JSON parse/strip/serialize round-trip per
/// request plus header-map and framing churn); mimalloc measured
/// 1.6-1.7x over the system allocator on that workload with
/// byte-identical output. Scoped to this binary (not the lib) so
/// test harnesses and downstream crates keep the default.
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    // Before anything opens a database: SQLite refuses process-wide settings
    // once its library has initialised.
    headroom_core::sqlite_tuning::apply();
    let mut args = CliArgs::parse();
    // Pool entries stay out of argv (they may contain SOCKS credentials).
    // Capture and remove them before creating the multithreaded runtime, just
    // like the single-provider proxy URL below.
    if let Ok(pool) = std::env::var("HEADROOM_ZEN_HTTP_PROXY_POOL") {
        args.zen_http_proxy_pool = pool
            .lines()
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .map(str::to_string)
            .collect();
    }
    // SAFETY: still single-threaded. Nothing above spawns a thread and the
    // tokio runtime starts below.
    #[allow(unsafe_code)]
    unsafe {
        std::env::remove_var("HEADROOM_ZEN_HTTP_PROXY_POOL");
        // These are launcher/watcher controls, not proxy request configuration.
        // Keep them out of helper processes spawned by the proxy.
        std::env::remove_var("HEADROOM_ZEN_EGRESS_ROTATE_COMMAND");
        std::env::remove_var("HEADROOM_ZEN_EGRESS_ROTATE_TIMEOUT");
        std::env::remove_var("HEADROOM_ZEN_EGRESS_MODE");
        // Clap has captured the provider-proxy URL. Remove it before creating the
        // multithreaded runtime so helper processes spawned by the proxy do not
        // inherit SOCKS credentials from this configuration variable.
        if args.http_proxy.is_some() {
            std::env::remove_var("HEADROOM_HTTP_PROXY");
        }
        // ONNX Runtime 1.31+ uploads usage telemetry to Microsoft unless this
        // is set when the runtime loads. Upstream sets it on Python import;
        // this binary has no Python, so default it here. An explicit value,
        // `0` included, is kept (upstream `31f13040`).
        if std::env::var_os("ORT_DISABLE_TELEMETRY").is_none() {
            std::env::set_var("ORT_DISABLE_TELEMETRY", "1");
        }
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .on_thread_park(collect_if_purge_requested)
        .build()?
        .block_on(run(args))
}

async fn run(args: CliArgs) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let config = Config::from_cli(args);

    init_tracing(&config.log_level);
    // Refuse a token-less non-loopback bind (upstream `ee731d7e`): serving
    // the /v1/* relay to the whole network with no token is a startup
    // error, not a warning. Exits non-zero with the reason on stderr.
    // Skipped for a socket bind: no TCP port opens, so there is no
    // network surface to refuse. Checked before any state or background
    // task exists, so a refused start leaves nothing half-built.
    if config.uds.is_none()
        && let Err(reason) = headroom_proxy::bind_policy::enforce_bind_policy(
            &config.listen,
            config.proxy_token.is_some(),
        )
    {
        tracing::error!(event = "proxy_bind_refused", reason = %reason);
        eprintln!("headroom-proxy: {reason}");
        std::process::exit(2);
    }
    headroom_core::init_ort_ep();

    // Runs after tracing is up so the warning is actually visible.
    headroom_proxy::config::warn_on_ambiguous_codex_routes(
        &config.model_routes,
        config.codex_auth_file.as_deref(),
    );
    headroom_proxy::config::warn_on_shadowed_routes(&config.model_routes);

    // Before the first turn, because that is the only time it can be acted on:
    // a NIC left with receive offload on corrupts TLS records for the whole
    // session, and the turns it kills are paid for.
    headroom_proxy::net_offload::warn_if_offload_corrupts_tls();

    log_startup(&config);
    warn_on_inert_settings(&config);
    headroom_proxy::vertex::raw_predict::warn_if_upstream_not_google(&config);

    let state = AppState::new(config.clone())?;
    // Process-global redaction switch, set once here rather than in
    // `AppState::new`: states are rebuilt in tests several per process, and
    // per-construction writes race. Production builds exactly one state, so
    // once here carries the same value with none of the flicker.
    headroom_proxy::redact::set_redact_paths(config.redact_paths);

    let state = with_bedrock_credentials(state, &config).await;
    init_live_zone_compressors(&config);
    let _cc_reconciler = start_cc_reconciler(&config, &state);

    spawn_resource_heartbeat();
    spawn_memory_release(&config, &state);
    spawn_cursor_reaper(&config, &state);
    spawn_savings_handoff_absorber(&state);

    serve(state, &config).await
}

/// Identity, so a log line can be tied to the process and the build that
/// wrote it. The log outlives any one run — it is appended across restarts
/// and reboots — and carried exactly one `headroom-proxy starting` marker
/// across five files and 22 runs, so "scope the measurement by process
/// start", which is the rule every re-cache number here depends on, could
/// not actually be followed. Version alone does not separate two builds of
/// the same version; the binary's size and mtime do.
fn binary_identity() -> (u64, u64) {
    std::env::current_exe()
        .and_then(|path| path.metadata())
        .map(|meta| {
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_secs());
            (meta.len(), mtime)
        })
        .unwrap_or((0, 0))
}

fn log_startup(config: &Config) {
    let (binary_len, binary_mtime) = binary_identity();
    tracing::info!(
        pid = std::process::id(),
        version = env!("CARGO_PKG_VERSION"),
        binary_len = binary_len,
        binary_mtime = binary_mtime,
        listen = %config.listen,
        upstream = %config.upstream,
        upstream_timeout_s = config.upstream_timeout.as_secs(),
        upstream_connect_timeout_s = config.upstream_connect_timeout.as_secs(),
        upstream_write_timeout_s = config.upstream_write_timeout.as_secs(),
        max_body_bytes = config.max_body_bytes,
        rewrite_host = config.rewrite_host,
        graceful_shutdown_timeout_s = config.graceful_shutdown_timeout.as_secs(),
        rollout_channel = config.rollout.config.channel.as_str(),
        rollout_features_enabled = ?config.rollout.enabled(),
        rollout_features_disabled = ?config.rollout.config.disabled,
        unsafe_allow_unstable_features = config.rollout.config.unsafe_allow_unstable,
        rollout_registry_digest = %config.rollout.registry_digest,
        rollout_snapshot_digest = %config.rollout.snapshot_digest(),
        qualification_eligible = config.rollout.qualification_eligible(),
        "headroom-proxy starting"
    );
}

fn warn_on_inert_settings(config: &Config) {
    // Session-sticky beta headers only run inside the compression
    // interceptor: with `--compression` off the proxy is a strict
    // byte-pipe and never mutates headers. Say so loudly at startup —
    // an operator reading `beta_header_sticky=enabled` (the default)
    // must not believe the protection is active when it isn't.
    if config.beta_header_sticky.is_enabled() && !config.compression {
        tracing::warn!(
            event = "beta_header_sticky_inactive",
            beta_header_sticky = config.beta_header_sticky.as_str(),
            compression = config.compression,
            "beta-header stickiness is enabled but the compression \
             interceptor is off; enable --compression (or \
             HEADROOM_PROXY_COMPRESSION=1) to activate it"
        );
    }

    // Licensing lives only in the Python proxy: it reads HEADROOM_LICENSE_KEY,
    // builds a `UsageReporter`, and lets an expired key past its grace period
    // turn compression off. This binary has no license plumbing at all, so it
    // compresses regardless — which is right for every deployment without a
    // key, and wrong in silence for one with a key that expects enforcement
    // and usage reporting. Now that the Rust proxy is the default dispatch,
    // say so rather than letting an operator infer from the Python banner
    // that a managed deployment is still being metered.
    if std::env::var("HEADROOM_LICENSE_KEY").is_ok_and(|k| !k.trim().is_empty()) {
        tracing::warn!(
            event = "license_key_ignored",
            "HEADROOM_LICENSE_KEY is set but this proxy has no licensing: \
             no usage is reported and no expiry is enforced; run the Python \
             proxy (HEADROOM_USE_PYTHON_PROXY=1) if a managed deployment \
             needs either"
        );
    }

    // Both flags parse for flag-file compatibility and do nothing in any
    // mode (see their docs in config.rs). Upstream warns the same way for
    // cache mode (ba824539d); here it is every mode.
    if config.read_lifecycle || config.read_maturation {
        tracing::warn!(
            event = "read_flags_inert",
            read_lifecycle = config.read_lifecycle,
            read_maturation = config.read_maturation,
            "--read-lifecycle and --read-maturation are accepted but not wired \
             into this proxy; setting them changes nothing"
        );
    }
}

/// PR-D1: resolve AWS credentials at startup via the `aws-config`
/// default chain. The provider is kept and asked again before the
/// cached credentials expire (`bedrock::credentials`).
/// Failure is NOT fatal — the proxy may run in front of a non-AWS
/// upstream — but the Bedrock invoke handler refuses to forward
/// unsigned requests when `bedrock_credentials` is `None`
/// (see `bedrock::invoke::handle_invoke`).
async fn with_bedrock_credentials(state: AppState, config: &Config) -> AppState {
    if !config.enable_bedrock_native {
        return state;
    }
    match load_bedrock_credentials(config).await {
        Ok(source) => {
            tracing::info!(
                event = "bedrock_credentials_loaded",
                region = %config.bedrock_region,
                profile = ?config.aws_profile,
                "AWS credentials resolved for Bedrock SigV4 signing"
            );
            state.with_bedrock_credentials_source(source)
        }
        Err(e) => {
            tracing::warn!(
                event = "bedrock_credentials_unavailable",
                region = %config.bedrock_region,
                profile = ?config.aws_profile,
                error = %e,
                "AWS credentials not available at startup; Bedrock invoke will 5xx until creds are configured"
            );
            state
        }
    }
}

fn init_live_zone_compressors(config: &Config) {
    // Gate + (when enabled) eagerly warm the Kompress PlainText compressor.
    // Default-off: it carries a ~261 MB cache-only model, so it loads only
    // when an operator opts in via `--enable-kompress`. The warm runs on a
    // blocking thread off the request path; cache-only means a cold cache
    // just leaves it deferred (PlainText passes through) rather than stalling
    // startup. The structural compressors need no such gate.
    //
    // CodeAware gate: default-ON at the dispatcher (historical behavior), set
    // here from `--code-aware` so the off-arm exists for operators that want
    // it. Our deployment pins it on (flags.sh) — the 2026-09-18 ladder
    // measured 261k tokens saved live with no invalid-syntax signal.
    //
    // `--disable-kompress` overrides `--enable-kompress`; the per-provider
    // switches can only turn Kompress off for one provider's requests.
    // `--max-items-after-crush` must land before the first dispatch builds
    // the SmartCrusher singleton, which is why it is set here.
    headroom_core::transforms::set_code_aware_enabled(config.code_aware_enabled);
    let kompress_on = config.enable_kompress && !config.disable_kompress;
    headroom_core::transforms::set_kompress_enabled(kompress_on);
    headroom_core::transforms::set_lossless_only_enabled(config.lossless);
    headroom_core::transforms::set_kompress_disabled_per_provider(
        config.disable_kompress_anthropic,
        config.disable_kompress_openai,
    );
    headroom_core::transforms::set_smart_crusher_max_items(config.max_items_after_crush);
    if kompress_on {
        tokio::task::spawn_blocking(|| {
            let ready = headroom_core::transforms::warm_live_zone_compressors();
            tracing::info!(
                event = "kompress_warm",
                kompress_ready = ready,
                "Kompress enabled; warmed live-zone compressors (cache-only)"
            );
        });
    }
}

/// cc-switch reconciler (opt-in: HEADROOM_CC_SWITCH_RECONCILE=1).
/// Watches ~/.claude/settings.json and keeps Headroom in the request
/// path when cc-switch overwrites ANTHROPIC_BASE_URL on provider switch.
fn start_cc_reconciler(
    config: &Config,
    state: &AppState,
) -> Option<headroom_proxy::cc_switch_reconciler::CCSwitchReconciler> {
    if headroom_proxy::cc_switch_reconciler::reconciler_enabled() {
        let reconciler = headroom_proxy::cc_switch_reconciler::CCSwitchReconciler::new(
            format!("http://{}", config.listen),
            config.upstream.to_string(),
            state.dynamic_upstream.clone(),
            headroom_proxy::cc_switch_reconciler::route_official(),
            None,
        );
        reconciler.start();
        Some(reconciler)
    } else {
        None
    }
}

fn spawn_cursor_reaper(config: &Config, state: &AppState) {
    // Reap Cursor conversations abandoned mid-tool. Each one is a live
    // `cursor-agent` process blocked on a tool result that is not coming, and
    // parking a new one sweeps the old, so this timer only matters on a proxy
    // that has gone quiet — which is exactly when a forgotten process would sit
    // longest.
    //
    // Not spawned at all without a `cursor:` route. The sweep would be a no-op
    // over an empty map, but a task that cannot do anything is a task that
    // still has to be explained to whoever reads the process next.
    if config
        .model_routes
        .iter()
        .any(|route| route.cursor_agent.is_some())
    {
        let bridge = state.cursor_bridge.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(60));
            loop {
                tick.tick().await;
                let reaped = bridge
                    .reap_idle(headroom_proxy::cursor::bridge::MAX_PARK)
                    .await;
                if reaped > 0 {
                    tracing::info!(
                        event = "cursor_reaper_swept",
                        reaped,
                        "reaped abandoned cursor conversations"
                    );
                }
            }
        });
    }
}

async fn serve(
    state: AppState,
    config: &Config,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    // The ctx store only grows without this; see `ctx::retention`.
    if let Some(base) = headroom_proxy::AppState::resolve_ctx_base(config) {
        headroom_proxy::ctx::retention::spawn(base);
    }
    // The first turn on a Codex route builds its BPE tokenizer inline,
    // 350-550 ms in a release build (2026-10-12). Build it now instead.
    // Spark's models count by estimate and need none, so a proxy without a
    // tiktoken route skips this and its ~45 MB.
    if let Some(model) = config
        .model_routes
        .iter()
        .filter_map(|route| route.target_model.clone())
        .find(|model| {
            headroom_core::tokenizer::detect_backend(model)
                == headroom_core::tokenizer::Backend::Tiktoken
        })
    {
        let _ = std::thread::Builder::new()
            .name("tokenizer-warm".into())
            .spawn(move || drop(headroom_core::tokenizer::get_tokenizer(&model)));
    }

    // A socket bind never opens a TCP port: the filesystem owns access
    // control, so --listen is ignored entirely (upstream arbitrates the
    // same way: the socket wins, --host/--port are not bound).
    if let Some(uds_path) = &config.uds {
        #[cfg(unix)]
        return serve_uds(state, config, uds_path).await;
        #[cfg(not(unix))]
        {
            let _ = (state, uds_path);
            return Err(
                "--uds needs Unix domain sockets, which are unavailable on this \
                        platform. Use --listen instead."
                    .into(),
            );
        }
    }

    let savings_tracker = state.savings_tracker.clone();
    warn_if_compression_mode_off(config);

    // Savings ledger: background persistence while serving, plus a
    // best-effort final flush after the server drains (capture tasks
    // are detached, so a request finishing in the same instant as
    // shutdown may still miss it — see observability::capture docs).
    let stats_ledger = state.stats.clone();
    if config.stats {
        start_stats_flusher(&stats_ledger);
    }

    let app = build_app(state).into_make_service_with_connect_info::<SocketAddr>();

    let listener = tokio::net::TcpListener::bind(config.listen).await?;
    tracing::info!(addr = %listener.local_addr()?, "listening");

    let grace = config.graceful_shutdown_timeout;

    let signalled_at: std::sync::Arc<std::sync::OnceLock<std::time::Instant>> =
        std::sync::Arc::new(std::sync::OnceLock::new());
    let mark = signalled_at.clone();
    let (drain_started_tx, drain_started_rx) = tokio::sync::oneshot::channel::<()>();

    let serve = axum::serve(listener, app).with_graceful_shutdown(drain_on_signal(
        savings_tracker,
        mark,
        drain_started_tx,
        grace,
    ));
    let result = drive_serve(serve, &signalled_at, drain_started_rx, grace).await;
    // Best-effort final ledger flush after the server drains (the
    // flusher task stops with the runtime; see above).
    stats_ledger.flush().await;
    result
}

/// Savings observability: with the master compression switch on
/// but the mode off, the dispatcher passes every body through and
/// tokens_saved reads 0 on the dashboard with no hint why. Say so
/// once at startup instead of letting the zero look like a bug.
fn warn_if_compression_mode_off(config: &Config) {
    if config.compression
        && matches!(
            config.compression_mode,
            headroom_proxy::config::CompressionMode::Off
        )
    {
        tracing::warn!(
            event = "compression_mode_off",
            "--compression is on but --compression-mode is `off`: bodies \
             pass through unmodified and the dashboard's compression \
             savings will read 0. Set --compression-mode live_zone to \
             engage the dispatcher."
        );
    }
}

/// Start the native savings stats for the TCP serve path: warm the price
/// table, announce the ledger, and spawn its background flusher.
fn start_stats_flusher(
    stats_ledger: &std::sync::Arc<headroom_proxy::observability::ledger::Ledger>,
) {
    // Pay the vendored price-table parse now, not on the first
    // recorded request.
    headroom_proxy::observability::pricing::warm();
    tracing::info!(
        event = "stats_enabled",
        path = ?stats_ledger.path().map(|p| p.display().to_string()),
        "native savings stats active (/stats, /dashboard)"
    );
    headroom_proxy::observability::ledger::spawn_flusher(stats_ledger.clone());
}

/// Serve the app on a Unix domain socket instead of TCP. Request handling
/// is untouched; only the transport differs. The socket file is removed on
/// exit so a stale path never blocks the next start.
#[cfg(unix)]
async fn serve_uds(
    state: AppState,
    config: &Config,
    uds_path: &std::path::Path,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let resolved = headroom_proxy::uds::prepare_uds_path(uds_path).await?;
    let savings_tracker = state.savings_tracker.clone();
    let stats_ledger = state.stats.clone();
    if config.stats {
        headroom_proxy::observability::pricing::warm();
        headroom_proxy::observability::ledger::spawn_flusher(stats_ledger.clone());
    }
    let app = headroom_proxy::uds::uds_router(state).into_make_service();

    let listener = tokio::net::UnixListener::bind(&resolved)?;
    headroom_proxy::uds::restrict_socket_mode(&resolved)?;
    for line in headroom_proxy::uds::socket_usage_lines(&resolved) {
        tracing::info!("{line}");
    }

    let grace = config.graceful_shutdown_timeout;

    let signalled_at: std::sync::Arc<std::sync::OnceLock<std::time::Instant>> =
        std::sync::Arc::new(std::sync::OnceLock::new());
    let mark = signalled_at.clone();
    let (drain_started_tx, drain_started_rx) = tokio::sync::oneshot::channel::<()>();

    let serve = axum::serve(listener, app).with_graceful_shutdown(drain_on_signal(
        savings_tracker,
        mark,
        drain_started_tx,
        grace,
    ));
    let result = drive_serve(serve, &signalled_at, drain_started_rx, grace).await;
    stats_ledger.flush().await;
    // The listener is gone here, so no live socket can exist at the path;
    // remove the file the way upstream does on server exit.
    headroom_proxy::uds::remove_uds_path(&resolved);
    result
}

/// Build the graceful-shutdown future shared by the TCP and socket serve
/// paths.
///
/// The shutdown future used to `sleep(grace)` before returning. Axum only
/// begins draining once this future completes, so the timeout delayed the
/// drain by its own length and then waited on in-flight connections with no
/// limit at all. Three deploys on 2026-09-03 needed SIGKILL after the
/// process outlived a 30s grace by more than ten seconds. Return as soon as
/// the signal lands, and bound the drain below, which is what the flag says
/// it does.
async fn drain_on_signal(
    savings_tracker: std::sync::Arc<headroom_core::savings_tracker::SavingsTracker>,
    mark: std::sync::Arc<std::sync::OnceLock<std::time::Instant>>,
    drain_started_tx: tokio::sync::oneshot::Sender<()>,
    grace: std::time::Duration,
) {
    shutdown_signal().await;
    let _ = mark.set(std::time::Instant::now());
    // Before this future returns and the listener closes: the next proxy
    // starts once the port is free and loads the savings file then, so the
    // final write has to be on disk first.
    savings_tracker.begin_handoff();
    log_shutdown_started(grace);
    let _ = drain_started_tx.send(());
}

/// Shared drain driver for the TCP and socket serve futures.
async fn drive_serve(
    serve: impl std::future::IntoFuture<Output = std::io::Result<()>>,
    signalled_at: &std::sync::OnceLock<std::time::Instant>,
    drain_started_rx: tokio::sync::oneshot::Receiver<()>,
    grace: std::time::Duration,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    // `WithGracefulShutdown` is `IntoFuture`, not `Future`, so it cannot be
    // polled in the `select!` below until it is converted.
    let serve = std::future::IntoFuture::into_future(serve);
    tokio::pin!(serve);

    // Idle until the signal arrives, so the deadline bounds the drain and not
    // the proxy's whole uptime. A second signal ends the drain at once: on
    // 2026-10-21 earlyoom sent SIGTERM seven times over 123s of drain, freeing
    // nothing while swap sat at zero, because a repeat signal was ignored.
    let deadline = async move {
        if drain_started_rx.await.is_err() {
            std::future::pending::<()>().await;
        }
        tokio::select! {
            _ = tokio::time::sleep(grace) => false,
            _ = shutdown_signal() => true,
        }
    };
    tokio::pin!(deadline);

    tokio::select! {
        result = &mut serve => {
            log_drained(signalled_at);
            result?;
        }
        repeated = &mut deadline => {
            if repeated {
                log_drain_cut_short(signalled_at);
            } else {
                log_drain_timed_out(grace, signalled_at);
            }
        }
    }

    Ok(())
}

fn log_shutdown_started(grace: std::time::Duration) {
    tracing::info!(
        event = "shutdown_started",
        timeout_s = grace.as_secs(),
        "signal received; refusing new connections and draining in-flight requests"
    );
}

fn drain_ms(signalled_at: &std::sync::OnceLock<std::time::Instant>) -> u64 {
    signalled_at
        .get()
        .map_or(0, |t| t.elapsed().as_millis() as u64)
}

fn log_drained(signalled_at: &std::sync::OnceLock<std::time::Instant>) {
    tracing::info!(
        event = "shutdown_drained",
        drain_ms = drain_ms(signalled_at),
        "in-flight requests finished; exiting"
    );
}

/// Says which of the two it was. A drain that overruns because a client is
/// still streaming is expected; one that overruns with nothing in flight is a
/// task that never sees the shutdown.
fn log_drain_timed_out(
    grace: std::time::Duration,
    signalled_at: &std::sync::OnceLock<std::time::Instant>,
) {
    tracing::warn!(
        event = "shutdown_drain_timed_out",
        timeout_s = grace.as_secs(),
        drain_ms = drain_ms(signalled_at),
        "requests were still in flight when the grace period expired; exiting anyway"
    );
}

fn log_drain_cut_short(signalled_at: &std::sync::OnceLock<std::time::Instant>) {
    tracing::warn!(
        event = "shutdown_drain_cut_short",
        drain_ms = drain_ms(signalled_at),
        "second signal during the drain; exiting with requests still in flight"
    );
}

fn init_tracing(level: &str) {
    let filter = EnvFilter::try_new(level).unwrap_or_else(|_| EnvFilter::new("info"));
    let json_layer = tracing_subscriber::fmt::layer()
        .json()
        .with_current_span(false)
        .with_span_list(false);
    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(json_layer)
        .try_init();
}

/// PR-D1: resolve AWS credentials for Bedrock SigV4 signing.
///
/// Uses the `aws-config` default chain (env vars → shared profile
/// file → IMDS / ECS task role). Honours `Config::aws_profile` when
/// set; otherwise the chain picks up `AWS_PROFILE` from the
/// environment automatically. Resolves once here so a missing
/// credential is reported at startup; the returned source keeps the
/// provider for later refreshes.
async fn load_bedrock_credentials(
    config: &Config,
) -> Result<headroom_proxy::bedrock::BedrockCredentials, Box<dyn std::error::Error + Send + Sync>> {
    use aws_config::BehaviorVersion;

    let mut loader = aws_config::defaults(BehaviorVersion::latest())
        .region(aws_config::Region::new(config.bedrock_region.clone()));
    if let Some(profile) = config.aws_profile.as_deref() {
        loader = loader.profile_name(profile);
    }
    let aws_config = loader.load().await;
    let creds_provider = aws_config
        .credentials_provider()
        .ok_or("no credentials provider configured")?;
    let source = headroom_proxy::bedrock::BedrockCredentials::new(creds_provider);
    source.get().await?;
    Ok(source)
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            s.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    tracing::info!("shutdown signal received");
}

/// Log the process's own memory and thread count once a minute.
///
/// Fold in the savings records of the proxy this one replaced. That proxy
/// keeps finishing its open turns for up to the graceful-shutdown timeout
/// after this one starts, and journals what it would have recorded (see
/// `SavingsTracker::begin_handoff`). The first tick runs at once, which also
/// picks up a journal left by a proxy that stopped with nothing after it.
fn spawn_savings_handoff_absorber(state: &AppState) {
    let tracker = state.savings_tracker.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(5));
        loop {
            tick.tick().await;
            let tracker = tracker.clone();
            let absorbed = tokio::task::spawn_blocking(move || tracker.absorb_handoff())
                .await
                .unwrap_or(0);
            if absorbed > 0 {
                tracing::info!(
                    event = "savings_handoff_absorbed",
                    records = absorbed,
                    "applied savings records from the proxy this one replaced"
                );
            }
        }
    });
}

/// The proxy reported plenty about the traffic it shaped and nothing about
/// what it cost to run, so a leak or a thread pile-up could only be caught by
/// watching from outside with `ps`. One line a minute is cheap and gives the
/// growth a shape after the fact.
///
/// Reads `/proc/self/status`, so it is a no-op on platforms without it.
/// Frees replay-store memory no session can still use, every
/// `--memory-release-interval`, then hands free pages back to the OS. See
/// `cache_stabilization::prefix_replay::release` for what goes and why
/// nothing a session can still ask for does.
fn spawn_memory_release(config: &Config, state: &AppState) {
    let interval = config.memory_release_interval;
    if interval.is_zero() {
        return;
    }
    let store = state.replay_store.clone();
    let byte_cap = config.replay_memory_cap_bytes;
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(interval);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        tick.tick().await;
        loop {
            tick.tick().await;
            let sweep = store.clone();
            let started = std::time::Instant::now();
            let Ok(outcome) = tokio::task::spawn_blocking(move || {
                let outcome = sweep.release_idle(byte_cap);
                if outcome.released_anything() {
                    // This thread dropped the trees, so its heap is first.
                    purge_allocator();
                }
                outcome
            })
            .await
            else {
                continue;
            };
            if !outcome.released_anything() && outcome.stale_files_removed == 0 {
                continue;
            }
            if outcome.released_anything() {
                request_purge_on_workers().await;
            }
            tracing::info!(
                event = "memory_released",
                idle_trackers_hollowed = outcome.idle_trackers_hollowed,
                trackers_spilled = outcome.trackers_spilled,
                stale_pending_dropped = outcome.stale_pending_dropped,
                stale_files_removed = outcome.stale_files_removed,
                approx_mb_released = outcome.approx_bytes_released / (1024 * 1024),
                sweep_ms = started.elapsed().as_millis() as u64,
                "freed replay-store memory no session can still use"
            );
        }
    });
}

/// Bumped after a sweep frees memory; each runtime worker purges its own heap
/// the next time it parks and sees a value it has not acted on.
///
/// mimalloc keeps a heap per thread, and a block freed on another thread goes
/// back to the heap of the thread that allocated it. The trees the sweep frees
/// were built by whichever workers served those turns, so a purge on the sweep
/// thread alone misses their pages. Measured on 300 sessions: 823 MB fell to
/// 620 MB with the sweep-thread purge, and to 586 MB once workers purged too.
static PURGE_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

thread_local! {
    static PURGED_AT: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// `on_thread_park` hook: one atomic load per park, a purge once per sweep.
fn collect_if_purge_requested() {
    let epoch = PURGE_EPOCH.load(std::sync::atomic::Ordering::Relaxed);
    if PURGED_AT.with(|seen| seen.replace(epoch)) != epoch {
        purge_allocator();
    }
}

/// Ask every worker to purge, and wake idle ones so they park again and do.
/// A busy proxy needs no nudge, since its workers park all the time; an idle
/// one would otherwise keep the pages until traffic returns.
async fn request_purge_on_workers() {
    PURGE_EPOCH.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let workers = tokio::runtime::Handle::current().metrics().num_workers();
    let nudges: Vec<_> = (0..workers * 2)
        .map(|_| tokio::spawn(tokio::task::yield_now()))
        .collect();
    for nudge in nudges {
        let _ = nudge.await;
    }
}

/// Ask mimalloc to return every free page to the OS now, rather than after
/// its purge delay, so the sweep shows up in RSS at once.
#[allow(unsafe_code)]
fn purge_allocator() {
    // SAFETY: `mi_collect` takes no pointers and only touches mimalloc's own
    // state; it is safe to call from any thread at any time.
    unsafe { libmimalloc_sys::mi_collect(true) };
}

fn spawn_resource_heartbeat() {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(60));
        // The first tick fires at once; skip it so the reading is not taken
        // before the server has finished coming up.
        tick.tick().await;
        loop {
            tick.tick().await;
            let Ok(status) = std::fs::read_to_string("/proc/self/status") else {
                return;
            };
            let field = |name: &str| -> u64 {
                status
                    .lines()
                    .find(|l| l.starts_with(name))
                    .and_then(|l| l.split_whitespace().nth(1))
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0)
            };
            let open_fds = std::fs::read_dir("/proc/self/fd")
                .map(|d| d.count() as u64)
                .unwrap_or(0);
            tracing::info!(
                event = "resource_heartbeat",
                rss_mb = field("VmRSS:") / 1024,
                peak_rss_mb = field("VmHWM:") / 1024,
                threads = field("Threads:"),
                open_fds,
            );
        }
    });
}
