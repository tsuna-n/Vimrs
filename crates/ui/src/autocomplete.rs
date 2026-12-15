//! Lightweight macOS-styled floating autocomplete popup for HTML, CSS, and Tailwind CSS
//! (with live RGB color swatch previews for Tailwind colors).

use egui::{Color32, CornerRadius, FontId, Pos2, Rect, Stroke, StrokeKind, Vec2};
use vimrs::config::Theme;
use vimrs::web_assist::{CompletionItem, CompletionKind};

use crate::grid::{snap_rect_to_pixels, to_color32};
use crate::ui_theme::{
    blend_color, member_text_color, truncate_text_to_width, with_alpha, AiPalette,
};

/// Maximum number of completion rows shown simultaneously to keep the popup compact.
const MAX_VISIBLE_ITEMS: usize = 8;
/// Row height in logical pixels.
const ITEM_HEIGHT: f32 = 25.0;
/// Footer height for keyboard hints and item counter.
const FOOTER_HEIGHT: f32 = 20.0;

/// Paints the floating autocomplete menu anchored cleanly near `cursor_rect` inside `bounds`.
///
/// Returns `Some(index)` if the user clicked an item in the list, plus `hovering_clickable`.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn paint_autocomplete_popup(
    painter: &egui::Painter,
    bounds: Rect,
    cursor_rect: Rect,
    items: &[CompletionItem],
    selected_idx: usize,
    theme: &Theme,
    hover_pos: Option<Pos2>,
    primary_click: Option<Pos2>,
) -> (Option<usize>, bool) {
    if items.is_empty() {
        return (None, false);
    }

    let ppp = painter.pixels_per_point().max(1.0);
    let palette = AiPalette::from_theme(theme);
    let is_light = palette.is_light;
    let count = items.len().min(MAX_VISIBLE_ITEMS);
    let selected = selected_idx.min(items.len().saturating_sub(1));

    // Keep selected item visible in sliding window.
    let window_start = if selected >= count {
        selected + 1 - count
    } else {
        0
    };
    let visible = &items[window_start..(window_start + count).min(items.len())];

    let popup_w = 348.0_f32.min((bounds.width() - 24.0).max(200.0));
    let popup_h = visible.len() as f32 * ITEM_HEIGHT + 8.0 + FOOTER_HEIGHT;

    // Place below cursor by default, flipping above if near the bottom edge.
    let x = cursor_rect.min.x.clamp(
        bounds.min.x + 6.0,
        (bounds.max.x - popup_w - 6.0).max(bounds.min.x + 6.0),
    );
    let y = if cursor_rect.max.y + 4.0 + popup_h <= bounds.max.y {
        cursor_rect.max.y + 4.0
    } else {
        (cursor_rect.min.y - 4.0 - popup_h).max(bounds.min.y + 4.0)
    };
    let rect = snap_rect_to_pixels(
        Rect::from_min_size(Pos2::new(x, y), Vec2::new(popup_w, popup_h)),
        ppp,
    );

    // Subtle macOS layered shadow derived from semantic theme shadow token.
    for (expand, alpha) in [(6.0, 12_u8), (2.5, 22_u8)] {
        painter.rect_filled(
            rect.expand(expand).translate(Vec2::new(0.0, expand * 0.4)),
            CornerRadius::same(10),
            with_alpha(palette.shadow_color, alpha),
        );
    }

    let bg = palette.elevated_bg;
    let border = palette.border_strong;
    let fg = palette.text_primary;
    let muted = palette.text_muted;
    let accent = palette.accent;
    let sel_bg = palette.pill_active_bg;
    let hover_bg = palette.hover_bg;

    painter.rect_filled(rect, CornerRadius::same(9), bg);
    painter.rect_stroke(
        rect,
        CornerRadius::same(9),
        Stroke::new(1.0 / ppp, border),
        StrokeKind::Inside,
    );

    let clip = painter.with_clip_rect(rect);
    let label_font = FontId::monospace(12.0);
    let detail_font = FontId::proportional(11.0);
    let badge_font = FontId::proportional(10.0);

    let mut clicked = None;
    let mut hovering = false;

    for (offset, item) in visible.iter().enumerate() {
        let abs_idx = window_start + offset;
        let row_y = rect.min.y + 4.0 + offset as f32 * ITEM_HEIGHT;
        let row_rect = snap_rect_to_pixels(
            Rect::from_min_size(
                Pos2::new(rect.min.x + 4.0, row_y),
                Vec2::new(rect.width() - 8.0, ITEM_HEIGHT - 1.0),
            ),
            ppp,
        );
        let is_selected = abs_idx == selected;
        let is_hovered = hover_pos.is_some_and(|p| row_rect.contains(p));
        if is_selected {
            clip.rect_filled(row_rect, CornerRadius::same(6), sel_bg);
            let rail = snap_rect_to_pixels(
                Rect::from_min_size(
                    Pos2::new(row_rect.min.x + 1.0, row_rect.min.y + 4.0),
                    Vec2::new(2.5, (row_rect.height() - 8.0).max(4.0)),
                ),
                ppp,
            );
            clip.rect_filled(rail, CornerRadius::same(2), accent);
        } else if is_hovered {
            clip.rect_filled(row_rect, CornerRadius::same(6), hover_bg);
        }

        let cy = row_rect.center().y;
        let badge_rect =
            Rect::from_center_size(Pos2::new(row_rect.min.x + 15.0, cy), Vec2::splat(16.0));
        if let Some(swatch) = item.color_swatch {
            // Live Tailwind RGB color swatch!
            clip.rect_filled(
                badge_rect.shrink(1.5),
                CornerRadius::same(4),
                to_color32(swatch),
            );
            clip.rect_stroke(
                badge_rect.shrink(1.5),
                CornerRadius::same(4),
                Stroke::new(0.8_f32, border),
                StrokeKind::Inside,
            );
        } else {
            let raw_kind_col = match item.kind {
                CompletionKind::Tailwind => Color32::from_rgb(0x38, 0xBD, 0xF8),
                CompletionKind::HtmlTag => Color32::from_rgb(0xFF, 0x7A, 0xB2),
                CompletionKind::HtmlAttr => Color32::from_rgb(0xFF, 0xB8, 0x6C),
                CompletionKind::CssProp => Color32::from_rgb(0x66, 0xD4, 0xCF),
                CompletionKind::CssValue => Color32::from_rgb(0x98, 0xC3, 0x79),
                CompletionKind::Snippet => accent,
                CompletionKind::Keyword => Color32::from_rgb(0xC7, 0x92, 0xEA),
                CompletionKind::Variable => Color32::from_rgb(0x9C, 0xDC, 0xFE),
                CompletionKind::Function => Color32::from_rgb(0xF4, 0xB1, 0x6A),
                CompletionKind::Type => Color32::from_rgb(0x7E, 0xE7, 0x87),
                CompletionKind::Module => Color32::from_rgb(0xE8, 0xA4, 0xC8),
            };
            let kind_fg = member_text_color(raw_kind_col, is_light);
            let badge_surface = if is_selected { sel_bg } else { bg };
            let badge_fill = blend_color(
                badge_surface,
                raw_kind_col,
                if is_light { 0.14 } else { 0.18 },
            );
            clip.rect_filled(badge_rect, CornerRadius::same(4), badge_fill);
            clip.text(
                badge_rect.center(),
                egui::Align2::CENTER_CENTER,
                item.kind.badge(),
                badge_font.clone(),
                kind_fg,
            );
        }

        // Main completion label (safely truncated if overly wide).
        let label_x = row_rect.min.x + 28.0;
        let max_label_w = (row_rect.max.x - label_x - 8.0).max(24.0);
        let display_label = truncate_text_to_width(&clip, &item.label, &label_font, max_label_w);
        let label_galley = clip.layout_no_wrap(display_label, label_font.clone(), fg);
        let label_end_x = label_x + label_galley.size().x;
        clip.galley(
            Pos2::new(label_x, cy - label_galley.size().y * 0.5),
            label_galley,
            fg,
        );

        // Right-aligned CSS/HTML detail preview (ellipsis-truncated so it never overlaps label).
        let detail_min_x = (label_end_x + 10.0).min(row_rect.max.x - 8.0);
        let detail_avail_w = row_rect.max.x - 6.0 - detail_min_x;
        if detail_avail_w > 40.0 && !item.detail.is_empty() {
            let display_detail =
                truncate_text_to_width(&clip, &item.detail, &detail_font, detail_avail_w);
            clip.text(
                Pos2::new(row_rect.max.x - 6.0, cy),
                egui::Align2::RIGHT_CENTER,
                display_detail,
                detail_font.clone(),
                muted,
            );
        }

        if is_hovered {
            hovering = true;
        }
        if primary_click.is_some_and(|p| row_rect.contains(p)) {
            clicked = Some(abs_idx);
        }
    }

    // Subtle footer strip showing item position and keyboard hints.
    let footer_top = rect.max.y - FOOTER_HEIGHT;
    clip.hline(
        (rect.min.x + 6.0)..=(rect.max.x - 6.0),
        footer_top,
        Stroke::new(1.0 / ppp, palette.border),
    );
    let footer_cy = footer_top + FOOTER_HEIGHT * 0.5;
    let footer_font = FontId::proportional(10.0);
    clip.text(
        Pos2::new(rect.min.x + 10.0, footer_cy),
        egui::Align2::LEFT_CENTER,
        format!("{}/{}", selected + 1, items.len()),
        FontId::monospace(10.0),
        muted,
    );
    clip.text(
        Pos2::new(rect.max.x - 10.0, footer_cy),
        egui::Align2::RIGHT_CENTER,
        "↑↓ Move · Tab Accept · Esc Close",
        footer_font,
        muted,
    );

    (clicked, hovering)
}

#[cfg(test)]
mod tests {
    use super::*;
    use vimrs::config::Color;

    #[test]
    fn autocomplete_popup_renders_footer_badges_and_clicks_in_dark_and_light() {
        let items = vec![
            CompletionItem {
                label: String::from("bg-sky-500"),
                insert_text: String::from("bg-sky-500"),
                detail: String::from("background-color: #0ea5e9;"),
                kind: CompletionKind::Tailwind,
                color_swatch: Some(Color::rgb(0x0E, 0xA5, 0xE9)),
                cursor_back_chars: 0,
                replace_start_col: 0,
            },
            CompletionItem {
                label: String::from("render_component_with_long_identifier"),
                insert_text: String::from("render_component_with_long_identifier"),
                detail: String::from("fn(&mut Ui) -> Response"),
                kind: CompletionKind::Function,
                color_swatch: None,
                cursor_back_chars: 0,
                replace_start_col: 0,
            },
        ];

        for theme in [Theme::macos_dark(), Theme::macos_light()] {
            let ctx = egui::Context::default();
            let mut clicked = None;
            let mut hovering = false;
            let out = ctx.run(egui::RawInput::default(), |ctx| {
                let painter = ctx.layer_painter(egui::LayerId::background());
                let bounds = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 500.0));
                let cursor = Rect::from_min_size(Pos2::new(100.0, 80.0), Vec2::new(8.0, 18.0));
                let click_pt = Pos2::new(140.0, cursor.max.y + 4.0 + 4.0 + ITEM_HEIGHT + 10.0);
                let res = paint_autocomplete_popup(
                    &painter,
                    bounds,
                    cursor,
                    &items,
                    0,
                    &theme,
                    Some(click_pt),
                    Some(click_pt),
                );
                clicked = res.0;
                hovering = res.1;
            });
            assert!(!out.shapes.is_empty());
            assert_eq!(clicked, Some(1));
            assert!(hovering);
        }
    }
}
