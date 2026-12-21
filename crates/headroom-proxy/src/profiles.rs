//! Claude Code account profiles: one config dir per login, one shared setup.
//!
//! Claude Code keeps a login per config dir (`CLAUDE_CONFIG_DIR`, default
//! `~/.claude`). Running several accounts means several dirs, and before this
//! module each one carried its own copy of settings, hooks, skills and chat
//! history, which drifted apart and could not be set up again elsewhere. The
//! profile file (`$XDG_CONFIG_HOME/headroom/profiles.toml`, `~/.config` by
//! default, `HEADROOM_PROFILES` overrides; see
//! `contrib/claude/profiles.example.toml`) names the dirs once:
//!
//! - `hub` is the profile whose dir holds the real setup; every other profile
//!   links the `shared` entries to it (`headroom profile setup`).
//! - `[map]` binds a folder to a profile, so the auto launcher (`cclaude`)
//!   picks the account by where it starts.
//! - `[pool]` lets the auto launcher pick, outside mapped folders, the member
//!   account with the most quota left. The pick is sticky until that account
//!   crosses `threshold`, and it happens only at launch, so a running session
//!   never changes account (and never loses its cached prompt).
//! - `[switch] global` gates `headroom profile switch`, which exchanges two
//!   profiles' logins under running sessions. Off by default.
//!
//! Usage comes from Claude's usage endpoint and Antigravity's available-models
//! endpoint with their stored access tokens. Both are read-only: tokens are
//! never refreshed here. Readings are cached for five minutes in
//! `$XDG_STATE_HOME/headroom/profiles-usage.json` to stay inside the endpoints'
//! rate limits.
//!
//! Folder mapping, the pool, the shared-link layout and the credential-lock
//! protocol follow claude-swap (MIT, <https://github.com/realiti4/claude-swap>).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The pool name a `[map]` entry can use in place of a profile.
pub const POOL: &str = "pool";
/// How long a usage reading stays fresh.
pub const USAGE_TTL_SECS: i64 = 300;
/// How long to leave an account alone after a 429 with no `Retry-After`.
const USAGE_BACKOFF_SECS: i64 = 600;
/// How long to leave an account alone after any other failed read (network,
/// DNS, 5xx): the next launch should not pay the timeout again immediately.
const USAGE_ERROR_BACKOFF_SECS: i64 = 60;
/// One usage read's own timeout.
const USAGE_TIMEOUT: Duration = Duration::from_secs(3);
/// Wall-clock budget for one refresh pass. A blackholed network hits the
/// per-request timeout for every profile in turn, and the launcher waits for
/// this command; profiles not reached keep their last reading for next time.
const REFRESH_BUDGET: Duration = Duration::from_secs(4);
/// Do not start a read with less time than this left in the budget.
const MIN_READ_SLICE: Duration = Duration::from_millis(500);
const USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
const AGY_MODELS_URL: &str =
    "https://daily-cloudcode-pa.googleapis.com/v1internal:fetchAvailableModels";
/// A token this close to expiry is treated as expired. Its owner will refresh
/// it on its next call, and the old one may already be gone.
const TOKEN_MARGIN_SECS: i64 = 60;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawProfiles {
    hub: String,
    #[serde(default)]
    shared: Vec<String>,
    auto_launcher: Option<String>,
    profiles: BTreeMap<String, Profile>,
    #[serde(default)]
    map: BTreeMap<String, String>,
    #[serde(default)]
    pool: Pool,
    #[serde(default)]
    switch: Switch,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub dir: String,
    pub launcher: String,
    #[serde(default)]
    pub flags: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pool {
    #[serde(default)]
    pub members: Vec<String>,
    /// Percent of any window at which the pool moves off an account.
    #[serde(default = "default_threshold")]
    pub threshold: f64,
}

impl Default for Pool {
    fn default() -> Self {
        Self {
            members: Vec::new(),
            threshold: default_threshold(),
        }
    }
}

fn default_threshold() -> f64 {
    90.0
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Switch {
    #[serde(default)]
    pub global: bool,
}

/// A loaded, checked profile file.
#[derive(Debug, Clone)]
pub struct Profiles {
    pub path: PathBuf,
    pub hub: String,
    pub shared: Vec<String>,
    pub auto_launcher: Option<String>,
    pub profiles: BTreeMap<String, Profile>,
    pub map: BTreeMap<String, String>,
    pub pool: Pool,
    pub switch: Switch,
}

pub fn home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/".to_string()))
}

/// `~` and `~/…` to absolute paths; anything else as written.
pub fn expand(path: &str) -> PathBuf {
    if path == "~" {
        return home();
    }
    match path.strip_prefix("~/") {
        Some(rest) => home().join(rest),
        None => PathBuf::from(path),
    }
}

/// `$HEADROOM_PROFILES`, else `$XDG_CONFIG_HOME/headroom/profiles.toml`.
pub fn config_path() -> PathBuf {
    if let Ok(path) = std::env::var("HEADROOM_PROFILES")
        && !path.is_empty()
    {
        return expand(&path);
    }
    let base = std::env::var("XDG_CONFIG_HOME")
        .ok()
        .filter(|s| s.starts_with('/'))
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".config"));
    base.join("headroom").join("profiles.toml")
}

fn state_dir() -> PathBuf {
    let base = std::env::var("XDG_STATE_HOME")
        .ok()
        .filter(|s| s.starts_with('/'))
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".local").join("state"));
    base.join("headroom")
}

pub fn now_unix() -> i64 {
    chrono::Utc::now().timestamp()
}

impl Profiles {
    /// `Ok(None)` when there is no profile file: callers keep their built-in
    /// behaviour, so a machine without one works as before.
    pub fn load(path: &Path) -> Result<Option<Self>, String> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        let raw: RawProfiles =
            toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        let profiles = Self {
            path: path.to_path_buf(),
            hub: raw.hub,
            shared: raw.shared,
            auto_launcher: raw.auto_launcher,
            profiles: raw.profiles,
            map: raw.map,
            pool: raw.pool,
            switch: raw.switch,
        };
        profiles.check()?;
        Ok(Some(profiles))
    }

    fn check(&self) -> Result<(), String> {
        let where_ = self.path.display();
        if !self.profiles.contains_key(&self.hub) {
            return Err(format!("{where_}: hub `{}` is not a profile", self.hub));
        }
        let mut launchers = BTreeSet::new();
        let mut dirs = BTreeSet::new();
        for (name, profile) in &self.profiles {
            if name == POOL {
                return Err(format!(
                    "{where_}: `{POOL}` is reserved, rename that profile"
                ));
            }
            // Two profiles on one dir means two logins refreshed from it
            // (one gets signed out) and a `switch` that locks the same
            // credentials dir twice and waits out the 9s deadline.
            if !dirs.insert(expand(&profile.dir)) {
                return Err(format!(
                    "{where_}: profile `{name}` shares its dir with another profile"
                ));
            }
            if !launchers.insert(profile.launcher.as_str()) {
                return Err(format!(
                    "{where_}: launcher `{}` is used twice",
                    profile.launcher
                ));
            }
        }
        if let Some(auto) = &self.auto_launcher
            && !launchers.contains(auto.as_str())
        {
            return Err(format!(
                "{where_}: auto_launcher `{auto}` belongs to no profile"
            ));
        }
        for member in &self.pool.members {
            if !self.profiles.contains_key(member) {
                return Err(format!("{where_}: pool member `{member}` is not a profile"));
            }
        }
        for (dir, target) in &self.map {
            if target != POOL && !self.profiles.contains_key(target) {
                return Err(format!(
                    "{where_}: [map] {dir} names unknown profile `{target}`"
                ));
            }
        }
        for entry in &self.shared {
            if entry.is_empty() || entry.contains('/') || entry == "." || entry == ".." {
                return Err(format!(
                    "{where_}: shared entry `{entry}` must be a plain name"
                ));
            }
            // A login shared between two dirs gets refreshed by both, and the
            // refresh token rotates: one of them is signed out.
            if entry == ".credentials.json" || entry == ".claude.json" {
                return Err(format!(
                    "{where_}: `{entry}` holds a login and is never shared"
                ));
            }
        }
        if !(1.0..=100.0).contains(&self.pool.threshold) {
            return Err(format!("{where_}: pool threshold must be 1..=100"));
        }
        Ok(())
    }

    pub fn dir(&self, name: &str) -> PathBuf {
        expand(&self.profiles[name].dir)
    }

    /// The value `CLAUDE_CONFIG_DIR` should get: none for `~/.claude`, since
    /// setting it there would move `.claude.json` from `~/.claude.json` into
    /// the dir and lose the login and MCP config that live in it.
    pub fn config_dir_env(&self, name: &str) -> Option<PathBuf> {
        let dir = self.dir(name);
        (dir != home().join(".claude")).then_some(dir)
    }

    /// Where Claude Code keeps this profile's `.claude.json`.
    pub fn claude_json(&self, name: &str) -> PathBuf {
        match self.config_dir_env(name) {
            Some(dir) => dir.join(".claude.json"),
            None => home().join(".claude.json"),
        }
    }

    pub fn by_launcher(&self, launcher: &str) -> Option<&str> {
        self.profiles
            .iter()
            .find(|(_, p)| p.launcher == launcher)
            .map(|(name, _)| name.as_str())
    }

    /// The `[map]` entry covering `cwd`: the nearest mapped ancestor, matched
    /// on the path as given and as resolved through symlinks.
    pub fn mapping_for(&self, cwd: &Path) -> Option<(&str, PathBuf)> {
        let resolved = std::fs::canonicalize(cwd).ok();
        let mut best: Option<(&str, PathBuf)> = None;
        for (dir, target) in &self.map {
            let mapped = expand(dir);
            let mapped_real = std::fs::canonicalize(&mapped).unwrap_or_else(|_| mapped.clone());
            let covers = [Some(cwd), resolved.as_deref()]
                .into_iter()
                .flatten()
                .any(|p| p.starts_with(&mapped) || p.starts_with(&mapped_real));
            let depth = mapped.components().count();
            if covers
                && best
                    .as_ref()
                    .is_none_or(|(_, b)| b.components().count() < depth)
            {
                best = Some((target.as_str(), mapped));
            }
        }
        best
    }
}

// ── usage ────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Limit {
    /// `5h`, `7d`, or `7d <model>` for a per-model weekly window.
    pub name: String,
    pub percent: f64,
    pub resets_at: Option<i64>,
    /// A per-model window: shown, but not part of the pool's decision,
    /// since it binds only sessions on that model.
    #[serde(default)]
    pub scoped: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Usage {
    pub observed_at: i64,
    #[serde(default)]
    pub limits: Vec<Limit>,
    /// Why the latest read failed, when it did. The limits are then the last
    /// good reading.
    #[serde(default)]
    pub error: Option<String>,
    /// No read before this time (a 429 asked for a pause).
    #[serde(default)]
    pub retry_after: Option<i64>,
}

impl Usage {
    /// The fullest account-wide window, counting one that has reset since
    /// the reading as empty. `None` with no reading.
    pub fn load(&self, now: i64) -> Option<f64> {
        if self.observed_at == 0 {
            return None;
        }
        self.limits
            .iter()
            .filter(|l| !l.scoped)
            .map(|l| match l.resets_at {
                Some(reset) if reset <= now => 0.0,
                _ => l.percent,
            })
            .reduce(f64::max)
    }

    /// The reset of the window that binds: the latest reset among windows at
    /// or above `threshold`.
    pub fn free_at(&self, threshold: f64, now: i64) -> Option<i64> {
        self.limits
            .iter()
            .filter(|l| !l.scoped && l.percent >= threshold)
            .filter_map(|l| l.resets_at.filter(|r| *r > now))
            .max()
    }
}

fn parse_time(value: Option<&Value>) -> Option<i64> {
    let text = value?.as_str()?;
    chrono::DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|t| t.timestamp())
}

/// The windows in a `/api/oauth/usage` answer. Reads the `limits` list,
/// falling back to the older `five_hour` / `seven_day` objects.
pub fn parse_usage(body: &Value) -> Vec<Limit> {
    let mut limits = Vec::new();
    if let Some(list) = body.get("limits").and_then(Value::as_array) {
        for entry in list {
            let percent = entry
                .get("percent_precise")
                .or_else(|| entry.get("percent"))
                .and_then(Value::as_f64);
            let Some(percent) = percent else { continue };
            let kind = entry.get("kind").and_then(Value::as_str).unwrap_or("");
            let model = entry
                .pointer("/scope/model/display_name")
                .and_then(Value::as_str);
            let (name, scoped) = match (kind, model) {
                ("session", _) => ("5h".to_string(), false),
                (_, Some(model)) => (format!("7d {model}"), true),
                ("weekly_all", None) => ("7d".to_string(), false),
                (other, None) => (other.to_string(), false),
            };
            limits.push(Limit {
                name,
                percent,
                resets_at: parse_time(entry.get("resets_at")),
                scoped,
            });
        }
    }
    if limits.is_empty() {
        for (key, name) in [("five_hour", "5h"), ("seven_day", "7d")] {
            if let Some(window) = body.get(key)
                && let Some(percent) = window.get("utilization").and_then(Value::as_f64)
            {
                limits.push(Limit {
                    name: name.to_string(),
                    percent,
                    resets_at: parse_time(window.get("resets_at")),
                    scoped: false,
                });
            }
        }
    }
    limits
}

/// The Claude and Gemini pools in an Antigravity available-models answer.
pub fn parse_antigravity_usage(body: &Value) -> Vec<Limit> {
    let mut pools: BTreeMap<&str, (f64, Option<i64>)> = BTreeMap::new();
    let Some(models) = body.get("models").and_then(Value::as_object) else {
        return Vec::new();
    };
    for (id, model) in models {
        let pool = if id.starts_with("claude-") {
            "claude"
        } else if id.starts_with("gemini-") {
            "gemini"
        } else {
            continue;
        };
        let quota = model.get("quotaInfo").unwrap_or(&Value::Null);
        let remaining = quota
            .get("remainingFraction")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let percent = ((1.0 - remaining) * 100.0).clamp(0.0, 100.0);
        let reset = parse_time(quota.get("resetTime"));
        match pools.get_mut(pool) {
            None => {
                pools.insert(pool, (percent, reset));
            }
            Some((highest, latest_reset)) if percent > *highest => {
                *highest = percent;
                *latest_reset = reset;
            }
            Some((highest, latest_reset)) if percent == *highest => {
                *latest_reset = (*latest_reset).max(reset);
            }
            Some(_) => {}
        }
    }
    ["claude", "gemini"]
        .into_iter()
        .filter_map(|pool| {
            pools.remove(pool).map(|(percent, resets_at)| Limit {
                name: format!("agy {pool}"),
                percent,
                resets_at,
                scoped: false,
            })
        })
        .collect()
}

/// The cached readings, plus the pool's current pick.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UsageCache {
    #[serde(default)]
    pub profiles: BTreeMap<String, Usage>,
    #[serde(default)]
    pub antigravity: Option<Usage>,
    #[serde(default)]
    pub pool_current: Option<String>,
}

impl UsageCache {
    pub fn path() -> PathBuf {
        state_dir().join("profiles-usage.json")
    }

    pub fn load() -> Self {
        std::fs::read_to_string(Self::path())
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) -> Result<(), String> {
        let path = Self::path();
        write_private(
            &path,
            &(serde_json::to_string_pretty(self).map_err(|e| e.to_string())? + "\n"),
        )
    }
}

/// The profile's stored access token, if it is not about to expire.
pub fn stored_token(dir: &Path, now: i64) -> Option<String> {
    let text = std::fs::read_to_string(dir.join(".credentials.json")).ok()?;
    let creds: Value = serde_json::from_str(&text).ok()?;
    let oauth = creds.get("claudeAiOauth")?;
    let expires_ms = oauth.get("expiresAt").and_then(Value::as_i64).unwrap_or(0);
    if expires_ms / 1000 <= now + TOKEN_MARGIN_SECS {
        return None;
    }
    oauth
        .get("accessToken")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
        .map(str::to_string)
}

fn antigravity_token(now: i64) -> Result<Option<String>, String> {
    let path = std::env::var("HEADROOM_AGY_TOKEN_FILE")
        .ok()
        .filter(|path| !path.is_empty())
        .map(|path| expand(&path))
        .unwrap_or_else(|| {
            home()
                .join(".gemini")
                .join("antigravity-cli")
                .join("antigravity-oauth-token")
        });
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("could not read token: {error}")),
    };
    let token: Value =
        serde_json::from_str(&text).map_err(|_| "unreadable token file".to_string())?;
    let expiry = token
        .pointer("/token/expiry")
        .and_then(Value::as_str)
        .and_then(|expiry| chrono::DateTime::parse_from_rfc3339(expiry).ok())
        .map(|expiry| expiry.timestamp())
        .unwrap_or(0);
    if expiry <= now + TOKEN_MARGIN_SECS {
        return Err("no live token: run agy to refresh it".into());
    }
    token
        .pointer("/token/access_token")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
        .map(str::to_string)
        .map(Some)
        .ok_or_else(|| "unreadable token file".to_string())
}

enum Fetched {
    Ok(Vec<Limit>),
    Failed {
        error: String,
        retry_after: Option<i64>,
    },
}

fn fetch_usage(token: &str, now: i64, timeout: Duration) -> Fetched {
    let url = std::env::var("HEADROOM_PROFILE_USAGE_URL").unwrap_or_else(|_| USAGE_URL.into());
    let client = match crate::ssl_context::blocking_client_builder()
        .timeout(timeout)
        .build()
    {
        Ok(client) => client,
        Err(e) => {
            return Fetched::Failed {
                error: e.to_string(),
                retry_after: None,
            };
        }
    };
    let response = client
        .get(url)
        .bearer_auth(token)
        .header("anthropic-beta", "oauth-2025-04-20")
        .header("user-agent", "headroom-profiles")
        .send();
    let response = match response {
        Ok(r) => r,
        Err(e) => {
            return Fetched::Failed {
                error: format!("request failed: {e}"),
                retry_after: None,
            };
        }
    };
    let status = response.status();
    if status.as_u16() == 429 {
        let wait = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<i64>().ok())
            .unwrap_or(USAGE_BACKOFF_SECS);
        return Fetched::Failed {
            error: "http-429".into(),
            retry_after: Some(now + wait.clamp(30, 3600)),
        };
    }
    if !status.is_success() {
        return Fetched::Failed {
            error: format!("http-{}", status.as_u16()),
            retry_after: None,
        };
    }
    match response.json::<Value>() {
        Ok(body) => Fetched::Ok(parse_usage(&body)),
        Err(e) => Fetched::Failed {
            error: format!("unreadable answer: {e}"),
            retry_after: None,
        },
    }
}

fn fetch_antigravity_usage(token: &str, now: i64, timeout: Duration) -> Fetched {
    let url = std::env::var("HEADROOM_AGY_MODELS_URL").unwrap_or_else(|_| AGY_MODELS_URL.into());
    let client = match crate::ssl_context::blocking_client_builder()
        .timeout(timeout)
        .build()
    {
        Ok(client) => client,
        Err(error) => {
            return Fetched::Failed {
                error: error.to_string(),
                retry_after: None,
            };
        }
    };
    let response = client
        .post(url)
        .bearer_auth(token)
        .header("content-type", "application/json")
        .header("user-agent", "antigravity")
        .json(&serde_json::json!({}))
        .send();
    let response = match response {
        Ok(response) => response,
        Err(error) => {
            return Fetched::Failed {
                error: format!("request failed: {error}"),
                retry_after: None,
            };
        }
    };
    let status = response.status();
    if status.as_u16() == 429 {
        let wait = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<i64>().ok())
            .unwrap_or(USAGE_BACKOFF_SECS);
        return Fetched::Failed {
            error: "http-429".into(),
            retry_after: Some(now + wait.clamp(30, 3600)),
        };
    }
    if !status.is_success() {
        return Fetched::Failed {
            error: format!("http-{}", status.as_u16()),
            retry_after: None,
        };
    }
    match response.json::<Value>() {
        Ok(body) => Fetched::Ok(parse_antigravity_usage(&body)),
        Err(error) => Fetched::Failed {
            error: format!("unreadable answer: {error}"),
            retry_after: None,
        },
    }
}

/// Whether one cached reading still answers for this pass: fresh, or backing
/// off after a failed read. `force` (an explicit `--refresh`) reads anyway:
/// the user asked now, and the backoff may be why they asked.
fn reading_answers(entry: &Usage, ttl: i64, now: i64, force: bool) -> bool {
    if force {
        return false;
    }
    if entry.retry_after.is_some_and(|until| until > now) {
        return true;
    }
    entry.observed_at > 0 && now - entry.observed_at < ttl && entry.error.is_none()
}

/// Timeout for one read, or `None` when the pass's budget is spent.
fn read_slice(deadline: std::time::Instant) -> Option<Duration> {
    let left = deadline.saturating_duration_since(std::time::Instant::now());
    (left >= MIN_READ_SLICE).then(|| left.min(USAGE_TIMEOUT))
}

/// Read every profile and Antigravity pool whose reading is stale, failed, or
/// past its backoff, within one pass budget. Returns whether anything
/// changed. A source with no usable token keeps its last reading and says
/// why.
pub fn refresh_usage(
    profiles: &Profiles,
    cache: &mut UsageCache,
    ttl: i64,
    now: i64,
    force: bool,
) -> bool {
    let deadline = std::time::Instant::now() + REFRESH_BUDGET;
    let mut changed = false;
    for name in profiles.profiles.keys() {
        let entry = cache.profiles.entry(name.clone()).or_default();
        if reading_answers(entry, ttl, now, force) {
            continue;
        }
        let Some(slice) = read_slice(deadline) else {
            break;
        };
        changed = true;
        let Some(token) = stored_token(&profiles.dir(name), now) else {
            entry.error = Some("no live token: start a session on it to refresh".into());
            continue;
        };
        match fetch_usage(&token, now, slice) {
            Fetched::Ok(limits) => {
                *entry = Usage {
                    observed_at: now,
                    limits,
                    error: None,
                    retry_after: None,
                };
            }
            Fetched::Failed { error, retry_after } => {
                entry.error = Some(error);
                entry.retry_after = retry_after.or(Some(now + USAGE_ERROR_BACKOFF_SECS));
            }
        }
    }

    if cache
        .antigravity
        .as_ref()
        .is_some_and(|entry| reading_answers(entry, ttl, now, force))
    {
        return changed;
    }
    let Some(slice) = read_slice(deadline) else {
        return changed;
    };
    let token = match antigravity_token(now) {
        Ok(None) => return changed,
        Ok(Some(token)) => token,
        Err(error) => {
            changed = true;
            cache.antigravity.get_or_insert_default().error = Some(error);
            return changed;
        }
    };
    changed = true;
    let entry = cache.antigravity.get_or_insert_default();
    match fetch_antigravity_usage(&token, now, slice) {
        Fetched::Ok(limits) => {
            *entry = Usage {
                observed_at: now,
                limits,
                error: None,
                retry_after: None,
            };
        }
        Fetched::Failed { error, retry_after } => {
            entry.error = Some(error);
            entry.retry_after = retry_after.or(Some(now + USAGE_ERROR_BACKOFF_SECS));
        }
    }
    changed
}

// ── choosing ─────────────────────────────────────────────────────────────

/// The pool member to launch on, and why. Stays on `cache.pool_current`
/// while it is under the threshold; otherwise the member with the least
/// used, with the soonest reset breaking ties. `None` when no member has a
/// reading.
pub fn pick_from_pool(
    profiles: &Profiles,
    cache: &UsageCache,
    now: i64,
) -> Option<(String, String)> {
    let threshold = profiles.pool.threshold;
    let load = |name: &str| cache.profiles.get(name).and_then(|u| u.load(now));
    if let Some(current) = cache.pool_current.as_deref()
        && profiles.pool.members.iter().any(|m| m == current)
        && let Some(used) = load(current)
        && used < threshold
    {
        return Some((
            current.to_string(),
            format!("pool: staying on {current} ({used:.0}% used)"),
        ));
    }
    let mut best: Option<(&str, f64, i64)> = None;
    for member in &profiles.pool.members {
        let Some(used) = load(member) else { continue };
        let free_at = cache
            .profiles
            .get(member)
            .and_then(|u| u.free_at(threshold, now))
            .unwrap_or(0);
        let better = match best {
            None => true,
            Some((_, best_used, best_free)) => {
                used < best_used || (used == best_used && free_at < best_free)
            }
        };
        if better {
            best = Some((member, used, free_at));
        }
    }
    let (name, used, _) = best?;
    let why = if used < threshold {
        format!("pool: {name} has the most left ({used:.0}% used)")
    } else {
        format!("pool: every member is past {threshold:.0}%, {name} is least used ({used:.0}%)")
    };
    Some((name.to_string(), why))
}

/// What a launcher should run with.
#[derive(Debug, Clone, PartialEq)]
pub struct Resolved {
    pub profile: String,
    /// `CLAUDE_CONFIG_DIR`, or `None` to leave it unset.
    pub config_dir: Option<PathBuf>,
    /// The launcher's own default flags: the account changes, the behaviour
    /// the user asked for by name does not.
    pub flags: Vec<String>,
    pub reason: String,
}

/// Pick the profile for `launcher` started in `cwd`. Only the auto launcher
/// consults `[map]` and the pool; every other launcher is its own profile.
/// `usage` is called only when the pool decides.
pub fn resolve(
    profiles: &Profiles,
    launcher: &str,
    cwd: &Path,
    usage: impl FnOnce() -> UsageCache,
) -> Result<(Resolved, Option<UsageCache>), String> {
    let own = profiles
        .by_launcher(launcher)
        .ok_or_else(|| format!("no profile uses launcher `{launcher}`"))?
        .to_string();
    let flags = profiles.profiles[&own].flags.clone();
    let done = |profile: String, reason: String| Resolved {
        config_dir: profiles.config_dir_env(&profile),
        profile,
        flags: flags.clone(),
        reason,
    };
    if profiles.auto_launcher.as_deref() != Some(launcher) {
        return Ok((done(own, "pinned launcher".into()), None));
    }
    let target = match profiles.mapping_for(cwd) {
        Some((target, dir)) if target != POOL => {
            return Ok((
                done(target.to_string(), format!("mapped: {}", dir.display())),
                None,
            ));
        }
        Some(_) => POOL,
        None if !profiles.pool.members.is_empty() => POOL,
        None => return Ok((done(own, "no mapping, no pool".into()), None)),
    };
    debug_assert_eq!(target, POOL);
    let mut cache = usage();
    let now = now_unix();
    match pick_from_pool(profiles, &cache, now) {
        Some((name, mut why)) => {
            if why.starts_with("pool: every member is past ")
                && let Some(limit) = cache
                    .antigravity
                    .as_ref()
                    .and_then(|usage| usage.limits.iter().find(|limit| limit.name == "agy claude"))
            {
                let percent = if limit.resets_at.is_some_and(|reset| reset <= now) {
                    0.0
                } else {
                    limit.percent
                };
                if percent < profiles.pool.threshold {
                    why.push_str(&format!(
                        "; Antigravity's Claude pool has room ({percent:.0}% used): send subagent work to agy-claude"
                    ));
                }
            }
            cache.pool_current = Some(name.clone());
            Ok((done(name, why), Some(cache)))
        }
        None => Ok((done(own, "pool: no usage reading yet".into()), Some(cache))),
    }
}

// ── setup ────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    CreateDir(PathBuf),
    Link {
        at: PathBuf,
        to: PathBuf,
    },
    Relink {
        at: PathBuf,
        was: PathBuf,
        to: PathBuf,
    },
    Fine(PathBuf),
    Skip {
        at: PathBuf,
        why: String,
    },
}

impl std::fmt::Display for Step {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let h = |p: &Path| tilde(p);
        match self {
            Step::CreateDir(dir) => write!(f, "create   {}", h(dir)),
            Step::Link { at, to } => write!(f, "link     {} -> {}", h(at), h(to)),
            Step::Relink { at, was, to } => {
                write!(f, "relink   {} -> {} (was {})", h(at), h(to), h(was))
            }
            Step::Fine(at) => write!(f, "ok       {}", h(at)),
            Step::Skip { at, why } => write!(f, "skip     {}: {why}", h(at)),
        }
    }
}

pub fn tilde(path: &Path) -> String {
    let home = home();
    match path.strip_prefix(&home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".into(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

fn link_step(at: PathBuf, to: PathBuf, relink: bool) -> Step {
    match std::fs::symlink_metadata(&at) {
        Err(_) => Step::Link { at, to },
        Ok(meta) if meta.file_type().is_symlink() => {
            let was = std::fs::read_link(&at).unwrap_or_default();
            if was == to {
                Step::Fine(at)
            } else if relink {
                Step::Relink { at, was, to }
            } else {
                Step::Skip {
                    why: format!("links to {} (pass --relink to repoint)", tilde(&was)),
                    at,
                }
            }
        }
        Ok(_) => Step::Skip {
            at,
            why: "a real file or folder is there; merge it into the hub and move it away".into(),
        },
    }
}

/// What `setup` would do: profile dirs, shared links into the hub, and a
/// launcher symlink per profile in `bin_dir` when that holds `claude-launcher`.
pub fn plan_setup(profiles: &Profiles, relink: bool, bin_dir: Option<&Path>) -> Vec<Step> {
    let mut steps = Vec::new();
    let hub = profiles.dir(&profiles.hub);
    for name in profiles.profiles.keys() {
        let dir = profiles.dir(name);
        if !dir.is_dir() {
            steps.push(Step::CreateDir(dir.clone()));
        }
        if *name == profiles.hub {
            continue;
        }
        for entry in &profiles.shared {
            let target = hub.join(entry);
            let at = dir.join(entry);
            if std::fs::symlink_metadata(&target).is_err() {
                steps.push(Step::Skip {
                    at,
                    why: format!("the hub has no {entry} yet"),
                });
                continue;
            }
            steps.push(link_step(at, target, relink));
        }
    }
    if let Some(bin) = bin_dir {
        let launcher = bin.join("claude-launcher");
        if launcher.exists() {
            for profile in profiles.profiles.values() {
                let at = bin.join(&profile.launcher);
                steps.push(link_step(at, PathBuf::from("claude-launcher"), relink));
            }
        }
    }
    steps
}

pub fn apply_setup(steps: &[Step]) -> Result<(), String> {
    for step in steps {
        match step {
            Step::CreateDir(dir) => {
                std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
                set_mode(dir, 0o700);
            }
            Step::Link { at, to } => symlink(to, at)?,
            Step::Relink { at, to, .. } => {
                std::fs::remove_file(at).map_err(|e| format!("{}: {e}", at.display()))?;
                symlink(to, at)?;
            }
            Step::Fine(_) | Step::Skip { .. } => {}
        }
    }
    Ok(())
}

#[cfg(unix)]
fn symlink(to: &Path, at: &Path) -> Result<(), String> {
    std::os::unix::fs::symlink(to, at).map_err(|e| format!("{}: {e}", at.display()))
}

#[cfg(not(unix))]
fn symlink(_to: &Path, at: &Path) -> Result<(), String> {
    Err(format!(
        "{}: profiles need symlinks (unix only)",
        at.display()
    ))
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) {}

/// Write through a sibling temp file and a rename, mode 0600.
fn write_private(path: &Path, text: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    std::fs::write(&tmp, text).map_err(|e| format!("{}: {e}", tmp.display()))?;
    set_mode(&tmp, 0o600);
    std::fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))
}

// ── switch ───────────────────────────────────────────────────────────────

/// One of Claude Code's advisory locks (npm `proper-lockfile`): a directory
/// whose `mkdir` is the mutex. Held only for a few local file writes, so it
/// is never refreshed; a holder younger than `stale` is never stolen.
struct LockDir(PathBuf);

impl LockDir {
    fn take(path: PathBuf, stale: Duration) -> Result<Self, String> {
        let deadline = std::time::Instant::now() + Duration::from_secs(9);
        loop {
            match std::fs::create_dir(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    let age = std::fs::metadata(&path)
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|t| t.elapsed().ok());
                    if age.is_some_and(|a| a > stale) {
                        // A holder that stopped touching its lock is gone;
                        // `proper-lockfile` takes it over the same way.
                        let _ = std::fs::remove_dir(&path);
                        continue;
                    }
                    if std::time::Instant::now() > deadline {
                        return Err(format!(
                            "{} is held by a running Claude Code; try again",
                            tilde(&path)
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(300));
                }
                Err(e) => return Err(format!("{}: {e}", path.display())),
            }
        }
    }
}

impl Drop for LockDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir(&self.0);
    }
}

/// The locks Claude Code takes before it refreshes a token in `dir` and
/// before it rewrites `claude_json`, in its own order.
fn take_locks(dir: &Path, claude_json: &Path) -> Result<Vec<LockDir>, String> {
    let credentials = Duration::from_secs(60);
    let legacy = dir.with_file_name(format!(
        "{}.lock",
        dir.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(".claude")
    ));
    Ok(vec![
        LockDir::take(dir.join(".oauth_refresh.lock"), credentials)?,
        LockDir::take(legacy, credentials)?,
        LockDir::take(
            claude_json.with_file_name(format!(
                "{}.lock",
                claude_json
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(".claude.json")
            )),
            Duration::from_secs(10),
        )?,
    ])
}

fn read_json(path: &Path) -> Result<Value, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", tilde(path)))?;
    serde_json::from_str(&text).map_err(|e| format!("{}: {e}", tilde(path)))
}

/// The account a profile is signed in as, for display: email and plan.
pub fn signed_in_as(profiles: &Profiles, name: &str) -> Option<String> {
    let account = read_json(&profiles.claude_json(name)).ok()?;
    let email = account
        .pointer("/oauthAccount/emailAddress")
        .and_then(Value::as_str)?;
    let creds = read_json(&profiles.dir(name).join(".credentials.json")).ok();
    let plan = creds
        .as_ref()
        .and_then(|c| c.pointer("/claudeAiOauth/subscriptionType"))
        .and_then(Value::as_str);
    Some(match plan {
        Some(plan) => format!("{email} ({plan})"),
        None => email.to_string(),
    })
}

/// Exchange the logins of profiles `a` and `b`: `.credentials.json` and the
/// `oauthAccount` entry of `.claude.json`. Everything else in either file
/// stays put. Each login keeps living in exactly one dir, so no two Claude
/// Codes ever refresh the same token. Sessions already running in either dir
/// carry on as the other account from their next request.
pub fn switch_logins(profiles: &Profiles, a: &str, b: &str) -> Result<(), String> {
    if !profiles.switch.global {
        return Err(format!(
            "switching logins under running sessions is off; set `[switch] global = true` in {}",
            tilde(&profiles.path)
        ));
    }
    if a == b {
        return Err("pick two different profiles".into());
    }
    for name in [a, b] {
        if !profiles.profiles.contains_key(name) {
            return Err(format!("no profile `{name}`"));
        }
    }
    let (dir_a, dir_b) = (profiles.dir(a), profiles.dir(b));
    let (json_a, json_b) = (profiles.claude_json(a), profiles.claude_json(b));
    // A fixed order across both profiles, so two switches cannot deadlock.
    let (first, second) = if dir_a <= dir_b {
        ((&dir_a, &json_a), (&dir_b, &json_b))
    } else {
        ((&dir_b, &json_b), (&dir_a, &json_a))
    };
    let _first = take_locks(first.0, first.1)?;
    let _second = take_locks(second.0, second.1)?;

    let creds_a = std::fs::read_to_string(dir_a.join(".credentials.json"))
        .map_err(|e| format!("{a}: no login ({e})"))?;
    let creds_b = std::fs::read_to_string(dir_b.join(".credentials.json"))
        .map_err(|e| format!("{b}: no login ({e})"))?;
    let mut account_a = read_json(&json_a)?;
    let mut account_b = read_json(&json_b)?;
    let oauth_a = account_a.get("oauthAccount").cloned();
    let oauth_b = account_b.get("oauthAccount").cloned();
    for (account, oauth) in [(&mut account_a, oauth_b), (&mut account_b, oauth_a)] {
        let Some(obj) = account.as_object_mut() else {
            return Err(".claude.json is not an object".into());
        };
        match oauth {
            Some(v) => obj.insert("oauthAccount".into(), v),
            None => obj.remove("oauthAccount"),
        };
    }
    let pretty = |v: &Value| serde_json::to_string_pretty(v).map_err(|e| e.to_string());
    write_private(&dir_a.join(".credentials.json"), &creds_b)?;
    write_private(&dir_b.join(".credentials.json"), &creds_a)?;
    write_private(&json_a, &pretty(&account_a)?)?;
    write_private(&json_b, &pretty(&account_b)?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_the_limits_list_and_the_old_shape() {
        let body = json!({
            "five_hour": {"utilization": 1.0},
            "limits": [
                {"kind": "session", "percent": 49, "percent_precise": 48.5,
                 "resets_at": "2026-12-20T20:00:00+00:00"},
                {"kind": "weekly_all", "percent": 22, "resets_at": null},
                {"kind": "weekly_scoped", "percent": 0,
                 "scope": {"model": {"display_name": "Fable"}}},
            ]
        });
        let limits = parse_usage(&body);
        assert_eq!(limits.len(), 3);
        assert_eq!((limits[0].name.as_str(), limits[0].percent), ("5h", 48.5));
        assert_eq!(limits[1].name, "7d");
        assert!(limits[2].scoped && limits[2].name == "7d Fable");

        let old = parse_usage(&json!({"five_hour": {"utilization": 12.0},
                                      "seven_day": {"utilization": 30.0}}));
        assert_eq!(
            old.iter().map(|l| l.percent).collect::<Vec<_>>(),
            [12.0, 30.0]
        );
    }

    #[test]
    fn parses_antigravity_pools_by_the_most_used_model() {
        let limits = parse_antigravity_usage(&json!({"models": {
            "claude-sonnet": {"quotaInfo": {
                "remainingFraction": 0.4,
                "resetTime": "2026-12-21T01:00:00Z"
            }},
            "claude-opus": {"quotaInfo": {
                "remainingFraction": 0.4,
                "resetTime": "2026-12-21T02:00:00Z"
            }},
            "gemini-pro": {"quotaInfo": {
                "resetTime": "2026-12-22T01:00:00Z"
            }},
            "other-model": {"quotaInfo": {"remainingFraction": 0.0}}
        }}));
        assert_eq!(
            limits,
            vec![
                Limit {
                    name: "agy claude".into(),
                    percent: 60.0,
                    resets_at: Some(1_797_818_400),
                    scoped: false,
                },
                Limit {
                    name: "agy gemini".into(),
                    percent: 100.0,
                    resets_at: Some(1_797_901_200),
                    scoped: false,
                },
            ]
        );
    }

    #[test]
    fn a_failed_read_backs_off_until_forced() {
        let now = 1_000;
        let fresh = Usage {
            observed_at: now - 10,
            ..Default::default()
        };
        assert!(reading_answers(&fresh, 300, now, false));
        assert!(
            !reading_answers(&fresh, 300, now, true),
            "an explicit refresh reads anyway"
        );
        let failed = Usage {
            observed_at: now - 10,
            error: Some("request failed".into()),
            retry_after: Some(now + 50),
            ..Default::default()
        };
        assert!(reading_answers(&failed, 300, now, false), "backoff holds");
        assert!(
            !reading_answers(&failed, 300, now + 60, false),
            "an expired backoff retries"
        );
        assert!(
            !reading_answers(&failed, 300, now, true),
            "a forced read ignores the backoff"
        );
    }

    #[test]
    fn refuses_two_profiles_on_one_dir() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.toml");
        std::fs::write(
            &path,
            "hub = \"a\"\n\
             [profiles.a]\ndir = \"/same\"\nlauncher = \"la-a\"\n\
             [profiles.b]\ndir = \"/same\"\nlauncher = \"la-b\"\n",
        )
        .unwrap();
        let error = Profiles::load(&path).unwrap_err();
        assert!(error.contains("shares its dir"), "{error}");
    }

    #[test]
    fn a_window_that_has_reset_counts_as_empty() {
        let usage = Usage {
            observed_at: 100,
            limits: vec![
                Limit {
                    name: "5h".into(),
                    percent: 95.0,
                    resets_at: Some(150),
                    scoped: false,
                },
                Limit {
                    name: "7d".into(),
                    percent: 40.0,
                    resets_at: Some(900),
                    scoped: false,
                },
                Limit {
                    name: "7d Fable".into(),
                    percent: 100.0,
                    resets_at: None,
                    scoped: true,
                },
            ],
            ..Default::default()
        };
        assert_eq!(usage.load(120), Some(95.0));
        assert_eq!(usage.load(200), Some(40.0));
    }
}
