//! Floating shortcuts cheat-sheet dialog for quick keyboard and mouse reference.
//!
//! Painted purely with `egui::Painter` primitives so it adds zero persistent memory overhead.

use egui::{Color32, CornerRadius, FontId, Pos2, Rect, Stroke, StrokeKind, Vec2};
use vimrs::config::Theme;

use crate::grid::snap_rect_to_pixels;
use crate::icons::paint_close_icon;
use crate::ui_theme::{with_alpha, AiPalette};

/// Core editing and navigation shortcuts shown in the left column (or top section when narrow).
const EDITING_SHORTCUT_ITEMS: &[(&str, &str)] = &[
    ("Ctrl+Shift+V / Pill", "Switch Standard ⇄ Vim Mode"),
    ("Ctrl+C / X / V · Z / Y", "Copy / Cut / Paste · Undo / Redo"),
    ("Ctrl+S · Ctrl+F", "Save / Save As · Find in file"),
    ("Ctrl+/ · Ctrl+D", "Toggle comment · Duplicate line"),
    ("Tab / Shift+Tab", "Indent / Dedent selected lines"),
    ("Mouse Drag / Dbl-Click", "Select text / Select word"),
    ("Ctrl+Shift+P / :", "Command Palette"),
    ("F2 / Shift+Wheel", "File Sidebar / Horizontal scroll"),
    ("Vim: h/u/j/k · l · Space", "Move · Undo · Leader + Thai"),
];

/// AI Assist and workspace tool shortcuts shown in the right column.
const AI_AND_TOOLS_SHORTCUT_ITEMS: &[(&str, &str)] = &[
    (
        "Ctrl+K / :Assist",
        "AI Code Assist (Explain / Fix / Refactor)",
    ),
    ("Alt+\\", "Trigger Inline AI Suggestion"),
    ("Tab / Alt+→", "Accept AI Suggestion / Next Word"),
    (":Runcode / Play ▶", "Save & run code in Kitty terminal"),
    ("Ctrl+\\ · Ctrl+W", "Split pane vertically · Close pane / tab"),
    ("Ctrl+Shift+X / Ctrl+,", "VS Code Themes / Settings"),
    ("F1 / Esc", "Toggle or close this panel"),
];

/// Paints the centered floating shortcuts HUD over `viewport_rect`.
///
/// Uses a crisp 2-column layout on standard desktop viewports (`>= 760px`) and automatically
/// switches to a compact single-column layout on narrow windows so nothing clips or overflows.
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
    let palette = AiPalette::from_theme(theme);

    // Subtle macOS sheet backdrop dim.
    painter.rect_filled(viewport_rect, CornerRadius::ZERO, palette.shadow_color);

    let two_col = viewport_rect.width() >= 780.0;
    let max_rows = EDITING_SHORTCUT_ITEMS
        .len()
        .max(AI_AND_TOOLS_SHORTCUT_ITEMS.len());

    let (card_w, card_h) = if two_col {
        let w = 800.0_f32.min((viewport_rect.width() - 32.0).max(680.0));
        let h =
            (84.0 + max_rows as f32 * 28.0 + 16.0).min((viewport_rect.height() - 28.0).max(220.0));
        (w, h)
    } else {
        let total_rows = EDITING_SHORTCUT_ITEMS.len() + AI_AND_TOOLS_SHORTCUT_ITEMS.len();
        let w = 480.0_f32.min((viewport_rect.width() - 24.0).max(260.0));
        let h = (104.0 + total_rows as f32 * 23.0 + 16.0)
            .min((viewport_rect.height() - 24.0).max(220.0));
        (w, h)
    };

    let card_rect = snap_rect_to_pixels(
        Rect::from_center_size(viewport_rect.center(), Vec2::new(card_w, card_h)),
        ppp,
    );

    // Crisp layered shadow.
    for (expand, alpha) in [(6.0, 14_u8), (3.0, 22_u8)] {
        painter.rect_filled(
            card_rect
                .expand(expand)
                .translate(Vec2::new(0.0, expand * 0.45)),
            CornerRadius::same(10),
            with_alpha(palette.shadow_color, alpha),
        );
    }

    let card_bg = palette.elevated_bg;
    let border = palette.border_strong;
    let fg = palette.text_primary;
    let muted = palette.text_muted;

    painter.rect_filled(card_rect, CornerRadius::same(8), card_bg);
    painter.rect_stroke(
        card_rect,
        CornerRadius::same(8),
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
        "Vimrs · Editor & AI",
        FontId::proportional(12.0),
        muted,
    );

    // Close button in top-right of card (26×26px meets WCAG 2.2 AA >= 24×24px pointer target).
    let close_rect = Rect::from_center_size(
        Pos2::new(card_rect.max.x - 24.0, header_y),
        Vec2::splat(26.0),
    );
    let close_hovered = hover_pos.is_some_and(|p| close_rect.contains(p));
    if close_hovered {
        painter.rect_filled(close_rect, CornerRadius::same(7), palette.hover_bg);
        painter.rect_stroke(
            close_rect,
            CornerRadius::same(7),
            Stroke::new(1.0 / ppp, palette.border_strong),
            StrokeKind::Inside,
        );
    }
    paint_close_icon(
        painter,
        close_rect.shrink(3.0),
        if close_hovered {
            palette.text_primary
        } else {
            muted
        },
    );

    // Hairline divider under header.
    painter.hline(
        (card_rect.min.x + 16.0)..=(card_rect.max.x - 16.0),
        card_rect.min.y + 44.0,
        Stroke::new(1.0 / ppp, border),
    );

    let body_top = card_rect.min.y + 56.0;
    let body_bottom = card_rect.max.y - 12.0;

    if two_col {
        let mid_x = card_rect.center().x;
        painter.vline(
            mid_x,
            (body_top - 4.0)..=body_bottom,
            Stroke::new(1.0 / ppp, border.linear_multiply(0.7)),
        );
        let left_rect = Rect::from_min_max(
            Pos2::new(card_rect.min.x + 20.0, body_top),
            Pos2::new(mid_x - 14.0, body_bottom),
        );
        let right_rect = Rect::from_min_max(
            Pos2::new(mid_x + 16.0, body_top),
            Pos2::new(card_rect.max.x - 20.0, body_bottom),
        );

        paint_shortcut_column(
            painter,
            left_rect,
            &ShortcutColumnSpec {
                heading: "EDITING & NAVIGATION",
                items: EDITING_SHORTCUT_ITEMS,
                row_step: 27.5,
                desc_offset_x: 162.0,
                heading_color: palette.text_muted,
            },
            &palette,
        );
        paint_shortcut_column(
            painter,
            right_rect,
            &ShortcutColumnSpec {
                heading: "AI ASSIST & WORKSPACE",
                items: AI_AND_TOOLS_SHORTCUT_ITEMS,
                row_step: 27.5,
                desc_offset_x: 154.0,
                heading_color: palette.accent_fg,
            },
            &palette,
        );
    } else {
        let content_rect = Rect::from_min_max(
            Pos2::new(card_rect.min.x + 16.0, body_top),
            Pos2::new(card_rect.max.x - 16.0, body_bottom),
        );
        let total_rows = EDITING_SHORTCUT_ITEMS.len() + AI_AND_TOOLS_SHORTCUT_ITEMS.len();
        let avail_h = (content_rect.height() - 40.0).max(120.0);
        let row_step = (avail_h / total_rows as f32).clamp(17.0, 23.0);

        let split_y = body_top + 18.0 + AI_AND_TOOLS_SHORTCUT_ITEMS.len() as f32 * row_step + 8.0;
        let top_rect = Rect::from_min_max(
            content_rect.min,
            Pos2::new(content_rect.max.x, split_y.min(body_bottom)),
        );
        paint_shortcut_column(
            painter,
            top_rect,
            &ShortcutColumnSpec {
                heading: "AI ASSIST & WORKSPACE",
                items: AI_AND_TOOLS_SHORTCUT_ITEMS,
                row_step,
                desc_offset_x: 152.0,
                heading_color: palette.accent_fg,
            },
            &palette,
        );
        if split_y + 24.0 < body_bottom {
            let bot_rect =
                Rect::from_min_max(Pos2::new(content_rect.min.x, split_y), content_rect.max);
            paint_shortcut_column(
                painter,
                bot_rect,
                &ShortcutColumnSpec {
                    heading: "EDITING & NAVIGATION",
                    items: EDITING_SHORTCUT_ITEMS,
                    row_step,
                    desc_offset_x: 162.0,
                    heading_color: palette.text_muted,
                },
                &palette,
            );
        }
    }

    primary_click.is_some_and(|p| close_rect.contains(p) || !card_rect.contains(p))
}

struct ShortcutColumnSpec<'a> {
    heading: &'a str,
    items: &'a [(&'a str, &'a str)],
    row_step: f32,
    desc_offset_x: f32,
    heading_color: Color32,
}

fn paint_shortcut_column(
    painter: &egui::Painter,
    col_rect: Rect,
    spec: &ShortcutColumnSpec<'_>,
    palette: &AiPalette,
) {
    let clip = painter.with_clip_rect(col_rect);
    clip.text(
        Pos2::new(col_rect.min.x, col_rect.min.y + 6.0),
        egui::Align2::LEFT_CENTER,
        spec.heading,
        FontId::proportional(10.5),
        spec.heading_color,
    );

    let key_font = FontId::monospace(10.8);
    let desc_font = FontId::proportional(11.8);
    let mut y = col_rect.min.y + 27.0;

    for &(keys, desc) in spec.items {
        if y + 9.0 > col_rect.max.y {
            break;
        }
        let key_galley =
            clip.layout_no_wrap(keys.to_owned(), key_font.clone(), palette.text_primary);
        let pill_w = key_galley.size().x + 10.0;
        let pill_rect =
            Rect::from_min_size(Pos2::new(col_rect.min.x, y - 9.0), Vec2::new(pill_w, 18.0));
        clip.rect_filled(pill_rect, CornerRadius::same(5), palette.pill_bg);
        clip.rect_stroke(
            pill_rect,
            CornerRadius::same(5),
            Stroke::new(1.0_f32, palette.border),
            StrokeKind::Inside,
        );
        clip.galley(
            Pos2::new(pill_rect.min.x + 5.0, y - key_galley.size().y * 0.5),
            key_galley,
            palette.text_primary,
        );

        let desc_x = (col_rect.min.x + spec.desc_offset_x).max(pill_rect.max.x + 8.0);
        if desc_x < col_rect.max.x - 16.0 {
            let desc_clip = clip.with_clip_rect(Rect::from_min_max(
                Pos2::new(desc_x, y - 10.0),
                Pos2::new(col_rect.max.x, y + 10.0),
            ));
            desc_clip.text(
                Pos2::new(desc_x, y),
                egui::Align2::LEFT_CENTER,
                desc,
                desc_font.clone(),
                palette.text_secondary,
            );
        }

        y += spec.row_step;
    }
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

    #[test]
    fn help_overlay_includes_ai_shortcuts_and_renders_narrow_and_light_viewports() {
        assert!(AI_AND_TOOLS_SHORTCUT_ITEMS
            .iter()
            .any(|(k, _)| k.contains("Ctrl+K")));
        assert!(AI_AND_TOOLS_SHORTCUT_ITEMS
            .iter()
            .any(|(k, _)| k.contains("Alt+\\")));
        assert!(AI_AND_TOOLS_SHORTCUT_ITEMS
            .iter()
            .any(|(k, _)| k.contains("Alt+→")));

        let ctx = egui::Context::default();
        for (vp_size, theme) in [
            (Vec2::new(1280.0, 800.0), Theme::macos_light()),
            (Vec2::new(620.0, 540.0), Theme::macos_dark()),
        ] {
            let output = ctx.run(egui::RawInput::default(), |ctx| {
                let painter = ctx.layer_painter(egui::LayerId::background());
                let vp = Rect::from_min_size(Pos2::ZERO, vp_size);
                let dismissed = paint_help_overlay(&painter, vp, &theme, None, None);
                assert!(!dismissed);
            });
            assert!(!output.shapes.is_empty());
        }
    }
}
