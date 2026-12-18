//! Slim left workbench Activity Rail for fast, uncluttered access to workspace panels and tools.
//!
//! Painted directly via `egui::Painter` with zero widget allocation overhead.

use egui::{CornerRadius, Pos2, Rect, Stroke, Vec2};
use vimrs::config::Theme;

use crate::grid::{snap_rect_to_pixels, snap_to_pixel};
use crate::icons::{
    paint_command_icon, paint_extensions_icon, paint_help_icon, paint_search_icon,
    paint_settings_icon, paint_sidebar_icon, paint_split_icon, paint_theme_icon,
};
use crate::ui_theme::{blend_color, AiPalette};

/// Width of the left vertical workbench activity rail in logical pixels.
pub const ACTIVITY_BAR_WIDTH: f32 = 44.0;

/// Interactive action emitted by [`paint_activity_bar`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ActivityBarAction {
    /// No activity rail button was clicked this frame.
    #[default]
    None,
    /// Toggle the collapsible file explorer sidebar (`F2`).
    ToggleSidebar,
    /// Open incremental file search (`Ctrl+F` / `/`).
    OpenSearch,
    /// Split the active editor pane vertically.
    SplitVertical,
    /// Open the command palette (`Ctrl+Shift+P` / `:`).
    OpenCommandPalette,
    /// Toggle the Extensions & VS Code Themes sheet (`Ctrl+Shift+X`).
    ToggleExtensions,
    /// Toggle between Dark and Light themes.
    ToggleTheme,
    /// Toggle the Settings panel (`Ctrl+,`).
    ToggleSettings,
    /// Toggle the keyboard shortcuts overlay (`F1`).
    ToggleHelp,
}

/// Visual and pointer input passed to [`paint_activity_bar`].
#[derive(Clone, Copy, Debug, Default)]
pub struct ActivityBarInput {
    /// Current pointer hover position, if inside the window.
    pub hover_pos: Option<Pos2>,
    /// Primary click position on this frame, if pressed.
    pub primary_click: Option<Pos2>,
    /// Whether the file explorer sidebar is currently open.
    pub sidebar_open: bool,
    /// Whether the command/search bar is currently open.
    pub cmdline_active: bool,
    /// Whether the Extensions sheet is currently open.
    pub extensions_open: bool,
    /// Whether the Settings sheet is currently open.
    pub settings_open: bool,
    /// Whether the Shortcuts sheet is currently open.
    pub help_open: bool,
    /// Number of currently open editor panes (`> 1` indicates active split view).
    pub split_pane_count: usize,
}

/// Output from [`paint_activity_bar`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ActivityBarResponse {
    /// Action triggered by clicking a rail button.
    pub action: ActivityBarAction,
    /// Whether the pointer is hovering an interactive button.
    pub hovering_clickable: bool,
    /// Hover tooltip text for the hovered rail item.
    pub tooltip: Option<&'static str>,
}

/// Paints the slim left workbench Activity Rail inside `rect`.
#[must_use]
pub fn paint_activity_bar(
    painter: &egui::Painter,
    rect: Rect,
    theme: &Theme,
    input: ActivityBarInput,
) -> ActivityBarResponse {
    if rect.width() < 24.0 || rect.height() < 64.0 {
        return ActivityBarResponse::default();
    }

    let painter = painter.with_clip_rect(rect);
    let ppp = painter.pixels_per_point().max(1.0);
    let is_light = theme.is_light();
    let palette = AiPalette::from_theme(theme);

    // Subtle recessed rail surface distinct from both sidebar and editor canvas.
    let rail_bg = if is_light {
        blend_color(palette.surface_bg, egui::Color32::BLACK, 0.03)
    } else {
        blend_color(palette.surface_bg, egui::Color32::BLACK, 0.14)
    };
    painter.rect_filled(rect, CornerRadius::ZERO, rail_bg);

    let right_x = snap_to_pixel(rect.max.x - 1.0 / ppp, ppp);
    painter.vline(right_x, rect.y_range(), Stroke::new(1.0 / ppp, palette.border));

    let mut action = ActivityBarAction::None;
    let mut hovering_clickable = false;
    let mut tooltip: Option<&'static str> = None;

    let btn_size = 32.0;
    let btn_gap = 6.0;
    let center_x = rect.center().x;

    let top_items: [(ActivityBarAction, &'static str, bool); 5] = [
        (
            ActivityBarAction::ToggleSidebar,
            "Files Explorer (F2)",
            input.sidebar_open,
        ),
        (
            ActivityBarAction::OpenSearch,
            "Find in File (Ctrl+F)",
            false,
        ),
        (
            ActivityBarAction::SplitVertical,
            if input.split_pane_count > 1 {
                "Split Pane Vertically (Ctrl+\\ · Close with × or Ctrl+W)"
            } else {
                "Split Pane Vertically (Ctrl+\\)"
            },
            input.split_pane_count > 1,
        ),
        (
            ActivityBarAction::OpenCommandPalette,
            "Command Palette (Ctrl+Shift+P)",
            input.cmdline_active,
        ),
        (
            ActivityBarAction::ToggleExtensions,
            "Themes & Extensions (Ctrl+Shift+X)",
            input.extensions_open,
        ),
    ];

    let bottom_items: [(ActivityBarAction, &'static str, bool); 3] = [
        (
            ActivityBarAction::ToggleTheme,
            if is_light {
                "Switch to Dark Theme"
            } else {
                "Switch to Light Theme"
            },
            false,
        ),
        (
            ActivityBarAction::ToggleSettings,
            "Settings (Ctrl+,)",
            input.settings_open,
        ),
        (
            ActivityBarAction::ToggleHelp,
            "Keyboard Shortcuts (F1)",
            input.help_open,
        ),
    ];

    let mut draw_item = |y: f32, item_action: ActivityBarAction, tip: &'static str, active: bool| {
        let btn_rect = snap_rect_to_pixels(
            Rect::from_center_size(Pos2::new(center_x, y), Vec2::splat(btn_size)),
            ppp,
        );
        let hovered = input.hover_pos.is_some_and(|p| btn_rect.contains(p));

        if active {
            painter.rect_filled(btn_rect, CornerRadius::same(6), palette.pill_active_bg);
            // Crisp 2.5px left accent rail indicator.
            let bar_rect = snap_rect_to_pixels(
                Rect::from_min_size(
                    Pos2::new(rect.min.x, btn_rect.min.y + 6.0),
                    Vec2::new(2.5, (btn_rect.height() - 12.0).max(8.0)),
                ),
                ppp,
            );
            painter.rect_filled(bar_rect, CornerRadius::same(1), palette.accent);
        } else if hovered {
            painter.rect_filled(btn_rect, CornerRadius::same(6), palette.hover_bg);
        }

        let icon_color = if active {
            palette.accent_fg
        } else if hovered {
            palette.text_primary
        } else {
            palette.text_muted
        };

        match item_action {
            ActivityBarAction::ToggleSidebar => paint_sidebar_icon(&painter, btn_rect, icon_color),
            ActivityBarAction::OpenSearch => paint_search_icon(&painter, btn_rect, icon_color),
            ActivityBarAction::SplitVertical => paint_split_icon(&painter, btn_rect, icon_color),
            ActivityBarAction::OpenCommandPalette => {
                paint_command_icon(&painter, btn_rect, icon_color)
            }
            ActivityBarAction::ToggleExtensions => {
                paint_extensions_icon(&painter, btn_rect, icon_color)
            }
            ActivityBarAction::ToggleTheme => {
                paint_theme_icon(&painter, btn_rect, icon_color, is_light)
            }
            ActivityBarAction::ToggleSettings => {
                paint_settings_icon(&painter, btn_rect, icon_color)
            }
            ActivityBarAction::ToggleHelp => paint_help_icon(&painter, btn_rect, icon_color),
            ActivityBarAction::None => {}
        }

        if hovered {
            hovering_clickable = true;
            tooltip = Some(tip);
        }
        if input.primary_click.is_some_and(|p| btn_rect.contains(p)) {
            action = item_action;
        }
    };

    // Paint top workspace cluster.
    let mut y = rect.min.y + 8.0 + btn_size * 0.5;
    let bottom_reserved = bottom_items.len() as f32 * (btn_size + btn_gap) + 12.0;
    let top_limit = rect.max.y - bottom_reserved;
    for (item_action, tip, active) in top_items {
        if y + btn_size * 0.5 <= top_limit {
            draw_item(y, item_action, tip, active);
            y += btn_size + btn_gap;
        }
    }

    // Paint bottom utility cluster (bottom-to-top, rendered in logical order).
    let mut by = rect.max.y - 8.0 - btn_size * 0.5;
    for (item_action, tip, active) in bottom_items.into_iter().rev() {
        if by - btn_size * 0.5 >= rect.min.y + 8.0 {
            draw_item(by, item_action, tip, active);
            by -= btn_size + btn_gap;
        }
    }

    ActivityBarResponse {
        action,
        hovering_clickable,
        tooltip,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activity_bar_renders_and_handles_sidebar_and_settings_clicks() {
        let rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(ACTIVITY_BAR_WIDTH, 600.0));
        for theme in [Theme::vimrs_dark(), Theme::vimrs_light()] {
            let ctx = egui::Context::default();
            let mut resp = ActivityBarResponse::default();
            let click_files = Pos2::new(ACTIVITY_BAR_WIDTH * 0.5, 24.0);
            let _ = ctx.run(egui::RawInput::default(), |ctx| {
                let painter = ctx.layer_painter(egui::LayerId::background());
                resp = paint_activity_bar(
                    &painter,
                    rect,
                    &theme,
                    ActivityBarInput {
                        hover_pos: Some(click_files),
                        primary_click: Some(click_files),
                        sidebar_open: true,
                        ..Default::default()
                    },
                );
            });
            assert_eq!(resp.action, ActivityBarAction::ToggleSidebar);
            assert!(resp.hovering_clickable);
            assert!(resp.tooltip.is_some());
        }
    }
}
