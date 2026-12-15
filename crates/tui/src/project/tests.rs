use super::*;
use std::fs;

fn write_file(root: &Path, rel: &str, bytes: &[u8]) -> PathBuf {
    let full = root.join(rel);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(&full, bytes).unwrap();
    full
}

#[test]
fn file_search_empty_query_lists_files_with_absolute_paths_and_zero_line() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "src/main.rs", b"fn main() {}\n");
    write_file(dir.path(), "README.md", b"# Vimrs\n");
    write_file(dir.path(), "crates/tui/src/project.rs", b"// project\n");

    let cancel = AtomicBool::new(false);
    let hits = search(dir.path(), "", false, &cancel);

    assert_eq!(hits.len(), 3);
    for hit in &hits {
        assert!(
            hit.path.is_absolute(),
            "expected absolute path: {:?}",
            hit.path
        );
        assert_eq!(hit.line, 0);
        assert!(hit.path.is_file());
    }
    let labels: Vec<&str> = hits.iter().map(|h| h.label.as_str()).collect();
    assert_eq!(
        labels,
        vec!["README.md", "crates/tui/src/project.rs", "src/main.rs"]
    );
}

#[test]
fn file_search_fuzzy_ranks_basename_and_contiguous_matches_first() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "a/p/r/o/j/other.txt", b"");
    write_file(dir.path(), "crates/tui/src/project.rs", b"");
    write_file(dir.path(), "docs/project_notes.md", b"");
    write_file(dir.path(), "src/unrelated.rs", b"");

    let cancel = AtomicBool::new(false);
    let hits = search(dir.path(), "project.rs", false, &cancel);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].label, "crates/tui/src/project.rs");

    let hits = search(dir.path(), "proj", false, &cancel);
    assert!(hits.len() >= 3);
    assert!(
        hits[0].label == "crates/tui/src/project.rs" || hits[0].label == "docs/project_notes.md"
    );
    assert_eq!(hits.last().unwrap().label, "a/p/r/o/j/other.txt");

    // Multi-word fuzzy query across directory and filename.
    let multi = search(dir.path(), "tui proj", false, &cancel);
    assert_eq!(multi.len(), 1);
    assert_eq!(multi[0].label, "crates/tui/src/project.rs");

    // Trailing whitespace while typing still matches.
    let trailing = search(dir.path(), "project.rs ", false, &cancel);
    assert_eq!(trailing.len(), 1);
    assert_eq!(trailing[0].label, "crates/tui/src/project.rs");
}

#[test]
fn relative_root_still_produces_absolute_hit_paths() {
    let cancel = AtomicBool::new(false);
    let hits = search(Path::new("src"), "project.rs", false, &cancel);
    assert!(hits.iter().any(|h| h.label == "project.rs"));
    for hit in &hits {
        assert!(hit.path.is_absolute());
    }
}

#[test]
fn file_search_supports_thai_and_unicode_paths() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "เอกสาร/คู่มือ.md", "สวัสดี\n".as_bytes());
    write_file(dir.path(), "src/app.rs", b"fn main() {}\n");

    let cancel = AtomicBool::new(false);
    let hits = search(dir.path(), "คู่มือ", false, &cancel);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].label, "เอกสาร/คู่มือ.md");
    assert!(hits[0].path.is_absolute());
}

#[test]
fn content_search_matches_literals_with_zero_based_lines_and_previews() {
    let dir = tempfile::tempdir().unwrap();
    write_file(
        dir.path(),
        "src/lib.rs",
        b"first line\n  let pattern = \"a.*[0]+(b)?$\"; // repeated a.*[0]+(b)?$\nthird line\n",
    );

    let cancel = AtomicBool::new(false);
    // Empty query in content mode returns nothing.
    assert!(search(dir.path(), "", true, &cancel).is_empty());

    // Regex metacharacters are matched literally and only emit one hit per line.
    let hits = search(dir.path(), "a.*[0]+(b)?$", true, &cancel);
    assert_eq!(hits.len(), 1);
    assert!(hits[0].path.is_absolute());
    assert_eq!(hits[0].line, 1);
    assert!(hits[0].label.starts_with("src/lib.rs:2: "));
    assert!(hits[0].label.contains("a.*[0]+(b)?$"));
}

#[test]
fn content_search_smart_case_and_thai_and_bom_and_crlf() {
    let dir = tempfile::tempdir().unwrap();
    write_file(
        dir.path(),
        "notes.txt",
        "\u{feff}สวัสดี Vimrs\r\nHello World\r\nhello again\r\n".as_bytes(),
    );

    let cancel = AtomicBool::new(false);

    // Lowercase query matches case-insensitively.
    let lower = search(dir.path(), "hello", true, &cancel);
    assert_eq!(lower.len(), 2);
    assert_eq!(lower[0].line, 1);
    assert_eq!(lower[1].line, 2);

    // Uppercase query matches case-sensitively.
    let upper = search(dir.path(), "Hello", true, &cancel);
    assert_eq!(upper.len(), 1);
    assert_eq!(upper[0].line, 1);

    // Thai literal match on BOM-prefixed first line.
    let thai = search(dir.path(), "สวัสดี", true, &cancel);
    assert_eq!(thai.len(), 1);
    assert_eq!(thai[0].line, 0);
    assert_eq!(thai[0].label, "notes.txt:1: สวัสดี Vimrs");
}

#[test]
fn respects_gitignore_ignore_nested_ignore_and_skips_dot_git() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), ".gitignore", b"ignored_dir/\n*.log\n");
    write_file(dir.path(), ".ignore", b"secret.txt\n");
    write_file(dir.path(), "sub/.gitignore", b"local_ignored.rs\n");
    write_file(dir.path(), ".git/config", b"needle inside git\n");
    write_file(dir.path(), "ignored_dir/a.rs", b"needle ignored dir\n");
    write_file(dir.path(), "app.log", b"needle log\n");
    write_file(dir.path(), "secret.txt", b"needle secret\n");
    write_file(dir.path(), "sub/local_ignored.rs", b"needle nested\n");
    write_file(dir.path(), "sub/visible.rs", b"needle visible\n");

    let cancel = AtomicBool::new(false);

    let file_hits = search(dir.path(), "", false, &cancel);
    let file_labels: Vec<&str> = file_hits.iter().map(|h| h.label.as_str()).collect();
    assert!(file_labels.contains(&"sub/visible.rs"));
    assert!(!file_labels.iter().any(|l| l.contains(".git/")));
    assert!(!file_labels.iter().any(|l| l.contains("ignored_dir")));
    assert!(!file_labels.iter().any(|l| l.ends_with(".log")));
    assert!(!file_labels.iter().any(|l| l.contains("secret.txt")));
    assert!(!file_labels.iter().any(|l| l.contains("local_ignored.rs")));

    let content_hits = search(dir.path(), "needle", true, &cancel);
    assert_eq!(content_hits.len(), 1);
    assert_eq!(content_hits[0].label, "sub/visible.rs:1: needle visible");
}

#[test]
fn content_search_skips_binaries_and_oversized_files() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "good.rs", b"let target = 42;\n");
    write_file(dir.path(), "nul.bin", b"let target = 42;\0\x01\x02");
    write_file(
        dir.path(),
        "invalid_utf8.bin",
        &[
            0x89, b'P', b'N', b'G', 0xff, b't', b'a', b'r', b'g', b'e', b't',
        ],
    );
    write_file(
        dir.path(),
        "control.bin",
        &[0x01, 0x02, 0x03, 0x04, b't', b'a', b'r', b'g', b'e', b't'],
    );

    // Oversized file above default 1 MiB limit.
    let mut huge = vec![b'x'; (MAX_FILE_BYTES as usize) + 64];
    huge.extend_from_slice(b"\ntarget\n");
    write_file(dir.path(), "huge.txt", &huge);

    let cancel = AtomicBool::new(false);
    let hits = search(dir.path(), "target", true, &cancel);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].label, "good.rs:1: let target = 42;");

    // Also verify tighter custom max_file_bytes limit.
    let tight = search_with_limits(
        dir.path(),
        "target",
        true,
        &cancel,
        SearchLimits {
            max_file_bytes: 8,
            ..SearchLimits::default()
        },
    );
    assert!(tight.is_empty());
}

#[test]
fn results_are_bounded_for_both_file_and_content_search() {
    let dir = tempfile::tempdir().unwrap();
    for i in 0..250 {
        write_file(
            dir.path(),
            &format!("f_{i:03}.txt"),
            b"match line one\nmatch line two\n",
        );
    }

    let cancel = AtomicBool::new(false);
    assert_eq!(search(dir.path(), "", false, &cancel).len(), MAX_RESULTS);
    assert_eq!(search(dir.path(), "f_", false, &cancel).len(), MAX_RESULTS);
    assert_eq!(
        search(dir.path(), "match", true, &cancel).len(),
        MAX_RESULTS
    );

    let small_limits = SearchLimits {
        max_results: 5,
        ..SearchLimits::default()
    };
    assert_eq!(
        search_with_limits(dir.path(), "", false, &cancel, small_limits).len(),
        5
    );
    assert_eq!(
        search_with_limits(dir.path(), "f_", false, &cancel, small_limits).len(),
        5
    );
    assert_eq!(
        search_with_limits(dir.path(), "match", true, &cancel, small_limits).len(),
        5
    );
}

#[test]
fn cancellation_stops_file_and_content_search_immediately() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "a.rs", b"hello world\n");

    let cancelled = AtomicBool::new(true);
    assert!(search(dir.path(), "", false, &cancelled).is_empty());
    assert!(search(dir.path(), "a.rs", false, &cancelled).is_empty());
    assert!(search(dir.path(), "hello", true, &cancelled).is_empty());
}

#[test]
fn long_line_preview_keeps_match_visible_and_sanitizes_controls() {
    let dir = tempfile::tempdir().unwrap();
    let long_line = format!(
        "{}\tneedle_here\x1b[31m{}\n",
        "a".repeat(240),
        "b".repeat(240)
    );
    write_file(dir.path(), "minified.js", long_line.as_bytes());

    let cancel = AtomicBool::new(false);
    let hits = search(dir.path(), "needle_here", true, &cancel);
    assert_eq!(hits.len(), 1);
    assert!(hits[0].label.contains("needle_here"));
    assert!(!hits[0].label.chars().any(char::is_control));
    assert!(hits[0].label.chars().count() <= "minified.js:1: ".len() + MAX_PREVIEW_CHARS);
}

#[test]
fn handles_invalid_roots_and_long_fuzzy_candidates_gracefully() {
    let dir = tempfile::tempdir().unwrap();
    let file = write_file(dir.path(), "only.txt", b"hello\n");
    let cancel = AtomicBool::new(false);

    // Nonexistent path and file path as root both return empty cleanly.
    assert!(search(&dir.path().join("missing"), "", false, &cancel).is_empty());
    assert!(search(&file, "hello", true, &cancel).is_empty());

    // Long candidate exercises greedy fallback safely.
    let long_candidate = format!("{}/target_file.rs", "segment/".repeat(80));
    assert!(fuzzy::fuzzy_score("target_file", &long_candidate).is_some());
    assert!(fuzzy::fuzzy_score("zzz_not_present", &long_candidate).is_none());
}

#[test]
fn long_thai_and_unicode_preview_never_splits_grapheme_clusters() {
    let dir = tempfile::tempdir().unwrap();
    // Each "กั" is 2 chars (base + combining vowel) and each "ที่" is 3 chars (base + vowel + tone).
    let long_thai = format!("{} คำค้นหาพิเศษ {}\n", "กั".repeat(95), "ที่".repeat(95));
    write_file(dir.path(), "thai_long.txt", long_thai.as_bytes());

    let cancel = AtomicBool::new(false);
    let hits = search_with_limits(
        dir.path(),
        "คำค้นหาพิเศษ",
        true,
        &cancel,
        SearchLimits {
            max_preview_chars: 51,
            ..SearchLimits::default()
        },
    );
    assert_eq!(hits.len(), 1);
    let preview = hits[0]
        .label
        .strip_prefix("thai_long.txt:1: ")
        .expect("expected path:line prefix");
    assert!(preview.contains("คำค้นหาพิเศษ"));
    assert!(preview.chars().count() <= 51);
    assert!(preview.starts_with('…'));
    assert!(preview.ends_with('…'));

    // Stripping the ellipses must not expose an orphaned leading Thai combining mark
    // or a truncated consonant without its combining mark at the tail.
    let inner = preview.trim_start_matches('…').trim_end_matches('…');
    let first_ch = inner.chars().next().unwrap();
    assert!(
        !matches!(first_ch, '\u{0E31}' | '\u{0E34}'..='\u{0E3A}' | '\u{0E47}'..='\u{0E4E}'),
        "preview started with orphaned Thai combining mark: {preview:?}"
    );
    assert!(
        !inner.ends_with('ท') && !inner.ends_with('\u{0E35}'),
        "preview split trailing Thai cluster 'ที่': {preview:?}"
    );

    // Unicode case-folding expansion ('İ' -> 'i\u{307}') must still align preview on the match.
    let turkish = format!("{} {} {}", "İ".repeat(80), "ÖrnekMetin", "x".repeat(120));
    write_file(dir.path(), "unicode_case.txt", turkish.as_bytes());
    let case_hits = search_with_limits(
        dir.path(),
        "örnekmetin",
        true,
        &cancel,
        SearchLimits {
            max_preview_chars: 48,
            ..SearchLimits::default()
        },
    );
    assert_eq!(case_hits.len(), 1);
    assert!(
        case_hits[0].label.contains("ÖrnekMetin"),
        "expected full matched token in preview: {:?}",
        case_hits[0].label
    );
}
