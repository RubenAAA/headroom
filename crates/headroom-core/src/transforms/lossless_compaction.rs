//! Format-native, reversible lossless compaction for no-CCR proxy mode.
//!
//! Every helper here is pure and keeps its output *looking like its own
//! type* — grep stays grep, logs stay logs, diffs stay diffs. No retrieval
//! marker (`<<ccr:…>>` / `Retrieve …`) is ever emitted, so the proxy needs
//! no MCP retrieve round-trip to stay recoverable.
//!
//! The reversible transforms ship with exact inverses and are self-checked at
//! runtime by [`compact_lossless`]: if a round-trip does not reproduce the
//! original (modulo intentionally-dropped non-semantic bits such as ANSI color)
//! or the result is not actually smaller, the original content is returned
//! unchanged. Nothing here panics.

use std::collections::HashMap;
use std::sync::OnceLock;

use regex::Regex;

// ─── Regex patterns (mirrors Python `_ANSI_RE`, `_RUN_MARKER_RE`, etc.) ──

fn ansi_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\x1b\[[0-9;]*m").expect("ANSI_RE is a valid regex"))
}

/// Minimum block length worth folding, and the guard rails that keep the
/// quadratic-ish scan bounded. Mirror Python's `_FOLD_*` constants.
pub const FOLD_MIN_BLOCK: usize = 3;
const FOLD_MAX_BLOCK: usize = 64;
const FOLD_MAX_CANDIDATES: usize = 8;
const FOLD_MAX_LINES: usize = 20_000;

fn block_marker_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\.\.\. \(repeats (\d+) lines from (\d+) lines back\)$")
            .expect("BLOCK_MARKER_RE is a valid regex")
    })
}

fn run_marker_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\.\.\. \(repeated (\d+) times\)$").expect("RUN_MARKER_RE is a valid regex")
    })
}

fn grep_row_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(?P<path>[^\n:]+):(?P<line>\d+):(?P<content>.*)$")
            .expect("GREP_ROW_RE is a valid regex")
    })
}

/// A timestamped log row, which must never fold as a grep `path:line:content`
/// row. Shape `2026-09-02 14:30:00 [FATAL] ...` splits as path=`2026-09-02 14`,
/// line=`30`, content=`00 [FATAL] ...`: folding hoists the date+hour into a
/// heading and strips it from every row, leaving the model a clock to
/// reconstruct. The fold round-trips exactly, so the inverse check in
/// [`compact_lossless`] cannot catch it — exclude it at the row matcher.
/// Whether `line` starts with a timestamp, the way log rows do.
pub(crate) fn is_timestamp_row(line: &str) -> bool {
    timestamp_row_re().is_match(line)
}

fn timestamp_row_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?x)
            ^\s*\[?(?:
              \d{4}-\d{2}-\d{2}[T\ ]\d{1,2}:\d{2}   # 2026-09-02 14:30 / ISO 8601
            | \d{4}/\d{2}/\d{2}[T\ ]\d{1,2}:\d{2}   # Go log, nginx error log: 2026/09/02 14:30
            | \d{2}/\d{2}/\d{2,4}[T\ ]\d{1,2}:\d{2}  # 09/02/2026 14:30
            | [A-Z][a-z]{2}\s+\d{1,2}\s+\d{1,2}:\d{2} # syslog: Aug 16 11:02
            | [IWEF]\d{4}\s+\d{1,2}:\d{2}             # klog/glog: E0902 14:30
            | [DIWEFA],\ \[\d{4}-\d{2}-\d{2}T\d{2}:\d{2} # Ruby Logger: I, [2026-09-02T14:30
            # Common/combined access log: 10.0.0.7 - - [02/Sep/2026:14:30:00.
            # The fields hold no ':', so a `grep -n` row
            # (`path:12:10.0.0.7 - - [...`) is not claimed. The host takes
            # name/IPv4 characters only, capped at 255 (DNS names are at most
            # 253), so a grep row's path or a long unbroken line is not
            # scanned to its end. ASCII only (upstream's `\w` is Unicode): 255
            # copies of the Unicode class overflow the regex crate's size
            # limit, and hosts are ASCII (IDNs travel as punycode).
            | [A-Za-z0-9_.-]{1,255}\ [^\s:]+\ [^\s:]+\ \[\d{2}/[A-Z][a-z]{2}/\d{4}:\d{2}:\d{2}
            | \d{1,2}:\d{2}:\d{2}(?:[.,]\d+)?(?:\s|\]|$) # bare 15:03:53
            )",
        )
        .expect("TIMESTAMP_ROW_RE is a valid regex")
    })
}

/// A clock behind a prefix has the grep-row shape as well (`git blame`, Java's
/// `java.util.logging`, `worker[14:10:10]`, `ts=14:10:10`). Matches an opener
/// immediately preceding the clock hour (upstream `3758742dd`).
fn clock_heading_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"(?:\d{4}-\d{2}-\d{2}[ T]|, \d{4} |\| |[\[="])$"#)
            .expect("CLOCK_HEADING_RE is a valid regex")
    })
}

fn clock_row_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\d{1,2}:[0-5]\d:[0-5]\d").expect("CLOCK_ROW_RE is a valid regex")
    })
}

fn clock_row_anchored_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\d{1,2}:[0-5]\d:[0-5]\d").expect("CLOCK_ROW_ANCHORED_RE is a valid regex")
    })
}

/// True when `s` starts with `H:MM:SS` or `HH:MM:SS` not followed by another digit.
fn starts_with_clock(s: &str) -> bool {
    let Some(m) = clock_row_anchored_re().find(s) else {
        return false;
    };
    !s.as_bytes().get(m.end()).is_some_and(u8::is_ascii_digit)
}

/// True when `s` contains any `H:MM:SS` / `HH:MM:SS` clock not followed by a digit.
fn contains_clock(s: &str) -> bool {
    let bytes = s.as_bytes();
    clock_row_re()
        .find_iter(s)
        .any(|m| !bytes.get(m.end()).is_some_and(u8::is_ascii_digit))
}

/// True when `text` ends in an opener that precedes a clock.
fn opens_a_clock(text: &str) -> bool {
    text.as_bytes()
        .last()
        .is_some_and(|b| matches!(b, b' ' | b'T' | b'=' | b'[' | b'"'))
        && clock_heading_re().is_match(text)
}

/// `:10:30:10 x`: a grep row that kept its `:` under a clock heading.
fn keeps_its_colon(row: &str) -> bool {
    row.strip_prefix(':').is_some_and(starts_with_clock)
}

/// `(heading, row)` for each line [`search_heading_with`] can fold, else `None`.
fn heading_splits<'a>(lines: &[&'a str], clocks: bool) -> Vec<Option<(&'a str, &'a str)>> {
    let mut splits: Vec<Option<(&'a str, &'a str)>> = Vec::with_capacity(lines.len());
    for &line in lines {
        let caps = if timestamp_row_re().is_match(line) {
            None
        } else {
            grep_row_re().captures(line)
        };
        let Some(caps) = caps else {
            splits.push(None);
            continue;
        };
        let path = caps.name("path").unwrap().as_str();
        let mut cut = caps.name("line").unwrap().start();
        if clocks && starts_with_clock(&line[cut..]) && opens_a_clock(path) {
            // Under `ts=`, the row `10:30:10 x` of `ts=:10:30:10 x` would read
            // as the clock `ts=10:30:10 x`, so it keeps its `:` (no grep or
            // ripgrep row starts with one).
            cut -= 1;
        }
        splits.push(Some((path, &line[cut..])));
    }
    if !clocks {
        return splits;
    }
    // Lines whose first colon is inside a clock that follows an opener: the
    // path ends in its hour. A clock with no opener (`report14:30:10`) is cut
    // as on main.
    let mut hours: HashMap<usize, (&'a str, usize)> = HashMap::new();
    for (i, split) in splits.iter().enumerate() {
        if let Some((path, _)) = split
            && path.as_bytes().last().is_some_and(u8::is_ascii_digit)
        {
            let hour = path.trim_end_matches(|c: char| c.is_ascii_digit()).len();
            if starts_with_clock(&lines[i][hour..]) && opens_a_clock(&lines[i][..hour]) {
                hours.insert(i, (*path, hour));
            }
        }
    }
    // A path that also has a row that is no clock is a file (`notes=14`) and
    // folds by path; any other such clock is cut before its hour.
    let files: std::collections::HashSet<&str> = splits
        .iter()
        .enumerate()
        .filter_map(|(i, split)| {
            let (path, _) = (*split)?;
            (!hours.contains_key(&i)).then_some(path)
        })
        .collect();
    for (i, (path, hour)) in hours {
        if !files.contains(path) {
            splits[i] = Some((&lines[i][..hour], &lines[i][hour..]));
        }
    }
    splits
}

fn heading_row_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(?P<line>\d+):(?P<content>.*)$").expect("HEADING_ROW_RE is a valid regex")
    })
}

fn dir_data_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(?P<base>[^/\n:]+):(?P<line>\d+):(?P<content>.*)$")
            .expect("DIR_DATA_RE is a valid regex")
    })
}

/// A whole-line file path: optional `./`/`../` root, >=1 directory segment,
/// then a basename. No whitespace or ':' (so grep `path:line:content` rows —
/// handled by [`search_heading`] — are excluded). Directory-only lines (trailing
/// '/') don't match (empty basename), which keeps the fold unambiguous. Markup
/// is not a path either: no '<', '>' or ';' (`</body>`, `&lt;/body&gt;`), and
/// every directory segment must hold a word char (checked in [`path_row`]), so
/// a template closer such as `{{/if}}` is not dir `{{` + base `if}}`.
fn path_row_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(?P<dir>(?:\.{0,2}/)?(?P<segs>(?:[^/\s:<>;]+/)+))(?P<base>[^/\s:<>;]+)$")
            .expect("PATH_ROW_RE is a valid regex")
    })
}

/// Same as [`path_row_re`] with `\` also a separator, for Windows path listings
/// (`rg --files`, PowerShell `Resolve-Path -Relative`). Only used when the
/// caller knows the content is a file listing (upstream `bb3cacd23`).
fn path_row_backslash_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^(?P<dir>(?:\.{0,2}/|\.{1,2}\\)?(?P<segs>(?:[^/\\\s:<>;]+[/\\])+))(?P<base>[^/\\\s:<>;]+)$",
        )
        .expect("PATH_ROW_BACKSLASH_RE is a valid regex")
    })
}

/// Match a path row: [`path_row_re`] (or [`path_row_backslash_re`] when
/// `backslash` is true) plus the word-char check on each directory segment,
/// which upstream does with a `(?=[^/]*\w)` lookahead that the `regex` crate
/// lacks. The root (`/`, `./`, `../`, `.\`, `..\`) is exempt, as there.
fn path_row(line: &str, backslash: bool) -> Option<regex::Captures<'_>> {
    let re = if backslash {
        path_row_backslash_re()
    } else {
        path_row_re()
    };
    let caps = re.captures(line)?;
    let segs = caps.name("segs")?.as_str();
    let sep_split: &[char] = if backslash { &['/', '\\'] } else { &['/'] };
    segs.split_terminator(sep_split)
        .all(|seg| seg.chars().any(|c| c.is_alphanumeric() || c == '_'))
        .then_some(caps)
}

fn diff_index_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^index [0-9a-fA-F]+\.\.[0-9a-fA-F]+( [0-7]+)?$")
            .expect("DIFF_INDEX_RE is a valid regex")
    })
}

// ─── Split/join helpers ──────────────────────────────────────────────────

/// Split into lines, remembering whether a trailing newline was present.
/// Returns (lines, had_trailing_newline).
fn split_keep_trailing(text: &str) -> (Vec<&str>, bool) {
    if text.is_empty() {
        return (vec![], false);
    }
    let had_trailing = text.ends_with('\n');
    let body = if had_trailing {
        &text[..text.len() - 1]
    } else {
        text
    };
    (body.split('\n').collect(), had_trailing)
}

/// Join lines, optionally re-adding a trailing newline.
fn join(lines: &[&str], had_trailing: bool) -> String {
    let mut out = lines.join("\n");
    if had_trailing {
        out.push('\n');
    }
    out
}

// ─── Public API ──────────────────────────────────────────────────────────

/// Remove ANSI CSI/SGR (color) escape sequences. Color is non-semantic.
pub fn strip_ansi(text: &str) -> String {
    ansi_re().replace_all(text, "").to_string()
}

/// Collapse runs of >=2 identical consecutive lines (syslog convention).
///
/// A run of N (N>=2) identical lines becomes the line once followed by
/// `... (repeated N times)`. Exact inverse: [`expand_runs`].
pub fn collapse_runs(text: &str) -> String {
    let (lines, had_trailing) = split_keep_trailing(text);
    if lines.is_empty() {
        return text.to_string();
    }
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    let n = lines.len();
    while i < n {
        let mut j = i;
        while j + 1 < n && lines[j + 1] == lines[i] {
            j += 1;
        }
        let run_len = j - i + 1;
        if run_len >= 2 {
            out.push(lines[i].to_string());
            out.push(format!("... (repeated {} times)", run_len));
        } else {
            out.push(lines[i].to_string());
        }
        i = j + 1;
    }
    let out_refs: Vec<&str> = out.iter().map(|s| s.as_str()).collect();
    join(&out_refs, had_trailing)
}

/// Collapse multi-line blocks that repeat earlier content into back-refs.
///
/// The block-level generalization of [`collapse_runs`]: a run of K consecutive
/// lines (K >= [`FOLD_MIN_BLOCK`]) that exactly reproduces K lines seen D lines
/// earlier becomes `... (repeats K lines from D lines back)`. The repeats need
/// not be adjacent, which is what config payloads actually look like — k8s
/// container stanzas repeat with only the `name:` line differing, so their
/// identical tails fold even though no two whole stanzas are consecutive.
///
/// Coordinates are in ORIGINAL lines, and the fold is only taken when the block
/// does not overlap its anchor (K <= D), so on expansion the referenced region
/// is always already reconstructed. Exact inverse: [`unfold_repeated_blocks`].
pub fn fold_repeated_blocks(text: &str) -> String {
    let (lines, had_trailing) = split_keep_trailing(text);
    let n = lines.len();
    if !(FOLD_MIN_BLOCK * 2..=FOLD_MAX_LINES).contains(&n) {
        return text.to_string();
    }
    // Recent original positions per distinct line, bounded so a pathological
    // input (one line repeated a million times) cannot blow up the scan.
    let mut positions: HashMap<&str, Vec<usize>> = HashMap::new();

    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i < n {
        let mut best_len = 0usize;
        let mut best_dist = 0usize;
        if let Some(bucket) = positions.get(lines[i]) {
            for &q in bucket.iter().rev() {
                // `i - q` caps the match so the block can never overlap its
                // own anchor; that is what makes expansion order-independent.
                let max_len = FOLD_MAX_BLOCK.min(n - i).min(i - q);
                let mut length = 0usize;
                while length < max_len && lines[q + length] == lines[i + length] {
                    length += 1;
                }
                if length > best_len {
                    best_len = length;
                    best_dist = i - q;
                }
            }
        }
        if best_len >= FOLD_MIN_BLOCK {
            let marker = format!("... (repeats {best_len} lines from {best_dist} lines back)");
            // Only fold when the marker is actually shorter than the block it
            // replaces (+1 per line for the newline it carries).
            let block_chars: usize = (0..best_len).map(|k| lines[i + k].len() + 1).sum();
            if block_chars > marker.len() + 1 {
                out.push(marker);
                for k in 0..best_len {
                    remember_position(&mut positions, lines[i + k], i + k);
                }
                i += best_len;
                continue;
            }
        }
        remember_position(&mut positions, lines[i], i);
        out.push(lines[i].to_string());
        i += 1;
    }
    let out_refs: Vec<&str> = out.iter().map(|s| s.as_str()).collect();
    join(&out_refs, had_trailing)
}

/// Fold grep `path:line:content` rows by DIRECTORY.
///
/// Consecutive rows whose path shares a parent directory collapse to that
/// directory once (a header ending in `/`), then `base:line:content` rows
/// beneath it. Complements [`search_heading`] (which factors a repeated *file*):
/// this factors a repeated *directory* across distinct files — the common
/// `grep -rn` case where each file has a single match, so file-heading saves
/// nothing but the shared directory repeats on every row. Rows whose path has
/// no `/` pass through untouched. Exactly reversed by [`search_dir_unheading`];
/// [`compact_lossless`] verifies the round-trip.
pub fn search_dir_heading(text: &str) -> String {
    search_dir_heading_with(text, false)
}

/// [`search_dir_heading`], where `backslash` also lets a `\` end a directory,
/// as in the paths Windows tools print (ripgrep, Claude Code's Grep). Reverse
/// with [`search_dir_unheading_with`] and the same flag.
pub fn search_dir_heading_with(text: &str, backslash: bool) -> String {
    let separators: &[char] = if backslash { &['/', '\\'] } else { &['/'] };
    let (lines, had_trailing) = split_keep_trailing(text);
    if lines.is_empty() {
        return text.to_string();
    }
    let mut out: Vec<String> = Vec::new();
    let mut current_dir: Option<String> = None;
    for line in &lines {
        let caps = if timestamp_row_re().is_match(line) {
            None
        } else {
            grep_row_re().captures(line)
        };
        let matched = caps.as_ref().and_then(|c| {
            let path = c.name("path")?.as_str();
            path.rfind(separators).map(|i| (c, path, i + 1))
        });
        match matched {
            Some((c, path, cut)) => {
                let (dir_part, base) = path.split_at(cut);
                if current_dir.as_deref() != Some(dir_part) {
                    out.push(dir_part.to_string());
                    current_dir = Some(dir_part.to_string());
                }
                out.push(format!("{}:{}:{}", base, &c["line"], &c["content"]));
            }
            None => {
                out.push((*line).to_string());
                current_dir = None;
            }
        }
    }
    let out_refs: Vec<&str> = out.iter().map(|s| s.as_str()).collect();
    join(&out_refs, had_trailing)
}

/// Exact inverse of [`search_dir_heading`].
///
/// A *header* is a line ending in `/` immediately followed by a
/// `base:line:content` data row; it is consumed and re-prefixed onto each
/// following data row until a non-data line appears.
pub fn search_dir_unheading(text: &str) -> String {
    search_dir_unheading_with(text, false)
}

/// [`search_dir_unheading`] for a fold made by [`search_dir_heading_with`];
/// `backslash` must match the flag the fold used (a header may then also end
/// in `\`).
pub fn search_dir_unheading_with(text: &str, backslash: bool) -> String {
    let header_ends: &[char] = if backslash { &['/', '\\'] } else { &['/'] };
    let (lines, had_trailing) = split_keep_trailing(text);
    if lines.is_empty() {
        return text.to_string();
    }
    let mut out: Vec<String> = Vec::new();
    let mut current_dir: Option<&str> = None;
    let n = lines.len();
    let mut i = 0;
    while i < n {
        let line = lines[i];
        let is_data = dir_data_re().is_match(line);
        if let Some(dir) = current_dir
            && is_data
        {
            out.push(format!("{dir}{line}"));
            i += 1;
            continue;
        }
        if line.ends_with(header_ends) && i + 1 < n && dir_data_re().is_match(lines[i + 1]) {
            current_dir = Some(line);
            i += 1;
            continue;
        }
        current_dir = None;
        out.push(line.to_string());
        i += 1;
    }
    let out_refs: Vec<&str> = out.iter().map(|s| s.as_str()).collect();
    join(&out_refs, had_trailing)
}

/// Fold a *pure* file-path listing (`find` / `ls -1` / `rg -l` output) into
/// ripgrep-heading form: each parent directory printed once on its own line
/// (ending in `/`), then the bare basenames beneath it.
///
/// Every non-empty line must be a path row, and there must be >=2 of them.
/// Text that merely holds path-shaped lines (a template's `{{/if}}` closers, a
/// `N/A` table column) passes through: folding it round-trips, but the model
/// only sees the folded side and reads fragments. Reversibility is not assumed
/// here — [`compact_lossless`] verifies the exact round-trip via
/// [`path_unheading`] and discards the fold on any mismatch.
pub fn path_heading(text: &str) -> String {
    path_heading_with(text, false)
}

/// [`path_heading`], where `backslash` also lets `\` end a directory, as in
/// paths Windows tools print (`rg --files`, PowerShell). Reverse with
/// [`path_unheading_with`] and the same flag.
pub fn path_heading_with(text: &str, backslash: bool) -> String {
    let (lines, had_trailing) = split_keep_trailing(text);
    let mut matches = Vec::with_capacity(lines.len());
    for line in &lines {
        let m = path_row(line, backslash);
        if !line.is_empty() && m.is_none() {
            // Not a pure listing; stop at the first such line.
            return text.to_string();
        }
        matches.push(m);
    }
    if matches.iter().flatten().count() < 2 {
        return text.to_string();
    }
    let mut out: Vec<String> = Vec::new();
    let mut current: Option<String> = None;
    for (line, m) in lines.iter().zip(matches) {
        match m {
            Some(c) => {
                let dir = c["dir"].to_string();
                if current.as_deref() != Some(dir.as_str()) {
                    out.push(dir.clone());
                    current = Some(dir);
                }
                out.push(c["base"].to_string());
            }
            None => {
                // Blank line inside/around the listing.
                out.push((*line).to_string());
                current = None;
            }
        }
    }
    let out_refs: Vec<&str> = out.iter().map(|s| s.as_str()).collect();
    join(&out_refs, had_trailing)
}

/// Exact inverse of [`path_heading`].
///
/// A *header* is a line ending in `/` immediately followed by a basename row
/// (a non-empty line with no `/`); it is consumed and re-prefixed onto each
/// following basename row until a blank line or another header.
pub fn path_unheading(text: &str) -> String {
    path_unheading_with(text, false)
}

/// [`path_unheading`] for a fold made by [`path_heading_with`]; `backslash`
/// must match the flag the fold used.
pub fn path_unheading_with(text: &str, backslash: bool) -> String {
    path_unheading_within(text, None, backslash).unwrap_or_else(|| text.to_string())
}

/// [`path_unheading_with`], or `None` if expansion would exceed `max_bytes`.
fn path_unheading_within(text: &str, max_bytes: Option<usize>, backslash: bool) -> Option<String> {
    let seps: &[char] = if backslash { &['/', '\\'] } else { &['/'] };
    let (lines, had_trailing) = split_keep_trailing(text);
    if lines.is_empty() {
        return Some(text.to_string());
    }
    let is_base: Vec<bool> = lines
        .iter()
        .map(|l| !(l.is_empty() || l.contains('/') || (backslash && l.contains('\\'))))
        .collect();
    let mut budget = OutputBudget::new(max_bytes, had_trailing);
    let mut out: Vec<String> = Vec::new();
    let mut current: Option<&str> = None;
    let n = lines.len();
    let mut i = 0;
    while i < n {
        let line = lines[i];
        if let Some(dir) = current
            && is_base[i]
        {
            let cost = dir
                .len()
                .checked_add(line.len())
                .and_then(|v| v.checked_add(1));
            if !budget.take(cost) {
                return None;
            }
            out.push(format!("{dir}{line}"));
            i += 1;
            continue;
        }
        if line.ends_with(seps) && i + 1 < n && is_base[i + 1] {
            current = Some(line);
            i += 1;
            continue;
        }
        current = None;
        if !budget.take(line.len().checked_add(1)) {
            return None;
        }
        out.push(line.to_string());
        i += 1;
    }
    let out_refs: Vec<&str> = out.iter().map(|s| s.as_str()).collect();
    Some(join(&out_refs, had_trailing))
}

/// Track recent original positions of `line`, bounded per distinct line so a
/// pathological input cannot make the candidate scan blow up.
fn remember_position<'a>(
    positions: &mut HashMap<&'a str, Vec<usize>>,
    line: &'a str,
    index: usize,
) {
    let bucket = positions.entry(line).or_default();
    bucket.push(index);
    if bucket.len() > FOLD_MAX_CANDIDATES {
        bucket.remove(0);
    }
}

/// Bytes an inverse may still emit (`None` = unlimited). Mirrors Python
/// `_OutputBudget`.
///
/// A line costs its length plus its newline, so the budget also bounds the
/// line count. Checked before each append, so an oversized expansion is
/// refused before it is allocated.
struct OutputBudget(Option<usize>);

impl OutputBudget {
    fn new(max_bytes: Option<usize>, had_trailing: bool) -> Self {
        // Without a trailing newline, the join drops the newline charged to
        // the last line, so one more byte fits.
        Self(max_bytes.map(|m| m.saturating_add(usize::from(!had_trailing))))
    }

    /// Charge `bytes` (`None` = the cost overflowed). False once overdrawn.
    fn take(&mut self, bytes: Option<usize>) -> bool {
        let Some(left) = self.0.as_mut() else {
            return true;
        };
        match bytes.and_then(|b| left.checked_sub(b)) {
            Some(rest) => {
                *left = rest;
                true
            }
            None => false,
        }
    }
}

/// Exact inverse of [`fold_repeated_blocks`].
///
/// Unbounded: chained markers can double the output once per marker line.
/// [`compact_lossless`] uses the bounded form.
pub fn unfold_repeated_blocks(text: &str) -> String {
    unfold_repeated_blocks_within(text, None).unwrap_or_else(|| text.to_string())
}

/// [`unfold_repeated_blocks`], or `None` if the output would exceed
/// `max_bytes`.
fn unfold_repeated_blocks_within(text: &str, max_bytes: Option<usize>) -> Option<String> {
    let (lines, had_trailing) = split_keep_trailing(text);
    if lines.is_empty() {
        return Some(text.to_string());
    }
    let mut budget = OutputBudget::new(max_bytes, had_trailing);
    let mut out: Vec<String> = Vec::new();
    for line in &lines {
        if let Some(caps) = block_marker_re().captures(line) {
            let length: usize = caps[1].parse().unwrap_or(0);
            let dist: usize = caps[2].parse().unwrap_or(0);
            // `length <= dist` is the same non-overlap invariant the folder
            // enforced; a marker violating it is treated as literal text
            // rather than trusted, so a hand-written line cannot corrupt output.
            if dist <= out.len() && length <= dist {
                let start = out.len() - dist;
                // Cost the block before copying it; same order of work as
                // the copy, no extra allocation.
                let cost = out[start..start + length].iter().map(|l| l.len() + 1).sum();
                if !budget.take(Some(cost)) {
                    return None;
                }
                let slice: Vec<String> = out[start..start + length].to_vec();
                out.extend(slice);
                continue;
            }
        }
        if !budget.take(Some(line.len() + 1)) {
            return None;
        }
        out.push((*line).to_string());
    }
    let out_refs: Vec<&str> = out.iter().map(|s| s.as_str()).collect();
    Some(join(&out_refs, had_trailing))
}

/// Exact inverse of [`collapse_runs`].
///
/// Unbounded: repeat counts come from the text, so a marker line already in
/// the input can ask for any amount of output. [`compact_lossless`] uses the
/// bounded form.
pub fn expand_runs(text: &str) -> String {
    expand_runs_within(text, None).unwrap_or_else(|| text.to_string())
}

/// [`expand_runs`], or `None` if the output would exceed `max_bytes`.
fn expand_runs_within(text: &str, max_bytes: Option<usize>) -> Option<String> {
    let (lines, had_trailing) = split_keep_trailing(text);
    if lines.is_empty() {
        return Some(text.to_string());
    }
    let mut budget = OutputBudget::new(max_bytes, had_trailing);
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    let n = lines.len();
    while i < n {
        let line = lines[i];
        if i + 1 < n
            && let Some(caps) = run_marker_re().captures(lines[i + 1])
            && let Some(count_str) = caps.get(1)
            && let Ok(count) = count_str.as_str().parse::<usize>()
        {
            if !budget.take(count.checked_mul(line.len() + 1)) {
                return None;
            }
            for _ in 0..count {
                out.push(line.to_string());
            }
            i += 2;
            continue;
        }
        if !budget.take(Some(line.len() + 1)) {
            return None;
        }
        out.push(line.to_string());
        i += 1;
    }
    let out_refs: Vec<&str> = out.iter().map(|s| s.as_str()).collect();
    Some(join(&out_refs, had_trailing))
}

/// True if any run-collapse marker line is present.
pub fn is_run_collapsed(text: &str) -> bool {
    for line in text.split('\n') {
        if run_marker_re().is_match(line) {
            return true;
        }
    }
    false
}

/// Convert grep `path:line:content` rows into ripgrep --heading form.
///
/// Consecutive rows sharing a path collapse to the path once on its own line
/// (a *header* line), then `line:content` rows beneath it. Lines that don't
/// match the `path:line:content` shape are passed through untouched.
pub fn search_heading(text: &str) -> String {
    search_heading_with(text, false)
}

/// [`search_heading`], where `clocks` keeps a clock behind an opener whole on
/// its row (upstream `3758742dd`). Pass the same flag to
/// [`search_unheading_with`].
pub fn search_heading_with(text: &str, clocks: bool) -> String {
    let (lines, had_trailing) = split_keep_trailing(text);
    if lines.is_empty() {
        return text.to_string();
    }
    let splits = heading_splits(&lines, clocks);
    let mut out: Vec<String> = Vec::new();
    let mut current: Option<&str> = None;
    let n = lines.len();
    for (i, &line) in lines.iter().enumerate() {
        let Some((heading, row)) = splits[i] else {
            out.push(line.to_string());
            current = None;
            continue;
        };
        let after = if i + 1 < n { splits[i + 1] } else { None };
        if clocks && i + 1 < n && keeps_its_colon(lines[i + 1]) && opens_a_clock(heading) {
            // A plain line like `:10:30:10 x` right after a clock heading's
            // group would read as one of its rows, so the row before it stays
            // whole.
            out.push(line.to_string());
            current = None;
            continue;
        }
        if current != Some(heading) {
            // A clock, or a heading that keeps its `:`, drops nothing from the
            // row, so on its own it would only add a line.
            let whole = heading.len() + row.len() == line.len();
            if whole && after.map(|(h, _)| h) != Some(heading) {
                out.push(line.to_string());
                current = None;
                continue;
            }
            out.push(heading.to_string());
            current = Some(heading);
        }
        out.push(row.to_string());
    }
    let out_refs: Vec<&str> = out.iter().map(|s| s.as_str()).collect();
    join(&out_refs, had_trailing)
}

/// Exact inverse of [`search_heading`].
pub fn search_unheading(text: &str) -> String {
    search_unheading_with(text, false)
}

/// Exact inverse of [`search_heading_with`]. With `clocks=true` a clock heading
/// joins its clock rows, and the rows that kept their `:`, without adding one.
pub fn search_unheading_with(text: &str, clocks: bool) -> String {
    let (lines, had_trailing) = split_keep_trailing(text);
    if lines.is_empty() {
        return text.to_string();
    }
    let mut out: Vec<String> = Vec::new();
    let mut current_path: Option<&str> = None;
    let mut clock = false;
    let n = lines.len();
    let mut i = 0;
    while i < n {
        let line = lines[i];
        let is_data = heading_row_re().is_match(line);
        if let Some(path) = current_path
            && (is_data || (clock && keeps_its_colon(line)))
        {
            let joined = clock && (line.starts_with(':') || starts_with_clock(line));
            if joined {
                out.push(format!("{path}{line}"));
            } else {
                out.push(format!("{path}:{line}"));
            }
            i += 1;
            continue;
        }
        // Not a data row under an active header. Decide if THIS line is a new
        // header: it must not be a data row itself and must be followed by a
        // data row.
        if !is_data && i + 1 < n {
            clock = clocks && opens_a_clock(line);
            if heading_row_re().is_match(lines[i + 1]) || (clock && keeps_its_colon(lines[i + 1])) {
                current_path = Some(line);
                i += 1;
                continue;
            }
        }
        // Plain passthrough line
        current_path = None;
        out.push(line.to_string());
        i += 1;
    }
    let out_refs: Vec<&str> = out.iter().map(|s| s.as_str()).collect();
    join(&out_refs, had_trailing)
}

/// Drop `index <sha>..<sha>` lines from a unified diff (still applies).
pub fn diff_strip_index(text: &str) -> String {
    let (lines, had_trailing) = split_keep_trailing(text);
    if lines.is_empty() {
        return text.to_string();
    }
    let out: Vec<&str> = lines
        .iter()
        .filter(|line| !diff_index_re().is_match(line))
        .copied()
        .collect();
    join(&out, had_trailing)
}

/// Env kill-switch for every fold in this module. Read per call (not cached
/// at import) so a live runtime-env hot-sync applies without a restart.
/// Mirrors Python `_lossless_compaction_enabled`.
pub const LOSSLESS_COMPACTION_ENV: &str = "HEADROOM_LOSSLESS_COMPACTION";

fn lossless_compaction_enabled() -> bool {
    // Read per call (not cached) so a live runtime-env hot-sync applies
    // without a restart. No import-time snapshot exists to go stale.
    enabled_for_value(std::env::var(LOSSLESS_COMPACTION_ENV).ok().as_deref())
}

fn enabled_for_value(raw: Option<&str>) -> bool {
    match raw {
        None => true,
        Some(v) => !matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        ),
    }
}

/// Dispatch format-native lossless compaction by `kind`.
///
/// `kind` in {"log", "search", "diff", "text"}. For reversible kinds the
/// round-trip is verified internally (modulo the intentionally-dropped
/// non-semantic bits, e.g. ANSI color for logs); if verification fails or the
/// result is not smaller, the original content is returned unchanged. Never
/// panics; unknown kinds pass through.
///
/// Set `HEADROOM_LOSSLESS_COMPACTION=0` to disable every fold here while
/// leaving the rest of the pipeline active.
pub fn compact_lossless(content: &str, kind: &str) -> String {
    compact_lossless_with(content, kind, false)
}

/// [`compact_lossless`] with an optional `listing` hint: when `true`, the
/// `"paths"` fold also tries `\` as a directory separator for Windows path
/// listings (upstream `bb3cacd23`).
pub fn compact_lossless_with(content: &str, kind: &str, listing: bool) -> String {
    if content.is_empty() {
        return content.to_string();
    }
    if !lossless_compaction_enabled() {
        return content.to_string();
    }

    match kind {
        "log" => {
            // ANSI is non-semantic and dropped one-way; run-collapse must be
            // exactly reversible against the de-ANSI'd baseline.
            let baseline = strip_ansi(content);
            let candidate = collapse_runs(&baseline);
            if expand_runs_within(&candidate, Some(baseline.len())).as_deref()
                != Some(baseline.as_str())
            {
                return content.to_string();
            }
            if candidate.len() < content.len() {
                candidate
            } else {
                content.to_string()
            }
        }
        "search" => {
            // Two independent folds; keep the smaller that round-trips exactly.
            // `search_heading_with(..., true)` keeps clocks behind an opener
            // whole; fall back to plain `search_heading` when a clock is
            // present and the clock-aware fold did not round-trip or shrink.
            let whole = search_heading_with(content, true);
            let mut best = if search_unheading_with(&whole, true) == content
                && whole.len() < content.len()
            {
                whole
            } else {
                let mut fallback = content.to_string();
                if contains_clock(content) {
                    let candidate = search_heading(content);
                    if candidate.len() < fallback.len() && search_unheading(&candidate) == content {
                        fallback = candidate;
                    }
                }
                fallback
            };
            #[allow(clippy::type_complexity)]
            let mut attempts: Vec<(String, fn(&str) -> String)> =
                vec![(search_dir_heading(content), search_dir_unheading)];
            if content.contains('\\') {
                // Windows tools (ripgrep, Claude Code's Grep) separate path
                // parts with `\`. An extra candidate, not a replacement: on
                // mixed `a/b\c.py` rows the `/`-only fold can still be smaller.
                attempts.push((search_dir_heading_with(content, true), |t| {
                    search_dir_unheading_with(t, true)
                }));
            }
            for (candidate, inverse) in attempts {
                if inverse(&candidate) == content && candidate.len() < best.len() {
                    best = candidate;
                }
            }
            best
        }
        "paths" => {
            // Pure path listings (find / ls -1 / rg -l): fold repeated parents.
            let mut best = content.to_string();
            let modes: &[bool] = if listing && content.contains('\\') {
                &[false, true]
            } else {
                &[false]
            };
            for &backslash in modes {
                let candidate = path_heading_with(content, backslash);
                if candidate.len() >= best.len() {
                    continue;
                }
                if path_unheading_within(&candidate, Some(content.len()), backslash).as_deref()
                    == Some(content)
                {
                    best = candidate;
                }
            }
            best
        }
        "config" => {
            // Structured config (YAML/TOML/INI): single-line runs first, then
            // repeated multi-line stanzas. The inverse applies in reverse order.
            // The block inverse must reproduce the run-collapsed text, which
            // can be longer than the content (a run marker outgrows a short
            // repeated line), so each inverse is bounded by its own target.
            // A bound that trips means the input carried marker lines asking
            // for more than it holds: no round-trip, keep the content.
            let collapsed = collapse_runs(content);
            let candidate = fold_repeated_blocks(&collapsed);
            let restored = unfold_repeated_blocks_within(&candidate, Some(collapsed.len()))
                .and_then(|u| expand_runs_within(&u, Some(content.len())));
            if restored.as_deref() != Some(content) {
                return content.to_string();
            }
            if candidate.len() < content.len() {
                candidate
            } else {
                content.to_string()
            }
        }
        "diff" => {
            // Purely subtractive of non-semantic bookkeeping lines; the
            // remaining hunks still apply. No exact inverse needed.
            let candidate = diff_strip_index(content);
            if candidate.len() < content.len() {
                candidate
            } else {
                content.to_string()
            }
        }
        "text" => {
            // Collapse blank-line runs; reversible against itself.
            let candidate = collapse_runs(content);
            if expand_runs_within(&candidate, Some(content.len())).as_deref() != Some(content) {
                return content.to_string();
            }
            if candidate.len() < content.len() {
                candidate
            } else {
                content.to_string()
            }
        }
        _ => content.to_string(),
    }
}

// ─── Tests ───────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    // --- strip_ansi ---

    #[test]
    fn strip_ansi_removes_only_escapes() {
        let colored = "\x1b[31mERROR\x1b[0m: boom \x1b[1mbold\x1b[0m end";
        assert_eq!(strip_ansi(colored), "ERROR: boom bold end");
        let plain = "no escapes here : 1:2:3";
        assert_eq!(strip_ansi(plain), plain);
    }

    // --- collapse_runs / expand_runs ---

    #[test]
    fn collapse_expand_runs_byte_roundtrip() {
        let log = "starting worker\n\
                    connection refused\n\
                    connection refused\n\
                    connection refused\n\
                    connection refused\n\
                    connection refused\n\
                    retrying\n\
                    retrying\n\
                    done\n";
        let collapsed = collapse_runs(log);
        assert!(is_run_collapsed(&collapsed));
        assert!(collapsed.len() < log.len());
        assert_eq!(expand_runs(&collapsed), log);
    }

    #[test]
    fn collapse_runs_no_trailing_newline_roundtrip() {
        let log = "a\na\na\nb";
        assert_eq!(expand_runs(&collapse_runs(log)), log);
    }

    #[test]
    fn collapse_runs_singletons_untouched() {
        let log = "one\ntwo\nthree\n";
        assert_eq!(collapse_runs(log), log);
        assert!(!is_run_collapsed(log));
    }

    #[test]
    fn collapse_runs_empty() {
        assert_eq!(collapse_runs(""), "");
        assert_eq!(expand_runs(""), "");
    }

    // --- search_heading / search_unheading ---

    #[test]
    fn search_heading_unheading_roundtrip() {
        let grep = "src/app.py:10:def main():\n\
                     src/app.py:11:    run()\n\
                     src/app.py:42:    return 0\n\
                     src/util.py:3:import os\n\
                     src/util.py:9:import sys\n";
        let headed = search_heading(grep);
        // heading form: each path appears once as its own header line
        assert_eq!(headed.matches("src/app.py").count(), 1);
        assert_eq!(headed.matches("src/util.py").count(), 1);
        assert_eq!(search_unheading(&headed), grep);
    }

    #[test]
    fn search_heading_smaller_for_repeated_paths() {
        let grep: String = (1..30)
            .map(|i| format!("a/very/long/path/module.py:{}:line{}", i, i))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        let headed = search_heading(&grep);
        assert!(headed.len() < grep.len());
        assert_eq!(search_unheading(&headed), grep);
    }

    #[test]
    fn search_heading_leaves_non_matching_lines() {
        let text = "just some prose\nnot a grep row at all\n";
        assert_eq!(search_heading(text), text);
        assert_eq!(search_unheading(text), text);
    }

    #[test]
    fn search_heading_never_folds_timestamped_logs() {
        // `2026-09-02 14:30:00 [FATAL] ...` parses as path:line:content, but
        // folding it hoists the date+hour into a heading and the model loses
        // the clock. The fold round-trips, so the inverse check can't catch
        // it — the rows must pass through untouched, in both functors.
        let logs = "2026-09-02 14:30:00 [FATAL] disk full\n\
                    2026-09-02 14:30:01 [FATAL] write failed\n\
                    Aug 16 11:02:03 web-1 request timed out\n\
                    [15:03:53] heartbeat lost\n";
        assert_eq!(search_heading(logs), logs);
        assert_eq!(search_dir_heading(logs), logs);
    }

    #[test]
    fn search_heading_mixed_content_roundtrip() {
        let grep = "banner line\nsrc/a.py:1:x\nsrc/a.py:2:y\nmiddle prose\nsrc/b.py:5:z\n";
        let headed = search_heading(grep);
        assert_eq!(search_unheading(&headed), grep);
    }

    // --- diff_strip_index ---

    #[test]
    fn diff_strip_index_keeps_plus_minus() {
        let diff = "diff --git a/f.py b/f.py\n\
                     index 0123abc..def4567 100644\n\
                     --- a/f.py\n\
                     +++ b/f.py\n\
                     @@ -1,3 +1,3 @@\n\
                     context\n\
                     -old line\n\
                     +new line\n";
        let stripped = diff_strip_index(diff);
        assert!(!stripped.contains("index 0123abc..def4567"));
        assert!(stripped.contains("-old line"));
        assert!(stripped.contains("+new line"));
        assert!(stripped.contains("@@ -1,3 +1,3 @@"));
        assert!(stripped.contains("--- a/f.py"));
        assert!(stripped.len() < diff.len());
    }

    // --- compact_lossless ---

    #[test]
    fn compact_lossless_log_roundtrips_modulo_ansi() {
        let log = format!("\x1b[31mfail\x1b[0m\n{}", "fail\n".repeat(5));
        let out = compact_lossless(&log, "log");
        // recoverable modulo ANSI: expand back == de-ANSI'd original
        assert_eq!(expand_runs(&out), strip_ansi(&log));
        assert!(out.len() < log.len());
    }

    #[test]
    fn compact_lossless_returns_original_when_not_smaller() {
        let log = "line one\nline two\nline three\n";
        assert_eq!(compact_lossless(log, "log"), log);
    }

    #[test]
    fn compact_lossless_search() {
        let grep: String = (1..20)
            .map(|i| format!("pkg/mod.py:{}:code{}", i, i))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        let out = compact_lossless(&grep, "search");
        assert!(out.len() < grep.len());
        assert_eq!(search_unheading(&out), grep);
    }

    #[test]
    fn compact_lossless_unknown_kind_passthrough() {
        assert_eq!(compact_lossless("whatever", "mystery"), "whatever");
    }

    #[test]
    fn compact_lossless_never_panics_on_empty() {
        for kind in &["log", "search", "paths", "diff", "text", "config"] {
            assert_eq!(compact_lossless("", kind), "");
        }
    }

    // ─── Block folding (upstream addition) ───────────────────────────────

    #[test]
    fn fold_repeated_blocks_round_trips() {
        // Two k8s-ish stanzas differing only in the `name:` line: the identical
        // tails fold even though the whole stanzas are never adjacent.
        let text = "  - name: alpha\n    image: repo/service:1.2.3\n    ports:\n    - containerPort: 8080\n    resources:\n      limits:\n        memory: 512Mi\n  - name: beta\n    image: repo/service:1.2.3\n    ports:\n    - containerPort: 8080\n    resources:\n      limits:\n        memory: 512Mi\n";
        let folded = fold_repeated_blocks(text);
        assert!(
            folded.len() < text.len(),
            "should actually shrink: {folded}"
        );
        assert!(
            folded.contains("... (repeats "),
            "marker expected: {folded}"
        );
        assert_eq!(unfold_repeated_blocks(&folded), text, "must round-trip");
    }

    #[test]
    fn fold_repeated_blocks_leaves_short_input_alone() {
        let text = "a\nb\nc\n";
        assert_eq!(fold_repeated_blocks(text), text);
    }

    #[test]
    fn unfold_rejects_a_marker_that_would_overlap_its_anchor() {
        // `length > dist` violates the non-overlap invariant the folder
        // enforces, so a hand-written marker is kept as literal text rather
        // than expanded into something the folder could never have produced.
        let hostile = "x\n... (repeats 9 lines from 1 lines back)\n";
        assert_eq!(unfold_repeated_blocks(hostile), hostile);
    }

    #[test]
    fn config_kind_round_trips_through_both_stages() {
        let text = "key: 1\nkey: 1\nkey: 1\n  - name: a\n    image: repo/svc:1\n    port: 8080\n    mem: 512Mi\n  - name: b\n    image: repo/svc:1\n    port: 8080\n    mem: 512Mi\n";
        let out = compact_lossless(text, "config");
        // Whatever it returns must be recoverable: either untouched, or foldable
        // back to the exact original through both inverses in reverse order.
        if out != text {
            assert!(out.len() < text.len());
            assert_eq!(expand_runs(&unfold_repeated_blocks(&out)), text);
        }
    }

    // ─── Directory-level grep folding (upstream addition) ────────────────

    #[test]
    fn search_dir_heading_folds_the_grep_rn_case() {
        // One match per file across a shared directory — the case the FILE
        // fold saves nothing on, because no path repeats.
        let text = "src/alpha.rs:12:use std::io;\nsrc/beta.rs:34:use std::io;\nsrc/gamma.rs:56:use std::io;\n";
        let folded = search_dir_heading(text);
        assert!(folded.len() < text.len(), "should shrink: {folded}");
        assert_eq!(search_dir_unheading(&folded), text, "must round-trip");
        // And the dispatcher should pick it over the file fold.
        let out = compact_lossless(text, "search");
        assert!(out.len() < text.len());
        assert_eq!(search_dir_unheading(&out), text);
    }

    #[test]
    fn search_keeps_whichever_fold_is_smaller() {
        // Many matches in ONE file: the file fold should win here.
        let text = "src/alpha.rs:1:a\nsrc/alpha.rs:2:b\nsrc/alpha.rs:3:c\nsrc/alpha.rs:4:d\n";
        let out = compact_lossless(text, "search");
        assert!(out.len() < text.len());
        // Recoverable by one of the two inverses.
        assert!(
            search_unheading(&out) == text || search_dir_unheading(&out) == text,
            "must round-trip through one of the folds: {out}"
        );
    }

    #[test]
    fn search_rows_without_a_slash_pass_through() {
        let text = "README:1:hello\nREADME:2:world\n";
        assert_eq!(search_dir_unheading(&search_dir_heading(text)), text);
    }

    // ─── Timestamp guard: more log formats (upstream #4901, #4907) ───────

    fn sixty(row: impl Fn(u32) -> String) -> String {
        (0..60).map(row).collect::<Vec<_>>().join("\n")
    }

    #[test]
    fn go_nginx_klog_access_and_ruby_logs_are_never_folded() {
        let longest_host = [
            &"h".repeat(63)[..],
            &"h".repeat(63),
            &"h".repeat(63),
            &"h".repeat(61),
        ]
        .join("."); // 253 chars, the DNS maximum
        let samples = [
            sixty(|m| format!("2026/09/02 14:{m:02}:10 ERROR upstream timeout req={m}")),
            sixty(|m| {
                format!("2026/09/02 14:{m:02}:10 [error] 31#31: *{m} connect() failed (111: refused)")
            }),
            sixty(|m| format!("E0902 14:{m:02}:10.000000       1 reflector.go:{m}] failed to list *v1.Pod")),
            sixty(|m| format!("10.0.0.7 - - [02/Sep/2026:14:{m:02}:10 +0000] \"GET /items/{m} HTTP/1.1\" 500 512")),
            sixty(|m| format!("{longest_host} - - [02/Sep/2026:14:{m:02}:10 +0000] \"GET /\" 200 5")),
            ["DEBUG", "INFO", "WARN", "ERROR", "FATAL", "ANY"]
                .iter()
                .flat_map(|sev| {
                    (0..10).map(move |m| {
                        format!(
                            "{}, [2026-09-02T14:{m:02}:10.{m:06} #4321] {sev:>5} -- : request {m} handled",
                            &sev[..1]
                        )
                    })
                })
                .collect::<Vec<_>>()
                .join("\n"),
        ];
        for sample in &samples {
            assert_eq!(
                compact_lossless(sample, "search"),
                *sample,
                "folded: {}",
                &sample[..80]
            );
        }
    }

    #[test]
    fn grep_rows_over_those_logs_still_fold() {
        // `grep -n` output starts with the file path, so it is not a log row.
        let cases = [
            (
                "2026/09/02/api.log",
                "2026/09/02 14:30:{s} ERROR upstream timeout",
            ),
            (
                "logs/nginx/error.log",
                "2026/09/02 14:30:{s} [error] 31#31: connect() failed",
            ),
            (
                "logs/controller.log",
                "E0902 14:30:{s}.000000       1 reflector.go:100] list failed",
            ),
            (
                "/var/log/nginx/access.log",
                "10.0.0.7 - - [02/Sep/2026:14:30:{s} +0000] \"GET /\" 500",
            ),
            (
                "log/production.log",
                "I, [2026-09-02T14:30:{s}.000000 #1]  INFO -- : 200 OK",
            ),
        ];
        for (path, row) in cases {
            let grep = (1..=40)
                .map(|i| {
                    format!(
                        "{path}:{i}:{}",
                        row.replace("{s}", &format!("{:02}", i % 60))
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            let out = compact_lossless(&grep, "search");
            assert!(out.len() < grep.len(), "{path} did not fold");
            assert_eq!(out.split('\n').next(), Some(path));
        }
    }

    // ─── Windows separators (upstream #4956) ─────────────────────────────

    fn deep_rows() -> String {
        let groups: [(&str, &[&str]); 3] = [
            (
                "transforms",
                &["anchor", "content", "diff", "log", "search", "smart"],
            ),
            ("ccr", &["store", "marker", "resolve", "batch"]),
            ("signals", &["keyword", "tokens", "budget", "error"]),
        ];
        let mut out = String::new();
        for (folder, names) in groups {
            for (i, name) in names.iter().enumerate() {
                out.push_str(&format!(
                    "crates/headroom-core/src/{folder}/{name}.rs:{}:use std::collections::HashMap;\n",
                    i + 3
                ));
            }
        }
        out
    }

    /// The same grep rows as a Windows tool prints them: `\` in each path.
    fn windows(rows: &str) -> String {
        rows.split_inclusive('\n')
            .map(|row| {
                let (path, rest) = row.split_once(':').unwrap();
                format!("{}:{rest}", path.replace('/', "\\"))
            })
            .collect()
    }

    #[test]
    fn search_dir_fold_handles_windows_backslash_paths() {
        let posix = deep_rows();
        let win = windows(&posix);
        let folded = compact_lossless(&win, "search");
        assert!(folded.len() < win.len(), "should shrink: {folded}");
        assert_eq!(folded.len(), compact_lossless(&posix, "search").len());
        assert_eq!(
            folded.split('\n').next(),
            Some(r"crates\headroom-core\src\transforms\")
        );
        assert_eq!(search_dir_unheading_with(&folded, true), win);
    }

    #[test]
    fn windows_rows_whose_content_ends_in_a_backslash_round_trip() {
        // A shell line continuation in the matched text must not read as a header.
        let posix: String = (0..12)
            .map(|i| {
                format!(
                    "docs/guides/page_{i}.md:{}:headroom proxy --port 8787 \\\n",
                    i + 1
                )
            })
            .collect();
        let win = windows(&posix);
        let folded = compact_lossless(&win, "search");
        assert!(folded.len() < win.len());
        assert_eq!(search_dir_unheading_with(&folded, true), win);
    }

    #[test]
    fn slash_fold_keeps_a_line_ending_in_a_backslash_as_text() {
        let text = "src/app/a.py:1:x\nsrc/app/b.py:2:y\nrun it with \\\nREADME.md:3:z\n";
        assert_eq!(search_dir_unheading(&search_dir_heading(text)), text);
    }

    #[test]
    fn mixed_separators_keep_the_slash_fold_when_it_is_smaller() {
        // `rg pat headroom/cli headroom/proxy` on Windows prints
        // `headroom/cli\x.py`. With the folders interleaved, factoring
        // `headroom/` beats a header per folder.
        let mixed: String = (0..12)
            .flat_map(|i| {
                ["cli", "proxy"]
                    .map(|folder| format!("headroom/{folder}\\mod_{i}.py:{}:import json\n", i + 1))
            })
            .collect();
        assert_eq!(
            compact_lossless(&mixed, "search"),
            search_dir_heading(&mixed)
        );
    }

    // ─── Path listing folding ────────────────────────────────────────────

    #[test]
    fn path_heading_round_trips() {
        let text = "src/handlers/alpha.rs\nsrc/handlers/beta.rs\nsrc/handlers/gamma.rs\n";
        let folded = path_heading(text);
        assert!(folded.len() < text.len(), "should shrink: {folded}");
        assert_eq!(path_unheading(&folded), text, "must round-trip");
        let out = compact_lossless(text, "paths");
        assert!(out.len() < text.len());
        assert_eq!(path_unheading(&out), text);
    }

    #[test]
    fn path_heading_needs_at_least_two_rows() {
        let text = "src/only.rs\n";
        assert_eq!(path_heading(text), text);
    }

    // Byte-parity against the Python reference. Expected values were produced by
    // running `headroom.transforms.lossless_compaction` on these exact inputs —
    // round-tripping alone would not catch a fold that is merely *a* valid
    // encoding rather than *the* one Python emits.
    #[test]
    fn matches_python_reference_bytes() {
        let cfg = "  - name: alpha\n    image: repo/service:1.2.3\n    ports:\n    - containerPort: 8080\n    resources:\n      limits:\n        memory: 512Mi\n  - name: beta\n    image: repo/service:1.2.3\n    ports:\n    - containerPort: 8080\n    resources:\n      limits:\n        memory: 512Mi\n";
        assert_eq!(
            fold_repeated_blocks(cfg),
            "  - name: alpha\n    image: repo/service:1.2.3\n    ports:\n    - containerPort: 8080\n    resources:\n      limits:\n        memory: 512Mi\n  - name: beta\n... (repeats 6 lines from 7 lines back)\n"
        );

        let grep = "src/alpha.rs:12:use std::io;\nsrc/beta.rs:34:use std::io;\nsrc/gamma.rs:56:use std::io;\n";
        assert_eq!(
            search_dir_heading(grep),
            "src/\nalpha.rs:12:use std::io;\nbeta.rs:34:use std::io;\ngamma.rs:56:use std::io;\n"
        );

        let paths = "src/handlers/alpha.rs\nsrc/handlers/beta.rs\nsrc/handlers/gamma.rs\n";
        assert_eq!(
            path_heading(paths),
            "src/handlers/\nalpha.rs\nbeta.rs\ngamma.rs\n"
        );

        let conf = "key: 1\nkey: 1\nkey: 1\n  - name: a\n    image: repo/svc:1\n    port: 8080\n    mem: 512Mi\n  - name: b\n    image: repo/svc:1\n    port: 8080\n    mem: 512Mi\n";
        assert_eq!(
            compact_lossless(conf, "config"),
            "key: 1\n... (repeated 3 times)\n  - name: a\n    image: repo/svc:1\n    port: 8080\n    mem: 512Mi\n  - name: b\n... (repeats 3 lines from 4 lines back)\n"
        );
    }

    #[test]
    fn paths_kind_bails_out_on_mixed_content() {
        // A bare no-slash line adjacent to a fold could be mistaken for a
        // basename; the round-trip check must catch it and return the original.
        let text = "src/a.rs\nsrc/b.rs\nstray\nsrc/c.rs\n";
        let out = compact_lossless(text, "paths");
        assert_eq!(
            path_unheading(&out),
            text,
            "whatever is returned must recover exactly"
        );
    }

    // ─── Env kill-switch (mirrors Python test_lossless_timestamp_guard) ──
    // NOTE: no process-env mutation here on purpose — env is process-global
    // and the runner is multi-threaded, so set_var/remove_var races the other
    // tests in this module (observed: compact_lossless_search flaked). The
    // live read is one line in `lossless_compaction_enabled` with no caching;
    // these tests pin the falsy-set semantics of the pure predicate.

    fn foldable_grep() -> String {
        (0..40)
            .map(|i| format!("src/a.py:{i}:    x = {i}"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn kill_switch_falsy_values_disable() {
        for raw in ["0", "false", "no", "off", "OFF", " 0 "] {
            assert!(!enabled_for_value(Some(raw)), "must disable: {raw:?}");
        }
    }

    #[test]
    fn kill_switch_truthy_or_unset_enables() {
        assert!(enabled_for_value(None));
        for raw in ["1", "true", "yes", "on", ""] {
            assert!(enabled_for_value(Some(raw)), "must enable: {raw:?}");
        }
    }

    #[test]
    fn kill_switch_gated_foldable_sample_folds_when_enabled() {
        // Guards the test premise: with the switch on, this sample folds.
        // (Gating through real process env would race parallel tests, so the
        // end-to-end off-path is covered by inspection of the two-line guard
        // in `compact_lossless` plus the predicate tests above.)
        assert!(enabled_for_value(None));
        assert_ne!(
            compact_lossless(&foldable_grep(), "search"),
            foldable_grep()
        );
    }

    // ─── Bounded inverses (port of upstream 5503383b) ────────────────────
    // A marker already present in tool output names its own repeat count, so
    // an unbounded round-trip check would allocate whatever it asks for. These
    // inputs ask for terabytes: without the bound the test aborts on OOM.

    #[test]
    fn hostile_run_count_returns_original() {
        let text = format!(
            "{}\n... (repeated 99999999999 times)\ntail\n",
            "A".repeat(60)
        );
        for kind in ["log", "text", "config"] {
            assert_eq!(compact_lossless(&text, kind), text, "kind {kind}");
        }
    }

    #[test]
    fn chained_block_markers_return_original() {
        // Each marker doubles the unfolded text: 3 * 2^40 lines if expanded.
        let mut lines = vec!["a: 1".to_string(), "b: 2".to_string(), "c: 3".to_string()];
        let mut size: u64 = 3;
        for _ in 0..40 {
            lines.push(format!("... (repeats {size} lines from {size} lines back)"));
            size *= 2;
        }
        let text = lines.join("\n") + "\n";
        assert_eq!(compact_lossless(&text, "config"), text);
    }

    #[test]
    fn wide_line_times_small_count_returns_original() {
        // The line count stays small; the byte count is what explodes (1 MiB
        // line x 100k = 100 GiB), so the bound must be on bytes, not lines.
        let wide = "X".repeat(1024 * 1024);
        let run = format!("{wide}\n... (repeated 100000 times)\ntail\n");
        for kind in ["log", "text", "config"] {
            assert_eq!(compact_lossless(&run, kind), run, "kind {kind}");
        }
        let block = format!(
            "{wide}\n{}",
            "... (repeats 1 lines from 1 lines back)\n".repeat(100_000)
        );
        assert_eq!(compact_lossless(&block, "config"), block);
    }

    #[test]
    fn bounded_inverses_charge_every_line() {
        type Inverse = fn(&str, Option<usize>) -> Option<String>;
        let inverses: [(&str, Inverse); 2] = [
            ("expand_runs", expand_runs_within),
            ("unfold_repeated_blocks", unfold_repeated_blocks_within),
        ];
        for text in [
            "a\nb",
            "a\n... (repeated 2 times)",
            "a\n... (repeats 5 lines from 1 lines back)",
            "a\nb\n",
        ] {
            for (name, inverse) in inverses {
                assert_eq!(inverse(text, Some(1)), None, "{name} {text:?}");
                let full = inverse(text, None).expect("unbounded never trips");
                // The exact output size fits; one byte less does not.
                assert_eq!(inverse(text, Some(full.len())), Some(full.clone()));
                assert_eq!(inverse(text, Some(full.len() - 1)), None, "{name}");
            }
        }
    }

    #[test]
    fn config_fold_survives_runs_that_outgrow_their_lines() {
        // Collapsing `-\n-\n` lengthens it, so the run-collapsed text is
        // longer than the content. The block inverse must be bounded by that
        // text, not the content, or this real fold would be thrown away.
        let stanza = "-\n-\nalpha: 1111111111111\nbeta: 22222222222222\ngamma: 3333333333333\n";
        let text: String = (0..3).map(|i| format!("name: n{i}\n{stanza}")).collect();
        assert!(collapse_runs(&text).len() > text.len(), "test premise");
        let out = compact_lossless(&text, "config");
        assert!(out.len() < text.len(), "should fold: {out}");
        assert_eq!(expand_runs(&unfold_repeated_blocks(&out)), text);
    }

    // ─── Path listings only, never markup (port of upstream 0ccd559d) ────

    #[test]
    fn markup_closers_are_not_path_rows() {
        for text in [
            "</body>\n</html>\n",
            "&lt;/body&gt;\n&lt;/html&gt;\n",
            "{{/if}}\n{{/each}}\n",
            "{/each}\n{/if}\n",
        ] {
            assert_eq!(path_heading(text), text, "folded markup: {text:?}");
            assert_eq!(compact_lossless(text, "paths"), text);
        }
    }

    #[test]
    fn html_page_tail_is_not_folded() {
        let text = "    <p>done</p>\n  </div>\n</body>\n</html>\n";
        assert_eq!(path_heading(text), text);
        assert_eq!(compact_lossless(text, "paths"), text);
    }

    #[test]
    fn slashed_values_in_a_column_are_not_folded() {
        // `N/A` is path-shaped, but the column header is not a path row, so
        // this is not a pure listing.
        let text = "status\nN/A\nN/A\nN/A\n";
        assert_eq!(path_heading(text), text);
        assert_eq!(compact_lossless(text, "paths"), text);
    }

    #[test]
    fn real_path_listing_still_folds_and_round_trips() {
        let text = "./src/a.rs\n./src/b.rs\n\n../lib/c.rs\n../lib/d.rs\n/usr/lib/libx.so\n/usr/lib/liby.so\n.git/hooks/pre-push\n.git/hooks/pre-commit\nsrc/_gen/x_1.rs\nsrc/_gen/x_2.rs\n";
        let folded = path_heading(text);
        assert_eq!(
            folded,
            "./src/\na.rs\nb.rs\n\n../lib/\nc.rs\nd.rs\n/usr/lib/\nlibx.so\nliby.so\n.git/hooks/\npre-push\npre-commit\nsrc/_gen/\nx_1.rs\nx_2.rs\n"
        );
        assert_eq!(path_unheading(&folded), text);
        assert_eq!(compact_lossless(text, "paths"), folded);
    }

    #[test]
    fn dot_only_directory_segment_is_not_a_path_row() {
        // `./../x` has a `..` segment after the root: no word char, so no row.
        assert_eq!(path_heading("./../a/x\n./../a/y\n"), "./../a/x\n./../a/y\n");
    }

    // ─── Clock-aware search fold (port of upstream 3758742dd) ────────────

    #[test]
    fn search_fold_keeps_git_blame_clocks_whole() {
        let blame = "\
c75ebdee6 (Tejas Chopra    2026-07-02 19:04:14 -0700  1) first line\n\
c75ebdee6 (Tejas Chopra    2026-07-02 19:04:15 -0700  2) second line\n\
c75ebdee6 (Tejas Chopra    2026-07-02 19:04:16 -0700  3) third line\n";
        let folded = compact_lossless(blame, "search");
        assert!(folded.len() < blame.len());
        assert!(
            folded.contains("19:04:14 -0700  1)"),
            "clock hour must stay attached to row: {folded}"
        );
        assert!(folded.contains("c75ebdee6 (Tejas Chopra    2026-07-02 \n"));
        assert_eq!(search_unheading_with(&folded, true), blame);
    }

    #[test]
    fn search_fold_preserves_grep_rows_under_clock_prefix_filename() {
        // File named `ts=` with clock-shaped grep matches keeps `:` on the row.
        let grep = "ts=:10:30:10 match one\nts=:10:30:11 match two\n";
        let folded = search_heading_with(grep, true);
        assert_eq!(folded, "ts=\n:10:30:10 match one\n:10:30:11 match two\n");
        assert_eq!(search_unheading_with(&folded, true), grep);
    }

    #[test]
    fn search_fold_numbered_file_without_opener_still_folds_by_path() {
        let grep = "report14:30:10 alpha\nreport14:30:11 beta\n";
        let folded = compact_lossless(grep, "search");
        assert_eq!(folded, "report14\n30:10 alpha\n30:11 beta\n");
        assert_eq!(search_unheading_with(&folded, true), grep);
    }

    // ─── Windows backslash path listing fold (port of upstream bb3cacd23) ─

    #[test]
    fn path_heading_folds_windows_backslashes_only_when_listing() {
        let listing =
            "headroom\\proxy\\server.py\nheadroom\\proxy\\config.py\nheadroom\\proxy\\auth.py\n";
        assert_eq!(
            compact_lossless(listing, "paths"),
            listing,
            "without listing hint, backslashes stay untouched"
        );
        let folded = compact_lossless_with(listing, "paths", true);
        assert_eq!(folded, "headroom\\proxy\\\nserver.py\nconfig.py\nauth.py\n");
        assert_eq!(path_unheading_with(&folded, true), listing);
    }
}
