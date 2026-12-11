//! Lightweight SF-Symbols-inspired vector icons painted directly with `egui::Painter`.
//!
//! Zero bitmap/texture allocations: every icon is drawn from minimal geometric primitives
//! so RAM usage stays constant and glyphs remain razor-sharp at any HiDPI scale factor.

use egui::{Color32, CornerRadius, Pos2, Rect, Stroke, StrokeKind, Vec2};

/// Standard thin SF-Symbol-like stroke width in logical pixels.
const ICON_STROKE: f32 = 1.35;

/// macOS traffic-light semantic fill colors.
pub const TRAFFIC_CLOSE: Color32 = Color32::from_rgb(0xFF, 0x5F, 0x57);
/// macOS minimize traffic-light amber.
pub const TRAFFIC_MINIMIZE: Color32 = Color32::from_rgb(0xFE, 0xBC, 0x2E);
/// macOS zoom/maximize traffic-light green.
pub const TRAFFIC_MAXIMIZE: Color32 = Color32::from_rgb(0x28, 0xC8, 0x40);

/// Paints a macOS traffic-light button circle and, when `show_glyph` is `true`, its inner symbol.
pub fn paint_traffic_light(
    painter: &egui::Painter,
    center: Pos2,
    radius: f32,
    fill: Color32,
    border: Color32,
    show_glyph: bool,
    kind: TrafficLightKind,
) {
    painter.circle_filled(center, radius, fill);
    painter.circle_stroke(center, radius, Stroke::new(0.75_f32, border));

    if !show_glyph {
        return;
    }
    let glyph_color = Color32::from_rgba_unmultiplied(0x20, 0x10, 0x10, 0xCC);
    let r = radius * 0.48;
    let stroke = Stroke::new(1.25_f32, glyph_color);
    match kind {
        TrafficLightKind::Close => {
            painter.line_segment(
                [Pos2::new(center.x - r, center.y - r), Pos2::new(center.x + r, center.y + r)],
                stroke,
            );
            painter.line_segment(
                [Pos2::new(center.x + r, center.y - r), Pos2::new(center.x - r, center.y + r)],
                stroke,
            );
        }
        TrafficLightKind::Minimize => {
            painter.line_segment(
                [Pos2::new(center.x - r * 1.15, center.y), Pos2::new(center.x + r * 1.15, center.y)],
                stroke,
            );
        }
        TrafficLightKind::Maximize => {
            painter.line_segment(
                [Pos2::new(center.x - r, center.y), Pos2::new(center.x + r, center.y)],
                stroke,
            );
            painter.line_segment(
                [Pos2::new(center.x, center.y - r), Pos2::new(center.x, center.y + r)],
                stroke,
            );
        }
    }
}

/// Identifies one of the three macOS window control traffic lights.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrafficLightKind {
    /// Red close dot.
    Close,
    /// Yellow minimize dot.
    Minimize,
    /// Green zoom/maximize dot.
    Maximize,
}

/// Paints an SF-Symbols-style `sidebar.left` icon inside `rect`.
pub fn paint_sidebar_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let icon = Rect::from_center_size(rect.center(), Vec2::new(14.0, 11.5));
    let stroke = Stroke::new(ICON_STROKE, color);
    painter.rect_stroke(icon, CornerRadius::same(2), stroke, StrokeKind::Inside);
    let divider_x = icon.min.x + 4.8;
    painter.line_segment(
        [Pos2::new(divider_x, icon.min.y + 1.0), Pos2::new(divider_x, icon.max.y - 1.0)],
        stroke,
    );
    // Tiny sidebar indicator dashes.
    let dash_stroke = Stroke::new(1.0_f32, color);
    for row in 0..2 {
        let y = icon.min.y + 3.8 + row as f32 * 3.0;
        painter.line_segment(
            [Pos2::new(icon.min.x + 2.0, y), Pos2::new(divider_x - 1.4, y)],
            dash_stroke,
        );
    }
}

/// Paints a crisp magnifying glass search icon inside `rect`.
pub fn paint_search_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let c = rect.center() + Vec2::new(-1.2, -1.2);
    let r = 4.2;
    let stroke = Stroke::new(ICON_STROKE, color);
    painter.circle_stroke(c, r, stroke);
    let handle_start = c + Vec2::new(r * 0.72, r * 0.72);
    let handle_end = c + Vec2::new(r + 2.7, r + 2.7);
    painter.line_segment([handle_start, handle_end], stroke);
}

/// Paints a vertical split-pane icon inside `rect`.
pub fn paint_split_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let icon = Rect::from_center_size(rect.center(), Vec2::new(14.0, 11.5));
    let stroke = Stroke::new(ICON_STROKE, color);
    painter.rect_stroke(icon, CornerRadius::same(2), stroke, StrokeKind::Inside);
    let mid_x = icon.center().x;
    painter.line_segment(
        [Pos2::new(mid_x, icon.min.y + 1.0), Pos2::new(mid_x, icon.max.y - 1.0)],
        stroke,
    );
}

/// Paints a clean save (tray + downward arrow) icon inside `rect`, with an optional dirty dot.
pub fn paint_save_icon(painter: &egui::Painter, rect: Rect, color: Color32, accent_dot: Option<Color32>) {
    let c = rect.center();
    let stroke = Stroke::new(ICON_STROKE, color);
    // Downward arrow shaft + head.
    painter.line_segment([Pos2::new(c.x, c.y - 5.2), Pos2::new(c.x, c.y + 1.4)], stroke);
    painter.line_segment([Pos2::new(c.x - 2.8, c.y - 1.2), Pos2::new(c.x, c.y + 1.6)], stroke);
    painter.line_segment([Pos2::new(c.x + 2.8, c.y - 1.2), Pos2::new(c.x, c.y + 1.6)], stroke);
    // Tray U-shape.
    let left = c.x - 5.5;
    let right = c.x + 5.5;
    let top = c.y + 1.5;
    let bot = c.y + 5.0;
    painter.line_segment([Pos2::new(left, top), Pos2::new(left, bot)], stroke);
    painter.line_segment([Pos2::new(left, bot), Pos2::new(right, bot)], stroke);
    painter.line_segment([Pos2::new(right, top), Pos2::new(right, bot)], stroke);

    if let Some(dot_color) = accent_dot {
        painter.circle_filled(Pos2::new(c.x + 5.2, c.y - 4.8), 2.3, dot_color);
    }
}

/// Paints a Sun (when currently dark, click for light) or Moon (when currently light, click for dark) icon.
pub fn paint_theme_icon(painter: &egui::Painter, rect: Rect, color: Color32, is_currently_light: bool) {
    let c = rect.center();
    let stroke = Stroke::new(ICON_STROKE, color);
    if is_currently_light {
        // Crescent moon: outer circle with inner cutout arc approximation.
        painter.circle_stroke(c, 4.6, stroke);
        painter.circle_filled(c + Vec2::new(-1.5, 0.2), 2.1, color);
    } else {
        // Minimal SF-style sun.
        painter.circle_stroke(c, 3.0, stroke);
        let ray_in = 4.7;
        let ray_out = 6.2;
        for step in 0..8 {
            let angle = (step as f32) * std::f32::consts::FRAC_PI_4;
            let dir = Vec2::new(angle.cos(), angle.sin());
            painter.line_segment([c + dir * ray_in, c + dir * ray_out], Stroke::new(1.2_f32, color));
        }
    }
}

/// Paints a compact `+` icon inside `rect`.
pub fn paint_plus_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let c = rect.center();
    let r = 4.2;
    let stroke = Stroke::new(ICON_STROKE, color);
    painter.line_segment([Pos2::new(c.x - r, c.y), Pos2::new(c.x + r, c.y)], stroke);
    painter.line_segment([Pos2::new(c.x, c.y - r), Pos2::new(c.x, c.y + r)], stroke);
}

/// Paints a compact `×` close icon inside `rect`.
pub fn paint_close_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let c = rect.center();
    let r = 3.2;
    let stroke = Stroke::new(1.25_f32, color);
    painter.line_segment(
        [Pos2::new(c.x - r, c.y - r), Pos2::new(c.x + r, c.y + r)],
        stroke,
    );
    painter.line_segment(
        [Pos2::new(c.x + r, c.y - r), Pos2::new(c.x - r, c.y + r)],
        stroke,
    );
}

/// Paints a help/shortcuts `?` circle icon inside `rect`.
pub fn paint_help_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let c = rect.center();
    painter.circle_stroke(c, 5.8, Stroke::new(1.25_f32, color));
    painter.text(
        c + Vec2::new(0.0, 0.3),
        egui::Align2::CENTER_CENTER,
        "?",
        egui::FontId::proportional(9.5),
        color,
    );
}

/// Paints a minimal disclosure chevron pointing right (collapsed) or down (expanded).
pub fn paint_chevron_icon(painter: &egui::Painter, center: Pos2, expanded: bool, color: Color32) {
    let stroke = Stroke::new(1.25_f32, color);
    if expanded {
        painter.line_segment(
            [Pos2::new(center.x - 3.0, center.y - 1.5), Pos2::new(center.x, center.y + 1.8)],
            stroke,
        );
        painter.line_segment(
            [Pos2::new(center.x, center.y + 1.8), Pos2::new(center.x + 3.0, center.y - 1.5)],
            stroke,
        );
    } else {
        painter.line_segment(
            [Pos2::new(center.x - 1.5, center.y - 3.0), Pos2::new(center.x + 1.8, center.y)],
            stroke,
        );
        painter.line_segment(
            [Pos2::new(center.x + 1.8, center.y), Pos2::new(center.x - 1.5, center.y + 3.0)],
            stroke,
        );
    }
}

/// Paints a clean minimal folder outline centered at `center`.
pub fn paint_folder_icon(painter: &egui::Painter, center: Pos2, color: Color32) {
    let r = Rect::from_center_size(center + Vec2::new(0.0, 0.8), Vec2::new(11.0, 8.0));
    let stroke = Stroke::new(1.2_f32, color);
    painter.rect_stroke(r, CornerRadius::same(2), stroke, StrokeKind::Inside);
    let tab = Rect::from_min_size(Pos2::new(r.min.x, r.min.y - 2.0), Vec2::new(5.0, 2.5));
    painter.rect_filled(tab, CornerRadius::same(1), color);
}

/// Paints a clean minimal file/document outline centered at `center`.
pub fn paint_file_icon(painter: &egui::Painter, center: Pos2, color: Color32) {
    let r = Rect::from_center_size(center, Vec2::new(8.8, 10.8));
    let stroke = Stroke::new(1.2_f32, color);
    painter.rect_stroke(r, CornerRadius::same(1), stroke, StrokeKind::Inside);
    // Two subtle text lines inside the document icon.
    let line_stroke = Stroke::new(0.95_f32, color);
    painter.line_segment(
        [Pos2::new(r.min.x + 2.2, r.min.y + 4.0), Pos2::new(r.max.x - 2.2, r.min.y + 4.0)],
        line_stroke,
    );
    painter.line_segment(
        [Pos2::new(r.min.x + 2.2, r.min.y + 6.8), Pos2::new(r.max.x - 3.4, r.min.y + 6.8)],
        line_stroke,
    );
}

/// Paints a VS Code-inspired 4-block Extensions icon inside `rect`.
pub fn paint_extensions_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let c = rect.center();
    let stroke = Stroke::new(1.25_f32, color);
    let sq = 4.6;
    // Bottom-left, top-left, bottom-right aligned grid blocks + detached top-right block.
    let blocks = [
        Rect::from_min_size(Pos2::new(c.x - 5.6, c.y - 5.2), Vec2::splat(sq)),
        Rect::from_min_size(Pos2::new(c.x - 5.6, c.y + 0.8), Vec2::splat(sq)),
        Rect::from_min_size(Pos2::new(c.x + 0.4, c.y + 0.8), Vec2::splat(sq)),
        Rect::from_min_size(Pos2::new(c.x + 1.4, c.y - 6.0), Vec2::splat(sq)),
    ];
    for b in blocks {
        painter.rect_stroke(b, CornerRadius::same(1), stroke, StrokeKind::Inside);
    }
}

/// Paints a macOS Settings (sliders) icon inside `rect`.
pub fn paint_settings_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let c = rect.center();
    let stroke = Stroke::new(1.25_f32, color);
    let rows = [(-3.6_f32, 2.0_f32), (0.0_f32, -2.2_f32), (3.6_f32, 1.4_f32)];
    for (dy, knob_dx) in rows {
        let y = c.y + dy;
        painter.line_segment([Pos2::new(c.x - 5.8, y), Pos2::new(c.x + 5.8, y)], stroke);
        painter.circle_filled(Pos2::new(c.x + knob_dx, y), 1.9, color);
    }
}

/// Paints a crisp Play (`▶`) triangle icon inside `rect` for `:Runcode`.
pub fn paint_play_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let c = rect.center();
    let pts = vec![
        Pos2::new(c.x - 3.6, c.y - 4.8),
        Pos2::new(c.x + 5.0, c.y),
        Pos2::new(c.x - 3.6, c.y + 4.8),
    ];
    painter.add(egui::Shape::convex_polygon(pts, color, Stroke::NONE));
}
