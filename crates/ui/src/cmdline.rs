//! Bottom command-line / incremental search bar and status message painter.

use vimrs::config::Theme;
use vimrs::core::grapheme::grapheme_to_byte_offset;
use vimrs::{CommandLineState, StatusInfo};

use crate::grid::{snap_rect_to_pixels, snap_to_pixel, to_color32};

/// Horizontal padding from the left edge of the command line in logical pixels.
const CMDLINE_PAD_X: f32 = 8.0;

/// Bar cursor thickness inside the command line in logical pixels.
const CMDLINE_CURSOR_WIDTH: f32 = 2.0;

/// Resolves a 0-based grapheme cursor index within `text` into a valid UTF-8 byte offset.
///
/// Uses an $O(1)$ fast path for pure ASCII strings and delegates Unicode text (e.g. Thai,
/// emoji) to [`vimrs::core::grapheme::grapheme_to_byte_offset`].
#[must_use]
pub fn cursor_byte_offset(text: &str, cursor_col: usize) -> usize {
    if cursor_col == 0 || text.is_empty() {
        return 0;
    }
    if text.is_ascii() {
        return cursor_col.min(text.len());
    }
    grapheme_to_byte_offset(text, cursor_col).min(text.len())
}

/// Paints the bottom command-line prompt (`:`, `/`, `?`) or latest status/error message inside `rect`.
pub fn paint_cmdline(
    painter: &egui::Painter,
    rect: egui::Rect,
    cmdline: &CommandLineState,
    status: &StatusInfo,
    theme: &Theme,
    font_size: f32,
) {
    let _ = paint_cmdline_and_cursor_rect(painter, rect, cmdline, status, theme, font_size);
}

/// Paints the bottom command line and returns the bar cursor's screen rectangle when
/// `cmdline.active` is `true` (used to anchor OS IME popups during `:`/`/`/`?` input).
#[must_use]
pub fn paint_cmdline_and_cursor_rect(
    painter: &egui::Painter,
    rect: egui::Rect,
    cmdline: &CommandLineState,
    status: &StatusInfo,
    theme: &Theme,
    font_size: f32,
) -> Option<egui::Rect> {
    let painter = painter.with_clip_rect(rect);
    let size = font_size.max(6.0);
    let font_id = egui::FontId::monospace(size);
    let ppp = painter.pixels_per_point().max(1.0);
    let center_y = rect.center().y;

    let bg = to_color32(theme.ui.cmdline_bg);
    let fg = to_color32(theme.ui.cmdline_fg);
    let error_fg = to_color32(theme.ui.error_fg);
    let cursor_bg = to_color32(theme.ui.cursor_bg);

    // 1. Background fill.
    painter.rect_filled(rect, egui::CornerRadius::ZERO, bg);

    let text_x = snap_to_pixel(rect.min.x + CMDLINE_PAD_X, ppp);

    if cmdline.active {
        // 2a. Active command/search prompt: `{prefix}{text}` + crisp 2px bar cursor.
        let prefix = if cmdline.prefix == '\0' {
            ':'
        } else {
            cmdline.prefix
        };
        let mut prompt = String::with_capacity(1 + cmdline.text.len());
        prompt.push(prefix);
        prompt.push_str(&cmdline.text);

        let full_galley = painter.layout_no_wrap(prompt, font_id.clone(), fg);
        let text_top_y = center_y - full_galley.size().y * 0.5;
        let glyph_height = full_galley.size().y.max(size);
        painter.galley(egui::Pos2::new(text_x, text_top_y), full_galley, fg);

        // Compute exact horizontal cursor position after `{prefix}{text[..cursor_byte]}`.
        let byte_idx = cursor_byte_offset(&cmdline.text, cmdline.cursor_col);
        let mut before_cursor = String::with_capacity(1 + byte_idx);
        before_cursor.push(prefix);
        if let Some(slice) = cmdline.text.get(..byte_idx) {
            before_cursor.push_str(slice);
        }
        let prefix_galley = painter.layout_no_wrap(before_cursor, font_id, fg);
        let cursor_x = snap_to_pixel(text_x + prefix_galley.size().x, ppp);
        let bar_w = CMDLINE_CURSOR_WIDTH.max(1.0 / ppp);

        let cursor_rect = snap_rect_to_pixels(
            egui::Rect::from_min_size(
                egui::Pos2::new(cursor_x, center_y - glyph_height * 0.5),
                egui::Vec2::new(bar_w, glyph_height),
            ),
            ppp,
        );
        painter.rect_filled(cursor_rect, egui::CornerRadius::ZERO, cursor_bg);
        return Some(cursor_rect);
    }

    // 2b. Inactive command line: display latest status or error message, if present.
    if let Some(message) = status.message.as_deref() {
        if !message.is_empty() {
            let color = if status.is_error_message {
                error_fg
            } else {
                fg
            };
            let msg_galley = painter.layout_no_wrap(message.to_owned(), font_id, color);
            painter.galley(
                egui::Pos2::new(text_x, center_y - msg_galley.size().y * 0.5),
                msg_galley,
                color,
            );
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use vimrs::modal::{CommandLineKind, CursorShape, Mode};

    fn status_with_message(msg: Option<&str>, is_error: bool) -> StatusInfo {
        StatusInfo {
            mode: Mode::Normal,
            cursor_shape: CursorShape::Block,
            file_name: String::from("test.rs"),
            is_dirty: false,
            line: 1,
            col: 1,
            total_lines: 10,
            filetype: "rust",
            pending_keys: String::new(),
            message: msg.map(str::to_owned),
            is_error_message: is_error,
        }
    }

    #[test]
    fn ascii_cursor_byte_offset_clamps_cleanly() {
        assert_eq!(cursor_byte_offset("", 0), 0);
        assert_eq!(cursor_byte_offset("", 5), 0);
        assert_eq!(cursor_byte_offset("wq", 0), 0);
        assert_eq!(cursor_byte_offset("wq", 1), 1);
        assert_eq!(cursor_byte_offset("wq", 2), 2);
        assert_eq!(cursor_byte_offset("wq", 99), 2);
    }

    #[test]
    fn paint_cmdline_active_returns_cursor_rect_and_inactive_returns_none() {
        let ctx = egui::Context::default();
        let theme = Theme::classic_dark();

        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            let painter = ctx.layer_painter(egui::LayerId::background());
            let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::new(800.0, 24.0));

            // Active Ex command prompt.
            let active_cmd = CommandLineState {
                active: true,
                prefix: ':',
                text: String::from("%s/foo/bar/g"),
                cursor_col: 6,
            };
            let mut active_status = status_with_message(None, false);
            active_status.mode = Mode::CommandLine(CommandLineKind::Ex);
            let cur = paint_cmdline_and_cursor_rect(
                &painter,
                rect,
                &active_cmd,
                &active_status,
                &theme,
                14.0,
            );
            let cur_rect = cur.expect("active cmdline should return cursor rect");
            assert!(cur_rect.width() >= 2.0);
            assert!(cur_rect.min.x > rect.min.x + CMDLINE_PAD_X);

            // Inactive with error message.
            let inactive_cmd = CommandLineState::default();
            let err_status = status_with_message(Some("E37: No write since last change"), true);
            let no_cur = paint_cmdline_and_cursor_rect(
                &painter,
                rect,
                &inactive_cmd,
                &err_status,
                &theme,
                14.0,
            );
            assert!(no_cur.is_none());

            // Inactive with info message via standard entry point.
            let info_status = status_with_message(Some("\"test.rs\" 10L written"), false);
            paint_cmdline(&painter, rect, &inactive_cmd, &info_status, &theme, 14.0);
        });
    }
}
