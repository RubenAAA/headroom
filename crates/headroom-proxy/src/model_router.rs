//! Cost-aware model routing (issue #1706).
//!
//! Complementary to content compression: route a request to a cheaper (or
//! more capable) model based on request characteristics, so callers can
//! stretch quota and control spend without changing their client.
//!
//! This is an opt-in, config-driven **mechanism**, not an opinionated
//! built-in policy. The operator declares an ordered list of rules mapping
//! request characteristics to a target model; the router picks the first
//! rule whose conditions all match and records the decision, with a
//! human-readable reason, so routing is observable and never a black box.
//! When disabled (the default) or when no rule matches, the original model
//! is returned unchanged, so behavior is identical to today.
//!
//! The router is a pure component: no I/O, no global state, fully
//! unit-testable. Wiring into the request path (reading the decision,
//! rewriting the outgoing model, logging, and metrics) lives in the
//! handlers.
//!
//! Ports Python's `headroom/proxy/model_router.py`.

use bytes::Bytes;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// One ordered routing rule.
///
/// A rule matches when every condition that is set is satisfied (logical
/// AND). Conditions left as `None`/empty are ignored. Rules are evaluated
/// in order and the first match wins.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CostRule {
    /// Model to route to when this rule matches.
    pub to_model: String,
    /// Match only when estimated input tokens are <= this (cheap for small requests).
    pub max_input_tokens: Option<u64>,
    /// Match only when estimated input tokens are >= this.
    pub min_input_tokens: Option<u64>,
    /// Match only when the request's own `max_tokens` is <= this.
    ///
    /// The caller's declared output budget is the best "this turn is trivial"
    /// signal at routing time: a tiny prompt asking for 4000 output tokens may
    /// want a long answer from the strong model. A request that declares no
    /// `max_tokens` does NOT match (an unbounded response is not a trivial
    /// turn), so the rule can never widen to unbounded requests.
    pub max_output_tokens: Option<u64>,
    /// Match only when the request declares no tools (a proxy for low-risk work).
    pub require_no_tools: bool,
    /// Match only when the request declares tools (a proxy for agentic work).
    ///
    /// The inverse of [`CostRule::require_no_tools`] (upstream `ae75ca49`):
    /// lets an operator route tool-using turns to a *more* capable model
    /// while keeping plain chat on a cheaper one. Setting both on one rule
    /// makes it unmatchable (an AND of contradictory conditions), which is a
    /// harmless operator error, not a crash.
    pub require_tools: bool,
    /// Restrict this rule to these source models. Empty = any source model.
    pub from_models: Vec<String>,
    /// Restrict this rule to agents with these roles
    /// (`x-headroom-agent-role`: `lead`, `helper`, ...). Empty = any role,
    /// which is what a non-fleet request is.
    pub roles: Vec<String>,
    /// Human-readable label surfaced in decision logs.
    pub name: String,
}

impl CostRule {
    /// True when every set condition is satisfied for this request.
    pub fn matches(
        &self,
        model: &str,
        input_tokens: u64,
        has_tools: bool,
        max_tokens: Option<u64>,
    ) -> bool {
        if !self.from_models.is_empty() && !self.from_models.iter().any(|m| m == model) {
            return false;
        }
        if self.require_no_tools && has_tools {
            return false;
        }
        if self.require_tools && !has_tools {
            return false;
        }
        if let Some(max) = self.max_input_tokens
            && input_tokens > max
        {
            return false;
        }
        if let Some(min) = self.min_input_tokens
            && input_tokens < min
        {
            return false;
        }
        if let Some(max_out) = self.max_output_tokens
            && max_tokens.is_none_or(|m| m > max_out)
        {
            return false;
        }
        // A rule whose `to_model` equals the current model still MATCHES (strict
        // first-match-wins): it is a no-op (`changed` is false) that short-circuits
        // later rules, which lets an operator write an explicit exemption rule.
        true
    }

    /// True when this rule's role restriction allows `role`.
    ///
    /// Separate from [`CostRule::matches`] because role is not a property of
    /// the request body, and a caller with no fleet identity (every
    /// non-fleet client) passes `None`. A rule that names roles never
    /// matches `None`, so a role rule cannot capture ordinary traffic.
    pub fn role_matches(&self, role: Option<&str>) -> bool {
        self.roles.is_empty()
            || role.is_some_and(|role| self.roles.iter().any(|allowed| allowed == role))
    }
}

/// How long a target model is skipped after a routed turn had to fall back.
///
/// Long enough that a provider outage or a spent rate-limit window is not
/// re-probed on every tool-less turn, short enough that a recovered upstream
/// is picked up again without a restart.
pub const DEFAULT_COOLDOWN_SECS: u64 = 300;

/// Configuration for [`ModelRouter`]. Disabled by default.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ModelRouterConfig {
    pub enabled: bool,
    pub routes: Vec<CostRule>,
    /// How long to skip a target model after a fallback. `None` means
    /// [`DEFAULT_COOLDOWN_SECS`]; `Some(ZERO)` turns cooldowns off, so every
    /// turn re-probes the routed upstream as it did before this existed.
    pub cooldown: Option<Duration>,
}

impl ModelRouterConfig {
    /// Build config from env-style strings, failing open to disabled.
    ///
    /// `routes_raw` is a JSON array of rule objects, e.g.:
    ///
    /// ```json
    /// [{"name": "small->mini", "max_input_tokens": 4000,
    ///   "require_no_tools": true, "to_model": "gpt-5.4-mini"}]
    /// ```
    ///
    /// A malformed value logs a warning and disables routing rather than
    /// raising, so a bad config can never take the proxy down.
    pub fn from_env(enabled_raw: Option<&str>, routes_raw: Option<&str>) -> Self {
        let enabled = truthy(enabled_raw);
        let routes = parse_routes(routes_raw);
        if enabled && routes.is_empty() {
            tracing::warn!(
                event = "model_router_no_routes",
                "model router enabled but no valid routes configured; disabling"
            );
            return Self {
                enabled: false,
                routes: Vec::new(),
                cooldown: None,
            };
        }
        Self {
            enabled: enabled && !routes.is_empty(),
            routes,
            cooldown: None,
        }
    }

    /// Set the post-fallback cooldown window from
    /// `HEADROOM_MODEL_ROUTER_COOLDOWN_SECS`.
    ///
    /// Unset or unparseable keeps the default. `0` disables cooldowns.
    /// Chained rather than taken as a third argument to `from_env` so the
    /// config call site reads as one expression.
    #[must_use]
    pub fn with_cooldown_from_env(mut self, raw: Option<&str>) -> Self {
        self.cooldown = match raw.map(str::trim).filter(|s| !s.is_empty()) {
            None => None,
            Some(s) => match s.parse::<u64>() {
                Ok(secs) => Some(Duration::from_secs(secs)),
                Err(_) => {
                    tracing::warn!(
                        event = "model_router_bad_cooldown",
                        "invalid HEADROOM_MODEL_ROUTER_COOLDOWN_SECS {s:?}; using the default"
                    );
                    None
                }
            },
        };
        self
    }

    /// The cooldown window this config asks for.
    pub fn cooldown(&self) -> Duration {
        self.cooldown
            .unwrap_or_else(|| Duration::from_secs(DEFAULT_COOLDOWN_SECS))
    }
}

/// Target models a routed turn recently had to fall back from, and when each
/// becomes eligible again.
///
/// One entry per `to_model`, not per rule: the reason a rule is skipped is
/// that its destination is down, and two rules pointing at the same model
/// share that fact. Cloneable handle over shared state, like the other
/// per-process stores on `AppState`.
#[derive(Clone, Debug, Default)]
pub struct ModelCooldowns {
    inner: Arc<Mutex<HashMap<String, Cooling>>>,
}

#[derive(Debug)]
struct Cooling {
    until: Instant,
    /// When the last skip was logged, so an active cooldown does not write a
    /// line per turn for as long as it lasts.
    last_logged: Option<Instant>,
}

/// One skipped rule, and whether this skip is the one to log.
pub struct SkipNotice {
    pub remaining: Duration,
    pub log: bool,
}

/// Minimum gap between two `model_route_cooldown_skip` lines for one model.
const SKIP_LOG_INTERVAL: Duration = Duration::from_secs(30);

impl ModelCooldowns {
    /// Put `model` in cooldown for `window`. Returns false when cooldowns are
    /// off (`window` is zero), so the caller can log the fallback plainly.
    pub fn start(&self, model: &str, window: Duration) -> bool {
        if window.is_zero() {
            return false;
        }
        if let Ok(mut guard) = self.inner.lock() {
            guard.insert(
                model.to_string(),
                Cooling {
                    until: Instant::now() + window,
                    last_logged: None,
                },
            );
        }
        true
    }

    /// Time left on `model`'s cooldown, or `None` when it is eligible again.
    /// Read-only: does not count as a skip.
    pub fn remaining(&self, model: &str) -> Option<Duration> {
        let guard = self.inner.lock().ok()?;
        let entry = guard.get(model)?;
        entry.until.checked_duration_since(Instant::now())
    }

    /// Record that a rule targeting `model` was skipped this turn.
    ///
    /// `None` means the model is eligible and the rule should be taken. An
    /// expired entry is dropped here, so a recovered upstream costs one map
    /// removal rather than staying in the table until the process restarts.
    pub fn note_skip(&self, model: &str) -> Option<SkipNotice> {
        let now = Instant::now();
        let mut guard = self.inner.lock().ok()?;
        let entry = guard.get_mut(model)?;
        let Some(remaining) = entry.until.checked_duration_since(now) else {
            guard.remove(model);
            return None;
        };
        let log = entry
            .last_logged
            .is_none_or(|at| now.duration_since(at) >= SKIP_LOG_INTERVAL);
        if log {
            entry.last_logged = Some(now);
        }
        Some(SkipNotice { remaining, log })
    }
}

/// The outcome of a routing evaluation for one request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelDecision {
    pub original_model: String,
    pub routed_model: String,
    pub matched: bool,
    pub reason: String,
    pub rule_name: String,
}

impl ModelDecision {
    /// True when the caller should rewrite the outgoing model.
    pub fn changed(&self) -> bool {
        self.matched && self.routed_model != self.original_model
    }

    /// A non-matching decision that leaves `model` in place.
    fn passthrough(model: &str, reason: &str) -> Self {
        Self {
            original_model: model.to_string(),
            routed_model: model.to_string(),
            matched: false,
            reason: reason.to_string(),
            rule_name: String::new(),
        }
    }
}

/// Selects an outgoing model from ordered, config-driven rules.
#[derive(Debug, Clone, Default)]
pub struct ModelRouter {
    config: ModelRouterConfig,
}

impl ModelRouter {
    pub fn new(config: Option<ModelRouterConfig>) -> Self {
        Self {
            config: config.unwrap_or_default(),
        }
    }

    pub fn enabled(&self) -> bool {
        self.config.enabled && !self.config.routes.is_empty()
    }

    /// Return the routing decision for a request.
    ///
    /// Never fails: on a disabled router or no matching rule, returns a
    /// non-matching decision that leaves the original model in place.
    pub fn select(
        &self,
        model: &str,
        input_tokens: u64,
        has_tools: bool,
        max_tokens: Option<u64>,
    ) -> ModelDecision {
        self.select_with_role(model, input_tokens, has_tools, max_tokens, None)
    }

    /// [`Self::select`] with the fleet agent's role, so rules that name roles
    /// (`"roles": ["lead"]`) can match. `None` is a non-fleet caller and
    /// matches only rules without a role restriction.
    pub fn select_with_role(
        &self,
        model: &str,
        input_tokens: u64,
        has_tools: bool,
        max_tokens: Option<u64>,
        role: Option<&str>,
    ) -> ModelDecision {
        self.select_skipping(
            model,
            input_tokens,
            has_tools,
            max_tokens,
            role,
            &mut |_| false,
        )
    }

    /// As [`Self::select`], but `skip` can veto a rule by its target model.
    ///
    /// This is how a cooldown reaches the router without the router learning
    /// about clocks or shared state: the caller decides which destinations are
    /// currently unusable and the first-match-wins walk simply carries on past
    /// them. A vetoed rule does not short-circuit the rules after it — the
    /// point is to find another route, or none.
    pub fn select_skipping(
        &self,
        model: &str,
        input_tokens: u64,
        has_tools: bool,
        max_tokens: Option<u64>,
        role: Option<&str>,
        skip: &mut dyn FnMut(&str) -> bool,
    ) -> ModelDecision {
        if !self.enabled() {
            return ModelDecision::passthrough(model, "router disabled");
        }
        if model.is_empty() {
            return ModelDecision::passthrough(model, "no source model");
        }

        for route in &self.config.routes {
            if route.matches(model, input_tokens, has_tools, max_tokens) && route.role_matches(role)
            {
                // A rule routing a model to itself changes nothing, so there is
                // nothing to skip: the request goes where it was already going.
                if route.to_model != model && skip(&route.to_model) {
                    continue;
                }
                // Python formats `{route.name or route.to_model!r}`: the `!r`
                // conversion applies to the whole expression, so the label is
                // always quoted — including when `name` is set.
                let label = if route.name.is_empty() {
                    &route.to_model
                } else {
                    &route.name
                };
                let max_tokens_repr = max_tokens.map_or("None".to_owned(), |m| m.to_string());
                let reason = format!(
                    "matched rule {}: {} -> {} (input_tokens={}, has_tools={}, max_tokens={})",
                    py_repr_str(label),
                    model,
                    route.to_model,
                    input_tokens,
                    py_bool(has_tools),
                    max_tokens_repr,
                );
                return ModelDecision {
                    original_model: model.to_string(),
                    routed_model: route.to_model.clone(),
                    matched: true,
                    reason,
                    rule_name: route.name.clone(),
                };
            }
        }
        ModelDecision::passthrough(model, "no rule matched")
    }
}

/// Cheap, tokenizer-free estimate of request input size, for routing only.
///
/// Uses a ~4-chars-per-token heuristic over the serialized message, tool,
/// and system content. `system` covers Anthropic's top-level `system` field
/// (string or content-block list), which is not part of `messages` but can
/// dominate request size, so omitting it would let a large system prompt
/// route as if the request were tiny. This is deliberately approximate: it
/// runs on the hot path purely to pick a route tier, so it must not pay for
/// a real tokenizer. It never fails.
///
/// Character counts mirror Python's `len(str(...))`, i.e. the length in
/// Unicode scalar values of the `str()`/`repr()` rendering of the value.
pub fn estimate_input_tokens(
    messages: Option<&Value>,
    tools: Option<&Value>,
    system: Option<&Value>,
) -> u64 {
    let mut chars: u64 = 0;
    if let Some(Value::Array(items)) = messages {
        for msg in items {
            let rendered = match msg {
                Value::Object(map) => {
                    let content = map.get("content");
                    match content {
                        Some(v) => py_str(v),
                        // `msg.get("content", "")` -> `str("")` -> length 0.
                        None => String::new(),
                    }
                }
                other => py_str(other),
            };
            chars += rendered.chars().count() as u64;
        }
    }
    if let Some(v) = tools
        && py_truthy(v)
    {
        chars += py_str(v).chars().count() as u64;
    }
    if let Some(v) = system
        && py_truthy(v)
    {
        chars += py_str(v).chars().count() as u64;
    }
    chars / 4
}

/// Read the request's declared output budget: the top-level `max_tokens` when
/// it is an integer. Booleans and non-integers are treated as absent.
///
/// Divergence: Python's `int` accepts negatives, and a negative `max_tokens`
/// then satisfies any `max_output_tokens` bound (`-5 > bound` is false). Here
/// a negative reads as absent, so the rule does not match. Upstream rejects a
/// negative budget with a 400 either way, so the routing decision is moot.
pub fn request_max_tokens(body: &serde_json::Map<String, Value>) -> Option<u64> {
    match body.get("max_tokens") {
        Some(Value::Number(n)) => n.as_u64(),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Config parsing
// ---------------------------------------------------------------------------

fn truthy(value: Option<&str>) -> bool {
    matches!(
        value.unwrap_or("").trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on" | "enable" | "enabled"
    )
}

/// Route object keys the parser understands. Anything else is a typo, and a
/// typo would silently widen the rule — so it is rejected.
const ALLOWED_ROUTE_KEYS: [&str; 9] = [
    "to_model",
    "max_input_tokens",
    "min_input_tokens",
    "max_output_tokens",
    "require_no_tools",
    "require_tools",
    "from_models",
    "roles",
    "name",
];

fn parse_routes(routes_raw: Option<&str>) -> Vec<CostRule> {
    let raw = routes_raw.unwrap_or("");
    if raw.trim().is_empty() {
        return Vec::new();
    }
    let parsed: Value = match serde_json::from_str(raw) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(
                event = "model_routes_bad_json",
                "invalid HEADROOM_MODEL_ROUTES JSON; ignoring: {e}"
            );
            return Vec::new();
        }
    };
    let Value::Array(entries) = parsed else {
        tracing::warn!(
            event = "model_routes_not_array",
            "HEADROOM_MODEL_ROUTES must be a JSON array; ignoring"
        );
        return Vec::new();
    };

    entries
        .iter()
        .enumerate()
        .filter_map(|(i, entry)| route_from_entry(entry, i))
        .collect()
}

/// A route field was present but malformed: fail open and skip the route.
struct Invalid;

/// Parse one route object, failing open (skip) on any malformed condition.
///
/// A silently-broadened rule (e.g. an unparseable `max_input_tokens` treated
/// as "no cap") could route far more traffic than the operator intended, so
/// an invalid condition disables just that rule rather than widening it.
fn route_from_entry(entry: &Value, index: usize) -> Option<CostRule> {
    let Value::Object(map) = entry else {
        tracing::warn!(
            event = "model_route_skipped",
            "model route #{index} is not an object; skipping"
        );
        return None;
    };
    reject_unknown_keys(map, index)?;
    let to_model = parse_to_model(map, index)?;

    let max_tokens = strict_opt_int(map.get("max_input_tokens"), "max_input_tokens", index).ok()?;
    let min_tokens = strict_opt_int(map.get("min_input_tokens"), "min_input_tokens", index).ok()?;
    let max_output =
        strict_opt_int(map.get("max_output_tokens"), "max_output_tokens", index).ok()?;

    // Only an absent key defaults to `false`. Python reads
    // `entry.get("require_no_tools", False)` and then rejects anything that
    // is not a `bool`, so an explicit `null` skips the route.
    let require_no_tools = strict_bool_field(map, "require_no_tools", index)?;

    // Same strictness as `require_no_tools`: only an absent key defaults to
    // `false`; an explicit non-boolean skips the route (fail open, never
    // coerced).
    let require_tools = strict_bool_field(map, "require_tools", index)?;

    // As above: `entry.get("from_models", [])` only defaults when the key is
    // absent; an explicit `null` is not a list and skips the route.
    let from_models = parse_from_models(map, index)?;

    // Same strictness: absent defaults to empty (any role), an explicit
    // non-list skips the route rather than widening it.
    let roles = parse_roles(map, index)?;

    let name = match map.get("name") {
        None => String::new(),
        Some(v) => py_str(v),
    };

    Some(CostRule {
        to_model,
        max_input_tokens: max_tokens,
        min_input_tokens: min_tokens,
        max_output_tokens: max_output,
        require_no_tools,
        require_tools,
        from_models,
        roles,
        name,
    })
}

/// Reject unknown keys: a misspelled condition (e.g. "max_input_token")
/// would otherwise be ignored, silently widening the rule.
/// Extracted from `route_from_entry` without behavior change.
fn reject_unknown_keys(map: &serde_json::Map<String, Value>, index: usize) -> Option<()> {
    let mut unknown: Vec<&str> = map
        .keys()
        .map(String::as_str)
        .filter(|k| !ALLOWED_ROUTE_KEYS.contains(k))
        .collect();
    if unknown.is_empty() {
        return Some(());
    }
    // A misspelled condition (e.g. "max_input_token") would otherwise be
    // ignored, silently widening the rule. Reject unknown keys instead.
    unknown.sort_unstable();
    tracing::warn!(
        event = "model_route_skipped",
        "model route #{index} has unknown key(s) {unknown:?}; skipping route"
    );
    None
}

/// Parse the required non-empty `to_model` string.
/// Extracted from `route_from_entry` without behavior change.
fn parse_to_model(map: &serde_json::Map<String, Value>, index: usize) -> Option<String> {
    match map.get("to_model") {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        _ => {
            tracing::warn!(
                event = "model_route_skipped",
                "model route #{index} missing string 'to_model'; skipping"
            );
            None
        }
    }
}

/// Parse an optional boolean flag: only an absent key defaults to `false`;
/// an explicit non-boolean skips the route (fail open, never coerced).
/// Extracted from `route_from_entry` without behavior change.
fn strict_bool_field(
    map: &serde_json::Map<String, Value>,
    key: &str,
    index: usize,
) -> Option<bool> {
    match map.get(key) {
        None => Some(false),
        Some(Value::Bool(b)) => Some(*b),
        Some(_) => {
            tracing::warn!(
                event = "model_route_skipped",
                "model route #{index} '{key}' must be a boolean; skipping route"
            );
            None
        }
    }
}

/// Parse the optional `from_models` string list.
/// Extracted from `route_from_entry` without behavior change.
fn parse_from_models(map: &serde_json::Map<String, Value>, index: usize) -> Option<Vec<String>> {
    match map.get("from_models") {
        None => Some(Vec::new()),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Value::String(s) => out.push(s.clone()),
                    _ => {
                        tracing::warn!(
                            event = "model_route_skipped",
                            "model route #{index} 'from_models' must be a list of strings; skipping route"
                        );
                        return None;
                    }
                }
            }
            Some(out)
        }
        Some(_) => {
            tracing::warn!(
                event = "model_route_skipped",
                "model route #{index} 'from_models' must be a list of strings; skipping route"
            );
            None
        }
    }
}

/// Parse the optional `roles` string list. Empty means any role.
fn parse_roles(map: &serde_json::Map<String, Value>, index: usize) -> Option<Vec<String>> {
    match map.get("roles") {
        None => Some(Vec::new()),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Value::String(s) => out.push(s.clone()),
                    _ => {
                        tracing::warn!(
                            event = "model_route_skipped",
                            "model route #{index} 'roles' must be a list of strings; skipping route"
                        );
                        return None;
                    }
                }
            }
            Some(out)
        }
        Some(_) => {
            tracing::warn!(
                event = "model_route_skipped",
                "model route #{index} 'roles' must be a list of strings; skipping route"
            );
            None
        }
    }
}

/// Return the int at `key`, `None` if absent, or `Err(Invalid)` if malformed.
///
/// Accepts JSON integers and digit strings; rejects booleans, floats, and
/// non-numeric values so a typo cannot silently remove a token bound.
fn strict_opt_int(value: Option<&Value>, key: &str, index: usize) -> Result<Option<u64>, Invalid> {
    let value = match value {
        None | Some(Value::Null) => return Ok(None),
        Some(v) => v,
    };
    let parsed: i128 = match value {
        Value::Bool(_) => {
            tracing::warn!(
                event = "model_route_skipped",
                "model route #{index} '{key}' must be an integer, not a boolean"
            );
            return Err(Invalid);
        }
        Value::Number(n) => parse_json_number(n, key, index)?,
        other => parse_rendered_number(other, key, index)?,
    };
    if parsed < 0 {
        tracing::warn!(
            event = "model_route_skipped",
            "model route #{index} '{key}' must be non-negative"
        );
        return Err(Invalid);
    }
    // Python's ints are unbounded; a bound above `u64::MAX` is unreachable
    // either way, so saturating keeps the match behaviour identical.
    Ok(Some(u64::try_from(parsed).unwrap_or(u64::MAX)))
}

/// Parse a JSON number the way Python's `int()` would: integers directly; a
/// float (or an integer beyond i64, which renders via `str()`) goes through
/// the string parser, where floats always fail and huge ints do not — see
/// the module tests for that documented divergence.
/// Extracted from `strict_opt_int` without behavior change.
fn parse_json_number(n: &serde_json::Number, key: &str, index: usize) -> Result<i128, Invalid> {
    match n.as_i64() {
        Some(i) => Ok(i128::from(i)),
        // A JSON float (or an integer beyond i64) renders via `str()` in
        // Python and then fails `int()`; floats always do, huge ints do
        // not — see the module tests for that documented divergence.
        None => match py_int_from_str(&n.to_string()) {
            Some(i) => Ok(i),
            None => {
                tracing::warn!(
                    event = "model_route_skipped",
                    "model route #{index} '{key}' is not a valid integer"
                );
                Err(Invalid)
            }
        },
    }
}

/// Parse a non-number JSON value by rendering it Python-style (`str()`) and
/// running the string parser.
/// Extracted from `strict_opt_int` without behavior change.
fn parse_rendered_number(other: &Value, key: &str, index: usize) -> Result<i128, Invalid> {
    let rendered = py_str(other);
    match py_int_from_str(&rendered) {
        Some(i) => Ok(i),
        None => {
            tracing::warn!(
                event = "model_route_skipped",
                "model route #{index} '{key}' is not a valid integer"
            );
            Err(Invalid)
        }
    }
}

/// Parse a string the way Python's `int(str)` does: surrounding whitespace is
/// stripped, an optional sign is allowed, and single underscores may separate
/// digits.
fn py_int_from_str(raw: &str) -> Option<i128> {
    let s = raw.trim();
    let (negative, digits) = match s.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, s.strip_prefix('+').unwrap_or(s)),
    };
    if digits.is_empty() {
        return None;
    }
    let mut cleaned = String::with_capacity(digits.len());
    let bytes: Vec<char> = digits.chars().collect();
    for (i, c) in bytes.iter().enumerate() {
        if *c == '_' {
            // Underscores must sit between digits.
            let prev_digit = i > 0 && bytes[i - 1].is_ascii_digit();
            let next_digit = bytes.get(i + 1).is_some_and(char::is_ascii_digit);
            if !prev_digit || !next_digit {
                return None;
            }
            continue;
        }
        if !c.is_ascii_digit() {
            return None;
        }
        cleaned.push(*c);
    }
    let magnitude: i128 = cleaned.parse().ok()?;
    Some(if negative { -magnitude } else { magnitude })
}

// ---------------------------------------------------------------------------
// Python `str()` / `repr()` emulation
//
// The estimator's character counts come from `len(str(value))` on decoded
// JSON, so the Rust port has to render values the way Python does: a bare
// string for a top-level `str`, and `repr()` (single quotes, `True`/`False`/
// `None`, `{'k': v}` dicts) for everything nested.
// ---------------------------------------------------------------------------

fn py_bool(b: bool) -> &'static str {
    if b { "True" } else { "False" }
}

/// Python's `str(value)`: a top-level string renders bare, everything else
/// renders as `repr()`.
fn py_str(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => {
            let mut out = String::new();
            py_repr(other, &mut out);
            out
        }
    }
}

fn py_repr(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("None"),
        Value::Bool(b) => out.push_str(py_bool(*b)),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => out.push_str(&py_repr_str(s)),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                py_repr(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            for (i, (k, v)) in map.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push_str(&py_repr_str(k));
                out.push_str(": ");
                py_repr(v, out);
            }
            out.push('}');
        }
    }
}

/// Python's `repr()` for a `str`: single quotes unless the value contains a
/// single quote and no double quote, with the usual backslash escapes.
fn py_repr_str(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// Python truthiness for a decoded JSON value: empty containers, empty
/// strings, `0`, `false` and `null` are all falsy.
fn py_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn route(to_model: &str) -> CostRule {
        CostRule {
            to_model: to_model.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn disabled_by_default() {
        let router = ModelRouter::new(None);
        assert!(!router.enabled());
        let d = router.select("gpt-5.4", 10, false, None);
        assert!(!d.matched);
        assert!(!d.changed());
        assert_eq!(d.reason, "router disabled");
        assert_eq!(d.routed_model, "gpt-5.4");
    }

    #[test]
    fn first_match_wins_and_builds_reason() {
        let cfg = ModelRouterConfig {
            enabled: true,
            cooldown: None,
            routes: vec![
                CostRule {
                    to_model: "mini".into(),
                    max_input_tokens: Some(100),
                    name: "small".into(),
                    ..Default::default()
                },
                route("never"),
            ],
        };
        let d = ModelRouter::new(Some(cfg)).select("gpt-5.4", 50, false, None);
        assert!(d.matched);
        assert!(d.changed());
        assert_eq!(d.routed_model, "mini");
        assert_eq!(d.rule_name, "small");
        assert_eq!(
            d.reason,
            "matched rule 'small': gpt-5.4 -> mini (input_tokens=50, has_tools=False, max_tokens=None)"
        );
    }

    #[test]
    fn unnamed_rule_reason_uses_target_model() {
        let cfg = ModelRouterConfig {
            enabled: true,
            cooldown: None,
            routes: vec![route("mini")],
        };
        let d = ModelRouter::new(Some(cfg)).select("gpt-5.4", 7, true, None);
        assert_eq!(
            d.reason,
            "matched rule 'mini': gpt-5.4 -> mini (input_tokens=7, has_tools=True, max_tokens=None)"
        );
    }

    #[test]
    fn output_bound_reason_names_the_declared_budget() {
        let cfg = ModelRouterConfig {
            enabled: true,
            cooldown: None,
            routes: vec![CostRule {
                to_model: "mini".into(),
                max_output_tokens: Some(512),
                ..Default::default()
            }],
        };
        let d = ModelRouter::new(Some(cfg)).select("big", 10, false, Some(64));
        assert!(d.matched);
        assert_eq!(
            d.reason,
            "matched rule 'mini': big -> mini (input_tokens=10, has_tools=False, max_tokens=64)"
        );
    }

    #[test]
    fn malformed_max_output_tokens_disables_only_that_rule() {
        // Strict parse, same as max_input_tokens: an unparseable bound drops
        // the rule (fail closed) rather than widening into "no cap".
        let cfg = ModelRouterConfig::from_env(
            Some("1"),
            Some(r#"[{"to_model": "mini", "max_output_tokens": "many"}]"#),
        );
        assert!(
            cfg.routes.is_empty(),
            "a malformed bound drops the rule, not the router"
        );
        let d = ModelRouter::new(Some(cfg)).select("big", 10, false, Some(64));
        assert!(!d.matched);
    }

    #[test]
    fn no_rule_matched() {
        let cfg = ModelRouterConfig {
            enabled: true,
            cooldown: None,
            routes: vec![CostRule {
                to_model: "mini".into(),
                max_input_tokens: Some(10),
                ..Default::default()
            }],
        };
        let d = ModelRouter::new(Some(cfg)).select("gpt-5.4", 500, false, None);
        assert!(!d.matched);
        assert_eq!(d.reason, "no rule matched");
    }

    #[test]
    fn empty_model_short_circuits() {
        let cfg = ModelRouterConfig {
            enabled: true,
            cooldown: None,
            routes: vec![route("mini")],
        };
        let d = ModelRouter::new(Some(cfg)).select("", 1, false, None);
        assert!(!d.matched);
        assert_eq!(d.reason, "no source model");
    }

    #[test]
    fn self_route_matches_but_is_not_a_change() {
        let cfg = ModelRouterConfig {
            enabled: true,
            cooldown: None,
            routes: vec![route("gpt-5.4"), route("mini")],
        };
        let d = ModelRouter::new(Some(cfg)).select("gpt-5.4", 1, false, None);
        assert!(d.matched);
        assert!(!d.changed());
        assert_eq!(d.routed_model, "gpt-5.4");
    }

    #[test]
    fn conditions_are_anded() {
        let r = CostRule {
            to_model: "mini".into(),
            max_input_tokens: Some(100),
            min_input_tokens: Some(10),
            max_output_tokens: None,
            require_no_tools: true,
            require_tools: false,
            from_models: vec!["a".into(), "b".into()],
            roles: Vec::new(),
            name: String::new(),
        };
        assert!(r.matches("a", 50, false, None));
        assert!(!r.matches("c", 50, false, None)); // from_models
        assert!(!r.matches("a", 50, true, None)); // require_no_tools
        assert!(!r.matches("a", 101, false, None)); // max
        assert!(!r.matches("a", 9, false, None)); // min
        assert!(r.matches("a", 10, false, None)); // inclusive bounds
        assert!(r.matches("a", 100, false, None));
    }

    #[test]
    fn max_output_tokens_bounds_declared_budget() {
        // Issue #2765: a tiny prompt asking for a long answer must not
        // downshift.
        let r = CostRule {
            to_model: "cheap".into(),
            max_input_tokens: Some(4096),
            max_output_tokens: Some(512),
            ..Default::default()
        };
        assert!(r.matches("strong", 10, false, Some(512)));
        assert!(r.matches("strong", 10, false, Some(1)));
        assert!(!r.matches("strong", 10, false, Some(4000)));
    }

    #[test]
    fn max_output_tokens_absent_budget_does_not_match() {
        // An unbounded response is not a trivial turn: absent max_tokens never
        // satisfies the bound, so the rule cannot widen to unbounded requests.
        let r = CostRule {
            to_model: "cheap".into(),
            max_output_tokens: Some(512),
            ..Default::default()
        };
        assert!(!r.matches("strong", 10, false, None));
    }

    #[test]
    fn rule_without_max_output_tokens_ignores_budget() {
        let r = CostRule {
            to_model: "cheap".into(),
            max_input_tokens: Some(4096),
            ..Default::default()
        };
        assert!(r.matches("strong", 10, false, Some(4000)));
        assert!(r.matches("strong", 10, false, None));
    }

    #[test]
    fn request_max_tokens_reads_declared_budget() {
        use serde_json::Map;
        let body = |v: Value| {
            let mut m = Map::new();
            m.insert("max_tokens".to_owned(), v);
            m
        };
        assert_eq!(request_max_tokens(&body(json!(4000))), Some(4000));
        assert_eq!(request_max_tokens(&Map::new()), None);
        assert_eq!(request_max_tokens(&body(json!(true))), None);
        assert_eq!(request_max_tokens(&body(json!("4000"))), None);
        assert_eq!(request_max_tokens(&body(json!(1.5))), None);
        // Negative: Python's int accepts it (then satisfies any bound); here
        // it reads as absent, so the rule does not match. Upstream 400s a
        // negative budget either way.
        assert_eq!(request_max_tokens(&body(json!(-5))), None);
    }

    #[test]
    fn output_bound_rule_routes_only_bounded_requests() {
        // Body-level: the declared budget travels from the request body into
        // the match, and the matched reason names it.
        let router = ModelRouter::new(Some(ModelRouterConfig::from_env(
            Some("1"),
            Some(r#"[{"to_model": "mini", "max_output_tokens": 512}]"#),
        )));
        let routed = apply_to_anthropic_body(
            Bytes::from(
                r#"{"model":"big","messages":[{"role":"user","content":"hi"}],"max_tokens":64}"#,
            ),
            &router,
            "t",
        );
        let v: Value = serde_json::from_slice(&routed).unwrap();
        assert_eq!(v["model"], "mini");

        let unrouted = apply_to_anthropic_body(
            Bytes::from(
                r#"{"model":"big","messages":[{"role":"user","content":"hi"}],"max_tokens":4000}"#,
            ),
            &router,
            "t",
        );
        let v: Value = serde_json::from_slice(&unrouted).unwrap();
        assert_eq!(v["model"], "big");

        let unbounded = apply_to_anthropic_body(
            Bytes::from(r#"{"model":"big","messages":[{"role":"user","content":"hi"}]}"#),
            &router,
            "t",
        );
        let v: Value = serde_json::from_slice(&unbounded).unwrap();
        assert_eq!(v["model"], "big");
    }

    #[test]
    fn require_tools_matches_only_with_tools() {
        // Inverse of `require_no_tools` (upstream `ae75ca49`): route agentic
        // (tool-using) turns to a stronger model, leaving plain chat alone.
        let r = CostRule {
            to_model: "strong".into(),
            require_tools: true,
            ..Default::default()
        };
        assert!(r.matches("cheap", 1, true, None));
        assert!(!r.matches("cheap", 1, false, None));
    }

    #[test]
    fn require_tools_and_require_no_tools_never_matches() {
        // Contradictory conditions on one rule are an AND that can never be
        // true — a harmless operator error, not a crash.
        let r = CostRule {
            to_model: "x".into(),
            require_tools: true,
            require_no_tools: true,
            ..Default::default()
        };
        assert!(!r.matches("m", 1, true, None));
        assert!(!r.matches("m", 1, false, None));
    }

    // -- from_env ----------------------------------------------------------

    #[test]
    fn from_env_truthy_values() {
        for raw in ["1", "true", " TRUE ", "yes", "on", "enable", "enabled"] {
            let cfg = ModelRouterConfig::from_env(Some(raw), Some(r#"[{"to_model": "m"}]"#));
            assert!(cfg.enabled, "{raw} should enable");
        }
        for raw in ["0", "false", "", "off", "no", "  "] {
            let cfg = ModelRouterConfig::from_env(Some(raw), Some(r#"[{"to_model": "m"}]"#));
            assert!(!cfg.enabled, "{raw} should not enable");
            assert_eq!(cfg.routes.len(), 1);
        }
        assert!(!ModelRouterConfig::from_env(None, None).enabled);
    }

    #[test]
    fn enabled_without_routes_disables_and_drops_routes() {
        let cfg = ModelRouterConfig::from_env(Some("1"), Some("not json"));
        assert!(!cfg.enabled);
        assert!(cfg.routes.is_empty());
        let cfg = ModelRouterConfig::from_env(Some("1"), Some(r#"{"to_model": "m"}"#));
        assert!(!cfg.enabled);
        assert!(cfg.routes.is_empty());
    }

    #[test]
    fn parses_full_route() {
        let cfg = ModelRouterConfig::from_env(
            Some("1"),
            Some(
                r#"[{"name": "small->mini", "max_input_tokens": 4000,
                     "min_input_tokens": "10", "max_output_tokens": 512,
                     "require_no_tools": true,
                     "from_models": ["gpt-5.4"], "to_model": "gpt-5.4-mini"}]"#,
            ),
        );
        assert!(cfg.enabled);
        assert_eq!(
            cfg.routes,
            vec![CostRule {
                to_model: "gpt-5.4-mini".into(),
                max_input_tokens: Some(4000),
                min_input_tokens: Some(10),
                max_output_tokens: Some(512),
                require_no_tools: true,
                require_tools: false,
                from_models: vec!["gpt-5.4".into()],
                roles: Vec::new(),
                name: "small->mini".into(),
            }]
        );
    }

    #[test]
    fn malformed_routes_are_skipped_individually() {
        let raw = r#"[
            "nope",
            {"to_model": ""},
            {"to_model": "a", "max_input_token": 5},
            {"to_model": "b", "max_input_tokens": 1.5},
            {"to_model": "c", "max_input_tokens": true},
            {"to_model": "d", "min_input_tokens": -1},
            {"to_model": "e", "require_no_tools": "yes"},
            {"to_model": "f", "from_models": "gpt"},
            {"to_model": "g", "from_models": [1]},
            {"to_model": "ok"}
        ]"#;
        let cfg = ModelRouterConfig::from_env(Some("1"), Some(raw));
        assert_eq!(
            cfg.routes
                .iter()
                .map(|r| r.to_model.as_str())
                .collect::<Vec<_>>(),
            vec!["ok"]
        );
    }

    #[test]
    fn null_token_bounds_are_absent_but_null_conditions_skip_the_route() {
        // `_strict_opt_int` explicitly treats an explicit `null` as "unset"...
        let cfg = ModelRouterConfig::from_env(
            Some("1"),
            Some(r#"[{"to_model": "m", "max_input_tokens": null, "min_input_tokens": null}]"#),
        );
        assert_eq!(cfg.routes, vec![route("m")]);

        // ...while `require_no_tools` and `from_models` only default when the
        // key is absent, so an explicit `null` fails their type check.
        for raw in [
            r#"[{"to_model": "m", "require_no_tools": null}]"#,
            r#"[{"to_model": "m", "from_models": null}]"#,
        ] {
            let cfg = ModelRouterConfig::from_env(Some("1"), Some(raw));
            assert!(cfg.routes.is_empty(), "{raw} should skip the route");
            assert!(!cfg.enabled);
        }
    }

    #[test]
    fn from_env_parses_require_tools() {
        let cfg = ModelRouterConfig::from_env(
            Some("yes"),
            Some(r#"[{"name":"agentic","require_tools":true,"to_model":"strong"}]"#),
        );
        assert_eq!(cfg.routes.len(), 1);
        let route = &cfg.routes[0];
        assert!(route.require_tools);
        assert_eq!(route.to_model, "strong");
    }

    #[test]
    fn from_env_malformed_require_tools_skips_route() {
        // A non-boolean must fail open (skip), never be coerced.
        let cfg = ModelRouterConfig::from_env(
            Some("yes"),
            Some(r#"[{"to_model":"m","require_tools":"yes"}]"#),
        );
        assert!(cfg.routes.is_empty());
        assert!(!cfg.enabled);
    }

    #[test]
    fn token_bounds_accept_the_forms_python_int_accepts() {
        let cases = [
            (r#""  42  ""#, Some(42u64)),
            (r#""1_0""#, Some(10)),
            (r#""+5""#, Some(5)),
            ("0", Some(0)),
            ("99999999999999999999999", Some(u64::MAX)), // saturated, see note
        ];
        for (literal, expected) in cases {
            let raw = format!(r#"[{{"to_model": "m", "max_input_tokens": {literal}}}]"#);
            let cfg = ModelRouterConfig::from_env(Some("1"), Some(&raw));
            assert_eq!(
                cfg.routes.first().and_then(|r| r.max_input_tokens),
                expected,
                "{literal}"
            );
        }
        for literal in [r#""-5""#, r#""4.0""#, "[1]", r#""""#] {
            let raw = format!(r#"[{{"to_model": "m", "max_input_tokens": {literal}}}]"#);
            assert!(
                ModelRouterConfig::from_env(Some("1"), Some(&raw))
                    .routes
                    .is_empty(),
                "{literal} should skip the route"
            );
        }
    }

    #[test]
    fn name_is_coerced_with_python_str() {
        for (literal, expected) in [("5", "5"), ("null", "None"), (r#"["a"]"#, "['a']")] {
            let raw = format!(r#"[{{"to_model": "m", "name": {literal}}}]"#);
            let cfg = ModelRouterConfig::from_env(Some("1"), Some(&raw));
            assert_eq!(cfg.routes[0].name, expected, "{literal}");
        }
    }

    // -- estimate_input_tokens --------------------------------------------

    #[test]
    fn estimate_counts_content_tools_and_system() {
        let messages = json!([{"role": "user", "content": "hello world"}]);
        assert_eq!(estimate_input_tokens(Some(&messages), None, None), 2);
    }

    #[test]
    fn estimate_ignores_non_list_messages() {
        assert_eq!(estimate_input_tokens(Some(&json!({"a": 1})), None, None), 0);
        assert_eq!(estimate_input_tokens(None, None, None), 0);
    }

    #[test]
    fn estimate_renders_block_content_like_python() {
        let messages = json!([{"content": [{"type": "text", "text": "hi"}]}]);
        // str([{'type': 'text', 'text': 'hi'}]) -> 32 chars -> 8 tokens.
        assert_eq!(estimate_input_tokens(Some(&messages), None, None), 8);
    }

    #[test]
    fn estimate_handles_non_dict_messages_and_missing_content() {
        let messages = json!(["raw", {"role": "user"}]);
        // `str("raw")` is bare (3 chars) and the content-less dict adds 0.
        assert_eq!(estimate_input_tokens(Some(&messages), None, None), 0);
        let messages = json!(["raw string here!"]);
        assert_eq!(estimate_input_tokens(Some(&messages), None, None), 4);
    }

    #[test]
    fn estimate_adds_tools_and_system() {
        let tools = json!([{"name": "x"}]);
        let system = json!("you are a helpful assistant");
        assert_eq!(estimate_input_tokens(None, Some(&tools), None), 3);
        assert_eq!(estimate_input_tokens(None, None, Some(&system)), 6);
        assert_eq!(estimate_input_tokens(None, Some(&tools), Some(&system)), 10);
    }

    #[test]
    fn estimate_skips_falsy_tools_and_system() {
        assert_eq!(
            estimate_input_tokens(None, Some(&json!([])), Some(&json!(""))),
            0
        );
        assert_eq!(estimate_input_tokens(None, Some(&Value::Null), None), 0);
    }

    // -- python rendering helpers -----------------------------------------

    #[test]
    fn py_str_matches_python() {
        assert_eq!(py_str(&json!("a'b")), "a'b");
        assert_eq!(py_str(&json!(["a'b"])), r#"["a'b"]"#);
        assert_eq!(py_str(&json!(["a\"b"])), "['a\"b']");
        assert_eq!(py_str(&json!([true, false, null])), "[True, False, None]");
        assert_eq!(py_str(&json!({"a": [1, 2]})), "{'a': [1, 2]}");
        assert_eq!(py_str(&json!(["a\nb"])), r"['a\nb']");
        assert_eq!(py_str(&json!([])), "[]");
        assert_eq!(py_str(&json!({})), "{}");
    }
}

/// Apply cost-aware model routing to an Anthropic `/v1/messages` body.
///
/// Mirrors Python's `_apply_model_routing`: estimate the request's size, ask
/// the router for a decision, and rewrite `body["model"]` only when the
/// decision actually changes it.
///
/// Fails open at every step — an unparseable body, a body that is not a JSON
/// object, or a missing `model` field all return the original bytes untouched.
/// Routing is an optimisation; it must never be able to break a request.
///
/// The caller is responsible for skipping this under bypass/passthrough, so a
/// byte-faithful request is never model-rewritten.
pub fn apply_to_anthropic_body(body: Bytes, router: &ModelRouter, request_id: &str) -> Bytes {
    apply_to_anthropic_body_with_cooldowns(body, router, request_id, None, None)
}

/// As [`apply_to_anthropic_body`], skipping rules whose target model is in
/// cooldown after a recent fallback.
///
/// Passing `None` for `cooldowns` is the pre-cooldown behaviour: every rule is
/// eligible on every turn.
pub fn apply_to_anthropic_body_with_cooldowns(
    body: Bytes,
    router: &ModelRouter,
    request_id: &str,
    cooldowns: Option<&ModelCooldowns>,
    role: Option<&str>,
) -> Bytes {
    if !router.enabled() {
        return body;
    }
    let mut parsed: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => return body,
    };
    let Some(obj) = parsed.as_object_mut() else {
        return body;
    };
    let Some(model) = obj.get("model").and_then(|m| m.as_str()) else {
        return body;
    };
    // Claude Code checks a name given to `/model` with a one-token, tool-less
    // turn. Routed, that check is answered by the target and passes for any
    // name, typos included; the session then fails on its first real turn.
    // One output token has nothing to save, so leave it to the named model.
    let max_tokens = request_max_tokens(obj);
    if max_tokens == Some(1) {
        return body;
    }

    let input_tokens =
        estimate_input_tokens(obj.get("messages"), obj.get("tools"), obj.get("system"));
    let has_tools = obj
        .get("tools")
        .map(|t| match t {
            Value::Array(a) => !a.is_empty(),
            Value::Null => false,
            _ => true,
        })
        .unwrap_or(false);

    let decision = router.select_skipping(
        model,
        input_tokens,
        has_tools,
        max_tokens,
        role,
        &mut |to_model| {
            let Some(cooldowns) = cooldowns else {
                return false;
            };
            let Some(notice) = cooldowns.note_skip(to_model) else {
                return false;
            };
            if notice.log {
                tracing::info!(
                    event = "model_route_cooldown_skip",
                    request_id = %request_id,
                    to_model = %to_model,
                    remaining_secs = notice.remaining.as_secs(),
                    "skipping a route whose target is in cooldown after a fallback"
                );
            }
            true
        },
    );
    tracing::info!(
        event = "model_routing_decision",
        request_id = %request_id,
        from_model = %model,
        to_model = %decision.routed_model,
        reason = %decision.reason,
        "model routing decision"
    );
    if !decision.changed() {
        return body;
    }

    let routed = decision.routed_model.clone();
    obj.insert("model".to_string(), Value::String(routed));
    match serde_json::to_vec(&parsed) {
        Ok(v) => Bytes::from(v),
        // Re-serialisation cannot realistically fail for a value we just
        // parsed, but forwarding the original beats dropping the request.
        Err(_) => body,
    }
}

#[cfg(test)]
mod body_routing_tests {
    use super::*;
    use serde_json::json;

    fn router(routes_json: &str) -> ModelRouter {
        ModelRouter::new(Some(ModelRouterConfig::from_env(
            Some("1"),
            Some(routes_json),
        )))
    }

    fn model_of(body: &Bytes) -> String {
        let v: Value = serde_json::from_slice(body).expect("valid json");
        v["model"].as_str().unwrap_or_default().to_string()
    }

    fn body_with(model: &str, tools: Value) -> Bytes {
        Bytes::from(
            serde_json::to_vec(&json!({
                "model": model,
                "messages": [{"role": "user", "content": "hi"}],
                "tools": tools,
            }))
            .unwrap(),
        )
    }

    #[test]
    fn a_matching_small_request_is_rerouted() {
        let r = router(r#"[{"name":"small","max_input_tokens":100000,"to_model":"gpt-5.6-luna"}]"#);
        let out = apply_to_anthropic_body(body_with("claude-opus-5", Value::Null), &r, "req");
        assert_eq!(model_of(&out), "gpt-5.6-luna");
    }

    /// `require_no_tools` exists so tool-using requests stay on the stronger
    /// model; a request declaring tools must not be downrouted.
    #[test]
    fn a_tool_using_request_is_left_alone_when_the_rule_forbids_tools() {
        let r = router(r#"[{"name":"small","require_no_tools":true,"to_model":"gpt-5.6-luna"}]"#);
        let out = apply_to_anthropic_body(
            body_with("claude-opus-5", json!([{"name": "Read"}])),
            &r,
            "req",
        );
        assert_eq!(model_of(&out), "claude-opus-5");
    }

    /// An empty `tools` array is not "has tools" — otherwise clients that
    /// always send the key would never route.
    #[test]
    fn an_empty_tools_array_does_not_count_as_having_tools() {
        let r = router(r#"[{"name":"small","require_no_tools":true,"to_model":"gpt-5.6-luna"}]"#);
        let out = apply_to_anthropic_body(body_with("claude-opus-5", json!([])), &r, "req");
        assert_eq!(model_of(&out), "gpt-5.6-luna");
    }

    #[test]
    fn a_disabled_router_returns_the_body_untouched() {
        let r = ModelRouter::new(Some(ModelRouterConfig::from_env(
            Some("0"),
            Some(r#"[{"to_model":"gpt-5.6-luna"}]"#),
        )));
        let original = body_with("claude-opus-5", Value::Null);
        let out = apply_to_anthropic_body(original.clone(), &r, "req");
        assert_eq!(
            out, original,
            "bytes must be identical, not just equivalent"
        );
    }

    /// Fail-open: routing is an optimisation and must never break a request.
    #[test]
    fn malformed_input_is_passed_through_unchanged() {
        let r = router(r#"[{"to_model":"gpt-5.6-luna"}]"#);

        for original in [
            Bytes::from_static(b"not json at all"),
            Bytes::from_static(b"[1,2,3]"),
            Bytes::from_static(br#"{"messages":[]}"#),
        ] {
            let out = apply_to_anthropic_body(original.clone(), &r, "req");
            assert_eq!(out, original);
        }
    }

    /// The size bound an operator sets to keep big-context turns off a cheap
    /// or free tier. The estimate counts `messages`, `tools` and `system` at
    /// roughly four characters per token, so a long system prompt alone can
    /// put a turn over the line.
    #[test]
    fn a_turn_over_the_size_bound_stays_on_the_clients_model() {
        let r = router(r#"[{"name":"small","max_input_tokens":100,"to_model":"gpt-5.6-luna"}]"#);

        let small = Bytes::from(
            serde_json::to_vec(&json!({
                "model": "claude-opus-5",
                "messages": [{"role": "user", "content": "hi"}],
            }))
            .unwrap(),
        );
        assert_eq!(
            model_of(&apply_to_anthropic_body(small, &r, "req")),
            "gpt-5.6-luna"
        );

        let big = Bytes::from(
            serde_json::to_vec(&json!({
                "model": "claude-opus-5",
                "messages": [{"role": "user", "content": "x".repeat(4_000)}],
            }))
            .unwrap(),
        );
        let out = apply_to_anthropic_body(big.clone(), &r, "req");
        assert_eq!(out, big, "an over-budget turn must forward untouched");
    }

    /// A rule routing a model to itself is not a change, so the body should be
    /// returned byte-identical rather than re-serialised.
    #[test]
    fn routing_a_model_to_itself_does_not_rewrite() {
        let r = router(r#"[{"to_model":"claude-opus-5"}]"#);
        let original = body_with("claude-opus-5", Value::Null);
        let out = apply_to_anthropic_body(original.clone(), &r, "req");
        assert_eq!(out, original);
    }

    #[test]
    fn role_rules_parse_and_match_only_their_roles() {
        let routes = parse_routes(Some(
            r#"[{"to_model":"lead-only","roles":["lead","captain"]}]"#,
        ));
        assert_eq!(routes[0].roles, vec!["lead", "captain"]);
        assert!(routes[0].role_matches(Some("lead")));
        assert!(routes[0].role_matches(Some("captain")));
        assert!(!routes[0].role_matches(Some("helper")));
        assert!(!routes[0].role_matches(None));

        // No roles: any role, including no fleet identity at all.
        let open = parse_routes(Some(r#"[{"to_model":"any"}]"#));
        assert!(open[0].role_matches(None));
        assert!(open[0].role_matches(Some("helper")));

        // A malformed roles field skips the route rather than widening it.
        assert!(parse_routes(Some(r#"[{"to_model":"bad","roles":"lead"}]"#)).is_empty());
    }

    #[test]
    fn role_rule_does_not_capture_a_helper_or_a_non_fleet_turn() {
        let r = router(r#"[{"to_model":"strong","roles":["lead"]}]"#);
        let body = body_with("weak", Value::Null);

        // No fleet identity: the role rule never matches.
        let out = apply_to_anthropic_body_with_cooldowns(body.clone(), &r, "req", None, None);
        assert_eq!(out, body);

        // A helper: no match either.
        let out =
            apply_to_anthropic_body_with_cooldowns(body.clone(), &r, "req", None, Some("helper"));
        assert_eq!(out, body);

        // The lead: routed.
        let out = apply_to_anthropic_body_with_cooldowns(body, &r, "req", None, Some("lead"));
        let parsed: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(parsed["model"], "strong");
    }
}

#[cfg(test)]
mod cooldown_tests {
    use super::*;

    fn router(routes_json: &str) -> ModelRouter {
        ModelRouter::new(Some(ModelRouterConfig::from_env(
            Some("1"),
            Some(routes_json),
        )))
    }

    fn body_with(model: &str) -> Bytes {
        Bytes::from(
            serde_json::to_vec(&serde_json::json!({
                "model": model,
                "messages": [{"role": "user", "content": "hi"}],
            }))
            .unwrap(),
        )
    }

    fn model_of(body: &Bytes) -> String {
        let v: Value = serde_json::from_slice(body).expect("valid json");
        v["model"].as_str().unwrap_or_default().to_string()
    }

    #[test]
    fn a_vetoed_rule_is_passed_over_for_the_next_one() {
        let r = router(r#"[{"to_model":"down"},{"to_model":"up"}]"#);
        let d = r.select_skipping("claude-opus-5", 10, false, None, None, &mut |to| {
            to == "down"
        });
        assert_eq!(d.routed_model, "up");
        assert!(d.changed());
    }

    /// Vetoing every rule is not a match, so the client's model stands. The
    /// veto must not fabricate a route.
    #[test]
    fn vetoing_every_rule_leaves_the_original_model() {
        let r = router(r#"[{"to_model":"down"}]"#);
        let d = r.select_skipping("claude-opus-5", 10, false, None, None, &mut |_| true);
        assert!(!d.matched);
        assert_eq!(d.routed_model, "claude-opus-5");
    }

    /// A rule routing a model to itself sends the request where it was already
    /// going, so there is nothing to skip and no reason to consult the veto.
    #[test]
    fn a_self_route_is_never_vetoed() {
        let r = router(r#"[{"to_model":"claude-opus-5"}]"#);
        let mut asked = Vec::new();
        let d = r.select_skipping("claude-opus-5", 10, false, None, None, &mut |to| {
            asked.push(to.to_string());
            true
        });
        assert!(d.matched);
        assert!(asked.is_empty(), "asked about {asked:?}");
    }

    #[test]
    fn a_cooling_model_is_skipped_until_the_window_expires() {
        let cooldowns = ModelCooldowns::default();
        assert!(
            cooldowns.note_skip("spark").is_none(),
            "nothing recorded yet"
        );

        assert!(cooldowns.start("spark", Duration::from_millis(50)));
        assert!(cooldowns.remaining("spark").is_some());
        let notice = cooldowns.note_skip("spark").expect("still cooling");
        assert!(
            notice.log,
            "the first skip of a window is the one worth logging"
        );
        assert!(
            !cooldowns.note_skip("spark").expect("still cooling").log,
            "a second skip inside the interval must not log again"
        );

        std::thread::sleep(Duration::from_millis(60));
        assert!(cooldowns.remaining("spark").is_none());
        assert!(cooldowns.note_skip("spark").is_none(), "eligible again");
    }

    /// `0` is how an operator turns the mechanism off: nothing is recorded, so
    /// every turn re-probes the routed upstream as it did before cooldowns.
    #[test]
    fn a_zero_window_records_nothing() {
        let cooldowns = ModelCooldowns::default();
        assert!(!cooldowns.start("spark", Duration::ZERO));
        assert!(cooldowns.remaining("spark").is_none());
    }

    #[test]
    fn a_cooling_target_leaves_the_body_on_the_clients_model() {
        let r = router(r#"[{"name":"small","to_model":"claude-muse-spark-1.3"}]"#);
        let cooldowns = ModelCooldowns::default();
        let original = body_with("claude-opus-5");

        let out = apply_to_anthropic_body_with_cooldowns(
            original.clone(),
            &r,
            "req",
            Some(&cooldowns),
            None,
        );
        assert_eq!(model_of(&out), "claude-muse-spark-1.3");

        cooldowns.start("claude-muse-spark-1.3", Duration::from_secs(300));
        let out = apply_to_anthropic_body_with_cooldowns(
            original.clone(),
            &r,
            "req",
            Some(&cooldowns),
            None,
        );
        assert_eq!(
            out, original,
            "a cooling target must leave the bytes byte-identical"
        );
    }

    #[test]
    fn the_cooldown_window_comes_from_the_env_with_a_default() {
        let cfg = ModelRouterConfig::default();
        assert_eq!(cfg.cooldown(), Duration::from_secs(DEFAULT_COOLDOWN_SECS));
        assert_eq!(
            cfg.clone().with_cooldown_from_env(Some("30")).cooldown(),
            Duration::from_secs(30)
        );
        assert_eq!(
            cfg.clone().with_cooldown_from_env(Some("0")).cooldown(),
            Duration::ZERO
        );
        for raw in [None, Some(""), Some("  "), Some("later")] {
            assert_eq!(
                cfg.clone().with_cooldown_from_env(raw).cooldown(),
                Duration::from_secs(DEFAULT_COOLDOWN_SECS),
                "{raw:?}"
            );
        }
    }
}
