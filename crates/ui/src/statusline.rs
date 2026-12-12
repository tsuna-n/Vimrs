//! Statusline painter (mode badge, filename, dirty indicator, line:col, filetype, pending keys).

use vimrs::config::{Color, Theme};
use vimrs::modal::Mode;
use vimrs::StatusInfo;

use crate::grid::{snap_rect_to_pixels, snap_to_pixel, to_color32};
use crate::icons::paint_sparkle_icon;
use crate::ui_theme::{with_alpha, AiPalette};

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

/// Visual status displayed by the unified AI Assist status bar pill.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AiAssistStatus<'a> {
    /// GitHub Copilot LSP is connected and ready for inline suggestions.
    CopilotReady,
    /// Local Safe-Mode CLI provider (e.g. `"agy"`, `"codex"`, `"opencode"`) is active.
    LocalCli(&'a str),
    /// Either Copilot or local Code Assist is actively generating a response.
    Thinking(&'a str),
    /// AI inline assist is disabled or no provider is available.
    Off,
}

impl<'a> AiAssistStatus<'a> {
    /// Builds an [`AiAssistStatus`] from Copilot state, optional local CLI provider name,
    /// and whether any AI request is currently thinking/streaming.
    #[must_use]
    pub const fn from_parts(
        copilot_ready: bool,
        local_provider: Option<&'a str>,
        thinking: bool,
    ) -> Self {
        if thinking {
            if let Some(p) = local_provider {
                Self::Thinking(p)
            } else {
                Self::Thinking("AI")
            }
        } else if copilot_ready {
            Self::CopilotReady
        } else if let Some(p) = local_provider {
            Self::LocalCli(p)
        } else {
            Self::Off
        }
    }

    /// Formats the compact text shown next to the vector sparkle icon in the AI Assist pill.
    #[must_use]
    pub fn pill_label(self) -> String {
        match self {
            Self::CopilotReady => String::from("Copilot"),
            Self::LocalCli(provider) => format!("AI: {provider}"),
            Self::Thinking(_) => String::from("Thinking…"),
            Self::Off => String::from("AI: Off"),
        }
    }
}

/// Action emitted when interacting with the unified AI Assist status bar pill.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusBarAiAction {
    /// Primary click: open the `Ctrl+K` AI Code Assist palette.
    OpenCodeAssist,
    /// Secondary click (or toggle): enable/disable inline AI assist (Copilot / local fallback).
    ToggleInlineAssist,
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

    // Interactive GitHub Copilot / AI status pill (backward-compatible entrypoint).
    right_cursor_x -= SEGMENT_PAD_X;
    let cop_color = if copilot_active {
        to_color32(theme.ui.statusline_mode_insert)
    } else {
        muted_fg
    };
    let cop_galley = painter.layout_no_wrap(copilot_label.to_owned(), ui_font.clone(), cop_color);
    let cop_icon_w = 14.0;
    let cop_w = cop_icon_w + cop_galley.size().x + 12.0;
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
            let active_tint = with_alpha(cop_color, if is_light { 0x1E } else { 0x26 });
            painter.rect_filled(cop_rect, egui::CornerRadius::same(5), active_tint);
        } else if cop_hovered {
            painter.rect_filled(cop_rect, egui::CornerRadius::same(5), pill_hover_bg);
        }
        let icon_rect = egui::Rect::from_center_size(
            egui::Pos2::new(cop_rect.min.x + 10.0, center_y),
            egui::Vec2::splat(12.0),
        );
        paint_sparkle_icon(&painter, icon_rect, cop_color);
        painter.galley(
            egui::Pos2::new(
                cop_rect.min.x + cop_icon_w + 4.0,
                center_y - cop_galley.size().y * 0.5,
            ),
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

/// Paints the macOS-refined statusline with the unified **AI Assist** pill
/// (`Copilot` / `AI: <provider>` / `Thinking…` / `AI: Off`).
///
/// Primary-clicking the AI Assist pill emits [`StatusBarAiAction::OpenCodeAssist`];
/// secondary-clicking (right-click) emits [`StatusBarAiAction::ToggleInlineAssist`].
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn paint_statusline_with_ai(
    painter: &egui::Painter,
    rect: egui::Rect,
    status: &StatusInfo,
    theme: &Theme,
    font_size: f32,
    wrap_enabled: bool,
    vim_mode: bool,
    tabstop: usize,
    expandtab: bool,
    ai_status: AiAssistStatus<'_>,
    hover_pos: Option<egui::Pos2>,
    primary_click: Option<egui::Pos2>,
    secondary_click: Option<egui::Pos2>,
) -> (StatusBarAction, Option<StatusBarAiAction>, bool) {
    let palette = AiPalette::from_theme(theme);
    let painter_clipped = painter.with_clip_rect(rect);
    let ui_size = (font_size - 1.5).clamp(11.0, 14.0);
    let ui_font = egui::FontId::proportional(ui_size);
    let mono_font = egui::FontId::monospace((ui_size - 0.5).max(10.5));
    let badge_font = egui::FontId::proportional((ui_size - 1.0).max(10.0));
    let center_y = rect.center().y;
    let ppp = painter_clipped.pixels_per_point().max(1.0);

    let bg = to_color32(theme.ui.statusline_bg);
    let fg = to_color32(theme.ui.statusline_fg);
    let accent_fg = to_color32(theme.ui.split_border_active);
    let muted_fg = to_color32(theme.ui.gutter_fg);

    let mut action = StatusBarAction::None;
    let mut ai_action = None;
    let mut hovering_clickable = false;

    // 1. Background bar + hairline top border.
    painter_clipped.rect_filled(rect, egui::CornerRadius::ZERO, bg);
    let top_y = snap_to_pixel(rect.min.y, ppp);
    painter_clipped.hline(
        rect.x_range(),
        top_y,
        egui::Stroke::new(1.0_f32 / ppp, palette.border),
    );

    // 2. Left side: mode badge.
    let (badge_color, mode_label) = if vim_mode || matches!(status.mode, Mode::CommandLine(_)) {
        (mode_badge_color(status.mode, theme), status.mode.display_name())
    } else {
        (theme.ui.statusline_mode_normal, "STANDARD")
    };
    let badge_fg = contrasting_badge_fg(badge_color, theme);
    let mode_galley = painter_clipped.layout_no_wrap(mode_label.to_owned(), badge_font, badge_fg);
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
    painter_clipped.rect_filled(
        badge_rect,
        egui::CornerRadius::same(5),
        if badge_hovered {
            to_color32(badge_color).linear_multiply(1.1)
        } else {
            to_color32(badge_color)
        },
    );
    painter_clipped.galley(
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

    // 3. Right-to-left segments: position · filetype | Spaces/Tabs | Vim | Unified AI Assist | Wrap | pending keys.
    let mut right_cursor_x = rect.max.x - 10.0;

    let pos_galley =
        painter_clipped.layout_no_wrap(format_position_segment(status), mono_font.clone(), fg);
    right_cursor_x -= pos_galley.size().x;
    painter_clipped.galley(
        egui::Pos2::new(right_cursor_x, center_y - pos_galley.size().y * 0.5),
        pos_galley,
        fg,
    );

    right_cursor_x -= SEGMENT_PAD_X;
    let dot_sep = painter_clipped.layout_no_wrap(String::from("·"), ui_font.clone(), muted_fg);
    right_cursor_x -= dot_sep.size().x;
    painter_clipped.galley(
        egui::Pos2::new(right_cursor_x, center_y - dot_sep.size().y * 0.5),
        dot_sep,
        muted_fg,
    );

    right_cursor_x -= SEGMENT_PAD_X;
    let ft_galley =
        painter_clipped.layout_no_wrap(status.filetype.to_owned(), ui_font.clone(), fg);
    right_cursor_x -= ft_galley.size().x;
    painter_clipped.galley(
        egui::Pos2::new(right_cursor_x, center_y - ft_galley.size().y * 0.5),
        ft_galley,
        fg,
    );

    right_cursor_x -= SEGMENT_PAD_X;
    let indent_label = if expandtab {
        format!("Spaces: {tabstop}")
    } else {
        format!("Tabs: {tabstop}")
    };
    let indent_galley = painter_clipped.layout_no_wrap(indent_label, ui_font.clone(), muted_fg);
    right_cursor_x -= indent_galley.size().x;
    if right_cursor_x > badge_rect.max.x + 140.0 {
        painter_clipped.galley(
            egui::Pos2::new(right_cursor_x, center_y - indent_galley.size().y * 0.5),
            indent_galley,
            muted_fg,
        );
    }

    // Vim/Standard pill.
    right_cursor_x -= SEGMENT_PAD_X;
    let vim_label = if vim_mode { "Vim: On" } else { "Vim: Off" };
    let vim_color = if vim_mode { accent_fg } else { muted_fg };
    let vim_galley = painter_clipped.layout_no_wrap(vim_label.to_owned(), ui_font.clone(), vim_color);
    let pill_h = (rect.height() - 6.0).clamp(16.0, 20.0);
    let vim_w = vim_galley.size().x + 12.0;
    right_cursor_x -= vim_w;
    if right_cursor_x > badge_rect.max.x + 110.0 {
        let vim_rect = snap_rect_to_pixels(
            egui::Rect::from_min_size(
                egui::Pos2::new(right_cursor_x, center_y - pill_h * 0.5),
                egui::Vec2::new(vim_w, pill_h),
            ),
            ppp,
        );
        let vim_hovered = hover_pos.is_some_and(|p| vim_rect.contains(p));
        if vim_mode {
            painter_clipped.rect_filled(vim_rect, egui::CornerRadius::same(5), palette.pill_active_bg);
        } else if vim_hovered {
            painter_clipped.rect_filled(vim_rect, egui::CornerRadius::same(5), palette.hover_bg);
        }
        painter_clipped.galley(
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

    // Unified AI Assist pill (`Copilot` / `AI: <provider>` / `Thinking…` / `AI: Off`).
    right_cursor_x -= SEGMENT_PAD_X;
    let ai_label = ai_status.pill_label();
    let (ai_fg, ai_fill) = match ai_status {
        AiAssistStatus::CopilotReady => (
            palette.success,
            Some(with_alpha(palette.success, if palette.is_light { 0x1E } else { 0x26 })),
        ),
        AiAssistStatus::LocalCli(_) => (palette.accent, Some(palette.accent_soft)),
        AiAssistStatus::Thinking(_) => (
            palette.warning,
            Some(with_alpha(palette.warning, if palette.is_light { 0x22 } else { 0x2C })),
        ),
        AiAssistStatus::Off => (palette.text_muted, None),
    };
    let ai_galley = painter_clipped.layout_no_wrap(ai_label, ui_font.clone(), ai_fg);
    let ai_icon_w = 14.0;
    let ai_w = ai_icon_w + ai_galley.size().x + 14.0;
    right_cursor_x -= ai_w;
    if right_cursor_x > badge_rect.max.x + 90.0 {
        let ai_rect = snap_rect_to_pixels(
            egui::Rect::from_min_size(
                egui::Pos2::new(right_cursor_x, center_y - pill_h * 0.5),
                egui::Vec2::new(ai_w, pill_h),
            ),
            ppp,
        );
        let ai_hovered = hover_pos.is_some_and(|p| ai_rect.contains(p));
        if let Some(fill) = ai_fill {
            painter_clipped.rect_filled(
                ai_rect,
                egui::CornerRadius::same(6),
                if ai_hovered {
                    with_alpha(ai_fg, if palette.is_light { 0x2E } else { 0x3A })
                } else {
                    fill
                },
            );
        } else if ai_hovered {
            painter_clipped.rect_filled(ai_rect, egui::CornerRadius::same(6), palette.hover_bg);
        }
        let icon_rect = egui::Rect::from_center_size(
            egui::Pos2::new(ai_rect.min.x + 10.0, center_y),
            egui::Vec2::splat(12.0),
        );
        paint_sparkle_icon(&painter_clipped, icon_rect, ai_fg);
        painter_clipped.galley(
            egui::Pos2::new(
                ai_rect.min.x + ai_icon_w + 4.0,
                center_y - ai_galley.size().y * 0.5,
            ),
            ai_galley,
            ai_fg,
        );
        if ai_hovered {
            hovering_clickable = true;
        }
        if primary_click.is_some_and(|p| ai_rect.contains(p)) {
            ai_action = Some(StatusBarAiAction::OpenCodeAssist);
        } else if secondary_click.is_some_and(|p| ai_rect.contains(p)) {
            ai_action = Some(StatusBarAiAction::ToggleInlineAssist);
        }
    }

    // Wrap pill.
    right_cursor_x -= SEGMENT_PAD_X + 2.0;
    let wrap_label = if wrap_enabled { "Wrap: On" } else { "Wrap" };
    let wrap_color = if wrap_enabled { accent_fg } else { muted_fg };
    let wrap_galley =
        painter_clipped.layout_no_wrap(wrap_label.to_owned(), ui_font.clone(), wrap_color);
    let wrap_w = wrap_galley.size().x + 12.0;
    right_cursor_x -= wrap_w;
    if right_cursor_x > badge_rect.max.x + 70.0 {
        let wrap_rect = snap_rect_to_pixels(
            egui::Rect::from_min_size(
                egui::Pos2::new(right_cursor_x, center_y - pill_h * 0.5),
                egui::Vec2::new(wrap_w, pill_h),
            ),
            ppp,
        );
        let wrap_hovered = hover_pos.is_some_and(|p| wrap_rect.contains(p));
        if wrap_enabled {
            painter_clipped.rect_filled(wrap_rect, egui::CornerRadius::same(5), palette.pill_active_bg);
        } else if wrap_hovered {
            painter_clipped.rect_filled(wrap_rect, egui::CornerRadius::same(5), palette.hover_bg);
        }
        painter_clipped.galley(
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

    // Optional pending keys segment.
    if !status.pending_keys.is_empty() {
        right_cursor_x -= SEGMENT_PAD_X * 1.25;
        let pending_galley =
            painter_clipped.layout_no_wrap(status.pending_keys.clone(), mono_font, accent_fg);
        right_cursor_x -= pending_galley.size().x;
        if right_cursor_x > badge_rect.max.x + SEGMENT_PAD_X {
            painter_clipped.galley(
                egui::Pos2::new(right_cursor_x, center_y - pending_galley.size().y * 0.5),
                pending_galley,
                accent_fg,
            );
        }
    }

    // 4. Left-middle: filename + dirty dot.
    let file_area_min_x = badge_rect.max.x + 10.0;
    let file_area_max_x = (right_cursor_x - SEGMENT_PAD_X).max(file_area_min_x);
    if file_area_max_x > file_area_min_x {
        let file_clip = egui::Rect::from_min_max(
            egui::Pos2::new(file_area_min_x, rect.min.y),
            egui::Pos2::new(file_area_max_x, rect.max.y),
        );
        let file_painter = painter_clipped.with_clip_rect(file_clip);
        let file_galley =
            file_painter.layout_no_wrap(status.file_name.clone(), ui_font, fg);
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

    (action, ai_action, hovering_clickable)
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
    fn ai_assist_status_formats_all_four_states() {
        assert_eq!(AiAssistStatus::CopilotReady.pill_label(), "Copilot");
        assert_eq!(AiAssistStatus::LocalCli("agy").pill_label(), "AI: agy");
        assert_eq!(AiAssistStatus::Thinking("agy").pill_label(), "Thinking…");
        assert_eq!(AiAssistStatus::Off.pill_label(), "AI: Off");

        assert_eq!(
            AiAssistStatus::from_parts(true, Some("agy"), true),
            AiAssistStatus::Thinking("agy")
        );
        assert_eq!(
            AiAssistStatus::from_parts(true, Some("agy"), false),
            AiAssistStatus::CopilotReady
        );
        assert_eq!(
            AiAssistStatus::from_parts(false, Some("opencode"), false),
            AiAssistStatus::LocalCli("opencode")
        );
        assert_eq!(
            AiAssistStatus::from_parts(false, None, false),
            AiAssistStatus::Off
        );
    }

    #[test]
    fn paint_statusline_with_ai_renders_dark_light_and_handles_ai_pill_clicks() {
        let status = sample_status(Mode::Normal, 10, 100, true);
        let states = [
            AiAssistStatus::CopilotReady,
            AiAssistStatus::LocalCli("agy"),
            AiAssistStatus::Thinking("agy"),
            AiAssistStatus::Off,
        ];

        for theme in [Theme::macos_dark(), Theme::macos_light()] {
            let ctx = egui::Context::default();
            let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::new(980.0, 26.0));
            for ai_state in states {
                let output = ctx.run(egui::RawInput::default(), |ctx| {
                    let painter = ctx.layer_painter(egui::LayerId::background());
                    let _ = paint_statusline_with_ai(
                        &painter,
                        rect,
                        &status,
                        &theme,
                        14.0,
                        false,
                        true,
                        4,
                        true,
                        ai_state,
                        None,
                        None,
                        None,
                    );
                });
                assert!(!output.shapes.is_empty());
            }

            // Probe across the right half of the bar to hit the AI Assist pill with primary & secondary click.
            let mut got_open = false;
            let mut got_toggle = false;
            for step in 0..80 {
                let probe = egui::Pos2::new(420.0 + step as f32 * 6.0, 13.0);
                let _ = ctx.run(egui::RawInput::default(), |ctx| {
                    let painter = ctx.layer_painter(egui::LayerId::background());
                    let (_, ai_act, _) = paint_statusline_with_ai(
                        &painter,
                        rect,
                        &status,
                        &theme,
                        14.0,
                        false,
                        true,
                        4,
                        true,
                        AiAssistStatus::LocalCli("agy"),
                        Some(probe),
                        Some(probe),
                        None,
                    );
                    if ai_act == Some(StatusBarAiAction::OpenCodeAssist) {
                        got_open = true;
                    }
                    let (_, ai_act_sec, _) = paint_statusline_with_ai(
                        &painter,
                        rect,
                        &status,
                        &theme,
                        14.0,
                        false,
                        true,
                        4,
                        true,
                        AiAssistStatus::LocalCli("agy"),
                        Some(probe),
                        None,
                        Some(probe),
                    );
                    if ai_act_sec == Some(StatusBarAiAction::ToggleInlineAssist) {
                        got_toggle = true;
                    }
                });
            }
            assert!(got_open, "expected primary click on AI Assist pill to open Code Assist");
            assert!(
                got_toggle,
                "expected secondary click on AI Assist pill to toggle inline assist"
            );
        }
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
