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

/// Paints a macOS Spotlight-style floating command / search pill near the top of `canvas_rect`
/// when `cmdline.active` is `true`, and returns the bar cursor's screen rectangle for OS IME
/// anchoring. When `cmdline.active` is `false`, paints a subtle floating status/error toast at the
/// bottom-center if `status.message` is present.
#[must_use]
pub fn paint_spotlight_cmdline(
    painter: &egui::Painter,
    canvas_rect: egui::Rect,
    cmdline: &CommandLineState,
    status: &StatusInfo,
    theme: &Theme,
    font_size: f32,
) -> Option<egui::Rect> {
    let ppp = painter.pixels_per_point().max(1.0);
    let is_light = theme.is_light();
    let size = font_size.clamp(12.0, 18.0);
    let mono_font = egui::FontId::monospace(size);
    let ui_font = egui::FontId::proportional((size - 1.5).max(11.0));

    let border = to_color32(theme.ui.split_border);
    let fg = to_color32(theme.ui.foreground);
    let muted = to_color32(theme.ui.gutter_fg);
    let error_fg = to_color32(theme.ui.error_fg);
    let accent = to_color32(theme.ui.split_border_active);
    let surface_bg = if is_light {
        egui::Color32::from_rgb(0xFC, 0xFC, 0xFE)
    } else {
        egui::Color32::from_rgb(0x2A, 0x2B, 0x33)
    };

    if cmdline.active {
        let bar_w = 540.0_f32.min((canvas_rect.width() - 32.0).max(220.0));
        let bar_h = (size * 2.25).max(36.0);
        let bar_rect = snap_rect_to_pixels(
            egui::Rect::from_center_size(
                egui::Pos2::new(
                    canvas_rect.center().x,
                    canvas_rect.min.y + 18.0 + bar_h * 0.5,
                ),
                egui::Vec2::new(bar_w, bar_h),
            ),
            ppp,
        );

        // Subtle macOS floating drop shadow.
        for (expand, alpha) in [(8.0, 12_u8), (4.0, 20_u8), (1.5, 26_u8)] {
            painter.rect_filled(
                bar_rect
                    .expand(expand)
                    .translate(egui::Vec2::new(0.0, expand * 0.4)),
                egui::CornerRadius::same(12),
                egui::Color32::from_rgba_unmultiplied(0, 0, 0, alpha),
            );
        }

        painter.rect_filled(bar_rect, egui::CornerRadius::same(10), surface_bg);
        painter.rect_stroke(
            bar_rect,
            egui::CornerRadius::same(10),
            egui::Stroke::new(1.0 / ppp, accent.linear_multiply(0.8)),
            egui::StrokeKind::Inside,
        );

        let bar_painter = painter.with_clip_rect(bar_rect);
        let center_y = bar_rect.center().y;
        let prefix = if cmdline.prefix == '\0' {
            ':'
        } else {
            cmdline.prefix
        };

        // Prefix pill (`:` Command or `/` Search).
        let prefix_label = match prefix {
            '/' => "Find",
            '?' => "Find ↑",
            _ => "Cmd",
        };
        let badge_bg = if is_light {
            egui::Color32::from_rgba_unmultiplied(0x00, 0x7A, 0xFF, 0x1A)
        } else {
            egui::Color32::from_rgba_unmultiplied(0x0A, 0x84, 0xFF, 0x26)
        };
        let badge_galley =
            bar_painter.layout_no_wrap(prefix_label.to_owned(), ui_font.clone(), accent);
        let badge_w = badge_galley.size().x + 12.0;
        let badge_rect = snap_rect_to_pixels(
            egui::Rect::from_min_size(
                egui::Pos2::new(bar_rect.min.x + 10.0, center_y - 10.0),
                egui::Vec2::new(badge_w, 20.0),
            ),
            ppp,
        );
        bar_painter.rect_filled(badge_rect, egui::CornerRadius::same(5), badge_bg);
        bar_painter.galley(
            egui::Pos2::new(
                badge_rect.min.x + 6.0,
                center_y - badge_galley.size().y * 0.5,
            ),
            badge_galley,
            accent,
        );

        // Right-aligned subtle hint (`↵ · Esc`).
        let hint_galley = bar_painter.layout_no_wrap(String::from("Esc"), ui_font, muted);
        let hint_x = bar_rect.max.x - 12.0 - hint_galley.size().x;
        if hint_x > badge_rect.max.x + 80.0 {
            bar_painter.galley(
                egui::Pos2::new(hint_x, center_y - hint_galley.size().y * 0.5),
                hint_galley,
                muted,
            );
        }

        // Input text + crisp 2px Accent bar cursor.
        let text_x = snap_to_pixel(badge_rect.max.x + 10.0, ppp);
        let mut prompt = String::with_capacity(1 + cmdline.text.len());
        prompt.push(prefix);
        prompt.push_str(&cmdline.text);

        let full_galley = bar_painter.layout_no_wrap(prompt, mono_font.clone(), fg);
        let glyph_height = full_galley.size().y.max(size);
        bar_painter.galley(
            egui::Pos2::new(text_x, center_y - full_galley.size().y * 0.5),
            full_galley,
            fg,
        );

        let byte_idx = cursor_byte_offset(&cmdline.text, cmdline.cursor_col);
        let mut before_cursor = String::with_capacity(1 + byte_idx);
        before_cursor.push(prefix);
        if let Some(slice) = cmdline.text.get(..byte_idx) {
            before_cursor.push_str(slice);
        }
        let prefix_galley = bar_painter.layout_no_wrap(before_cursor, mono_font, fg);
        let cursor_x = snap_to_pixel(text_x + prefix_galley.size().x, ppp);
        let bar_w = CMDLINE_CURSOR_WIDTH.max(1.0 / ppp);

        let cursor_rect = snap_rect_to_pixels(
            egui::Rect::from_min_size(
                egui::Pos2::new(cursor_x, center_y - glyph_height * 0.5),
                egui::Vec2::new(bar_w, glyph_height),
            ),
            ppp,
        );
        bar_painter.rect_filled(cursor_rect, egui::CornerRadius::same(1), accent);
        return Some(cursor_rect);
    }

    // Inactive: render a compact macOS floating toast pill at the bottom-center when a status
    // or error message is present.
    if let Some(message) = status.message.as_deref() {
        if !message.is_empty() {
            let color = if status.is_error_message {
                error_fg
            } else {
                fg
            };
            let msg_galley = painter.layout_no_wrap(message.to_owned(), ui_font, color);
            let pill_w = (msg_galley.size().x + 24.0).min((canvas_rect.width() - 32.0).max(120.0));
            let pill_h = (msg_galley.size().y + 12.0).max(26.0);
            let pill_rect = snap_rect_to_pixels(
                egui::Rect::from_center_size(
                    egui::Pos2::new(
                        canvas_rect.center().x,
                        canvas_rect.max.y - 14.0 - pill_h * 0.5,
                    ),
                    egui::Vec2::new(pill_w, pill_h),
                ),
                ppp,
            );

            painter.rect_filled(
                pill_rect.expand(3.0).translate(egui::Vec2::new(0.0, 2.0)),
                egui::CornerRadius::same(9),
                egui::Color32::from_rgba_unmultiplied(0, 0, 0, 24),
            );
            painter.rect_filled(pill_rect, egui::CornerRadius::same(8), surface_bg);
            let stroke_col = if status.is_error_message {
                error_fg.linear_multiply(0.75)
            } else {
                border
            };
            painter.rect_stroke(
                pill_rect,
                egui::CornerRadius::same(8),
                egui::Stroke::new(1.0 / ppp, stroke_col),
                egui::StrokeKind::Inside,
            );
            let pill_painter =
                painter.with_clip_rect(pill_rect.shrink2(egui::Vec2::new(10.0, 0.0)));
            pill_painter.galley(
                egui::Pos2::new(
                    pill_rect.min.x + 12.0,
                    pill_rect.center().y - msg_galley.size().y * 0.5,
                ),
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

            // Spotlight floating command bar & toast pills.
            let canvas =
                egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::new(1280.0, 720.0));
            let spot_cur = paint_spotlight_cmdline(
                &painter,
                canvas,
                &active_cmd,
                &active_status,
                &Theme::macos_dark(),
                14.0,
            );
            assert!(spot_cur.is_some());
            assert!(paint_spotlight_cmdline(
                &painter,
                canvas,
                &inactive_cmd,
                &info_status,
                &Theme::macos_light(),
                14.0,
            )
            .is_none());
        });
    }
}
