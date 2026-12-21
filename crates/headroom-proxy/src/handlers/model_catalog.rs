//! The routed models a client can pick, what each needs before it answers,
//! whether this machine has it, and the per-model metadata the statusline
//! renders.
//!
//! Three readers. `GET /models-status` serves the list to the `/models`
//! command. The typo guard on `/v1/messages` serves it to a client that
//! asked for a name one or two edits from a routed alias
//! (`calude-muse-spark-1.3`): forwarded, Anthropic answers 404, and Claude
//! Code shows that as "model not found" with no hint of the names that do
//! exist. The guard answers 400 instead, whose message Claude Code prints
//! as written, in `/model` and on a turn alike. `GET /model-context` uses
//! [`meta_for`] to label the statusline's context segment, and `GET
//! /v1/models` uses [`route_meta`] to carry the limits to clients that
//! configure them (`headroom wrap opencode`).
//!
//! [`MODEL_META`] is the one home for per-model quality-of-life metadata.
//! Adding a model means adding an entry there, not editing the statusline
//! scripts: they are generic and read everything over HTTP.

use crate::config::{Config, ProviderRoute};
use crate::proxy::AppState;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use std::time::Duration;

/// Edits (insert, delete, swap of neighbours) a name may be from an alias
/// and still read as a typo of it. `calude` for `claude` is one swap; two
/// leaves room for a second slip without reaching a different alias, as
/// the closest pair in the shipped table (`-sol`/`-luna`) is further apart.
const MAX_TYPO_EDITS: usize = 2;

/// `agent status` answers in about 2 s; past this it is treated as unknown.
const CURSOR_STATUS_TIMEOUT: Duration = Duration::from_secs(10);

/// What a route needs from the user before it can answer.
enum Access {
    /// Anonymous upstream: nothing to sign up for.
    Free,
    /// OpenCode's free tier: no account, but it serves only requests
    /// carrying a real OpenCode session, which takes the OpenCode CLI.
    OpenCodeFree,
    /// A bearer token in the named environment variable of the proxy.
    ApiKey(String),
    /// The ChatGPT login in `--codex-auth-file`.
    ChatGpt(String),
    /// The `cursor-agent` CLI's own login.
    Cursor(String),
    /// Whatever credential the client sends; the proxy cannot see ahead.
    Client,
}

/// Same filter as gateway discovery: Claude Code lists only these.
fn discoverable(route: &ProviderRoute) -> bool {
    !route.prefix_match
        && (route.model_prefix.starts_with("claude") || route.model_prefix.starts_with("anthropic"))
}

/// Per-model metadata beyond "does it answer", for every surface that has to
/// render a routed model: the statusline context segment and the limits
/// `/models-status` and `/v1/models` report.
///
/// Keyed by a substring of the *upstream* model id. The request log and the
/// routes record the upstream name (`subq-savant-1.4-free`), never the
/// `claude-*` alias (`claude-subq-savant-1.4-free`), so matching there keeps
/// one entry valid for every alias and variant of the same model.
#[derive(Clone, Copy, Debug)]
pub struct ModelMeta {
    /// Short name for the statusline segment (`savant ctx:223.8k/4194.3k`).
    pub label: &'static str,
    /// Context window in tokens, as the provider documents it.
    pub context_window: u32,
    /// Maximum output tokens, for clients that configure a limit. `None`
    /// when the provider documents no figure: a guessed cap would be worse
    /// than the client's own default.
    pub max_output: Option<u32>,
}

/// Upstream model id substring → metadata. First match wins, so keep the
/// patterns distinctive and put a more specific one before its family.
///
/// Numbers come from the provider's docs or from models.dev (the catalog
/// OpenCode uses); never guess one. A model with no entry still gets a
/// context segment with the used-token count, just no window or label.
const MODEL_META: &[(&str, ModelMeta)] = &[
    // Meta's model docs: every muse-spark variant shares 1M in / 128k out.
    (
        "muse-spark",
        ModelMeta {
            label: "spark",
            context_window: 1_048_576,
            max_output: Some(131_072),
        },
    ),
    // models.dev, opencode-go entry: 4M in/out, list cost $0.
    (
        "subq-savant",
        ModelMeta {
            label: "savant",
            context_window: 4_194_304,
            max_output: Some(4_194_304),
        },
    ),
    // OpenCode Go: 1M in / 384k out.
    (
        "deepseek-v4.1",
        ModelMeta {
            label: "deepseek",
            context_window: 1_000_000,
            max_output: Some(384_000),
        },
    ),
    // OpenCode free tier: 200k in / 32k out.
    (
        "glm-5.3",
        ModelMeta {
            label: "glm",
            context_window: 200_000,
            max_output: Some(32_000),
        },
    ),
    // Fireworks AI serverless. Context window from `GET /inference/v1/models`
    // (context_length); output limit from the vendored LiteLLM catalog
    // (fireworks_ai/* entries).
    (
        "glm-5p3",
        ModelMeta {
            label: "fw-glm",
            context_window: 1_048_576,
            max_output: Some(128_000),
        },
    ),
    (
        "deepseek-v4p1",
        ModelMeta {
            label: "fw-deepseek",
            context_window: 1_048_576,
            max_output: Some(393_216),
        },
    ),
    // Cursor caps Grok 4.6 at 256k (xAI's own API serves 500k); Cursor
    // documents no output limit, so none is claimed.
    (
        "cursor-grok-4.6",
        ModelMeta {
            label: "grok",
            context_window: 262_144,
            max_output: None,
        },
    ),
    // Union Alpha on Zen: 262,144 in / 131,072 out.
    (
        "union-alpha",
        ModelMeta {
            label: "union",
            context_window: 262_144,
            max_output: Some(131_072),
        },
    ),
    // models.dev's OpenAI entries for the GPT-5.6 and GPT-6 lines. The 6.3
    // entry comes first: "gpt-6" would otherwise swallow it.
    (
        "gpt-6.3",
        ModelMeta {
            label: "codex",
            context_window: 1_050_000,
            max_output: Some(128_000),
        },
    ),
    (
        "gpt-5.6",
        ModelMeta {
            label: "codex",
            context_window: 1_050_000,
            max_output: Some(128_000),
        },
    ),
    (
        "gpt-6",
        ModelMeta {
            label: "codex",
            context_window: 1_050_000,
            max_output: Some(128_000),
        },
    ),
];

/// Whether a logged upstream model id satisfies a route target: exact for a
/// plain id, prefix for a `{effort}`-style template.
pub(crate) fn target_matches(entry_model: &str, target: &str) -> bool {
    match target.split_once('{') {
        Some((prefix, _)) => entry_model.starts_with(prefix),
        None => entry_model == target,
    }
}

/// Metadata for `model` (an upstream id, or anything containing one).
pub fn meta_for(model: &str) -> Option<&'static ModelMeta> {
    let model = model.to_ascii_lowercase();
    MODEL_META
        .iter()
        .find(|(pattern, _)| model.contains(pattern))
        .map(|(_, meta)| meta)
}

/// Metadata for the upstream behind `route`, resolved the same way the
/// request will be: cursor model, then target, then the alias itself.
pub fn route_meta(route: &ProviderRoute) -> Option<&'static ModelMeta> {
    let upstream = route
        .cursor_agent
        .as_deref()
        .or(route.target_model.as_deref())
        .unwrap_or(route.model_prefix.as_str());
    meta_for(upstream)
}

fn access(config: &Config, route: &ProviderRoute) -> Access {
    if route.cursor_agent.is_some() {
        return Access::Cursor(config.cursor_agent_binary.clone());
    }
    match route.auth_env.as_deref() {
        Some("none")
            if route.upstream.as_ref().is_some_and(|u| {
                crate::routed::quirks::classify_upstream(u, false)
                    == crate::routed::quirks::UpstreamKind::OpenCodeZen
            }) =>
        {
            Access::OpenCodeFree
        }
        Some("none") => Access::Free,
        Some(var) => Access::ApiKey(var.to_string()),
        // Mirrors `resolve_upstream_auth`: only a translated route takes the
        // Codex login; an Anthropic-shaped one passes the client's key on.
        None if route.translate => match &config.codex_auth_file {
            Some(file) => Access::ChatGpt(file.clone()),
            None => Access::Client,
        },
        None => Access::Client,
    }
}

/// `Some(true)` connected, `Some(false)` not, `None` when it cannot tell.
///
/// `cursor` keeps the first `agent status` answer: every Cursor route shares
/// the one binary, and each call costs about 1.5 s.
async fn connected(access: &Access, cursor: &mut Option<Option<bool>>) -> Option<bool> {
    match access {
        Access::Free => Some(true),
        Access::OpenCodeFree => Some(crate::routed::quirks::zen_session_source_available()),
        Access::ApiKey(var) => Some(std::env::var(var).is_ok_and(|v| !v.trim().is_empty())),
        Access::ChatGpt(file) => Some(crate::codex::read_codex_access_token(file).is_some()),
        Access::Cursor(binary) => match *cursor {
            Some(known) => known,
            None => *cursor.insert(cursor_logged_in(binary).await),
        },
        Access::Client => None,
    }
}

/// Asks the CLI, not its files: where it keeps the login differs by OS.
async fn cursor_logged_in(binary: &str) -> Option<bool> {
    let run = tokio::process::Command::new(binary)
        .arg("status")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(CURSOR_STATUS_TIMEOUT, run).await {
        Ok(Ok(out)) => {
            let text = String::from_utf8_lossy(&out.stdout).to_lowercase();
            Some(
                out.status.success()
                    && text.contains("logged in")
                    && !text.contains("not logged in"),
            )
        }
        // Not installed (or not on the proxy's PATH): no login to use.
        Ok(Err(_)) => Some(false),
        Err(_) => None,
    }
}

fn needs(access: &Access) -> String {
    match access {
        Access::Free => "free, no login".to_string(),
        Access::OpenCodeFree => "free, no login; needs the OpenCode CLI".to_string(),
        Access::ApiKey(var) => format!("API key in {var}"),
        Access::ChatGpt(_) => "ChatGPT subscription (Codex login)".to_string(),
        Access::Cursor(_) => "Cursor subscription".to_string(),
        Access::Client => "your Claude Code credentials".to_string(),
    }
}

/// What to do when the route is not connected.
fn fix(access: &Access) -> Option<String> {
    match access {
        Access::ApiKey(var) => Some(format!("export {var} and restart-headroom.sh")),
        Access::ChatGpt(file) => Some(format!("run `codex login` (proxy reads {file})")),
        Access::Cursor(binary) => Some(format!("run `{binary} login`")),
        Access::OpenCodeFree => Some(
            "install the OpenCode CLI (rerun install.sh, or https://opencode.ai/install)"
                .to_string(),
        ),
        Access::Free | Access::Client => None,
    }
}

/// One row per model a client can pick, in flag-file order.
async fn catalog(config: &Config) -> Vec<Value> {
    let mut rows = Vec::new();
    let mut cursor = None;
    for route in config.model_routes.iter().filter(|r| discoverable(r)) {
        let access = access(config, route);
        let connected = connected(&access, &mut cursor).await;
        let real = route
            .cursor_agent
            .as_ref()
            .or(route.target_model.as_ref())
            .unwrap_or(&route.model_prefix);
        let mut row = json!({
            "model": route.model_prefix,
            "upstream_model": real,
            "needs": needs(&access),
            "free": matches!(access, Access::Free | Access::OpenCodeFree),
            "connected": connected,
            "fix": if connected == Some(false) { fix(&access) } else { None },
        });
        if let Some(meta) = route_meta(route) {
            row["label"] = json!(meta.label);
            row["context_window"] = json!(meta.context_window);
            if let Some(max_output) = meta.max_output {
                row["max_output_tokens"] = json!(max_output);
            }
        }
        rows.push(row);
    }
    rows
}

/// Attach the newest request-log turn for each row's upstream, so
/// `/models-status` can say what actually happened the last time a model was
/// used instead of only whether its credentials exist.
fn annotate_last_turn(rows: &mut [Value], logger: &crate::request_logger::RequestLogger) {
    for row in rows {
        let Some(upstream) = row["upstream_model"].as_str() else {
            continue;
        };
        let Some(entry) = logger.latest_matching(|e| target_matches(&e.model, upstream)) else {
            continue;
        };
        row["last_turn"] = json!({
            "observed_at": entry.timestamp,
            "error": entry.error,
        });
    }
}

/// GET `/models-status`: the catalog as JSON, for the `/models` command.
///
/// `connected` means the credentials a route needs are in place, not that the
/// upstream answers; `last_turn` carries what the newest observed turn did
/// (an error string when it failed), so a connected-but-refused model reads as
/// one.
pub async fn handle_models_status(State(state): State<AppState>) -> impl IntoResponse {
    let mut rows = catalog(&state.config).await;
    annotate_last_turn(&mut rows, &state.request_logger);
    axum::Json(json!({ "models": rows }))
}

/// The routed alias `model` is a typo of, when it is one.
fn near_miss<'a>(config: &'a Config, model: &str) -> Option<&'a str> {
    if model.is_empty() || config.model_routes.iter().any(|r| r.matches(model)) {
        return None;
    }
    if config.local_model.as_deref() == Some(model) {
        return None;
    }
    let wanted = model.to_lowercase();
    config
        .model_routes
        .iter()
        .filter(|r| discoverable(r))
        .map(|r| {
            let d = strsim::osa_distance(&wanted, &r.model_prefix.to_lowercase());
            (d, r.model_prefix.as_str())
        })
        .filter(|(d, _)| *d <= MAX_TYPO_EDITS)
        .min_by_key(|(d, _)| *d)
        .map(|(_, alias)| alias)
}

fn status_line(row: &Value, width: usize) -> String {
    let model = row["model"].as_str().unwrap_or_default();
    let needs = row["needs"].as_str().unwrap_or_default();
    let state = match row["connected"].as_bool() {
        Some(true) if row["free"].as_bool() == Some(true) => String::new(),
        Some(true) => ": connected".to_string(),
        Some(false) => match row["fix"].as_str() {
            Some(fix) => format!(": not connected, {fix}"),
            None => ": not connected".to_string(),
        },
        None => String::new(),
    };
    format!("  {model:<width$}  {needs}{state}")
}

/// Answer a mistyped routed alias with the names that exist, instead of
/// sending it on to a 404. `None` lets the turn proceed.
pub(crate) async fn reject_near_miss(config: &Config, model: &str) -> Option<Response> {
    let meant = near_miss(config, model)?;
    let mut lines = vec![
        format!("Unknown model '{model}'. Did you mean '{meant}'?"),
        "Models this proxy routes:".to_string(),
    ];
    let rows = catalog(config).await;
    let width = rows
        .iter()
        .filter_map(|r| r["model"].as_str())
        .map(str::len)
        .max()
        .unwrap_or(0);
    lines.extend(rows.iter().map(|r| status_line(r, width)));
    lines.push(
        "Pick one with /model <name>; /models lists them. Anthropic models pass through as before"
            .to_string(),
    );
    tracing::info!(
        event = "model_typo_rejected",
        model = %model,
        meant = %meant,
        "rejected a mistyped routed model name"
    );
    let body = json!({
        "type": "error",
        "error": {"type": "invalid_request_error", "message": lines.join("\n")},
    });
    Some((StatusCode::BAD_REQUEST, axum::Json(body)).into_response())
}
