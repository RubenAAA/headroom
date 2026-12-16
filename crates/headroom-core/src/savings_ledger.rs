//! Durable append-only savings event ledger (Rust port of
//! `headroom/savings_ledger.py`).
//!
//! Every compression appends a single JSON line to a file-locked JSONL ledger.
//! The ledger survives proxy/agent restarts and is safe across concurrent
//! writers (each takes a cross-process advisory `flock`). [`aggregate_savings`]
//! reads the file on demand, so there is no shared mutable state to clobber.
//!
//! Cost pricing: [`estimate_cost_usd`] resolves the model against the vendored
//! [`crate::pricing`] table (the Rust stand-in for Python's `litellm` lookup)
//! and falls back to the blended per-token rate for unpriced models — matching
//! the Python behaviour where priced models use `litellm` and everything else
//! uses the blended fallback. The record schema, field names, ordering, and JSON
//! encoding match Python so both implementations can share one ledger file.

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration, Local, TimeZone, Timelike, Utc};
use rustix::fs::{FlockOperation, flock};
use serde_json::{Map, Value, json};

pub const SCHEMA_VERSION: i64 = 1;
pub const UNKNOWN: &str = "unknown";
/// Hard cap on the report lookback. A caller asking for more (or for 0/None,
/// which means "use the cap", never "unbounded") is clamped to this, keeping
/// the report bounded and small.
pub const MAX_RETENTION_DAYS: i64 = 30;
pub const DEFAULT_RETENTION_DAYS: i64 = MAX_RETENTION_DAYS;
/// Blended input price ($/token) used when a model cannot be priced. Mirrors
/// the ~$3 / 1M input-token assumption the MCP stats path uses.
pub const DEFAULT_FALLBACK_INPUT_COST_PER_TOKEN: f64 = 3.0 / 1_000_000.0;

const PROJECT_NAME_MAX_LENGTH: usize = 128;
/// Compact the ledger once it grows past this size.
const COMPACT_SIZE_BYTES: u64 = 8 * 1024 * 1024;
/// How much a ledger with nothing to drop must grow before this process looks
/// again. See [`maybe_compact`].
const COMPACT_GROWTH_BYTES: u64 = 1024 * 1024;
/// Per-process floor for the next compaction attempt: starts at the threshold,
/// ratchets up while compaction finds nothing to drop, resets once it does.
static COMPACT_MIN_SIZE: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(COMPACT_SIZE_BYTES);

fn utc_now() -> DateTime<Utc> {
    Utc::now()
}

/// Round to `ndigits` decimal places using round-half-to-even, matching
/// Python's built-in `round`.
fn round_half_even(value: f64, ndigits: i32) -> f64 {
    if !value.is_finite() {
        return value;
    }
    let factor = 10f64.powi(ndigits);
    let scaled = value * factor;
    let rounded = scaled.round_ties_even();
    rounded / factor
}

/// Parse an ISO-8601 / RFC3339 timestamp string to UTC. Mirrors Python's
/// `_parse_timestamp`: `Z` is accepted, naive strings are assumed UTC.
fn parse_timestamp(value: &str) -> Option<DateTime<Utc>> {
    if value.is_empty() {
        return None;
    }
    let normalized = value.replace('Z', "+00:00");
    if let Ok(dt) = DateTime::parse_from_rfc3339(&normalized) {
        return Some(dt.with_timezone(&Utc));
    }
    // Naive (no offset) — assume UTC, mirroring Python's tzinfo fill-in.
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S%.f",
    ] {
        if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(&normalized, fmt) {
            return Some(Utc.from_utc_datetime(&naive));
        }
    }
    None
}

/// Normalize a model label, falling back to the stable `unknown` sentinel.
fn normalize_model(value: Option<&str>) -> String {
    match value {
        Some(v) => {
            let cleaned = v.trim();
            if cleaned.is_empty() {
                UNKNOWN.to_string()
            } else {
                cleaned.to_string()
            }
        }
        None => UNKNOWN.to_string(),
    }
}

/// Sanitize a client-supplied project/client label; `None` when unusable.
/// Percent-decodes, strips non-printable chars, trims, and caps length.
fn sanitize_project_name(value: Option<&str>) -> Option<String> {
    let value = value?;
    let decoded = percent_decode(value);
    let cleaned: String = decoded.chars().filter(|c| is_printable(*c)).collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        return None;
    }
    Some(cleaned.chars().take(PROJECT_NAME_MAX_LENGTH).collect())
}

/// Approximation of Python's `str.isprintable()`: printable == not a control
/// char and not a separator other than ASCII space.
fn is_printable(c: char) -> bool {
    if c == ' ' {
        return true;
    }
    !c.is_control() && !c.is_whitespace()
}

/// Minimal `application/x-www-form-urlencoded`-style percent decoding, matching
/// Python's `urllib.parse.unquote` for the ASCII cases the ledger sees.
fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(hi), Some(lo)) = (hi, lo) {
                out.push((hi * 16 + lo) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn label(value: Option<&str>) -> String {
    sanitize_project_name(value).unwrap_or_else(|| UNKNOWN.to_string())
}

fn resolve_path(path: Option<&Path>) -> PathBuf {
    crate::paths::savings_events_path(path)
}

/// Dollar value of saved input tokens.
///
/// Prices the saved tokens at the model's vendored input rate when
/// [`crate::pricing::lookup`] resolves `model` (the Rust replacement for the
/// Python `litellm` lookup), otherwise at the blended `fallback_rate`. Zero or
/// negative savings short-circuit to `0.0`. Models not in the pricing table
/// (e.g. `unknown`, `test-model`) keep the historical fallback-only behaviour.
pub fn estimate_cost_usd(model: &str, tokens_saved: i64, fallback_rate: f64) -> f64 {
    if tokens_saved <= 0 {
        return 0.0;
    }
    let rate = crate::pricing::lookup(model)
        .map(|p| p.input_cost_per_token)
        .unwrap_or(fallback_rate);
    round_half_even(tokens_saved as f64 * rate, 6)
}

/// Optional inputs to [`record_savings_event`]. `None` fields take the Python
/// defaults.
#[derive(Default)]
pub struct SavingsEvent<'a> {
    pub tokens_before: i64,
    pub tokens_after: i64,
    pub model: Option<&'a str>,
    pub client: Option<&'a str>,
    pub source: Option<&'a str>,
    pub timestamp: Option<DateTime<Utc>>,
    pub cost_usd: Option<f64>,
    /// How `cost_usd` was priced: `measured_mix`, `list` or `free` (see
    /// `RequestOutcome::compression_savings_cost_basis`). Rows written before
    /// 2026-09-28 say `fresh_input` or `cache_read`. Absent on legacy events
    /// whose placement was not measured.
    pub cost_basis: Option<&'a str>,
    pub fallback_rate: Option<f64>,
    pub path: Option<&'a Path>,
    /// Provider-billed input that newly entered context this request
    /// (uncached + cache write): the denominator of `new_input_savings_percent`.
    /// `None` when the provider gave no cache breakdown, so the ledger never
    /// divides savings by themselves.
    pub new_input_tokens: Option<i64>,
    /// The share of the saving that is tool-schema deferral. It rides the
    /// cached prefix and never was new input, so the new-input rate leaves it
    /// out of its numerator.
    pub deferred_tokens: i64,
    /// The share of the saving that an earlier turn already removed and is
    /// replayed from the cached prefix (upstream `7499ff421`). Excluded from
    /// the new-input rate numerator alongside `deferred_tokens`.
    pub saved_replayed: i64,
    /// The share of `cost_usd` that prices `deferred_tokens`. A deferred token
    /// is worth about a tenth of a compressed one, so the report shows the
    /// two apart.
    pub deferred_cost_usd: f64,
    /// Tokens and dollars of upstream calls the proxy made that the client
    /// never saw (CCR continuation rounds, turn-hook re-drives, recaches
    /// those rounds caused). Charged against the saving, not added to it.
    pub overhead_tokens: i64,
    pub overhead_usd: f64,
    /// The saving in percent of a 5h Claude subscription window
    /// ([`crate::meter_weights`]), priced on the same token split as
    /// `cost_usd`. `None` for models off that meter, and on rows written
    /// before 2026-10-12.
    pub meter_pct: Option<f64>,
    /// The meter share of `deferred_tokens`, and the meter cost of the
    /// overhead, as for `deferred_cost_usd` and `overhead_usd`.
    pub deferred_meter_pct: f64,
    pub overhead_meter_pct: f64,
    /// The caller pays per token (an API key). Written as `billing: "api"`
    /// so the report can show such rows in dollars; rows without the field
    /// draw on a subscription.
    pub pays_per_token: bool,
}

/// Record a savings event from a completed request, given the count that was
/// actually **forwarded** upstream (post-compression) and the tokens saved.
///
/// The ledger's `before` is the pre-compression original and `after` is what we
/// forwarded; `headroom savings` derives the reduction percent as
/// `saved / before`. Passing the forwarded count as `before` understates the
/// original by `tokens_saved` and inflates that percentage — a real 40%
/// reduction (1000 → 600) gets reported as ~67%. Reconstructing the original as
/// `forwarded + saved` also pins `before - after == tokens_saved` exactly, so
/// the ledger's derived saving can never drift from the caller's.
///
/// This is the only place that reconstruction lives; call sites pass what they
/// forwarded and cannot get the arithmetic wrong.
pub fn record_from_forwarded(
    forwarded_tokens: i64,
    tokens_saved: i64,
    model: Option<&str>,
    client: Option<&str>,
) -> bool {
    record_from_forwarded_with_cost(
        forwarded_tokens,
        tokens_saved,
        model,
        client,
        None,
        None,
        SavingsSplit::default(),
    )
}

/// The parts of one request's saving that the report shows apart. Field
/// meanings are those of the same-named [`SavingsEvent`] fields.
#[derive(Debug, Clone, Copy, Default)]
pub struct SavingsSplit {
    pub new_input_tokens: Option<i64>,
    pub deferred_tokens: i64,
    pub saved_replayed: i64,
    pub deferred_cost_usd: f64,
    pub overhead_tokens: i64,
    pub overhead_usd: f64,
    pub meter_pct: Option<f64>,
    pub deferred_meter_pct: f64,
    pub overhead_meter_pct: f64,
    pub pays_per_token: bool,
}

/// As [`record_from_forwarded`], with a request-scoped price derived from the
/// provider's cache usage and the split described on [`SavingsEvent`]. New
/// proxy paths use this; the legacy helper remains for callers that genuinely
/// have no placement measurement.
pub fn record_from_forwarded_with_cost(
    forwarded_tokens: i64,
    tokens_saved: i64,
    model: Option<&str>,
    client: Option<&str>,
    cost_usd: Option<f64>,
    cost_basis: Option<&str>,
    split: SavingsSplit,
) -> bool {
    if tokens_saved <= 0 && split.new_input_tokens.is_none() && split.overhead_usd <= 0.0 {
        return false;
    }
    record_savings_event(SavingsEvent {
        tokens_before: forwarded_tokens + tokens_saved.max(0),
        tokens_after: forwarded_tokens,
        model,
        client: Some(client.unwrap_or("proxy")),
        source: Some("proxy"),
        timestamp: None,
        cost_usd,
        cost_basis,
        fallback_rate: None,
        path: None,
        new_input_tokens: split.new_input_tokens,
        deferred_tokens: split.deferred_tokens,
        saved_replayed: split.saved_replayed,
        deferred_cost_usd: split.deferred_cost_usd,
        overhead_tokens: split.overhead_tokens,
        overhead_usd: split.overhead_usd,
        meter_pct: split.meter_pct,
        deferred_meter_pct: split.deferred_meter_pct,
        overhead_meter_pct: split.overhead_meter_pct,
        pays_per_token: split.pays_per_token,
    })
}

/// Append one savings event to the durable ledger. Never panics; returns `true`
/// when a line was written.
///
/// A request that saved nothing but carries `new_input_tokens` is still
/// written, as a denominator-only line: the new-input rate must see every
/// request that newly billed input, not only the ones compression touched, or
/// a 100-saved/100-new turn followed by a 0-saved/10,000-new turn reads as 50%
/// instead of under 1%. A request that saved nothing but cost overhead is
/// written too, so the overhead is charged. Otherwise a zero saving is skipped.
pub fn record_savings_event(event: SavingsEvent) -> bool {
    let before = event.tokens_before.max(0);
    let after = event.tokens_after.max(0);
    let saved = (before - after).max(0);
    let overhead_usd = event.overhead_usd.max(0.0);
    if saved <= 0 && event.new_input_tokens.is_none() && overhead_usd <= 0.0 {
        return false;
    }

    let fallback_rate = event
        .fallback_rate
        .unwrap_or(DEFAULT_FALLBACK_INPUT_COST_PER_TOKEN);
    let model_label = normalize_model(event.model);
    let cost = match event.cost_usd {
        Some(c) => c.max(0.0),
        None => estimate_cost_usd(&model_label, saved, fallback_rate),
    };

    let ts = event.timestamp.unwrap_or_else(utc_now);
    // Python serialises the aware datetime via `.isoformat()` (offset form,
    // microsecond precision). RFC3339 with `+00:00` round-trips through
    // Python's `fromisoformat`.
    let ts_str = ts.to_rfc3339_opts(chrono::SecondsFormat::Micros, false);

    // Insertion-ordered map to match Python's dict key order byte-for-byte.
    let mut obj = Map::new();
    obj.insert("v".into(), json!(SCHEMA_VERSION));
    obj.insert("ts".into(), json!(ts_str));
    obj.insert("before".into(), json!(before));
    obj.insert("after".into(), json!(after));
    obj.insert("saved".into(), json!(saved));
    obj.insert("cost_usd".into(), json!(round_half_even(cost, 6)));
    if let Some(basis) = event.cost_basis {
        obj.insert("cost_basis".into(), json!(basis));
    }
    obj.insert("model".into(), json!(model_label));
    obj.insert("client".into(), json!(label(event.client)));
    obj.insert("source".into(), json!(event.source.unwrap_or(UNKNOWN)));
    obj.insert("pid".into(), json!(std::process::id()));
    if event.pays_per_token {
        obj.insert("billing".into(), json!("api"));
    }
    let deferred = event.deferred_tokens.clamp(0, saved);
    let saved_replayed = event.saved_replayed.clamp(0, (saved - deferred).max(0));
    if let Some(new_input) = event.new_input_tokens {
        obj.insert("new_input".into(), json!(new_input.max(0)));
    }
    if event.new_input_tokens.is_some() || deferred > 0 {
        obj.insert("deferred".into(), json!(deferred));
    }
    if saved_replayed > 0 {
        obj.insert("saved_replayed".into(), json!(saved_replayed));
    }
    if deferred > 0 {
        obj.insert(
            "deferred_cost_usd".into(),
            json!(round_half_even(event.deferred_cost_usd.clamp(0.0, cost), 6)),
        );
    }
    if overhead_usd > 0.0 {
        obj.insert(
            "overhead_tokens".into(),
            json!(event.overhead_tokens.max(0)),
        );
        obj.insert(
            "overhead_usd".into(),
            json!(round_half_even(overhead_usd, 6)),
        );
    }
    if let Some(meter) = event.meter_pct {
        let meter = meter.max(0.0);
        obj.insert("meter_pct".into(), json!(round_half_even(meter, 9)));
        if deferred > 0 {
            obj.insert(
                "deferred_meter_pct".into(),
                json!(round_half_even(
                    event.deferred_meter_pct.clamp(0.0, meter),
                    9
                )),
            );
        }
        if overhead_usd > 0.0 {
            obj.insert(
                "overhead_meter_pct".into(),
                json!(round_half_even(event.overhead_meter_pct.max(0.0), 9)),
            );
        }
    }

    let target = resolve_path(event.path);
    if let Err(e) = write_locked_line(&target, &Value::Object(obj)) {
        warn_append_failure(&target, &e);
        return false;
    }
    failing_paths()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&target);

    maybe_compact(&target);
    true
}

/// Ledger paths whose last append failed. Callers ignore `append`'s result,
/// so without this an unwritable ledger dropped every saving with no trace.
/// The first failure per path warns; repeats log at debug so a persistent
/// failure cannot flood the log; a successful append re-arms the path.
fn failing_paths() -> &'static std::sync::Mutex<std::collections::HashSet<PathBuf>> {
    static PATHS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<PathBuf>>> =
        std::sync::OnceLock::new();
    PATHS.get_or_init(Default::default)
}

/// Returns whether this failure warned (the first since the path last worked).
fn warn_append_failure(target: &Path, error: &std::io::Error) -> bool {
    let first = failing_paths()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(target.to_path_buf());
    if first {
        tracing::warn!(
            event = "savings_ledger_append_failed",
            path = %target.display(),
            error = %error,
            "savings ledger append failed; savings will not be recorded. Make \
             the directory writable or set HEADROOM_SAVINGS_EVENTS_PATH"
        );
    } else {
        tracing::debug!(
            event = "savings_ledger_append_failed",
            path = %target.display(),
            error = %error,
            "savings ledger append failed again"
        );
    }
    first
}

fn write_locked_line(target: &Path, event: &Value) -> std::io::Result<()> {
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // serde_json emits no spaces after separators — matches Python's
    // `separators=(",", ":")`.
    let line = format!("{}\n", serde_json::to_string(event)?);
    let mut handle = OpenOptions::new().create(true).append(true).open(target)?;
    flock(handle.as_fd(), FlockOperation::LockExclusive)?;
    // A failed write (the disk filled on 2026-10-12) leaves its bytes in
    // the file, and the next event joins them on one unreadable line. Cut
    // back to where this write started while the lock is still held.
    let start = handle.metadata().map(|m| m.len());
    let write_res = handle.write_all(line.as_bytes());
    if let (Err(_), Ok(start)) = (&write_res, start) {
        let _ = handle.set_len(start);
    }
    let _ = flock(handle.as_fd(), FlockOperation::Unlock);
    write_res
}

struct ParsedEvent {
    ts: DateTime<Utc>,
    value: Value,
}

fn read_events(path: Option<&Path>, retention_days: i64, now: DateTime<Utc>) -> Vec<ParsedEvent> {
    let target = resolve_path(path);
    let file = match File::open(&target) {
        Ok(f) => f,
        Err(_) => return Vec::new(),
    };
    let cutoff = if retention_days != 0 {
        Some(now - Duration::days(retention_days))
    } else {
        None
    };
    let _ = flock(file.as_fd(), FlockOperation::LockShared);
    let reader = BufReader::new(&file);
    let mut events = Vec::new();
    for raw in reader.lines() {
        let raw = match raw {
            Ok(r) => r,
            Err(_) => break,
        };
        let raw = raw.trim();
        if raw.is_empty() {
            continue;
        }
        let value: Value = match serde_json::from_str(raw) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let ts_field = value.get("ts").and_then(|v| v.as_str());
        let parsed = ts_field.and_then(parse_timestamp);
        let parsed = match parsed {
            Some(p) => p,
            None => continue,
        };
        if let Some(cutoff) = cutoff
            && parsed < cutoff
        {
            continue;
        }
        events.push(ParsedEvent { ts: parsed, value });
    }
    let _ = flock(file.as_fd(), FlockOperation::Unlock);
    events
}

/// One ledger line, as the aggregator reads it.
struct Row {
    saved: i64,
    before: i64,
    cost: f64,
    new_input: Option<i64>,
    deferred: i64,
    saved_replayed: i64,
    deferred_cost: f64,
    overhead_tokens: i64,
    overhead_usd: f64,
    /// Set only on rows that carry `meter_pct`, with the row's time, so a
    /// window can say from when its meter totals count.
    meter: Option<(DateTime<Utc>, f64)>,
    deferred_meter: f64,
    overhead_meter: f64,
    /// Written from an API key (`billing: "api"`): counted in dollars, off
    /// the subscription meter.
    api: bool,
}

impl Row {
    fn parse(obj: &Value, ts: DateTime<Utc>) -> Self {
        let saved = coerce_i64(obj.get("saved")).max(0);
        let cost = coerce_f64(obj.get("cost_usd")).max(0.0);
        let meter = obj
            .get("meter_pct")
            .filter(|v| !v.is_null())
            .map(|v| coerce_f64(Some(v)).max(0.0));
        Row {
            meter: meter.map(|m| (ts, m)),
            deferred_meter: coerce_f64(obj.get("deferred_meter_pct"))
                .clamp(0.0, meter.unwrap_or(0.0)),
            overhead_meter: coerce_f64(obj.get("overhead_meter_pct")).max(0.0),
            saved,
            before: coerce_i64(obj.get("before")).max(0),
            cost,
            new_input: obj
                .get("new_input")
                .filter(|v| !v.is_null())
                .map(|v| coerce_i64(Some(v)).max(0)),
            deferred: coerce_i64(obj.get("deferred")).clamp(0, saved),
            saved_replayed: coerce_i64(obj.get("saved_replayed")).clamp(0, saved),
            deferred_cost: coerce_f64(obj.get("deferred_cost_usd")).clamp(0.0, cost),
            overhead_tokens: coerce_i64(obj.get("overhead_tokens")).max(0),
            overhead_usd: coerce_f64(obj.get("overhead_usd")).max(0.0),
            api: obj.get("billing").and_then(Value::as_str) == Some("api"),
        }
    }
}

/// The API-key rows of a [`Bucket`], in dollars.
#[derive(Default, Clone)]
struct ApiBucket {
    calls: i64,
    tokens_saved: i64,
    deferred_tokens: i64,
    overhead_tokens: i64,
    cost_usd: f64,
    deferred_cost_usd: f64,
    overhead_usd: f64,
}

impl ApiBucket {
    fn add(&mut self, row: &Row) {
        self.overhead_tokens += row.overhead_tokens;
        self.overhead_usd += row.overhead_usd;
        if row.saved > 0 {
            self.calls += 1;
            self.tokens_saved += row.saved;
            self.deferred_tokens += row.deferred;
            self.cost_usd += row.cost;
            self.deferred_cost_usd += row.deferred_cost;
        }
    }

    fn to_value(&self) -> Value {
        json!({
            "calls": self.calls,
            "tokens_saved": self.tokens_saved,
            "deferred_tokens": self.deferred_tokens,
            "overhead_tokens": self.overhead_tokens,
            "cost_usd": round_half_even(self.cost_usd, 6),
            "deferred_cost_usd": round_half_even(self.deferred_cost_usd, 6),
            "overhead_usd": round_half_even(self.overhead_usd, 6),
            "net_cost_usd": round_half_even(self.cost_usd - self.overhead_usd, 6),
        })
    }
}

#[derive(Default, Clone)]
struct Bucket {
    tokens_saved: i64,
    tokens_before: i64,
    cost_usd: f64,
    calls: i64,
    new_input_tokens: i64,
    new_input_saved: i64,
    deferred_tokens: i64,
    deferred_cost_usd: f64,
    overhead_tokens: i64,
    overhead_usd: f64,
    meter_pct: f64,
    deferred_meter_pct: f64,
    overhead_meter_pct: f64,
    meter_since: Option<DateTime<Utc>>,
    api: ApiBucket,
}

impl Bucket {
    fn add(&mut self, row: &Row) {
        self.overhead_tokens += row.overhead_tokens;
        self.overhead_usd += row.overhead_usd;
        if row.api {
            self.api.add(row);
        }
        if let Some((ts, meter)) = row.meter.filter(|_| !row.api) {
            self.meter_since = Some(self.meter_since.map_or(ts, |s| s.min(ts)));
            self.overhead_meter_pct += row.overhead_meter;
            if row.saved > 0 {
                self.meter_pct += meter;
                self.deferred_meter_pct += row.deferred_meter;
            }
        }
        if row.saved <= 0 {
            // Denominator-only or overhead-only line (see
            // `record_savings_event`): calls, before/saved and cost keep
            // meaning saving turns.
            if let Some(tokens) = row.new_input {
                self.new_input_tokens += tokens;
            }
            return;
        }
        self.tokens_saved += row.saved;
        self.tokens_before += row.before;
        self.cost_usd += row.cost;
        self.calls += 1;
        self.deferred_tokens += row.deferred;
        self.deferred_cost_usd += row.deferred_cost;
        if let Some(tokens) = row.new_input {
            self.new_input_tokens += tokens;
            self.new_input_saved += (row.saved - row.deferred - row.saved_replayed).max(0);
        }
    }

    /// Compression-only savings as a share of what newly entered context:
    /// saved / (new input + saved), since removed tokens never reached the
    /// provider. `savings_percent` recounts a session's cached history every
    /// turn, so a long session reads near 0% there however well compression
    /// does on new content.
    fn new_input_savings_percent(&self) -> f64 {
        if self.new_input_tokens <= 0 {
            return 0.0;
        }
        round_half_even(
            self.new_input_saved as f64 / (self.new_input_tokens + self.new_input_saved) as f64
                * 100.0,
            1,
        )
    }

    fn savings_percent(&self) -> f64 {
        if self.tokens_before <= 0 {
            return 0.0;
        }
        round_half_even(
            self.tokens_saved as f64 / self.tokens_before as f64 * 100.0,
            1,
        )
    }

    fn to_value(&self) -> Value {
        json!({
            "tokens_saved": self.tokens_saved,
            "tokens_before": self.tokens_before,
            "cost_usd": round_half_even(self.cost_usd, 6),
            "calls": self.calls,
            "savings_percent": self.savings_percent(),
            "new_input_tokens": self.new_input_tokens,
            "new_input_savings_percent": self.new_input_savings_percent(),
            "deferred_tokens": self.deferred_tokens,
            "deferred_cost_usd": round_half_even(self.deferred_cost_usd, 6),
            "overhead_tokens": self.overhead_tokens,
            "overhead_usd": round_half_even(self.overhead_usd, 6),
            "net_cost_usd": round_half_even(self.cost_usd - self.overhead_usd, 6),
            "meter_pct": round_half_even(self.meter_pct, 6),
            "deferred_meter_pct": round_half_even(self.deferred_meter_pct, 6),
            "overhead_meter_pct": round_half_even(self.overhead_meter_pct, 6),
            "net_meter_pct": round_half_even(self.meter_pct - self.overhead_meter_pct, 6),
            "meter_since": self
                .meter_since
                .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
            "api": self.api.to_value(),
        })
    }
}

/// Aggregated savings report. [`to_value`](SavingsReport::to_value) matches the
/// Python `SavingsReport.to_dict()` shape.
pub struct SavingsReport {
    pub path: String,
    pub schema_version: i64,
    pub lifetime: Value,
    pub windows: Value,
    pub by_model: Vec<Value>,
    pub by_client: Vec<Value>,
    pub top_model: String,
}

impl SavingsReport {
    pub fn to_value(&self) -> Value {
        json!({
            "schema_version": self.schema_version,
            "path": self.path,
            "top_model": self.top_model,
            "lifetime": self.lifetime,
            "windows": self.windows,
            "by_model": self.by_model,
            "by_client": self.by_client,
        })
    }
}

fn ranked(buckets: &[(String, Bucket)], key_name: &str) -> Vec<Value> {
    let mut rows: Vec<(f64, i64, Value)> = buckets
        .iter()
        .map(|(name, bucket)| {
            let mut obj = bucket.to_value();
            if let Value::Object(ref mut m) = obj {
                // key_name first to match `{key_name: name, **bucket}` order.
                let mut ordered = Map::new();
                ordered.insert(key_name.to_string(), json!(name));
                for (k, v) in m.iter() {
                    ordered.insert(k.clone(), v.clone());
                }
                obj = Value::Object(ordered);
            }
            (bucket.cost_usd, bucket.tokens_saved, obj)
        })
        .collect();
    // sort by (cost_usd, tokens_saved) descending; stable to preserve insertion
    // order for ties (Python's sort is stable).
    rows.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(b.1.cmp(&a.1))
    });
    rows.into_iter().map(|(_, _, v)| v).collect()
}

/// Insertion-ordered accumulator keyed by string (mirrors Python dict order).
#[derive(Default)]
struct OrderedBuckets {
    order: Vec<String>,
    map: std::collections::HashMap<String, Bucket>,
}

impl OrderedBuckets {
    fn entry(&mut self, key: String) -> &mut Bucket {
        if !self.map.contains_key(&key) {
            self.order.push(key.clone());
            self.map.insert(key.clone(), Bucket::default());
        }
        self.map.get_mut(&key).unwrap()
    }

    fn into_ordered(self) -> Vec<(String, Bucket)> {
        let map = self.map;
        self.order
            .into_iter()
            .map(|k| {
                let b = map.get(&k).cloned().unwrap_or_default();
                (k, b)
            })
            .collect()
    }
}

/// Aggregate the durable ledger into lifetime / windowed / per-dimension views.
pub fn aggregate_savings(
    path: Option<&Path>,
    now: Option<DateTime<Utc>>,
    retention_days: i64,
) -> SavingsReport {
    let now = now.unwrap_or_else(utc_now);
    // Hard-cap the lookback regardless of caller input. `0` means "use the cap"
    // here, NOT "unbounded" — `read_events` treats 0 as no cutoff, so passing it
    // through would silently produce an unbounded report.
    let retention_days = if retention_days <= 0 {
        MAX_RETENTION_DAYS
    } else {
        retention_days.min(MAX_RETENTION_DAYS)
    };
    let events = read_events(path, retention_days, now);

    // "Today" = local calendar day start, converted back to UTC.
    let today_cutoff = {
        let local_now = now.with_timezone(&Local);
        let local_midnight = local_now
            .with_hour(0)
            .and_then(|d| d.with_minute(0))
            .and_then(|d| d.with_second(0))
            .and_then(|d| d.with_nanosecond(0))
            .unwrap_or(local_now);
        local_midnight.with_timezone(&Utc)
    };
    let week_cutoff = now - Duration::days(7);

    let mut windowed = Bucket::default();
    let mut today = Bucket::default();
    let mut last_7 = Bucket::default();
    let mut by_model = OrderedBuckets::default();
    let mut by_client = OrderedBuckets::default();

    for event in &events {
        let obj = &event.value;
        let row = Row::parse(obj, event.ts);

        windowed.add(&row);
        if event.ts >= today_cutoff {
            today.add(&row);
        }
        if event.ts >= week_cutoff {
            last_7.add(&row);
        }

        let model = obj
            .get("model")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(UNKNOWN)
            .to_string();
        by_model.entry(model).add(&row);

        let client = obj
            .get("client")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(UNKNOWN)
            .to_string();
        by_client.entry(client).add(&row);
    }

    let model_rows = ranked(&by_model.into_ordered(), "model");
    let top_model = model_rows
        .first()
        .and_then(|r| r.get("model"))
        .and_then(|v| v.as_str())
        .unwrap_or(UNKNOWN)
        .to_string();

    // `windowed` spans only what `read_events` kept, which the retention cap
    // bounds at 30 days — so this is the 30-day window, not all time. It also
    // stands in for `lifetime`, matching Python: with a capped ledger there is
    // no longer any such thing as an all-time total.
    let windows = json!({
        "today": today.to_value(),
        "last_7_days": last_7.to_value(),
        "last_30_days": windowed.to_value(),
    });

    SavingsReport {
        path: resolve_path(path).to_string_lossy().into_owned(),
        schema_version: SCHEMA_VERSION,
        lifetime: windowed.to_value(),
        windows,
        by_model: model_rows,
        by_client: ranked(&by_client.into_ordered(), "client"),
        top_model,
    }
}

fn coerce_i64(value: Option<&Value>) -> i64 {
    match value {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(0),
        Some(Value::String(s)) => s.parse().unwrap_or(0),
        _ => 0,
    }
}

fn coerce_f64(value: Option<&Value>) -> f64 {
    match value {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.parse().unwrap_or(0.0),
        _ => 0.0,
    }
}

/// Rewrite the ledger dropping out-of-retention events once it grows large.
///
/// Compaction can only drop events older than the retention window, so a
/// ledger whose whole window is past the threshold has nothing to drop.
/// Without the back-off every append re-read and rewrote the whole file under
/// an exclusive lock (upstream `89a58fd1`; measured here: 32 MB, 22k events,
/// none out of retention). The back-off is a per-process heuristic, not a
/// correctness mechanism: retention is also enforced on read.
fn maybe_compact(target: &Path) {
    use std::sync::atomic::Ordering;
    let size = match std::fs::metadata(target) {
        Ok(m) => m.len(),
        Err(_) => return,
    };
    if size <= COMPACT_MIN_SIZE.load(Ordering::Relaxed) {
        return;
    }

    let now = utc_now();
    let cutoff = now - Duration::days(DEFAULT_RETENTION_DAYS);
    let file = match OpenOptions::new().read(true).write(true).open(target) {
        Ok(f) => f,
        Err(_) => return,
    };
    if flock(file.as_fd(), FlockOperation::LockExclusive).is_err() {
        return;
    }

    let mut kept: Vec<String> = Vec::new();
    let mut dropped = 0usize;
    {
        let reader = BufReader::new(&file);
        for raw in reader.lines() {
            let raw = match raw {
                Ok(r) => r,
                Err(_) => break,
            };
            let stripped = raw.trim();
            if stripped.is_empty() {
                continue;
            }
            let value: Value = match serde_json::from_str(stripped) {
                Ok(v) => v,
                Err(_) => continue,
            };
            let parsed = value
                .get("ts")
                .and_then(|v| v.as_str())
                .and_then(parse_timestamp);
            match parsed {
                Some(p) if p >= cutoff => kept.push(stripped.to_string()),
                _ => dropped += 1,
            }
        }
    }
    if dropped == 0 {
        // Nothing aged out: the file really is this big. The rewrite would
        // change nothing, so skip it and wait for real growth.
        COMPACT_MIN_SIZE.store(size + COMPACT_GROWTH_BYTES, Ordering::Relaxed);
        let _ = flock(file.as_fd(), FlockOperation::Unlock);
        return;
    }
    COMPACT_MIN_SIZE.store(COMPACT_SIZE_BYTES, Ordering::Relaxed);

    let mut file = file;
    let _ = (|| -> std::io::Result<()> {
        file.seek(SeekFrom::Start(0))?;
        file.set_len(0)?;
        if !kept.is_empty() {
            file.write_all(kept.join("\n").as_bytes())?;
            file.write_all(b"\n")?;
        }
        Ok(())
    })();
    let _ = flock(file.as_fd(), FlockOperation::Unlock);
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn ev<'a>(before: i64, after: i64, client: &'a str, path: &'a Path) -> SavingsEvent<'a> {
        SavingsEvent {
            tokens_before: before,
            tokens_after: after,
            client: Some(client),
            path: Some(path),
            ..Default::default()
        }
    }

    /// A ledger over the threshold with nothing out of retention is left alone,
    /// and not re-read until it grows; once something ages out it compacts.
    /// The unparseable line is the witness: only a rewrite removes it.
    #[test]
    fn compaction_backs_off_while_nothing_ages_out() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("savings_events.jsonl");
        let fresh = format!(
            "{{\"ts\":\"{}\",\"pad\":\"{}\"}}\n",
            utc_now().to_rfc3339(),
            "x".repeat(1000)
        );
        let append = |text: &str| {
            use std::io::Write as _;
            let mut f = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .unwrap();
            f.write_all(text.as_bytes()).unwrap();
        };
        append("not json\n");
        append(&fresh.repeat((COMPACT_SIZE_BYTES as usize / fresh.len()) + 10));

        maybe_compact(&path);
        let body = std::fs::read_to_string(&path).unwrap();
        assert!(
            body.starts_with("not json\n"),
            "rewrote a ledger with nothing to drop"
        );

        append("{\"ts\":\"2020-01-01T00:00:00Z\"}\n");
        append(&fresh.repeat((COMPACT_GROWTH_BYTES as usize / fresh.len()) + 10));
        maybe_compact(&path);
        let body = std::fs::read_to_string(&path).unwrap();
        assert!(!body.contains("not json") && !body.contains("2020-01-01"));
    }

    /// An unwritable ledger warns once, not on every turn, and a write that
    /// works again re-arms the warning for the next outage.
    #[test]
    fn failed_append_warns_once_per_outage() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("not_a_dir");
        std::fs::write(&blocker, "").unwrap();
        let path = blocker.join("savings_events.jsonl");
        let failing = || {
            failing_paths()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&path)
        };

        assert!(!record_savings_event(ev(1000, 600, "t", &path)));
        assert!(failing());
        let err = std::io::Error::other("still unwritable");
        assert!(!warn_append_failure(&path, &err), "a repeat must not warn");

        std::fs::remove_file(&blocker).unwrap();
        std::fs::create_dir(&blocker).unwrap();
        assert!(record_savings_event(ev(1000, 600, "t", &path)));
        assert!(!failing());
        assert!(warn_append_failure(&path, &err), "a new outage warns again");
    }

    #[test]
    fn record_from_forwarded_reconstructs_the_pre_compression_original() {
        // A real 40% reduction: 1000 original -> 600 forwarded, 400 saved.
        // Passing the forwarded count as `before` would report 400/600 = ~67%.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("savings_events.jsonl");
        assert!(record_savings_event(SavingsEvent {
            tokens_before: 600 + 400,
            tokens_after: 600,
            client: Some("c"),
            path: Some(&path),
            ..Default::default()
        }));
        let report = aggregate_savings(Some(&path), None, DEFAULT_RETENTION_DAYS);
        assert_eq!(report.lifetime["tokens_saved"], json!(400));
        // `before` is the original, so the reduction percent is 400/1000 = 40%,
        // not 400/600.
        assert_eq!(report.lifetime["tokens_before"], json!(1000));
    }

    #[test]
    fn record_from_forwarded_ignores_a_non_saving_request() {
        assert!(!record_from_forwarded(600, 0, Some("m"), None));
        assert!(!record_from_forwarded(600, -5, Some("m"), None));
    }

    /// The new-input rate pairs compression savings with the input that newly
    /// entered context, and hears from every turn that billed new input — a
    /// 0-saved turn included — while `calls` and `savings_percent` still count
    /// saving turns only. Deferral stays out of the numerator.
    #[test]
    fn new_input_rate_counts_turns_that_saved_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("savings_events.jsonl");
        // 100 saved (20 of it deferral) against 80 new input…
        assert!(record_savings_event(SavingsEvent {
            new_input_tokens: Some(80),
            deferred_tokens: 20,
            ..ev(1_000, 900, "c", &path)
        }));
        // …then a turn that saved nothing but billed 9,840 new tokens.
        assert!(record_savings_event(SavingsEvent {
            new_input_tokens: Some(9_840),
            ..ev(5_000, 5_000, "c", &path)
        }));
        // No cache breakdown: no new-input fields, so a zero saving is skipped.
        assert!(!record_savings_event(ev(5_000, 5_000, "c", &path)));

        let lines: Vec<Value> = std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(
            (&lines[0]["new_input"], &lines[0]["deferred"]),
            (&json!(80), &json!(20))
        );
        assert_eq!(lines[1]["saved"], json!(0));

        let report = aggregate_savings(Some(&path), None, DEFAULT_RETENTION_DAYS);
        let life = &report.lifetime;
        assert_eq!(life["calls"], json!(1));
        assert_eq!(life["tokens_before"], json!(1_000));
        assert_eq!(life["new_input_tokens"], json!(9_920));
        // 80 compression-saved / (9,920 + 80) = 0.8%.
        assert_eq!(life["new_input_savings_percent"], json!(0.8));
    }

    /// Deferral dollars are reported apart from compression, and overhead is
    /// netted off — including a row that carries only overhead, which is a
    /// charge, not a saving turn.
    #[test]
    fn deferral_and_overhead_split_out_of_the_gross() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("savings_events.jsonl");
        assert!(record_savings_event(SavingsEvent {
            cost_usd: Some(0.010),
            deferred_tokens: 300,
            deferred_cost_usd: 0.004,
            overhead_tokens: 50,
            overhead_usd: 0.001,
            ..ev(1_000, 500, "c", &path)
        }));
        assert!(record_savings_event(SavingsEvent {
            cost_usd: Some(0.0),
            overhead_tokens: 200,
            overhead_usd: 0.002,
            ..ev(0, 0, "proxy", &path)
        }));

        let life = &aggregate_savings(Some(&path), None, DEFAULT_RETENTION_DAYS).lifetime;
        assert_eq!(life["calls"], json!(1));
        assert_eq!(life["tokens_saved"], json!(500));
        assert_eq!(life["deferred_tokens"], json!(300));
        assert_eq!(life["overhead_tokens"], json!(250));
        let usd = |k: &str| life[k].as_f64().unwrap();
        assert!((usd("cost_usd") - 0.010).abs() < 1e-9);
        assert!((usd("deferred_cost_usd") - 0.004).abs() < 1e-9);
        assert!((usd("overhead_usd") - 0.003).abs() < 1e-9);
        assert!((usd("net_cost_usd") - 0.007).abs() < 1e-9);
    }

    /// Meter figures sum only over rows that carry one, and the window says
    /// from when: a dollar-only row from before the meter fields must not
    /// read as a zero-meter saving.
    #[test]
    fn meter_totals_count_from_the_first_metered_row() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("savings_events.jsonl");
        let now = Utc::now();
        assert!(record_savings_event(SavingsEvent {
            cost_usd: Some(0.5),
            timestamp: Some(now - Duration::days(3)),
            ..ev(1_000, 0, "c", &path)
        }));
        assert!(record_savings_event(SavingsEvent {
            cost_usd: Some(0.01),
            meter_pct: Some(0.30),
            deferred_tokens: 100,
            deferred_meter_pct: 0.02,
            overhead_tokens: 10,
            overhead_usd: 0.001,
            overhead_meter_pct: 0.05,
            timestamp: Some(now - Duration::hours(1)),
            ..ev(1_000, 500, "c", &path)
        }));

        let life = &aggregate_savings(Some(&path), Some(now), DEFAULT_RETENTION_DAYS).lifetime;
        assert_eq!(life["calls"], json!(2));
        let pct = |k: &str| life[k].as_f64().unwrap();
        assert!((pct("meter_pct") - 0.30).abs() < 1e-9);
        assert!((pct("deferred_meter_pct") - 0.02).abs() < 1e-9);
        assert!((pct("net_meter_pct") - 0.25).abs() < 1e-9);
        let since = life["meter_since"].as_str().unwrap();
        assert!(
            parse_timestamp(since).unwrap() > now - Duration::hours(2),
            "{since}"
        );
    }

    #[test]
    fn api_key_rows_count_in_dollars_and_stay_off_the_meter() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("savings_events.jsonl");
        let now = Utc::now();
        assert!(record_savings_event(SavingsEvent {
            meter_pct: Some(0.30),
            timestamp: Some(now - Duration::hours(1)),
            ..ev(1_000, 500, "c", &path)
        }));
        assert!(record_savings_event(SavingsEvent {
            cost_usd: Some(0.40),
            meter_pct: Some(0.20),
            overhead_tokens: 10,
            overhead_usd: 0.05,
            pays_per_token: true,
            timestamp: Some(now - Duration::hours(1)),
            ..ev(1_000, 200, "c", &path)
        }));
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.matches("\"billing\":\"api\"").count(), 1, "{text}");

        let life = &aggregate_savings(Some(&path), Some(now), DEFAULT_RETENTION_DAYS).lifetime;
        assert!((life["meter_pct"].as_f64().unwrap() - 0.30).abs() < 1e-9);
        let api = &life["api"];
        assert_eq!(api["calls"], json!(1));
        assert_eq!(api["tokens_saved"], json!(800));
        assert!((api["net_cost_usd"].as_f64().unwrap() - 0.35).abs() < 1e-9);
    }

    #[test]
    fn request_scoped_cost_and_basis_are_written_verbatim() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("savings_events.jsonl");
        assert!(record_savings_event(SavingsEvent {
            tokens_before: 1_000,
            tokens_after: 0,
            model: Some("claude-opus-5"),
            cost_usd: Some(0.0015),
            cost_basis: Some("cache_read"),
            path: Some(&path),
            ..Default::default()
        }));

        let line: Value =
            serde_json::from_str(std::fs::read_to_string(path).unwrap().trim()).unwrap();
        assert_eq!(line["cost_usd"], json!(0.0015));
        assert_eq!(line["cost_basis"], json!("cache_read"));
    }

    #[test]
    fn retention_is_capped_even_when_caller_asks_for_more() {
        // 0 means "use the cap", not "unbounded"; a large ask is clamped.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let now = Utc.with_ymd_and_hms(2026, 6, 17, 12, 0, 0).unwrap();
        record_savings_event(SavingsEvent {
            tokens_before: 1000,
            tokens_after: 500,
            client: Some("c"),
            timestamp: Some(now - Duration::days(90)),
            path: Some(&path),
            ..Default::default()
        });
        for asked in [0, 365, MAX_RETENTION_DAYS] {
            let report = aggregate_savings(Some(&path), Some(now), asked);
            assert_eq!(
                report.lifetime["tokens_saved"],
                json!(0),
                "a 90-day-old event must fall outside the capped window (asked {asked})"
            );
        }
    }

    #[test]
    fn unknown_model_uses_blended_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("savings_events.jsonl");
        assert!(record_savings_event(ev(1000, 400, "c", &path)));
        let report = aggregate_savings(Some(&path), None, DEFAULT_RETENTION_DAYS);
        assert_eq!(report.lifetime["tokens_saved"], json!(600));
        let expected = round_half_even(600.0 * DEFAULT_FALLBACK_INPUT_COST_PER_TOKEN, 6);
        assert_eq!(report.lifetime["cost_usd"].as_f64().unwrap(), expected);
        assert!(
            report
                .by_model
                .iter()
                .any(|r| r["model"] == json!("unknown"))
        );
    }

    #[test]
    fn estimate_cost_unknown_short_circuits_to_fallback() {
        assert!((estimate_cost_usd("unknown", 1000, 1e-6) - 0.001).abs() < 1e-12);
        assert_eq!(
            estimate_cost_usd(UNKNOWN, 0, DEFAULT_FALLBACK_INPUT_COST_PER_TOKEN),
            0.0
        );
    }

    #[test]
    fn explicit_cost_is_honored() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        record_savings_event(SavingsEvent {
            tokens_before: 100,
            tokens_after: 10,
            model: Some("x"),
            client: Some("c"),
            cost_usd: Some(1.25),
            path: Some(&path),
            ..Default::default()
        });
        let report = aggregate_savings(Some(&path), None, DEFAULT_RETENTION_DAYS);
        assert_eq!(report.lifetime["cost_usd"].as_f64().unwrap(), 1.25);
    }

    #[test]
    fn zero_or_negative_savings_not_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        assert!(!record_savings_event(ev(100, 100, "c", &path)));
        assert!(!record_savings_event(ev(50, 80, "c", &path)));
        assert_eq!(
            aggregate_savings(Some(&path), None, DEFAULT_RETENTION_DAYS).lifetime["calls"],
            json!(0)
        );
    }

    #[test]
    fn breakdowns_aggregate_by_dimension() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        record_savings_event(ev(1000, 300, "claude-code", &path));
        record_savings_event(ev(500, 200, "claude-code", &path));
        record_savings_event(SavingsEvent {
            tokens_before: 2000,
            tokens_after: 600,
            model: Some("gpt"),
            client: Some("proxy"),
            cost_usd: Some(0.5),
            path: Some(&path),
            ..Default::default()
        });
        let report = aggregate_savings(Some(&path), None, DEFAULT_RETENTION_DAYS);
        let clients: std::collections::HashMap<String, &Value> = report
            .by_client
            .iter()
            .map(|r| (r["client"].as_str().unwrap().to_string(), r))
            .collect();
        assert_eq!(clients["claude-code"]["calls"], json!(2));
        assert_eq!(clients["proxy"]["tokens_saved"], json!(1400));
    }

    #[test]
    fn windows_today_week_alltime() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let now = Utc.with_ymd_and_hms(2026, 6, 17, 12, 0, 0).unwrap();
        let mk = |before, after, ts| SavingsEvent {
            tokens_before: before,
            tokens_after: after,
            client: Some("c"),
            timestamp: Some(ts),
            path: Some(&path),
            ..Default::default()
        };
        record_savings_event(mk(1000, 500, now));
        record_savings_event(mk(1000, 600, now - Duration::days(3)));
        record_savings_event(mk(1000, 700, now - Duration::days(30)));
        let report = aggregate_savings(Some(&path), Some(now), DEFAULT_RETENTION_DAYS);
        assert_eq!(report.windows["today"]["tokens_saved"], json!(500));
        assert_eq!(report.windows["last_7_days"]["tokens_saved"], json!(900));
        // The 30-day-old event sits exactly on the retention cutoff, which is
        // inclusive (`parsed < cutoff` is what gets dropped), so all three count.
        assert_eq!(report.windows["last_30_days"]["tokens_saved"], json!(1200));
        assert_eq!(report.windows["last_30_days"]["calls"], json!(3));
    }

    #[test]
    fn retention_excludes_old_events() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let now = Utc.with_ymd_and_hms(2026, 6, 17, 12, 0, 0).unwrap();
        record_savings_event(SavingsEvent {
            tokens_before: 1000,
            tokens_after: 500,
            client: Some("c"),
            timestamp: Some(now),
            path: Some(&path),
            ..Default::default()
        });
        record_savings_event(SavingsEvent {
            tokens_before: 1000,
            tokens_after: 500,
            client: Some("c"),
            timestamp: Some(now - Duration::days(400)),
            path: Some(&path),
            ..Default::default()
        });
        let report = aggregate_savings(Some(&path), Some(now), 365);
        assert_eq!(report.lifetime["calls"], json!(1));
    }

    #[test]
    fn appends_survive_restart_and_corrupt_lines_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        for _ in 0..5 {
            record_savings_event(ev(100, 10, "c", &path));
        }
        // aggregate reads purely from disk — proves durability.
        let report = aggregate_savings(Some(&path), None, DEFAULT_RETENTION_DAYS);
        assert_eq!(report.lifetime["calls"], json!(5));
        assert_eq!(report.lifetime["tokens_saved"], json!(450));

        // Corrupt trailing content is skipped.
        {
            let mut f = OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(b"not json\n\n").unwrap();
        }
        let report = aggregate_savings(Some(&path), None, DEFAULT_RETENTION_DAYS);
        assert_eq!(report.lifetime["calls"], json!(5));
    }
}
