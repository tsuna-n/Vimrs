//! Statusline painter (mode badge, filename, dirty indicator, line:col, filetype, pending keys).

use vimrs::config::{Color, Theme};
use vimrs::modal::Mode;
use vimrs::StatusInfo;

use crate::grid::{snap_rect_to_pixels, snap_to_pixel, to_color32};

/// Horizontal padding in logical pixels inside the mode badge and statusline segments.
const SEGMENT_PAD_X: f32 = 8.0;

/// Returns the theme badge background [`Color`] for `mode`.
#[must_use]
pub const fn mode_badge_color(mode: Mode, theme: &Theme) -> Color {
    match mode {
        Mode::Normal | Mode::OperatorPending(_) => theme.ui.statusline_mode_normal,
        Mode::Insert => theme.ui.statusline_mode_insert,
        Mode::Visual(_) => theme.ui.statusline_mode_visual,
        Mode::CommandLine(_) => theme.ui.statusline_mode_command,
        Mode::Replace => theme.ui.statusline_mode_replace,
    }
}

/// Computes a high-contrast foreground color (dark or light) for text painted over `bg`.
#[must_use]
pub fn contrasting_badge_fg(bg: Color, theme: &Theme) -> egui::Color32 {
    // Standard Rec. 601 perceived luminance in 0..=255.
    let luminance = 0.299 * f32::from(bg.r) + 0.587 * f32::from(bg.g) + 0.114 * f32::from(bg.b);
    if luminance >= 128.0 {
        to_color32(theme.ui.background)
    } else {
        to_color32(theme.ui.foreground)
    }
}

/// Formats the Neovim-style scroll percentage indicator (`"All"`, `"Top"`, `"Bot"`, or `"{n}%"`).
#[must_use]
pub fn format_scroll_percent(line: usize, total_lines: usize) -> String {
    let total = total_lines.max(1);
    let current = line.clamp(1, total);
    if total <= 1 {
        String::from("All")
    } else if current == 1 {
        String::from("Top")
    } else if current >= total {
        String::from("Bot")
    } else {
        let pct = (current.saturating_mul(100)) / total;
        format!("{pct}%")
    }
}

/// Formats the cursor coordinate and scroll percentage section (`"{line}:{col} / {total}  {pct}"`).
#[must_use]
pub fn format_position_segment(status: &StatusInfo) -> String {
    let total = status.total_lines.max(1);
    let pct = format_scroll_percent(status.line, total);
    format!("{}:{} / {}  {}", status.line, status.col, total, pct)
}

/// Paints the Vimrs Neovim-style statusline inside `rect`.
pub fn paint_statusline(
    painter: &egui::Painter,
    rect: egui::Rect,
    status: &StatusInfo,
    theme: &Theme,
    font_size: f32,
) {
    let painter = painter.with_clip_rect(rect);
    let size = font_size.max(6.0);
    let font_id = egui::FontId::monospace(size);
    let center_y = rect.center().y;

    let bg = to_color32(theme.ui.statusline_bg);
    let fg = to_color32(theme.ui.statusline_fg);
    let accent_fg = to_color32(theme.ui.gutter_active_fg);
    let muted_fg = to_color32(theme.ui.gutter_fg);

    // 1. Background bar.
    painter.rect_filled(rect, egui::CornerRadius::ZERO, bg);

    // Subtle top border separating editor canvas from statusline.
    let ppp = painter.pixels_per_point().max(1.0);
    let top_y = snap_to_pixel(rect.min.y, ppp);
    painter.hline(
        rect.x_range(),
        top_y,
        egui::Stroke::new(1.0_f32 / ppp, to_color32(theme.ui.split_border)),
    );

    // 2. Left side: color-coded mode badge.
    let badge_color = mode_badge_color(status.mode, theme);
    let badge_fg = contrasting_badge_fg(badge_color, theme);
    let mode_label = status.mode.display_name();
    let mode_galley = painter.layout_no_wrap(mode_label.to_owned(), font_id.clone(), badge_fg);
    let badge_width = mode_galley.size().x + SEGMENT_PAD_X * 2.0;
    let badge_rect = snap_rect_to_pixels(
        egui::Rect::from_min_max(
            rect.min,
            egui::Pos2::new((rect.min.x + badge_width).min(rect.max.x), rect.max.y),
        ),
        ppp,
    );
    painter.rect_filled(
        badge_rect,
        egui::CornerRadius::ZERO,
        to_color32(badge_color),
    );
    painter.galley(
        egui::Pos2::new(
            badge_rect.min.x + SEGMENT_PAD_X,
            center_y - mode_galley.size().y * 0.5,
        ),
        mode_galley,
        badge_fg,
    );

    // 3. Right side (laid out right-to-left so position & filetype never get clipped awkwardly).
    let mut right_cursor_x = rect.max.x - SEGMENT_PAD_X;

    let pos_text = format_position_segment(status);
    let pos_galley = painter.layout_no_wrap(pos_text, font_id.clone(), fg);
    right_cursor_x -= pos_galley.size().x;
    painter.galley(
        egui::Pos2::new(right_cursor_x, center_y - pos_galley.size().y * 0.5),
        pos_galley,
        fg,
    );

    right_cursor_x -= SEGMENT_PAD_X;
    let sep_galley = painter.layout_no_wrap(String::from("|"), font_id.clone(), muted_fg);
    right_cursor_x -= sep_galley.size().x;
    painter.galley(
        egui::Pos2::new(right_cursor_x, center_y - sep_galley.size().y * 0.5),
        sep_galley,
        muted_fg,
    );

    right_cursor_x -= SEGMENT_PAD_X;
    let ft_galley = painter.layout_no_wrap(status.filetype.to_owned(), font_id.clone(), fg);
    right_cursor_x -= ft_galley.size().x;
    painter.galley(
        egui::Pos2::new(right_cursor_x, center_y - ft_galley.size().y * 0.5),
        ft_galley,
        fg,
    );

    // Optional pending keys segment (e.g. `d2`, `"a`, `g`).
    if !status.pending_keys.is_empty() {
        right_cursor_x -= SEGMENT_PAD_X * 1.5;
        let pending_galley =
            painter.layout_no_wrap(status.pending_keys.clone(), font_id.clone(), accent_fg);
        right_cursor_x -= pending_galley.size().x;
        if right_cursor_x > badge_rect.max.x + SEGMENT_PAD_X {
            painter.galley(
                egui::Pos2::new(right_cursor_x, center_y - pending_galley.size().y * 0.5),
                pending_galley,
                accent_fg,
            );
        }
    }

    // 4. Left-middle: filename + `[+]` dirty flag clipped safely before the right section.
    let file_area_min_x = badge_rect.max.x + SEGMENT_PAD_X;
    let file_area_max_x = (right_cursor_x - SEGMENT_PAD_X).max(file_area_min_x);
    if file_area_max_x > file_area_min_x {
        let file_clip = egui::Rect::from_min_max(
            egui::Pos2::new(file_area_min_x, rect.min.y),
            egui::Pos2::new(file_area_max_x, rect.max.y),
        );
        let file_painter = painter.with_clip_rect(file_clip);
        let file_galley =
            file_painter.layout_no_wrap(status.file_name.clone(), font_id.clone(), fg);
        let file_w = file_galley.size().x;
        file_painter.galley(
            egui::Pos2::new(file_area_min_x, center_y - file_galley.size().y * 0.5),
            file_galley,
            fg,
        );

        if status.is_dirty {
            let dirty_galley =
                file_painter.layout_no_wrap(String::from(" [+]"), font_id, accent_fg);
            file_painter.galley(
                egui::Pos2::new(
                    file_area_min_x + file_w,
                    center_y - dirty_galley.size().y * 0.5,
                ),
                dirty_galley,
                accent_fg,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vimrs::modal::{CommandLineKind, CursorShape, VisualKind};

    fn sample_status(mode: Mode, line: usize, total_lines: usize, is_dirty: bool) -> StatusInfo {
        StatusInfo {
            mode,
            cursor_shape: mode.cursor_shape(),
            file_name: String::from("src/main.rs"),
            is_dirty,
            line,
            col: 12,
            total_lines,
            filetype: "rust",
            pending_keys: String::from("d2"),
            message: None,
            is_error_message: false,
        }
    }

    #[test]
    fn mode_badge_colors_cover_all_modes() {
        let theme = Theme::classic_dark();
        assert_eq!(
            mode_badge_color(Mode::Normal, &theme),
            theme.ui.statusline_mode_normal
        );
        assert_eq!(
            mode_badge_color(Mode::Insert, &theme),
            theme.ui.statusline_mode_insert
        );
        assert_eq!(
            mode_badge_color(Mode::Visual(VisualKind::Char), &theme),
            theme.ui.statusline_mode_visual
        );
        assert_eq!(
            mode_badge_color(Mode::Visual(VisualKind::Line), &theme),
            theme.ui.statusline_mode_visual
        );
        assert_eq!(
            mode_badge_color(Mode::Visual(VisualKind::Block), &theme),
            theme.ui.statusline_mode_visual
        );
        assert_eq!(
            mode_badge_color(Mode::CommandLine(CommandLineKind::Ex), &theme),
            theme.ui.statusline_mode_command
        );
        assert_eq!(
            mode_badge_color(Mode::Replace, &theme),
            theme.ui.statusline_mode_replace
        );
    }

    #[test]
    fn scroll_percent_formats_all_top_bot_and_middle() {
        assert_eq!(format_scroll_percent(1, 0), "All");
        assert_eq!(format_scroll_percent(1, 1), "All");
        assert_eq!(format_scroll_percent(1, 100), "Top");
        assert_eq!(format_scroll_percent(50, 100), "50%");
        assert_eq!(format_scroll_percent(100, 100), "Bot");
        assert_eq!(format_scroll_percent(150, 100), "Bot");
    }

    #[test]
    fn position_segment_includes_line_col_total_and_percent() {
        let status = sample_status(Mode::Normal, 25, 100, true);
        assert_eq!(format_position_segment(&status), "25:12 / 100  25%");
    }

    #[test]
    fn paint_statusline_renders_cleanly_in_headless_context() {
        let ctx = egui::Context::default();
        let theme = Theme::classic_dark();
        let modes = [
            Mode::Normal,
            Mode::Insert,
            Mode::Visual(VisualKind::Char),
            Mode::Visual(VisualKind::Line),
            Mode::Visual(VisualKind::Block),
            Mode::CommandLine(CommandLineKind::Ex),
            Mode::Replace,
        ];

        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            let painter = ctx.layer_painter(egui::LayerId::background());
            let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::new(800.0, 24.0));
            for mode in modes {
                let status = StatusInfo {
                    cursor_shape: CursorShape::Block,
                    ..sample_status(mode, 10, 100, true)
                };
                paint_statusline(&painter, rect, &status, &theme, 14.0);
            }
        });
    }
}
