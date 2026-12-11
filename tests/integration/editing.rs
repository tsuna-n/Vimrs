//! Core modal editing workflows: text objects (`ciw`, `dap`), counts (`3dd`),
//! dot-repeat (`.`), undo/redo (`u`, `Ctrl-r`), Replace mode (`R`, `r{ch}`),
//! line joining (`J`), single-key normal edits (`x`, `X`, `D`, `C`, `Y`),
//! and all Insert entry points (`i`, `a`, `I`, `A`, `o`, `O`, `s`, `S`).

use vimrs::core::Position;
use vimrs::modal::{CursorShape, KeyEvent, Mode};

use super::helpers::{cursor, editor_with, key, keys, text};

#[test]
fn ciw_changes_inner_word_from_start_and_middle() {
    let mut ed = editor_with("hello world foo");
    assert_eq!(ed.mode(), Mode::Normal);
    assert_eq!(ed.status().cursor_shape, CursorShape::Block);

    // Move into the middle of "world" ('r' at col 8).
    keys(&mut ed, "wll");
    assert_eq!(cursor(&ed), Position::new(0, 8));

    // Enter Insert mode via ciw.
    keys(&mut ed, "ciw");
    assert_eq!(ed.mode(), Mode::Insert);
    assert_eq!(ed.status().cursor_shape, CursorShape::Bar);

    keys(&mut ed, "rust<Esc>");
    assert_eq!(ed.mode(), Mode::Normal);
    assert_eq!(text(&ed), "hello rust foo");

    // Also verify ciw from the very start of a word.
    keys(&mut ed, "0ciwHI<Esc>");
    assert_eq!(text(&ed), "HI rust foo");
}

#[test]
fn text_objects_diw_daw_quotes_and_delimiters() {
    let mut ed = editor_with("alpha beta gamma");
    keys(&mut ed, "wdiw");
    assert_eq!(text(&ed), "alpha  gamma");

    let mut ed = editor_with("alpha beta gamma");
    keys(&mut ed, "wdaw");
    assert_eq!(text(&ed), "alpha gamma");

    let mut ed = editor_with("say(\"hello world\")");
    keys(&mut ed, "fhci\"bye<Esc>");
    assert_eq!(text(&ed), "say(\"bye\")");

    let mut ed = editor_with("call(one, two)");
    keys(&mut ed, "foci(arg<Esc>");
    assert_eq!(text(&ed), "call(arg)");

    let mut ed = editor_with("fn f() { old_body }");
    keys(&mut ed, "foci{ new_body <Esc>");
    assert_eq!(text(&ed), "fn f() { new_body }");

    let mut ed = editor_with("arr[1, 2, 3]");
    keys(&mut ed, "f1ci[0<Esc>");
    assert_eq!(text(&ed), "arr[0]");
}

#[test]
fn dap_deletes_around_paragraph_and_dip_preserves_blank_lines() {
    let mut ed = editor_with("para1 line1\npara1 line2\n\npara2 line1\npara2 line2");
    keys(&mut ed, "dap");
    assert_eq!(text(&ed), "para2 line1\npara2 line2");
    assert_eq!(cursor(&ed).line, 0);

    // Middle paragraph bordered by blank lines.
    let mut ed = editor_with("first\n\nsecond a\nsecond b\n\nthird");
    keys(&mut ed, "jjdap");
    assert_eq!(text(&ed), "first\n\nthird");

    // Inner paragraph keeps blank-line separators intact.
    let mut ed = editor_with("first\n\nsecond a\nsecond b\n\nthird");
    keys(&mut ed, "jjdip");
    assert_eq!(text(&ed), "first\n\n\nthird");
}

#[test]
fn three_dd_deletes_three_lines_and_handles_middle_of_buffer() {
    let mut ed = editor_with("line1\nline2\nline3\nline4\nline5");
    keys(&mut ed, "3dd");
    assert_eq!(text(&ed), "line4\nline5");
    assert_eq!(cursor(&ed).line, 0);

    let mut ed = editor_with("line1\nline2\nline3\nline4\nline5");
    keys(&mut ed, "j3dd");
    assert_eq!(text(&ed), "line1\nline5");
    assert_eq!(cursor(&ed).line, 1);
}

#[test]
fn dot_repeat_replays_ciw_dd_and_insert_sessions() {
    // Repeat ciw across multiple words.
    let mut ed = editor_with("one two three");
    keys(&mut ed, "ciwONE<Esc>");
    assert_eq!(text(&ed), "ONE two three");

    keys(&mut ed, "w.");
    assert_eq!(text(&ed), "ONE ONE three");

    keys(&mut ed, "w.");
    assert_eq!(text(&ed), "ONE ONE ONE");

    // Repeat 2dd.
    let mut ed = editor_with("a\nb\nc\nd\ne\nf");
    keys(&mut ed, "2dd");
    assert_eq!(text(&ed), "c\nd\ne\nf");
    keys(&mut ed, ".");
    assert_eq!(text(&ed), "e\nf");

    // Repeat an Insert session (A!<Esc>).
    let mut ed = editor_with("hello");
    keys(&mut ed, "A!<Esc>");
    assert_eq!(text(&ed), "hello!");
    keys(&mut ed, ".");
    assert_eq!(text(&ed), "hello!!");

    // Repeat single-character delete x.
    let mut ed = editor_with("abcdef");
    keys(&mut ed, "x..");
    assert_eq!(text(&ed), "def");
}

#[test]
fn undo_and_ctrl_r_redo_restore_text_cursor_and_dirty_state() {
    let mut ed = editor_with("alpha\nbeta\ngamma");
    assert!(!ed.active_buffer().is_dirty());

    keys(&mut ed, "dd");
    assert_eq!(text(&ed), "beta\ngamma");
    assert!(ed.active_buffer().is_dirty());

    keys(&mut ed, "ciwBETA<Esc>");
    assert_eq!(text(&ed), "BETA\ngamma");

    // Single undo reverts ciw.
    keys(&mut ed, "u");
    assert_eq!(text(&ed), "beta\ngamma");
    assert!(ed.active_buffer().is_dirty());

    // Second undo reverts dd back to clean initial state.
    keys(&mut ed, "u");
    assert_eq!(text(&ed), "alpha\nbeta\ngamma");
    assert!(!ed.active_buffer().is_dirty());
    assert!(!ed.status().is_dirty);

    // Redo with Ctrl-r via KeyEvent::ctrl('r') and key-sequence notation.
    key(&mut ed, KeyEvent::ctrl('r'));
    assert_eq!(text(&ed), "beta\ngamma");
    assert!(ed.active_buffer().is_dirty());

    keys(&mut ed, "<C-r>");
    assert_eq!(text(&ed), "BETA\ngamma");

    // Branching undo: undo once, make a different edit, undo/redo follows new branch.
    keys(&mut ed, "u");
    assert_eq!(text(&ed), "beta\ngamma");
    keys(&mut ed, "ciwNEW<Esc>");
    assert_eq!(text(&ed), "NEW\ngamma");
    keys(&mut ed, "u");
    assert_eq!(text(&ed), "beta\ngamma");
    keys(&mut ed, "<C-r>");
    assert_eq!(text(&ed), "NEW\ngamma");
}

#[test]
fn replace_mode_and_single_char_replace() {
    // r{ch} in Normal mode keeps Normal mode.
    let mut ed = editor_with("hello");
    keys(&mut ed, "rH");
    assert_eq!(ed.mode(), Mode::Normal);
    assert_eq!(text(&ed), "Hello");

    // Counted r{ch}: 3rX.
    let mut ed = editor_with("abcdef");
    keys(&mut ed, "l3rX");
    assert_eq!(ed.mode(), Mode::Normal);
    assert_eq!(text(&ed), "aXXXef");

    // Continuous Replace mode R with underline cursor shape.
    let mut ed = editor_with("abcdef");
    keys(&mut ed, "llR");
    assert_eq!(ed.mode(), Mode::Replace);
    assert_eq!(ed.status().cursor_shape, CursorShape::Underline);

    keys(&mut ed, "XY<Esc>");
    assert_eq!(ed.mode(), Mode::Normal);
    assert_eq!(text(&ed), "abXYef");

    // Replace extending past end of line appends seamlessly.
    let mut ed = editor_with("ab");
    keys(&mut ed, "R1234<Esc>");
    assert_eq!(text(&ed), "1234");
}

#[test]
fn join_lines_and_single_key_edits_x_big_x_d_c_y() {
    // J joins lines with a single space, stripping leading indent of joined line.
    let mut ed = editor_with("hello\n    world\nfoo");
    keys(&mut ed, "J");
    assert_eq!(text(&ed), "hello world\nfoo");

    // Counted 3J joins 3 lines.
    let mut ed = editor_with("a\nb\nc\nd");
    keys(&mut ed, "3J");
    assert_eq!(text(&ed), "a b c\nd");

    // x deletes under cursor; X deletes before cursor.
    let mut ed = editor_with("abcdef");
    keys(&mut ed, "llx");
    assert_eq!(text(&ed), "abdef");
    keys(&mut ed, "X");
    assert_eq!(text(&ed), "adef");
    keys(&mut ed, "2x");
    assert_eq!(text(&ed), "af");

    // D deletes to end of line.
    let mut ed = editor_with("hello world");
    keys(&mut ed, "wD");
    assert_eq!(text(&ed), "hello ");

    // C changes to end of line and enters Insert mode.
    let mut ed = editor_with("hello world");
    keys(&mut ed, "wC");
    assert_eq!(ed.mode(), Mode::Insert);
    keys(&mut ed, "rust<Esc>");
    assert_eq!(text(&ed), "hello rust");

    // Y (Neovim default y$) yanks to end of line.
    let mut ed = editor_with("hello world");
    keys(&mut ed, "wY0P");
    assert_eq!(text(&ed), "worldhello world");
}

#[test]
fn insert_entry_variants_i_a_big_i_big_a_o_big_o_s_big_s() {
    // i: insert before cursor.
    let mut ed = editor_with("bc");
    keys(&mut ed, "ia<Esc>");
    assert_eq!(text(&ed), "abc");

    // a: append after cursor.
    let mut ed = editor_with("ac");
    keys(&mut ed, "ab<Esc>");
    assert_eq!(text(&ed), "abc");

    // I: insert before first non-blank on line.
    let mut ed = editor_with("   world");
    keys(&mut ed, "$Ihello <Esc>");
    assert_eq!(text(&ed), "   hello world");

    // A: append at end of line.
    let mut ed = editor_with("hello");
    keys(&mut ed, "0A world<Esc>");
    assert_eq!(text(&ed), "hello world");

    // o: open line below.
    let mut ed = editor_with("first\nthird");
    keys(&mut ed, "osecond<Esc>");
    assert_eq!(text(&ed), "first\nsecond\nthird");

    // O: open line above.
    let mut ed = editor_with("second\nthird");
    keys(&mut ed, "Ofirst<Esc>");
    assert_eq!(text(&ed), "first\nsecond\nthird");

    // s: substitute char(s) under cursor.
    let mut ed = editor_with("hello");
    keys(&mut ed, "sH<Esc>");
    assert_eq!(text(&ed), "Hello");
    keys(&mut ed, "2sHI<Esc>");
    assert_eq!(text(&ed), "HIllo");

    // S: substitute whole line.
    let mut ed = editor_with("old line\nnext");
    keys(&mut ed, "Snew<Esc>");
    assert_eq!(text(&ed), "new\nnext");
}

#[test]
fn operator_pending_mode_and_command_line_cancel_history() {
    use vimrs::modal::{CommandLineKind, Operator};

    let mut ed = editor_with("alpha beta\ngamma delta");

    // Pressing `d` enters OperatorPending(Delete) with underline cursor and pending_keys.
    keys(&mut ed, "d");
    assert_eq!(ed.mode(), Mode::OperatorPending(Operator::Delete));
    assert_eq!(ed.status().cursor_shape, CursorShape::Underline);
    assert!(!ed.status().pending_keys.is_empty());

    // <Esc> cancels operator-pending cleanly without mutating text.
    keys(&mut ed, "<Esc>");
    assert_eq!(ed.mode(), Mode::Normal);
    assert!(ed.status().pending_keys.is_empty());
    assert_eq!(text(&ed), "alpha beta\ngamma delta");

    // Command-line editing (<BS>), cancel (<Esc>), and Up/Down history recall.
    keys(&mut ed, ":set wrapp<BS><CR>");
    assert!(ed.config().editor.wrap);

    keys(&mut ed, ":set nowra<Esc>");
    assert_eq!(ed.mode(), Mode::Normal);
    assert!(!ed.cmdline().active);
    assert!(ed.config().editor.wrap);

    keys(&mut ed, ":<Up>");
    assert_eq!(ed.mode(), Mode::CommandLine(CommandLineKind::Ex));
    assert_eq!(ed.cmdline().text, "set wrap");
    keys(&mut ed, "<Esc>");
    assert_eq!(ed.mode(), Mode::Normal);
}
