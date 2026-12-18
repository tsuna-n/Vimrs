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
                [
                    Pos2::new(center.x - r, center.y - r),
                    Pos2::new(center.x + r, center.y + r),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    Pos2::new(center.x + r, center.y - r),
                    Pos2::new(center.x - r, center.y + r),
                ],
                stroke,
            );
        }
        TrafficLightKind::Minimize => {
            painter.line_segment(
                [
                    Pos2::new(center.x - r * 1.15, center.y),
                    Pos2::new(center.x + r * 1.15, center.y),
                ],
                stroke,
            );
        }
        TrafficLightKind::Maximize => {
            painter.line_segment(
                [
                    Pos2::new(center.x - r, center.y),
                    Pos2::new(center.x + r, center.y),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    Pos2::new(center.x, center.y - r),
                    Pos2::new(center.x, center.y + r),
                ],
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
        [
            Pos2::new(divider_x, icon.min.y + 1.0),
            Pos2::new(divider_x, icon.max.y - 1.0),
        ],
        stroke,
    );
    // Tiny sidebar indicator dashes.
    let dash_stroke = Stroke::new(1.0_f32, color);
    for row in 0..2 {
        let y = icon.min.y + 3.8 + row as f32 * 3.0;
        painter.line_segment(
            [
                Pos2::new(icon.min.x + 2.0, y),
                Pos2::new(divider_x - 1.4, y),
            ],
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
        [
            Pos2::new(mid_x, icon.min.y + 1.0),
            Pos2::new(mid_x, icon.max.y - 1.0),
        ],
        stroke,
    );
}

/// Paints a clean save (tray + downward arrow) icon inside `rect`, with an optional dirty dot.
pub fn paint_save_icon(
    painter: &egui::Painter,
    rect: Rect,
    color: Color32,
    accent_dot: Option<Color32>,
) {
    let c = rect.center();
    let stroke = Stroke::new(ICON_STROKE, color);
    // Downward arrow shaft + head.
    painter.line_segment(
        [Pos2::new(c.x, c.y - 5.2), Pos2::new(c.x, c.y + 1.4)],
        stroke,
    );
    painter.line_segment(
        [Pos2::new(c.x - 2.8, c.y - 1.2), Pos2::new(c.x, c.y + 1.6)],
        stroke,
    );
    painter.line_segment(
        [Pos2::new(c.x + 2.8, c.y - 1.2), Pos2::new(c.x, c.y + 1.6)],
        stroke,
    );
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
pub fn paint_theme_icon(
    painter: &egui::Painter,
    rect: Rect,
    color: Color32,
    is_currently_light: bool,
) {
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
            painter.line_segment(
                [c + dir * ray_in, c + dir * ray_out],
                Stroke::new(1.2_f32, color),
            );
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
            [
                Pos2::new(center.x - 3.0, center.y - 1.5),
                Pos2::new(center.x, center.y + 1.8),
            ],
            stroke,
        );
        painter.line_segment(
            [
                Pos2::new(center.x, center.y + 1.8),
                Pos2::new(center.x + 3.0, center.y - 1.5),
            ],
            stroke,
        );
    } else {
        painter.line_segment(
            [
                Pos2::new(center.x - 1.5, center.y - 3.0),
                Pos2::new(center.x + 1.8, center.y),
            ],
            stroke,
        );
        painter.line_segment(
            [
                Pos2::new(center.x + 1.8, center.y),
                Pos2::new(center.x - 1.5, center.y + 3.0),
            ],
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
        [
            Pos2::new(r.min.x + 2.2, r.min.y + 4.0),
            Pos2::new(r.max.x - 2.2, r.min.y + 4.0),
        ],
        line_stroke,
    );
    painter.line_segment(
        [
            Pos2::new(r.min.x + 2.2, r.min.y + 6.8),
            Pos2::new(r.max.x - 3.4, r.min.y + 6.8),
        ],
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

/// Paints a crisp 4-point AI sparkle star icon inside `rect` for Code Assist & Copilot.
pub fn paint_sparkle_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let c = rect.center() + Vec2::new(-0.8, 0.4);
    let r_out = 5.4;
    let r_in = 1.65;
    let star = [
        Pos2::new(c.x, c.y - r_out),
        Pos2::new(c.x + r_in, c.y - r_in),
        Pos2::new(c.x + r_out, c.y),
        Pos2::new(c.x + r_in, c.y + r_in),
        Pos2::new(c.x, c.y + r_out),
        Pos2::new(c.x - r_in, c.y + r_in),
        Pos2::new(c.x - r_out, c.y),
        Pos2::new(c.x - r_in, c.y - r_in),
    ];
    let stroke = Stroke::new(1.2_f32, color);
    for idx in 0..star.len() {
        let next = (idx + 1) % star.len();
        painter.line_segment([star[idx], star[next]], stroke);
    }
    // Secondary mini accent sparkle at top-right.
    let m = rect.center() + Vec2::new(4.3, -4.1);
    let mini = Stroke::new(1.1_f32, color);
    painter.line_segment([Pos2::new(m.x - 1.8, m.y), Pos2::new(m.x + 1.8, m.y)], mini);
    painter.line_segment([Pos2::new(m.x, m.y - 1.8), Pos2::new(m.x, m.y + 1.8)], mini);
}

/// Paints a crisp geometric lightning-bolt Skills icon inside `rect`.
pub fn paint_skill_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let c = rect.center();
    let stroke = Stroke::new(ICON_STROKE, color);
    let pts = [
        Pos2::new(c.x + 1.2, c.y - 5.6),
        Pos2::new(c.x - 3.8, c.y + 0.4),
        Pos2::new(c.x + 0.2, c.y + 0.4),
        Pos2::new(c.x - 1.2, c.y + 5.6),
        Pos2::new(c.x + 3.8, c.y - 0.4),
        Pos2::new(c.x - 0.2, c.y - 0.4),
        Pos2::new(c.x + 1.2, c.y - 5.6),
    ];
    for pair in pts.windows(2) {
        painter.line_segment([pair[0], pair[1]], stroke);
    }
}

/// Paints a solid rounded Stop square icon inside `rect`.
pub fn paint_stop_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let sq = Rect::from_center_size(rect.center(), Vec2::splat(9.0));
    painter.rect_filled(sq, CornerRadius::same(2), color);
}

/// Paints a sleek upward-right Send arrow / paper-plane icon inside `rect`.
pub fn paint_send_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let c = rect.center();
    let stroke = Stroke::new(ICON_STROKE, color);
    let tip = Pos2::new(c.x + 5.2, c.y - 4.6);
    let left = Pos2::new(c.x - 5.4, c.y - 0.6);
    let mid = Pos2::new(c.x - 0.6, c.y + 1.0);
    let bot = Pos2::new(c.x + 1.0, c.y + 5.2);
    painter.line_segment([left, tip], stroke);
    painter.line_segment([tip, bot], stroke);
    painter.line_segment([bot, mid], stroke);
    painter.line_segment([mid, left], stroke);
    painter.line_segment([mid, tip], Stroke::new(1.1_f32, color));
}

/// Paints a geometric Safe Mode shield outline icon inside `rect`.
pub fn paint_shield_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let c = rect.center();
    let stroke = Stroke::new(ICON_STROKE, color);
    let pts = [
        Pos2::new(c.x, c.y - 5.6),
        Pos2::new(c.x + 4.8, c.y - 3.6),
        Pos2::new(c.x + 4.4, c.y + 1.0),
        Pos2::new(c.x, c.y + 5.6),
        Pos2::new(c.x - 4.4, c.y + 1.0),
        Pos2::new(c.x - 4.8, c.y - 3.6),
        Pos2::new(c.x, c.y - 5.6),
    ];
    for pair in pts.windows(2) {
        painter.line_segment([pair[0], pair[1]], stroke);
    }
    // Small inner check mark signifying Safe Mode verified.
    let chk = Stroke::new(1.15_f32, color);
    painter.line_segment(
        [
            Pos2::new(c.x - 2.0, c.y + 0.1),
            Pos2::new(c.x - 0.4, c.y + 1.7),
        ],
        chk,
    );
    painter.line_segment(
        [
            Pos2::new(c.x - 0.4, c.y + 1.7),
            Pos2::new(c.x + 2.3, c.y - 1.4),
        ],
        chk,
    );
}

/// Paints diagonal outward Expand arrows inside `rect` (expand drawer to full workspace).
pub fn paint_expand_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let c = rect.center();
    let stroke = Stroke::new(ICON_STROKE, color);
    let tr = Pos2::new(c.x + 4.8, c.y - 4.8);
    let bl = Pos2::new(c.x - 4.8, c.y + 4.8);
    painter.line_segment([Pos2::new(c.x + 0.8, c.y - 0.8), tr], stroke);
    painter.line_segment([Pos2::new(tr.x - 3.2, tr.y), tr], stroke);
    painter.line_segment([Pos2::new(tr.x, tr.y + 3.2), tr], stroke);

    painter.line_segment([Pos2::new(c.x - 0.8, c.y + 0.8), bl], stroke);
    painter.line_segment([Pos2::new(bl.x + 3.2, bl.y), bl], stroke);
    painter.line_segment([Pos2::new(bl.x, bl.y - 3.2), bl], stroke);
}

/// Paints diagonal inward Collapse arrows inside `rect` (dock back to side drawer).
pub fn paint_collapse_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let c = rect.center();
    let stroke = Stroke::new(ICON_STROKE, color);
    let tr_in = Pos2::new(c.x + 1.2, c.y - 1.2);
    let tr_out = Pos2::new(c.x + 5.0, c.y - 5.0);
    painter.line_segment([tr_out, tr_in], stroke);
    painter.line_segment([Pos2::new(tr_in.x + 3.2, tr_in.y), tr_in], stroke);
    painter.line_segment([Pos2::new(tr_in.x, tr_in.y - 3.2), tr_in], stroke);

    let bl_in = Pos2::new(c.x - 1.2, c.y + 1.2);
    let bl_out = Pos2::new(c.x - 5.0, c.y + 5.0);
    painter.line_segment([bl_out, bl_in], stroke);
    painter.line_segment([Pos2::new(bl_in.x - 3.2, bl_in.y), bl_in], stroke);
    painter.line_segment([Pos2::new(bl_in.x, bl_in.y + 3.2), bl_in], stroke);
}

/// Paints two overlapping document squares (SF-Symbols `doc.on.doc` Copy icon) inside `rect`.
pub fn paint_copy_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let c = rect.center();
    let stroke = Stroke::new(1.2_f32, color);
    let front = Rect::from_min_size(Pos2::new(c.x - 1.6, c.y - 2.2), Vec2::new(7.2, 8.6));
    painter.rect_stroke(front, CornerRadius::same(1), stroke, StrokeKind::Inside);
    // Back offset top and left edge.
    let bx = c.x - 4.4;
    let by = c.y - 5.0;
    painter.line_segment([Pos2::new(bx, by), Pos2::new(bx + 6.4, by)], stroke);
    painter.line_segment([Pos2::new(bx, by), Pos2::new(bx, by + 7.6)], stroke);
    painter.line_segment(
        [Pos2::new(bx, by + 7.6), Pos2::new(front.min.x, by + 7.6)],
        stroke,
    );
    painter.line_segment(
        [Pos2::new(bx + 6.4, by), Pos2::new(bx + 6.4, front.min.y)],
        stroke,
    );
}

/// Paints an Insert-into-Editor icon (arrow entering a code bracket) inside `rect`.
pub fn paint_insert_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let c = rect.center();
    let stroke = Stroke::new(ICON_STROKE, color);
    // Arrow entering from the left.
    painter.line_segment(
        [Pos2::new(c.x - 5.4, c.y), Pos2::new(c.x + 1.2, c.y)],
        stroke,
    );
    painter.line_segment(
        [Pos2::new(c.x - 1.4, c.y - 2.6), Pos2::new(c.x + 1.4, c.y)],
        stroke,
    );
    painter.line_segment(
        [Pos2::new(c.x - 1.4, c.y + 2.6), Pos2::new(c.x + 1.4, c.y)],
        stroke,
    );
    // Right target bracket (`]`).
    let rx = c.x + 4.8;
    painter.line_segment(
        [Pos2::new(rx - 2.6, c.y - 4.8), Pos2::new(rx, c.y - 4.8)],
        stroke,
    );
    painter.line_segment([Pos2::new(rx, c.y - 4.8), Pos2::new(rx, c.y + 4.8)], stroke);
    painter.line_segment(
        [Pos2::new(rx - 2.6, c.y + 4.8), Pos2::new(rx, c.y + 4.8)],
        stroke,
    );
}

/// Paints a circular Refresh/Reload arc arrow inside `rect`.
pub fn paint_refresh_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let c = rect.center();
    let r = 4.5;
    let stroke = Stroke::new(ICON_STROKE, color);
    let segments = 12;
    let start_angle = -std::f32::consts::FRAC_PI_4;
    let sweep = std::f32::consts::PI * 1.55;
    let mut prev = c + Vec2::new(start_angle.cos() * r, start_angle.sin() * r);
    for step in 1..=segments {
        let a = start_angle + sweep * (step as f32 / segments as f32);
        let next = c + Vec2::new(a.cos() * r, a.sin() * r);
        painter.line_segment([prev, next], stroke);
        prev = next;
    }
    // Arrowhead at the start of the arc (top-right).
    let head = c + Vec2::new(start_angle.cos() * r, start_angle.sin() * r);
    painter.line_segment([head, Pos2::new(head.x - 2.8, head.y - 0.5)], stroke);
    painter.line_segment([head, Pos2::new(head.x + 0.4, head.y - 2.8)], stroke);
}

/// Paints a crisp checkmark (`✓`) icon inside `rect`.
pub fn paint_check_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let c = rect.center();
    let stroke = Stroke::new(1.5_f32, color);
    painter.line_segment(
        [
            Pos2::new(c.x - 4.4, c.y + 0.4),
            Pos2::new(c.x - 1.2, c.y + 3.6),
        ],
        stroke,
    );
    painter.line_segment(
        [
            Pos2::new(c.x - 1.2, c.y + 3.6),
            Pos2::new(c.x + 4.8, c.y - 3.2),
        ],
        stroke,
    );
}

/// Paints a subtle vertical drag-grip pill centered inside `rect` for resizable drawer edges.
pub fn paint_drag_grip(painter: &egui::Painter, rect: Rect, color: Color32) {
    let pill = Rect::from_center_size(rect.center(), Vec2::new(3.0, 28.0));
    painter.rect_filled(pill, CornerRadius::same(2), color);
}

/// Paints the geometric Vimrs brand emblem (crisp `V` chevron + accent cursor bar) inside `rect`.
pub fn paint_vimrs_logo(painter: &egui::Painter, rect: Rect, accent: Color32, fg: Color32) {
    let c = rect.center();
    let s = (rect.width().min(rect.height()) * 0.34).clamp(5.0, 12.0);
    let stroke = Stroke::new((s * 0.28).clamp(1.6, 2.4), accent);
    // Bold geometric 'V' chevron.
    painter.line_segment(
        [
            Pos2::new(c.x - s * 0.95, c.y - s * 0.72),
            Pos2::new(c.x - s * 0.12, c.y + s * 0.78),
        ],
        stroke,
    );
    painter.line_segment(
        [
            Pos2::new(c.x - s * 0.12, c.y + s * 0.78),
            Pos2::new(c.x + s * 0.72, c.y - s * 0.72),
        ],
        stroke,
    );
    // Crisp editor cursor block beside the V.
    let bar = Rect::from_min_max(
        Pos2::new(c.x + s * 0.78, c.y + s * 0.15),
        Pos2::new(c.x + s * 1.15, c.y + s * 0.80),
    );
    painter.rect_filled(bar, CornerRadius::same(1), fg);
}

/// Paints a modern monochrome window minimize icon (`─`) inside `rect`.
pub fn paint_window_minimize_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let c = rect.center();
    let stroke = Stroke::new(1.25_f32, color);
    painter.line_segment(
        [Pos2::new(c.x - 5.0, c.y + 0.5), Pos2::new(c.x + 5.0, c.y + 0.5)],
        stroke,
    );
}

/// Paints a modern monochrome window maximize (`□`) or restore icon inside `rect`.
pub fn paint_window_maximize_icon(
    painter: &egui::Painter,
    rect: Rect,
    color: Color32,
    is_maximized: bool,
) {
    let c = rect.center();
    let stroke = Stroke::new(1.25_f32, color);
    if is_maximized {
        let front = Rect::from_min_size(Pos2::new(c.x - 4.5, c.y - 2.5), Vec2::splat(7.5));
        painter.rect_stroke(front, CornerRadius::same(1), stroke, StrokeKind::Inside);
        // Subtle offset back window edge.
        painter.line_segment(
            [Pos2::new(c.x - 2.2, c.y - 4.5), Pos2::new(c.x + 4.8, c.y - 4.5)],
            stroke,
        );
        painter.line_segment(
            [Pos2::new(c.x + 4.8, c.y - 4.5), Pos2::new(c.x + 4.8, c.y + 2.5)],
            stroke,
        );
    } else {
        let box_rect = Rect::from_center_size(c, Vec2::splat(9.5));
        painter.rect_stroke(box_rect, CornerRadius::same(1), stroke, StrokeKind::Inside);
    }
}

/// Paints a modern monochrome window close icon (`×`) inside `rect`.
pub fn paint_window_close_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let c = rect.center();
    let r = 4.6;
    let stroke = Stroke::new(1.3_f32, color);
    painter.line_segment(
        [Pos2::new(c.x - r, c.y - r), Pos2::new(c.x + r, c.y + r)],
        stroke,
    );
    painter.line_segment(
        [Pos2::new(c.x + r, c.y - r), Pos2::new(c.x - r, c.y + r)],
        stroke,
    );
}

/// Paints a crisp command palette (`>_`) icon inside `rect`.
pub fn paint_command_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let c = rect.center();
    let stroke = Stroke::new(ICON_STROKE, color);
    // `>` prompt chevron.
    painter.line_segment(
        [Pos2::new(c.x - 5.2, c.y - 3.6), Pos2::new(c.x - 1.2, c.y)],
        stroke,
    );
    painter.line_segment(
        [Pos2::new(c.x - 1.2, c.y), Pos2::new(c.x - 5.2, c.y + 3.6)],
        stroke,
    );
    // `_` cursor line.
    painter.line_segment(
        [Pos2::new(c.x + 0.5, c.y + 3.5), Pos2::new(c.x + 5.5, c.y + 3.5)],
        stroke,
    );
}

/// Returns a subtle language accent color for a filename extension (used in tabs and file tree).
#[must_use]
pub fn file_extension_accent(name: &str, is_light: bool) -> Option<Color32> {
    let ext = name.rsplit_once('.')?.1.to_ascii_lowercase();
    let (dark, light) = match ext.as_str() {
        "rs" => (
            Color32::from_rgb(0xFB, 0x92, 0x3C),
            Color32::from_rgb(0xC2, 0x41, 0x0C),
        ),
        "ts" | "tsx" => (
            Color32::from_rgb(0x38, 0xBD, 0xF8),
            Color32::from_rgb(0x02, 0x84, 0xC7),
        ),
        "js" | "jsx" | "mjs" | "cjs" => (
            Color32::from_rgb(0xFA, 0xCC, 0x15),
            Color32::from_rgb(0xA1, 0x62, 0x07),
        ),
        "py" => (
            Color32::from_rgb(0x4A, 0xDE, 0x80),
            Color32::from_rgb(0x15, 0x80, 0x3D),
        ),
        "json" | "toml" | "yaml" | "yml" => (
            Color32::from_rgb(0xFB, 0xBF, 0x24),
            Color32::from_rgb(0xB4, 0x53, 0x09),
        ),
        "html" | "htm" | "xml" | "svg" => (
            Color32::from_rgb(0xFB, 0x71, 0x85),
            Color32::from_rgb(0xBE, 0x12, 0x3C),
        ),
        "css" | "scss" | "less" => (
            Color32::from_rgb(0x2D, 0xD4, 0xBF),
            Color32::from_rgb(0x0F, 0x76, 0x6E),
        ),
        "md" | "mdx" => (
            Color32::from_rgb(0xC0, 0x84, 0xFC),
            Color32::from_rgb(0x7C, 0x3A, 0xED),
        ),
        "sh" | "bash" | "zsh" => (
            Color32::from_rgb(0x86, 0xEF, 0xAC),
            Color32::from_rgb(0x16, 0x65, 0x34),
        ),
        _ => return None,
    };
    Some(if is_light { light } else { dark })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vector_icons_paint_cleanly_in_headless_context() {
        let ctx = egui::Context::default();
        let output = ctx.run(egui::RawInput::default(), |ctx| {
            let painter = ctx.layer_painter(egui::LayerId::background());
            let rect = Rect::from_min_size(Pos2::ZERO, Vec2::splat(26.0));
            let color = Color32::WHITE;
            paint_sparkle_icon(&painter, rect, color);
            paint_skill_icon(&painter, rect, color);
            paint_stop_icon(&painter, rect, color);
            paint_send_icon(&painter, rect, color);
            paint_shield_icon(&painter, rect, color);
            paint_expand_icon(&painter, rect, color);
            paint_collapse_icon(&painter, rect, color);
            paint_copy_icon(&painter, rect, color);
            paint_insert_icon(&painter, rect, color);
            paint_refresh_icon(&painter, rect, color);
            paint_check_icon(&painter, rect, color);
            paint_drag_grip(&painter, rect, color);
            paint_vimrs_logo(&painter, rect, color, color);
            paint_window_minimize_icon(&painter, rect, color);
            paint_window_maximize_icon(&painter, rect, color, false);
            paint_window_maximize_icon(&painter, rect, color, true);
            paint_window_close_icon(&painter, rect, color);
            paint_command_icon(&painter, rect, color);
        });
        assert!(!output.shapes.is_empty());
        assert!(file_extension_accent("main.rs", false).is_some());
        assert!(file_extension_accent("README", false).is_none());
    }
}
