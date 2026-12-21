//! Unit tests for `log_compressor`.

use super::*;
use crate::ccr::InMemoryCcrStore;

fn cmp() -> LogCompressor {
    LogCompressor::new(LogCompressorConfig::default())
}

fn pytest_failure_log(failure_count: usize, mixed: bool) -> Vec<String> {
    let mut lines = (0..50)
        .map(|i| format!("setup output line {i}"))
        .collect::<Vec<_>>();
    lines.push(
        "=========================== short test summary info ===========================".into(),
    );
    for i in 0..failure_count {
        let status = if mixed && i % 4 == 0 {
            "ERROR"
        } else {
            "FAILED"
        };
        let suffix = if i % 3 == 0 {
            " - AssertionError: expected value"
        } else {
            ""
        };
        lines.push(format!(
            "{status} tests/test_generated.py::test_case{i}{suffix}"
        ));
    }
    lines.push(format!(
        "========================= {failure_count} failed in 1.00s ========================="
    ));
    lines
}

fn malformed_short_summary_diagnostic_log() -> Vec<String> {
    let mut lines = (0..50)
        .map(|i| format!("INFO setup output {i}"))
        .collect::<Vec<_>>();
    lines.push("=== diagnostic: short test summary info unavailable".into());
    lines.extend((0..10).map(|i| format!("FAILED outside.py::test_{i}")));
    lines.extend((10..20).map(|i| format!("ERROR outside.py::test_{i}")));
    lines
}

#[test]
fn detects_pytest_format() {
    let c = cmp();
    let lines = [
        "============================= test session starts =============================",
        "collected 15 items",
        "tests/test_foo.py::test_basic PASSED [  6%]",
        "FAILED tests/test_foo.py::test_edge",
    ];
    assert_eq!(c.detect_format(&lines), LogFormat::Pytest);
}

#[test]
fn detects_npm_format() {
    let c = cmp();
    let lines = ["npm WARN deprecated x", "npm ERR! something"];
    assert_eq!(c.detect_format(&lines), LogFormat::Npm);
}

#[test]
fn detects_cargo_format() {
    let c = cmp();
    let lines = ["   Compiling app v0.1.0", "warning: unused variable"];
    assert_eq!(c.detect_format(&lines), LogFormat::Cargo);
}

#[test]
fn detects_jest_format() {
    let c = cmp();
    let lines = ["PASS src/app.test.js", "Test Suites: 1 failed"];
    assert_eq!(c.detect_format(&lines), LogFormat::Jest);
}

#[test]
fn detects_make_format() {
    let c = cmp();
    let lines = ["make[1]: Entering directory", "gcc -c main.c"];
    assert_eq!(c.detect_format(&lines), LogFormat::Make);
}

#[test]
fn detects_generic_for_unrecognised_input() {
    let c = cmp();
    let lines = ["INFO Starting application", "DEBUG Initializing"];
    assert_eq!(c.detect_format(&lines), LogFormat::Generic);
}

#[test]
fn level_classifier_word_boundary_matches() {
    let c = cmp();
    let lines = c.parse_lines(&["ERROR: critical", "warning: x", "INFO: x", "no level here"]);
    assert_eq!(lines[0].level, LogLevel::Error);
    assert_eq!(lines[1].level, LogLevel::Warn);
    assert_eq!(lines[2].level, LogLevel::Info);
    assert_eq!(lines[3].level, LogLevel::Unknown);
}

#[test]
fn level_classifier_does_not_overfire_on_substrings() {
    let c = cmp();
    // Lines containing a level word as a substring of another word
    // SHOULD NOT match (word-boundary check).
    let lines = c.parse_lines(&["informant arrested", "errorless code", "warned-off"]);
    assert_eq!(lines[0].level, LogLevel::Unknown);
    assert_eq!(lines[1].level, LogLevel::Unknown);
    assert_eq!(lines[2].level, LogLevel::Unknown);
}

#[test]
fn level_classifier_covers_every_level() {
    let c = cmp();
    let cases: &[(&str, LogLevel)] = &[
        ("ERROR: something went wrong", LogLevel::Error),
        ("error: file not found", LogLevel::Error),
        ("Error: Invalid input", LogLevel::Error),
        ("FATAL: system crash", LogLevel::Error),
        ("fatal error occurred", LogLevel::Error),
        ("CRITICAL: database down", LogLevel::Error),
        ("FAIL tests/test_foo.py", LogLevel::Fail),
        ("FAILED to connect", LogLevel::Fail),
        ("Test failed", LogLevel::Fail),
        ("WARN: deprecated function", LogLevel::Warn),
        ("WARNING: low disk space", LogLevel::Warn),
        ("warning: unused variable", LogLevel::Warn),
        ("INFO: starting process", LogLevel::Info),
        ("info starting", LogLevel::Info),
        ("DEBUG: variable x = 5", LogLevel::Debug),
        ("debug mode enabled", LogLevel::Debug),
        ("TRACE: entering function", LogLevel::Trace),
        ("Just some regular text", LogLevel::Unknown),
    ];
    for (line, expected) in cases {
        let parsed = c.parse_lines(&[line]);
        assert_eq!(parsed[0].level, *expected, "level for {line:?}");
    }
}

#[test]
fn score_line_orders_levels_and_boosts() {
    let line = |level: LogLevel, is_stack_trace: bool, is_summary: bool| LogLine {
        line_number: 0,
        content: String::new(),
        level,
        is_stack_trace,
        is_summary,
        low_confidence_error: false,
        score: 0.0,
    };
    let info = score_log_line(&line(LogLevel::Info, false, false));
    assert!(score_log_line(&line(LogLevel::Error, false, false)) > info);
    assert!(score_log_line(&line(LogLevel::Fail, false, false)) > info);
    assert_eq!(score_log_line(&line(LogLevel::Warn, false, false)), 0.5);
    let plain = score_log_line(&line(LogLevel::Unknown, false, false));
    assert!(score_log_line(&line(LogLevel::Unknown, true, false)) > plain);
    assert!(score_log_line(&line(LogLevel::Unknown, false, true)) > plain);
}

#[test]
fn recognizes_pytest_short_summary_entries_by_section_and_line_number() {
    let lines = [
        "FAILED outside.py::test_lookalike",
        "================ short test summary info ================",
        "FAILED tests/test_a.py::test_short",
        "ERROR tests/test_b.py::test_long - RuntimeError: boom",
        "not a summary entry",
        "================ 2 failed in 0.1s ================",
        "FAILED outside.py::test_after",
        "=== short test summary info ===",
        "FAILED tests/test_c.py::test_eof - assertion failed",
    ];

    let entries = pytest_short_summary_entries(&lines);
    assert_eq!(
        entries,
        BTreeMap::from([
            (2, "tests/test_a.py::test_short".to_string()),
            (3, "tests/test_b.py::test_long".to_string()),
            (8, "tests/test_c.py::test_eof".to_string()),
        ])
    );

    let parsed = cmp().parse_lines(&lines);
    assert!(!parsed[0].is_summary);
    assert!(parsed[2].is_summary);
    assert!(parsed[3].is_summary);
    assert!(!parsed[6].is_summary);
    assert!(parsed[8].is_summary);
}

#[test]
fn recognizes_complete_crlf_short_summary_separators_and_preserves_content() {
    let lines = [
        "=== diagnostic: short test summary info unavailable\r",
        "FAILED outside.py::test_before\r",
        "=== short test summary info ===\r",
        "FAILED tests/test_a.py::test_short\r",
        "ERROR tests/test_b.py::test_long - RuntimeError: boom\r",
        "=== 2 failed in 0.1s ===\r",
        "FAILED outside.py::test_after\r",
        "=== short test summary info ===\r",
        "FAILED tests/test_c.py::test_eof - AssertionError\r",
    ];

    let entries = pytest_short_summary_entries(&lines);
    assert_eq!(
        entries,
        BTreeMap::from([
            (3, "tests/test_a.py::test_short".to_string()),
            (4, "tests/test_b.py::test_long".to_string()),
            (8, "tests/test_c.py::test_eof".to_string()),
        ])
    );

    let parsed = cmp().parse_lines(&lines);
    assert!(!parsed[1].is_summary);
    assert!(parsed[3].is_summary);
    assert!(parsed[4].is_summary);
    assert!(!parsed[6].is_summary);
    assert!(parsed[8].is_summary);
    assert_eq!(parsed[3].content, lines[3]);
}

#[test]
fn keeps_all_crlf_short_summary_entries_with_non_binding_cap() {
    let contents = pytest_failure_log(20, true)
        .into_iter()
        .map(|line| format!("{line}\r"))
        .collect::<Vec<_>>();
    let lines = contents.iter().map(String::as_str).collect::<Vec<_>>();
    let c = LogCompressor::new(LogCompressorConfig {
        max_errors: 2,
        error_context_lines: 0,
        max_total_lines: 1_000,
        min_lines_for_ccr: 50,
        enable_ccr: false,
        ..Default::default()
    });

    let parsed = c.parse_lines(&lines);
    let mut selection_stats = LogCompressorStats::default();
    let selected = c.select_lines(&parsed, 1_000.0, &mut selection_stats);
    assert_eq!(selection_stats.lines_dropped_by_global_cap, 0);
    for i in 0..20 {
        let expected_id = format!("tests/test_generated.py::test_case{i}");
        assert!(
            selected
                .iter()
                .any(|line| line.content.contains(&expected_id))
        );
    }

    let (result, compression_stats) = c.compress(&contents.join("\n"), 1_000.0);
    assert_eq!(compression_stats.lines_dropped_by_global_cap, 0);
    assert!(result.compressed_line_count < result.original_line_count);
    for i in 0..20 {
        let expected = format!("tests/test_generated.py::test_case{i}");
        assert!(
            result
                .compressed
                .lines()
                .any(|line| line.contains(&expected))
        );
    }
}

#[test]
fn malformed_short_summary_diagnostic_does_not_recognize_protect_or_name_entries() {
    let contents = malformed_short_summary_diagnostic_log();
    let lines = contents.iter().map(String::as_str).collect::<Vec<_>>();
    assert_eq!(lines.len(), 71);
    assert!(pytest_short_summary_entries(&lines).is_empty());

    for keep_summary_lines in [false, true] {
        let c = LogCompressor::new(LogCompressorConfig {
            max_errors: 2,
            error_context_lines: 0,
            keep_summary_lines,
            max_total_lines: 1_000,
            enable_ccr: false,
            ..Default::default()
        });
        let parsed = c.parse_lines(&lines);
        assert!(parsed[51..].iter().all(|line| !line.is_summary));

        let mut selection_stats = LogCompressorStats::default();
        let selected = c.select_lines(&parsed, 1_000.0, &mut selection_stats);
        assert_eq!(selection_stats.lines_dropped_by_global_cap, 0);
        let selected_lookalikes = selected
            .iter()
            .filter(|line| matches!(line.level, LogLevel::Error | LogLevel::Fail))
            .map(|line| line.line_number)
            .collect::<Vec<_>>();
        assert_eq!(selected_lookalikes, vec![51, 60, 61, 70]);

        let (output, _) = c.format_output(&selected, &parsed);
        assert!(!output.contains("; omitted: "));
    }
}

#[test]
fn keeps_all_short_summary_entries_with_non_binding_cap() {
    for (failure_count, mixed) in [(15, false), (16, false), (20, true), (200, false)] {
        let lines = pytest_failure_log(failure_count, mixed);
        let refs = lines.iter().map(String::as_str).collect::<Vec<_>>();
        let c = LogCompressor::new(LogCompressorConfig {
            max_errors: 10,
            error_context_lines: 0,
            max_total_lines: 1_000,
            min_lines_for_ccr: 50,
            enable_ccr: false,
            ..Default::default()
        });

        let parsed = c.parse_lines(&refs);
        let mut selection_stats = LogCompressorStats::default();
        let selected = c.select_lines(&parsed, 1_000.0, &mut selection_stats);
        assert_eq!(selection_stats.lines_dropped_by_global_cap, 0);
        let selected_contents = selected
            .iter()
            .map(|line| line.content.as_str())
            .collect::<BTreeSet<_>>();
        for i in 0..failure_count {
            let expected_id = format!("tests/test_generated.py::test_case{i}");
            assert!(
                selected_contents.iter().any(|line| {
                    line.strip_prefix("FAILED ")
                        .or_else(|| line.strip_prefix("ERROR "))
                        .map(|rest| rest.split_once(" - ").map_or(rest, |(id, _)| id))
                        == Some(expected_id.as_str())
                }),
                "test_case{i} was not retained for {failure_count} failures"
            );
        }

        let content = lines.join("\n");
        let (result, compression_stats) = c.compress(&content, 1_000.0);
        assert_eq!(compression_stats.lines_dropped_by_global_cap, 0);
        assert!(result.compressed_line_count < result.original_line_count);
        for i in 0..failure_count {
            let expected_id = format!("tests/test_generated.py::test_case{i}");
            assert!(
                result.compressed.lines().any(|line| {
                    line.strip_prefix("FAILED ")
                        .or_else(|| line.strip_prefix("ERROR "))
                        .map(|rest| rest.split_once(" - ").map_or(rest, |(id, _)| id))
                        == Some(expected_id.as_str())
                }),
                "test_case{i} was not in compressed output for {failure_count} failures"
            );
        }
    }
}

/// The issue #3814 reproduction shape, with a distinct `E ` message per
/// failure so tests can tell which failure's detail survived.
fn pytest_issue_log(failure_count: usize) -> String {
    let mut lines = vec![
        "============================= test session starts ============================="
            .to_string(),
        "collected 400 items".to_string(),
        String::new(),
    ];
    lines.extend(
        (0..40)
            .map(|i| format!("tests/test_module_{i:02}.py ..........................  [ {i:2}%]")),
    );
    lines.push(
        "=================================== FAILURES ==================================".into(),
    );
    for i in 1..=failure_count {
        lines.extend([
            format!("____________________ test_case{i:03} ____________________"),
            String::new(),
            ">       assert result == expected".to_string(),
            format!("E       AssertionError: mismatch in test_case{i:03}"),
            String::new(),
            "tests/t.py:42: AssertionError".to_string(),
        ]);
    }
    lines.push(
        "=========================== short test summary info ===========================".into(),
    );
    lines.extend(
        (1..=failure_count)
            .map(|i| format!("FAILED tests/t.py::test_case{i:03} - AssertionError: mismatch")),
    );
    lines.push(format!(
        "=============== {failure_count} failed, 380 passed in 41.02s =============="
    ));
    lines.join("\n")
}

#[test]
fn binding_cap_reserves_pytest_totals_and_first_error_line() {
    for failure_count in [60, 200] {
        let (result, stats) = cmp().compress(&pytest_issue_log(failure_count), 1.0);
        assert!(stats.lines_dropped_by_global_cap > 0, "{failure_count}");
        let out = &result.compressed;
        assert!(
            out.contains(&format!("{failure_count} failed, 380 passed")),
            "totals line dropped at {failure_count}: {out}"
        );
        assert!(
            out.contains("E       AssertionError: mismatch in test_case001"),
            "first failure's E line dropped at {failure_count}: {out}"
        );

        // Every entry is still kept or named: kept + listed + K == total.
        let kept = out
            .lines()
            .filter(|l| l.starts_with("FAILED tests/t.py::"))
            .count();
        let marker = out.lines().last().unwrap();
        let named = marker
            .split("; omitted: ")
            .nth(1)
            .expect("omitted entries must be named")
            .trim_end_matches(']');
        let listed = named.split(", ").filter(|p| !p.starts_with('+')).count();
        let overflow = named
            .rsplit(", +")
            .next()
            .and_then(|tail| tail.strip_suffix(" more"))
            .map_or(0, |k| k.parse::<usize>().unwrap());
        assert_eq!(kept + listed + overflow, failure_count, "{marker}");
    }
}

#[test]
fn global_cap_precedence_is_flag_dependent_and_deterministic() {
    let mut contents = (0..10)
        .map(|i| format!("FAILED traceback.py::test_early_{i}\r"))
        .collect::<Vec<_>>();
    contents.push("================ short test summary info ================\r".into());
    contents.extend((0..10).map(|i| format!("FAILED tests/test_summary.py::test_summary_{i}\r")));
    contents.push("================ 10 failed in 0.1s ================\r".into());
    let lines = contents.iter().map(String::as_str).collect::<Vec<_>>();

    // keep_summary_lines=true: the totals line (21) is reserved, and the
    // short-summary entries win the remaining equal-score ties.
    for (keep_summary_lines, expected) in [
        (true, (11..20).chain([21]).collect::<Vec<_>>()),
        (false, (0..10).collect::<Vec<_>>()),
    ] {
        let c = LogCompressor::new(LogCompressorConfig {
            max_errors: 20,
            error_context_lines: 0,
            keep_summary_lines,
            max_total_lines: 10,
            ..Default::default()
        });
        let parsed = c.parse_lines(&lines);
        let mut stats = LogCompressorStats::default();
        let selected = c.select_lines(&parsed, 1.0, &mut stats);
        assert!(
            stats.lines_dropped_by_global_cap > 0,
            "keep_summary_lines={keep_summary_lines}"
        );
        assert_eq!(
            selected
                .iter()
                .map(|line| line.line_number)
                .collect::<Vec<_>>(),
            expected
        );
    }
}

#[test]
fn fixed_in_3e5_chained_exception_traces_survive_blank_lines() {
    // Python machine terminated stack trace on first blank line,
    // dropping subsequent frames in chained-exception traces. The
    // Rust dispatcher continues across blank lines for Python tracebacks.
    let c = cmp();
    let lines = c.parse_lines(&[
        "Traceback (most recent call last):",
        "  File \"a.py\", line 1, in <module>",
        "ValueError: x",
        "",
        "During handling of the above exception, another exception occurred:",
        "",
        "Traceback (most recent call last):",
        "  File \"b.py\", line 2, in <module>",
        "RuntimeError: y",
    ]);
    // First trace: lines 0-2 (header, frame, terminator)
    // Blank lines (3, 5): kept inside trace, NOT terminating
    // The "During handling..." line is a Traceback continuation marker
    // Second trace re-opens at line 6 with a fresh "Traceback ..." header
    for (i, expect) in [
        (0, true),
        (1, true),
        (2, true),
        (3, true),
        (4, true),
        (5, true),
        (6, true),
        (7, true),
        (8, true),
    ] {
        assert_eq!(
            lines[i].is_stack_trace, expect,
            "line {}: '{}' expected is_stack_trace={}",
            i, lines[i].content, expect
        );
    }
}

#[test]
fn fixed_in_3e5_dedupe_preserves_distinct_messages() {
    // Python normalised digits/paths/hex globally, which collapsed
    // these two distinct errors at different addresses into one.
    let c = cmp();
    let warnings = vec![
        LogLine::new(0, "segfault at 0xdeadbeef in thread main"),
        LogLine::new(1, "heap overflow at 0xcafef00d in thread worker"),
    ];
    let deduped = c.dedupe_similar(warnings);
    // Different message prefixes = distinct entries.
    assert_eq!(deduped.len(), 2);
}

#[test]
fn dedupe_collapses_genuinely_repeated_warnings() {
    let c = cmp();
    let warnings = vec![
        LogLine::new(0, "warning: file /tmp/a/123 issue"),
        LogLine::new(1, "warning: file /tmp/b/999 issue"),
    ];
    let deduped = c.dedupe_similar(warnings);
    assert_eq!(deduped.len(), 1);
}

#[test]
fn select_lines_caps_global_total() {
    let c = LogCompressor::new(LogCompressorConfig {
        max_total_lines: 12,
        stack_trace_max_lines: 2,
        min_lines_for_ccr: 1, // exercise full pipeline on small inputs
        ..Default::default()
    });
    // 60 INFO lines (low score) + a couple of errors (high score).
    let mut content = String::new();
    for i in 0..60 {
        content.push_str(&format!("INFO line {}\n", i));
    }
    content.push_str("ERROR something exploded\n");
    content.push_str("ERROR another failure\n");
    let (result, stats) = c.compress(&content, 1.0);
    assert!(result.compressed_line_count <= 12);
    assert_eq!(stats.format, Some(LogFormat::Generic));
    assert!(stats.lines_dropped_by_global_cap > 0 || result.compressed_line_count <= 12);
}

#[test]
fn empty_input_returns_unchanged() {
    let c = cmp();
    let (result, _) = c.compress("a\nb\nc", 1.0);
    // Below min_lines_for_ccr (50) → verbatim.
    assert_eq!(result.compressed, "a\nb\nc");
    assert_eq!(result.compression_ratio, 1.0);
}

#[test]
fn ccr_marker_emitted_when_thresholds_clear() {
    let c = LogCompressor::new(LogCompressorConfig {
        max_total_lines: 5,
        min_lines_for_ccr: 5,
        min_compression_ratio_for_ccr: 0.95, // permissive for the test
        ..Default::default()
    });
    let mut content = String::new();
    for i in 0..50 {
        content.push_str(&format!("INFO line {}\n", i));
    }
    content.push_str("ERROR boom\n");
    let store = InMemoryCcrStore::new();
    let (result, stats) = c.compress_with_store(&content, 1.0, Some(&store));
    assert!(result.cache_key.is_some(), "cache_key should be populated");
    assert!(stats.ccr_emitted);
    let key = result.cache_key.as_ref().unwrap();
    assert_eq!(store.get(key).unwrap(), content);
}

#[test]
fn failed_ccr_put_returns_input_unchanged() {
    // Upstream 185454be: a marker whose original never reached the
    // store points at a hash the model cannot fetch.
    struct Refusing;
    impl CcrStore for Refusing {
        fn put(&self, _: &str, _: &str) -> bool {
            false
        }
        fn get(&self, _: &str) -> Option<String> {
            None
        }
        fn len(&self) -> usize {
            0
        }
    }
    let c = LogCompressor::new(LogCompressorConfig {
        max_total_lines: 5,
        min_lines_for_ccr: 5,
        min_compression_ratio_for_ccr: 0.95,
        ..Default::default()
    });
    let mut content = String::new();
    for i in 0..50 {
        content.push_str(&format!("INFO line {}\n", i));
    }
    content.push_str("ERROR boom\n");
    let (result, stats) = c.compress_with_store(&content, 1.0, Some(&Refusing));
    assert_eq!(result.compressed, content);
    assert!(result.cache_key.is_none());
    assert!(!stats.ccr_emitted);
}

#[test]
fn ccr_marker_includes_error_types_and_files_when_available() {
    let c = LogCompressor::new(LogCompressorConfig {
        max_total_lines: 15,
        max_errors: 2,
        min_lines_for_ccr: 5,
        min_compression_ratio_for_ccr: 0.95,
        ..Default::default()
    });
    let mut content = String::new();
    for i in 0..10 {
        content.push_str(&format!("INFO line {}\n", i));
    }
    // 15 distinct error codes across 15 distinct files -- well beyond
    // max_total_lines=15 and max_errors=2, so most must be dropped and
    // should surface in the marker's descriptor.
    let codes = [
        "E0425", "E0308", "E0599", "E0382", "E0502", "E0106", "E0433", "E0603", "E0507", "E0716",
        "E0499", "E0658", "E0308", "E0596", "E0277",
    ];
    for (i, code) in codes.iter().enumerate() {
        content.push_str(&format!(
            "error[{code}]: real distinct compile error #{i}\n"
        ));
        content.push_str(&format!(" --> src/module_{i}.rs:{}:1\n", i + 1));
    }

    let store = InMemoryCcrStore::new();
    let (result, stats) = c.compress_with_store(&content, 1.0, Some(&store));
    assert!(stats.ccr_emitted, "expected a CCR marker to be emitted");
    let compressed = &result.compressed;
    assert!(
        compressed.contains("exception type"),
        "marker should describe dropped exception types: {compressed}"
    );
    assert!(
        compressed.contains("file"),
        "marker should describe dropped files: {compressed}"
    );
    // The retrieval contract must survive unchanged: downstream marker
    // detection (Python `CCR_RETRIEVAL_MARKER_RE`, `tool_injection.py`)
    // keys off this exact substring.
    assert!(compressed.contains("Retrieve more: hash="));
}

#[test]
fn summarize_omitted_excludes_error_type_and_file_visible_in_kept_lines() {
    // KeyError/foo.py appear in both a kept line and a dropped line;
    // ValueError/bar.py appear only in a dropped line. The descriptor
    // must describe only what retrieval would actually add, so the
    // dropped-but-also-visible pair should not be repeated. File names
    // themselves are never printed (the marker only counts distinct
    // files), so this is checked via the file count, not file text.
    let all_lines = vec![
        LogLine::new(0, "KeyError: 'port'"),
        LogLine::new(1, "File \"foo.py\", line 3"),
        LogLine::new(2, "KeyError: 'port'"),
        LogLine::new(3, "File \"foo.py\", line 9"),
        LogLine::new(4, "ValueError: bad literal"),
        LogLine::new(5, "File \"bar.py\", line 1"),
    ];
    // Lines 0 and 1 survive compression; 2-5 are dropped.
    let selected = vec![all_lines[0].clone(), all_lines[1].clone()];

    let descriptor = summarize_omitted(&all_lines, &selected);

    assert!(
        !descriptor.contains("KeyError"),
        "KeyError is already visible in a kept line, should not repeat: {descriptor}"
    );
    assert!(
        descriptor.contains("ValueError"),
        "ValueError only appears in dropped lines, should be described: {descriptor}"
    );
    // Only bar.py should count: foo.py is excluded because it's also
    // extractable from a kept line (line 1), so the dropped-file count
    // must be 1, not 2.
    assert_eq!(descriptor, ": 1 file, 1 exception type (ValueError)");
}

#[test]
fn ccr_marker_descriptor_empty_when_nothing_extractable() {
    // Plain INFO/ERROR content with no exception-type or file-path
    // shaped lines: the descriptor must stay empty rather than
    // fabricate a label, and the pre-existing marker shape must be
    // unchanged for content this feature has nothing to say about.
    let c = LogCompressor::new(LogCompressorConfig {
        max_total_lines: 5,
        min_lines_for_ccr: 5,
        min_compression_ratio_for_ccr: 0.95,
        ..Default::default()
    });
    let mut content = String::new();
    for i in 0..50 {
        content.push_str(&format!("INFO line {}\n", i));
    }
    content.push_str("ERROR boom\n");
    let store = InMemoryCcrStore::new();
    let (result, _stats) = c.compress_with_store(&content, 1.0, Some(&store));
    assert!(result.compressed.contains("lines compressed to"));
    assert!(!result.compressed.contains("exception type"));
    assert!(!result.compressed.contains(" file"));
}

#[test]
fn omitted_marker_counts_only_dropped_lines_on_live_path() {
    let mut lines = (0..400)
        .map(|i| format!("INFO worker processed item {i}"))
        .collect::<Vec<_>>();
    let error = "ERROR worker failed: connection reset";
    lines.insert(200, error.to_string());
    let c = LogCompressor::new(LogCompressorConfig {
        enable_ccr: false,
        ..Default::default()
    });
    let (result, _) = c.compress(&lines.join("\n"), 1.0);
    let marker = result
        .compressed
        .lines()
        .find(|line| line.contains("lines omitted:"))
        .expect("large input must have omitted lines");
    let pattern = Regex::new(r"(\d+) (ERROR|FAIL|WARN|INFO)").unwrap();
    let mut level_counts = pattern.captures_iter(marker);
    let count = level_counts.next().expect("omitted INFO count");

    assert!(result.compressed.lines().any(|line| line == error));
    assert_eq!(&count[2], "INFO");
    assert_eq!(
        count[1].parse::<usize>().unwrap(),
        result.original_line_count - result.compressed_line_count
    );
    assert!(level_counts.next().is_none());
    assert_eq!(
        marker,
        format!("[{} lines omitted: {} INFO]", &count[1], &count[1])
    );
    assert_eq!(result.stats["errors"], 1);
    assert_eq!(result.stats["info"], 400);
}

#[test]
fn omitted_non_severity_lines_keep_count_notice_on_live_path() {
    use std::fmt::Write as _;

    let count_pattern = Regex::new(r"(?m)^\[(\d+) lines omitted[^\]]*\]$").unwrap();
    let level_pattern = Regex::new(r"\d+ (ERROR|FAIL|WARN|INFO)\b").unwrap();
    let error = "ERROR retained failure";
    for prefix in ["DEBUG ", "TRACE ", ""] {
        let mut input = String::with_capacity(4096);
        for i in 0..100 {
            writeln!(input, "{prefix}progress step {i}").unwrap();
        }
        input.push_str(error);
        let c = LogCompressor::new(LogCompressorConfig {
            enable_ccr: false,
            ..Default::default()
        });
        let (result, _) = c.compress(&input, 1.0);
        let marker = count_pattern
            .captures(&result.compressed)
            .expect("dropped lines must retain an omission count");
        assert_eq!(
            marker[1].parse::<usize>().unwrap(),
            result.original_line_count - result.compressed_line_count
        );
        assert!(!level_pattern.is_match(marker.get(0).unwrap().as_str()));
        assert_eq!(
            marker.get(0).unwrap().as_str(),
            format!("[{} lines omitted]", &marker[1])
        );
        assert!(result.compressed.lines().any(|line| line == error));
        assert_eq!(result.stats["errors"], 1);
        assert_eq!(result.stats["total"], 101);
    }
}

#[test]
fn format_output_preserves_input_totals() {
    let c = cmp();
    let all_lines = vec![
        LogLine::new(0, "ERROR a"),
        LogLine::new(1, "WARN b"),
        LogLine::new(2, "INFO c"),
        LogLine::new(3, "INFO d"),
    ]
    .into_iter()
    .map(|mut l| {
        l.level = if l.content.contains("ERROR") {
            LogLevel::Error
        } else if l.content.contains("WARN") {
            LogLevel::Warn
        } else {
            LogLevel::Info
        };
        l
    })
    .collect::<Vec<_>>();
    let selected = vec![all_lines[0].clone()];
    let (output, stats) = c.format_output(&selected, &all_lines);
    assert_eq!(stats["errors"], 1);
    assert_eq!(stats["info"], 2);
    assert_eq!(output, "ERROR a\n[3 lines omitted: 1 WARN, 2 INFO]");
}

#[test]
fn format_output_names_all_omitted_short_summary_entries_with_bounded_suffix() {
    for count in [3, 5, 7] {
        let mut contents = vec!["=== short test summary info ===\r".to_string()];
        for i in 0..count {
            contents.push(format!("FAILED tests/test_ids.py::test_{i}\r"));
        }
        contents.push("=== failures complete ===\r".to_string());
        let refs = contents.iter().map(String::as_str).collect::<Vec<_>>();
        let all_lines = cmp().parse_lines(&refs);
        let selected = vec![all_lines[0].clone(), all_lines[count + 1].clone()];

        let (output, _) = cmp().format_output(&selected, &all_lines);
        let shown = (0..count.min(5))
            .map(|i| format!("tests/test_ids.py::test_{i}"))
            .collect::<Vec<_>>()
            .join(", ");
        let overflow = if count > 5 {
            format!(", +{} more", count - 5)
        } else {
            String::new()
        };
        assert_eq!(
            output.lines().last().unwrap(),
            format!("[{count} lines omitted: {count} FAIL; omitted: {shown}{overflow}]")
        );
    }
}

#[test]
fn format_output_omission_naming_tracks_identity_order_and_repeated_ids() {
    let contents = [
        "=== short test summary info ===",
        "ERROR tests/test_ids.py::test_error - RuntimeError: boom",
        "FAILED tests/test_ids.py::test_repeat",
        "FAILED tests/test_ids.py::test_repeat - first failure",
        "FAILED tests/test_ids.py::test_kept",
        "=== failures complete ===",
    ];
    let all_lines = cmp().parse_lines(&contents);
    let selected = vec![
        all_lines[0].clone(),
        all_lines[4].clone(),
        all_lines[5].clone(),
    ];

    let (output, stats) = cmp().format_output(&selected, &all_lines);
    assert_eq!(
        output.lines().last().unwrap(),
        "[3 lines omitted: 1 ERROR, 2 FAIL; omitted: tests/test_ids.py::test_error, tests/test_ids.py::test_repeat, tests/test_ids.py::test_repeat]"
    );
    assert_eq!(stats["errors"], 1);
    assert_eq!(stats["fails"], 3);
}

#[test]
fn keep_summary_lines_false_names_entries_omitted_by_category_selection() {
    let contents = [
        "=== short test summary info ===",
        "FAILED tests/test_ids.py::test_0",
        "FAILED tests/test_ids.py::test_1",
        "FAILED tests/test_ids.py::test_2",
        "FAILED tests/test_ids.py::test_3",
        "=== failures complete ===",
    ];
    let c = LogCompressor::new(LogCompressorConfig {
        max_errors: 2,
        error_context_lines: 0,
        keep_summary_lines: false,
        max_total_lines: 100,
        ..Default::default()
    });
    let all_lines = c.parse_lines(&contents);
    let mut selection_stats = LogCompressorStats::default();
    let selected = c.select_lines(&all_lines, 100.0, &mut selection_stats);
    assert_eq!(selection_stats.lines_dropped_by_global_cap, 0);
    assert_eq!(
        selected
            .iter()
            .map(|line| line.line_number)
            .collect::<Vec<_>>(),
        vec![1, 4]
    );

    let (output, _) = c.format_output(&selected, &all_lines);
    assert_eq!(
        output.lines().last().unwrap(),
        "[4 lines omitted: 2 FAIL, 1 INFO; omitted: tests/test_ids.py::test_1, tests/test_ids.py::test_2]"
    );
}

#[test]
fn score_line_caps_at_one_point_zero() {
    let line = LogLine {
        line_number: 0,
        content: "ERROR summary".into(),
        level: LogLevel::Error,
        is_stack_trace: true,
        is_summary: true,
        low_confidence_error: false,
        score: 0.0,
    };
    // Documented cap (Bug #4 in the audit); preserves Python behavior.
    assert_eq!(score_log_line(&line), 1.0);
}

#[test]
fn select_with_first_last_keeps_both_endpoints() {
    let c = cmp();
    let lines: Vec<LogLine> = (0..5)
        .map(|i| {
            let mut l = LogLine::new(i, format!("line {}", i));
            l.score = if i == 2 { 0.9 } else { 0.1 };
            l
        })
        .collect();
    let kept = c.select_with_first_last(&lines, 3);
    let line_nums: Vec<_> = kept.iter().map(|l| l.line_number).collect();
    assert!(line_nums.contains(&0));
    assert!(line_nums.contains(&4));
    // Third slot goes to the high-scoring middle line.
    assert!(line_nums.contains(&2));
}

// ─── Language-aware stack-trace flavors ────────────────────────────

fn trace_flags(c: &LogCompressor, lines: &[&str]) -> Vec<bool> {
    c.parse_lines(lines)
        .iter()
        .map(|l| l.is_stack_trace)
        .collect()
}

#[test]
fn go_panic_and_goroutine_dump_detected() {
    let c = cmp();
    let lines = [
        "some build output",
        "panic: runtime error: index out of range [3] with length 3",
        "",
        "goroutine 1 [running]:",
        "main.lookup(0x1, 0x2)",
        "\t/app/pkg/lookup.go:42 +0x1d",
        "main.main()",
        "\t/app/main.go:10 +0x20",
        "exit status 2",
    ];
    let flags = trace_flags(&c, &lines);
    assert!(!flags[0]);
    // panic opener through both frame pairs are all one trace.
    assert!(flags[1..8].iter().all(|&f| f), "flags: {:?}", flags);
    assert!(!flags[8]);
}

#[test]
fn rust_panic_backtrace_detected_with_message_line() {
    let c = cmp();
    let lines = [
        "thread 'main' panicked at src/main.rs:5:5:",
        "index out of bounds: the len is 3 but the index is 99",
        "stack backtrace:",
        "   0: rust_begin_unwind",
        "             at /rustc/abc123/library/std/src/panicking.rs:645:5",
        "   1: core::panicking::panic_fmt",
        "   2: app::run",
        "note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace",
        "done",
    ];
    let flags = trace_flags(&c, &lines);
    // The free-text message line after the opener stays in the trace.
    assert!(flags[..8].iter().all(|&f| f), "flags: {:?}", flags);
    assert!(!flags[8]);
}

#[test]
fn dotnet_trace_continues_across_inner_exception() {
    let c = cmp();
    let lines = [
        "Unhandled exception. System.InvalidOperationException: outer failed",
        " ---> System.ArgumentNullException: inner value was null",
        "   at App.Data.Load(String path) in /src/App/Data.cs:line 42",
        "   --- End of inner exception stack trace ---",
        "   at App.Program.Main(String[] args) in /src/App/Program.cs:line 12",
        "Build finished.",
    ];
    let flags = trace_flags(&c, &lines);
    assert!(flags[..5].iter().all(|&f| f), "flags: {:?}", flags);
    assert!(!flags[5]);
}

#[test]
fn java_chain_continues_across_caused_by() {
    let c = cmp();
    let lines = [
        "at com.example.Service.call(Service.java:10)",
        "at com.example.Main.run(Main.java:5)",
        "Caused by: java.io.IOException: disk gone",
        "at com.example.Disk.read(Disk.java:77)",
        "... 17 more",
        "INFO next request",
    ];
    let parsed = c.parse_lines(&lines);
    let flags: Vec<bool> = parsed.iter().map(|l| l.is_stack_trace).collect();
    assert!(flags[..5].iter().all(|&f| f), "flags: {:?}", flags);
    assert!(!flags[5]);
    // And selection groups it as ONE trace, not three.
    let mut stats = LogCompressorStats::default();
    let _ = c.select_lines(&parsed, 1.0, &mut stats);
    assert_eq!(stats.stack_traces_seen, 1);
}

// ─── Frame collapse ─────────────────────────────────────────────────

fn java_chained_trace(runtime_frames: usize) -> String {
    let mut lines =
        vec!["Exception in thread \"main\" java.lang.IllegalStateException: boom".to_string()];
    lines.push("at com.example.App.handle(App.java:10)".into());
    lines.push("at com.example.App.dispatch(App.java:20)".into());
    for i in 0..runtime_frames {
        lines.push(format!(
            "at java.base/java.util.stream.Op{}.eval(Op{}.java:{})",
            i,
            i,
            i + 1
        ));
    }
    lines.push("Caused by: java.io.IOException: disk gone".into());
    lines.push("at com.example.Disk.read(Disk.java:77)".into());
    for i in 0..runtime_frames {
        lines.push(format!(
            "at java.base/java.lang.Thread{}.run(Thread.java:{})",
            i,
            i + 1
        ));
    }
    lines.push("... 17 more".into());
    lines.join("\n")
}

#[test]
fn collapse_keeps_chain_heads_and_app_frames() {
    let c = cmp();
    let content = java_chained_trace(30); // 68 lines, way over max of 20
    let (result, stats) = c.compress(&content, 1.0);
    assert!(stats.runtime_frames_collapsed > 0);
    // The signal lines survive:
    assert!(result.compressed.contains("Caused by: java.io.IOException"));
    assert!(result.compressed.contains("com.example.Disk.read"));
    assert!(result.compressed.contains("... 17 more"));
    // Runtime frames collapse behind a marker:
    assert!(result.compressed.contains("frames collapsed]"));
    // The deep runtime tail is gone (frame 25 of the second run existed
    // only past the old 20-line truncation point AND is runtime).
    assert!(!result.compressed.contains("Thread25.run"));
}

#[test]
fn collapse_beats_blind_truncation_on_chain_heads() {
    // With collapse disabled, the old head-truncation loses the
    // `Caused by:` head buried past max_lines; with it enabled, kept.
    let content = java_chained_trace(30);
    let cfg = LogCompressorConfig {
        collapse_runtime_frames: false,
        ..Default::default()
    };
    let (result_off, _) = LogCompressor::new(cfg).compress(&content, 1.0);
    assert!(!result_off.compressed.contains("com.example.Disk.read"));
    let (result_on, _) = cmp().compress(&content, 1.0);
    assert!(result_on.compressed.contains("com.example.Disk.read"));
}

#[test]
fn small_traces_not_collapsed() {
    let c = cmp();
    let content = java_chained_trace(2); // 12 lines, under max of 20
    let (result, stats) = c.compress(&content, 1.0);
    assert_eq!(stats.runtime_frames_collapsed, 0);
    assert!(!result.compressed.contains("frames collapsed]"));
}

fn info_noise_with(needles: &[&str]) -> String {
    let mut lines: Vec<String> = (0..400)
        .map(|i| {
            format!(
                "2026-11-30T10:00:{:02}Z INFO worker-{} step {i} ok",
                i % 60,
                i % 7
            )
        })
        .collect();
    for (j, needle) in needles.iter().enumerate() {
        lines.insert(200 + j, (*needle).to_string());
    }
    lines.join("\n")
}

#[test]
fn unclassified_failure_lines_survive_when_nothing_else_is_selected() {
    let c = LogCompressor::new(LogCompressorConfig {
        enable_ccr: false,
        ..Default::default()
    });
    for needles in [
        &["Killed"][..],
        &["Segmentation fault (core dumped)"][..],
        &["npm ERR! code ELIFECYCLE", "npm ERR! errno 1"][..],
        &["permission denied: /var/lib/postgres/data"][..],
        &["    Reason:       OOMKilled", "    Exit Code:    137"][..],
    ] {
        let (result, _) = c.compress(&info_noise_with(needles), 1.0);
        assert!(
            result.compressed_line_count > 0,
            "{needles:?}: kept nothing"
        );
        for needle in needles {
            assert!(
                result.compressed.lines().any(|line| line == *needle),
                "{needle:?} dropped:\n{}",
                result.compressed
            );
        }
        assert!(result.compressed_line_count < result.original_line_count / 10);
    }
}

#[test]
fn unclassified_lines_differing_only_in_digits_keep_only_the_last_one() {
    // No shape is rare, so shape cannot tell progress noise from a
    // repeated failure: only the last line is kept, not the repeats.
    let c = LogCompressor::new(LogCompressorConfig {
        enable_ccr: false,
        error_context_lines: 0,
        ..Default::default()
    });
    let progress: Vec<String> = (0..400)
        .map(|i| format!("progress step {i} of 400"))
        .collect();
    let killed: Vec<String> = (0..400).map(|_| "Killed".to_string()).collect();
    for lines in [progress, killed] {
        let (result, stats) = c.compress(&lines.join("\n"), 1.0);
        let kept: Vec<&str> = result
            .compressed
            .lines()
            .filter(|l| !l.starts_with('['))
            .collect();
        assert_eq!(kept, [lines[399].as_str()], "{}", result.compressed);
        assert!(stats.unclassified_fallback);
    }
}

#[test]
fn last_unclassified_line_is_kept_with_its_context_when_no_shape_is_rare() {
    let c = LogCompressor::new(LogCompressorConfig {
        enable_ccr: false,
        ..Default::default()
    });
    let content = vec!["Killed"; 400].join("\n");
    let (result, _) = c.compress(&content, 1.0);
    // The last line plus the three default context lines before it.
    assert_eq!(result.compressed_line_count, 4, "{}", result.compressed);
}

#[test]
fn fallback_honours_a_line_cap_below_ten() {
    // compute_optimal_k never returns less than 10 for diverse input;
    // the fallback must still stay within max_total_lines.
    let words = [
        "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf",
    ];
    let lines: Vec<String> = (0..60)
        .map(|i| {
            format!(
                "{} {} {}",
                words[i % 7],
                words[(i / 7) % 7],
                words[(i / 49) % 7]
            )
        })
        .collect();
    let content = lines.join("\n");
    for context in [0, 3] {
        for cap in [0, 1, 5, 9] {
            let c = LogCompressor::new(LogCompressorConfig {
                enable_ccr: false,
                error_context_lines: context,
                max_total_lines: cap,
                ..Default::default()
            });
            let (result, _) = c.compress(&content, 1.0);
            let kept: Vec<&str> = result
                .compressed
                .lines()
                .filter(|l| !l.starts_with('['))
                .collect();
            assert!(
                result.compressed_line_count <= cap && kept.len() <= cap,
                "context={context} cap={cap}: {}",
                result.compressed
            );
            if context == 0 {
                let expected: Vec<&str> = lines[60 - cap..].iter().map(String::as_str).collect();
                assert_eq!(kept, expected, "cap={cap}");
            } else if cap > 0 {
                assert!(kept.contains(&lines[59].as_str()), "cap={cap}");
            }
        }
    }
}

#[test]
fn unclassified_outliers_keep_the_latest_lines_when_all_are_distinct() {
    let c = LogCompressor::new(LogCompressorConfig {
        enable_ccr: false,
        error_context_lines: 0,
        ..Default::default()
    });
    let words = [
        "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf",
    ];
    let lines: Vec<String> = (0..60)
        .map(|i| {
            format!(
                "{} {} {}",
                words[i % 7],
                words[(i / 7) % 7],
                words[(i / 49) % 7]
            )
        })
        .collect();
    let (result, _) = c.compress(&lines.join("\n"), 1.0);
    let kept: Vec<&str> = result
        .compressed
        .lines()
        .filter(|l| !l.starts_with('['))
        .collect();
    let expected: Vec<&str> = lines[50..].iter().map(String::as_str).collect();
    assert_eq!(kept, expected);
}

#[test]
fn fallback_excerpt_too_large_for_ccr_returns_the_original() {
    // The excerpt (line 26 plus context) stays above the CCR ratio, so
    // no retrieval marker can be emitted; the repeated `Killed` lines
    // are not one-off outliers and would be dropped unrecoverably.
    let mut lines: Vec<String> = (0..50).map(|_| "INFO waiting".to_string()).collect();
    for line in &mut lines[5..=7] {
        *line = "Killed".to_string();
    }
    lines[26] = format!("permission denied: {}", "x".repeat(600));
    let content = lines.join("\n");
    let store = InMemoryCcrStore::new();
    let (result, stats) = cmp().compress_with_store(&content, 1.0, Some(&store));

    assert!(stats.unclassified_fallback);
    assert!(result.cache_key.is_none());
    assert_eq!(result.compressed, content);
    assert_eq!(result.compressed_line_count, result.original_line_count);
    assert_eq!(result.stats["total"], 50);
    assert_eq!(result.stats["selected"], 50);
    assert_eq!(result.stats["info"], 46);
}

#[test]
fn repeated_unclassified_failure_lines_are_kept() {
    let mut lines: Vec<String> = (0..400)
        .map(|i| format!("2026-11-30T10:00:{:02}Z INFO worker step {i} ok", i % 60))
        .collect();
    for idx in [100, 200, 300] {
        lines[idx] = "Killed".to_string();
    }
    let c = LogCompressor::new(LogCompressorConfig {
        enable_ccr: false,
        ..Default::default()
    });
    let (result, _) = c.compress(&lines.join("\n"), 1.0);
    let killed = result.compressed.lines().filter(|l| *l == "Killed").count();
    assert_eq!(killed, 3, "{}", result.compressed);
    assert!(result.compressed_line_count < result.original_line_count / 10);
}

#[test]
fn fallback_lines_outrank_context_under_the_line_cap() {
    let mut lines: Vec<String> = (0..60).map(|_| "INFO waiting".to_string()).collect();
    lines[16] = "Killed".to_string();
    lines[46] = "permission denied: /var/lib/postgres/data".to_string();
    let c = LogCompressor::new(LogCompressorConfig {
        enable_ccr: false,
        ..Default::default()
    });
    let (result, _) = c.compress(&lines.join("\n"), 1.0);
    let kept: Vec<&str> = result.compressed.lines().collect();

    assert!(kept.contains(&"Killed"), "{}", result.compressed);
    assert!(
        kept.contains(&"permission denied: /var/lib/postgres/data"),
        "{}",
        result.compressed
    );
}

#[test]
fn rarest_fallback_line_survives_when_candidates_exceed_the_cap() {
    let mut lines: Vec<String> = (0..5).map(|_| "Retrying connection".to_string()).collect();
    lines.extend((0..44).map(|_| "INFO waiting".to_string()));
    lines.push("permission denied".to_string());
    let c = LogCompressor::new(LogCompressorConfig {
        enable_ccr: false,
        max_total_lines: 5,
        ..Default::default()
    });
    let (result, _) = c.compress(&lines.join("\n"), 1.0);
    let kept: Vec<&str> = result
        .compressed
        .lines()
        .filter(|l| !l.starts_with('['))
        .collect();

    assert!(kept.contains(&"permission denied"), "{}", result.compressed);
    assert!(kept.len() <= 5, "{}", result.compressed);
}
