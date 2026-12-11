//! Custom `egui::Painter` monospace grid renderer for editor windows, line numbers,
//! syntax-highlighted text, visual selections, search highlights, and modal cursor shapes.

use vimrs::config::Color;
use vimrs::{Editor, WindowId};

/// Converts a toolkit-agnostic [`Color`] to an opaque [`egui::Color32`].
#[must_use]
pub const fn to_color32(color: Color) -> egui::Color32 {
    egui::Color32::from_rgb(color.r, color.g, color.b)
}

/// Measured cell metrics for the configured monospace font.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GridMetrics {
    /// Logical pixel width of a single monospace cell.
    pub cell_width: f32,
    /// Logical pixel height of a single text row.
    pub cell_height: f32,
}

/// Paints a single editor [`vimrs::Window`] inside `rect` using custom `egui::Painter` primitives.
///
/// Only renders visible lines within the viewport so >50 MB files maintain smooth 60fps.
pub fn paint_window(
    painter: &egui::Painter,
    rect: egui::Rect,
    editor: &mut Editor,
    window_id: WindowId,
    is_active: bool,
    metrics: GridMetrics,
) {
    let _ = (painter, rect, editor, window_id, is_active, metrics);
    todo!("Phase 1 (UI): implement grid::paint_window")
}
