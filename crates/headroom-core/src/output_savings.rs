//! Counterfactual estimation of output-token reduction (Rust port of
//! `headroom/proxy/output_savings.py`).
//!
//! Output-token savings are counterfactual: we observe the shaped output but
//! never the unshaped one. This module keeps the estimate honest by separating
//! three tiers — an offline synthetic-control baseline ("estimated"), an A/B
//! holdout difference ("measured"), and echo-ratio direct-waste (no
//! counterfactual). Stratification uses only request-time features.
//!
//! Deviation: Python's `process_is_stateless()` also honours a settable process
//! global; Rust checks only the `HEADROOM_STATELESS` env var for the flush
//! guard (the proxy sets that env for stateless deploys).

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Distinct conversations each arm of a stratum needs before the holdout
/// difference counts as measured (upstream `53631adb`).
pub const MEASURED_MIN_CLUSTERS: usize = 5;

/// [`MEASURED_MIN_CLUSTERS`] decides whether a stratum is a sample at all.
/// The gates below decide something stricter: whether the measurement has
/// earned the headline slot away from the baseline estimate (upstream
/// `2a12e035`). Conversations per arm a stratum needs to count toward the
/// headline. The band is computed per request, so it reads one long
/// conversation as many draws; only capped cluster ids are stored, so a
/// cluster-robust band cannot be computed, and this floor stands in for it.
/// Must stay at or below [`CLUSTER_CAP`].
pub const MEASURED_SUPERSEDE_MIN_CLUSTERS: usize = 30;

/// Share of the conversation-labelled treatment requests the measured strata
/// must cover. Below it the holdout describes a corner of the traffic.
pub const MEASURED_MIN_COVERAGE: f64 = 0.5;

/// ...and the 95% band must be at least this tight, in percentage points.
pub const MEASURED_MAX_CI_HALF_WIDTH_PCT: f64 = 10.0;

/// Cluster tracking saturates here: the count is only compared against
/// [`MEASURED_MIN_CLUSTERS`], and the ledger is rewritten every 25 requests.
const CLUSTER_CAP: usize = 32;

/// Coarse input-token bucket boundaries (tokens).
const INPUT_BUCKETS: [i64; 4] = [2_000, 8_000, 32_000, 128_000];

/// Map an input-token count to a coarse bucket label.
pub fn input_bucket(input_tokens: i64) -> &'static str {
    if input_tokens < INPUT_BUCKETS[0] {
        "xs"
    } else if input_tokens < INPUT_BUCKETS[1] {
        "s"
    } else if input_tokens < INPUT_BUCKETS[2] {
        "m"
    } else if input_tokens < INPUT_BUCKETS[3] {
        "l"
    } else {
        "xl"
    }
}

/// Collapse a model id to a coarse family for stratification.
pub fn model_family(model: &str) -> &'static str {
    let m = model.to_lowercase();
    for fam in [
        "opus", "sonnet", "haiku", "fable", "mythos", "gpt", "gemini",
    ] {
        if m.contains(fam) {
            return fam;
        }
    }
    "other"
}

/// Build a stratum key from request features observable BEFORE the response.
/// Order is most→least specific so [`BaselineModel::lookup`] can back off.
pub fn stratum_key(turn_kind: &str, input_tokens: i64, model: &str, has_tools: bool) -> String {
    format!(
        "{}|{}|{}|{}",
        model_family(model),
        turn_kind,
        input_bucket(input_tokens),
        if has_tools { "tools" } else { "notools" }
    )
}

/// Derive a conversation-stable key (model + first user message text) for
/// holdout assignment.
///
/// Every text block of the first user message feeds the seed, in full. The
/// seed used to be the first 512 characters of the first block, and agent
/// clients open a conversation with injected context (CLAUDE.md, IDE state,
/// memory digests) that is identical across a project's conversations and far
/// longer than that, so whole populations shared one key. The assignment is
/// deterministic, so one key is one arm for good: upstream measured fable at
/// 22,222 treatment requests against 1 control that way. User turns are never
/// compressed, so the first message stays fixed for the conversation.
pub fn conversation_key_from_body(body: &serde_json::Value) -> String {
    let model = body
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let mut seed = model;
    if let Some(msgs) = body.get("messages").and_then(|v| v.as_array()) {
        for msg in msgs {
            if msg.get("role").and_then(|v| v.as_str()) != Some("user") {
                continue;
            }
            match msg.get("content") {
                Some(serde_json::Value::String(s)) => {
                    seed.push('\u{0}');
                    seed.push_str(s);
                }
                Some(serde_json::Value::Array(blocks)) => {
                    let mut any_text = false;
                    for block in blocks {
                        if block.get("type").and_then(|v| v.as_str()) == Some("text") {
                            let text = block.get("text").and_then(|v| v.as_str()).unwrap_or("");
                            seed.push('\u{0}');
                            seed.push_str(text);
                            any_text = true;
                        }
                    }
                    // A message with no text block still contributes its separator.
                    if !any_text {
                        seed.push('\u{0}');
                    }
                }
                _ => {}
            }
            break;
        }
    }
    let digest = Sha256::digest(seed.as_bytes());
    hex::encode(digest)
}

/// Deterministically assign a conversation to `treatment` or `control`.
/// `holdout_fraction` in [0, 1] is the share routed to `control`.
pub fn assign_arm(conversation_key: &str, holdout_fraction: f64) -> &'static str {
    if holdout_fraction <= 0.0 {
        return "treatment";
    }
    if holdout_fraction >= 1.0 {
        return "control";
    }
    let digest = hex::encode(Sha256::digest(format!("arm:{conversation_key}").as_bytes()));
    let first8 = u32::from_str_radix(&digest[..8], 16).unwrap_or(0);
    let frac = first8 as f64 / 0xFFFF_FFFFu32 as f64;
    if frac < holdout_fraction {
        "control"
    } else {
        "treatment"
    }
}

/// Running count / sum / sum-of-squares for online mean & variance.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Accum {
    #[serde(default)]
    pub n: i64,
    #[serde(default)]
    pub sum: f64,
    #[serde(default)]
    pub sumsq: f64,
    /// Distinct conversations behind the qualified observations, saturating
    /// at [`CLUSTER_CAP`]. Empty on a ledger written before they were tracked.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub clusters: BTreeSet<String>,
    /// Count / sum / sum-of-squares over observations that carried a
    /// conversation. The holdout reads only these, so legacy requests with no
    /// provenance never ride into a measurement on five fresh conversations.
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub qn: i64,
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub qsum: f64,
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub qsumsq: f64,
}

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

fn is_zero_f64(v: &f64) -> bool {
    *v == 0.0
}

impl Accum {
    pub fn add(&mut self, x: f64) {
        self.add_in(x, None);
    }

    /// [`Self::add`], also counting `cluster` (the conversation) when known.
    pub fn add_in(&mut self, x: f64, cluster: Option<&str>) {
        self.n += 1;
        self.sum += x;
        self.sumsq += x * x;
        let Some(cluster) = cluster else {
            return;
        };
        self.qn += 1;
        self.qsum += x;
        self.qsumsq += x * x;
        if self.clusters.len() < CLUSTER_CAP {
            self.clusters.insert(cluster.to_string());
        }
    }

    /// Mean over the conversation-qualified observations only.
    pub fn qmean(&self) -> f64 {
        if self.qn != 0 {
            self.qsum / self.qn as f64
        } else {
            0.0
        }
    }

    /// Sample variance over the conversation-qualified observations only.
    pub fn qvar(&self) -> f64 {
        if self.qn < 2 {
            return 0.0;
        }
        let n = self.qn as f64;
        ((self.qsumsq - self.qsum * self.qsum / n) / (n - 1.0)).max(0.0)
    }

    pub fn mean(&self) -> f64 {
        if self.n != 0 {
            self.sum / self.n as f64
        } else {
            0.0
        }
    }

    /// Sample (unbiased) variance; 0 when fewer than 2 observations.
    pub fn var(&self) -> f64 {
        if self.n < 2 {
            return 0.0;
        }
        let n = self.n as f64;
        ((self.sumsq - self.sum * self.sum / n) / (n - 1.0)).max(0.0)
    }

    /// Fold another accumulator's observations in (element-wise addition).
    pub fn merge(&mut self, other: &Accum) {
        self.n += other.n;
        self.sum += other.sum;
        self.sumsq += other.sumsq;
        self.qn += other.qn;
        self.qsum += other.qsum;
        self.qsumsq += other.qsumsq;
        for c in &other.clusters {
            if self.clusters.len() >= CLUSTER_CAP {
                break;
            }
            self.clusters.insert(c.clone());
        }
    }
}

/// Per-stratum baseline of unshaped output tokens (the synthetic control).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BaselineModel {
    #[serde(default)]
    pub strata: HashMap<String, Accum>,
    #[serde(default)]
    pub glob: Accum,
}

impl BaselineModel {
    pub fn observe(&mut self, key: &str, output_tokens: i64) {
        self.strata
            .entry(key.to_string())
            .or_default()
            .add(output_tokens as f64);
        self.glob.add(output_tokens as f64);
    }

    pub fn merge(&mut self, other: &BaselineModel) {
        for (key, acc) in &other.strata {
            self.strata.entry(key.clone()).or_default().merge(acc);
        }
        self.glob.merge(&other.glob);
    }

    /// Return `(mean, var, n)` for `key` with hierarchical back-off: trim
    /// trailing stratum fields and pool every observed stratum under the
    /// shorter prefix. `(0.0, 0.0, 0)` when nothing matches; callers read
    /// `n == 0` as no evidence.
    ///
    /// No global-mean last resort (upstream `f8645257`). The baseline is
    /// seeded once from what ran before install, so every model family
    /// adopted later resolved to that one mean: upstream measured 48% of a
    /// real ledger's requests scored that way, producing 74% of its reported
    /// savings.
    pub fn lookup(&self, key: &str) -> (f64, f64, i64) {
        if let Some(acc) = self.strata.get(key)
            && acc.n > 0
        {
            return (acc.mean(), acc.var(), acc.n);
        }
        let mut parts: Vec<&str> = key.split('|').collect();
        while parts.len() > 1 {
            parts.pop();
            let prefix = format!("{}|", parts.join("|"));
            let mut neighbours = Accum::default();
            for (k, a) in &self.strata {
                if a.n > 0 && k.starts_with(&prefix) {
                    neighbours.merge(a);
                }
            }
            if neighbours.n > 0 {
                return (neighbours.mean(), neighbours.var(), neighbours.n);
            }
        }
        (0.0, 0.0, 0)
    }

    pub fn total_samples(&self) -> i64 {
        self.glob.n
    }
}

/// Benchmark-derived reduction factors, consulted ONLY when a deployment has
/// neither a holdout nor a learned baseline.
///
/// THIS TABLE SHIPS EMPTY, AND THAT IS THE INTENDED BEHAVIOUR. Headroom can
/// apply verbosity steering out of the box; what it cannot do out of the box
/// is say HOW MUCH it saved without measuring your own traffic, because a
/// credible factor is not a constant: it depends on the model family, the
/// shape of the turn, and the exact steering text. An empty table means
/// [`SavingsLedger::estimate_from_model`] returns `None` for every level, so
/// an unmeasured level shows nothing rather than a guess. A dash is the
/// correct rendering of "not measured"; an invented constant is not.
///
/// Two ways to populate it, in order of strength:
///
/// 1. Run a holdout. [`SavingsLedger::estimate_from_holdout`] measures YOUR
///    traffic and outranks anything here. This is the honest answer and it
///    needs no factor table at all.
/// 2. Register factors from a benchmark via [`register_modelled_factors`].
///    An extension that has done the measurement can install them at startup.
static MODELLED_REDUCTION: OnceLock<Mutex<HashMap<i32, (f64, f64)>>> = OnceLock::new();

fn modelled_table() -> &'static Mutex<HashMap<i32, (f64, f64)>> {
    MODELLED_REDUCTION.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Install benchmark-derived reduction factors for one verbosity level.
///
/// Extension seam. `conservative` and `optimistic` are fractions in `(0, 1)`
/// — the low and high ends of the measured reduction, where the low end
/// becomes the headline so the number under-reports rather than flatters.
///
/// Registering a level twice replaces it. Values outside `(0, 1)` are
/// rejected: the estimator inverts them as `r/(1-r)`, which is nonsense at 0
/// and divides by zero at 1.
pub fn register_modelled_factors(
    level: i32,
    conservative: f64,
    optimistic: f64,
) -> Result<(), String> {
    if !(0.0 < conservative && conservative < 1.0 && 0.0 < optimistic && optimistic < 1.0) {
        return Err(format!(
            "reduction factors must lie in (0, 1); got ({conservative}, {optimistic})"
        ));
    }
    if conservative > optimistic {
        return Err(format!(
            "conservative factor {conservative} exceeds optimistic {optimistic}"
        ));
    }
    modelled_table()
        .lock()
        .unwrap()
        .insert(level, (conservative, optimistic));
    Ok(())
}

/// Clear all registered modelled factors. Test-only: the table is
/// process-global and the test runner is multi-threaded.
#[cfg(test)]
fn clear_modelled_factors() {
    modelled_table().lock().unwrap().clear();
}

/// Result of an estimation pass.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavingsEstimate {
    pub tokens_saved: f64,
    pub baseline_tokens: f64,
    pub pct: f64,
    pub ci_low_pct: f64,
    pub ci_high_pct: f64,
    pub n_requests: i64,
    /// "measured" (A/B holdout) > "estimated" (synthetic control) >
    /// "modelled" (benchmark factor — not this deployment's traffic).
    pub kind: String,
}

/// Accumulates shaped (treatment) and unshaped (control) observations and
/// produces honest reduction estimates.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SavingsLedger {
    #[serde(default)]
    pub baseline: BaselineModel,
    #[serde(default)]
    pub treatment: HashMap<String, Accum>,
    #[serde(default)]
    pub control: HashMap<String, Accum>,
    /// Marks arms accumulated under the shaped-only recording rule (see
    /// [`SavingsRecorder::record_from_labels`]). Absent = written before that
    /// rule, so the arms may hold unshaped observations (upstream `074f0ae9`).
    #[serde(default)]
    pub shaped_only: bool,
}

impl SavingsLedger {
    pub fn record(&mut self, arm: &str, key: &str, output_tokens: i64, conversation: Option<&str>) {
        let target = if arm == "treatment" {
            &mut self.treatment
        } else {
            &mut self.control
        };
        target
            .entry(key.to_string())
            .or_default()
            .add_in(output_tokens as f64, conversation);
    }

    /// Synthetic-control estimate: treatment output vs. offline baseline.
    pub fn estimate_from_baseline(&self) -> SavingsEstimate {
        let mut total_saved = 0.0;
        let mut total_baseline = 0.0;
        let mut var = 0.0;
        let mut n_requests = 0i64;
        for (key, acc) in &self.treatment {
            if acc.n == 0 {
                continue;
            }
            let (mu, mu_var, m) = self.baseline.lookup(key);
            if m == 0 {
                continue;
            }
            let n = acc.n;
            n_requests += n;
            total_saved += n as f64 * (mu - acc.mean());
            total_baseline += n as f64 * mu;
            var += n as f64 * acc.var();
            var += (n as f64 * n as f64) * (mu_var / m as f64);
        }
        Self::finalize(total_saved, total_baseline, var, n_requests, "estimated")
    }

    /// A/B measurement: per-stratum control mean minus treatment mean. `None`
    /// when no stratum has conversation-labelled data in both arms from at
    /// least [`MEASURED_MIN_CLUSTERS`] distinct conversations each.
    ///
    /// Assignment is per conversation, so one conversation's requests are one
    /// draw; the variance below divides by the request count and would read a
    /// single 2,500-request session as a precise measurement. Thin strata are
    /// excluded rather than down-weighted (upstream `53631adb`).
    pub fn estimate_from_holdout(&self) -> Option<SavingsEstimate> {
        self.estimate_from_holdout_min(MEASURED_MIN_CLUSTERS)
    }

    /// [`Self::estimate_from_holdout`] with a stricter per-arm cluster floor.
    fn estimate_from_holdout_min(&self, min_clusters: usize) -> Option<SavingsEstimate> {
        let mut total_saved = 0.0;
        let mut total_baseline = 0.0;
        let mut var = 0.0;
        let mut n_requests = 0i64;
        let mut contributing = 0;
        for (key, t) in &self.treatment {
            let Some(c) = self.control.get(key) else {
                continue;
            };
            if c.qn == 0 || t.qn == 0 {
                continue;
            }
            if c.clusters.len() < min_clusters || t.clusters.len() < min_clusters {
                continue;
            }
            contributing += 1;
            let n = t.qn;
            n_requests += n;
            let delta = c.qmean() - t.qmean();
            total_saved += n as f64 * delta;
            total_baseline += n as f64 * c.qmean();
            var += (n as f64 * n as f64) * (c.qvar() / c.qn as f64 + t.qvar() / t.qn as f64);
        }
        if contributing == 0 {
            return None;
        }
        Some(Self::finalize(
            total_saved,
            total_baseline,
            var,
            n_requests,
            "measured",
        ))
    }

    fn finalize(
        total_saved: f64,
        total_baseline: f64,
        var: f64,
        n_requests: i64,
        kind: &str,
    ) -> SavingsEstimate {
        let pct = if total_baseline > 0.0 {
            total_saved / total_baseline * 100.0
        } else {
            0.0
        };
        let se = var.sqrt();
        let lo = total_saved - 1.96 * se;
        let hi = total_saved + 1.96 * se;
        let (ci_low, ci_high) = if total_baseline > 0.0 {
            (lo / total_baseline * 100.0, hi / total_baseline * 100.0)
        } else {
            (0.0, 0.0)
        };
        SavingsEstimate {
            tokens_saved: total_saved,
            baseline_tokens: total_baseline,
            pct,
            ci_low_pct: ci_low,
            ci_high_pct: ci_high,
            n_requests,
            kind: kind.to_string(),
        }
    }

    /// Prefer the measured A/B number; fall back to the baseline estimate.
    /// Existing callers stay on this: without a level there is no modelled
    /// fallback, which keeps every existing caller honest.
    pub fn best_estimate(&self) -> SavingsEstimate {
        self.best_estimate_with_level(None)
    }

    /// Weakest tier: apply a benchmark factor to observed treatment output.
    ///
    /// Used only when this deployment has produced no counterfactual of its
    /// own. Returns `None` for a level that was never benchmarked, so an
    /// unmeasured level shows nothing rather than a guess.
    ///
    /// The arithmetic is the part worth getting right. Observed output is
    /// already POST-shaping, so the saving is not `observed x r`. If the
    /// unshaped response would have been `U` and we observed `O = U(1-r)`,
    /// then `saved = U - O = O * r/(1-r)`. At r=0.20 that is 0.25 of
    /// observed, not 0.20 — the naive form understates, and by more as r
    /// grows.
    pub fn estimate_from_model(&self, level: i32) -> Option<SavingsEstimate> {
        let (lo_r, hi_r) = modelled_table().lock().unwrap().get(&level).copied()?;
        let mut observed = 0.0;
        let mut n_requests = 0i64;
        for acc in self.treatment.values() {
            if acc.n == 0 {
                continue;
            }
            observed += acc.n as f64 * acc.mean();
            n_requests += acc.n;
        }
        if n_requests == 0 || observed <= 0.0 {
            return None;
        }
        let saved_for = |r: f64| observed * r / (1.0 - r);
        let saved = saved_for(lo_r);
        let baseline = observed + saved;
        // The band is the spread between the two benchmarked models, NOT a
        // sampling CI — there is no sample here. Callers must not label it
        // "95% CI".
        let lo_pct = lo_r * 100.0;
        let hi_pct = hi_r * 100.0;
        Some(SavingsEstimate {
            tokens_saved: saved,
            baseline_tokens: baseline,
            pct: lo_pct,
            ci_low_pct: lo_pct,
            ci_high_pct: hi_pct,
            n_requests,
            kind: "modelled".to_string(),
        })
    }

    /// Strongest believable tier: measured > estimated > modelled.
    ///
    /// `level` enables the modelled fallback; without it the behaviour is
    /// unchanged from before, which keeps every existing caller honest.
    ///
    /// Upstream `2a12e035`: a holdout arm fills slowly, and on the bare
    /// cluster gate a handful of stale control conversations once reported a
    /// -1439.9% reduction. The measured number displaces the baseline only
    /// when every stratum it uses holds [`MEASURED_SUPERSEDE_MIN_CLUSTERS`]
    /// conversations per arm, those strata cover [`MEASURED_MIN_COVERAGE`] of
    /// the labelled treatment requests, and its band is within
    /// [`MEASURED_MAX_CI_HALF_WIDTH_PCT`]. With no baseline, the bare-gate
    /// measurement still reports, since it displaces nothing, but only while
    /// it covers the traffic.
    pub fn best_estimate_with_level(&self, level: Option<i32>) -> SavingsEstimate {
        self.select_tier(level).0
    }

    /// [`Self::best_estimate_with_level`], plus the cluster gate the measured
    /// tier used: `Some(min_clusters)` for a measured estimate, `None` for
    /// any other tier. A per-request booking needs it to tell whether the
    /// request's own stratum is part of the measurement, since the headline
    /// leaves out strata that are not.
    pub fn select_tier(&self, level: Option<i32>) -> (SavingsEstimate, Option<usize>) {
        let labelled: i64 = self.treatment.values().map(|t| t.qn).sum();
        let covers =
            |m: &SavingsEstimate| m.n_requests as f64 >= MEASURED_MIN_COVERAGE * labelled as f64;
        if let Some(measured) = self.estimate_from_holdout_min(MEASURED_SUPERSEDE_MIN_CLUSTERS)
            && (measured.ci_high_pct - measured.ci_low_pct) / 2.0 <= MEASURED_MAX_CI_HALF_WIDTH_PCT
            && covers(&measured)
        {
            return (measured, Some(MEASURED_SUPERSEDE_MIN_CLUSTERS));
        }
        let estimated = self.estimate_from_baseline();
        if estimated.n_requests > 0 {
            return (estimated, None);
        }
        if let Some(measured) = self.estimate_from_holdout()
            && covers(&measured)
        {
            return (measured, Some(MEASURED_MIN_CLUSTERS));
        }
        if let Some(level) = level
            && let Some(modelled) = self.estimate_from_model(level)
        {
            return (modelled, None);
        }
        (estimated, None)
    }

    /// Tokens one request in stratum `key` saved, from that stratum's own A/B:
    /// its control mean minus `output_tokens`, floored at zero.
    ///
    /// `None` when the stratum is not part of the measurement at
    /// `min_clusters`, by the same test [`Self::estimate_from_holdout`]
    /// applies, so a stratum the headline leaves out is never credited.
    pub fn measured_stratum_saving(
        &self,
        key: &str,
        output_tokens: i64,
        min_clusters: usize,
    ) -> Option<i64> {
        let t = self.treatment.get(key)?;
        let c = self.control.get(key)?;
        if c.qn == 0 || t.qn == 0 {
            return None;
        }
        if c.clusters.len() < min_clusters || t.clusters.len() < min_clusters {
            return None;
        }
        Some(((c.qmean() - output_tokens as f64).round_ties_even() as i64).max(0))
    }

    /// Write the ledger, leaving either the old file or the new one behind.
    ///
    /// A plain `write` truncates first, so a crash or a concurrent reader
    /// mid-write sees a half-written file — and `load` treats unparseable JSON
    /// as an empty ledger, so the savings history would silently reset to
    /// zero. Writing to a temporary beside the target and renaming makes the
    /// swap atomic; the pid and process-local sequence in the suffix keep
    /// concurrent writers from sharing a temporary. Same shape as
    /// `subscription::tracker`.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut snapshot = self.clone();
        // `load` marks every ledger it returns, so anything we persist was
        // accumulated under the shaped-only rule; say so for the next reader.
        snapshot.shaped_only = true;
        let json = serde_json::to_string(&snapshot).unwrap_or_else(|_| "{}".to_string());
        static TEMP_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let sequence = TEMP_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp = path.with_extension(format!("tmp.{}.{sequence}", std::process::id()));
        let result = (|| {
            use std::io::Write as _;
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)?;
            file.write_all(json.as_bytes())?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&tmp, path)
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }

    /// Load from disk, returning a fresh empty ledger on missing/corrupt file.
    pub fn load(path: &Path) -> SavingsLedger {
        Self::load_reporting_migration(path).0
    }

    /// [`Self::load`], also saying whether the file predated the shaped-only
    /// rule and was migrated in memory.
    fn load_reporting_migration(path: &Path) -> (SavingsLedger, bool) {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return (SavingsLedger::default(), false);
            }
            Err(error) => {
                tracing::warn!(
                    event = "output_savings_ledger_unreadable",
                    %error,
                    path = %path.display(),
                    "output-savings ledger unreadable; starting empty"
                );
                return (SavingsLedger::default(), false);
            }
        };
        match serde_json::from_str::<SavingsLedger>(&text) {
            Ok(mut ledger) => {
                let migrated = !ledger.shaped_only;
                if migrated {
                    ledger.migrate_to_shaped_only();
                }
                (ledger, migrated)
            }
            Err(error) => {
                tracing::warn!(
                    event = "output_savings_ledger_corrupt",
                    %error,
                    path = %path.display(),
                    "output-savings ledger corrupt; starting empty"
                );
                (SavingsLedger::default(), false)
            }
        }
    }

    /// Bring a ledger written before the shaped-only rule up to it.
    fn migrate_to_shaped_only(&mut self) {
        // Pre-rule arms cannot be told apart from shaped ones
        // entry by entry, so drop them and re-accumulate from
        // live traffic. The offline baseline is kept: it is
        // learned from pre-shaper history, costs real analysis to
        // rebuild, and never held the contaminated quantity
        // anyway (upstream `074f0ae9`).
        let arms = self.treatment.len() + self.control.len();
        if arms > 0 {
            tracing::warn!(
                event = "output_savings_ledger_predates_shaped_only",
                treatment_arms = self.treatment.len(),
                control_arms = self.control.len(),
                "output-savings ledger predates the shaped-only rule; \
                 dropping arms and re-accumulating from live traffic \
                 (baseline kept)",
            );
            self.treatment.clear();
            self.control.clear();
        }
        self.shaped_only = true;
    }
}

// ── Live recording via the transforms_applied label channel ──

const STRATUM_LABEL: &str = "output_shaper:stratum:";
const CONTROL_LABEL: &str = "output_shaper:control:";
const CONVERSATION_LABEL: &str = "output_shaper:conv:";
const CONVERSATION_LABEL_CHARS: usize = 12;
// Emitted by `output_shaper::shape_request` only when it actually changed the
// request, so its presence is the per-request proof that shaping happened.
const SHAPED_LABEL_PREFIX: &str = "output_shaper:verbosity:";

/// The verbosity level a request was shaped at, from its
/// `output_shaper:verbosity:L<n>` label, or `None` if it was not shaped.
fn shaped_level(labels: &[String]) -> Option<i32> {
    labels.iter().find_map(|l| {
        l.strip_prefix(SHAPED_LABEL_PREFIX)?
            .strip_prefix('L')?
            .parse()
            .ok()
    })
}

/// Output tokens one shaped request saved, from its level's benchmark factors.
///
/// `(low, high)` at the conservative and optimistic factor, with the same
/// inversion as [`SavingsLedger::estimate_from_model`]: observed output is
/// already shaped, so `saved = observed * r / (1 - r)`. `(0, 0)` when the
/// request was not shaped or its level has no registered factors.
pub fn modelled_request_savings(labels: &[String], output_tokens: i64) -> (i64, i64) {
    let Some(level) = shaped_level(labels) else {
        return (0, 0);
    };
    if output_tokens <= 0 {
        return (0, 0);
    }
    let Some((lo_r, hi_r)) = modelled_table().lock().unwrap().get(&level).copied() else {
        return (0, 0);
    };
    let saved = |r: f64| (output_tokens as f64 * r / (1.0 - r)).round_ties_even() as i64;
    (saved(lo_r), saved(hi_r))
}

/// Encode (arm, stratum) as a transforms_applied label.
pub fn stratum_label(arm: &str, key: &str) -> String {
    let prefix = if arm == "treatment" {
        STRATUM_LABEL
    } else {
        CONTROL_LABEL
    };
    format!("{prefix}{key}")
}

/// Decode a label into `(arm, stratum)`, or `None` if not one of ours.
pub fn parse_stratum_label(label: &str) -> Option<(&'static str, String)> {
    if let Some(rest) = label.strip_prefix(STRATUM_LABEL) {
        return Some(("treatment", rest.to_string()));
    }
    if let Some(rest) = label.strip_prefix(CONTROL_LABEL) {
        return Some(("control", rest.to_string()));
    }
    None
}

/// Encode the conversation a request belongs to as a label, so the ledger can
/// count distinct conversations per arm. `conversation_key` is already a
/// digest; this only truncates it, so no request content reaches the ledger.
pub fn conversation_label(conversation_key: &str) -> String {
    let short: String = conversation_key
        .chars()
        .take(CONVERSATION_LABEL_CHARS)
        .collect();
    format!("{CONVERSATION_LABEL}{short}")
}

/// Decode a conversation label, or `None` if not one of ours.
pub fn parse_conversation_label(label: &str) -> Option<&str> {
    label.strip_prefix(CONVERSATION_LABEL)
}

fn process_is_stateless() -> bool {
    std::env::var("HEADROOM_STATELESS")
        .map(|v| !v.is_empty())
        .unwrap_or(false)
}

/// In-memory ledger with periodic flush, safe for concurrent requests.
pub struct SavingsRecorder {
    path: PathBuf,
    flush_every: u32,
    state: Mutex<RecorderState>,
}

struct RecorderState {
    ledger: SavingsLedger,
    since_flush: u32,
}

impl SavingsRecorder {
    pub fn new(path: PathBuf, flush_every: u32) -> Self {
        let (ledger, migrated) = SavingsLedger::load_reporting_migration(&path);
        // Write a migrated ledger back once. Otherwise every baseline reload
        // (each /stats poll) migrates the stale file again and repeats the
        // warning (upstream `96e81ac6`).
        if migrated
            && !process_is_stateless()
            && let Err(error) = ledger.save(&path)
        {
            tracing::warn!(
                event = "output_savings_ledger_rewrite_failed",
                %error,
                path = %path.display(),
                "could not rewrite the migrated output-savings ledger"
            );
        }
        Self {
            path,
            flush_every,
            state: Mutex::new(RecorderState {
                ledger,
                since_flush: 0,
            }),
        }
    }

    /// Record one outcome given its transforms_applied labels. Returns `true` if
    /// a shaping label was found and recorded.
    ///
    /// The conversation label may sit either side of the stratum label. A
    /// request without one still records its output tokens; it just does not
    /// advance the stratum's cluster count.
    ///
    /// Treatment additionally requires proof of shaping — an
    /// `output_shaper:verbosity:` label, which the shaper emits only when it
    /// actually changed the request. Without it the request flowed through a
    /// treatment-shaped context but was never steered (level 0, unshaped
    /// channel), and recording it would dilute the estimate toward zero
    /// (upstream `074f0ae9`). Control records regardless.
    pub fn record_from_labels(&self, labels: &[String], output_tokens: i64) -> bool {
        let Some((arm, key)) = labels.iter().find_map(|l| parse_stratum_label(l)) else {
            return false;
        };
        if arm == "treatment" && !labels.iter().any(|l| l.starts_with(SHAPED_LABEL_PREFIX)) {
            return false;
        };
        let conversation = labels.iter().find_map(|l| parse_conversation_label(l));
        let mut st = self.state.lock().unwrap();
        st.ledger.record(arm, &key, output_tokens, conversation);
        st.since_flush += 1;
        if st.since_flush >= self.flush_every {
            self.flush_locked(&mut st);
        }
        true
    }

    /// Per-request output tokens saved as `(low, high)`, for the savings
    /// rollup (upstream `00436a8b`).
    ///
    /// Only a request that was actually shaped saves anything. The treatment
    /// stratum label is attached before shaping is attempted, so it alone
    /// does not prove a request was steered (level 0, a non-array `system`);
    /// as in [`Self::record_from_labels`], only an
    /// `output_shaper:verbosity:L<n>` label does. A holdout (control) request
    /// saved nothing. Zero output means the provider reported no usage, not a
    /// silent reply, so it books nothing either.
    ///
    /// The tier is whatever [`SavingsLedger::select_tier`] picks for the
    /// request's level, so lifetime dollars come from the same tier as the
    /// `/stats` percentage:
    ///
    /// * measured: this stratum's control mean minus the observed output,
    ///   low = high, and 0 for a stratum outside the measurement (the
    ///   headline leaves it out too);
    /// * estimated: the learned baseline for this stratum, low = high (0
    ///   where the stratum has no baseline);
    /// * modelled: the level's benchmark factors, a low-high band.
    ///
    /// With no factors registered the modelled tier never appears.
    ///
    /// Read-only: unlike [`Self::record_from_labels`] it does not mutate the
    /// ledger, so the two compose without double-counting.
    ///
    /// Each end is **clamped at zero here**, which is deliberate and is not
    /// in tension with the rule in [`SavingsLedger::estimate_from_baseline`],
    /// which sums *signed* deltas so that chattier-than-baseline turns pull
    /// the headline down. This feeds the savings tracker, an
    /// accumulate-only surface that floors again at its own boundary.
    pub fn request_savings_range(&self, labels: &[String], output_tokens: i64) -> (i64, i64) {
        if output_tokens <= 0 {
            return (0, 0);
        }
        let Some(level) = shaped_level(labels) else {
            return (0, 0);
        };
        let key = match labels.iter().find_map(|l| parse_stratum_label(l)) {
            Some(("treatment", key)) => Some(key),
            Some(_) => return (0, 0),
            None => None,
        };
        let st = self.state.lock().unwrap();
        let (tier, min_clusters) = st.ledger.select_tier(Some(level));
        match tier.kind.as_str() {
            "modelled" => {
                drop(st);
                modelled_request_savings(labels, output_tokens)
            }
            "measured" => {
                let point = key
                    .zip(min_clusters)
                    .and_then(|(k, m)| st.ledger.measured_stratum_saving(&k, output_tokens, m))
                    .unwrap_or(0);
                (point, point)
            }
            _ => {
                let Some(key) = key else {
                    return (0, 0);
                };
                let (mean, _var, n) = st.ledger.baseline.lookup(&key);
                if n <= 0 {
                    return (0, 0);
                }
                // `round_ties_even` matches Python's `round()`, which is
                // banker's rounding — plain `.round()` would differ on exact .5.
                let point = ((mean - output_tokens as f64).round_ties_even() as i64).max(0);
                (point, point)
            }
        }
    }

    /// Adopt the on-disk baseline (written by `learn --verbosity --apply`) when
    /// it carries samples and differs from ours.
    fn reload_baseline_locked(&self, st: &mut RecorderState) {
        let disk = SavingsLedger::load(&self.path);
        if disk.baseline.total_samples() == 0 {
            return;
        }
        // Compare by serialized content, matching Python's to_dict() != to_dict().
        let disk_json = serde_json::to_string(&disk.baseline).unwrap_or_default();
        let ours_json = serde_json::to_string(&st.ledger.baseline).unwrap_or_default();
        if disk_json != ours_json {
            st.ledger.baseline = disk.baseline;
        }
    }

    fn flush_locked(&self, st: &mut RecorderState) {
        if process_is_stateless() {
            st.since_flush = 0;
            return;
        }
        self.reload_baseline_locked(st);
        if st.ledger.save(&self.path).is_ok() {
            st.since_flush = 0;
        }
    }

    pub fn flush(&self) {
        let mut st = self.state.lock().unwrap();
        self.flush_locked(&mut st);
    }

    pub fn estimate(&self) -> SavingsEstimate {
        self.estimate_with_level(None)
    }

    pub fn estimate_with_level(&self, level: Option<i32>) -> SavingsEstimate {
        let mut st = self.state.lock().unwrap();
        self.reload_baseline_locked(&mut st);
        st.ledger.best_estimate_with_level(level)
    }
}

static RECORDER: OnceLock<SavingsRecorder> = OnceLock::new();

/// Process-wide recorder singleton, rooted at the workspace dir.
pub fn get_recorder() -> &'static SavingsRecorder {
    RECORDER.get_or_init(|| {
        let path = crate::paths::workspace_dir().join("output_savings.json");
        SavingsRecorder::new(path, 25)
    })
}

/// Fraction of the response's n-grams that already appear in the context.
/// Returns 0.0 when the output is shorter than `n`.
pub fn echo_ratio(output_text: &str, context_text: &str, n: usize) -> f64 {
    let out_words: Vec<&str> = output_text.split_whitespace().collect();
    if out_words.len() < n {
        return 0.0;
    }
    let ctx_words: Vec<&str> = context_text.split_whitespace().collect();
    let ctx_grams: std::collections::HashSet<String> = if ctx_words.len() >= n {
        (0..=ctx_words.len() - n)
            .map(|i| ctx_words[i..i + n].join(" "))
            .collect()
    } else {
        std::collections::HashSet::new()
    };
    if ctx_grams.is_empty() {
        return 0.0;
    }
    let out_grams: Vec<String> = (0..=out_words.len() - n)
        .map(|i| out_words[i..i + n].join(" "))
        .collect();
    if out_grams.is_empty() {
        return 0.0;
    }
    let hits = out_grams.iter().filter(|g| ctx_grams.contains(*g)).count();
    hits as f64 / out_grams.len() as f64
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn input_bucket_boundaries() {
        assert_eq!(input_bucket(0), "xs");
        assert_eq!(input_bucket(1_999), "xs");
        assert_eq!(input_bucket(2_000), "s");
        assert_eq!(input_bucket(8_000), "m");
        assert_eq!(input_bucket(32_000), "l");
        assert_eq!(input_bucket(128_000), "xl");
    }

    #[test]
    fn model_family_matching() {
        assert_eq!(model_family("claude-opus-4-1"), "opus");
        assert_eq!(model_family("claude-3-5-sonnet"), "sonnet");
        assert_eq!(model_family("gpt-4o"), "gpt");
        assert_eq!(model_family("gemini-2.5-pro"), "gemini");
        assert_eq!(model_family("mystery-model"), "other");
    }

    #[test]
    fn stratum_key_order() {
        let k = stratum_key("continuation", 5000, "claude-sonnet-4", true);
        assert_eq!(k, "sonnet|continuation|s|tools");
    }

    #[test]
    fn accum_mean_var_merge() {
        let mut a = Accum::default();
        for x in [2.0, 4.0, 6.0] {
            a.add(x);
        }
        assert!((a.mean() - 4.0).abs() < 1e-9);
        assert!((a.var() - 4.0).abs() < 1e-9); // sample var of 2,4,6 = 4
        let mut b = Accum::default();
        b.add(8.0);
        a.merge(&b);
        assert_eq!(a.n, 4);
        assert!((a.sum - 20.0).abs() < 1e-9);
    }

    #[test]
    fn accum_var_zero_below_two() {
        let mut a = Accum::default();
        assert_eq!(a.var(), 0.0);
        a.add(5.0);
        assert_eq!(a.var(), 0.0);
    }

    #[test]
    fn baseline_lookup_backs_off_but_never_to_the_global_mean() {
        let mut b = BaselineModel::default();
        b.observe("sonnet|cont|s|tools", 100);
        b.observe("sonnet|cont|s|tools", 200);
        b.observe("sonnet|cont|s|edits", 600);
        // Exact hit.
        let (mean, _v, n) = b.lookup("sonnet|cont|s|tools");
        assert!((mean - 150.0).abs() < 1e-9);
        assert_eq!(n, 2);
        // Back-off: unseen leaf, so every stratum under "sonnet|cont|s|" pools.
        let (mean, _v, n) = b.lookup("sonnet|cont|s|notools");
        assert!((mean - 300.0).abs() < 1e-9);
        assert_eq!(n, 3);
        // A family the baseline never saw is no evidence, not the global mean.
        assert_eq!(b.lookup("gpt|x|xl|tools"), (0.0, 0.0, 0));
    }

    #[test]
    fn assign_arm_extremes_and_stability() {
        assert_eq!(assign_arm("k", 0.0), "treatment");
        assert_eq!(assign_arm("k", 1.0), "control");
        // Deterministic for a fixed key/fraction.
        let a = assign_arm("conv-123", 0.5);
        let b = assign_arm("conv-123", 0.5);
        assert_eq!(a, b);
    }

    #[test]
    fn assign_arm_holdout_distribution() {
        // ~10% land in control over many keys.
        let control = (0..2000)
            .filter(|i| assign_arm(&format!("c{i}"), 0.1) == "control")
            .count();
        assert!((100..=300).contains(&control), "control={control}");
    }

    #[test]
    fn conversation_key_stable_across_turns() {
        let turn1 = json!({"model": "m", "messages": [{"role": "user", "content": "hello"}]});
        let turn2 = json!({
            "model": "m",
            "messages": [
                {"role": "user", "content": "hello"},
                {"role": "assistant", "content": "hi"},
                {"role": "user", "content": "follow up"}
            ]
        });
        // Same first user message → same conversation key.
        assert_eq!(
            conversation_key_from_body(&turn1),
            conversation_key_from_body(&turn2)
        );
    }

    /// Agent clients open every conversation with the same long injected
    /// context; the user's own words come after it. Both the string form and
    /// the block form must tell two such conversations apart.
    #[test]
    fn conversation_key_reads_past_a_shared_opening() {
        let context = "x".repeat(2000);
        let as_string = |ask: &str| {
            json!({"model": "m", "messages": [
                {"role": "user", "content": format!("{context}{ask}")}]})
        };
        assert_ne!(
            conversation_key_from_body(&as_string("fix the parser")),
            conversation_key_from_body(&as_string("write the docs"))
        );

        let as_blocks = |ask: &str| {
            json!({"model": "m", "messages": [{"role": "user", "content": [
                {"type": "text", "text": context},
                {"type": "text", "text": ask}]}]})
        };
        assert_ne!(
            conversation_key_from_body(&as_blocks("fix the parser")),
            conversation_key_from_body(&as_blocks("write the docs"))
        );
    }

    #[test]
    fn stratum_label_round_trip() {
        let t = stratum_label("treatment", "sonnet|c|s|tools");
        assert_eq!(
            parse_stratum_label(&t),
            Some(("treatment", "sonnet|c|s|tools".to_string()))
        );
        let c = stratum_label("control", "gpt|x|m|notools");
        assert_eq!(
            parse_stratum_label(&c),
            Some(("control", "gpt|x|m|notools".to_string()))
        );
        assert!(parse_stratum_label("router:excluded").is_none());
    }

    #[test]
    fn holdout_estimate_measured() {
        let mut l = SavingsLedger::default();
        // Same stratum in both arms: control ~100, treatment ~70.
        for i in 0..10 {
            let conv = format!("c{i}");
            l.record("control", "s|c|s|tools", 100, Some(&conv));
            l.record("treatment", "s|c|s|tools", 70, Some(&conv));
        }
        let est = l.estimate_from_holdout().unwrap();
        assert_eq!(est.kind, "measured");
        assert!((est.pct - 30.0).abs() < 1e-6);
        assert_eq!(est.n_requests, 10);
    }

    #[test]
    fn one_conversation_per_arm_does_not_qualify() {
        let mut l = SavingsLedger::default();
        for _ in 0..2_500 {
            l.record("control", "k", 100, Some("one"));
            l.record("treatment", "k", 70, Some("two"));
        }
        assert!(l.estimate_from_holdout().is_none());
        assert_eq!(l.best_estimate().kind, "estimated");
    }

    #[test]
    fn thin_control_arm_does_not_ride_on_a_thick_treatment_one() {
        let mut l = SavingsLedger::default();
        for i in 0..50 {
            l.record("treatment", "k", 70, Some(&format!("t{i}")));
        }
        for i in 0..4 {
            l.record("control", "k", 100, Some(&format!("c{i}")));
        }
        assert!(l.estimate_from_holdout().is_none());
        l.record("control", "k", 100, Some("c4"));
        assert!(l.estimate_from_holdout().is_some());
    }

    #[test]
    fn legacy_requests_stay_out_of_the_measurement() {
        let mut l = SavingsLedger::default();
        // Thousands of unattributed requests, then five conversations an arm.
        for _ in 0..1_000 {
            l.record("control", "k", 500, None);
            l.record("treatment", "k", 10, None);
        }
        for i in 0..5 {
            let conv = format!("c{i}");
            l.record("control", "k", 100, Some(&conv));
            l.record("treatment", "k", 70, Some(&conv));
        }
        let est = l.estimate_from_holdout().unwrap();
        assert_eq!(est.n_requests, 5);
        assert!((est.pct - 30.0).abs() < 1e-6);
    }

    /// Upstream 2a12e035: five conversations per arm pass the bare gate but
    /// do not displace the baseline estimate.
    #[test]
    fn thin_holdout_does_not_displace_the_baseline() {
        let mut l = SavingsLedger::default();
        l.baseline.observe("k", 100);
        l.baseline.observe("k", 100);
        for i in 0..5 {
            let conv = format!("c{i}");
            l.record("control", "k", 2_000, Some(&conv));
            l.record("treatment", "k", 70, Some(&conv));
        }
        assert!(l.estimate_from_holdout().is_some());
        assert_eq!(l.best_estimate().kind, "estimated");
    }

    #[test]
    fn thick_tight_covering_holdout_takes_the_headline() {
        let mut l = SavingsLedger::default();
        l.baseline.observe("k", 100);
        for i in 0..30 {
            let conv = format!("c{i}");
            l.record("control", "k", 100, Some(&conv));
            l.record("treatment", "k", 70, Some(&conv));
        }
        let best = l.best_estimate();
        assert_eq!(best.kind, "measured");
        assert!((best.pct - 30.0).abs() < 1e-6);
    }

    #[test]
    fn measurement_of_a_corner_of_the_traffic_is_no_headline() {
        // No baseline. The measured stratum holds 5 of 105 labelled
        // treatment requests; the rest sit in a stratum with no control.
        let mut l = SavingsLedger::default();
        for i in 0..5 {
            let conv = format!("c{i}");
            l.record("control", "a", 100, Some(&conv));
            l.record("treatment", "a", 70, Some(&conv));
        }
        for i in 0..100 {
            l.record("treatment", "b", 70, Some(&format!("b{i}")));
        }
        assert!(l.estimate_from_holdout().is_some());
        assert_ne!(l.best_estimate().kind, "measured");
        // Covering the traffic, the bare-gate measurement still reports.
        let mut l = SavingsLedger::default();
        for i in 0..5 {
            let conv = format!("c{i}");
            l.record("control", "a", 100, Some(&conv));
            l.record("treatment", "a", 70, Some(&conv));
        }
        assert_eq!(l.best_estimate().kind, "measured");
    }

    #[test]
    fn cluster_tracking_saturates() {
        let mut a = Accum::default();
        for i in 0..100 {
            a.add_in(1.0, Some(&format!("c{i}")));
        }
        assert_eq!(a.clusters.len(), CLUSTER_CAP);
        assert_eq!(a.qn, 100);
    }

    #[test]
    fn accum_without_clusters_serializes_as_before() {
        let mut a = Accum::default();
        a.add(3.0);
        assert_eq!(
            serde_json::to_string(&a).unwrap(),
            r#"{"n":1,"sum":3.0,"sumsq":9.0}"#
        );
    }

    #[test]
    fn recorder_reads_the_conversation_off_the_label_channel() {
        let dir = tempfile::tempdir().unwrap();
        let rec = SavingsRecorder::new(dir.path().join("os.json"), 1_000);
        let labels = vec![
            conversation_label("abcdef0123456789"),
            stratum_label("control", "k"),
        ];
        assert!(rec.record_from_labels(&labels, 100));
        assert!(rec.record_from_labels(&[stratum_label("control", "k")], 100));
        let st = rec.state.lock().unwrap();
        let c = st.ledger.control.get("k").unwrap();
        assert_eq!((c.n, c.qn), (2, 1));
        assert!(c.clusters.contains("abcdef012345"));
    }

    #[test]
    fn holdout_none_without_both_arms() {
        let mut l = SavingsLedger::default();
        l.record("treatment", "k", 50, None);
        assert!(l.estimate_from_holdout().is_none());
        // best_estimate falls back to baseline path (empty → 0 pct).
        assert_eq!(l.best_estimate().kind, "estimated");
    }

    #[test]
    fn baseline_estimate_signed() {
        let mut l = SavingsLedger::default();
        l.baseline.observe("k", 100);
        l.baseline.observe("k", 100);
        l.record("treatment", "k", 60, None);
        l.record("treatment", "k", 80, None);
        let est = l.estimate_from_baseline();
        assert_eq!(est.kind, "estimated");
        // baseline mean 100, treatment mean 70, n=2 → saved 60, baseline 200 → 30%.
        assert!((est.pct - 30.0).abs() < 1e-6);
    }

    #[test]
    fn ledger_save_load_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("os.json");
        let mut l = SavingsLedger::default();
        l.baseline.observe("k", 100);
        l.record("treatment", "k", 70, None);
        l.save(&path).unwrap();
        let loaded = SavingsLedger::load(&path);
        assert_eq!(loaded.baseline.total_samples(), 1);
        assert_eq!(loaded.treatment.get("k").unwrap().n, 1);
        assert!(loaded.shaped_only);
        // Missing file → empty.
        assert_eq!(
            SavingsLedger::load(dir.path().join("nope.json").as_path())
                .baseline
                .total_samples(),
            0
        );
    }

    #[test]
    fn recorder_records_and_flushes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rec.json");
        let rec = SavingsRecorder::new(path.clone(), 2);
        let labels = vec![
            stratum_label("treatment", "sonnet|c|s|tools"),
            "output_shaper:verbosity:L2".to_string(),
        ];
        assert!(rec.record_from_labels(&labels, 50));
        // Non-shaping labels ignored.
        assert!(!rec.record_from_labels(&["router:x".to_string()], 10));
        // Second shaping record hits flush_every=2 → file written.
        assert!(rec.record_from_labels(&labels, 60));
        assert!(path.exists());
    }

    #[test]
    fn treatment_without_proof_of_shaping_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let rec = SavingsRecorder::new(dir.path().join("os.json"), 1_000);
        // Treatment-arm request that was never steered (level 0, unshaped
        // channel) carries no verbosity label: dropped, not recorded.
        assert!(!rec.record_from_labels(&[stratum_label("treatment", "k")], 100));
        assert_eq!(rec.estimate_with_level(None).n_requests, 0);
        // Same arm WITH the shaped proof records.
        assert!(rec.record_from_labels(
            &[
                stratum_label("treatment", "k"),
                "output_shaper:verbosity:L2".to_string(),
            ],
            100
        ));
        // Control needs no proof: it is unshaped by definition.
        assert!(rec.record_from_labels(&[stratum_label("control", "k")], 100));
    }

    #[test]
    fn load_drops_pre_rule_arms_but_keeps_baseline() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.json");
        // A ledger written before the shaped-only rule: no marker, arms that
        // may hold unshaped observations, and a learned baseline.
        std::fs::write(
            &path,
            r#"{"baseline":{"strata":{"k":{"n":2,"sum":200.0,"sumsq":20000.0}},"glob":{"n":2,"sum":200.0,"sumsq":20000.0}},"treatment":{"k":{"n":1,"sum":70.0,"sumsq":4900.0}},"control":{}}"#,
        )
        .unwrap();
        let loaded = SavingsLedger::load(&path);
        assert!(loaded.shaped_only);
        assert!(loaded.treatment.is_empty());
        assert!(loaded.control.is_empty());
        assert_eq!(loaded.baseline.total_samples(), 2);

        // The recorder writes the migrated ledger back once, so later reloads
        // (one per /stats poll) find nothing left to migrate.
        let _rec = SavingsRecorder::new(path.clone(), 1_000);
        let on_disk: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(on_disk["shaped_only"], true);
        assert_eq!(on_disk["treatment"], serde_json::json!({}));
        assert_eq!(SavingsLedger::load(&path).baseline.total_samples(), 2);
    }

    #[test]
    fn echo_ratio_overlap() {
        // Output fully contained in context → ratio 1.0 (n=2).
        let out = "the quick brown fox";
        let ctx = "the quick brown fox jumps";
        assert!((echo_ratio(out, ctx, 2) - 1.0).abs() < 1e-9);
        // Output shorter than n → 0.0.
        assert_eq!(echo_ratio("one two", "one two three", 8), 0.0);
        // No overlap.
        assert_eq!(echo_ratio("aa bb cc", "xx yy zz", 2), 0.0);
    }

    // ─── request_savings_range, estimated tier ────────────────────
    //
    // Expected values were produced by running Python's
    // `SavingsRecorder.estimate_request_savings` on the same baseline.

    /// Seed the baseline directly. The baseline is NOT fed by
    /// `record_from_labels` (that fills the control/treatment accumulators);
    /// it comes from the on-disk model `learn --verbosity --apply` writes.
    fn recorder_with_baseline(path: PathBuf, key: &str, samples: &[i64]) -> SavingsRecorder {
        let rec = SavingsRecorder::new(path, 10_000);
        {
            let mut st = rec.state.lock().unwrap();
            for &v in samples {
                st.ledger.baseline.observe(key, v);
            }
        }
        rec
    }

    #[test]
    fn request_savings_range_matches_python() {
        let dir = tempfile::tempdir().unwrap();
        let key = "claude|b1|v2";
        let rec = recorder_with_baseline(dir.path().join("e.json"), key, &[90, 100, 110]);
        let treat = stratum_label("treatment", key);
        let shaped = [treat.clone(), "output_shaper:verbosity:L2".to_string()];
        let ctrl = stratum_label("control", key);

        // Treatment: baseline mean 100 minus what we actually emitted.
        assert_eq!(rec.request_savings_range(&shaped, 60), (40, 40));
        // No saving when we matched or exceeded the baseline — never negative.
        assert_eq!(rec.request_savings_range(&shaped, 100), (0, 0));
        // Control and unlabelled requests never claim a saving.
        assert_eq!(rec.request_savings_range(&[ctrl], 60), (0, 0));
        assert_eq!(rec.request_savings_range(&[], 60), (0, 0));
        // Non-shaping labels are skipped, not treated as a stratum.
        assert_eq!(
            rec.request_savings_range(&["router:something".to_string()], 60),
            (0, 0)
        );
    }

    #[test]
    fn unsteered_treatment_request_books_no_saving() {
        // The treatment arm label lands before shaping is tried. A request
        // the shaper left alone (level 0, unknown level, non-array `system`)
        // carries no `output_shaper:verbosity:L<n>` label and saved nothing.
        let dir = tempfile::tempdir().unwrap();
        let key = "claude|b1|v2";
        let rec = recorder_with_baseline(dir.path().join("u.json"), key, &[90, 100, 110]);
        let treat = stratum_label("treatment", key);
        let conv = conversation_label("c1");

        assert_eq!(
            rec.request_savings_range(&[treat.clone(), conv.clone()], 60),
            (0, 0)
        );
        // A malformed level is not proof of shaping either.
        let bogus = "output_shaper:verbosity:Lx".to_string();
        assert_eq!(
            rec.request_savings_range(&[treat.clone(), bogus], 60),
            (0, 0)
        );
        // Shaped, label on either side of the stratum label.
        let shaped = "output_shaper:verbosity:L1".to_string();
        assert_eq!(
            rec.request_savings_range(&[shaped.clone(), treat.clone(), conv], 60),
            (40, 40)
        );
        // No reported usage is not a silent reply.
        assert_eq!(rec.request_savings_range(&[treat, shaped], 0), (0, 0));
    }

    #[test]
    fn request_savings_range_is_read_only() {
        // It must not mutate the ledger, or it would double-count against
        // `record_from_labels`.
        let dir = tempfile::tempdir().unwrap();
        let key = "claude|b1|v2";
        let rec = recorder_with_baseline(dir.path().join("e.json"), key, &[90, 100, 110]);
        let before = {
            let st = rec.state.lock().unwrap();
            serde_json::to_string(&st.ledger).unwrap()
        };
        rec.request_savings_range(
            &[
                stratum_label("treatment", key),
                "output_shaper:verbosity:L2".to_string(),
            ],
            60,
        );
        let after = {
            let st = rec.state.lock().unwrap();
            serde_json::to_string(&st.ledger).unwrap()
        };
        assert_eq!(before, after, "estimation must not touch the ledger");
    }

    #[test]
    fn request_savings_range_rounds_half_to_even_like_python() {
        // Python's `round()` is banker's rounding: round(0.5) == 0 and
        // round(1.5) == 2. Plain `.round()` would give 1 and 2.
        let dir = tempfile::tempdir().unwrap();
        let key = "m|b|v";
        let rec = recorder_with_baseline(dir.path().join("r.json"), key, &[100, 101]);
        let treat = [
            stratum_label("treatment", key),
            "output_shaper:verbosity:L2".to_string(),
        ];
        // mean = 100.5
        assert_eq!(rec.request_savings_range(&treat, 100), (0, 0));
        assert_eq!(rec.request_savings_range(&treat, 99), (2, 2));
    }

    #[test]
    fn unknown_stratum_falls_back_within_its_family_only() {
        // `lookup` degrades to coarser keys, so an unseen stratum still
        // estimates from its family; a family the baseline never saw scores
        // nothing (upstream `f8645257`).
        let dir = tempfile::tempdir().unwrap();
        let rec =
            recorder_with_baseline(dir.path().join("f.json"), "claude|b1|v2", &[90, 100, 110]);
        let shaped = "output_shaper:verbosity:L2".to_string();
        let sibling = stratum_label("treatment", "claude|b1|v9");
        assert_eq!(
            rec.request_savings_range(&[sibling, shaped.clone()], 60),
            (40, 40)
        );
        let other = stratum_label("treatment", "zz|b|v");
        assert_eq!(rec.request_savings_range(&[other, shaped], 60), (0, 0));
    }

    /// A truncating write leaves a half-file behind on a crash, and `load`
    /// reads unparseable JSON as an empty ledger — so a torn write silently
    /// resets the savings history. The rename makes that unrepresentable.
    #[test]
    #[allow(clippy::len_zero)]
    fn save_leaves_no_temporary_and_reloads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("ledger.json");

        let ledger = SavingsLedger::default();
        ledger.save(&path).expect("save");

        assert!(path.exists(), "ledger written");
        let leftovers: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.contains("tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temporary left behind: {leftovers:?}");

        // Overwriting an existing ledger must also land whole.
        ledger.save(&path).expect("second save");
        let text = std::fs::read_to_string(&path).unwrap();
        serde_json::from_str::<SavingsLedger>(&text).expect("reloads as valid JSON");
    }

    // ─── modelled tier (upstream honesty fix) ──────────────────────────
    //
    // The modelled table ships empty: without a benchmark an unmeasured level
    // must show nothing rather than a guess. These tests pin that, plus the
    // post-shaping inversion (saved = observed * r/(1-r), not observed * r).
    //
    // The table is process-global; each test clears it first and serialises
    // via a dedicated mutex so parallel tests cannot observe each other's
    // registrations.

    fn modelled_test_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn modelled_table_ships_empty_so_unmeasured_levels_show_nothing() {
        let _guard = modelled_test_lock();
        clear_modelled_factors();
        let mut l = SavingsLedger::default();
        for _ in 0..10 {
            l.record("treatment", "k", 70, None);
        }
        assert!(l.estimate_from_model(3).is_none());
        // And the level-less default never invents a modelled number either.
        assert_eq!(l.best_estimate().kind, "estimated");
    }

    #[test]
    fn modelled_math_inverts_post_shaping_observation() {
        let _guard = modelled_test_lock();
        clear_modelled_factors();
        register_modelled_factors(3, 0.20, 0.40).unwrap();
        let mut l = SavingsLedger::default();
        // Observed 800 post-shaping tokens at r=0.20: unshaped would have been
        // 1000, so saved = 200 (not the naive 800*0.20 = 160).
        for _ in 0..8 {
            l.record("treatment", "k", 100, None);
        }
        let est = l.estimate_from_model(3).unwrap();
        assert_eq!(est.kind, "modelled");
        assert!((est.tokens_saved - 200.0).abs() < 1e-6);
        assert!((est.baseline_tokens - 1000.0).abs() < 1e-6);
        // Headline is the conservative end; the band is the benchmark spread,
        // not a sampling CI.
        assert!((est.pct - 20.0).abs() < 1e-9);
        assert!((est.ci_low_pct - 20.0).abs() < 1e-9);
        assert!((est.ci_high_pct - 40.0).abs() < 1e-9);
        assert_eq!(est.n_requests, 8);
        clear_modelled_factors();
    }

    #[test]
    fn modelled_yields_to_measured_and_estimated() {
        let _guard = modelled_test_lock();
        clear_modelled_factors();
        register_modelled_factors(3, 0.20, 0.40).unwrap();
        // Holdout data outranks the factor table.
        let mut l = SavingsLedger::default();
        for i in 0..10 {
            let conv = format!("c{i}");
            l.record("control", "k", 100, Some(&conv));
            l.record("treatment", "k", 70, Some(&conv));
        }
        assert_eq!(l.best_estimate_with_level(Some(3)).kind, "measured");
        // So does a learned baseline.
        let mut l = SavingsLedger::default();
        l.baseline.observe("k", 100);
        l.baseline.observe("k", 100);
        l.record("treatment", "k", 70, None);
        assert_eq!(l.best_estimate_with_level(Some(3)).kind, "estimated");
        // With neither, the level unlocks the modelled fallback.
        let mut l = SavingsLedger::default();
        l.record("treatment", "k", 70, None);
        assert_eq!(l.best_estimate_with_level(Some(3)).kind, "modelled");
        assert_eq!(l.best_estimate_with_level(None).kind, "estimated");
        clear_modelled_factors();
    }

    #[test]
    fn register_modelled_factors_rejects_nonsense() {
        let _guard = modelled_test_lock();
        clear_modelled_factors();
        assert!(register_modelled_factors(3, 0.0, 0.5).is_err());
        assert!(register_modelled_factors(3, 0.2, 1.0).is_err());
        assert!(register_modelled_factors(3, 0.5, 0.2).is_err());
        assert!(register_modelled_factors(3, 0.2, 0.5).is_ok());
        // Re-registering a level replaces it.
        assert!(register_modelled_factors(3, 0.3, 0.6).is_ok());
        clear_modelled_factors();
    }

    // ─── request_savings_range across tiers (upstream `00436a8b`) ──────

    fn recorder_with_ledger(path: PathBuf, ledger: SavingsLedger) -> SavingsRecorder {
        let rec = SavingsRecorder::new(path, 10_000);
        rec.state.lock().unwrap().ledger = ledger;
        rec
    }

    fn shaped_at(level: i32, key: &str) -> Vec<String> {
        vec![
            stratum_label("treatment", key),
            format!("output_shaper:verbosity:L{level}"),
        ]
    }

    #[test]
    fn modelled_tier_books_the_factor_band() {
        let _guard = modelled_test_lock();
        clear_modelled_factors();
        register_modelled_factors(3, 0.20, 0.40).unwrap();
        let mut l = SavingsLedger::default();
        l.record("treatment", "k", 700, None);
        let dir = tempfile::tempdir().unwrap();
        let rec = recorder_with_ledger(dir.path().join("m.json"), l);
        // 800 observed: 800*0.2/0.8 = 200 and 800*0.4/0.6 = 533.3.
        assert_eq!(
            rec.request_savings_range(&shaped_at(3, "k"), 800),
            (200, 533)
        );
        // A level with no factors books nothing.
        assert_eq!(rec.request_savings_range(&shaped_at(2, "k"), 800), (0, 0));
        clear_modelled_factors();
    }

    #[test]
    fn one_control_observation_without_a_baseline_keeps_the_modelled_tier() {
        let _guard = modelled_test_lock();
        clear_modelled_factors();
        register_modelled_factors(3, 0.20, 0.50).unwrap();
        let mut l = SavingsLedger::default();
        l.record("treatment", "k", 700, Some("t1"));
        l.record("control", "k", 1000, Some("c1"));
        let dir = tempfile::tempdir().unwrap();
        let rec = recorder_with_ledger(dir.path().join("m.json"), l);
        assert_eq!(
            rec.request_savings_range(&shaped_at(3, "k"), 800),
            (200, 800)
        );
        clear_modelled_factors();
    }

    #[test]
    fn modelled_tier_books_nothing_for_control_unshaped_or_unreported_output() {
        let _guard = modelled_test_lock();
        clear_modelled_factors();
        register_modelled_factors(3, 0.20, 0.40).unwrap();
        let mut l = SavingsLedger::default();
        l.record("treatment", "k", 700, None);
        let dir = tempfile::tempdir().unwrap();
        let rec = recorder_with_ledger(dir.path().join("m.json"), l);
        // A holdout request was never steered.
        let control = [
            stratum_label("control", "k"),
            "output_shaper:verbosity:L3".to_string(),
        ];
        assert_eq!(rec.request_savings_range(&control, 800), (0, 0));
        // The treatment label alone is no proof of shaping.
        assert_eq!(
            rec.request_savings_range(&[stratum_label("treatment", "k")], 800),
            (0, 0)
        );
        // No reported usage.
        assert_eq!(rec.request_savings_range(&shaped_at(3, "k"), 0), (0, 0));
        clear_modelled_factors();
    }

    #[test]
    fn measured_tier_credits_only_strata_inside_the_measurement() {
        let _guard = modelled_test_lock();
        clear_modelled_factors();
        register_modelled_factors(3, 0.20, 0.40).unwrap();
        let mut l = SavingsLedger::default();
        for i in 0..10 {
            l.record("control", "a", 100, Some(&format!("c{i}")));
            l.record("treatment", "a", 70, Some(&format!("t{i}")));
        }
        // Stratum b has treatment but no control, so it is outside the
        // measurement; two requests keep the measured strata above coverage.
        l.record("treatment", "b", 70, Some("tb0"));
        l.record("treatment", "b", 70, Some("tb1"));
        assert_eq!(l.select_tier(Some(3)).0.kind, "measured");
        let dir = tempfile::tempdir().unwrap();
        let rec = recorder_with_ledger(dir.path().join("m.json"), l);
        // A's control mean 100 minus the 60 this request emitted.
        assert_eq!(rec.request_savings_range(&shaped_at(3, "a"), 60), (40, 40));
        assert_eq!(rec.request_savings_range(&shaped_at(3, "b"), 60), (0, 0));
        clear_modelled_factors();
    }

    #[test]
    fn a_baseline_outranks_the_factors() {
        let _guard = modelled_test_lock();
        clear_modelled_factors();
        register_modelled_factors(3, 0.20, 0.40).unwrap();
        let mut l = SavingsLedger::default();
        l.baseline.observe("k", 1000);
        l.baseline.observe("k", 1000);
        l.record("treatment", "k", 700, None);
        let dir = tempfile::tempdir().unwrap();
        let rec = recorder_with_ledger(dir.path().join("m.json"), l);
        assert_eq!(
            rec.request_savings_range(&shaped_at(3, "k"), 800),
            (200, 200)
        );
        clear_modelled_factors();
    }

    #[test]
    fn no_factors_and_no_baseline_books_nothing() {
        let _guard = modelled_test_lock();
        clear_modelled_factors();
        let mut l = SavingsLedger::default();
        l.record("treatment", "k", 700, None);
        let dir = tempfile::tempdir().unwrap();
        let rec = recorder_with_ledger(dir.path().join("m.json"), l);
        assert_eq!(rec.request_savings_range(&shaped_at(3, "k"), 800), (0, 0));
    }

    #[test]
    fn modelled_request_savings_inverts_each_end() {
        let _guard = modelled_test_lock();
        clear_modelled_factors();
        register_modelled_factors(3, 0.20, 0.40).unwrap();
        assert_eq!(
            modelled_request_savings(&shaped_at(3, "k"), 800),
            (200, 533)
        );
        assert_eq!(modelled_request_savings(&shaped_at(4, "k"), 800), (0, 0));
        assert_eq!(
            modelled_request_savings(&[stratum_label("treatment", "k")], 800),
            (0, 0)
        );
        clear_modelled_factors();
    }
}
