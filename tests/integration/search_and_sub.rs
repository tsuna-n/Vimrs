//! Search (`/`, `?`, `n`, `N`, `*`, `#`, `:noh`) and Ex substitution
//! (`:%s/a/b/g`, `:2,4s/foo/bar/`, atomic single-`u` undo).

use vimrs::core::Position;
use vimrs::modal::{CommandLineKind, Mode};

use super::helpers::{cursor, editor_with, keys, text};

#[test]
fn forward_search_n_big_n_wrap_and_noh() {
    let mut ed = editor_with("alpha foo beta\ngamma foo delta\nfoo omega");
    let win = ed.active_window_id();

    // Verify incremental command-line prompt state while typing /foo.
    keys(&mut ed, "/foo");
    assert_eq!(ed.mode(), Mode::CommandLine(CommandLineKind::SearchForward));
    assert!(ed.cmdline().active);
    assert_eq!(ed.cmdline().prefix, '/');
    assert_eq!(ed.cmdline().text, "foo");

    keys(&mut ed, "<CR>");
    assert_eq!(ed.mode(), Mode::Normal);
    assert!(!ed.cmdline().active);
    assert_eq!(cursor(&ed), Position::new(0, 6));

    // All three visible matches are highlighted.
    let matches = ed.search_matches_for_window(win);
    assert_eq!(matches.len(), 3);

    // n advances through matches and wraps to top.
    keys(&mut ed, "n");
    assert_eq!(cursor(&ed), Position::new(1, 6));
    keys(&mut ed, "n");
    assert_eq!(cursor(&ed), Position::new(2, 0));
    keys(&mut ed, "n");
    assert_eq!(cursor(&ed), Position::new(0, 6));

    // N searches backward and wraps to bottom.
    keys(&mut ed, "N");
    assert_eq!(cursor(&ed), Position::new(2, 0));
    keys(&mut ed, "N");
    assert_eq!(cursor(&ed), Position::new(1, 6));

    // :noh clears active highlight while preserving pattern for n/N.
    keys(&mut ed, ":noh<CR>");
    assert!(ed.search_matches_for_window(win).is_empty());

    keys(&mut ed, "n");
    assert_eq!(cursor(&ed), Position::new(2, 0));
}

#[test]
fn backward_search_question_mark_n_and_big_n() {
    let mut ed = editor_with("bar one\ntwo bar\nthree bar");

    // Start at beginning of last line (2, 0) so backward search jumps cleanly to (1, 4).
    keys(&mut ed, "G0?bar");
    assert_eq!(
        ed.mode(),
        Mode::CommandLine(CommandLineKind::SearchBackward)
    );
    assert_eq!(ed.cmdline().prefix, '?');

    keys(&mut ed, "<CR>");
    assert_eq!(cursor(&ed), Position::new(1, 4));

    // n continues backward, then wraps to bottom match.
    keys(&mut ed, "n");
    assert_eq!(cursor(&ed), Position::new(0, 0));
    keys(&mut ed, "n");
    assert_eq!(cursor(&ed), Position::new(2, 6));

    // N reverses direction (forward).
    keys(&mut ed, "N");
    assert_eq!(cursor(&ed), Position::new(0, 0));
    keys(&mut ed, "N");
    assert_eq!(cursor(&ed), Position::new(1, 4));
}

#[test]
fn star_and_hash_search_whole_word_under_cursor() {
    let mut ed = editor_with("foo foobar foo\nbar foo baz\nfoo end");
    assert_eq!(cursor(&ed), Position::new(0, 0));

    // * matches whole word \bfoo\b, skipping "foobar".
    keys(&mut ed, "*");
    assert_eq!(cursor(&ed), Position::new(0, 11));
    keys(&mut ed, "*");
    assert_eq!(cursor(&ed), Position::new(1, 4));
    keys(&mut ed, "*");
    assert_eq!(cursor(&ed), Position::new(2, 0));

    // # searches backward for whole word under cursor.
    keys(&mut ed, "#");
    assert_eq!(cursor(&ed), Position::new(1, 4));
    keys(&mut ed, "#");
    assert_eq!(cursor(&ed), Position::new(0, 11));
    keys(&mut ed, "#");
    assert_eq!(cursor(&ed), Position::new(0, 0));
}

#[test]
fn substitute_global_and_single_undo_reverts_entire_buffer() {
    let original = "a x a\nb a c\naaa";
    let mut ed = editor_with(original);

    keys(&mut ed, ":%s/a/b/g<CR>");
    assert_eq!(text(&ed), "b x b\nb b c\nbbb");

    // A single `u` undoes the entire multi-line :%s transaction atomically.
    keys(&mut ed, "u");
    assert_eq!(text(&ed), original);
    assert!(!ed.active_buffer().is_dirty());

    // And a single Ctrl-r redoes the entire substitution.
    keys(&mut ed, "<C-r>");
    assert_eq!(text(&ed), "b x b\nb b c\nbbb");
}

#[test]
fn substitute_line_range_first_match_per_line_and_case_insensitive() {
    let original = "foo foo\nfoo foo\nno match\nx foo y foo\nfoo foo";
    let mut ed = editor_with(original);

    // Without /g flag, only the first occurrence on 1-based lines 2..=4 is replaced.
    keys(&mut ed, ":2,4s/foo/bar/<CR>");
    assert_eq!(
        text(&ed),
        "foo foo\nbar foo\nno match\nx bar y foo\nfoo foo"
    );

    // Single undo reverts all lines modified in :2,4s.
    keys(&mut ed, "u");
    assert_eq!(text(&ed), original);

    // Case-insensitive global flag /gi.
    let mut ed = editor_with("Foo FOO foo");
    keys(&mut ed, ":%s/foo/bar/gi<CR>");
    assert_eq!(text(&ed), "bar bar bar");

    // Non-matching substitution reports error status without mutating buffer.
    keys(&mut ed, ":%s/nomatch/xyz/g<CR>");
    assert_eq!(text(&ed), "bar bar bar");
    assert!(ed.status().is_error_message);
}
