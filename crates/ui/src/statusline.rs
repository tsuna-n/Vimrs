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
pub fn contrasting_badge_fg(bg: Color, _theme: &Theme) -> egui::Color32 {
    // Standard Rec. 601 perceived luminance in 0..=255.
    let luminance = 0.299 * f32::from(bg.r) + 0.587 * f32::from(bg.g) + 0.114 * f32::from(bg.b);
    if luminance >= 145.0 {
        egui::Color32::from_rgb(0x1C, 0x1C, 0x1E)
    } else {
        egui::Color32::WHITE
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

/// Action emitted when clicking interactive pills inside the status bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusBarAction {
    /// No click occurred on an interactive status bar control.
    None,
    /// Toggle soft line wrapping.
    ToggleWrap,
    /// Toggle between beginner-friendly Standard coding mode and Vim modal mode.
    ToggleVimMode,
    /// Toggle GitHub Copilot inline AI suggestions.
    ToggleCopilot,
    /// Open the Ex command prompt (`:`).
    OpenCommand,
}

/// Paints the Vimrs macOS-refined statusline inside `rect`.
pub fn paint_statusline(
    painter: &egui::Painter,
    rect: egui::Rect,
    status: &StatusInfo,
    theme: &Theme,
    font_size: f32,
) {
    let _ = paint_statusline_interactive(
        painter,
        rect,
        status,
        theme,
        font_size,
        false,
        true,
        4,
        true,
        "Copilot: Off",
        false,
        None,
        None,
    );
}

/// Paints the macOS-refined statusline with clickable interactive pills (`Mode`, `Copilot`, `Wrap`).
///
/// Returns `(action, hovering_clickable)` so the caller can update pointer cursor state.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn paint_statusline_interactive(
    painter: &egui::Painter,
    rect: egui::Rect,
    status: &StatusInfo,
    theme: &Theme,
    font_size: f32,
    wrap_enabled: bool,
    vim_mode: bool,
    tabstop: usize,
    expandtab: bool,
    copilot_label: &str,
    copilot_active: bool,
    hover_pos: Option<egui::Pos2>,
    primary_click: Option<egui::Pos2>,
) -> (StatusBarAction, bool) {
    let painter = painter.with_clip_rect(rect);
    let ui_size = (font_size - 1.5).clamp(11.0, 14.0);
    let ui_font = egui::FontId::proportional(ui_size);
    let mono_font = egui::FontId::monospace((ui_size - 0.5).max(10.5));
    let badge_font = egui::FontId::proportional((ui_size - 1.0).max(10.0));
    let center_y = rect.center().y;

    let bg = to_color32(theme.ui.statusline_bg);
    let fg = to_color32(theme.ui.statusline_fg);
    let accent_fg = to_color32(theme.ui.split_border_active);
    let muted_fg = to_color32(theme.ui.gutter_fg);
    let is_light = theme.is_light();

    let pill_hover_bg = if is_light {
        egui::Color32::from_rgba_unmultiplied(0x00, 0x00, 0x00, 0x10)
    } else {
        egui::Color32::from_rgba_unmultiplied(0xFF, 0xFF, 0xFF, 0x14)
    };
    let pill_active_bg = if is_light {
        egui::Color32::from_rgba_unmultiplied(0x00, 0x7A, 0xFF, 0x1A)
    } else {
        egui::Color32::from_rgba_unmultiplied(0x0A, 0x84, 0xFF, 0x24)
    };

    let mut action = StatusBarAction::None;
    let mut hovering_clickable = false;

    // 1. Background bar + subtle 1px hairline top border.
    painter.rect_filled(rect, egui::CornerRadius::ZERO, bg);
    let ppp = painter.pixels_per_point().max(1.0);
    let top_y = snap_to_pixel(rect.min.y, ppp);
    painter.hline(
        rect.x_range(),
        top_y,
        egui::Stroke::new(1.0_f32 / ppp, to_color32(theme.ui.split_border)),
    );

    // 2. Left side: clickable macOS rounded pill mode badge (`STANDARD` vs Vim mode).
    let (badge_color, mode_label) = if vim_mode || matches!(status.mode, Mode::CommandLine(_)) {
        (mode_badge_color(status.mode, theme), status.mode.display_name())
    } else {
        (theme.ui.statusline_mode_normal, "STANDARD")
    };
    let badge_fg = contrasting_badge_fg(badge_color, theme);
    let mode_galley = painter.layout_no_wrap(mode_label.to_owned(), badge_font, badge_fg);
    let badge_h = (rect.height() - 6.0).clamp(16.0, 20.0);
    let badge_w = mode_galley.size().x + SEGMENT_PAD_X * 1.75;
    let badge_rect = snap_rect_to_pixels(
        egui::Rect::from_min_size(
            egui::Pos2::new(rect.min.x + 8.0, center_y - badge_h * 0.5),
            egui::Vec2::new(badge_w.min((rect.width() - 16.0).max(0.0)), badge_h),
        ),
        ppp,
    );
    let badge_hovered = hover_pos.is_some_and(|p| badge_rect.contains(p));
    painter.rect_filled(
        badge_rect,
        egui::CornerRadius::same(5),
        if badge_hovered {
            to_color32(badge_color).linear_multiply(1.1)
        } else {
            to_color32(badge_color)
        },
    );
    painter.galley(
        egui::Pos2::new(
            badge_rect.center().x - mode_galley.size().x * 0.5,
            center_y - mode_galley.size().y * 0.5,
        ),
        mode_galley,
        badge_fg,
    );
    if badge_hovered {
        hovering_clickable = true;
    }
    if primary_click.is_some_and(|p| badge_rect.contains(p)) {
        action = StatusBarAction::ToggleVimMode;
    }

    // 3. Right side (laid out right-to-left: position | filetype | clickable Wrap pill | pending keys).
    let mut right_cursor_x = rect.max.x - 10.0;

    let pos_text = format_position_segment(status);
    let pos_galley = painter.layout_no_wrap(pos_text, mono_font.clone(), fg);
    right_cursor_x -= pos_galley.size().x;
    painter.galley(
        egui::Pos2::new(right_cursor_x, center_y - pos_galley.size().y * 0.5),
        pos_galley,
        fg,
    );

    right_cursor_x -= SEGMENT_PAD_X;
    let dot_sep = painter.layout_no_wrap(String::from("·"), ui_font.clone(), muted_fg);
    right_cursor_x -= dot_sep.size().x;
    painter.galley(
        egui::Pos2::new(right_cursor_x, center_y - dot_sep.size().y * 0.5),
        dot_sep,
        muted_fg,
    );

    right_cursor_x -= SEGMENT_PAD_X;
    let ft_galley = painter.layout_no_wrap(status.filetype.to_owned(), ui_font.clone(), fg);
    right_cursor_x -= ft_galley.size().x;
    painter.galley(
        egui::Pos2::new(right_cursor_x, center_y - ft_galley.size().y * 0.5),
        ft_galley,
        fg,
    );

    // Indentation indicator (`Spaces: 4` or `Tabs: 4`).
    right_cursor_x -= SEGMENT_PAD_X;
    let indent_label = if expandtab {
        format!("Spaces: {tabstop}")
    } else {
        format!("Tabs: {tabstop}")
    };
    let indent_galley = painter.layout_no_wrap(indent_label, ui_font.clone(), muted_fg);
    right_cursor_x -= indent_galley.size().x;
    if right_cursor_x > badge_rect.max.x + 140.0 {
        painter.galley(
            egui::Pos2::new(right_cursor_x, center_y - indent_galley.size().y * 0.5),
            indent_galley,
            muted_fg,
        );
    }

    // Interactive Vim/Standard toggle pill.
    right_cursor_x -= SEGMENT_PAD_X;
    let vim_label = if vim_mode { "Vim: On" } else { "Vim: Off" };
    let vim_color = if vim_mode { accent_fg } else { muted_fg };
    let vim_galley = painter.layout_no_wrap(vim_label.to_owned(), ui_font.clone(), vim_color);
    let vim_w = vim_galley.size().x + 12.0;
    let vim_h = (rect.height() - 6.0).clamp(16.0, 20.0);
    right_cursor_x -= vim_w;
    if right_cursor_x > badge_rect.max.x + 110.0 {
        let vim_rect = snap_rect_to_pixels(
            egui::Rect::from_min_size(
                egui::Pos2::new(right_cursor_x, center_y - vim_h * 0.5),
                egui::Vec2::new(vim_w, vim_h),
            ),
            ppp,
        );
        let vim_hovered = hover_pos.is_some_and(|p| vim_rect.contains(p));
        if vim_mode {
            painter.rect_filled(vim_rect, egui::CornerRadius::same(5), pill_active_bg);
        } else if vim_hovered {
            painter.rect_filled(vim_rect, egui::CornerRadius::same(5), pill_hover_bg);
        }
        painter.galley(
            egui::Pos2::new(vim_rect.min.x + 6.0, center_y - vim_galley.size().y * 0.5),
            vim_galley,
            vim_color,
        );
        if vim_hovered {
            hovering_clickable = true;
        }
        if primary_click.is_some_and(|p| vim_rect.contains(p)) {
            action = StatusBarAction::ToggleVimMode;
        }
    }

    // Interactive GitHub Copilot AI status pill.
    right_cursor_x -= SEGMENT_PAD_X;
    let cop_color = if copilot_active {
        to_color32(theme.ui.statusline_mode_insert)
    } else {
        muted_fg
    };
    let cop_galley = painter.layout_no_wrap(copilot_label.to_owned(), ui_font.clone(), cop_color);
    let cop_w = cop_galley.size().x + 12.0;
    let cop_h = (rect.height() - 6.0).clamp(16.0, 20.0);
    right_cursor_x -= cop_w;
    if right_cursor_x > badge_rect.max.x + 110.0 {
        let cop_rect = snap_rect_to_pixels(
            egui::Rect::from_min_size(
                egui::Pos2::new(right_cursor_x, center_y - cop_h * 0.5),
                egui::Vec2::new(cop_w, cop_h),
            ),
            ppp,
        );
        let cop_hovered = hover_pos.is_some_and(|p| cop_rect.contains(p));
        if copilot_active {
            let active_tint = egui::Color32::from_rgba_unmultiplied(
                cop_color.r(),
                cop_color.g(),
                cop_color.b(),
                0x22,
            );
            painter.rect_filled(cop_rect, egui::CornerRadius::same(5), active_tint);
        } else if cop_hovered {
            painter.rect_filled(cop_rect, egui::CornerRadius::same(5), pill_hover_bg);
        }
        painter.galley(
            egui::Pos2::new(cop_rect.min.x + 6.0, center_y - cop_galley.size().y * 0.5),
            cop_galley,
            cop_color,
        );
        if cop_hovered {
            hovering_clickable = true;
        }
        if primary_click.is_some_and(|p| cop_rect.contains(p)) {
            action = StatusBarAction::ToggleCopilot;
        }
    }

    // Interactive Wrap toggle pill.
    right_cursor_x -= SEGMENT_PAD_X + 2.0;
    let wrap_label = if wrap_enabled { "Wrap: On" } else { "Wrap" };
    let wrap_color = if wrap_enabled { accent_fg } else { muted_fg };
    let wrap_galley = painter.layout_no_wrap(wrap_label.to_owned(), ui_font.clone(), wrap_color);
    let wrap_w = wrap_galley.size().x + 12.0;
    let wrap_h = (rect.height() - 6.0).clamp(16.0, 20.0);
    right_cursor_x -= wrap_w;
    if right_cursor_x > badge_rect.max.x + 80.0 {
        let wrap_rect = snap_rect_to_pixels(
            egui::Rect::from_min_size(
                egui::Pos2::new(right_cursor_x, center_y - wrap_h * 0.5),
                egui::Vec2::new(wrap_w, wrap_h),
            ),
            ppp,
        );
        let wrap_hovered = hover_pos.is_some_and(|p| wrap_rect.contains(p));
        if wrap_enabled {
            painter.rect_filled(wrap_rect, egui::CornerRadius::same(5), pill_active_bg);
        } else if wrap_hovered {
            painter.rect_filled(wrap_rect, egui::CornerRadius::same(5), pill_hover_bg);
        }
        painter.galley(
            egui::Pos2::new(wrap_rect.min.x + 6.0, center_y - wrap_galley.size().y * 0.5),
            wrap_galley,
            wrap_color,
        );
        if wrap_hovered {
            hovering_clickable = true;
        }
        if primary_click.is_some_and(|p| wrap_rect.contains(p)) {
            action = StatusBarAction::ToggleWrap;
        }
    }

    // Optional pending keys segment (e.g. `d2`, `"a`, `g`).
    if !status.pending_keys.is_empty() {
        right_cursor_x -= SEGMENT_PAD_X * 1.25;
        let pending_galley =
            painter.layout_no_wrap(status.pending_keys.clone(), mono_font, accent_fg);
        right_cursor_x -= pending_galley.size().x;
        if right_cursor_x > badge_rect.max.x + SEGMENT_PAD_X {
            painter.galley(
                egui::Pos2::new(right_cursor_x, center_y - pending_galley.size().y * 0.5),
                pending_galley,
                accent_fg,
            );
        }
    }

    // 4. Left-middle: filename + subtle modified dot clipped safely before the right section.
    let file_area_min_x = badge_rect.max.x + 10.0;
    let file_area_max_x = (right_cursor_x - SEGMENT_PAD_X).max(file_area_min_x);
    if file_area_max_x > file_area_min_x {
        let file_clip = egui::Rect::from_min_max(
            egui::Pos2::new(file_area_min_x, rect.min.y),
            egui::Pos2::new(file_area_max_x, rect.max.y),
        );
        let file_painter = painter.with_clip_rect(file_clip);
        let file_galley =
            file_painter.layout_no_wrap(status.file_name.clone(), ui_font.clone(), fg);
        let file_w = file_galley.size().x;
        file_painter.galley(
            egui::Pos2::new(file_area_min_x, center_y - file_galley.size().y * 0.5),
            file_galley,
            fg,
        );

        if status.is_dirty {
            let dot_x = file_area_min_x + file_w + 8.0;
            if dot_x + 4.0 < file_area_max_x {
                file_painter.circle_filled(egui::Pos2::new(dot_x, center_y), 3.2, accent_fg);
            }
        }
    }

    (action, hovering_clickable)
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
