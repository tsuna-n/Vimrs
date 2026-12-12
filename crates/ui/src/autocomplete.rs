//! Lightweight macOS-styled floating autocomplete popup for HTML, CSS, and Tailwind CSS
//! (with live RGB color swatch previews for Tailwind colors).

use egui::{Color32, CornerRadius, FontId, Pos2, Rect, Stroke, StrokeKind, Vec2};
use vimrs::config::Theme;
use vimrs::web_assist::{CompletionItem, CompletionKind};

use crate::grid::{snap_rect_to_pixels, to_color32};

/// Maximum number of completion rows shown simultaneously to keep the popup compact.
const MAX_VISIBLE_ITEMS: usize = 8;
/// Row height in logical pixels.
const ITEM_HEIGHT: f32 = 25.0;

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
    let is_light = theme.is_light();
    let count = items.len().min(MAX_VISIBLE_ITEMS);
    let selected = selected_idx.min(items.len().saturating_sub(1));

    // Keep selected item visible in sliding window.
    let window_start = if selected >= count {
        selected + 1 - count
    } else {
        0
    };
    let visible = &items[window_start..(window_start + count).min(items.len())];

    let popup_w = 340.0_f32.min((bounds.width() - 24.0).max(200.0));
    let popup_h = visible.len() as f32 * ITEM_HEIGHT + 8.0;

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

    // Subtle macOS layered shadow.
    for (expand, alpha) in [(6.0, 12_u8), (2.5, 22_u8)] {
        painter.rect_filled(
            rect.expand(expand).translate(Vec2::new(0.0, expand * 0.4)),
            CornerRadius::same(10),
            Color32::from_rgba_unmultiplied(0, 0, 0, alpha),
        );
    }

    let bg = if is_light {
        Color32::from_rgb(0xFC, 0xFC, 0xFE)
    } else {
        Color32::from_rgb(0x28, 0x29, 0x31)
    };
    let border = to_color32(theme.ui.split_border);
    let fg = to_color32(theme.ui.foreground);
    let muted = to_color32(theme.ui.gutter_fg);
    let accent = to_color32(theme.ui.split_border_active);
    let sel_bg = Color32::from_rgba_unmultiplied(
        accent.r(),
        accent.g(),
        accent.b(),
        if is_light { 0x22 } else { 0x34 },
    );
    let hover_bg = if is_light {
        Color32::from_rgba_unmultiplied(0x00, 0x00, 0x00, 0x0B)
    } else {
        Color32::from_rgba_unmultiplied(0xFF, 0xFF, 0xFF, 0x0F)
    };

    painter.rect_filled(rect, CornerRadius::same(8), bg);
    painter.rect_stroke(
        rect,
        CornerRadius::same(8),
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
            clip.rect_filled(row_rect, CornerRadius::same(5), sel_bg);
        } else if is_hovered {
            clip.rect_filled(row_rect, CornerRadius::same(5), hover_bg);
        }

        let cy = row_rect.center().y;
        let badge_rect =
            Rect::from_center_size(Pos2::new(row_rect.min.x + 13.0, cy), Vec2::splat(16.0));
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
            let kind_col = match item.kind {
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
            clip.rect_filled(
                badge_rect,
                CornerRadius::same(4),
                Color32::from_rgba_unmultiplied(kind_col.r(), kind_col.g(), kind_col.b(), 0x26),
            );
            clip.text(
                badge_rect.center(),
                egui::Align2::CENTER_CENTER,
                item.kind.badge(),
                badge_font.clone(),
                kind_col,
            );
        }

        // Main completion label.
        let label_x = row_rect.min.x + 26.0;
        let label_galley = clip.layout_no_wrap(item.label.clone(), label_font.clone(), fg);
        let label_end_x = label_x + label_galley.size().x;
        clip.galley(
            Pos2::new(label_x, cy - label_galley.size().y * 0.5),
            label_galley,
            fg,
        );

        // Right-aligned CSS/HTML detail preview (clipped safely so it never overlaps label).
        let detail_min_x = (label_end_x + 10.0).min(row_rect.max.x - 8.0);
        if row_rect.max.x - detail_min_x > 40.0 {
            let detail_clip = clip.with_clip_rect(Rect::from_min_max(
                Pos2::new(detail_min_x, row_rect.min.y),
                Pos2::new(row_rect.max.x - 6.0, row_rect.max.y),
            ));
            detail_clip.text(
                Pos2::new(row_rect.max.x - 6.0, cy),
                egui::Align2::RIGHT_CENTER,
                &item.detail,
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

    (clicked, hovering)
}
