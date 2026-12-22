use super::*;

#[test]
fn short_input_passes_through() {
    let c = DiffCompressor::default();
    let input = "diff --git a/x b/x\n@@ -1 +1 @@\n-a\n+b";
    let r = c.compress(input, "");
    // 4 lines, below min_lines_for_ccr (50) → pass-through.
    assert_eq!(r.compressed, input);
    assert_eq!(r.original_line_count, 4);
    assert_eq!(r.compressed_line_count, 4);
    assert_eq!(r.files_affected, 0);
    assert!(r.cache_key.is_none());
}

#[test]
fn non_diff_input_passes_through() {
    let c = DiffCompressor::default();
    let input = "this is not a diff\n".repeat(60); // > min_lines_for_ccr
    let r = c.compress(&input, "");
    assert_eq!(r.compressed, input);
    assert_eq!(r.files_affected, 0);
}

#[test]
fn md5_24_matches_python() {
    // Verified against Python: hashlib.md5(b"hello").hexdigest()[:24]
    assert_eq!(md5_hex_24("hello"), "5d41402abc4b2a76b9719d91");
    assert_eq!(md5_hex_24(""), "d41d8cd98f00b204e9800998");
}

#[test]
fn count_split_lines_matches_python_split_n() {
    // `"".split("\n")` == [""] in Python → 1
    assert_eq!(count_split_lines(""), 1);
    assert_eq!(count_split_lines("a"), 1);
    assert_eq!(count_split_lines("a\n"), 2);
    assert_eq!(count_split_lines("a\nb"), 2);
    assert_eq!(count_split_lines("\n"), 2);
}

#[test]
fn stats_are_emitted_with_compress_with_stats() {
    let c = DiffCompressor::default();
    let input = "noise\n".repeat(60);
    let (_r, stats) = c.compress_with_stats(&input, "");
    assert_eq!(stats.input_lines, 61); // 60 newlines split into 61 elements
    assert_eq!(stats.output_lines, 61);
    assert_eq!(stats.compression_ratio, 1.0);
    assert!(stats.parse_warnings.is_empty());
    assert!(stats.ccr_skipped_reason.is_some());
}

/// Build a synthetic 8-file diff matching the parity-fixture shape so we
/// can sanity-check the algorithm before running parity.
fn build_synthetic_diff(n_files: usize) -> String {
    let mut s = String::new();
    for i in 0..n_files {
        s.push_str(&format!(
                "diff --git a/file_{i}.py b/file_{i}.py\n--- a/file_{i}.py\n+++ b/file_{i}.py\n@@ -1,10 +1,12 @@\n",
            ));
        for k in 0..5 {
            s.push_str(&format!(" context_{k}_{i}\n"));
        }
        for k in 0..3 {
            s.push_str(&format!("-removed_{k}_{i}\n"));
        }
        for k in 0..5 {
            s.push_str(&format!("+added_{k}_{i}\n"));
        }
        for k in 0..5 {
            s.push_str(&format!(" tail_{k}_{i}\n"));
        }
    }
    s.push_str("# variant 1");
    s
}

#[test]
fn synthetic_eight_file_diff_matches_known_shape() {
    let c = DiffCompressor::default();
    let input = build_synthetic_diff(8);
    let r = c.compress(&input, "");
    assert_eq!(r.original_line_count, 177);
    assert_eq!(r.files_affected, 8);
    assert_eq!(r.additions, 40);
    assert_eq!(r.deletions, 24);
    assert_eq!(r.hunks_kept, 8);
    assert_eq!(r.hunks_removed, 0);
    // Compressed line count should be 129 (matches the parity fixture).
    assert_eq!(r.compressed_line_count, 129);
    assert!(r.cache_key.is_some());
}

// ─── Lossy-path tests ───────────────────────────────────────────────────

/// Build a single-file diff with N hunks. Each hunk has 2 context lines,
/// 1 deletion, 1 addition, 2 context lines. Hunk headers use distinct
/// start lines so the in-order resort after middle-hunk selection works.
fn build_n_hunk_diff(n: usize) -> String {
    let mut s = String::from("diff --git a/big.py b/big.py\n--- a/big.py\n+++ b/big.py\n");
    for i in 0..n {
        // 100 lines apart per hunk so they're independent.
        let start = i * 100 + 1;
        s.push_str(&format!("@@ -{0},6 +{0},6 @@\n", start));
        s.push_str(&format!(" ctx_a_{i}\n"));
        s.push_str(&format!(" ctx_b_{i}\n"));
        s.push_str(&format!("-old_{i}\n"));
        s.push_str(&format!("+new_{i}\n"));
        s.push_str(&format!(" ctx_c_{i}\n"));
        s.push_str(&format!(" ctx_d_{i}\n"));
    }
    s
}

#[test]
fn max_hunks_per_file_cap_drops_excess_and_records_stats() {
    // 15 hunks, cap = 10 → 5 dropped. First + last + 8 top-scored middle kept.
    let cfg = DiffCompressorConfig {
        max_hunks_per_file: 10,
        ..Default::default()
    };
    let input = build_n_hunk_diff(15);
    let (result, stats) = DiffCompressor::new(cfg).compress_with_stats(&input, "");

    assert_eq!(result.hunks_kept, 10, "kept 10 hunks");
    assert_eq!(result.hunks_removed, 5, "dropped 5");
    assert_eq!(stats.hunks_total, 15);
    assert_eq!(stats.hunks_dropped, 5);
    // Per-file accounting must match overall.
    let per_file_total: usize = stats.hunks_dropped_per_file.values().sum();
    assert_eq!(per_file_total, 5);
    // The dropped hunks have 6 lines each (after parsing); largest_dropped
    // should reflect that.
    assert!(stats.largest_hunk_dropped_lines >= 6);
}

#[test]
fn max_files_cap_drops_files_and_records_names_in_stats() {
    // 25 files, cap = 20 → 5 dropped. files_dropped should carry the names.
    let cfg = DiffCompressorConfig {
        max_files: 20,
        ..Default::default()
    };
    let input = build_synthetic_diff(25);
    let (_result, stats) = DiffCompressor::new(cfg).compress_with_stats(&input, "");

    assert_eq!(stats.files_total, 25);
    assert_eq!(stats.files_kept, 20);
    assert_eq!(
        stats.files_dropped.len(),
        5,
        "expected 5 dropped file labels"
    );
    // Each label should be the `old_file -> new_file` form.
    for label in &stats.files_dropped {
        assert!(
            label.contains("-> "),
            "label `{label}` should contain ` -> `"
        );
    }
}

#[test]
fn file_mode_normalization_is_recorded_for_executable_bit() {
    // Construct a long-enough diff that introduces an executable file.
    // Mode 100755 != 100644, so emit will silently normalize and stats
    // must capture the original.
    let mut input = String::from(
        "diff --git a/script.sh b/script.sh\n\
             new file mode 100755\n\
             --- /dev/null\n\
             +++ b/script.sh\n\
             @@ -0,0 +1,3 @@\n\
             +#!/bin/sh\n\
             +echo hi\n\
             +exit 0\n",
    );
    // Pad to clear `min_lines_for_ccr` so compression runs.
    for _ in 0..50 {
        input.push_str("# pad\n");
    }
    let (_r, stats) = DiffCompressor::default().compress_with_stats(&input, "");
    assert_eq!(stats.file_mode_normalizations.len(), 1, "{stats:?}");
    let (label, original) = &stats.file_mode_normalizations[0];
    assert!(label.contains("script.sh"));
    assert_eq!(original, "new file mode 100755");
}

#[test]
fn binary_files_simplification_is_recorded() {
    let mut input = String::from(
        "diff --git a/img.png b/img.png\n\
             Binary files a/img.png and b/img.png differ\n",
    );
    // Pad to clear min_lines_for_ccr.
    for _ in 0..60 {
        input.push_str("# pad\n");
    }
    let (_r, stats) = DiffCompressor::default().compress_with_stats(&input, "");
    assert_eq!(stats.binary_files_simplified.len(), 1, "{stats:?}");
    assert_eq!(
        stats.binary_files_simplified[0],
        "Binary files a/img.png and b/img.png differ"
    );
}

#[test]
fn min_compression_ratio_for_ccr_is_configurable() {
    // With default 0.8, the 8-file synthetic compresses 177→129 (ratio
    // 0.729) which beats the threshold → CCR marker emitted.
    let r = DiffCompressor::default().compress(&build_synthetic_diff(8), "");
    assert!(r.cache_key.is_some(), "default 0.8 should emit CCR");

    // With 0.5, the same compression (0.729 ratio) does NOT beat
    // 0.5 → no CCR marker, no cache_key.
    let cfg = DiffCompressorConfig {
        min_compression_ratio_for_ccr: 0.5,
        ..Default::default()
    };
    let (r2, stats) = DiffCompressor::new(cfg).compress_with_stats(&build_synthetic_diff(8), "");
    assert!(
        r2.cache_key.is_none(),
        "0.5 threshold should suppress CCR for 0.729-ratio compression"
    );
    assert!(!stats.cache_key_emitted);
    assert!(stats.ccr_skipped_reason.is_some());
}

#[test]
fn compress_with_store_persists_original_under_cache_key() {
    // Regression: pre-fix, `DiffCompressor` minted a `cache_key` and
    // embedded `[... hash=abc123]` in the output marker but never
    // wrote the original anywhere — leaving Python ContentRouter
    // with a dangling marker that 404'd on retrieval. Now any caller
    // can pass a store and the marker resolves.
    use crate::ccr::InMemoryCcrStore;
    let store = InMemoryCcrStore::new();
    let input = build_synthetic_diff(8);
    let (r, stats) = DiffCompressor::default().compress_with_store(&input, "", Some(&store));
    let key = r.cache_key.expect("default 0.8 should emit CCR");
    assert!(stats.cache_key_emitted);
    // Marker text must reference the same key.
    assert!(r.compressed.contains(&format!("hash={key}")));
    // Original must round-trip through the store.
    assert_eq!(store.get(&key).as_deref(), Some(input.as_str()));
}

#[test]
fn compress_with_store_returns_input_when_put_fails() {
    // Upstream 185454be: a marker whose original never reached the
    // store points at a hash the model cannot fetch. Return the diff
    // as it came instead.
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
    let input = build_synthetic_diff(8);
    let (r, _) = DiffCompressor::default().compress_with_store(&input, "", Some(&Refusing));
    assert_eq!(r.compressed, input);
    assert!(r.cache_key.is_none());
    assert_eq!(r.hunks_removed, 0);
    assert_eq!(r.compressed_line_count, r.original_line_count);
}

#[test]
fn compress_with_store_none_matches_compress_with_stats_behavior() {
    // Passing `None` must be byte-identical to the legacy API:
    // emits cache_key, leaves persistence to the caller. This pins
    // the parity-preserving-default contract.
    let input = build_synthetic_diff(8);
    let (legacy_result, _) = DiffCompressor::default().compress_with_stats(&input, "");
    let (new_result, _) = DiffCompressor::default().compress_with_store(&input, "", None);
    assert_eq!(new_result.compressed, legacy_result.compressed);
    assert_eq!(new_result.cache_key, legacy_result.cache_key);
}

#[test]
fn compress_with_store_no_op_when_ccr_skipped() {
    // When compression doesn't clear the savings threshold, no
    // cache_key is minted AND no store write happens.
    use crate::ccr::InMemoryCcrStore;
    let cfg = DiffCompressorConfig {
        min_compression_ratio_for_ccr: 0.1, // very strict
        ..Default::default()
    };
    let store = InMemoryCcrStore::new();
    let (r, _) =
        DiffCompressor::new(cfg).compress_with_store(&build_synthetic_diff(8), "", Some(&store));
    assert!(r.cache_key.is_none());
    assert_eq!(store.len(), 0);
}

#[test]
fn score_constants_match_inline_values() {
    // Pin the constants so a future tuning PR has to update both.
    // (If you're updating these, also update the docs in the parity
    // contract — the scorer only fires when max_hunks_per_file caps,
    // so the impact is limited but observable.)
    assert_eq!(SCORE_CHANGE_DENSITY_WEIGHT, 0.03);
    assert_eq!(SCORE_CHANGE_DENSITY_CAP, 0.3);
    assert_eq!(SCORE_CONTEXT_WORD_WEIGHT, 0.2);
    assert_eq!(SCORE_CONTEXT_MIN_WORD_LEN, 2);
    assert_eq!(SCORE_PRIORITY_PATTERN_BOOST, 0.3);
    assert_eq!(SCORE_TOTAL_CAP, 1.0);
}

// ─── Bug-fix tests (rename/combined-diff/no-newline/pre-diff) ──────────

/// Bug-fix test: rename markers (`rename from`, `rename to`,
/// `similarity index`) must survive into the compressed output. Before
/// the fix the parser captured them as `is_renamed=true` and the
/// emitter dropped them entirely — output looked like a plain
/// modification of the old path.
#[test]
fn bugfix_rename_markers_are_preserved_in_output() {
    let input = "diff --git a/old.py b/new.py\n\
                     similarity index 92%\n\
                     rename from old.py\n\
                     rename to new.py\n\
                     --- a/old.py\n\
                     +++ b/new.py\n\
                     @@ -1,3 +1,3 @@\n\
                      ctx_a\n\
                     -old_line\n\
                     +new_line\n\
                      ctx_b\n";
    // Below default min_lines_for_ccr=50 — drop the threshold so the
    // parser+emitter actually run.
    let cfg = DiffCompressorConfig {
        min_lines_for_ccr: 5,
        ..Default::default()
    };
    let r = DiffCompressor::new(cfg).compress(input, "");
    assert!(
        r.compressed.contains("similarity index 92%"),
        "missing 'similarity index' marker:\n{}",
        r.compressed
    );
    assert!(
        r.compressed.contains("rename from old.py"),
        "missing 'rename from':\n{}",
        r.compressed
    );
    assert!(
        r.compressed.contains("rename to new.py"),
        "missing 'rename to':\n{}",
        r.compressed
    );
}

#[test]
fn cjk_bigrams_from_query_runs() {
    let b = cjk_bigrams("数据库连接");
    assert!(b.contains("数据") && b.contains("据库") && b.contains("库连") && b.contains("连接"));
    assert_eq!(b.len(), 4);
    assert!(cjk_bigrams("hello world").is_empty()); // ASCII -> no CJK bigrams
    assert!(cjk_bigrams("a数b据").is_empty()); // isolated CJK chars -> no pair
}

#[test]
fn cjk_query_boosts_matching_hunk_into_kept_set() {
    // Two competing middle hunks, one middle slot. The plain hunk has the
    // higher change-density base score, so WITHOUT a query it takes the
    // slot; a CJK query overlapping the CJK hunk boosts it past the plain one.
    let input = "diff --git a/svc.py b/svc.py\n\
                     --- a/svc.py\n\
                     +++ b/svc.py\n\
                     @@ -1,2 +1,2 @@\n\
                     -first_old\n\
                     +first_new\n\
                     @@ -10,4 +10,4 @@\n\
                     -plain_a\n\
                     +plain_b\n\
                     -plain_c\n\
                     +plain_d\n\
                     @@ -20,2 +20,2 @@\n\
                     -数据库连接失败重试\n\
                     +数据库连接成功\n\
                     @@ -30,2 +30,2 @@\n\
                     -last_old\n\
                     +last_new\n";
    let mk = || DiffCompressorConfig {
        max_hunks_per_file: 3,
        min_lines_for_ccr: 5,
        ..Default::default()
    };
    let with_cjk = DiffCompressor::new(mk()).compress(input, "数据库连接超时排查");
    let no_query = DiffCompressor::new(mk()).compress(input, "");
    assert!(
        with_cjk.compressed.contains("数据库连接失败重试"),
        "CJK query should boost the overlapping hunk into the kept set:\n{}",
        with_cjk.compressed
    );
    assert!(
        !no_query.compressed.contains("数据库连接失败重试"),
        "without a query the higher-density plain hunk should take the middle slot:\n{}",
        no_query.compressed
    );
}

/// Bug-fix test: combined-diff (`@@@`) hunk content must NOT be
/// silently dropped. Before the fix the hunk-header regex only
/// matched `@@`, so 3-way merge hunks had `current_hunk` never set
/// and all their content fell through to the no-op branch.
#[test]
fn bugfix_combined_diff_3way_content_is_parsed_and_emitted() {
    let input = "diff --git a/merge.py b/merge.py\n\
                     --- a/merge.py\n\
                     +++ b/merge.py\n\
                     @@@ -1,3 -1,3 +1,4 @@@\n\
                       unchanged_a\n\
                      -old_branch_1\n\
                     - old_branch_2\n\
                     ++new_in_merge\n\
                      +new_added\n\
                       unchanged_b\n";
    let cfg = DiffCompressorConfig {
        min_lines_for_ccr: 5,
        ..Default::default()
    };
    let (r, stats) = DiffCompressor::new(cfg).compress_with_stats(input, "");
    assert!(
        r.compressed.contains("@@@ -1,3 -1,3 +1,4 @@@"),
        "@@@ header not preserved:\n{}",
        r.compressed
    );
    assert!(
        r.compressed.contains("++new_in_merge"),
        "combined-diff +/+ content not preserved:\n{}",
        r.compressed
    );
    assert!(
        stats.files_total > 0,
        "parser found no files; combined-diff still broken"
    );
}

/// Bug-fix test: `\ No newline at end of file` markers must survive
/// the context trim regardless of distance from a `+`/`-` line. Before
/// the fix, `_reduce_context` only kept lines within max_context_lines
/// of a change; trailing `\` markers got cut whenever they were too
/// far away.
#[test]
fn bugfix_no_newline_marker_preserved_despite_distance() {
    // Place the `+/-` change far from the trailing `\` marker so the
    // context trim would, if buggy, drop the marker.
    let input = "diff --git a/last.txt b/last.txt\n\
                     --- a/last.txt\n\
                     +++ b/last.txt\n\
                     @@ -1,8 +1,8 @@\n\
                     -old_first\n\
                     +new_first\n\
                      ctx_a\n\
                      ctx_b\n\
                      ctx_c\n\
                      ctx_d\n\
                      ctx_e\n\
                      ctx_f\n\
                     \\ No newline at end of file\n";
    let cfg = DiffCompressorConfig {
        min_lines_for_ccr: 5,
        ..Default::default()
    };
    let r = DiffCompressor::new(cfg).compress(input, "");
    assert!(
        r.compressed.contains("\\ No newline at end of file"),
        "no-newline marker dropped by context trim:\n{}",
        r.compressed
    );
}

/// FINDING-014: >4-parent octopus hunk headers (5+ `@`s) match no arm
/// of the hunk regex. They must warn, not vanish silently.
#[test]
fn octopus_hunk_header_warns() {
    let lines = [
        "diff --git a/octo.py b/octo.py",
        "--- a/octo.py",
        "+++ b/octo.py",
        "@@@@@ -1,2 -1,2 -1,2 -1,2 -1,2 +1,2 @@@@@",
        " +x",
    ];
    let parsed = parse_diff(&lines);
    assert_eq!(parsed.parse_warnings.len(), 1);
    assert!(parsed.parse_warnings[0].contains("octopus"));
}

/// Routing-gap test: `diff --combined <path>` (merge-commit header)
/// must start a new file section. Before the fix, only `diff --git`
/// was recognized — merge diffs from `git log -p` got treated as one
/// big pre-diff blob and passed through unchanged.
#[test]
fn gap_diff_combined_header_starts_a_file() {
    let input = "diff --combined merge.py\n\
                     index abc..def..ghi 100644\n\
                     --- a/merge.py\n\
                     +++ b/merge.py\n\
                     @@@ -1,3 -1,3 +1,4 @@@\n\
                       ctx_a\n\
                     - removed_p1\n\
                      -removed_p2\n\
                     ++added_in_merge\n\
                       ctx_b\n";
    let cfg = DiffCompressorConfig {
        min_lines_for_ccr: 5,
        ..Default::default()
    };
    let r = DiffCompressor::new(cfg).compress(input, "");
    assert_eq!(r.files_affected, 1);
    assert!(r.compressed.contains("diff --combined merge.py"));
    assert!(r.compressed.contains("@@@ -1,3 -1,3 +1,4 @@@"));
    assert!(r.compressed.contains("++added_in_merge"));
}

/// Routing-gap test: `diff --cc <path>` (alternate merge-commit form).
/// Same reasoning as `diff_combined`.
#[test]
fn gap_diff_cc_header_starts_a_file() {
    let input = "diff --cc cc_target.py\n\
                     index abc..def..ghi\n\
                     --- a/cc_target.py\n\
                     +++ b/cc_target.py\n\
                     @@@ -1,3 -1,3 +1,4 @@@\n\
                       ctx\n\
                     - p1_removed\n\
                      -p2_removed\n\
                     ++merge_added\n\
                       more_ctx\n";
    let cfg = DiffCompressorConfig {
        min_lines_for_ccr: 5,
        ..Default::default()
    };
    let r = DiffCompressor::new(cfg).compress(input, "");
    assert_eq!(r.files_affected, 1);
    assert!(r.compressed.contains("diff --cc cc_target.py"));
    assert!(r.compressed.contains("++merge_added"));
}

/// A combined-diff change against the second parent (` -old` / ` +new`)
/// starts with a space, like context. It must still count as a change
/// and survive the context trim, wherever it sits in the hunk.
#[test]
fn combined_diff_second_parent_changes_survive_context_trim() {
    let lines = [
        "diff --combined merge.py",
        "--- a/merge.py",
        "+++ b/merge.py",
        "@@@ -1,7 -1,7 +1,7 @@@",
        "  ctx_1",
        "  ctx_2",
        "  ctx_3",
        " -old_from_p2",
        " +new_from_p1",
        "  ctx_4",
        "  ctx_5",
        "  ctx_6",
        "@@@ -20,8 -20,8 +20,8 @@@",
        "- old_p1",
        " -old_p2",
        "++merged",
        "  ctx_a",
        "  ctx_b",
        "  ctx_c",
        "  ctx_d",
        " -far_old_from_p2",
        " +far_new_from_p1",
    ];
    let input = lines.join("\n");
    let cfg = DiffCompressorConfig {
        min_lines_for_ccr: 5,
        ..Default::default()
    };
    let r = DiffCompressor::new(cfg).compress(&input, "");
    for change in [
        " -old_from_p2",
        " +new_from_p1",
        " -far_old_from_p2",
        " +far_new_from_p1",
    ] {
        assert!(
            r.compressed.lines().any(|l| l == change),
            "{change:?} dropped as context:\n{}",
            r.compressed
        );
    }
    assert_eq!((r.additions, r.deletions), (3, 4));
}

/// Trimmed hunks get headers that match their lines. Expected ranges
/// are what `git diff -U2` / `-U0` print for the same change.
#[test]
fn trimmed_hunks_are_renumbered_like_git() {
    let mut lines = vec![
        "diff --git a/f b/f".to_string(),
        "--- a/f".to_string(),
        "+++ b/f".to_string(),
        "@@ -7,14 +7,14 @@ l6".to_string(),
    ];
    for i in 7..=20 {
        match i {
            10 | 17 => {
                lines.push(format!("-l{i}"));
                lines.push(format!("+l{i} x"));
            }
            _ => lines.push(format!(" l{i}")),
        }
    }
    lines.push("@@ -23,6 +23,7 @@ l22".to_string());
    for i in 23..=28 {
        lines.push(format!(" l{i}"));
        if i == 25 {
            lines.push("+new after 25".to_string());
        }
    }
    let input = lines.join("\n") + "\n";
    let headers = |max_context_lines: usize| -> Vec<String> {
        let cfg = DiffCompressorConfig {
            min_lines_for_ccr: 5,
            max_context_lines,
            ..Default::default()
        };
        let r = DiffCompressor::new(cfg).compress(&input, "");
        r.compressed
            .lines()
            .filter(|l| l.starts_with("@@"))
            .map(str::to_string)
            .collect()
    };
    assert_eq!(
        headers(2),
        [
            "@@ -8,5 +8,5 @@ l6",
            "@@ -15,5 +15,5 @@ l6",
            "@@ -24,4 +24,5 @@ l22"
        ]
    );
    assert_eq!(
        headers(0),
        [
            "@@ -10 +10 @@ l6",
            "@@ -17 +17 @@ l6",
            "@@ -25,0 +26 @@ l22"
        ]
    );
    // Nothing to trim: the header is left alone.
    assert!(headers(3).contains(&"@@ -7,14 +7,14 @@ l6".to_string()));
}

/// Line numbers near `usize::MAX` must not overflow while renumbering.
#[test]
fn renumbering_huge_line_numbers_does_not_panic() {
    let mut lines = vec![
        "diff --git a/f b/f".to_string(),
        "--- a/f".to_string(),
        "+++ b/f".to_string(),
        format!("@@ -{0},0 +{0},5 @@", usize::MAX),
    ];
    lines.extend((0..5).map(|i| format!("+added_{i}")));
    lines.push(format!("@@ -{0},6 +{0},6 @@", usize::MAX - 2));
    lines.extend((0..5).map(|i| format!(" ctx_{i}")));
    lines.push("-old".to_string());
    let cfg = DiffCompressorConfig {
        min_lines_for_ccr: 5,
        ..Default::default()
    };
    let r = DiffCompressor::new(cfg).compress(&lines.join("\n"), "");
    assert!(r.compressed.contains("-old"));
}

/// Combined-diff hunks are renumbered per parent.
#[test]
fn trimmed_combined_hunk_is_renumbered_per_parent() {
    let input = [
        "diff --combined f",
        "--- a/f",
        "+++ b/f",
        "@@@ -1,8 -1,8 +1,8 @@@",
        "  c1",
        "  c2",
        "  c3",
        "- p1_old",
        " -p2_old",
        "++merged",
        "  c4",
        "  c5",
        "  c6",
        "  c7",
        "",
    ]
    .join("\n");
    let cfg = DiffCompressorConfig {
        min_lines_for_ccr: 5,
        ..Default::default()
    };
    let r = DiffCompressor::new(cfg).compress(&input, "");
    assert!(
        r.compressed
            .contains("@@@ -2,5 -2,5 +2,5 @@@\n  c2\n  c3\n- p1_old\n"),
        "{}",
        r.compressed
    );
}

/// An empty range in a combined header names the next line, not the one
/// before. Inputs and expected headers come from `git show --cc`, and
/// `-U0` for the second.
#[test]
fn empty_combined_ranges_match_git() {
    let compress = |input: &[&str], max_context_lines| {
        let cfg = DiffCompressorConfig {
            min_lines_for_ccr: 5,
            max_context_lines,
            ..Default::default()
        };
        DiffCompressor::new(cfg)
            .compress(&input.join("\n"), "")
            .compressed
    };

    let empty_first_parent = [
        "diff --cc f.txt",
        "--- a/f.txt",
        "+++ b/f.txt",
        "@@@ -1,0 -1,4 +1,4 @@@",
        "+ a",
        "+ b",
        "+ c",
        " -d",
        "++X",
        "",
    ];
    let r = compress(&empty_first_parent, 0);
    assert!(r.contains("@@@ -1,0 -1,4 +1,4 @@@\n+ a\n"), "{r}");

    let empty_mid_file = [
        "diff --cc g.txt",
        "--- a/g.txt",
        "+++ b/g.txt",
        "@@@ -17,6 -17,8 +17,7 @@@ tw",
        "  17",
        "  18",
        "  19",
        " -two-a",
        " -two-b",
        "++x",
        "  20",
        "  21",
        "  22",
        "",
    ];
    let r = compress(&empty_mid_file, 0);
    assert!(r.contains("@@@ -20,0 -20,2 +20,1 @@@ tw\n -two-a\n"), "{r}");
}

/// Edits past the extent the header declares are malformed input: the
/// hunk passes through as it came.
#[test]
fn edits_past_an_understated_header_are_kept() {
    let compress = |hunk: &[&str]| {
        let input = ["diff --git a/f b/f", "--- a/f", "+++ b/f"]
            .iter()
            .chain(hunk)
            .copied()
            .collect::<Vec<_>>()
            .join("\n");
        let cfg = DiffCompressorConfig {
            min_lines_for_ccr: 5,
            max_context_lines: 0,
            ..Default::default()
        };
        DiffCompressor::new(cfg).compress(&input, "").compressed
    };

    let r = compress(&["@@ -1 +1 @@", "-a", "+b", "-c", "+d", ""]);
    assert!(r.contains("@@ -1 +1 @@\n-a\n+b\n-c\n+d"), "{r}");

    let r = compress(&["@@ -1,2 +1,2 @@", " x", "-a", "+b", "-c", "+d", ""]);
    assert!(r.contains("@@ -1,2 +1,2 @@\n x\n-a\n+b\n-c\n+d"), "{r}");
}

/// What follows a hunk in `git format-patch` output stays whatever the
/// context radius, and doesn't count towards the hunk's line numbers.
#[test]
fn format_patch_envelope_survives_trimming() {
    let input = [
        "diff --git a/f b/f",
        "--- a/f",
        "+++ b/f",
        "@@ -1,5 +1,5 @@",
        "-a",
        "+b",
        " c1",
        " c2",
        " c3",
        " c4",
        "-- ",
        "2.43.0",
        "",
        "From 0000000 Mon Sep 17 00:00:00 2001",
        "---",
        " g | 2 +-",
        "",
    ]
    .join("\n");
    let cfg = DiffCompressorConfig {
        min_lines_for_ccr: 5,
        max_context_lines: 2,
        ..Default::default()
    };
    let r = DiffCompressor::new(cfg).compress(&input, "");
    assert!(
            r.compressed.contains(
                "@@ -1,3 +1,3 @@\n-a\n+b\n c1\n c2\n-- \n2.43.0\n\nFrom 0000000 Mon Sep 17 00:00:00 2001\n---\n g | 2 +-"
            ),
            "{}",
            r.compressed
        );
}

/// Bug-fix test: pre-diff content (commit headers, email-style
/// metadata) is preserved verbatim before the diff sections. Before
/// the fix, anything before the first `diff --git` was silently
/// dropped — `git log -p` output lost commit messages, Author, Date,
/// etc.
#[test]
fn bugfix_pre_diff_content_is_preserved() {
    let input = "commit abc1234567890\n\
                     Author: Tester <t@example.com>\n\
                     Date:   Mon Apr 25 12:00:00 2026\n\
                     \n    Refactor: rename and modify\n\n\
                     diff --git a/x.py b/x.py\n\
                     --- a/x.py\n\
                     +++ b/x.py\n\
                     @@ -1 +1 @@\n\
                     -a\n\
                     +b\n";
    let cfg = DiffCompressorConfig {
        min_lines_for_ccr: 5,
        ..Default::default()
    };
    let r = DiffCompressor::new(cfg).compress(input, "");
    assert!(
        r.compressed.starts_with("commit abc1234567890"),
        "pre-diff commit header dropped:\n{}",
        r.compressed
    );
    assert!(
        r.compressed.contains("Author: Tester"),
        "pre-diff Author header dropped:\n{}",
        r.compressed
    );
    assert!(
        r.compressed.contains("Refactor: rename and modify"),
        "pre-diff commit message dropped:\n{}",
        r.compressed
    );
    // And the diff itself is still there.
    assert!(r.compressed.contains("diff --git a/x.py b/x.py"));
    assert!(r.compressed.contains("-a"));
    assert!(r.compressed.contains("+b"));
}

#[test]
fn lockfile_collapsed_and_source_prioritized_over_fixtures() {
    let mut parts = Vec::new();
    let mut lock_body = String::new();
    for i in 0..80 {
        lock_body.push_str(&format!("-old_{i}\n+new_{i}\n"));
    }
    parts.push(format!(
            "diff --git a/Cargo.lock b/Cargo.lock\nindex 111..222 100644\n--- a/Cargo.lock\n+++ b/Cargo.lock\n@@ -1,80 +1,80 @@\n{lock_body}"
        ));
    for i in 0..22 {
        parts.push(format!(
                "diff --git a/tests/fixtures/f_{i:02}.json b/tests/fixtures/f_{i:02}.json\nindex 111..222 100644\n--- a/tests/fixtures/f_{i:02}.json\n+++ b/tests/fixtures/f_{i:02}.json\n@@ -1,5 +1,5 @@\n-a\n+b\n-c\n+d\n"
            ));
    }
    parts.push(
            "diff --git a/src/auth.py b/src/auth.py\nindex 333..444 100644\n--- a/src/auth.py\n+++ b/src/auth.py\n@@ -1,3 +1,3 @@\n-return True\n+return False\n".into()
        );
    parts.push(
            "diff --git a/scripts/deploy.sh b/scripts/deploy.sh\nnew file mode 100755\nindex 000..555\n--- /dev/null\n+++ b/scripts/deploy.sh\n@@ -0,0 +1,2 @@\n+#!/usr/bin/env bash\n+echo ok\n".into()
        );
    let input = parts.concat();
    let r = DiffCompressor::default().compress(&input, "");
    assert!(r.compressed.contains("src/auth.py"), "source file dropped");
    assert!(
        r.compressed.contains("new file mode 100755"),
        "executable mode lost"
    );
    assert!(r.compressed.contains("files omitted by max_files:"));
}

#[test]
fn lockfile_with_spaces_collapses_and_emits_ccr_even_under_20pct_savings() {
    let mut parts = Vec::new();
    let mut lock_body = String::new();
    for i in 0..22 {
        lock_body.push_str(&format!("+dep_{i} = \"1.0\"\n"));
    }
    parts.push(format!(
            "diff --git a/workspace app/Cargo.lock b/workspace app/Cargo.lock\nindex 111..222 100644\n--- a/workspace app/Cargo.lock\t\n+++ b/workspace app/Cargo.lock\t\n@@ -1,1 +1,23 @@\n header\n{lock_body}"
        ));
    for i in 0..16 {
        let mut body = String::new();
        for j in 0..8 {
            body.push_str(&format!("-old_{i}_{j}\n+new_{i}_{j}\n"));
        }
        parts.push(format!(
                "diff --git a/src/mod_{i}.py b/src/mod_{i}.py\nindex 111..222 100644\n--- a/src/mod_{i}.py\n+++ b/src/mod_{i}.py\n@@ -1,8 +1,8 @@\n{body}"
            ));
    }
    let input = parts.concat();
    let r = DiffCompressor::default().compress(&input, "");
    assert!(r.compressed.contains("[generated/lockfile diff collapsed:"));
    assert!(
        r.cache_key.is_some(),
        "collapsed lockfile must emit CCR key"
    );
}

#[test]
fn lockfile_collapse_preserves_format_patch_envelope() {
    let mut lock_body = String::new();
    for i in 0..30 {
        lock_body.push_str(&format!("-old_{i}\n+new_{i}\n"));
    }
    let input = format!(
        "From 1111111 Mon Sep 17 00:00:00 2001\nSubject: [PATCH 1/2] bump lock\n\n\
diff --git a/Cargo.lock b/Cargo.lock\nindex 111..222 100644\n--- a/Cargo.lock\n+++ b/Cargo.lock\n\
@@ -1,30 +1,30 @@\n{lock_body}-- \n2.40.0\n\n\
From 2222222 Mon Sep 17 00:00:00 2001\nAuthor: Alice <a@example.com>\nSubject: [PATCH 2/2] accept older dep\n\n\
diff --git a/src/lib.rs b/src/lib.rs\nindex 333..444 100644\n--- a/src/lib.rs\n+++ b/src/lib.rs\n\
@@ -1,2 +1,2 @@\n-v1\n+v2\n"
    );
    let r = DiffCompressor::default().compress(&input, "");
    assert!(r.compressed.contains("[generated/lockfile diff collapsed:"));
    assert!(
        r.compressed
            .contains("Subject: [PATCH 2/2] accept older dep"),
        "second commit message lost:\n{}",
        r.compressed
    );
}

#[test]
fn file_cap_keeps_patch_envelope_of_dropped_lockfile() {
    let mut lock_body = String::new();
    for i in 0..40 {
        lock_body.push_str(&format!("-old_{i}\n+new_{i}\n"));
    }
    let mut input = format!(
        "From 1111111 Mon Sep 17 00:00:00 2001\nSubject: [PATCH 1/2] bump lock\n\n\
diff --git a/Cargo.lock b/Cargo.lock\nindex 111..222 100644\n--- a/Cargo.lock\n+++ b/Cargo.lock\n\
@@ -1,40 +1,40 @@\n{lock_body}-- \n2.40.0\n\n\
From 2222222 Mon Sep 17 00:00:00 2001\nAuthor: Alice <a@example.com>\n\
Subject: [PATCH 2/2] explain compatibility\n\n"
    );
    for i in 0..20 {
        input.push_str(&format!(
            "diff --git a/src/m{i:02}.rs b/src/m{i:02}.rs\nindex 333..444 100644\n\
--- a/src/m{i:02}.rs\n+++ b/src/m{i:02}.rs\n@@ -1,1 +1,1 @@\n-v1\n+v2\n"
        ));
    }
    input.push_str("-- \n2.40.0\n");
    let r = DiffCompressor::default().compress(&input, "");
    let out = &r.compressed;
    assert!(
        out.contains("files omitted by max_files: Cargo.lock"),
        "{out}"
    );
    let subject = out
        .find("Subject: [PATCH 2/2] explain compatibility")
        .unwrap_or_else(|| panic!("second patch subject lost:\n{out}"));
    assert!(out.contains("Author: Alice <a@example.com>"), "{out}");
    let first_source = out.find("diff --git a/src/m00.rs").expect("source kept");
    assert!(subject < first_source, "subject after its diffs:\n{out}");
}

/// `git format-patch --stdout --no-signature -2`: no `-- ` line separates
/// the lockfile's last hunk from the next patch's mbox headers.
#[test]
fn file_cap_keeps_next_patch_envelope_without_signature() {
    let mut lock_body = String::new();
    for i in 0..40 {
        lock_body.push_str(&format!("-checksum = \"old{i}\"\n+checksum = \"new{i}\"\n"));
    }
    let mut stat = String::new();
    for i in 0..20 {
        stat.push_str(&format!(" src/m{i:02}.rs | 2 +-\n"));
    }
    let mut input = format!(
        "From 1111111111111111111111111111111111111111 Mon Sep 17 00:00:00 2001\n\
From: Alice <a@example.com>\nSubject: [PATCH 1/2] bump lock\n\n---\n \
Cargo.lock | 80 +++++++++++-----------\n 1 file changed, 40 insertions(+), 40 deletions(-)\n\n\
diff --git a/Cargo.lock b/Cargo.lock\nindex 111..222 100644\n--- a/Cargo.lock\n+++ b/Cargo.lock\n\
@@ -1,40 +1,40 @@\n{lock_body}\n\
From 2222222222222222222222222222222222222222 Mon Sep 17 00:00:00 2001\n\
From: Alice <a@example.com>\nSubject: [PATCH 2/2] explain compatibility\n\n---\n{stat} \
20 files changed, 20 insertions(+), 20 deletions(-)\n\n"
    );
    for i in 0..20 {
        input.push_str(&format!(
            "diff --git a/src/m{i:02}.rs b/src/m{i:02}.rs\nindex 333..444 100644\n\
--- a/src/m{i:02}.rs\n+++ b/src/m{i:02}.rs\n@@ -1 +1 @@\n-v1\n+v2\n"
        ));
    }
    let r = DiffCompressor::default().compress(&input, "");
    let out = &r.compressed;
    assert!(
        out.contains("files omitted by max_files: Cargo.lock"),
        "{out}"
    );
    let subject = out
        .find("Subject: [PATCH 2/2] explain compatibility")
        .unwrap_or_else(|| panic!("second patch subject lost:\n{out}"));
    let author = out
        .rfind("From: Alice <a@example.com>")
        .unwrap_or_else(|| panic!("second patch author lost:\n{out}"));
    let first_source = out.find("diff --git a/src/m00.rs").expect("source kept");
    assert!(
        author < subject && subject < first_source,
        "envelope out of place:\n{out}"
    );
}

/// `git format-patch --stdout [--no-signature] -2`: commit 1 edits
/// `first` (`first_edits` one-line changes), commit 2 edits `sources`
/// source files by one line each, with 2 context lines per side
/// (the default `max_context_lines`, so nothing is trimmed).
fn patch_series(signature: bool, first: &str, first_edits: usize, sources: usize) -> String {
    let patch = |n: usize, files: &[(String, usize)]| {
        let mut p = format!(
            "From {n}{n}{n}{n}{n}{n}{n}{n}{n}{n} Mon Sep 17 00:00:00 2001\n\
From: Alice <a@example.com>\nDate: Mon, 14 Dec 2026 10:00:00 +0000\n\
Subject: [PATCH {n}/2] change {n}\n\n---\n"
        );
        for (f, e) in files {
            p.push_str(&format!(" {f} | {} +-\n", 2 * e));
        }
        p.push_str(&format!(" {} files changed\n\n", files.len()));
        for (f, e) in files {
            p.push_str(&format!(
                "diff --git a/{f} b/{f}\nindex 111..222 100644\n--- a/{f}\n+++ b/{f}\n\
@@ -1,{0} +1,{0} @@\n ctx1\n ctx2\n",
                e + 4
            ));
            for i in 0..*e {
                p.push_str(&format!("-old {i}\n+new {i}\n"));
            }
            p.push_str(" ctx3\n ctx4\n");
        }
        p.push_str(if signature { "-- \n2.47.0\n\n" } else { "\n" });
        p
    };
    let srcs: Vec<(String, usize)> = (0..sources)
        .map(|i| (format!("src/m{i:02}.rs"), 1))
        .collect();
    patch(1, &[(first.to_string(), first_edits)]) + &patch(2, &srcs)
}

/// Whenever changed lines are dropped, the output must carry a key that
/// recovers the original byte-for-byte, on either side of the savings
/// cutoff, with or without a signature, whatever kind of file is dropped.
#[test]
fn dropped_changes_always_carry_a_recoverable_key() {
    use crate::ccr::InMemoryCcrStore;
    // (signature, first file, its edits, source files, changes dropped)
    let cases = [
        (false, "tests/fixtures/case.txt", 1, 20, true),
        (true, "tests/fixtures/case.txt", 1, 20, true),
        (false, "tests/fixtures/case.txt", 60, 20, true),
        (false, "src/zz.rs", 1, 20, true),
        (true, "src/zz.rs", 1, 20, true),
        (false, "Cargo.lock", 40, 20, true),
        (true, "Cargo.lock", 40, 1, true),
        (false, "Cargo.lock", 40, 0, true),
        (false, "src/zz.rs", 1, 19, false),
        (true, "tests/fixtures/case.txt", 1, 10, false),
    ];
    let mut below_cutoff = [false, false];
    for (sig, first, edits, sources, dropped) in cases {
        let input = patch_series(sig, first, edits, sources);
        let label = format!("sig={sig} first={first} edits={edits} sources={sources}");
        let r = DiffCompressor::default().compress(&input, "");
        assert_eq!(r.changes_dropped, dropped, "{label}:\n{}", r.compressed);
        if dropped {
            below_cutoff[usize::from(
                (r.compressed_line_count as f64) < (r.original_line_count as f64) * 0.8,
            )] = true;
        }
        let store = InMemoryCcrStore::new();
        let (with_store, _) =
            DiffCompressor::default().compress_with_store(&input, "", Some(&store));
        assert_eq!(with_store.compressed, r.compressed, "{label}");
        if !dropped {
            continue;
        }
        let key = r
            .cache_key
            .as_deref()
            .unwrap_or_else(|| panic!("{label}: changes dropped without a key:\n{}", r.compressed));
        assert!(
            r.compressed
                .ends_with(&format!("Retrieve full diff: hash={key}]")),
            "{label}"
        );
        assert_eq!(store.get(key).as_deref(), Some(input.as_str()), "{label}");
    }
    assert_eq!(
        below_cutoff,
        [true, true],
        "table must cover both sides of the cutoff"
    );
}

#[test]
fn renamed_generated_file_still_collapses() {
    let mut body = String::new();
    for i in 0..30 {
        body.push_str(&format!("-old_{i}\n+new_{i}\n"));
    }
    let input = format!(
        "diff --git a/proto/widget.pb.go b/proto/widget_gen.go\n\
similarity index 60%\nrename from proto/widget.pb.go\nrename to proto/widget_gen.go\n\
--- a/proto/widget.pb.go\n+++ b/proto/widget_gen.go\n@@ -1,30 +1,30 @@\n{body}"
    );
    let r = DiffCompressor::default().compress(&input, "");
    assert!(r.compressed.contains("[generated/lockfile diff collapsed:"));
}
