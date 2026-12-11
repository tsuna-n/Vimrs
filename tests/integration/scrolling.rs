//! Viewport scrolling (`Ctrl-d`, `Ctrl-u`, `Ctrl-f`, `Ctrl-b`, `zz`, `zt`, `zb`)
//! and viewport-relative screen motions (`H`, `M`, `L`).

use vimrs::modal::KeyEvent;

use super::helpers::{cursor, editor_with, key, keys};

fn numbered_lines(count: usize) -> String {
    (0..count)
        .map(|i| format!("line {i:03}"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn half_page_and_full_page_scrolling_ctrl_d_u_f_b() {
    let mut ed = editor_with(&numbered_lines(200));
    let win = ed.active_window_id();
    ed.set_window_viewport(win, 20, 80);

    assert_eq!(cursor(&ed).line, 0);
    assert_eq!(ed.active_window().scroll_line, 0);

    // Ctrl-d scrolls down half a page (~10 lines).
    key(&mut ed, KeyEvent::ctrl('d'));
    let after_ctrl_d = cursor(&ed).line;
    assert!(
        (8..=12).contains(&after_ctrl_d),
        "expected Ctrl-d around line 10, got {after_ctrl_d}"
    );
    assert!(ed.active_window().scroll_line > 0);

    // Ctrl-u scrolls back up half a page to top.
    key(&mut ed, KeyEvent::ctrl('u'));
    assert_eq!(cursor(&ed).line, 0);
    assert_eq!(ed.active_window().scroll_line, 0);

    // Ctrl-f scrolls down a full page (~18..=20 lines).
    keys(&mut ed, "<C-f>");
    let after_ctrl_f = cursor(&ed).line;
    assert!(
        (17..=22).contains(&after_ctrl_f),
        "expected Ctrl-f around line 18..20, got {after_ctrl_f}"
    );
    let scroll_after_f = ed.active_window().scroll_line;
    assert!(scroll_after_f >= 15);

    // Ctrl-b scrolls back up a full page.
    keys(&mut ed, "<C-b>");
    assert!(
        cursor(&ed).line <= 5,
        "expected Ctrl-b near top, got {}",
        cursor(&ed).line
    );
    assert!(ed.active_window().scroll_line < scroll_after_f);
}

#[test]
fn cursor_repositioning_zt_zz_zb_and_screen_motions_h_m_l() {
    let mut ed = editor_with(&numbered_lines(200));
    let win = ed.active_window_id();
    ed.set_window_viewport(win, 20, 80);

    // Jump to 1-based line 100 (0-based index 99).
    keys(&mut ed, ":100<CR>");
    assert_eq!(cursor(&ed).line, 99);

    // zt puts cursor near the top of the viewport.
    keys(&mut ed, "zt");
    let scroll_zt = ed.active_window().scroll_line;
    assert_eq!(cursor(&ed).line, 99);
    assert!(
        (95..=99).contains(&scroll_zt),
        "expected zt scroll_line near 99, got {scroll_zt}"
    );

    // zz centers cursor near the middle of the 20-line viewport (~89).
    keys(&mut ed, "zz");
    let scroll_zz = ed.active_window().scroll_line;
    assert_eq!(cursor(&ed).line, 99);
    assert!(
        (86..=93).contains(&scroll_zz),
        "expected zz scroll_line near 89, got {scroll_zz}"
    );

    // zb puts cursor near the bottom of the 20-line viewport (~80).
    keys(&mut ed, "zb");
    let scroll_zb = ed.active_window().scroll_line;
    assert_eq!(cursor(&ed).line, 99);
    assert!(
        (78..=85).contains(&scroll_zb),
        "expected zb scroll_line near 80, got {scroll_zb}"
    );

    assert!(scroll_zt > scroll_zz && scroll_zz > scroll_zb);

    // H / M / L navigate to top / middle / bottom of current viewport.
    keys(&mut ed, "zz");
    let top = ed.active_window().scroll_line;
    keys(&mut ed, "H");
    let line_h = cursor(&ed).line;
    keys(&mut ed, "M");
    let line_m = cursor(&ed).line;
    keys(&mut ed, "L");
    let line_l = cursor(&ed).line;

    assert!(line_h >= top && line_h < line_m && line_m < line_l);
    assert!(line_l < top + 20);
}
