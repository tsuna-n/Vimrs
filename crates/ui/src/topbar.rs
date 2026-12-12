//! Unified macOS-style titlebar, buffer tab strip, and compact action toolbar.
//!
//! Painted directly via `egui::Painter` for zero layout-widget overhead and minimal RAM usage.

use egui::{CornerRadius, FontId, Pos2, Rect, Stroke, StrokeKind, Vec2};
use vimrs::config::Theme;
use vimrs::core::BufferId;

use crate::grid::{snap_rect_to_pixels, snap_to_pixel, to_color32};
use crate::icons::{
    paint_ai_team_icon, paint_chevron_icon, paint_close_icon, paint_extensions_icon,
    paint_help_icon, paint_play_icon, paint_plus_icon, paint_save_icon, paint_search_icon,
    paint_settings_icon, paint_sidebar_icon, paint_sparkle_icon, paint_split_icon,
    paint_theme_icon, paint_traffic_light, TrafficLightKind, TRAFFIC_CLOSE, TRAFFIC_MAXIMIZE,
    TRAFFIC_MINIMIZE,
};
use crate::ui_theme::{with_alpha, AiPalette};

/// Height of the unified macOS titlebar / tab bar in logical pixels.
pub const TOPBAR_HEIGHT: f32 = 38.0;

/// Radius of each macOS traffic-light button in logical pixels.
const TRAFFIC_RADIUS: f32 = 6.0;
/// Center-to-center spacing between traffic-light buttons in logical pixels.
const TRAFFIC_STEP: f32 = 20.0;
/// Standard square toolbar icon button dimension in logical pixels.
const ICON_BTN_SIZE: f32 = 26.0;
/// Gap between adjacent toolbar buttons.
const ICON_BTN_GAP: f32 = 4.0;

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
    /// Save and run the active source file in Kitty (`:Runcode`).
    Runcode,
    /// Toggle between macOS Dark and macOS Light themes.
    ToggleTheme,
    /// Toggle the VS Code / Open VSX Extensions panel.
    ToggleExtensions,
    /// Toggle the Neovim / macOS Settings panel.
    ToggleSettings,
    /// Toggle the floating shortcuts cheat-sheet HUD.
    ToggleHelp,
    /// Open or toggle the floating AI Code Assist palette (`Ctrl+K`).
    OpenCodeAssist,
    /// Toggle the docked AI Team right drawer directly (`Ctrl+Shift+A` / `:Agents`).
    ToggleAiTeamDrawer,
    /// Open or toggle the AI Team overflow dropdown menu.
    ToggleAiTeamMenu,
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
    /// Whether the AI Team workspace or menu is currently open.
    pub ai_team_open: bool,
    /// Whether any AI Team agent is currently running/streaming a turn.
    pub ai_team_running: bool,
    /// Number of pending AI permission requests awaiting approval.
    pub pending_permissions: usize,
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
    /// Screen rectangle of the `AI Team` split pill button (used to anchor its dropdown menu).
    pub ai_team_btn_rect: Rect,
}

/// Paints the unified macOS top titlebar, traffic lights, buffer tabs, and right toolbar actions.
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

    let bar_bg = to_color32(theme.ui.statusline_bg);
    let border_col = palette.border;
    let fg = palette.text_primary;
    let muted_fg = palette.text_muted;
    let accent = palette.accent;
    let accent_fg = palette.accent_fg;
    let hover_pill = palette.hover_bg;
    let active_tab_bg = palette.elevated_bg;
    let active_pill_bg = palette.pill_active_bg;

    // 1. Background + crisp bottom 1px hairline separator.
    painter.rect_filled(rect, CornerRadius::ZERO, bar_bg);
    let bottom_y = snap_to_pixel(rect.max.y - 1.0 / ppp, ppp);
    painter.hline(rect.x_range(), bottom_y, Stroke::new(1.0 / ppp, border_col));

    let center_y = rect.center().y;
    let mut action = TopBarAction::None;
    let mut hovering_clickable = false;
    let mut tooltip: Option<&'static str> = None;

    // 2. macOS Traffic Lights (Close, Minimize, Maximize).
    let traffic_x0 = rect.min.x + 18.0;
    let traffic_group_rect = Rect::from_min_max(
        Pos2::new(
            traffic_x0 - TRAFFIC_RADIUS - 2.0,
            center_y - TRAFFIC_RADIUS - 3.0,
        ),
        Pos2::new(
            traffic_x0 + TRAFFIC_STEP * 2.0 + TRAFFIC_RADIUS + 2.0,
            center_y + TRAFFIC_RADIUS + 3.0,
        ),
    );
    let hovering_traffic = input
        .hover_pos
        .is_some_and(|p| traffic_group_rect.contains(p));

    let unfocused_dot = palette.border_strong;
    let dot_border = with_alpha(palette.shadow_color, if is_light { 0x22 } else { 0x40 });

    let lights = [
        (
            TrafficLightKind::Close,
            TRAFFIC_CLOSE,
            TopBarAction::CloseWindow,
            "Close Window",
        ),
        (
            TrafficLightKind::Minimize,
            TRAFFIC_MINIMIZE,
            TopBarAction::MinimizeWindow,
            "Minimize",
        ),
        (
            TrafficLightKind::Maximize,
            TRAFFIC_MAXIMIZE,
            TopBarAction::ToggleMaximize,
            "Zoom Window",
        ),
    ];

    for (idx, (kind, color, light_action, tip)) in lights.into_iter().enumerate() {
        let cx = traffic_x0 + idx as f32 * TRAFFIC_STEP;
        let center = Pos2::new(cx, center_y);
        let hit_rect = Rect::from_center_size(center, Vec2::splat(TRAFFIC_RADIUS * 2.0 + 4.0));
        let fill = if input.window_focused || hovering_traffic {
            color
        } else {
            unfocused_dot
        };
        paint_traffic_light(
            &painter,
            center,
            TRAFFIC_RADIUS,
            fill,
            dot_border,
            hovering_traffic,
            kind,
        );
        if input.hover_pos.is_some_and(|p| hit_rect.contains(p)) {
            hovering_clickable = true;
            tooltip = Some(tip);
        }
        if input.primary_click.is_some_and(|p| hit_rect.contains(p)) {
            action = light_action;
        }
    }

    // 3. Sidebar toggle button right after the traffic lights.
    let sidebar_btn_x = traffic_x0 + TRAFFIC_STEP * 2.0 + 18.0;
    let sidebar_btn_rect = snap_rect_to_pixels(
        Rect::from_min_size(
            Pos2::new(sidebar_btn_x, center_y - ICON_BTN_SIZE * 0.5),
            Vec2::splat(ICON_BTN_SIZE),
        ),
        ppp,
    );
    let sidebar_hovered = input
        .hover_pos
        .is_some_and(|p| sidebar_btn_rect.contains(p));
    if input.sidebar_open {
        painter.rect_filled(sidebar_btn_rect, CornerRadius::same(6), active_pill_bg);
    } else if sidebar_hovered {
        painter.rect_filled(sidebar_btn_rect, CornerRadius::same(6), hover_pill);
    }
    paint_sidebar_icon(
        &painter,
        sidebar_btn_rect,
        if input.sidebar_open { accent_fg } else { fg },
    );
    if sidebar_hovered {
        hovering_clickable = true;
        tooltip = Some("Toggle Sidebar (F2)");
    }
    if input
        .primary_click
        .is_some_and(|p| sidebar_btn_rect.contains(p))
    {
        action = TopBarAction::ToggleSidebar;
    }

    // 4. Right toolbar cluster (laid out right-to-left).
    let right_buttons: [(&'static str, TopBarAction, bool); 8] = [
        ("Shortcuts (F1)", TopBarAction::ToggleHelp, input.help_open),
        (
            "Settings (Ctrl+,)",
            TopBarAction::ToggleSettings,
            input.settings_open,
        ),
        (
            "Extensions — VS Code / Open VSX (Ctrl+Shift+X)",
            TopBarAction::ToggleExtensions,
            input.extensions_open,
        ),
        (
            if is_light {
                "Switch to Dark Theme"
            } else {
                "Switch to Light Theme"
            },
            TopBarAction::ToggleTheme,
            false,
        ),
        ("Save File (Ctrl+S / Space+w)", TopBarAction::Save, false),
        (
            "Split Vertical (Space+sv)",
            TopBarAction::SplitVertical,
            false,
        ),
        (
            "Find in File (Space+df / /)",
            TopBarAction::OpenSearch,
            false,
        ),
        ("Run File in Kitty (:Runcode)", TopBarAction::Runcode, false),
    ];

    let mut right_x = rect.max.x - 10.0;
    for (tip, btn_action, is_toggled) in right_buttons {
        right_x -= ICON_BTN_SIZE;
        let btn_rect = snap_rect_to_pixels(
            Rect::from_min_size(
                Pos2::new(right_x, center_y - ICON_BTN_SIZE * 0.5),
                Vec2::splat(ICON_BTN_SIZE),
            ),
            ppp,
        );
        let hovered = input.hover_pos.is_some_and(|p| btn_rect.contains(p));
        if is_toggled {
            painter.rect_filled(btn_rect, CornerRadius::same(6), active_pill_bg);
        } else if hovered {
            painter.rect_filled(btn_rect, CornerRadius::same(6), hover_pill);
        }

        let icon_color = if is_toggled { accent_fg } else { fg };
        match btn_action {
            TopBarAction::ToggleHelp => paint_help_icon(&painter, btn_rect, icon_color),
            TopBarAction::ToggleSettings => paint_settings_icon(&painter, btn_rect, icon_color),
            TopBarAction::ToggleExtensions => paint_extensions_icon(&painter, btn_rect, icon_color),
            TopBarAction::ToggleTheme => paint_theme_icon(&painter, btn_rect, icon_color, is_light),
            TopBarAction::Save => {
                let dot = if input.active_dirty {
                    Some(accent)
                } else {
                    None
                };
                paint_save_icon(&painter, btn_rect, icon_color, dot);
            }
            TopBarAction::SplitVertical => paint_split_icon(&painter, btn_rect, icon_color),
            TopBarAction::OpenSearch => paint_search_icon(&painter, btn_rect, icon_color),
            TopBarAction::Runcode => {
                paint_play_icon(
                    &painter,
                    btn_rect,
                    to_color32(theme.ui.statusline_mode_insert),
                );
            }
            _ => {}
        }

        if hovered {
            hovering_clickable = true;
            tooltip = Some(tip);
        }
        if input.primary_click.is_some_and(|p| btn_rect.contains(p)) {
            action = btn_action;
        }
        right_x -= ICON_BTN_GAP;
    }

    // 4b. Dedicated Code Assist (`Ctrl+K`) sparkle icon button.
    right_x -= ICON_BTN_SIZE;
    let assist_btn_rect = snap_rect_to_pixels(
        Rect::from_min_size(
            Pos2::new(right_x, center_y - ICON_BTN_SIZE * 0.5),
            Vec2::splat(ICON_BTN_SIZE),
        ),
        ppp,
    );
    let assist_hovered = input.hover_pos.is_some_and(|p| assist_btn_rect.contains(p));
    if input.code_assist_open {
        painter.rect_filled(assist_btn_rect, CornerRadius::same(6), active_pill_bg);
        painter.rect_stroke(
            assist_btn_rect,
            CornerRadius::same(6),
            Stroke::new(1.0 / ppp, accent),
            StrokeKind::Inside,
        );
    } else if assist_hovered {
        painter.rect_filled(assist_btn_rect, CornerRadius::same(6), hover_pill);
    }
    paint_sparkle_icon(
        &painter,
        assist_btn_rect,
        if input.code_assist_open || assist_hovered {
            accent_fg
        } else {
            fg
        },
    );
    if assist_hovered {
        hovering_clickable = true;
        tooltip = Some("AI Code Assist (Ctrl+K / :Assist)");
    }
    if input
        .primary_click
        .is_some_and(|p| assist_btn_rect.contains(p))
    {
        action = TopBarAction::OpenCodeAssist;
    }
    right_x -= ICON_BTN_GAP;

    // 4c. Split `AI Team` pill button (vector icon + label toggles drawer; chevron or right-click
    //     opens the AI Team overflow menu; pending permissions & running status badges included).
    let ai_font = FontId::proportional(12.0);
    let ai_fg = if input.ai_team_open { accent_fg } else { fg };
    let ai_galley = painter.layout_no_wrap(String::from("AI Team"), ai_font, ai_fg);
    let badge_galley = if input.pending_permissions > 0 {
        Some(painter.layout_no_wrap(
            input.pending_permissions.to_string(),
            FontId::monospace(10.0),
            palette.accent_text,
        ))
    } else {
        None
    };
    let badge_w = badge_galley
        .as_ref()
        .map_or(0.0, |g| (g.size().x + 9.0).max(16.0) + 4.0);
    let running_dot_w = if input.ai_team_running && badge_galley.is_none() {
        10.0
    } else {
        0.0
    };
    let chevron_seg_w = 18.0;
    let main_seg_w = 22.0 + ai_galley.size().x + badge_w + running_dot_w + 8.0;
    let ai_btn_w = (main_seg_w + chevron_seg_w).clamp(96.0, 168.0);
    right_x -= ai_btn_w + 4.0;
    let ai_team_btn_rect = snap_rect_to_pixels(
        Rect::from_min_size(
            Pos2::new(right_x, center_y - ICON_BTN_SIZE * 0.5),
            Vec2::new(ai_btn_w, ICON_BTN_SIZE),
        ),
        ppp,
    );
    let split_x = snap_to_pixel(ai_team_btn_rect.max.x - chevron_seg_w, ppp);
    let ai_main_rect = Rect::from_min_max(
        ai_team_btn_rect.min,
        Pos2::new(split_x, ai_team_btn_rect.max.y),
    );
    let ai_chevron_rect = Rect::from_min_max(
        Pos2::new(split_x, ai_team_btn_rect.min.y),
        ai_team_btn_rect.max,
    );
    let ai_main_hovered = input.hover_pos.is_some_and(|p| ai_main_rect.contains(p));
    let ai_chev_hovered = input.hover_pos.is_some_and(|p| ai_chevron_rect.contains(p));

    if input.ai_team_open {
        painter.rect_filled(ai_team_btn_rect, CornerRadius::same(7), active_pill_bg);
        painter.rect_stroke(
            ai_team_btn_rect,
            CornerRadius::same(7),
            Stroke::new(1.0 / ppp, accent),
            StrokeKind::Inside,
        );
    } else {
        if ai_main_hovered {
            painter.rect_filled(ai_main_rect, CornerRadius::same(7), hover_pill);
        } else if ai_chev_hovered {
            painter.rect_filled(ai_chevron_rect, CornerRadius::same(7), hover_pill);
        }
        painter.rect_stroke(
            ai_team_btn_rect,
            CornerRadius::same(7),
            Stroke::new(1.0 / ppp, border_col),
            StrokeKind::Inside,
        );
    }
    painter.vline(
        split_x,
        (ai_team_btn_rect.min.y + 4.0)..=(ai_team_btn_rect.max.y - 4.0),
        Stroke::new(
            1.0 / ppp,
            if input.ai_team_open {
                with_alpha(accent, 0x60)
            } else {
                border_col
            },
        ),
    );

    let ai_icon_rect = Rect::from_center_size(
        Pos2::new(ai_main_rect.min.x + 13.0, center_y),
        Vec2::splat(16.0),
    );
    paint_ai_team_icon(&painter, ai_icon_rect, ai_fg);

    let label_x = ai_icon_rect.max.x + 3.0;
    let label_w = ai_galley.size().x;
    painter.galley(
        Pos2::new(label_x, center_y - ai_galley.size().y * 0.5),
        ai_galley,
        ai_fg,
    );

    if let Some(bg_galley) = badge_galley {
        let pill_w = (bg_galley.size().x + 8.0).max(16.0);
        let pill_rect = snap_rect_to_pixels(
            Rect::from_center_size(
                Pos2::new(label_x + label_w + 4.0 + pill_w * 0.5, center_y),
                Vec2::new(pill_w, 15.0),
            ),
            ppp,
        );
        painter.rect_filled(pill_rect, CornerRadius::same(7), palette.warning);
        painter.galley(
            Pos2::new(
                pill_rect.center().x - bg_galley.size().x * 0.5,
                center_y - bg_galley.size().y * 0.5,
            ),
            bg_galley,
            palette.accent_text,
        );
    } else if input.ai_team_running {
        painter.circle_filled(
            Pos2::new(label_x + label_w + 7.0, center_y),
            3.2,
            palette.success,
        );
    }

    paint_chevron_icon(
        &painter,
        ai_chevron_rect.center(),
        true,
        if ai_chev_hovered || input.ai_team_open {
            accent_fg
        } else {
            muted_fg
        },
    );

    if ai_main_hovered {
        hovering_clickable = true;
        tooltip = Some("AI Team Drawer (Ctrl+Shift+A · Right-click for menu)");
    } else if ai_chev_hovered {
        hovering_clickable = true;
        tooltip = Some("AI Team Menu (Presets, Skills, Safe Mode)");
    }

    if input
        .secondary_click
        .is_some_and(|p| ai_team_btn_rect.contains(p))
        || input
            .primary_click
            .is_some_and(|p| ai_chevron_rect.contains(p))
    {
        action = TopBarAction::ToggleAiTeamMenu;
    } else if input
        .primary_click
        .is_some_and(|p| ai_main_rect.contains(p))
    {
        action = TopBarAction::ToggleAiTeamDrawer;
    }
    right_x -= ICON_BTN_GAP;

    // 5. Center Buffer Tab Strip + `+` New Tab button.
    let tabs_min_x = sidebar_btn_rect.max.x + 12.0;
    let tabs_max_x = (right_x - 8.0).max(tabs_min_x);
    let plus_w = 24.0;
    let avail_tabs_w = (tabs_max_x - tabs_min_x - plus_w - 6.0).max(0.0);

    let mut next_tab_x = tabs_min_x;
    if !tabs.is_empty() && avail_tabs_w >= 48.0 {
        let count = tabs.len() as f32;
        let tab_gap = 4.0;
        let ideal_w = ((avail_tabs_w - tab_gap * (count - 1.0)) / count).clamp(76.0, 188.0);
        let tab_h = 26.0;
        let tab_font = FontId::proportional(12.5);

        for tab in tabs {
            if next_tab_x + 48.0 > tabs_max_x - plus_w {
                break;
            }
            let tab_w = ideal_w.min((tabs_max_x - plus_w - 4.0) - next_tab_x);
            let tab_rect = snap_rect_to_pixels(
                Rect::from_min_size(
                    Pos2::new(next_tab_x, center_y - tab_h * 0.5),
                    Vec2::new(tab_w, tab_h),
                ),
                ppp,
            );
            let tab_hovered = input.hover_pos.is_some_and(|p| tab_rect.contains(p));

            // Tab pill fill & subtle hairline outline when active.
            if tab.is_active {
                painter.rect_filled(tab_rect, CornerRadius::same(7), active_tab_bg);
                painter.rect_stroke(
                    tab_rect,
                    CornerRadius::same(7),
                    Stroke::new(1.0 / ppp, border_col),
                    StrokeKind::Inside,
                );
            } else if tab_hovered {
                painter.rect_filled(tab_rect, CornerRadius::same(7), hover_pill);
            }

            // Right-side close / dirty indicator slot.
            let close_rect = Rect::from_center_size(
                Pos2::new(tab_rect.max.x - 13.0, center_y),
                Vec2::splat(16.0),
            );
            let close_hovered = input.hover_pos.is_some_and(|p| close_rect.contains(p));

            if tab_hovered || (tab.is_active && !tab.is_dirty) {
                if close_hovered {
                    painter.rect_filled(close_rect, CornerRadius::same(4), hover_pill);
                }
                if tab.is_dirty && !close_hovered {
                    painter.circle_filled(close_rect.center(), 3.2, accent);
                } else {
                    paint_close_icon(
                        &painter,
                        close_rect,
                        if close_hovered { fg } else { muted_fg },
                    );
                }
            } else if tab.is_dirty {
                painter.circle_filled(close_rect.center(), 3.2, accent);
            }

            // Clipped tab title text.
            let label_clip = Rect::from_min_max(
                Pos2::new(tab_rect.min.x + 10.0, tab_rect.min.y),
                Pos2::new(
                    (close_rect.min.x - 4.0).max(tab_rect.min.x + 10.0),
                    tab_rect.max.y,
                ),
            );
            let label_color = if tab.is_active { fg } else { muted_fg };
            let label_painter = painter.with_clip_rect(label_clip);
            let galley =
                label_painter.layout_no_wrap(tab.title.clone(), tab_font.clone(), label_color);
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

            next_tab_x += tab_w + tab_gap;
        }
    }

    // `+` New Buffer button immediately after the last tab.
    if next_tab_x + plus_w <= tabs_max_x {
        let plus_rect = snap_rect_to_pixels(
            Rect::from_min_size(
                Pos2::new(next_tab_x + 2.0, center_y - plus_w * 0.5),
                Vec2::splat(plus_w),
            ),
            ppp,
        );
        let plus_hovered = input.hover_pos.is_some_and(|p| plus_rect.contains(p));
        if plus_hovered {
            painter.rect_filled(plus_rect, CornerRadius::same(6), hover_pill);
            hovering_clickable = true;
            tooltip = Some("New File");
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

    // 6. Empty titlebar drag & double-click maximize (only when no button/tab consumed the event).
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
        ai_team_btn_rect,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paint_topbar_handles_tab_clicks_and_toolbar_buttons_headlessly() {
        let ctx = egui::Context::default();
        let theme = Theme::macos_dark();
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

        let mut resp = TopBarResponse {
            action: TopBarAction::None,
            hovering_clickable: false,
            tooltip: None,
            ai_team_btn_rect: Rect::NOTHING,
        };
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            let painter = ctx.layer_painter(egui::LayerId::background());
            let rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(1000.0, TOPBAR_HEIGHT));
            resp = paint_topbar(
                &painter,
                rect,
                &tabs,
                &theme,
                TopBarInput {
                    hover_pos: Some(Pos2::new(18.0, TOPBAR_HEIGHT * 0.5)),
                    primary_click: Some(Pos2::new(18.0, TOPBAR_HEIGHT * 0.5)),
                    window_focused: true,
                    ..Default::default()
                },
            );
        });
        assert_eq!(resp.action, TopBarAction::CloseWindow);
        assert!(resp.hovering_clickable);
    }

    #[test]
    fn topbar_ai_team_split_pill_and_code_assist_button_work_in_dark_and_light() {
        let tabs = vec![TabItem {
            id: BufferId(1),
            title: String::from("main.rs"),
            is_active: true,
            is_dirty: false,
        }];
        let rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(1120.0, TOPBAR_HEIGHT));

        for theme in [Theme::macos_dark(), Theme::macos_light()] {
            let ctx = egui::Context::default();
            let mut pill_rect = Rect::NOTHING;
            let _ = ctx.run(egui::RawInput::default(), |ctx| {
                let painter = ctx.layer_painter(egui::LayerId::background());
                let resp = paint_topbar(
                    &painter,
                    rect,
                    &tabs,
                    &theme,
                    TopBarInput {
                        window_focused: true,
                        ai_team_running: true,
                        pending_permissions: 2,
                        ..Default::default()
                    },
                );
                pill_rect = resp.ai_team_btn_rect;
            });
            assert!(pill_rect.width() >= 96.0);

            // Primary click on left main body toggles drawer directly.
            let mut drawer_act = TopBarAction::None;
            let main_pt = Pos2::new(pill_rect.min.x + 28.0, pill_rect.center().y);
            let _ = ctx.run(egui::RawInput::default(), |ctx| {
                let painter = ctx.layer_painter(egui::LayerId::background());
                drawer_act = paint_topbar(
                    &painter,
                    rect,
                    &tabs,
                    &theme,
                    TopBarInput {
                        hover_pos: Some(main_pt),
                        primary_click: Some(main_pt),
                        ..Default::default()
                    },
                )
                .action;
            });
            assert_eq!(drawer_act, TopBarAction::ToggleAiTeamDrawer);

            // Primary click on right chevron segment opens AI Team dropdown menu.
            let mut chev_act = TopBarAction::None;
            let chev_pt = Pos2::new(pill_rect.max.x - 6.0, pill_rect.center().y);
            let _ = ctx.run(egui::RawInput::default(), |ctx| {
                let painter = ctx.layer_painter(egui::LayerId::background());
                chev_act = paint_topbar(
                    &painter,
                    rect,
                    &tabs,
                    &theme,
                    TopBarInput {
                        hover_pos: Some(chev_pt),
                        primary_click: Some(chev_pt),
                        ..Default::default()
                    },
                )
                .action;
            });
            assert_eq!(chev_act, TopBarAction::ToggleAiTeamMenu);

            // Secondary (right) click anywhere on AI Team pill opens menu.
            let mut rclick_act = TopBarAction::None;
            let _ = ctx.run(egui::RawInput::default(), |ctx| {
                let painter = ctx.layer_painter(egui::LayerId::background());
                rclick_act = paint_topbar(
                    &painter,
                    rect,
                    &tabs,
                    &theme,
                    TopBarInput {
                        secondary_click: Some(main_pt),
                        ..Default::default()
                    },
                )
                .action;
            });
            assert_eq!(rclick_act, TopBarAction::ToggleAiTeamMenu);

            // Primary click on Code Assist sparkle icon button immediately right of AI Team pill.
            let mut assist_act = TopBarAction::None;
            let assist_pt = Pos2::new(pill_rect.max.x + 17.0, pill_rect.center().y);
            let _ = ctx.run(egui::RawInput::default(), |ctx| {
                let painter = ctx.layer_painter(egui::LayerId::background());
                assist_act = paint_topbar(
                    &painter,
                    rect,
                    &tabs,
                    &theme,
                    TopBarInput {
                        hover_pos: Some(assist_pt),
                        primary_click: Some(assist_pt),
                        ..Default::default()
                    },
                )
                .action;
            });
            assert_eq!(assist_act, TopBarAction::OpenCodeAssist);
        }
    }
}
