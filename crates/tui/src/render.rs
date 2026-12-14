//! Ratatui terminal renderer for the Vimrs TUI frontend.
//!
//! Renders split editor windows, line-number gutters, Tree-sitter/lexical syntax
//! highlighting, visual selections, search matches, matching brackets, statusline,
//! command/message prompt, terminal cursor, and floating scrollable overlays.

mod chrome;
mod layout;
mod overlay;
mod pane;
mod sanitize;
mod style;

#[cfg(test)]
mod tests;

use ratatui::Frame;
use vimrs::Editor;

use crate::Overlay;

/// Draws the entire Vimrs terminal IDE frame into `frame`.
///
/// Updates each visible window's viewport dimensions on `editor` before querying
/// highlights and search matches so terminal resizes stay synchronized with scrolling
/// and syntax highlighting.
pub(crate) fn draw(frame: &mut Frame<'_>, editor: &mut Editor, overlay: Option<&Overlay>) {
    let area = frame.area();
    if area.width == 0 || area.height == 0 {
        return;
    }

    let status = editor.status();
    let has_message = status.message.as_deref().is_some_and(|m| !m.is_empty());
    let screen = layout::ScreenLayout::compute(area, editor.cmdline().active, has_message);

    // 1. Compute split layout and synchronize window viewport sizes before highlighting.
    let (panes, dividers) = if let Some(ed_area) = screen.editor_area {
        let split = layout::compute_split_layout(ed_area, editor);
        for slot in &split.panes {
            let new_lines = usize::from(slot.text_rect.height.max(1));
            let new_cols = usize::from(slot.text_rect.width.max(1));
            let prev = editor
                .windows()
                .iter()
                .find(|w| w.id == slot.window_id)
                .map(|w| (w.viewport_lines, w.viewport_cols));
            editor.set_window_viewport(slot.window_id, new_lines, new_cols);
            if slot.is_active && prev != Some((new_lines, new_cols)) {
                keep_cursor_visible_on_resize(editor, slot.window_id, new_lines, new_cols);
            }
        }
        (split.panes, split.dividers)
    } else {
        (Vec::new(), Vec::new())
    };

    // 2. Render panes, dividers, bottom chrome, and optional floating overlay.
    let mut editor_cursor = None;
    let mut cmdline_cursor = None;
    let mut overlay_cursor = None;

    let buf = frame.buffer_mut();

    // Paint split dividers first so pane headers/content stay crisp.
    layout::draw_dividers(buf, &dividers, editor.theme());

    // Paint every split window pane.
    for slot in &panes {
        let cur = pane::draw_pane(buf, slot, editor);
        if slot.is_active {
            editor_cursor = cur;
        }
    }

    // Paint bottom statusline.
    if let Some(status_area) = screen.status_area {
        chrome::draw_statusline(buf, status_area, editor, &status);
    }

    // Paint bottom command-line / message bar.
    if let Some(cmdline_area) = screen.cmdline_area {
        cmdline_cursor = chrome::draw_cmdline(buf, cmdline_area, editor, &status);
    }

    // Paint floating modal overlay on top if active.
    if let Some(ov) = overlay {
        overlay_cursor = overlay::draw_overlay(buf, area, editor.theme(), ov);
    }

    // 3. Position the hardware terminal cursor according to active input focus.
    let final_cursor = if overlay.is_some() {
        overlay_cursor
    } else if editor.cmdline().active {
        cmdline_cursor
    } else {
        editor_cursor
    };

    if let Some(pos) = final_cursor {
        if pos.x < area.right() && pos.y < area.bottom() {
            frame.set_cursor_position(pos);
        }
    }
}

/// Adjusts scroll offsets of `window_id` after a viewport resize so the active cursor
/// remains visible inside the newly sized terminal pane.
fn keep_cursor_visible_on_resize(
    editor: &mut Editor,
    window_id: vimrs::WindowId,
    viewport_lines: usize,
    viewport_cols: usize,
) {
    let wrap = editor.config().editor.wrap;
    let tabstop = editor.config().editor.tabstop.max(1);
    let Some((cursor_pos, scroll_line, scroll_col, cursor_vcol)) = editor
        .windows()
        .iter()
        .find(|w| w.id == window_id)
        .and_then(|w| {
            let buf = editor.buffer(w.buffer_id)?;
            let vcol = buf.visual_col(w.cursor.pos, tabstop);
            Some((w.cursor.pos, w.scroll_line, w.scroll_col, vcol))
        })
    else {
        return;
    };

    if cursor_pos.line < scroll_line {
        editor.set_window_scroll_line(window_id, cursor_pos.line);
    } else if cursor_pos.line >= scroll_line.saturating_add(viewport_lines) {
        let next_scroll = cursor_pos
            .line
            .saturating_add(1)
            .saturating_sub(viewport_lines);
        editor.set_window_scroll_line(window_id, next_scroll);
    }

    if !wrap {
        if cursor_vcol < scroll_col {
            let delta = scroll_col.saturating_sub(cursor_vcol);
            if let Ok(d) = isize::try_from(delta) {
                editor.scroll_window_horizontal(window_id, -d);
            }
        } else if cursor_vcol >= scroll_col.saturating_add(viewport_cols) {
            let target_scroll = cursor_vcol.saturating_add(1).saturating_sub(viewport_cols);
            let delta = target_scroll.saturating_sub(scroll_col);
            if let Ok(d) = isize::try_from(delta) {
                editor.scroll_window_horizontal(window_id, d);
            }
        }
    }
}
