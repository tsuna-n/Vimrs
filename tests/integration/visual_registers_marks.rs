//! Visual modes (`v`, `V`, `Ctrl-v`) with all operators (`d`, `c`, `y`, `>`, `<`, `gU`, `gu`, `~`),
//! registers (`""`, `"a`..`"z`, `"A` append, `"0` yank, `"_` black-hole, `"+` with `MemoryClipboard`),
//! and local marks (`ma`, `'a`, `` `a ``).

use vimrs::core::{Position, SelectionKind};
use vimrs::modal::{Mode, VisualKind};
use vimrs::Editor;

use super::helpers::{cursor, editor_with, keys, text, SharedClipboard};

#[test]
fn visual_char_mode_all_operators() {
    // Delete (d) and selection inspection.
    let mut ed = editor_with("hello world");
    keys(&mut ed, "vllll");
    assert_eq!(ed.mode(), Mode::Visual(VisualKind::Char));
    let sel = ed.visual_selection().expect("visual selection active");
    assert_eq!(sel.kind, SelectionKind::Char);
    keys(&mut ed, "d");
    assert_eq!(ed.mode(), Mode::Normal);
    assert!(ed.visual_selection().is_none());
    assert_eq!(text(&ed), " world");

    // Change (c).
    let mut ed = editor_with("hello world");
    keys(&mut ed, "vllllc");
    assert_eq!(ed.mode(), Mode::Insert);
    keys(&mut ed, "HI<Esc>");
    assert_eq!(text(&ed), "HI world");

    // Yank (y) + put (p).
    let mut ed = editor_with("hello world");
    keys(&mut ed, "vlllly$p");
    assert_eq!(text(&ed), "hello worldhello");

    // Uppercase (gU), lowercase (gu), toggle case (~).
    let mut ed = editor_with("hello world");
    keys(&mut ed, "vllllgU");
    assert_eq!(text(&ed), "HELLO world");

    let mut ed = editor_with("HELLO WORLD");
    keys(&mut ed, "vllllgu");
    assert_eq!(text(&ed), "hello WORLD");

    let mut ed = editor_with("HeLLo world");
    keys(&mut ed, "vllll~");
    assert_eq!(text(&ed), "hEllO world");

    // Indent (>) and dedent (<) across selected lines.
    let mut ed = editor_with("foo\nbar\nbaz");
    keys(&mut ed, "vj>");
    assert_eq!(text(&ed), "    foo\n    bar\nbaz");
    keys(&mut ed, "vj<");
    assert_eq!(text(&ed), "foo\nbar\nbaz");
}

#[test]
fn visual_line_mode_all_operators() {
    // Delete (d).
    let mut ed = editor_with("l1\nl2\nl3\nl4");
    keys(&mut ed, "jVj");
    assert_eq!(ed.mode(), Mode::Visual(VisualKind::Line));
    keys(&mut ed, "d");
    assert_eq!(text(&ed), "l1\nl4");

    // Change (c).
    let mut ed = editor_with("l1\nl2\nl3");
    keys(&mut ed, "VjcREPLACED<Esc>");
    assert_eq!(text(&ed), "REPLACED\nl3");

    // Yank (y) + linewise put (p).
    let mut ed = editor_with("l1\nl2\nl3");
    keys(&mut ed, "Vyp");
    assert_eq!(text(&ed), "l1\nl1\nl2\nl3");

    // Indent (>) and dedent (<).
    let mut ed = editor_with("a\nb\nc");
    keys(&mut ed, "Vj>");
    assert_eq!(text(&ed), "    a\n    b\nc");
    keys(&mut ed, "Vj<");
    assert_eq!(text(&ed), "a\nb\nc");

    // Uppercase (gU), lowercase (gu), toggle case (~).
    let mut ed = editor_with("abc\ndef\nghi");
    keys(&mut ed, "VjgU");
    assert_eq!(text(&ed), "ABC\nDEF\nghi");

    let mut ed = editor_with("ABC\nDEF\nghi");
    keys(&mut ed, "Vjgu");
    assert_eq!(text(&ed), "abc\ndef\nghi");

    let mut ed = editor_with("aBc\nDeF\nghi");
    keys(&mut ed, "Vj~");
    assert_eq!(text(&ed), "AbC\ndEf\nghi");
}

#[test]
fn visual_block_mode_all_operators() {
    // Delete (d) rectangular column slice.
    let mut ed = editor_with("abcd\nefgh\nijkl");
    keys(&mut ed, "l<C-v>jl");
    assert_eq!(ed.mode(), Mode::Visual(VisualKind::Block));
    let sel = ed.visual_selection().expect("block selection active");
    assert_eq!(sel.kind, SelectionKind::Block);
    keys(&mut ed, "d");
    assert_eq!(text(&ed), "ad\neh\nijkl");

    // Change (c) column block across lines.
    let mut ed = editor_with("abcd\nefgh\nijkl");
    keys(&mut ed, "<C-v>jcX<Esc>");
    assert_eq!(ed.mode(), Mode::Normal);
    assert_eq!(text(&ed), "Xbcd\nXfgh\nijkl");

    // Yank (y) + blockwise put (p).
    let mut ed = editor_with("123\n456");
    keys(&mut ed, "<C-v>jy$p");
    assert_eq!(text(&ed), "1231\n4564");

    // Indent (>) and dedent (<).
    let mut ed = editor_with("abcd\nefgh\nijkl");
    keys(&mut ed, "<C-v>j>");
    assert_eq!(text(&ed), "    abcd\n    efgh\nijkl");
    keys(&mut ed, "<C-v>j<");
    assert_eq!(text(&ed), "abcd\nefgh\nijkl");

    // Uppercase (gU), lowercase (gu), toggle case (~).
    let mut ed = editor_with("abcd\nefgh\nijkl");
    keys(&mut ed, "l<C-v>jlgU");
    assert_eq!(text(&ed), "aBCd\neFGh\nijkl");

    let mut ed = editor_with("ABCD\nEFGH\nIJKL");
    keys(&mut ed, "l<C-v>jlgu");
    assert_eq!(text(&ed), "AbcD\nEfgH\nIJKL");

    let mut ed = editor_with("aBcD\neFgH\nijkl");
    keys(&mut ed, "l<C-v>jl~");
    assert_eq!(text(&ed), "abCD\nefGH\nijkl");
}

#[test]
fn registers_unnamed_named_append_yank_blackhole_and_memory_clipboard() {
    // Unnamed "" and named "a, "b registers.
    let mut ed = editor_with("alpha beta gamma");
    keys(&mut ed, "\"ayiw");
    keys(&mut ed, "w\"byiw");
    keys(&mut ed, "wdiw"); // Deletes "gamma" into "" without touching "a or "b.
    assert_eq!(text(&ed), "alpha beta ");

    keys(&mut ed, "$\"ap");
    assert_eq!(text(&ed), "alpha beta alpha");
    keys(&mut ed, "$\"bp");
    assert_eq!(text(&ed), "alpha beta alphabeta");
    keys(&mut ed, "$\"\"p");
    assert_eq!(text(&ed), "alpha beta alphabetagamma");

    // Uppercase append register "A appends onto "a.
    let mut ed = editor_with("one two three");
    keys(&mut ed, "\"ayiw");
    keys(&mut ed, "w\"Ayiw");
    keys(&mut ed, "w\"Ayiw");
    keys(&mut ed, "o<Esc>\"ap");
    assert_eq!(text(&ed), "one two three\nonetwothree");

    // Yank register "0 survives subsequent deletes into "".
    let mut ed = editor_with("first second third");
    keys(&mut ed, "yiw");
    keys(&mut ed, "wdiw");
    assert_eq!(text(&ed), "first  third");
    keys(&mut ed, "$p"); // Unnamed "" has "second".
    assert_eq!(text(&ed), "first  thirdsecond");
    keys(&mut ed, "$\"0p"); // "0 still has "first".
    assert_eq!(text(&ed), "first  thirdsecondfirst");

    // Black-hole register "_ discards deleted text without clobbering "".
    let mut ed = editor_with("keep drop");
    keys(&mut ed, "yiww\"_diw$p");
    assert_eq!(text(&ed), "keep keep");

    // System clipboard register "+ wired to MemoryClipboard via SharedClipboard.
    let shared = SharedClipboard::new();
    let mut ed = Editor::with_text("hello world").with_clipboard(Box::new(shared.clone()));
    keys(&mut ed, "\"+yiw");
    assert_eq!(shared.read(), "hello");

    // Simulate external copy into MemoryClipboard, then paste with "+p.
    shared.write("RUST");
    keys(&mut ed, "$a <Esc>\"+p");
    assert_eq!(text(&ed), "hello world RUST");
}

#[test]
fn marks_set_exact_jump_linewise_jump_and_adjustment_on_edit() {
    let mut ed = editor_with("line zero\n    indented target\nline two\nline three");

    // Move to line 1, col 13 ('t' of "target"; first 't' is at col 9 in "indented") and set mark 'a'.
    keys(&mut ed, "j2ftma");
    assert_eq!(cursor(&ed), Position::new(1, 13));

    // Move away to last line.
    keys(&mut ed, "G0");
    assert_eq!(cursor(&ed), Position::new(3, 0));

    // Exact jump `a lands on exact (1, 13).
    keys(&mut ed, "`a");
    assert_eq!(cursor(&ed), Position::new(1, 13));

    // Move away again, then linewise jump 'a lands on line 1 first non-blank (col 4).
    keys(&mut ed, "G0");
    keys(&mut ed, "'a");
    assert_eq!(cursor(&ed), Position::new(1, 4));

    // Set mark 'b' on line 2 col 5 ('t' of "two"), then insert a new line above line 0.
    keys(&mut ed, "j0ftmb");
    assert_eq!(cursor(&ed), Position::new(2, 5));
    keys(&mut ed, "ggOinserted<Esc>");

    // Mark 'b' shifts down by 1 line to (3, 5).
    keys(&mut ed, "`b");
    assert_eq!(cursor(&ed), Position::new(3, 5));
}

#[test]
fn visual_swap_ends_and_escape_cancel() {
    let mut ed = editor_with("abcdef");
    keys(&mut ed, "lvll");
    let before = ed.visual_selection().expect("selection before swap");
    assert_eq!(before.anchor, Position::new(0, 1));
    assert_eq!(before.head, Position::new(0, 3));

    // `o` swaps visual anchor and head.
    keys(&mut ed, "o");
    let after = ed.visual_selection().expect("selection after swap");
    assert_eq!(after.anchor, Position::new(0, 3));
    assert_eq!(after.head, Position::new(0, 1));

    // <Esc> exits Visual mode cleanly without editing the buffer.
    keys(&mut ed, "<Esc>");
    assert_eq!(ed.mode(), Mode::Normal);
    assert!(ed.visual_selection().is_none());
    assert_eq!(text(&ed), "abcdef");
}
