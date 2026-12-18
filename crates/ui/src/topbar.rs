//! Modern Vimrs workbench header bar: brand emblem, connected flat IDE buffer tabs,
//! labeled primary actions (`Save`, `Run`, `AI`), and crisp monochrome window controls.
//!
//! Painted directly via `egui::Painter` for zero layout-widget overhead and minimal RAM usage.

use egui::{Color32, CornerRadius, FontId, Pos2, Rect, Stroke, StrokeKind, Vec2};
use vimrs::config::Theme;
use vimrs::core::BufferId;

use crate::activity_bar::ACTIVITY_BAR_WIDTH;
use crate::grid::{snap_rect_to_pixels, snap_to_pixel, to_color32};
use crate::icons::{
    file_extension_accent, paint_close_icon, paint_play_icon, paint_plus_icon, paint_save_icon,
    paint_sparkle_icon, paint_vimrs_logo, paint_window_close_icon, paint_window_maximize_icon,
    paint_window_minimize_icon,
};
use crate::ui_theme::{blend_color, truncate_text_to_width, with_alpha, AiPalette};

/// Height of the workbench top tab bar in logical pixels.
pub const TOPBAR_HEIGHT: f32 = 38.0;

/// Width of each right-aligned monochrome desktop window control (`─`, `□`, `×`).
const WIN_CTRL_WIDTH: f32 = 38.0;
/// Gap between adjacent primary action pills.
const ACTION_GAP: f32 = 6.0;

/// Lightweight descriptor for a buffer tab rendered in the top bar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TabItem {
    /// Buffer identifier associated with this tab.
    pub id: BufferId,
    /// Short display title (file basename or `Untitled`).
    pub title: String,
    /// Whether this buffer is currently shown in the active window.
    pub is_active: bool,
    /// Whether this buffer has unsaved edits.
    pub is_dirty: bool,
}

/// Interactive action emitted by [`paint_topbar`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TopBarAction {
    /// No user action occurred in the top bar this frame.
    None,
    /// Close the application window.
    CloseWindow,
    /// Minimize the application window.
    MinimizeWindow,
    /// Toggle maximized/zoomed window state.
    ToggleMaximize,
    /// Begin OS window drag from the empty titlebar region.
    StartDrag,
    /// Toggle the collapsible file explorer sidebar.
    ToggleSidebar,
    /// Switch active window to `BufferId`.
    FocusBuffer(BufferId),
    /// Close `BufferId`.
    CloseBuffer(BufferId),
    /// Open a fresh untitled scratch buffer.
    NewBuffer,
    /// Open incremental search prompt (`/`).
    OpenSearch,
    /// Split the active pane vertically.
    SplitVertical,
    /// Save the active buffer (`:w`).
    Save,
    /// Save and run the active source file (`:Runcode`).
    Runcode,
    /// Toggle between Dark and Light themes.
    ToggleTheme,
    /// Toggle the VS Code / Open VSX Extensions panel.
    ToggleExtensions,
    /// Toggle the Settings panel.
    ToggleSettings,
    /// Toggle the floating shortcuts cheat-sheet HUD.
    ToggleHelp,
    /// Open or toggle the floating AI Code Assist palette (`Ctrl+K`).
    OpenCodeAssist,
}

/// Pointer/click state passed to [`paint_topbar`] for hover feedback and click handling.
#[derive(Clone, Copy, Debug, Default)]
pub struct TopBarInput {
    /// Current pointer hover position, if inside the window.
    pub hover_pos: Option<Pos2>,
    /// Primary click position on this frame, if pressed.
    pub primary_click: Option<Pos2>,
    /// Secondary (right-click) pointer position on this frame, if pressed.
    pub secondary_click: Option<Pos2>,
    /// Middle-click position on this frame, if pressed.
    pub middle_click: Option<Pos2>,
    /// Double-click position on this frame, if triggered.
    pub double_click: Option<Pos2>,
    /// Whether primary pointer button just started dragging.
    pub primary_pressed_pos: Option<Pos2>,
    /// Whether the native window currently has OS focus.
    pub window_focused: bool,
    /// Whether the window is currently maximized.
    pub is_maximized: bool,
    /// Whether the file sidebar is currently open.
    pub sidebar_open: bool,
    /// Whether the active buffer has unsaved changes.
    pub active_dirty: bool,
    /// Whether the shortcuts HUD is currently open.
    pub help_open: bool,
    /// Whether the Extensions marketplace panel is currently open.
    pub extensions_open: bool,
    /// Whether the Settings panel is currently open.
    pub settings_open: bool,
    /// Whether the floating AI Code Assist palette (`Ctrl+K`) is currently open.
    pub code_assist_open: bool,
}

/// Output from [`paint_topbar`]: action, pointer cursor hint, and optional hover tooltip.
#[derive(Clone, Debug, PartialEq)]
pub struct TopBarResponse {
    /// Semantic action triggered by a click/drag in the top bar.
    pub action: TopBarAction,
    /// Whether the pointer is hovering an interactive button or tab.
    pub hovering_clickable: bool,
    /// Optional short tooltip string for the currently hovered control.
    pub tooltip: Option<&'static str>,
}

/// Paints the modern Vimrs workbench top bar: brand mark, connected flat IDE buffer tabs,
/// compact labeled primary actions (`Save`, `Run`, `AI`), and right-side window controls.
#[must_use]
pub fn paint_topbar(
    painter: &egui::Painter,
    rect: Rect,
    tabs: &[TabItem],
    theme: &Theme,
    input: TopBarInput,
) -> TopBarResponse {
    let painter = painter.with_clip_rect(rect);
    let ppp = painter.pixels_per_point().max(1.0);
    let is_light = theme.is_light();
    let palette = AiPalette::from_theme(theme);

    let editor_bg = to_color32(theme.ui.background);
    let bar_bg = if is_light {
        blend_color(palette.surface_bg, Color32::BLACK, 0.03)
    } else {
        blend_color(palette.surface_bg, Color32::BLACK, 0.14)
    };
    let border_col = palette.border;
    let fg = palette.text_primary;
    let secondary_fg = palette.text_secondary;
    let muted_fg = palette.text_muted;
    let accent = palette.accent;
    let accent_fg = palette.accent_fg;
    let hover_bg = palette.hover_bg;

    // 1. Recessed header background + crisp 1px bottom hairline.
    painter.rect_filled(rect, CornerRadius::ZERO, bar_bg);
    let bottom_y = snap_to_pixel(rect.max.y - 1.0 / ppp, ppp);
    painter.hline(rect.x_range(), bottom_y, Stroke::new(1.0 / ppp, border_col));

    let center_y = rect.center().y;
    let mut action = TopBarAction::None;
    let mut hovering_clickable = false;
    let mut tooltip: Option<&'static str> = None;

    // 2. Left Vimrs brand mark (aligned with the 44px left activity rail).
    let brand_w = ACTIVITY_BAR_WIDTH.min(rect.width() * 0.25);
    let brand_rect = snap_rect_to_pixels(
        Rect::from_min_size(rect.min, Vec2::new(brand_w, rect.height() - 1.0 / ppp)),
        ppp,
    );
    let brand_hovered = input.hover_pos.is_some_and(|p| brand_rect.contains(p));
    if brand_hovered {
        painter.rect_filled(brand_rect, CornerRadius::ZERO, hover_bg);
        hovering_clickable = true;
        tooltip = Some("Vimrs · Toggle Files Explorer (F2)");
    }
    paint_vimrs_logo(
        &painter,
        brand_rect.shrink(6.0),
        if input.window_focused || brand_hovered {
            accent
        } else {
            muted_fg
        },
        if input.window_focused || brand_hovered {
            fg
        } else {
            muted_fg
        },
    );
    if input.primary_click.is_some_and(|p| brand_rect.contains(p)) {
        action = TopBarAction::ToggleSidebar;
    }
    let brand_sep_x = snap_to_pixel(brand_rect.max.x - 1.0 / ppp, ppp);
    painter.vline(brand_sep_x, rect.y_range(), Stroke::new(1.0 / ppp, border_col));

    // 3. Far-right modern monochrome window controls (`─`, `□`, `×`).
    let win_controls = [
        (TopBarAction::CloseWindow, "Close Window", true),
        (
            TopBarAction::ToggleMaximize,
            if input.is_maximized {
                "Restore Window"
            } else {
                "Maximize Window"
            },
            false,
        ),
        (TopBarAction::MinimizeWindow, "Minimize", false),
    ];

    let mut right_x = rect.max.x;
    for (ctrl_action, tip, is_close) in win_controls {
        right_x -= WIN_CTRL_WIDTH;
        let ctrl_rect = snap_rect_to_pixels(
            Rect::from_min_size(
                Pos2::new(right_x, rect.min.y),
                Vec2::new(WIN_CTRL_WIDTH, rect.height() - 1.0 / ppp),
            ),
            ppp,
        );
        let hovered = input.hover_pos.is_some_and(|p| ctrl_rect.contains(p));
        if hovered {
            let fill = if is_close {
                Color32::from_rgb(0xE1, 0x1D, 0x48)
            } else {
                hover_bg
            };
            painter.rect_filled(ctrl_rect, CornerRadius::ZERO, fill);
            hovering_clickable = true;
            tooltip = Some(tip);
        }

        let icon_color = if hovered && is_close {
            Color32::WHITE
        } else if hovered {
            fg
        } else if input.window_focused {
            secondary_fg
        } else {
            muted_fg
        };

        match ctrl_action {
            TopBarAction::CloseWindow => paint_window_close_icon(&painter, ctrl_rect, icon_color),
            TopBarAction::ToggleMaximize => {
                paint_window_maximize_icon(&painter, ctrl_rect, icon_color, input.is_maximized);
            }
            TopBarAction::MinimizeWindow => {
                paint_window_minimize_icon(&painter, ctrl_rect, icon_color);
            }
            _ => {}
        }

        if input.primary_click.is_some_and(|p| ctrl_rect.contains(p)) {
            action = ctrl_action;
        }
    }

    // Subtle hairline separating window controls from primary editor actions.
    let win_sep_x = snap_to_pixel(right_x - 1.0 / ppp, ppp);
    painter.vline(
        win_sep_x,
        (rect.min.y + 8.0)..=(rect.max.y - 9.0),
        Stroke::new(1.0 / ppp, border_col),
    );
    right_x -= 10.0;

    // 4. Right primary action cluster: `AI` (Ctrl+K), `Run`, and `Save` (laid out right-to-left).
    //    Shows crisp icon + short label on desktop widths and compacts to icon-only on narrow views.
    let show_labels = rect.width() >= 760.0;
    let btn_h = 26.0;
    let label_font = FontId::proportional(11.5);

    #[derive(Clone, Copy)]
    struct ActionBtnSpec {
        action: TopBarAction,
        label: &'static str,
        tooltip: &'static str,
        toggled: bool,
        emphasized: bool,
    }

    let action_specs = [
        ActionBtnSpec {
            action: TopBarAction::OpenCodeAssist,
            label: "AI",
            tooltip: "AI Code Assist (Ctrl+K / :Assist)",
            toggled: input.code_assist_open,
            emphasized: false,
        },
        ActionBtnSpec {
            action: TopBarAction::Runcode,
            label: "Run",
            tooltip: "Run Active File (:Runcode)",
            toggled: false,
            emphasized: false,
        },
        ActionBtnSpec {
            action: TopBarAction::Save,
            label: "Save",
            tooltip: "Save File (Ctrl+S)",
            toggled: false,
            emphasized: input.active_dirty,
        },
    ];

    for spec in action_specs {
        let btn_w = if show_labels {
            let galley = painter.layout_no_wrap(spec.label.to_owned(), label_font.clone(), fg);
            (18.0 + galley.size().x + 14.0).max(52.0)
        } else {
            28.0
        };
        right_x -= btn_w;
        let btn_rect = snap_rect_to_pixels(
            Rect::from_min_size(
                Pos2::new(right_x, center_y - btn_h * 0.5),
                Vec2::new(btn_w, btn_h),
            ),
            ppp,
        );
        let hovered = input.hover_pos.is_some_and(|p| btn_rect.contains(p));

        let (fill, stroke_col, icon_col, text_col) = match spec.action {
            TopBarAction::OpenCodeAssist => {
                if spec.toggled {
                    (Some(palette.pill_active_bg), Some(accent), accent_fg, accent_fg)
                } else if hovered {
                    (
                        Some(palette.accent_soft),
                        Some(with_alpha(accent, 0x80)),
                        accent_fg,
                        accent_fg,
                    )
                } else {
                    (
                        Some(palette.pill_bg),
                        Some(border_col),
                        accent_fg,
                        secondary_fg,
                    )
                }
            }
            TopBarAction::Runcode => {
                let run_bg = blend_color(
                    palette.surface_bg,
                    palette.success,
                    if hovered {
                        if is_light { 0.18 } else { 0.24 }
                    } else if is_light {
                        0.10
                    } else {
                        0.14
                    },
                );
                (
                    Some(run_bg),
                    Some(with_alpha(palette.success, if hovered { 0x88 } else { 0x4C })),
                    palette.success,
                    if hovered { fg } else { palette.success },
                )
            }
            TopBarAction::Save => {
                if spec.emphasized {
                    (
                        Some(if hovered {
                            palette.pill_active_bg
                        } else {
                            palette.accent_soft
                        }),
                        Some(with_alpha(accent, 0x80)),
                        accent_fg,
                        accent_fg,
                    )
                } else if hovered {
                    (Some(hover_bg), Some(border_col), fg, fg)
                } else {
                    (None, None, secondary_fg, secondary_fg)
                }
            }
            _ => (None, None, secondary_fg, secondary_fg),
        };

        if let Some(bg) = fill {
            painter.rect_filled(btn_rect, CornerRadius::same(5), bg);
        }
        if let Some(sc) = stroke_col {
            painter.rect_stroke(
                btn_rect,
                CornerRadius::same(5),
                Stroke::new(1.0 / ppp, sc),
                StrokeKind::Inside,
            );
        }

        let icon_rect = if show_labels {
            Rect::from_center_size(
                Pos2::new(btn_rect.min.x + 13.0, center_y),
                Vec2::splat(20.0),
            )
        } else {
            btn_rect
        };

        match spec.action {
            TopBarAction::OpenCodeAssist => paint_sparkle_icon(&painter, icon_rect, icon_col),
            TopBarAction::Runcode => paint_play_icon(&painter, icon_rect, icon_col),
            TopBarAction::Save => {
                let dot = input.active_dirty.then_some(accent);
                paint_save_icon(&painter, icon_rect, icon_col, dot);
            }
            _ => {}
        }

        if show_labels {
            let galley = painter.layout_no_wrap(spec.label.to_owned(), label_font.clone(), text_col);
            painter.galley(
                Pos2::new(btn_rect.min.x + 24.0, center_y - galley.size().y * 0.5),
                galley,
                text_col,
            );
        }

        if hovered {
            hovering_clickable = true;
            tooltip = Some(spec.tooltip);
        }
        if input.primary_click.is_some_and(|p| btn_rect.contains(p)) {
            action = spec.action;
        }
        right_x -= ACTION_GAP;
    }

    // 5. Connected flat IDE buffer tab strip + `+` New File button.
    let tabs_min_x = brand_rect.max.x;
    let tabs_max_x = (right_x - 8.0).max(tabs_min_x);
    let plus_w = 26.0;
    let avail_tabs_w = (tabs_max_x - tabs_min_x - plus_w - 6.0).max(0.0);

    let mut next_tab_x = tabs_min_x;
    if !tabs.is_empty() && avail_tabs_w >= 56.0 {
        let count = tabs.len() as f32;
        let ideal_w = (avail_tabs_w / count).clamp(92.0, 200.0);
        let tab_font = FontId::proportional(12.0);

        for tab in tabs {
            if next_tab_x + 56.0 > tabs_max_x - plus_w {
                break;
            }
            let tab_w = ideal_w.min((tabs_max_x - plus_w - 4.0) - next_tab_x);
            let tab_rect = snap_rect_to_pixels(
                Rect::from_min_size(
                    Pos2::new(next_tab_x, rect.min.y),
                    Vec2::new(tab_w, rect.height()),
                ),
                ppp,
            );
            let tab_hovered = input.hover_pos.is_some_and(|p| tab_rect.contains(p));

            // Connected flat IDE tab: active tab merges with editor canvas + 2px top accent stripe.
            if tab.is_active {
                painter.rect_filled(tab_rect, CornerRadius::ZERO, editor_bg);
                let top_accent = snap_rect_to_pixels(
                    Rect::from_min_size(tab_rect.min, Vec2::new(tab_rect.width(), 2.0)),
                    ppp,
                );
                painter.rect_filled(top_accent, CornerRadius::ZERO, accent);
                let tr = snap_to_pixel(tab_rect.max.x - 1.0 / ppp, ppp);
                painter.vline(tr, tab_rect.y_range(), Stroke::new(1.0 / ppp, border_col));
            } else {
                if tab_hovered {
                    let hov_rect = Rect::from_min_max(
                        tab_rect.min,
                        Pos2::new(tab_rect.max.x, rect.max.y - 1.0 / ppp),
                    );
                    painter.rect_filled(hov_rect, CornerRadius::ZERO, hover_bg);
                }
                let tr = snap_to_pixel(tab_rect.max.x - 1.0 / ppp, ppp);
                painter.vline(
                    tr,
                    (rect.min.y + 7.0)..=(rect.max.y - 8.0),
                    Stroke::new(1.0 / ppp, with_alpha(border_col, 0x99)),
                );
            }

            // Optional language-colored micro dot on the left of the tab label.
            let mut label_start_x = tab_rect.min.x + 11.0;
            if let Some(ext_col) = file_extension_accent(&tab.title, is_light) {
                painter.circle_filled(
                    Pos2::new(label_start_x + 3.0, center_y),
                    3.0,
                    if tab.is_active {
                        ext_col
                    } else {
                        with_alpha(ext_col, 0xB8)
                    },
                );
                label_start_x += 12.0;
            }

            // Right-side close / dirty indicator slot.
            let close_rect = Rect::from_center_size(
                Pos2::new(tab_rect.max.x - 14.0, center_y),
                Vec2::splat(18.0),
            );
            let close_hovered = input.hover_pos.is_some_and(|p| close_rect.contains(p));

            if tab_hovered || (tab.is_active && !tab.is_dirty) {
                if close_hovered {
                    painter.rect_filled(close_rect, CornerRadius::same(4), hover_bg);
                }
                if tab.is_dirty && !close_hovered {
                    painter.circle_filled(close_rect.center(), 3.4, accent);
                } else {
                    paint_close_icon(
                        &painter,
                        close_rect,
                        if close_hovered { fg } else { muted_fg },
                    );
                }
            } else if tab.is_dirty {
                painter.circle_filled(close_rect.center(), 3.4, accent);
            }

            // Ellipsis-truncated tab title.
            let label_clip = Rect::from_min_max(
                Pos2::new(label_start_x, tab_rect.min.y),
                Pos2::new(
                    (close_rect.min.x - 4.0).max(label_start_x),
                    tab_rect.max.y,
                ),
            );
            let label_color = if tab.is_active {
                fg
            } else if tab_hovered {
                secondary_fg
            } else {
                muted_fg
            };
            let label_painter = painter.with_clip_rect(label_clip);
            let display_title =
                truncate_text_to_width(&label_painter, &tab.title, &tab_font, label_clip.width());
            let galley = label_painter.layout_no_wrap(display_title, tab_font.clone(), label_color);
            label_painter.galley(
                Pos2::new(label_clip.min.x, center_y - galley.size().y * 0.5),
                galley,
                label_color,
            );

            if tab_hovered {
                hovering_clickable = true;
                if close_hovered {
                    tooltip = Some("Close Tab");
                }
            }

            if input.middle_click.is_some_and(|p| tab_rect.contains(p))
                || input.primary_click.is_some_and(|p| close_rect.contains(p))
            {
                action = TopBarAction::CloseBuffer(tab.id);
            } else if input.primary_click.is_some_and(|p| tab_rect.contains(p)) {
                action = TopBarAction::FocusBuffer(tab.id);
            }

            next_tab_x += tab_w;
        }
    }

    // `+` New File button immediately after the last tab.
    if next_tab_x + plus_w <= tabs_max_x {
        let plus_rect = snap_rect_to_pixels(
            Rect::from_min_size(
                Pos2::new(next_tab_x + 4.0, center_y - plus_w * 0.5),
                Vec2::splat(plus_w),
            ),
            ppp,
        );
        let plus_hovered = input.hover_pos.is_some_and(|p| plus_rect.contains(p));
        if plus_hovered {
            painter.rect_filled(plus_rect, CornerRadius::same(5), hover_bg);
            hovering_clickable = true;
            tooltip = Some("New File (Ctrl+N)");
        }
        paint_plus_icon(
            &painter,
            plus_rect,
            if plus_hovered { fg } else { muted_fg },
        );
        if input.primary_click.is_some_and(|p| plus_rect.contains(p)) {
            action = TopBarAction::NewBuffer;
        }
    }

    // 6. Empty header drag & double-click maximize.
    if action == TopBarAction::None && !hovering_clickable {
        if input.double_click.is_some_and(|p| rect.contains(p)) {
            action = TopBarAction::ToggleMaximize;
        } else if input.primary_pressed_pos.is_some_and(|p| rect.contains(p)) {
            action = TopBarAction::StartDrag;
        }
    }

    TopBarResponse {
        action,
        hovering_clickable,
        tooltip,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paint_topbar_handles_right_window_close_and_brand_toggle() {
        let ctx = egui::Context::default();
        let theme = Theme::vimrs_dark();
        let tabs = vec![
            TabItem {
                id: BufferId(1),
                title: String::from("main.rs"),
                is_active: true,
                is_dirty: true,
            },
            TabItem {
                id: BufferId(2),
                title: String::from("Cargo.toml"),
                is_active: false,
                is_dirty: false,
            },
        ];

        let rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(1000.0, TOPBAR_HEIGHT));
        // Far-right monochrome Close button (`×`).
        let close_pt = Pos2::new(rect.max.x - WIN_CTRL_WIDTH * 0.5, TOPBAR_HEIGHT * 0.5);
        let mut resp = TopBarResponse {
            action: TopBarAction::None,
            hovering_clickable: false,
            tooltip: None,
        };
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            let painter = ctx.layer_painter(egui::LayerId::background());
            resp = paint_topbar(
                &painter,
                rect,
                &tabs,
                &theme,
                TopBarInput {
                    hover_pos: Some(close_pt),
                    primary_click: Some(close_pt),
                    window_focused: true,
                    ..Default::default()
                },
            );
        });
        assert_eq!(resp.action, TopBarAction::CloseWindow);
        assert!(resp.hovering_clickable);

        // Far-left brand emblem toggles the sidebar.
        let brand_pt = Pos2::new(ACTIVITY_BAR_WIDTH * 0.5, TOPBAR_HEIGHT * 0.5);
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            let painter = ctx.layer_painter(egui::LayerId::background());
            resp = paint_topbar(
                &painter,
                rect,
                &tabs,
                &theme,
                TopBarInput {
                    hover_pos: Some(brand_pt),
                    primary_click: Some(brand_pt),
                    window_focused: true,
                    ..Default::default()
                },
            );
        });
        assert_eq!(resp.action, TopBarAction::ToggleSidebar);
    }

    #[test]
    fn topbar_code_assist_button_works_in_dark_and_light() {
        let tabs = vec![TabItem {
            id: BufferId(1),
            title: String::from("main.rs"),
            is_active: true,
            is_dirty: false,
        }];
        let rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(1120.0, TOPBAR_HEIGHT));
        // Right cluster: 3 * 38px window controls + 10px gap = 124px, then AI button (~52px wide).
        let assist_pt = Pos2::new(rect.max.x - 148.0, rect.center().y);

        for theme in [Theme::vimrs_dark(), Theme::vimrs_light()] {
            let ctx = egui::Context::default();
            let mut assist_resp = TopBarResponse {
                action: TopBarAction::None,
                hovering_clickable: false,
                tooltip: None,
            };
            let _ = ctx.run(egui::RawInput::default(), |ctx| {
                let painter = ctx.layer_painter(egui::LayerId::background());
                assist_resp = paint_topbar(
                    &painter,
                    rect,
                    &tabs,
                    &theme,
                    TopBarInput {
                        window_focused: true,
                        hover_pos: Some(assist_pt),
                        primary_click: Some(assist_pt),
                        ..Default::default()
                    },
                );
            });
            assert_eq!(assist_resp.action, TopBarAction::OpenCodeAssist);
            assert!(assist_resp.hovering_clickable);
            assert_eq!(
                assist_resp.tooltip,
                Some("AI Code Assist (Ctrl+K / :Assist)")
            );
        }
    }
}
