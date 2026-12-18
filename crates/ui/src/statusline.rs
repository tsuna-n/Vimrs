//! Statusline painter (mode badge, filename, dirty indicator, line:col, filetype, pending keys).

use vimrs::config::{Color, Theme};
use vimrs::modal::Mode;
use vimrs::StatusInfo;

use crate::grid::{snap_rect_to_pixels, snap_to_pixel, to_color32};
use crate::icons::paint_sparkle_icon;
use crate::ui_theme::{blend_color, truncate_text_to_width, with_alpha, AiPalette};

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
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StatusBarAction {
    /// No click occurred on an interactive status bar control.
    #[default]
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

/// Visual inputs and pointer state passed to interactive statusline painters.
#[derive(Clone, Copy, Debug)]
pub struct StatusLineView<'a> {
    /// Active editor statusline metadata (mode, file, dirty flag, position, filetype).
    pub status: &'a StatusInfo,
    /// Active Vimrs color theme.
    pub theme: &'a Theme,
    /// Base editor font size in logical points.
    pub font_size: f32,
    /// Whether soft line wrapping is enabled.
    pub wrap_enabled: bool,
    /// Whether Neovim modal editing is enabled (`false` = Standard coding mode).
    pub vim_mode: bool,
    /// Tab width in cells.
    pub tabstop: usize,
    /// Whether `<Tab>` inserts spaces.
    pub expandtab: bool,
    /// Current pointer hover position, if inside the window.
    pub hover_pos: Option<egui::Pos2>,
    /// Primary (left) click position on this frame, if pressed.
    pub primary_click: Option<egui::Pos2>,
    /// Secondary (right) click position on this frame, if pressed.
    pub secondary_click: Option<egui::Pos2>,
}

/// Output returned by [`paint_statusline_with_ai`]: core status action, AI pill action,
/// pointer hover flag, and optional hover tooltip text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StatusLineResponse {
    /// Core editor status bar action (`ToggleWrap`, `ToggleVimMode`, etc.).
    pub action: StatusBarAction,
    /// Optional AI Assist pill action (`OpenCodeAssist` or `ToggleInlineAssist`).
    pub ai_action: Option<StatusBarAiAction>,
    /// Whether the pointer is hovering an interactive status bar pill.
    pub hovering_clickable: bool,
    /// Optional hover tooltip text for the hovered status bar pill.
    pub tooltip: Option<&'static str>,
}

/// Hover tooltip displayed for the unified status bar AI Assist pill.
pub const AI_PILL_TOOLTIP: &str = "Click: Code Assist (Ctrl+K) · Right-click: Toggle Inline AI";

#[derive(Clone, Copy)]
enum AiPillConfig<'a> {
    LegacyCopilot { label: &'a str, active: bool },
    Unified(AiAssistStatus<'a>),
}

/// Paints the Vimrs workbench statusline inside `rect`.
pub fn paint_statusline(
    painter: &egui::Painter,
    rect: egui::Rect,
    status: &StatusInfo,
    theme: &Theme,
    font_size: f32,
) {
    let view = StatusLineView {
        status,
        theme,
        font_size,
        wrap_enabled: false,
        vim_mode: true,
        tabstop: 4,
        expandtab: true,
        hover_pos: None,
        primary_click: None,
        secondary_click: None,
    };
    let _ = paint_statusline_interactive(painter, rect, &view, "Copilot: Off", false);
}

/// Paints the workbench statusline with clickable interactive controls (`Mode`, `Copilot`, `Wrap`).
///
/// Returns `(action, hovering_clickable)` so the caller can update pointer cursor state.
#[must_use]
pub fn paint_statusline_interactive(
    painter: &egui::Painter,
    rect: egui::Rect,
    view: &StatusLineView<'_>,
    copilot_label: &str,
    copilot_active: bool,
) -> (StatusBarAction, bool) {
    let resp = paint_statusline_core(
        painter,
        rect,
        view,
        AiPillConfig::LegacyCopilot {
            label: copilot_label,
            active: copilot_active,
        },
    );
    (resp.action, resp.hovering_clickable)
}

/// Paints the workbench statusline with the unified **AI Assist** indicator
/// (`Copilot` / `AI: <provider>` / `Thinking…` / `AI: Off`).
///
/// Primary-clicking the AI Assist pill emits [`StatusBarAiAction::OpenCodeAssist`];
/// secondary-clicking (right-click) emits [`StatusBarAiAction::ToggleInlineAssist`].
#[must_use]
pub fn paint_statusline_with_ai(
    painter: &egui::Painter,
    rect: egui::Rect,
    view: &StatusLineView<'_>,
    ai_status: AiAssistStatus<'_>,
) -> StatusLineResponse {
    paint_statusline_core(painter, rect, view, AiPillConfig::Unified(ai_status))
}

fn paint_statusline_core(
    painter: &egui::Painter,
    rect: egui::Rect,
    view: &StatusLineView<'_>,
    ai_pill: AiPillConfig<'_>,
) -> StatusLineResponse {
    let status = view.status;
    let theme = view.theme;
    let palette = AiPalette::from_theme(theme);
    let painter_clipped = painter.with_clip_rect(rect);
    let ui_size = (view.font_size - 1.5).clamp(11.0, 14.0);
    let ui_font = egui::FontId::proportional(ui_size);
    let mono_font = egui::FontId::monospace((ui_size - 0.5).max(10.5));
    let badge_font = egui::FontId::proportional((ui_size - 1.0).max(10.0));
    let center_y = rect.center().y;
    let ppp = painter_clipped.pixels_per_point().max(1.0);

    let bg = to_color32(theme.ui.statusline_bg);
    let fg = palette.text_primary;
    let accent_fg = palette.accent_fg;
    let muted_fg = palette.text_muted;

    let mut action = StatusBarAction::None;
    let mut ai_action = None;
    let mut hovering_clickable = false;
    let mut tooltip: Option<&'static str> = None;

    // 1. Background bar + hairline top border.
    painter_clipped.rect_filled(rect, egui::CornerRadius::ZERO, bg);
    let top_y = snap_to_pixel(rect.min.y, ppp);
    painter_clipped.hline(
        rect.x_range(),
        top_y,
        egui::Stroke::new(1.0_f32 / ppp, palette.border),
    );

    // 2. Left side: flush flat IDE mode block (sharp, unmistakable, clickable to toggle Vim ⇄ Standard).
    let (badge_color, mode_label) = if view.vim_mode || matches!(status.mode, Mode::CommandLine(_))
    {
        (
            mode_badge_color(status.mode, theme),
            status.mode.display_name(),
        )
    } else {
        (theme.ui.statusline_mode_normal, "STANDARD")
    };
    let badge_fg = contrasting_badge_fg(badge_color, theme);
    let mode_galley = painter_clipped.layout_no_wrap(mode_label.to_owned(), badge_font, badge_fg);
    let badge_w = mode_galley.size().x + SEGMENT_PAD_X * 2.25;
    let badge_rect = snap_rect_to_pixels(
        egui::Rect::from_min_size(
            egui::Pos2::new(rect.min.x, rect.min.y + 1.0 / ppp),
            egui::Vec2::new(
                badge_w.min(rect.width().max(0.0)),
                (rect.height() - 1.0 / ppp).max(0.0),
            ),
        ),
        ppp,
    );
    let badge_hovered = view.hover_pos.is_some_and(|p| badge_rect.contains(p));
    painter_clipped.rect_filled(
        badge_rect,
        egui::CornerRadius::ZERO,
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
        tooltip = Some("Click to switch Vim ⇄ Standard mode (Ctrl+Shift+V)");
    }
    if view.primary_click.is_some_and(|p| badge_rect.contains(p)) {
        action = StatusBarAction::ToggleVimMode;
    }

    // 3. Right-to-left segments: position · filetype | Spaces/Tabs | Vim | AI Assist | Wrap | pending keys.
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
    let ft_galley = painter_clipped.layout_no_wrap(status.filetype.to_owned(), ui_font.clone(), fg);
    right_cursor_x -= ft_galley.size().x;
    painter_clipped.galley(
        egui::Pos2::new(right_cursor_x, center_y - ft_galley.size().y * 0.5),
        ft_galley,
        fg,
    );

    right_cursor_x -= SEGMENT_PAD_X;
    let indent_label = if view.expandtab {
        format!("Spaces: {}", view.tabstop)
    } else {
        format!("Tabs: {}", view.tabstop)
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
    let vim_label = if view.vim_mode { "Vim: On" } else { "Vim: Off" };
    let vim_color = if view.vim_mode { accent_fg } else { muted_fg };
    let vim_galley =
        painter_clipped.layout_no_wrap(vim_label.to_owned(), ui_font.clone(), vim_color);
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
        let vim_hovered = view.hover_pos.is_some_and(|p| vim_rect.contains(p));
        if view.vim_mode {
            painter_clipped.rect_filled(
                vim_rect,
                egui::CornerRadius::same(4),
                palette.pill_active_bg,
            );
            painter_clipped.rect_stroke(
                vim_rect,
                egui::CornerRadius::same(4),
                egui::Stroke::new(1.0 / ppp, with_alpha(palette.accent, 0x66)),
                egui::StrokeKind::Inside,
            );
        } else if vim_hovered {
            painter_clipped.rect_filled(vim_rect, egui::CornerRadius::same(4), palette.hover_bg);
        }
        painter_clipped.galley(
            egui::Pos2::new(vim_rect.min.x + 6.0, center_y - vim_galley.size().y * 0.5),
            vim_galley,
            vim_color,
        );
        if vim_hovered {
            hovering_clickable = true;
            tooltip = Some("Toggle Vim modal editing (:set vim)");
        }
        if view.primary_click.is_some_and(|p| vim_rect.contains(p)) {
            action = StatusBarAction::ToggleVimMode;
        }
    }

    // Unified AI Assist / legacy Copilot status pill.
    right_cursor_x -= SEGMENT_PAD_X;
    let (ai_label, ai_fg, ai_fill) = match ai_pill {
        AiPillConfig::LegacyCopilot { label, active } => {
            let fg_col = if active {
                palette.success
            } else {
                palette.text_muted
            };
            let fill = active.then(|| {
                blend_color(
                    palette.surface_bg,
                    fg_col,
                    if palette.is_light { 0.12 } else { 0.16 },
                )
            });
            (label.to_owned(), fg_col, fill)
        }
        AiPillConfig::Unified(ai_status) => {
            let (fg_col, fill) = match ai_status {
                AiAssistStatus::CopilotReady => (
                    palette.success,
                    Some(blend_color(
                        palette.surface_bg,
                        palette.success,
                        if palette.is_light { 0.12 } else { 0.16 },
                    )),
                ),
                AiAssistStatus::LocalCli(_) => (palette.accent_fg, Some(palette.accent_soft)),
                AiAssistStatus::Thinking(_) => (
                    palette.warning,
                    Some(blend_color(
                        palette.surface_bg,
                        palette.warning,
                        if palette.is_light { 0.14 } else { 0.18 },
                    )),
                ),
                AiAssistStatus::Off => (palette.text_muted, None),
            };
            (ai_status.pill_label(), fg_col, fill)
        }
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
        let ai_hovered = view.hover_pos.is_some_and(|p| ai_rect.contains(p));
        if let Some(fill) = ai_fill {
            painter_clipped.rect_filled(
                ai_rect,
                egui::CornerRadius::same(4),
                if ai_hovered {
                    blend_color(
                        palette.surface_bg,
                        ai_fg,
                        if palette.is_light { 0.18 } else { 0.24 },
                    )
                } else {
                    fill
                },
            );
            painter_clipped.rect_stroke(
                ai_rect,
                egui::CornerRadius::same(4),
                egui::Stroke::new(1.0 / ppp, with_alpha(ai_fg, 0x55)),
                egui::StrokeKind::Inside,
            );
        } else if ai_hovered {
            painter_clipped.rect_filled(ai_rect, egui::CornerRadius::same(4), palette.hover_bg);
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
            if matches!(ai_pill, AiPillConfig::Unified(_)) {
                tooltip = Some(AI_PILL_TOOLTIP);
            }
        }
        match ai_pill {
            AiPillConfig::LegacyCopilot { .. } => {
                if view.primary_click.is_some_and(|p| ai_rect.contains(p)) {
                    action = StatusBarAction::ToggleCopilot;
                }
            }
            AiPillConfig::Unified(_) => {
                if view.primary_click.is_some_and(|p| ai_rect.contains(p)) {
                    ai_action = Some(StatusBarAiAction::OpenCodeAssist);
                } else if view.secondary_click.is_some_and(|p| ai_rect.contains(p)) {
                    ai_action = Some(StatusBarAiAction::ToggleInlineAssist);
                }
            }
        }
    }

    // Wrap pill.
    right_cursor_x -= SEGMENT_PAD_X + 2.0;
    let wrap_label = if view.wrap_enabled {
        "Wrap: On"
    } else {
        "Wrap"
    };
    let wrap_color = if view.wrap_enabled {
        accent_fg
    } else {
        muted_fg
    };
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
        let wrap_hovered = view.hover_pos.is_some_and(|p| wrap_rect.contains(p));
        if view.wrap_enabled {
            painter_clipped.rect_filled(
                wrap_rect,
                egui::CornerRadius::same(4),
                palette.pill_active_bg,
            );
            painter_clipped.rect_stroke(
                wrap_rect,
                egui::CornerRadius::same(4),
                egui::Stroke::new(1.0 / ppp, with_alpha(palette.accent, 0x66)),
                egui::StrokeKind::Inside,
            );
        } else if wrap_hovered {
            painter_clipped.rect_filled(wrap_rect, egui::CornerRadius::same(4), palette.hover_bg);
        }
        painter_clipped.galley(
            egui::Pos2::new(wrap_rect.min.x + 6.0, center_y - wrap_galley.size().y * 0.5),
            wrap_galley,
            wrap_color,
        );
        if wrap_hovered {
            hovering_clickable = true;
            tooltip = Some("Toggle soft word wrap (:set wrap)");
        }
        if view.primary_click.is_some_and(|p| wrap_rect.contains(p)) {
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

    // 4. Left-middle: ellipsis-truncated filename + dirty dot.
    let file_area_min_x = badge_rect.max.x + 10.0;
    let file_area_max_x = (right_cursor_x - SEGMENT_PAD_X).max(file_area_min_x);
    if file_area_max_x > file_area_min_x {
        let file_clip = egui::Rect::from_min_max(
            egui::Pos2::new(file_area_min_x, rect.min.y),
            egui::Pos2::new(file_area_max_x, rect.max.y),
        );
        let file_painter = painter_clipped.with_clip_rect(file_clip);
        let dirty_reserve = if status.is_dirty { 16.0 } else { 0.0 };
        let max_name_w = (file_clip.width() - dirty_reserve).max(0.0);
        let display_name =
            truncate_text_to_width(&file_painter, &status.file_name, &ui_font, max_name_w);
        let file_galley = file_painter.layout_no_wrap(display_name, ui_font, fg);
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

    StatusLineResponse {
        action,
        ai_action,
        hovering_clickable,
        tooltip,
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
                    let view = StatusLineView {
                        status: &status,
                        theme: &theme,
                        font_size: 14.0,
                        wrap_enabled: false,
                        vim_mode: true,
                        tabstop: 4,
                        expandtab: true,
                        hover_pos: None,
                        primary_click: None,
                        secondary_click: None,
                    };
                    let _ = paint_statusline_with_ai(&painter, rect, &view, ai_state);
                });
                assert!(!output.shapes.is_empty());
            }

            // Probe across the right half of the bar to hit the AI Assist pill with primary,
            // secondary click, and hover tooltip.
            let mut got_open = false;
            let mut got_toggle = false;
            let mut got_tooltip = false;
            for step in 0..80 {
                let probe = egui::Pos2::new(420.0 + step as f32 * 6.0, 13.0);
                let _ = ctx.run(egui::RawInput::default(), |ctx| {
                    let painter = ctx.layer_painter(egui::LayerId::background());
                    let primary_view = StatusLineView {
                        status: &status,
                        theme: &theme,
                        font_size: 14.0,
                        wrap_enabled: false,
                        vim_mode: true,
                        tabstop: 4,
                        expandtab: true,
                        hover_pos: Some(probe),
                        primary_click: Some(probe),
                        secondary_click: None,
                    };
                    let resp_prim = paint_statusline_with_ai(
                        &painter,
                        rect,
                        &primary_view,
                        AiAssistStatus::LocalCli("agy"),
                    );
                    if resp_prim.ai_action == Some(StatusBarAiAction::OpenCodeAssist) {
                        got_open = true;
                        if resp_prim.tooltip == Some(AI_PILL_TOOLTIP) {
                            got_tooltip = true;
                        }
                    }
                    let sec_view = StatusLineView {
                        primary_click: None,
                        secondary_click: Some(probe),
                        ..primary_view
                    };
                    let resp_sec = paint_statusline_with_ai(
                        &painter,
                        rect,
                        &sec_view,
                        AiAssistStatus::LocalCli("agy"),
                    );
                    if resp_sec.ai_action == Some(StatusBarAiAction::ToggleInlineAssist) {
                        got_toggle = true;
                    }
                });
            }
            assert!(
                got_open,
                "expected primary click on AI Assist pill to open Code Assist"
            );
            assert!(
                got_toggle,
                "expected secondary click on AI Assist pill to toggle inline assist"
            );
            assert!(
                got_tooltip,
                "expected hovering AI Assist pill to return AI_PILL_TOOLTIP"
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

    #[test]
    fn statusline_mode_badge_exposes_hover_tooltip_and_toggle_action() {
        let ctx = egui::Context::default();
        let theme = Theme::macos_dark();
        let status = sample_status(Mode::Normal, 4, 42, true);
        let mut resp = StatusLineResponse::default();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            let painter = ctx.layer_painter(egui::LayerId::background());
            let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::new(960.0, 26.0));
            let badge_probe = egui::Pos2::new(26.0, 13.0);
            let view = StatusLineView {
                status: &status,
                theme: &theme,
                font_size: 14.0,
                wrap_enabled: true,
                vim_mode: true,
                tabstop: 4,
                expandtab: true,
                hover_pos: Some(badge_probe),
                primary_click: Some(badge_probe),
                secondary_click: None,
            };
            resp = paint_statusline_with_ai(&painter, rect, &view, AiAssistStatus::CopilotReady);
        });
        assert_eq!(resp.action, StatusBarAction::ToggleVimMode);
        assert!(resp.hovering_clickable);
        assert!(resp.tooltip.is_some());
    }
}
