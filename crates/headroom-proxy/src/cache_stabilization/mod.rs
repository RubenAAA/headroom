//! Phase E cache-stabilization surface.
//!
//! The realignment plan (`docs/notes/realignment/07-phase-E-cache-stabilization.md`)
//! groups every cache-stabilization mechanism behind one module so
//! operators searching for "what does Headroom do to keep prompt
//! caches warm" land in one place. Phase E PRs in this module either:
//!
//! - **Observe** inbound bodies and emit structured warnings so
//!   customers can see why their prompt-cache hit rate is degrading
//!   ([`volatile_detector`], PR-E5; [`drift_detector`], PR-E6). These
//!   never mutate request bytes.
//! - **Normalize** request bytes to make cache hits deterministic
//!   under PAYG mode ([`tool_def_normalize`], PR-E1 / PR-E2;
//!   [`anthropic_cache_control`], PR-E3; [`openai_cache_key`], PR-E4).
//!   These mutate *body* bytes only when the auth-mode gate and
//!   per-policy preconditions (e.g. no customer `cache_control`
//!   marker) all clear; for body mutations, OAuth and Subscription
//!   always passthrough.
//! - **Re-echo** client-sent state ([`beta_sticky`]): mutate request
//!   *headers* only, on every auth mode, and only ever with values
//!   the same client already put on the wire — anti-drift repair of
//!   the client's own signal, never injection of Headroom state.
//!
//! Currently shipped:
//!
//! - [`volatile_detector`] — PR-E5: scans inbound bodies for patterns
//!   that bust prompt-cache hits (ISO 8601 timestamps, UUID v4s,
//!   ID-named fields) and emits one structured WARN log per finding
//!   so customers know what to move out of the cached prefix.
//! - [`drift_detector`] — PR-E6: per-session SHA-256 fingerprint of
//!   the cache hot zone (system / tools / early messages). Emits
//!   `cache_drift_first_request` on first sight and
//!   `cache_drift_observed` when consecutive requests on the same
//!   session drift on any of the three dimensions (append-only
//!   conversation growth and `cache_control` relocation are benign).
//! - [`tool_def_normalize`] — PR-E1 / PR-E2: sorts `tools[]`
//!   alphabetically by name (PR-E1) and recursively sorts JSON
//!   Schema object keys inside each tool's `input_schema` /
//!   `function.parameters` (PR-E2). PAYG-only. PR-E1 additionally
//!   skips when any tool already carries a top-level
//!   `cache_control` marker; PR-E2 has no marker check because
//!   sorting schema keys never moves the marker (which lives on
//!   the tool object, not inside the schema).
//! - [`anthropic_cache_control`] — PR-E3: on PAYG-classified
//!   requests where the customer hasn't placed any `cache_control`
//!   marker, auto-inserts one ephemeral marker on the last tool
//!   definition so unsophisticated callers (hand-rolled SDK code,
//!   smaller agents, plain `curl`) get prompt-cache hits without
//!   learning Anthropic's marker API. **Mutates request bytes**;
//!   gated on auth_mode == PAYG and the absence of any pre-existing
//!   marker.
//! - [`openai_cache_key`] — PR-E4: on PAYG OpenAI requests where the
//!   customer has not set `prompt_cache_key`, derive a stable key from
//!   `(model, system, tools)` and inject it so the upstream pins
//!   cache lookup to a tenant-stable identity. **Mutates the body**
//!   (only on PAYG) — see its docs for the gating contract.
//! - [`tool_order`] — B2: replays the tool order we forwarded last
//!   turn and appends genuinely-new tools at the end, so a late MCP
//!   handshake splicing definitions into the middle of `tools[]` does
//!   not invalidate every tool after it plus the whole system prompt
//!   and message history. **Reorders the body's `tools` array**
//!   (lossless — same definitions, byte for byte); declines whenever a
//!   tool carries a `cache_control` marker, which is what keeps it out
//!   of PR-E1/PR-E3's way on PAYG.
//! - [`tool_roster_pin`] — B3: puts back a tool the client dropped
//!   from a session's roster for one turn, at its old position with
//!   its last-seen definition, and appends new tools at the tail.
//!   **Mutates the body's `tools` array** (not lossless — the model is
//!   offered a tool the client did not send this turn); default off.
//!   Declines on any tool `cache_control` marker, like B2.
//! - [`cache_ttl`] — B1: rewrites every `cache_control` marker to
//!   `ttl: "1h"` so the cached prefix survives idle gaps past the
//!   5-minute default. **Mutates the body**; default off and skipped
//!   on PAYG, where a 1h write is priced at 2× base input against
//!   1.25× for 5m. Changes a marker's duration, never its placement.
//! - [`beta_sticky`] — parity port of the Python proxy's PR-A6
//!   `SessionBetaTracker`: per-`(provider, session)` LRU that unions
//!   `anthropic-beta` / `openai-beta` tokens across turns so a client
//!   dropping a token mid-conversation doesn't rotate the upstream
//!   prefix-cache key. **Mutates request headers, never the body**;
//!   applies to all auth modes exactly like the Python path (the
//!   union only ever contains tokens this client itself sent, so
//!   subscription stealth — invariant #10 "no beta drift" — is
//!   preserved by construction). Operator opt-out:
//!   `--beta-header-sticky disabled`.
//!
//! Sibling PRs hang additional submodules off this `mod.rs`. Conflict
//! resolution between parallel Phase E PRs is intentionally trivial:
//! each lives in its own file, the only shared surface is this
//! `mod.rs`'s `pub mod` list.

pub mod anthropic_cache_control;
pub mod beta_sticky;
pub mod billing_header;
pub mod cache_ttl;
pub mod capture;
pub mod drift_detector;
pub mod ephemeral_spans;
pub mod fleet_prefix;
pub mod message_breakpoints;
pub mod openai_cache_key;
pub mod prefix_replay;
pub mod prefix_stampede;
pub mod role_sentence;
pub mod tool_def_normalize;
pub mod tool_order;
pub mod tool_prune;
pub mod tool_roster_pin;
pub mod ttl_order;
pub mod usage_observer;
pub mod volatile_detector;
pub mod working_dir;

/// What a hold did to a request, and when it did nothing, why.
///
/// The holds used to answer `Option<String>`, which collapsed five very
/// different outcomes into `None` and left the one question an operator
/// actually asks — *did this hold get a chance?* — unanswerable from the
/// log. A hold that never fires because the field is absent and a hold
/// that never fires because nothing ever drifted both read as a count of
/// zero, and only one of them is healthy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Hold {
    /// Rewritten to the pinned value. Carries the live value the client
    /// sent, which is what the pin overrode.
    Held(String),
    /// First sight of this conversation: the pin was latched, and there
    /// was nothing yet to hold the request against.
    Latched,
    /// The pin aged out past its TTL and was relatched to the live value.
    Relatched,
    /// The client already sent the pinned value. The healthy steady state.
    Matched,
    /// No such field in the body. Either this client does not send one, or
    /// the shape moved under us — worth telling apart from `Matched`,
    /// because `Absent` on every turn means the hold is aimed at nothing.
    Absent,
    /// The pinned value and the live one disagree about shape, not just
    /// content, so substituting by position would put the right value on
    /// the wrong line. Declining is deliberate — and worth seeing, because
    /// it is a hold that found drift and could not act on it.
    Reshaped,
    /// The field was read but could not be written back.
    NotWritable,
}

impl Hold {
    /// The live value a rewrite overrode, or `None` when nothing was
    /// rewritten.
    pub fn rewrote(&self) -> Option<&str> {
        match self {
            Hold::Held(live) => Some(live),
            _ => None,
        }
    }

    /// Whether this outcome is worth an operator's attention.
    ///
    /// The proxy runs at `info`, so a no-op logged at `debug` is a no-op
    /// nobody can see — which is the hole this enum was added to close.
    /// `Matched` and `Latched` are the healthy steady state and happen on
    /// essentially every turn, so they stay at `debug`. The rest each mean
    /// a hold wanted to act and could not, and there are few enough of
    /// them per day to belong at `info`:
    ///
    /// - `Absent` every turn means the hold is aimed at a field this
    ///   client does not send, or the shape moved under us.
    /// - `Reshaped` means it found drift and declined, to avoid putting a
    ///   value on the wrong line.
    /// - `Relatched` means a pin aged out, so the next turn re-creates the
    ///   prefix by design.
    /// - `NotWritable` means the field was read but could not be written.
    pub fn is_noteworthy(&self) -> bool {
        matches!(
            self,
            Hold::Absent | Hold::Reshaped | Hold::Relatched | Hold::NotWritable
        )
    }

    /// A short stable label, for logs and for counting outcomes.
    pub fn label(&self) -> &'static str {
        match self {
            Hold::Held(_) => "held",
            Hold::Latched => "latched",
            Hold::Relatched => "relatched",
            Hold::Matched => "matched",
            Hold::Absent => "absent",
            Hold::Reshaped => "reshaped",
            Hold::NotWritable => "not_writable",
        }
    }
}
