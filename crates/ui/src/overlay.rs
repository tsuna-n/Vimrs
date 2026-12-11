//! Floating macOS HUD overlay for quick keyboard/mouse shortcuts.
//!
//! Painted purely with `egui::Painter` primitives so it adds zero persistent memory overhead.

use egui::{Color32, CornerRadius, FontId, Pos2, Rect, Stroke, StrokeKind, Vec2};
use vimrs::config::Theme;

use crate::grid::{snap_rect_to_pixels, to_color32};
use crate::icons::paint_close_icon;

/// Shortcut entry shown in the macOS quick-reference HUD.
const SHORTCUT_ITEMS: &[(&str, &str)] = &[
    ("Ctrl+Shift+V  /  Status Pill", "Switch Standard (Easy) ⇄ Vim Mode"),
    ("Ctrl+C / X / V  ·  Z / Y", "Copy / Cut / Paste  ·  Undo / Redo"),
    ("Ctrl+S  ·  Ctrl+F", "Save / Save As  ·  Find in file"),
    ("Ctrl+/  ·  Ctrl+D", "Toggle comment  ·  Duplicate line"),
    ("Tab / Shift+Tab", "Indent / Dedent selected lines"),
    ("Mouse Drag / Double-Click", "Select text / Select word"),
    ("Ctrl+Shift+P  /  :", "Open Spotlight Command Palette"),
    (":Runcode  /  Play ▶", "Save & run code in Kitty terminal"),
    ("Ctrl+Shift+X  /  Ctrl+,", "VS Code Themes  /  Settings"),
    ("F2  /  Shift+Wheel", "Toggle File Sidebar  /  Horizontal scroll"),
    ("Vim: h/u/j/k · l · Space", "Move · Undo · Leader + Thai Kedmanee"),
    ("F1  /  Esc", "Toggle or close this panel"),
];

/// Paints the centered floating shortcuts HUD over `viewport_rect`.
///
/// Returns `true` if the user clicked the close button or outside the card to dismiss it.
#[must_use]
pub fn paint_help_overlay(
    painter: &egui::Painter,
    viewport_rect: Rect,
    theme: &Theme,
    hover_pos: Option<Pos2>,
    primary_click: Option<Pos2>,
) -> bool {
    let ppp = painter.pixels_per_point().max(1.0);
    let is_light = theme.is_light();

    // Subtle macOS sheet backdrop dim.
    let backdrop = if is_light {
        Color32::from_rgba_unmultiplied(0x00, 0x00, 0x00, 0x26)
    } else {
        Color32::from_rgba_unmultiplied(0x00, 0x00, 0x00, 0x66)
    };
    painter.rect_filled(viewport_rect, CornerRadius::ZERO, backdrop);

    let card_w = 480.0_f32.min((viewport_rect.width() - 32.0).max(260.0));
    let card_h = 398.0_f32.min((viewport_rect.height() - 32.0).max(200.0));
    let card_rect = snap_rect_to_pixels(
        Rect::from_center_size(viewport_rect.center(), Vec2::new(card_w, card_h)),
        ppp,
    );

    // Soft layered drop shadow.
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
        Color32::from_rgb(0x28, 0x29, 0x30)
    };
    let border = to_color32(theme.ui.split_border);
    let fg = to_color32(theme.ui.foreground);
    let muted = to_color32(theme.ui.gutter_fg);
    let keycap_bg = if is_light {
        Color32::from_rgb(0xEC, 0xED, 0xF2)
    } else {
        Color32::from_rgb(0x36, 0x38, 0x42)
    };

    painter.rect_filled(card_rect, CornerRadius::same(12), card_bg);
    painter.rect_stroke(
        card_rect,
        CornerRadius::same(12),
        Stroke::new(1.0 / ppp, border),
        StrokeKind::Inside,
    );

    // Header row.
    let header_y = card_rect.min.y + 24.0;
    painter.text(
        Pos2::new(card_rect.min.x + 20.0, header_y),
        egui::Align2::LEFT_CENTER,
        "Quick Shortcuts",
        FontId::proportional(15.0),
        fg,
    );
    painter.text(
        Pos2::new(card_rect.min.x + 144.0, header_y + 0.5),
        egui::Align2::LEFT_CENTER,
        "Vimrs",
        FontId::proportional(12.0),
        muted,
    );

    // Close button in top-right of card.
    let close_rect = Rect::from_center_size(
        Pos2::new(card_rect.max.x - 22.0, header_y),
        Vec2::splat(22.0),
    );
    if hover_pos.is_some_and(|p| close_rect.contains(p)) {
        painter.rect_filled(close_rect, CornerRadius::same(6), keycap_bg);
    }
    paint_close_icon(painter, close_rect, muted);

    // Hairline divider under header.
    painter.hline(
        (card_rect.min.x + 16.0)..=(card_rect.max.x - 16.0),
        card_rect.min.y + 44.0,
        Stroke::new(1.0 / ppp, border),
    );

    // Shortcut rows.
    let mut y = card_rect.min.y + 62.0;
    let key_font = FontId::monospace(11.5);
    let desc_font = FontId::proportional(12.5);
    let row_step = 26.5;

    for &(keys, desc) in SHORTCUT_ITEMS {
        if y + 12.0 > card_rect.max.y - 12.0 {
            break;
        }
        let key_galley = painter.layout_no_wrap(keys.to_owned(), key_font.clone(), fg);
        let pill_rect = Rect::from_min_size(
            Pos2::new(card_rect.min.x + 20.0, y - 9.5),
            Vec2::new(key_galley.size().x + 12.0, 19.0),
        );
        painter.rect_filled(pill_rect, CornerRadius::same(5), keycap_bg);
        painter.galley(
            Pos2::new(pill_rect.min.x + 6.0, y - key_galley.size().y * 0.5),
            key_galley,
            fg,
        );

        painter.text(
            Pos2::new(card_rect.min.x + 190.0, y),
            egui::Align2::LEFT_CENTER,
            desc,
            desc_font.clone(),
            to_color32(theme.ui.statusline_fg),
        );
        y += row_step;
    }

    primary_click.is_some_and(|p| close_rect.contains(p) || !card_rect.contains(p))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_overlay_renders_and_dismisses_on_outside_click() {
        let ctx = egui::Context::default();
        let theme = Theme::macos_dark();
        let mut dismissed = false;
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            let painter = ctx.layer_painter(egui::LayerId::background());
            let vp = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0));
            dismissed = paint_help_overlay(&painter, vp, &theme, None, Some(Pos2::new(5.0, 5.0)));
        });
        assert!(dismissed);
    }
}
