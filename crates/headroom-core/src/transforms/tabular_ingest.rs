//! Tabular-text compressor: bridges CSV/TSV/markdown tables to SmartCrusher.
//!
//! Raw tabular text has no native compressor — it would otherwise fall through
//! to plain-text Kompress, ignoring its row/column structure. This module
//! parses tabular text into a JSON array of records. The actual compression
//! is delegated to SmartCrusher (already in Rust).
//!
//! No new compression algorithm and no new CCR plumbing live here — only the
//! text→records bridge.

use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::OnceLock;

use crate::transforms::content_detector::{ContentType, detect_content_type};

// Mirrors content_detector's separator-cell pattern.
fn md_sep_cell_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^:?-{2,}:?$").unwrap())
}

fn fixed_width_splitter_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\s{2,}").unwrap())
}

// psql-style separator (`----+------+----`) and `(N rows)` footer.
fn psql_sep_line_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\s*-+(?:\+-+)+\s*$").unwrap())
}

fn table_footer_line_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^\s*\((\d+)\s+rows?\)\s*$").unwrap())
}

// What psql right-aligns: numbers, including `money` (`-$1,234.50`).
fn psql_numeric_cell_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(?:[-+]?[$€£¥]?[-+]?(?:\d[\d,]*(?:\.\d*)?|\.\d+)(?:[eE][-+]?\d+)?|NaN|[-+]?Infinity)$")
            .unwrap()
    })
}

/// Configuration for tabular-text compression.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TabularCompressorConfig {
    /// Pass-through to SmartCrusher's lossless renderer.
    pub compaction_format: String,
    /// Only keep SmartCrusher's output if it is strictly smaller.
    pub min_savings_chars: usize,
}

impl Default for TabularCompressorConfig {
    fn default() -> Self {
        Self {
            compaction_format: "csv-schema".to_string(),
            min_savings_chars: 1,
        }
    }
}

/// Result of tabular-text compression.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TabularCompressionResult {
    pub compressed: String,
    pub original: String,
    pub was_modified: bool,
    pub fmt: String,
    pub rows: usize,
    pub columns: usize,
    #[serde(default = "default_strategy")]
    pub strategy: String,
}

fn default_strategy() -> String {
    "tabular".to_string()
}

impl TabularCompressionResult {
    pub fn compression_ratio(&self) -> f64 {
        if self.original.is_empty() {
            return 0.0;
        }
        self.compressed.len() as f64 / self.original.len() as f64
    }
}

// ─── Parsers (text → headers + rows) ─────────────────────────────────────

/// Parse delimited text (CSV/TSV).
pub fn parse_csv(content: &str, delimiter: char) -> (Vec<String>, Vec<Vec<String>>) {
    let mut parsed: Vec<Vec<String>> = Vec::new();
    for line in content.lines() {
        let row: Vec<String> = line
            .split(delimiter)
            .map(|c| c.trim().to_string())
            .collect();
        if row.iter().any(|c| !c.is_empty()) {
            parsed.push(row);
        }
    }
    if parsed.is_empty() {
        return (vec![], vec![]);
    }
    let headers = parsed.remove(0);
    (headers, parsed)
}

/// Whether a double quote opened on the header line is still open at its end.
///
/// A quote opened on the header line swallows the following separator into a
/// CSV field, so the text is ordinary pipe-delimited CSV, not a psql table.
/// Doubled quotes are CSV escapes and do not toggle.
fn header_opens_quote(header: &str) -> bool {
    let mut open = false;
    let mut chars = header.chars();
    while let Some(c) = chars.next() {
        if c != '"' {
            continue;
        }
        if open && chars.as_str().starts_with('"') {
            chars.next();
        } else {
            open = !open;
        }
    }
    open
}

/// Remove psql's display padding from one column's raw cells.
///
/// psql writes one pad space after `|`, left-aligns text and right-aligns
/// numbers to the column's display `width`, then right-pads every column but
/// the last. So after the single pad space, a leading space is data (` C++`)
/// unless the column is right-aligned: every value then fills the display
/// width exactly. Trailing spaces in the last column are data too; in other
/// columns they cannot be told from the padding and are dropped. Returns
/// `None` when the padding cannot be told from the data.
fn psql_column_values(cells: &[String], width: usize, last: bool) -> Option<Vec<String>> {
    let mut values: Vec<String> = cells
        .iter()
        .map(|c| c.strip_prefix(' ').unwrap_or(c).to_string())
        .collect();
    if !last {
        for v in &mut values {
            *v = v.trim_end_matches(' ').to_string();
        }
    }
    // psql pads with ASCII spaces only; other whitespace (U+00A0) is data.
    let stripped: Vec<String> = values
        .iter()
        .map(|v| v.trim_start_matches(' ').to_string())
        .collect();
    if stripped == values {
        return Some(values);
    }
    // A value narrower than the display width is left-aligned text: its
    // leading spaces are data.
    if values
        .iter()
        .any(|v| !v.is_empty() && v.chars().count() != width)
    {
        return Some(values);
    }
    // Every value fills the width: the leading spaces are right-alignment
    // padding for a number, and indistinguishable from data otherwise.
    if stripped
        .iter()
        .all(|s| s.is_empty() || psql_numeric_cell_re().is_match(s))
    {
        return Some(stripped);
    }
    None
}

/// Parse an aligned `psql` pipe table (header + `----+----` + rows + optional `(N rows)`).
///
/// Returns `None` unless the input positively matches the structural `psql`
/// envelope (separator at line 1 with matching column count), leaving ordinary
/// pipe-delimited CSV files on the untouched [`parse_csv`] path so quoted
/// newlines and edge whitespace are never altered.
///
/// Also returns `None` (so the caller passes the text through) when the
/// separator sits inside a quoted CSV field opened on the header line, when a
/// row carries a psql continuation marker (`+` or `.` in place of the pad
/// space before `|`, or a trailing `+`), or when an `(N rows)` footer
/// disagrees with the parsed row count.
pub fn parse_psql_table(content: &str) -> Option<(Vec<String>, Vec<Vec<String>>)> {
    let normalized = content.replace("\r\n", "\n");
    let lines: Vec<&str> = normalized
        .split('\n')
        .filter(|ln| !ln.trim().is_empty())
        .collect();
    if lines.len() < 3 || !psql_sep_line_re().is_match(lines[1]) {
        return None;
    }
    if header_opens_quote(lines[0]) {
        return None;
    }
    let headers: Vec<String> = lines[0].split('|').map(|c| c.trim().to_string()).collect();
    let sep_cols = lines[1].matches('+').count() + 1;
    if headers.len() < 2 || headers.len() != sep_cols {
        return None;
    }
    let mut body = &lines[2..];
    let mut declared: Option<usize> = None;
    if let Some(caps) = table_footer_line_re().captures(body[body.len() - 1]) {
        declared = caps[1].parse().ok();
        body = &body[..body.len() - 1];
    }
    if body.is_empty() {
        return None;
    }
    let raw_rows: Vec<Vec<&str>> = body.iter().map(|ln| ln.split('|').collect()).collect();
    if raw_rows.iter().any(|r| r.len() != headers.len()) {
        return None;
    }
    // psql pads every cell with a space on both sides of `|`; a value that
    // wraps onto the next line puts `+` (or `.` in wrapped mode) before the
    // `|` instead, and wrapped mode starts the continuation with `.` after it.
    // Joining those lines back is not supported, so leave the table verbatim.
    for raw in &raw_rows {
        for (i, cell) in raw.iter().enumerate() {
            if i + 1 < raw.len() && !cell.ends_with(' ') {
                return None;
            }
            if i > 0 && !cell.is_empty() && !cell.starts_with(' ') {
                return None;
            }
        }
    }
    if declared.is_some_and(|n| n != raw_rows.len()) {
        return None;
    }
    // A trailing `+` in the last column is either a continuation marker or a
    // literal value such as `C++`. A continuation adds a physical row, so a
    // matching footer rules it out; without a footer, stay conservative.
    if declared.is_none()
        && raw_rows
            .iter()
            .any(|r| r[r.len() - 1].trim_end().ends_with('+'))
    {
        return None;
    }
    // Each separator segment spans a column's display width plus its two pad
    // spaces.
    let widths: Vec<usize> = lines[1]
        .split('+')
        .map(|seg| seg.trim().chars().count().saturating_sub(2))
        .collect();
    let mut columns: Vec<Vec<String>> = Vec::with_capacity(headers.len());
    for (i, width) in widths.iter().enumerate().take(headers.len()) {
        let cells: Vec<String> = raw_rows.iter().map(|r| r[i].to_string()).collect();
        columns.push(psql_column_values(&cells, *width, i == headers.len() - 1)?);
    }
    let rows: Vec<Vec<String>> = (0..raw_rows.len())
        .map(|r| columns.iter().map(|col| col[r].clone()).collect())
        .collect();
    Some((headers, rows))
}

/// Parse a markdown table, dropping the `|---|` separator row.
pub fn parse_markdown_table(content: &str) -> (Vec<String>, Vec<Vec<String>>) {
    let lines: Vec<&str> = content
        .lines()
        .filter(|ln| !ln.trim().is_empty() && ln.contains('|'))
        .collect();

    if lines.len() < 2 {
        return (vec![], vec![]);
    }

    fn split_row(row: &str) -> Vec<String> {
        row.trim()
            .trim_matches('|')
            .split('|')
            .map(|c| c.trim().to_string())
            .collect()
    }

    fn is_separator(row: &str) -> bool {
        let row_strs = split_row(row);
        let cells: Vec<&str> = row_strs
            .iter()
            .filter(|c| !c.is_empty())
            .map(|s| s.as_str())
            .collect();
        cells.len() >= 2 && cells.iter().all(|c| md_sep_cell_re().is_match(c))
    }

    let headers = split_row(lines[0]);
    let rows: Vec<Vec<String>> = lines[1..]
        .iter()
        .filter(|ln| !is_separator(ln))
        .map(|ln| split_row(ln))
        .collect();

    (headers, rows)
}

/// Parse whitespace-aligned columns (best-effort, ≥ 2 spaces as a gap).
pub fn parse_fixed_width(content: &str) -> (Vec<String>, Vec<Vec<String>>) {
    let lines: Vec<&str> = content.lines().filter(|ln| !ln.trim().is_empty()).collect();
    if lines.len() < 2 {
        return (vec![], vec![]);
    }
    let re = fixed_width_splitter_re();
    let headers: Vec<String> = re.split(lines[0].trim()).map(|s| s.to_string()).collect();
    let rows: Vec<Vec<String>> = lines[1..]
        .iter()
        .map(|ln| re.split(ln.trim()).map(|s| s.to_string()).collect())
        .collect();
    (headers, rows)
}

/// Zip headers with each row into dicts, padding/truncating to width.
pub fn to_records(headers: &[String], rows: &[Vec<String>]) -> Vec<HashMap<String, String>> {
    if headers.is_empty() {
        return vec![];
    }
    let width = headers.len();
    rows.iter()
        .map(|row| {
            let padded: Vec<&str> = row
                .iter()
                .map(|s| s.as_str())
                .chain(std::iter::repeat(""))
                .take(width)
                .collect();
            headers
                .iter()
                .zip(padded)
                .map(|(h, v)| (h.clone(), v.to_string()))
                .collect()
        })
        .collect()
}

/// Detect the tabular format and parse to (headers, rows, fmt).
/// Returns None if the content is not tabular.
pub fn parse_tabular(content: &str) -> Option<(Vec<String>, Vec<Vec<String>>, String)> {
    let detection = detect_content_type(content);
    if detection.content_type != ContentType::Tabular {
        return None;
    }

    let fmt = detection
        .metadata
        .get("format")
        .and_then(|v| v.as_str())
        .unwrap_or("csv");
    let (headers, rows) = match fmt {
        "markdown" => parse_markdown_table(content),
        "fixed_width" => parse_fixed_width(content),
        _ => {
            let delimiter = detection
                .metadata
                .get("delimiter")
                .and_then(|v| v.as_str())
                .and_then(|s| s.chars().next())
                .unwrap_or(',');
            if delimiter == '|' {
                match parse_psql_table(content) {
                    Some(parsed) => parsed,
                    None => parse_csv(content, delimiter),
                }
            } else {
                parse_csv(content, delimiter)
            }
        }
    };

    if headers.is_empty() || rows.is_empty() {
        return None;
    }
    // Ragged tables (rows whose cell count differs from the header count)
    // can't be zipped into records without shifting values under the wrong
    // column — a compressed table must never state facts the original
    // didn't (#1652). Treat them as non-tabular and pass through verbatim.
    let width = headers.len();
    if rows.iter().any(|row| row.len() != width) {
        return None;
    }
    // The detector finds fixed-width columns by single-space gutters, but the
    // parser splits on 2+ spaces, so a table like GNU `ls -l` can come back as
    // one cell per line. That is not a table; leave it verbatim.
    if fmt == "fixed_width" && width < 2 {
        return None;
    }
    Some((headers, rows, fmt.to_string()))
}

#[cfg(test)]
mod tests {

    #[test]
    fn single_column_fixed_width_is_not_a_table() {
        // Single-space separators: the detector sees aligned columns, but the
        // 2+-space splitter returns one cell per line.
        let ls = (1..=5)
            .map(|i| format!("-rw-r--r-- 1 a b {i} f{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let detection = detect_content_type(&ls);
        assert_eq!(detection.metadata["format"], "fixed_width");
        assert!(parse_tabular(&ls).is_none());
    }
    use super::*;

    const CSV: &str = "name,age,city\nAlice,30,NYC\nBob,25,LA\nCara,40,SF";
    const TSV: &str = "id\tval\tnote\n1\ta\tx\n2\tb\ty\n3\tc\tz";
    const MARKDOWN: &str =
        "| name | age |\n| --- | --- |\n| Alice | 30 |\n| Bob | 25 |\n| Cara | 40 |";

    // ── parse_csv ────────────────────────────────────────────────────────

    #[test]
    fn parse_csv_and_records() {
        let (headers, rows) = parse_csv(CSV, ',');
        assert_eq!(headers, vec!["name", "age", "city"]);
        assert_eq!(rows[0], vec!["Alice", "30", "NYC"]);
        let records = to_records(&headers, &rows);
        assert_eq!(records[1].get("name").unwrap(), "Bob");
        assert_eq!(records[1].get("age").unwrap(), "25");
        assert_eq!(records[1].get("city").unwrap(), "LA");
    }

    #[test]
    fn parse_csv_blank_returns_empty() {
        let (headers, rows) = parse_csv("   \n  \n", ',');
        assert!(headers.is_empty());
        assert!(rows.is_empty());
    }

    #[test]
    fn parse_tsv() {
        let (headers, rows) = parse_csv(TSV, '\t');
        assert_eq!(headers, vec!["id", "val", "note"]);
        assert_eq!(rows.len(), 3);
    }

    // ── parse_markdown_table ─────────────────────────────────────────────

    #[test]
    fn parse_markdown_table_drops_separator() {
        let (headers, rows) = parse_markdown_table(MARKDOWN);
        assert_eq!(headers, vec!["name", "age"]);
        assert!(rows.iter().any(|r| r[0] == "Alice" && r[1] == "30"));
        for row in &rows {
            for cell in row {
                assert!(!cell.contains("---"));
            }
        }
    }

    #[test]
    fn parse_markdown_table_too_short_returns_empty() {
        let (headers, rows) = parse_markdown_table("| only one row |");
        assert!(headers.is_empty());
        assert!(rows.is_empty());
    }

    // ── parse_fixed_width ────────────────────────────────────────────────

    #[test]
    fn parse_fixed_width_basic() {
        let (headers, rows) =
            parse_fixed_width("name    age   city\nAlice   30    NYC\nBob     25    LA");
        assert_eq!(headers, vec!["name", "age", "city"]);
        assert_eq!(rows[0], vec!["Alice", "30", "NYC"]);
    }

    #[test]
    fn parse_fixed_width_too_short_returns_empty() {
        let (headers, rows) = parse_fixed_width("a single line");
        assert!(headers.is_empty());
        assert!(rows.is_empty());
    }

    // ── to_records ───────────────────────────────────────────────────────

    #[test]
    fn to_records_empty_headers_returns_empty() {
        assert!(to_records(&[], &[vec!["a".to_string(), "b".to_string()]]).is_empty());
    }

    // ── parse_tabular ────────────────────────────────────────────────────

    #[test]
    fn parse_tabular_returns_none_for_non_tabular() {
        assert!(parse_tabular("just a normal paragraph here").is_none());
    }

    #[test]
    fn parse_tabular_csv() {
        let result = parse_tabular(CSV);
        assert!(result.is_some());
        let (headers, rows, fmt) = result.unwrap();
        assert_eq!(fmt, "csv");
        assert_eq!(headers, vec!["name", "age", "city"]);
        assert_eq!(rows.len(), 3);
    }

    #[test]
    fn parse_tabular_markdown() {
        let result = parse_tabular(MARKDOWN);
        assert!(result.is_some());
        let (_, _, fmt) = result.unwrap();
        assert_eq!(fmt, "markdown");
    }

    #[test]
    fn parse_tabular_none_when_no_data_rows_survive() {
        // Header + separator only, no data rows
        assert!(parse_tabular("| a | b |\n| --- | --- |\n| --- | --- |").is_none());
    }

    // ── TabularCompressionResult ─────────────────────────────────────────

    #[test]
    fn compression_ratio_zero_for_empty_original() {
        let result = TabularCompressionResult {
            compressed: String::new(),
            original: String::new(),
            was_modified: false,
            fmt: "csv".to_string(),
            rows: 0,
            columns: 0,
            strategy: "tabular".to_string(),
        };
        assert_eq!(result.compression_ratio(), 0.0);
    }

    #[test]
    fn compression_ratio_normal() {
        let result = TabularCompressionResult {
            compressed: "abc".to_string(),
            original: "abcdef".to_string(),
            was_modified: true,
            fmt: "csv".to_string(),
            rows: 1,
            columns: 3,
            strategy: "tabular".to_string(),
        };
        assert!((result.compression_ratio() - 0.5).abs() < f64::EPSILON);
    }

    // ── verbose markdown ─────────────────────────────────────────────────

    fn verbose_markdown(rows: usize) -> String {
        let body: String = (0..rows)
            .map(|i| {
                format!(
                    "| user_{} | {} | city_{} | active | engineering |",
                    i,
                    20 + i,
                    i % 5
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        format!(
            "| name | age | city | status | dept |\n| --- | --- | --- | --- | --- |\n{}",
            body
        )
    }

    #[test]
    fn parse_verbose_markdown() {
        let content = verbose_markdown(40);
        let (headers, rows) = parse_markdown_table(&content);
        assert_eq!(headers, vec!["name", "age", "city", "status", "dept"]);
        assert_eq!(rows.len(), 40);
    }

    // Ragged tables must pass through verbatim (parity: c7665ca0). A row whose
    // cell count differs from the header can't be zipped without misattributing
    // columns (#1652), so parse_tabular returns None and the content is left as-is.
    #[test]
    fn parse_tabular_rejects_ragged_markdown() {
        let ragged = "| a | b | c |\n| --- | --- | --- |\n| 1 | 2 | 3 |\n| 4 | 5 |";
        assert!(parse_tabular(ragged).is_none());
    }

    #[test]
    fn parse_tabular_accepts_aligned_markdown() {
        let aligned = "| a | b | c |\n| --- | --- | --- |\n| 1 | 2 | 3 |\n| 4 | 5 | 6 |";
        let parsed = parse_tabular(aligned).expect("aligned table should parse");
        assert_eq!(parsed.0, vec!["a", "b", "c"]);
        assert_eq!(parsed.1.len(), 2);
    }

    // ── psql pipe tables (upstream 4372d7128) ───────────────────────────

    fn psql_rows(count: usize, last_col: impl Fn(usize) -> &'static str) -> Vec<String> {
        (1..=count)
            .map(|i| format!("{i:3} | sample | {}", last_col(i)))
            .collect()
    }

    #[test]
    fn psql_footer_count_match_parses() {
        let mut lines = vec![
            " id | name   |  role  ".to_string(),
            "----+--------+--------".to_string(),
        ];
        lines.extend(psql_rows(20, |_| "member"));
        lines.push("(20 rows)".to_string());
        let text = lines.join("\n");
        let (headers, rows, _) = parse_tabular(&text).expect("matching footer should parse");
        assert_eq!(headers, vec!["id", "name", "role"]);
        assert_eq!(rows.len(), 20);
        assert_eq!(rows[0], vec!["1", "sample", "member"]);
    }

    #[test]
    fn psql_footer_count_mismatch_passes_through() {
        let mut lines = vec![
            " id | name   |  role  ".to_string(),
            "----+--------+--------".to_string(),
        ];
        lines.extend(psql_rows(20, |_| "member"));
        lines.push("(19 rows)".to_string());
        assert!(parse_tabular(&lines.join("\n")).is_none());
    }

    #[test]
    fn psql_continuation_lines_pass_through() {
        // A wrapped value marks its continuation with `+` before the `|`.
        for (role, footer) in [("member", Some("(20 rows)")), ("", None), ("member", None)] {
            let mut lines = vec![
                " id | name   |  role  ".to_string(),
                "----+--------+--------".to_string(),
                format!("  1 | first +| {role}"),
                "    | second | ".to_string(),
            ];
            lines.extend((2..=20).map(|i| format!("{i:3} | sample | {role}")));
            if let Some(footer) = footer {
                lines.push(footer.to_string());
            }
            let text = lines.join("\n");
            assert!(
                parse_tabular(&text).is_none(),
                "continuation must pass through: {role:?} {footer:?}"
            );
        }
    }

    #[test]
    fn separator_inside_quoted_pipe_csv_header_is_not_psql() {
        let mut lines = vec![
            "id|role|\"notes".to_string(),
            "----+----+----".to_string(),
            "1|long_repeated_group|extra\"".to_string(),
        ];
        lines.extend((2..=21).map(|i| format!("{i}|long_repeated_group|\"  note {i}  \"")));
        let text = lines.join("\n");
        // The quote opened on the header swallows the separator line: this is
        // ordinary pipe CSV, never a psql table.
        assert!(parse_psql_table(&text).is_none());
    }

    #[test]
    fn psql_literal_trailing_plus_with_matching_footer_parses() {
        let mut lines = vec![" id | language ".to_string(), "----+----------".to_string()];
        lines.extend((1..=40).map(|i| format!("{i:3} | C++")));
        lines.push("(40 rows)".to_string());
        let (_, rows, _) = parse_tabular(&lines.join("\n")).expect("footer rules out continuation");
        assert_eq!(rows.len(), 40);
        assert_eq!(rows[0], vec!["1", "C++"]);
    }

    #[test]
    fn psql_last_column_keeps_trailing_spaces() {
        let mut lines = vec![" id | language ".to_string(), "----+----------".to_string()];
        lines.extend(
            (1..=40).map(|i| format!("{i:3} | {}", if i % 2 == 1 { "C++ " } else { "C++" })),
        );
        lines.push("(40 rows)".to_string());
        let (_, rows, _) = parse_tabular(&lines.join("\n")).expect("psql table should parse");
        assert_eq!(rows[0][1], "C++ ");
        assert_eq!(rows[1][1], "C++");
    }

    #[test]
    fn psql_crlf_line_endings_do_not_leak_into_values() {
        let mut lines = vec![" id | language ".to_string(), "----+----------".to_string()];
        lines.extend(
            (1..=40).map(|i| format!("{i:3} | {}", if i % 2 == 1 { "C++ " } else { "member" })),
        );
        lines.push("(40 rows)".to_string());
        let (_, rows, _) =
            parse_tabular(&lines.join("\r\n")).expect("CRLF psql table should parse");
        assert_eq!(rows[0][1], "C++ ");
        assert_eq!(rows[1][1], "member");
        assert!(rows.iter().flatten().all(|cell| !cell.contains('\r')));
    }
}
