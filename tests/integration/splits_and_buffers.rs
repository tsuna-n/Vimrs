//! Window splits (`:sp`, `:vsp`), directional and cyclic navigation (`Ctrl-w h/j/k/l/w/q`),
//! independent cursors per split, and multi-buffer Ex commands (`:e`, `:bn`, `:bp`, `:ls`, `:{n}`).

use tempfile::TempDir;
use vimrs::core::Position;
use vimrs::WindowId;

use super::helpers::{cursor, cursor_of, editor_with, keys, text};

fn ex_path(path: &std::path::Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

#[test]
fn horizontal_split_navigation_independent_cursors_and_close() {
    let mut ed = editor_with("line0\nline1\nline2\nline3\nline4");
    assert_eq!(ed.windows().len(), 1);
    let initial_buf = ed.active_buffer().id();

    // :sp creates a horizontal (top/bottom) split sharing the same buffer.
    keys(&mut ed, ":sp<CR>");
    assert_eq!(ed.windows().len(), 2);
    assert!(ed.windows().iter().all(|w| w.buffer_id == initial_buf));

    let rects = ed.split_layout().layout_rects(0.0, 0.0, 100.0, 100.0);
    assert_eq!(rects.len(), 2);
    let (top_win, bottom_win): (WindowId, WindowId) = if rects[0].y < rects[1].y {
        (rects[0].window_id, rects[1].window_id)
    } else {
        (rects[1].window_id, rects[0].window_id)
    };
    assert_ne!(top_win, bottom_win);

    // Focus top window, place cursor at line 0.
    ed.focus_window(top_win);
    keys(&mut ed, "gg0");
    assert_eq!(cursor_of(&ed, top_win), Position::new(0, 0));

    // Ctrl-w j moves focus to bottom window; move its cursor independently to line 3.
    keys(&mut ed, "<C-w>j");
    assert_eq!(ed.active_window_id(), bottom_win);
    keys(&mut ed, "gg3jll");
    assert_eq!(cursor_of(&ed, bottom_win), Position::new(3, 2));
    assert_eq!(cursor_of(&ed, top_win), Position::new(0, 0));

    // Ctrl-w k moves back to top window, preserving both cursors.
    keys(&mut ed, "<C-w>k");
    assert_eq!(ed.active_window_id(), top_win);
    assert_eq!(cursor(&ed), Position::new(0, 0));
    assert_eq!(cursor_of(&ed, bottom_win), Position::new(3, 2));

    // Editing in top split updates the shared buffer visible in both windows.
    keys(&mut ed, "ciwTOP<Esc>");
    assert_eq!(text(&ed), "TOP\nline1\nline2\nline3\nline4");

    // Ctrl-w w cycles between splits.
    keys(&mut ed, "<C-w>w");
    assert_eq!(ed.active_window_id(), bottom_win);
    assert_eq!(text(&ed), "TOP\nline1\nline2\nline3\nline4");
    keys(&mut ed, "<C-w>w");
    assert_eq!(ed.active_window_id(), top_win);

    // Ctrl-w q closes only the active split without quitting the editor.
    keys(&mut ed, "<C-w>q");
    assert_eq!(ed.windows().len(), 1);
    assert_eq!(ed.active_window_id(), bottom_win);
    assert!(!ed.should_quit());
}

#[test]
fn vertical_split_navigation_and_independent_cursors() {
    let mut ed = editor_with("alpha\nbeta\ngamma\ndelta");
    keys(&mut ed, ":vsp<CR>");
    assert_eq!(ed.windows().len(), 2);

    let rects = ed.split_layout().layout_rects(0.0, 0.0, 100.0, 100.0);
    assert_eq!(rects.len(), 2);
    let (left_win, right_win) = if rects[0].x < rects[1].x {
        (rects[0].window_id, rects[1].window_id)
    } else {
        (rects[1].window_id, rects[0].window_id)
    };
    assert_ne!(left_win, right_win);

    ed.focus_window(left_win);
    keys(&mut ed, "gg0");
    assert_eq!(cursor_of(&ed, left_win), Position::new(0, 0));

    // Ctrl-w l moves right; move cursor to line 2 col 3.
    keys(&mut ed, "<C-w>l");
    assert_eq!(ed.active_window_id(), right_win);
    keys(&mut ed, "gg2j3l");
    assert_eq!(cursor_of(&ed, right_win), Position::new(2, 3));
    assert_eq!(cursor_of(&ed, left_win), Position::new(0, 0));

    // Ctrl-w h moves left.
    keys(&mut ed, "<C-w>h");
    assert_eq!(ed.active_window_id(), left_win);
    assert_eq!(cursor(&ed), Position::new(0, 0));

    // Closing active vertical split leaves the other split active.
    keys(&mut ed, "<C-w>q");
    assert_eq!(ed.windows().len(), 1);
    assert_eq!(ed.active_window_id(), right_win);
    assert!(!ed.should_quit());
}

#[test]
fn multi_buffer_e_bn_bp_ls_and_goto_line() {
    let dir = TempDir::new().expect("create tempdir");
    let file_a = dir.path().join("alpha.txt");
    let file_b = dir.path().join("beta.txt");
    let file_c = dir.path().join("gamma.txt");

    std::fs::write(&file_a, "a1\na2\na3\na4\na5\n").expect("write alpha");
    std::fs::write(&file_b, "b1\nb2\n").expect("write beta");
    std::fs::write(&file_c, "c1\nc2\nc3\n").expect("write gamma");

    let mut ed = editor_with("");
    keys(&mut ed, &format!(":e {}<CR>", ex_path(&file_a)));
    assert_eq!(text(&ed), "a1\na2\na3\na4\na5");
    assert_eq!(ed.active_buffer().path(), Some(file_a.as_path()));
    assert!(ed.active_buffer().trailing_newline());
    assert!(!ed.active_buffer().is_dirty());

    // :{n} jumps to 1-based line number and clamps past EOF.
    keys(&mut ed, ":3<CR>");
    assert_eq!(cursor(&ed).line, 2);
    assert_eq!(ed.status().line, 3);
    keys(&mut ed, ":1<CR>");
    assert_eq!(cursor(&ed).line, 0);
    keys(&mut ed, ":999<CR>");
    assert_eq!(cursor(&ed).line, 4);

    // Open two more buffers.
    keys(&mut ed, &format!(":e {}<CR>", ex_path(&file_b)));
    assert_eq!(text(&ed), "b1\nb2");
    keys(&mut ed, &format!(":e {}<CR>", ex_path(&file_c)));
    assert_eq!(text(&ed), "c1\nc2\nc3");
    assert!(ed.buffers().len() >= 3);

    // :bp and :bn cycle through open buffers.
    keys(&mut ed, ":bp<CR>");
    assert_eq!(text(&ed), "b1\nb2");
    keys(&mut ed, ":bp<CR>");
    assert_eq!(text(&ed), "a1\na2\na3\na4\na5");
    keys(&mut ed, ":bn<CR>");
    assert_eq!(text(&ed), "b1\nb2");
    keys(&mut ed, ":bn<CR>");
    assert_eq!(text(&ed), "c1\nc2\nc3");

    // :ls reports open buffers via an informational status message.
    keys(&mut ed, ":ls<CR>");
    let status = ed.status();
    assert!(!status.is_error_message);
    let msg = status.message.expect(":ls should populate status message");
    assert!(msg.contains("alpha.txt"), "expected alpha.txt in: {msg}");
    assert!(msg.contains("beta.txt"), "expected beta.txt in: {msg}");
    assert!(msg.contains("gamma.txt"), "expected gamma.txt in: {msg}");
}
