//! Unit tests for the Ratatui TUI renderer.

use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer as RBuffer;
use ratatui::style::Modifier;
use ratatui::Terminal;
use tempfile::TempDir;
use vimrs::config::Theme;
use vimrs::Editor;

use crate::render::chrome::format_scroll_percent;
use crate::render::layout::{decimal_digits, format_line_number, gutter_cols, ScreenLayout};
use crate::render::overlay::compute_scroll_offset;
use crate::render::sanitize::{is_unsafe_terminal_char, sanitize_inline};
use crate::render::style::to_color;
use crate::Overlay;

fn render_to_terminal(
    width: u16,
    height: u16,
    editor: &mut Editor,
    overlay: Option<&Overlay>,
) -> Terminal<TestBackend> {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    terminal
        .draw(|frame| super::draw(frame, editor, overlay))
        .expect("draw frame");
    terminal
}

fn buffer_row_text(buf: &RBuffer, y: u16) -> String {
    let mut out = String::new();
    for x in 0..buf.area.width {
        if let Some(cell) = buf.cell((x, y)) {
            out.push_str(cell.symbol());
        }
    }
    out
}

fn buffer_all_text(buf: &RBuffer) -> String {
    (0..buf.area.height)
        .map(|y| buffer_row_text(buf, y))
        .collect::<Vec<_>>()
        .join("\n")
}

fn assert_no_unsafe_control_chars(buf: &RBuffer) {
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            if let Some(cell) = buf.cell((x, y)) {
                for ch in cell.symbol().chars() {
                    assert!(
                        !is_unsafe_terminal_char(ch),
                        "unsafe control char {ch:?} found at ({x}, {y}) in symbol {:?}",
                        cell.symbol()
                    );
                }
            }
        }
    }
}

#[test]
fn renders_basic_editor_line_numbers_statusline_messages_and_cursor() {
    let mut editor = Editor::with_text("alpha\nbeta\ngamma");
    editor
        .handle_keys("jll")
        .expect("move cursor to line 2 col 3");
    editor.notify_info("Ready to code");

    let mut term = render_to_terminal(60, 8, &mut editor, None);
    let buf = term.backend().buffer();

    assert_no_unsafe_control_chars(buf);

    // Line numbers and buffer lines.
    assert!(buffer_row_text(buf, 0).contains("1 alpha"));
    assert!(buffer_row_text(buf, 1).contains("2 beta"));
    assert!(buffer_row_text(buf, 2).contains("3 gamma"));
    // Tilde below EOF.
    assert!(buffer_row_text(buf, 3).contains('~'));

    // Statusline at row height-2 (row 6).
    let status_row = buffer_row_text(buf, 6);
    assert!(status_row.contains("NORMAL"), "status row: {status_row:?}");
    assert!(
        status_row.contains("[No Name]"),
        "status row: {status_row:?}"
    );
    assert!(status_row.contains("2:3 / 3"), "status row: {status_row:?}");

    // Message line at row height-1 (row 7).
    let msg_row = buffer_row_text(buf, 7);
    assert!(msg_row.contains("Ready to code"), "msg row: {msg_row:?}");

    // Cursor sits on line 2 (y=1), col 3 ('t' in "beta", gutter width 5 + col 2 = x=7).
    let cursor = term.get_cursor_position().expect("cursor pos");
    assert_eq!(cursor.y, 1);
    assert_eq!(cursor.x, 7);
    assert_eq!(
        term.backend()
            .buffer()
            .cell((cursor.x, cursor.y))
            .map(|c| c.symbol()),
        Some("t")
    );
}

#[test]
fn renders_relative_and_hybrid_and_disabled_line_numbers() {
    let mut editor = Editor::with_text("one\ntwo\nthree\nfour");
    editor.handle_keys("jj").expect("move to line 3");

    // Hybrid (number + relativenumber).
    editor.toggle_relative_numbers();
    let term = render_to_terminal(40, 8, &mut editor, None);
    let buf = term.backend().buffer();
    assert!(buffer_row_text(buf, 0).contains("2 one"));
    assert!(buffer_row_text(buf, 1).contains("1 two"));
    assert!(buffer_row_text(buf, 2).contains("3 three"));
    assert!(buffer_row_text(buf, 3).contains("1 four"));

    // Relative only (number=false, relativenumber=true).
    editor.toggle_line_numbers();
    let term = render_to_terminal(40, 8, &mut editor, None);
    let buf = term.backend().buffer();
    assert!(buffer_row_text(buf, 2).contains("0 three"));

    // Both disabled: text starts at column 0.
    editor.toggle_relative_numbers();
    let term = render_to_terminal(40, 8, &mut editor, None);
    let buf = term.backend().buffer();
    assert!(buffer_row_text(buf, 0).starts_with("one"));
}

#[test]
fn renders_rust_syntax_highlighting_with_theme_colors() {
    let dir = TempDir::new().expect("temp dir");
    let path = dir.path().join("demo.rs");
    std::fs::write(&path, "// comment\npub fn main() { let x = \"hi\"; }\n").expect("write rs");

    let mut editor = Editor::new(Default::default());
    editor.open_file(&path).expect("open rs");

    let term = render_to_terminal(70, 10, &mut editor, None);
    let buf = term.backend().buffer();
    let theme = editor.theme();

    // Comment line (row 0) should use comment color and italic modifier.
    let comment_cell = buf.cell((5, 0)).expect("comment cell");
    assert_eq!(comment_cell.symbol(), "/");
    assert_eq!(comment_cell.fg, to_color(theme.syntax.comment));
    assert!(comment_cell.modifier.contains(Modifier::ITALIC));

    // Keyword `pub` on row 1 should use keyword color.
    let kw_cell = buf.cell((5, 1)).expect("keyword cell");
    assert_eq!(kw_cell.symbol(), "p");
    assert_eq!(kw_cell.fg, to_color(theme.syntax.keyword));
}

#[test]
fn renders_visual_selections_and_search_matches() {
    let mut editor = Editor::with_text("hello world\nsecond line\nthird world");
    let theme = editor.theme().clone();

    // Characterwise visual selection over "hel" on line 0.
    editor.handle_keys("vll").expect("visual select");
    let term = render_to_terminal(50, 8, &mut editor, None);
    let buf = term.backend().buffer();
    let sel_bg = to_color(theme.ui.selection_bg);
    assert_eq!(buf.cell((5, 0)).expect("h").bg, sel_bg);
    assert_eq!(buf.cell((6, 0)).expect("e").bg, sel_bg);
    assert_eq!(buf.cell((7, 0)).expect("l").bg, sel_bg);
    assert_ne!(buf.cell((9, 0)).expect("o").bg, sel_bg);

    // Linewise visual selection across lines 0 and 1.
    editor.handle_keys("<Esc>Vj").expect("linewise visual");
    let term = render_to_terminal(50, 8, &mut editor, None);
    let buf = term.backend().buffer();
    assert_eq!(buf.cell((5, 0)).expect("line0").bg, sel_bg);
    assert_eq!(buf.cell((5, 1)).expect("line1").bg, sel_bg);
    assert_ne!(buf.cell((5, 2)).expect("line2").bg, sel_bg);

    // Search match highlight for "world".
    editor.handle_keys("<Esc>/world<CR>").expect("search world");
    let term = render_to_terminal(50, 8, &mut editor, None);
    let buf = term.backend().buffer();
    let match_bg = to_color(theme.ui.search_match_bg);
    let match_fg = to_color(theme.ui.search_match_fg);
    // "world" starts at col 6 on line 0 -> x = gutter(5) + 6 = 11.
    let mcell = buf.cell((11, 0)).expect("match cell");
    assert_eq!(mcell.symbol(), "w");
    assert_eq!(mcell.bg, match_bg);
    assert_eq!(mcell.fg, match_fg);
}

#[test]
fn renders_vertical_horizontal_and_nested_splits_with_dividers() {
    let mut editor = Editor::with_text("pane content\nsecond row");
    editor.split_vertical();
    editor.split_horizontal();

    let term = render_to_terminal(80, 20, &mut editor, None);
    let buf = term.backend().buffer();
    let all = buffer_all_text(buf);

    assert_no_unsafe_control_chars(buf);
    assert!(all.contains('│'), "expected vertical divider in:\n{all}");
    assert!(all.contains('─'), "expected horizontal divider in:\n{all}");
    // Active pane header marker `▸ ` should appear once for the focused split.
    assert_eq!(
        all.matches("▸ ").count(),
        1,
        "expected exactly one active pane header marker in:\n{all}"
    );
    // Every window should have its viewport updated to reasonable non-zero dimensions.
    assert_eq!(editor.windows().len(), 3);
    for win in editor.windows() {
        assert!(win.viewport_lines >= 1);
        assert!(win.viewport_cols >= 1);
    }
}

#[test]
fn renders_cmdline_prompt_error_message_and_cmdline_cursor() {
    let mut editor = Editor::with_text("hello");
    editor.open_command_prompt();
    editor.handle_keys("w demo.rs").expect("type ex command");

    let mut term = render_to_terminal(50, 6, &mut editor, None);
    let buf = term.backend().buffer();
    let cmd_row = buffer_row_text(buf, 5);
    assert!(cmd_row.starts_with(":w demo.rs"), "cmd row: {cmd_row:?}");

    let cursor = term.get_cursor_position().expect("cmdline cursor");
    assert_eq!(cursor.y, 5);
    assert_eq!(cursor.x, 10); // ':' + "w demo.rs" (9 chars) = col 10.

    // Cancel cmdline and show an error message.
    editor.handle_keys("<Esc>").expect("cancel cmdline");
    editor.notify_error("E37: Unsaved changes");
    let term = render_to_terminal(50, 6, &mut editor, None);
    let buf = term.backend().buffer();
    let err_row = buffer_row_text(buf, 5);
    assert!(err_row.contains("E37: Unsaved changes"));
    let err_cell = buf.cell((0, 5)).expect("err cell");
    assert_eq!(err_cell.fg, to_color(editor.theme().ui.error_fg));
}

#[test]
fn renders_thai_and_wide_unicode_and_soft_wrap_cleanly() {
    let mut editor = Editor::with_text("สวัสดีครับ ก้ ผู้ น้ำ ที่ 中\nsecond");
    editor
        .handle_keys("ll")
        .expect("move cursor across Thai clusters");

    let mut term = render_to_terminal(40, 8, &mut editor, None);
    let buf = term.backend().buffer();
    assert_no_unsafe_control_chars(buf);

    let line0 = buffer_row_text(buf, 0);
    assert!(line0.contains("สวัสดีครับ"), "line0: {line0:?}");
    assert!(line0.contains("ก้"), "line0: {line0:?}");
    assert!(line0.contains("ผู้"), "line0: {line0:?}");
    assert!(line0.contains('中'), "line0: {line0:?}");

    let cursor = term.get_cursor_position().expect("thai cursor");
    assert_eq!(cursor.y, 0);
    assert!(cursor.x >= 5 && cursor.x < 40);

    // Enable soft wrap on a narrow terminal.
    editor.toggle_wrap();
    let term_wrap = render_to_terminal(14, 8, &mut editor, None);
    let buf_wrap = term_wrap.backend().buffer();
    assert_no_unsafe_control_chars(buf_wrap);
    // Wrapped line 0 should occupy multiple rows before line 2 ("second").
    let all_wrap = buffer_all_text(buf_wrap);
    assert!(all_wrap.contains("second"), "wrapped:\n{all_wrap}");
}

#[test]
fn sanitizes_control_and_escape_characters_across_buffer_status_and_overlay() {
    let mut editor = Editor::with_text("\x1b[31mred\x1b[0m\x07\x00\x7f\u{0085}\u{202E}abc");
    editor.notify_error("boom\x1b]0;pwn\x07\nline2\r\t");

    let overlay = Overlay {
        title: String::from("Find \x1b[32mfile\x07\n"),
        query: String::from("q\x1b[1m\x00"),
        rows: vec![
            String::from("src/\x1b[31mmain.rs\x1b[0m\x07"),
            String::from("line1\r\nline2\t\x7f\u{009B}end"),
        ],
        selected: 0,
    };

    let term = render_to_terminal(80, 20, &mut editor, Some(&overlay));
    let buf = term.backend().buffer();

    // Zero control/escape/bidi characters anywhere in the entire ratatui buffer.
    assert_no_unsafe_control_chars(buf);

    let all = buffer_all_text(buf);
    assert!(all.contains("^["), "expected caret-escaped ESC in:\n{all}");
    assert!(
        all.contains("main.rs"),
        "expected visible filename in:\n{all}"
    );
}

#[test]
fn renders_scrollable_overlay_picker_help_and_empty_state() {
    let mut editor = Editor::with_text("underlying editor text should be cleared");

    // 1. Scrollable picker with 40 items, selected near bottom.
    let rows: Vec<String> = (0..40).map(|i| format!("src/module_{i:02}.rs")).collect();
    let picker = Overlay {
        title: String::from("Find file"),
        query: String::from("mod"),
        rows,
        selected: 35,
    };

    let mut term = render_to_terminal(70, 20, &mut editor, Some(&picker));
    let buf = term.backend().buffer();
    let all = buffer_all_text(buf);
    assert_no_unsafe_control_chars(buf);
    assert!(all.contains("Find file (36/40)"), "overlay:\n{all}");
    assert!(all.contains(" > mod"), "query bar missing:\n{all}");
    assert!(
        all.contains("▸ src/module_35.rs"),
        "selected scrolled item missing:\n{all}"
    );
    assert!(all.contains('█'), "scrollbar thumb missing:\n{all}");

    // Query cursor should be placed right after " > mod" inside the modal.
    let cursor = term.get_cursor_position().expect("picker cursor");
    assert!(cursor.y > 0 && cursor.y < 18);

    // 2. Out-of-bounds selected clamps gracefully and empty rows renders clean fallback.
    let empty_ov = Overlay {
        title: String::from("Search project"),
        query: String::from("zzz"),
        rows: Vec::new(),
        selected: 99,
    };
    let term_empty = render_to_terminal(70, 20, &mut editor, Some(&empty_ov));
    let all_empty = buffer_all_text(term_empty.backend().buffer());
    assert!(all_empty.contains("No items"), "empty state:\n{all_empty}");

    // 3. Help overlay without query hides query prompt and shows help lines cleanly.
    let help = Overlay {
        title: String::from("Vimrs  /  Esc to close"),
        query: String::new(),
        rows: vec![
            String::from("Ctrl-P  Find file"),
            String::from("Ctrl-G  Search project"),
        ],
        selected: 0,
    };
    let term_help = render_to_terminal(70, 16, &mut editor, Some(&help));
    let all_help = buffer_all_text(term_help.backend().buffer());
    assert!(all_help.contains("Ctrl-P  Find file"));
    assert!(!all_help.contains("type to filter"));
}

#[test]
fn handles_extreme_terminal_resizes_and_light_theme_without_panicking() {
    let mut editor = Editor::with_text("hello world\nสวัสดี\nline 3");
    editor.set_theme(Theme::macos_light());
    editor.split_vertical();
    editor.split_horizontal();
    editor.notify_info("Resizing test");

    let overlay = Overlay {
        title: String::from("Find file"),
        query: String::from("very_long_search_query_for_tiny_screens"),
        rows: vec![
            String::from("a.rs"),
            String::from("b.rs"),
            String::from("c.rs"),
        ],
        selected: 2,
    };

    for &(w, h) in &[
        (0, 0),
        (1, 1),
        (2, 1),
        (1, 2),
        (2, 2),
        (3, 3),
        (5, 3),
        (8, 4),
        (15, 6),
        (40, 12),
        (120, 40),
    ] {
        let t1 = render_to_terminal(w, h, &mut editor, None);
        assert_no_unsafe_control_chars(t1.backend().buffer());

        let t2 = render_to_terminal(w, h, &mut editor, Some(&overlay));
        assert_no_unsafe_control_chars(t2.backend().buffer());
    }
}

#[test]
fn helper_invariants_scroll_offset_line_numbers_and_sanitize() {
    assert_eq!(decimal_digits(0), 1);
    assert_eq!(decimal_digits(9), 1);
    assert_eq!(decimal_digits(10), 2);
    assert_eq!(decimal_digits(1000), 4);

    assert_eq!(gutter_cols(50, false, false), 0);
    assert_eq!(gutter_cols(50, true, false), 5);
    assert_eq!(gutter_cols(1200, true, false), 6);

    assert_eq!(format_line_number(0, 2, false, false), None);
    assert_eq!(format_line_number(0, 2, true, false), Some((1, false)));
    assert_eq!(format_line_number(2, 2, true, true), Some((3, true)));
    assert_eq!(format_line_number(0, 2, true, true), Some((2, false)));
    assert_eq!(format_line_number(2, 2, false, true), Some((0, true)));

    assert_eq!(format_scroll_percent(1, 1), "All");
    assert_eq!(format_scroll_percent(1, 100), "Top");
    assert_eq!(format_scroll_percent(50, 100), "50%");
    assert_eq!(format_scroll_percent(100, 100), "Bot");

    assert_eq!(compute_scroll_offset(0, 0, 5), 0);
    assert_eq!(compute_scroll_offset(0, 10, 5), 0);
    assert_eq!(compute_scroll_offset(5, 10, 5), 3);
    assert_eq!(compute_scroll_offset(9, 10, 5), 5);
    assert_eq!(compute_scroll_offset(99, 10, 5), 5);

    assert_eq!(sanitize_inline("plain text"), "plain text");
    assert_eq!(sanitize_inline("a\tb\nc\rd"), "a b c d");
    assert_eq!(sanitize_inline("\x1b[31mhi"), "^[[31mhi");
    assert_eq!(sanitize_inline("x\x7fy"), "x^?y");

    let s = ScreenLayout::compute(ratatui::layout::Rect::new(0, 0, 80, 24), false, false);
    assert_eq!(s.editor_area.map(|r| r.height), Some(22));
    assert_eq!(s.status_area.map(|r| r.y), Some(22));
    assert_eq!(s.cmdline_area.map(|r| r.y), Some(23));
}

#[test]
fn renders_block_selection_matching_brackets_tabs_and_horizontal_scroll() {
    let mut editor = Editor::with_text("\t(foo)\n\tbar baz\n0123456789abcdefghij");
    let theme = editor.theme().clone();
    let sel_bg = to_color(theme.ui.selection_bg);

    // Move onto `(` at col 1 on line 0: both `(` and `)` should be highlighted as matching brackets.
    editor.handle_keys("l").expect("move to opening paren");
    let term = render_to_terminal(50, 8, &mut editor, None);
    let buf = term.backend().buffer();
    // Tab at col 0 expands to 4 spaces (x = gutter 5..9), `(` is at x=9, `)` is at x=13.
    let open_cell = buf.cell((9, 0)).expect("open paren");
    let close_cell = buf.cell((13, 0)).expect("close paren");
    assert_eq!(open_cell.symbol(), "(");
    assert_eq!(close_cell.symbol(), ")");
    assert!(open_cell.modifier.contains(Modifier::UNDERLINED));
    assert!(close_cell.modifier.contains(Modifier::UNDERLINED));

    // Visual Block selection (`<C-v>jl`) spanning col 1..2 on lines 0 and 1.
    editor.handle_keys("<C-v>jl").expect("block visual");
    let term_blk = render_to_terminal(50, 8, &mut editor, None);
    let buf_blk = term_blk.backend().buffer();
    assert_eq!(buf_blk.cell((9, 0)).expect("blk 0").bg, sel_bg);
    assert_eq!(buf_blk.cell((9, 1)).expect("blk 1").bg, sel_bg);

    // Horizontal scroll on line 2 when terminal is narrow.
    editor
        .handle_keys("<Esc>G$")
        .expect("move to end of long line");
    let mut term_narrow = render_to_terminal(15, 6, &mut editor, None);
    let cursor = term_narrow.get_cursor_position().expect("scrolled cursor");
    assert_eq!(cursor.y, 2);
    assert!(cursor.x < 15);
    assert_no_unsafe_control_chars(term_narrow.backend().buffer());
}

#[test]
fn renders_long_cmdline_scroll_insert_eol_cursor_and_thai_cursor_stepping() {
    // 1. Insert mode EOL cursor on an empty and non-empty Thai line.
    let mut editor = Editor::with_text("ก้ผู้น้ำa");
    editor.handle_keys("A").expect("append at EOL");
    let mut term = render_to_terminal(40, 6, &mut editor, None);
    let status = buffer_row_text(term.backend().buffer(), 4);
    assert!(status.contains("INSERT"), "status: {status:?}");
    let cur = term.get_cursor_position().expect("insert EOL cursor");
    assert_eq!(cur.y, 0);
    // Gutter (5) + Thai clusters + 'a' -> cursor strictly past 'a'.
    assert!(
        cur.x >= 10 && cur.x < 40,
        "unexpected insert EOL x={}",
        cur.x
    );
    assert_no_unsafe_control_chars(term.backend().buffer());

    // 2. Long command-line prompt scrolls horizontally keeping cursor inside viewport.
    editor.handle_keys("<Esc>").expect("back to normal");
    editor.open_command_prompt();
    editor
        .handle_keys("very_long_command_argument_that_exceeds_narrow_width")
        .expect("type long cmd");
    let mut term_cmd = render_to_terminal(20, 6, &mut editor, None);
    let cmd_cur = term_cmd
        .get_cursor_position()
        .expect("scrolled cmdline cursor");
    assert_eq!(cmd_cur.y, 5);
    assert!(cmd_cur.x < 20);
    assert_no_unsafe_control_chars(term_cmd.backend().buffer());
}

#[test]
fn renders_completion_buffers_and_confirm_overlays() {
    let mut editor = Editor::with_text("fn main() {}");

    for (title, rows, selected) in [
        (
            "Complete",
            vec![
                String::from("println!   macro"),
                String::from("print!   macro"),
            ],
            1,
        ),
        (
            "Open buffers",
            vec![String::from("+ src/main.rs"), String::from("  [New]")],
            0,
        ),
        (
            "Run command?  Enter / Esc",
            vec![String::from("cargo test")],
            0,
        ),
    ] {
        let ov = Overlay {
            title: String::from(title),
            query: String::new(),
            rows: rows.clone(),
            selected,
        };
        let term = render_to_terminal(60, 16, &mut editor, Some(&ov));
        let buf = term.backend().buffer();
        assert_no_unsafe_control_chars(buf);
        let all = buffer_all_text(buf);
        assert!(all.contains(title), "missing title {title:?} in:\n{all}");
        assert!(
            all.contains(&format!("▸ {}", rows[selected])),
            "missing selected row in:\n{all}"
        );
    }
}

#[test]
fn ui_ux_wcag_contrast_scrim_help_hint_and_error_prefix_across_themes() {
    use ratatui::style::Color as RColor;
    use vimrs::config::Color;

    use crate::render::style::{
        active_pane_header_rgb, overlay_input_rgb, overlay_surface_rgb, readable_accent,
        readable_fg, readable_muted, wcag_contrast_ratio,
    };

    let to_rgb = |c: RColor| match c {
        RColor::Rgb(r, g, b) => Color::rgb(r, g, b),
        other => panic!("expected RGB color, got {other:?}"),
    };

    for theme in [
        Theme::macos_dark(),
        Theme::macos_light(),
        Theme::classic_dark(),
    ] {
        let is_light = theme.is_light();
        let surfaces = [
            theme.ui.statusline_bg,
            overlay_surface_rgb(&theme),
            overlay_input_rgb(&theme),
            active_pane_header_rgb(&theme),
        ];
        for bg in surfaces {
            let muted_rgb = to_rgb(readable_muted(theme.ui.gutter_fg, bg, is_light));
            let accent_rgb = to_rgb(readable_accent(theme.ui.split_border_active, bg, is_light));
            let fg_rgb = to_rgb(readable_fg(theme.ui.foreground, bg));
            assert!(
                wcag_contrast_ratio(muted_rgb, bg) >= 4.5,
                "muted contrast < 4.5 on {} ({:?} on {:?})",
                theme.name,
                muted_rgb,
                bg
            );
            assert!(
                wcag_contrast_ratio(accent_rgb, bg) >= 4.5,
                "accent contrast < 4.5 on {} ({:?} on {:?})",
                theme.name,
                accent_rgb,
                bg
            );
            assert!(
                wcag_contrast_ratio(fg_rgb, bg) >= 4.5,
                "fg contrast < 4.5 on {} ({:?} on {:?})",
                theme.name,
                fg_rgb,
                bg
            );
        }
    }

    // Wide terminal statusline includes `F1 Help` discoverability cue and error bar has `! ` prefix.
    let mut editor = Editor::with_text("fn main() {}\nlet x = 1;");
    editor.notify_error("File is read-only");
    let term_wide = render_to_terminal(110, 10, &mut editor, None);
    let buf_wide = term_wide.backend().buffer();
    let status_wide = buffer_row_text(buf_wide, 8);
    assert!(
        status_wide.contains("F1 Help"),
        "wide status: {status_wide:?}"
    );
    let err_row = buffer_row_text(buf_wide, 9);
    assert!(
        err_row.starts_with("! File is read-only"),
        "err row: {err_row:?}"
    );

    // Overlay renders scrim dimming outside modal, active rail `▎▸ `, context footer, and recovery text.
    let before_bg = buf_wide.cell((0, 0)).expect("corner cell").bg;
    let empty_search = Overlay {
        title: String::from("Search project"),
        query: String::from("missing_symbol"),
        rows: Vec::new(),
        selected: 0,
    };
    let term_ov = render_to_terminal(90, 20, &mut editor, Some(&empty_search));
    let buf_ov = term_ov.backend().buffer();
    assert_ne!(
        buf_ov.cell((0, 0)).expect("scrim corner").bg,
        before_bg,
        "expected backdrop cell outside modal to be dimmed by scrim"
    );
    let ov_text = buffer_all_text(buf_ov);
    assert!(ov_text.contains("No items"), "empty overlay:\n{ov_text}");
    assert!(
        ov_text.contains("Try a different filter"),
        "expected empty-state recovery hint:\n{ov_text}"
    );

    let confirm_ov = Overlay {
        title: String::from("Run command?  Enter / Esc"),
        query: String::new(),
        rows: vec![String::from("cargo test")],
        selected: 0,
    };
    let term_conf = render_to_terminal(80, 16, &mut editor, Some(&confirm_ov));
    let conf_text = buffer_all_text(term_conf.backend().buffer());
    assert!(
        conf_text.contains("Enter Confirm · Esc Cancel"),
        "expected confirm footer:\n{conf_text}"
    );
    assert!(
        conf_text.contains("▎▸ cargo test"),
        "expected left rail + selection marker:\n{conf_text}"
    );
}
