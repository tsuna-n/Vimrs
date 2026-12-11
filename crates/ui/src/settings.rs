//! Interactive macOS-style Settings sheet synced live with Neovim `:set` & `config.toml`.
//!
//! Painted directly with `egui::Painter` primitives for zero persistent widget overhead.

use egui::{Color32, CornerRadius, FontId, Pos2, Rect, Stroke, StrokeKind, Vec2};
use vimrs::config::{EditorConfig, Theme};

use crate::grid::{snap_rect_to_pixels, to_color32};
use crate::icons::paint_close_icon;

/// Action emitted by [`paint_settings_panel`].
#[derive(Clone, Debug, PartialEq)]
pub enum SettingsAction {
    /// No control clicked.
    None,
    /// Dismiss the Settings sheet.
    Close,
    /// Apply a built-in theme preset (`"macos-dark"`, `"macos-light"`, `"classic-dark"`).
    SelectTheme(String),
    /// Switch directly to the Extensions panel to browse VS Code themes.
    OpenExtensions,
    /// Toggle `:set vim` (Standard beginner coding mode vs Neovim modal mode).
    ToggleVimMode,
    /// Toggle `:set autopairs` (auto-closing brackets/quotes & smart Enter indent).
    ToggleAutoPairs,
    /// Toggle `:set autotag` (HTML Auto-Tag, Emmet, CSS & Tailwind autocomplete).
    ToggleAutoTag,
    /// Toggle `:set copilot` (GitHub Copilot inline AI suggestions).
    ToggleCopilot,
    /// Toggle `:set number`.
    ToggleNumber,
    /// Toggle `:set relativenumber`.
    ToggleRelativeNumber,
    /// Toggle `:set wrap`.
    ToggleWrap,
    /// Toggle `:set expandtab`.
    ToggleExpandTab,
    /// Toggle `:set cursorline`.
    ToggleCursorLine,
    /// Toggle `:set ignorecase`.
    ToggleIgnoreCase,
    /// Toggle `:set smartcase`.
    ToggleSmartCase,
    /// Toggle `:set thailangmap` (Thai Kedmanee Normal/Visual mapping).
    ToggleThaiLangmap,
    /// Toggle `:set hujk` (`h/u/j/k` navigation + `l` Undo + `<Space>` leader).
    ToggleHujkNav,
    /// Adjust `:set tabstop=N`.
    SetTabStop(usize),
    /// Adjust `:set scrolloff=N`.
    SetScrollOff(usize),
    /// Adjust `:set fontsize=N`.
    SetFontSize(f32),
    /// Open `~/.config/vimrs/config.toml` directly in a buffer (`:config`).
    EditConfigFile,
    /// Reload `~/.config/vimrs/config.toml` (`:source`).
    ReloadConfig,
    /// Save current settings and active theme to `~/.config/vimrs/config.toml` (`:saveconfig`).
    SaveConfig,
}

/// Paints the centered macOS Settings sheet synchronized with Neovim `:set` options.
#[must_use]
pub fn paint_settings_panel(
    painter: &egui::Painter,
    viewport_rect: Rect,
    editor_cfg: &EditorConfig,
    theme: &Theme,
    hover_pos: Option<Pos2>,
    primary_click: Option<Pos2>,
) -> (SettingsAction, bool) {
    let ppp = painter.pixels_per_point().max(1.0);
    let is_light = theme.is_light();

    let backdrop = if is_light {
        Color32::from_rgba_unmultiplied(0x00, 0x00, 0x00, 0x26)
    } else {
        Color32::from_rgba_unmultiplied(0x00, 0x00, 0x00, 0x66)
    };
    painter.rect_filled(viewport_rect, CornerRadius::ZERO, backdrop);

    let card_w = 540.0_f32.min((viewport_rect.width() - 32.0).max(320.0));
    let card_h = 640.0_f32.min((viewport_rect.height() - 20.0).max(320.0));
    let card_rect = snap_rect_to_pixels(
        Rect::from_center_size(viewport_rect.center(), Vec2::new(card_w, card_h)),
        ppp,
    );

    for (expand, alpha) in [(10.0, 14_u8), (5.0, 22_u8), (2.0, 28_u8)] {
        painter.rect_filled(
            card_rect
                .expand(expand)
                .translate(Vec2::new(0.0, expand * 0.45)),
            CornerRadius::same(14),
            Color32::from_rgba_unmultiplied(0, 0, 0, alpha),
        );
    }

    let card_bg = if is_light {
        Color32::from_rgb(0xFC, 0xFC, 0xFE)
    } else {
        Color32::from_rgb(0x26, 0x27, 0x2E)
    };
    let sub_bg = if is_light {
        Color32::from_rgb(0xF2, 0xF3, 0xF7)
    } else {
        Color32::from_rgb(0x1E, 0x1F, 0x25)
    };
    let hover_bg = if is_light {
        Color32::from_rgba_unmultiplied(0x00, 0x00, 0x00, 0x0E)
    } else {
        Color32::from_rgba_unmultiplied(0xFF, 0xFF, 0xFF, 0x14)
    };
    let border = to_color32(theme.ui.split_border);
    let fg = to_color32(theme.ui.foreground);
    let muted = to_color32(theme.ui.gutter_fg);
    let accent = to_color32(theme.ui.split_border_active);

    painter.rect_filled(card_rect, CornerRadius::same(12), card_bg);
    painter.rect_stroke(
        card_rect,
        CornerRadius::same(12),
        Stroke::new(1.0 / ppp, border),
        StrokeKind::Inside,
    );

    let mut action = SettingsAction::None;
    let mut hovering_clickable = false;

    // 1. Header.
    let header_y = card_rect.min.y + 24.0;
    painter.text(
        Pos2::new(card_rect.min.x + 18.0, header_y),
        egui::Align2::LEFT_CENTER,
        "Settings",
        FontId::proportional(15.0),
        fg,
    );
    painter.text(
        Pos2::new(card_rect.min.x + 88.0, header_y + 0.5),
        egui::Align2::LEFT_CENTER,
        "Neovim :set  &  config.toml",
        FontId::proportional(11.5),
        muted,
    );

    let close_rect = Rect::from_center_size(
        Pos2::new(card_rect.max.x - 22.0, header_y),
        Vec2::splat(22.0),
    );
    if hover_pos.is_some_and(|p| close_rect.contains(p)) {
        painter.rect_filled(close_rect, CornerRadius::same(6), hover_bg);
        hovering_clickable = true;
    }
    paint_close_icon(painter, close_rect, muted);
    if primary_click.is_some_and(|p| close_rect.contains(p) || !card_rect.contains(p)) {
        return (SettingsAction::Close, hovering_clickable);
    }

    painter.hline(
        (card_rect.min.x + 16.0)..=(card_rect.max.x - 16.0),
        card_rect.min.y + 44.0,
        Stroke::new(1.0 / ppp, border),
    );

    // 2. Theme preset row + link to VS Code Extensions.
    let mut y = card_rect.min.y + 56.0;
    painter.text(
        Pos2::new(card_rect.min.x + 20.0, y + 6.0),
        egui::Align2::LEFT_CENTER,
        format!("APPEARANCE  ·  active: {}", theme.name),
        FontId::proportional(10.5),
        muted,
    );
    y += 22.0;

    let presets = [
        ("macos-dark", "macOS Dark"),
        ("macos-light", "macOS Light"),
        ("classic-dark", "Classic"),
    ];
    let mut px = card_rect.min.x + 20.0;
    for (id, label) in presets {
        let active = theme.name.eq_ignore_ascii_case(id);
        let btn_rect = snap_rect_to_pixels(
            Rect::from_min_size(Pos2::new(px, y), Vec2::new(98.0, 26.0)),
            ppp,
        );
        let hov = hover_pos.is_some_and(|p| btn_rect.contains(p));
        let bg = if active {
            accent
        } else if hov {
            hover_bg
        } else {
            sub_bg
        };
        painter.rect_filled(btn_rect, CornerRadius::same(6), bg);
        if !active {
            painter.rect_stroke(
                btn_rect,
                CornerRadius::same(6),
                Stroke::new(1.0 / ppp, border),
                StrokeKind::Inside,
            );
        }
        painter.text(
            btn_rect.center(),
            egui::Align2::CENTER_CENTER,
            label,
            FontId::proportional(11.5),
            if active { Color32::WHITE } else { fg },
        );
        if hov {
            hovering_clickable = true;
        }
        if primary_click.is_some_and(|p| btn_rect.contains(p)) {
            action = SettingsAction::SelectTheme(id.to_owned());
        }
        px += 104.0;
    }

    // "VS Code Themes..." quick button on the right of theme presets.
    let ext_btn_w = (card_rect.max.x - 20.0 - px).max(110.0);
    let ext_btn = snap_rect_to_pixels(
        Rect::from_min_size(Pos2::new(px, y), Vec2::new(ext_btn_w, 26.0)),
        ppp,
    );
    let ext_hov = hover_pos.is_some_and(|p| ext_btn.contains(p));
    painter.rect_filled(
        ext_btn,
        CornerRadius::same(6),
        Color32::from_rgba_unmultiplied(
            accent.r(),
            accent.g(),
            accent.b(),
            if ext_hov { 0x36 } else { 0x1E },
        ),
    );
    painter.text(
        ext_btn.center(),
        egui::Align2::CENTER_CENTER,
        "VS Code Themes...",
        FontId::proportional(11.5),
        accent,
    );
    if ext_hov {
        hovering_clickable = true;
    }
    if primary_click.is_some_and(|p| ext_btn.contains(p)) {
        action = SettingsAction::OpenExtensions;
    }

    y += 40.0;

    // 3. Boolean Neovim `:set` toggles inside a grouped macOS rounded box.
    painter.text(
        Pos2::new(card_rect.min.x + 20.0, y + 2.0),
        egui::Align2::LEFT_CENTER,
        "EDITOR OPTIONS  (NVIM :set)",
        FontId::proportional(10.5),
        muted,
    );
    y += 16.0;

    let toggles = [
        (
            "Vim Modal Mode (Off = Beginner Standard)",
            ":set vim",
            editor_cfg.vim_mode,
            SettingsAction::ToggleVimMode,
        ),
        (
            "Auto-Close Brackets & Smart Indent",
            ":set autopairs",
            editor_cfg.auto_pairs,
            SettingsAction::ToggleAutoPairs,
        ),
        (
            "HTML Auto-Tag + Tailwind IntelliSense",
            ":set autotag",
            editor_cfg.auto_tag,
            SettingsAction::ToggleAutoTag,
        ),
        (
            "GitHub Copilot AI Assistant",
            ":set copilot",
            editor_cfg.copilot_enabled,
            SettingsAction::ToggleCopilot,
        ),
        ("Line Numbers", ":set nu", editor_cfg.number, SettingsAction::ToggleNumber),
        (
            "Relative Line Numbers",
            ":set rnu",
            editor_cfg.relativenumber,
            SettingsAction::ToggleRelativeNumber,
        ),
        ("Soft Word Wrap", ":set wrap", editor_cfg.wrap, SettingsAction::ToggleWrap),
        (
            "Expand Tabs to Spaces",
            ":set et",
            editor_cfg.expandtab,
            SettingsAction::ToggleExpandTab,
        ),
        (
            "Highlight Cursor Line",
            ":set cul",
            editor_cfg.cursorline,
            SettingsAction::ToggleCursorLine,
        ),
        (
            "Case-Insensitive + SmartCase",
            ":set ic scs",
            editor_cfg.ignorecase,
            SettingsAction::ToggleIgnoreCase,
        ),
        (
            "Thai Kedmanee Langmap (Vim)",
            ":set thai",
            editor_cfg.thai_langmap,
            SettingsAction::ToggleThaiLangmap,
        ),
        (
            "h/u/j/k Nav + Space Leader (Vim)",
            ":set hujk",
            editor_cfg.hujk_navigation,
            SettingsAction::ToggleHujkNav,
        ),
    ];

    let row_h = 25.0;
    let group_rect = snap_rect_to_pixels(
        Rect::from_min_size(
            Pos2::new(card_rect.min.x + 20.0, y),
            Vec2::new(card_rect.width() - 40.0, row_h * toggles.len() as f32),
        ),
        ppp,
    );
    painter.rect_filled(group_rect, CornerRadius::same(8), sub_bg);
    painter.rect_stroke(
        group_rect,
        CornerRadius::same(8),
        Stroke::new(1.0 / ppp, border),
        StrokeKind::Inside,
    );

    for (idx, (label, vim_cmd, enabled, toggle_action)) in toggles.into_iter().enumerate() {
        let ry = group_rect.min.y + idx as f32 * row_h;
        let row_rect = Rect::from_min_size(
            Pos2::new(group_rect.min.x, ry),
            Vec2::new(group_rect.width(), row_h),
        );
        if idx > 0 {
            painter.hline(
                (group_rect.min.x + 12.0)..=(group_rect.max.x - 12.0),
                ry,
                Stroke::new(1.0 / ppp, border.linear_multiply(0.6)),
            );
        }

        let cy = row_rect.center().y;
        painter.text(
            Pos2::new(row_rect.min.x + 12.0, cy),
            egui::Align2::LEFT_CENTER,
            label,
            FontId::proportional(12.5),
            fg,
        );
        painter.text(
            Pos2::new(row_rect.max.x - 66.0, cy),
            egui::Align2::RIGHT_CENTER,
            vim_cmd,
            FontId::monospace(11.0),
            muted,
        );

        // macOS pill switch.
        let sw_rect = snap_rect_to_pixels(
            Rect::from_center_size(Pos2::new(row_rect.max.x - 30.0, cy), Vec2::new(34.0, 18.0)),
            ppp,
        );
        let sw_hovered = hover_pos.is_some_and(|p| sw_rect.expand(4.0).contains(p));
        let sw_bg = if enabled {
            accent
        } else if is_light {
            Color32::from_rgb(0xD1, 0xD1, 0xD6)
        } else {
            Color32::from_rgb(0x46, 0x48, 0x52)
        };
        painter.rect_filled(sw_rect, CornerRadius::same(9), sw_bg);
        let knob_x = if enabled {
            sw_rect.max.x - 9.0
        } else {
            sw_rect.min.x + 9.0
        };
        painter.circle_filled(Pos2::new(knob_x, cy), 6.8, Color32::WHITE);

        if sw_hovered {
            hovering_clickable = true;
        }
        if primary_click.is_some_and(|p| row_rect.contains(p)) {
            action = toggle_action;
        }
    }

    y = group_rect.max.y + 12.0;

    // 4. Numeric Steppers row (Font Size, Tabstop, Scrolloff).
    let steppers = [
        (
            "Font",
            format!("{} pt", editor_cfg.font_size.round()),
            SettingsAction::SetFontSize((editor_cfg.font_size - 1.0).max(8.0)),
            SettingsAction::SetFontSize((editor_cfg.font_size + 1.0).min(36.0)),
        ),
        (
            "Tabstop",
            editor_cfg.tabstop.to_string(),
            SettingsAction::SetTabStop(editor_cfg.tabstop.saturating_sub(1).max(1)),
            SettingsAction::SetTabStop((editor_cfg.tabstop + 1).min(16)),
        ),
        (
            "Scrolloff",
            editor_cfg.scrolloff.to_string(),
            SettingsAction::SetScrollOff(editor_cfg.scrolloff.saturating_sub(1)),
            SettingsAction::SetScrollOff((editor_cfg.scrolloff + 1).min(30)),
        ),
    ];

    let step_gap = 8.0;
    let step_w = (card_rect.width() - 40.0 - step_gap * 2.0) / 3.0;
    for (idx, (label, val_str, dec_action, inc_action)) in steppers.into_iter().enumerate() {
        let sx = card_rect.min.x + 20.0 + idx as f32 * (step_w + step_gap);
        let box_rect = snap_rect_to_pixels(
            Rect::from_min_size(Pos2::new(sx, y), Vec2::new(step_w, 46.0)),
            ppp,
        );
        painter.rect_filled(box_rect, CornerRadius::same(8), sub_bg);
        painter.rect_stroke(
            box_rect,
            CornerRadius::same(8),
            Stroke::new(1.0 / ppp, border),
            StrokeKind::Inside,
        );
        painter.text(
            Pos2::new(box_rect.min.x + 10.0, box_rect.min.y + 13.0),
            egui::Align2::LEFT_CENTER,
            label,
            FontId::proportional(10.5),
            muted,
        );
        painter.text(
            Pos2::new(box_rect.min.x + 10.0, box_rect.min.y + 32.0),
            egui::Align2::LEFT_CENTER,
            val_str,
            FontId::monospace(12.5),
            fg,
        );

        let dec_rect = Rect::from_min_size(
            Pos2::new(box_rect.max.x - 52.0, box_rect.min.y + 18.0),
            Vec2::new(22.0, 22.0),
        );
        let inc_rect = Rect::from_min_size(
            Pos2::new(box_rect.max.x - 27.0, box_rect.min.y + 18.0),
            Vec2::new(22.0, 22.0),
        );
        for (btn_rect, sym, btn_act) in [
            (dec_rect, "−", dec_action),
            (inc_rect, "+", inc_action),
        ] {
            let hov = hover_pos.is_some_and(|p| btn_rect.contains(p));
            painter.rect_filled(
                btn_rect,
                CornerRadius::same(5),
                if hov { hover_bg } else { card_bg },
            );
            painter.rect_stroke(
                btn_rect,
                CornerRadius::same(5),
                Stroke::new(1.0 / ppp, border),
                StrokeKind::Inside,
            );
            painter.text(
                btn_rect.center(),
                egui::Align2::CENTER_CENTER,
                sym,
                FontId::proportional(13.0),
                fg,
            );
            if hov {
                hovering_clickable = true;
            }
            if primary_click.is_some_and(|p| btn_rect.contains(p)) {
                action = btn_act;
            }
        }
    }

    // 5. Bottom Config.toml action bar.
    let footer_top = card_rect.max.y - 50.0;
    painter.hline(
        (card_rect.min.x + 16.0)..=(card_rect.max.x - 16.0),
        footer_top,
        Stroke::new(1.0 / ppp, border),
    );

    let btn_y = footer_top + 11.0;
    let edit_btn = snap_rect_to_pixels(
        Rect::from_min_size(Pos2::new(card_rect.min.x + 20.0, btn_y), Vec2::new(132.0, 28.0)),
        ppp,
    );
    let reload_btn = snap_rect_to_pixels(
        Rect::from_min_size(Pos2::new(edit_btn.max.x + 8.0, btn_y), Vec2::new(82.0, 28.0)),
        ppp,
    );
    let save_btn = snap_rect_to_pixels(
        Rect::from_min_size(
            Pos2::new(card_rect.max.x - 156.0, btn_y),
            Vec2::new(136.0, 28.0),
        ),
        ppp,
    );

    for (rect, label, is_primary, btn_act) in [
        (edit_btn, "Edit config.toml", false, SettingsAction::EditConfigFile),
        (reload_btn, "Reload", false, SettingsAction::ReloadConfig),
        (save_btn, "Save as Default", true, SettingsAction::SaveConfig),
    ] {
        let hov = hover_pos.is_some_and(|p| rect.contains(p));
        let bg = if is_primary {
            if hov {
                accent.linear_multiply(1.1)
            } else {
                accent
            }
        } else if hov {
            hover_bg
        } else {
            sub_bg
        };
        painter.rect_filled(rect, CornerRadius::same(7), bg);
        if !is_primary {
            painter.rect_stroke(
                rect,
                CornerRadius::same(7),
                Stroke::new(1.0 / ppp, border),
                StrokeKind::Inside,
            );
        }
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            label,
            FontId::proportional(12.0),
            if is_primary { Color32::WHITE } else { fg },
        );
        if hov {
            hovering_clickable = true;
        }
        if primary_click.is_some_and(|p| rect.contains(p)) {
            action = btn_act;
        }
    }

    (action, hovering_clickable)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_panel_renders_and_closes_on_outside_click() {
        let ctx = egui::Context::default();
        let cfg = EditorConfig::default();
        let theme = Theme::macos_dark();
        let mut act = SettingsAction::None;
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            let painter = ctx.layer_painter(egui::LayerId::background());
            let vp = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0));
            let (a, _) = paint_settings_panel(&painter, vp, &cfg, &theme, None, Some(Pos2::new(4.0, 4.0)));
            act = a;
        });
        assert_eq!(act, SettingsAction::Close);
    }
}
