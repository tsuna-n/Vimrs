//! Custom `egui::Painter` monospace grid renderer for editor windows, line numbers,
//! syntax-highlighted text, visual selections, search highlights, and modal cursor shapes.

use std::borrow::Cow;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};

use lru::LruCache;
use vimrs::config::Color;
use vimrs::core::grapheme::{grapheme_display_width, next_grapheme_boundary};
use vimrs::core::{Buffer, BufferId, Position, Selection, SelectionKind};
use vimrs::ex::SearchMatch;
use vimrs::modal::CursorShape;
use vimrs::syntax::Span;
use vimrs::{Editor, Window, WindowId};

use crate::ui_theme::{with_alpha, AiPalette};

/// Maximum UTF-8 bytes materialized for a single line in the grid renderer (bounds UI RAM on multi-MB lines).
const MAX_GRID_LINE_BYTES: usize = 16 * 1024;

/// Bounded LRU row-layout cache capacity across visible editor viewports.
const GRID_ROW_CACHE_CAP: usize = 512;

/// Left horizontal padding in logical pixels between the gutter divider and text column 0.
const TEXT_LEFT_PADDING: f32 = 10.0;

/// Minimum bar/underline cursor thickness in logical pixels.
const CURSOR_THIN_THICKNESS: f32 = 2.0;

/// Width of the modern flat editor scrollbar thumb in logical pixels.
const SCROLLBAR_WIDTH: f32 = 7.0;

/// Right margin between the overlay scrollbar thumb and the pane edge.
const SCROLLBAR_MARGIN: f32 = 4.0;

/// Minimum overlay scrollbar thumb height in logical pixels.
const SCROLLBAR_MIN_THUMB: f32 = 28.0;

/// Converts a toolkit-agnostic [`Color`] to an opaque [`egui::Color32`].
#[must_use]
pub const fn to_color32(color: Color) -> egui::Color32 {
    egui::Color32::from_rgb(color.r, color.g, color.b)
}

/// Snaps a logical pixel coordinate or dimension to the nearest physical pixel boundary
/// for crisp HiDPI rendering.
#[must_use]
pub fn snap_to_pixel(value: f32, pixels_per_point: f32) -> f32 {
    let ppp = pixels_per_point.max(0.5);
    (value * ppp).round() / ppp
}

/// Snaps every edge of `rect` to exact physical pixel boundaries for crisp HiDPI rendering.
#[must_use]
pub fn snap_rect_to_pixels(rect: egui::Rect, pixels_per_point: f32) -> egui::Rect {
    egui::Rect::from_min_max(
        egui::Pos2::new(
            snap_to_pixel(rect.min.x, pixels_per_point),
            snap_to_pixel(rect.min.y, pixels_per_point),
        ),
        egui::Pos2::new(
            snap_to_pixel(rect.max.x, pixels_per_point),
            snap_to_pixel(rect.max.y, pixels_per_point),
        ),
    )
}

/// Measured cell metrics for the configured monospace font.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GridMetrics {
    /// Logical pixel width of a single monospace cell.
    pub cell_width: f32,
    /// Logical pixel height of a single text row.
    pub cell_height: f32,
}

impl GridMetrics {
    /// Measures monospace cell width and row height using `ctx.fonts(...)` with HiDPI
    /// pixel snapping on row height and generous clearance for Thai combining tone marks.
    #[must_use]
    pub fn measure(ctx: &egui::Context, font_size: f32) -> Self {
        let size = font_size.max(6.0);
        let font_id = egui::FontId::monospace(size);
        let ppp = ctx.pixels_per_point().max(1.0);

        let (raw_width, raw_height) = ctx.fonts(|fonts| {
            let w = fonts.glyph_width(&font_id, 'M');
            let h = fonts.row_height(&font_id);
            (w, h)
        });

        let cell_width = if raw_width.is_finite() && raw_width > 0.0 {
            raw_width
        } else {
            size * 0.6
        };

        // Leave vertical headroom for stacked Thai above-vowels/tone marks (e.g. `ก้`, `ผู้`, `น้ำ`).
        let base_height = if raw_height.is_finite() && raw_height > 0.0 {
            raw_height.max(size * 1.35)
        } else {
            size * 1.35
        };
        let cell_height = snap_to_pixel(base_height, ppp).max(1.0 / ppp);

        Self {
            cell_width,
            cell_height,
        }
    }
}

/// Computed screen geometry for an editor window's gutter and text viewport.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WindowLayout {
    /// Full bounding rectangle of the window pane.
    pub window_rect: egui::Rect,
    /// Line-number gutter rectangle (zero width when both `number` and `relativenumber` are off).
    pub gutter_rect: egui::Rect,
    /// Editable monospace text area rectangle.
    pub text_rect: egui::Rect,
    /// Number of visible text rows that fit vertically inside `text_rect`.
    pub visible_rows: usize,
    /// Number of visible monospace columns that fit horizontally inside `text_rect`.
    pub visible_cols: usize,
    /// Width of the line-number gutter in monospace cells (`0` when disabled).
    pub gutter_cols: usize,
}

impl WindowLayout {
    /// Computes gutter and text viewport rectangles and cell counts for `rect`.
    #[must_use]
    pub fn compute(
        rect: egui::Rect,
        total_lines: usize,
        number: bool,
        relativenumber: bool,
        metrics: GridMetrics,
        pixels_per_point: f32,
    ) -> Self {
        let g_cols = gutter_cols(total_lines, number, relativenumber);
        let gutter_width = if g_cols > 0 {
            snap_to_pixel(g_cols as f32 * metrics.cell_width, pixels_per_point)
                .min(rect.width().max(0.0))
        } else {
            0.0
        };

        let gutter_max_x = (rect.min.x + gutter_width).min(rect.max.x);
        let gutter_rect =
            egui::Rect::from_min_max(rect.min, egui::Pos2::new(gutter_max_x, rect.max.y));

        let text_min_x = (gutter_max_x + TEXT_LEFT_PADDING).min(rect.max.x);
        let text_rect = egui::Rect::from_min_max(egui::Pos2::new(text_min_x, rect.min.y), rect.max);

        let visible_rows = if metrics.cell_height > 0.0 && text_rect.height() > 0.0 {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let rows = (text_rect.height() / metrics.cell_height).floor() as usize;
            rows.max(1)
        } else {
            1
        };

        let visible_cols = if metrics.cell_width > 0.0 && text_rect.width() > 0.0 {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let cols = (text_rect.width() / metrics.cell_width).floor() as usize;
            cols.max(1)
        } else {
            1
        };

        Self {
            window_rect: rect,
            gutter_rect,
            text_rect,
            visible_rows,
            visible_cols,
            gutter_cols: g_cols,
        }
    }

    /// Maps a screen pointer position inside `window_rect` to a 0-based `(screen_row, screen_col)`
    /// cell coordinate within `text_rect`. Clicking in the gutter maps to column `0`.
    #[must_use]
    pub fn screen_cell_at(&self, pos: egui::Pos2, metrics: GridMetrics) -> Option<(usize, usize)> {
        if !self.window_rect.contains(pos) {
            return None;
        }
        let rel_y = (pos.y - self.text_rect.min.y).max(0.0);
        let rel_x = (pos.x - self.text_rect.min.x).max(0.0);

        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let row = if metrics.cell_height > 0.0 {
            (rel_y / metrics.cell_height).floor() as usize
        } else {
            0
        };

        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let col = if metrics.cell_width > 0.0 {
            (rel_x / metrics.cell_width).floor() as usize
        } else {
            0
        };

        Some((
            row.min(self.visible_rows.saturating_sub(1)),
            col.min(self.visible_cols.saturating_sub(1)),
        ))
    }
}

/// Computes the number of decimal digits required to display `n` (at least 1).
#[must_use]
pub const fn decimal_digits(mut n: usize) -> usize {
    if n == 0 {
        return 1;
    }
    let mut digits = 0;
    while n > 0 {
        n /= 10;
        digits += 1;
    }
    digits
}

/// Computes dynamic gutter width in monospace columns from `total_lines`, or `0` when
/// both `number` and `relativenumber` are disabled.
#[must_use]
pub fn gutter_cols(total_lines: usize, number: bool, relativenumber: bool) -> usize {
    if !number && !relativenumber {
        return 0;
    }
    // At least 3 digits so line counts 1..999 don't cause jitter, plus 1 left and 1 right pad cell.
    let digits = decimal_digits(total_lines.max(1)).max(3);
    digits + 2
}

/// Computes the line number value to display in the gutter for 0-based `line_idx` relative to
/// `cursor_line`, returning `Some((display_number, is_current_line))` or `None` if hidden.
///
/// - `number && !relativenumber`: absolute 1-based line numbers.
/// - `!number && relativenumber`: `0` on cursor line, relative distance elsewhere.
/// - `number && relativenumber` (hybrid): absolute 1-based on cursor line, relative elsewhere.
#[must_use]
pub const fn format_line_number(
    line_idx: usize,
    cursor_line: usize,
    number: bool,
    relativenumber: bool,
) -> Option<(usize, bool)> {
    let is_current = line_idx == cursor_line;
    match (number, relativenumber) {
        (false, false) => None,
        (true, false) => Some((line_idx + 1, is_current)),
        (false, true) => {
            let value = if is_current {
                0
            } else {
                line_idx.abs_diff(cursor_line)
            };
            Some((value, is_current))
        }
        (true, true) => {
            let value = if is_current {
                line_idx + 1
            } else {
                line_idx.abs_diff(cursor_line)
            };
            Some((value, is_current))
        }
    }
}

/// Maps a clicked screen cell `(screen_row, screen_col)` in `window` to a clamped buffer [`Position`].
#[must_use]
pub fn buffer_pos_at_screen_cell(
    buffer: &Buffer,
    window: &Window,
    layout: WindowLayout,
    cell: (usize, usize),
    config: &vimrs::config::EditorConfig,
    allow_eol: bool,
) -> Position {
    let (screen_row, screen_col) = cell;
    let total_lines = buffer.len_lines().max(1);
    let ts = config.tabstop.max(1);

    if !config.wrap {
        let target_line = (window.scroll_line + screen_row).min(total_lines.saturating_sub(1));
        let target_vcol = window.scroll_col.saturating_add(screen_col);
        return buffer.pos_from_visual_col(target_line, target_vcol, ts, allow_eol);
    }

    // Soft-wrapped mode: walk visible buffer lines starting at `scroll_line` to find which
    // `(line_idx, wrapped_subrow)` corresponds to `screen_row`.
    let wrap_cols = layout.visible_cols.max(1);
    let mut current_vrow = 0usize;
    let max_lines = (window.scroll_line + layout.visible_rows).min(total_lines);

    for line_idx in window.scroll_line..max_lines {
        let line_text = buffer.line_text(line_idx).unwrap_or_default();
        let cells = collect_line_cells(&line_text, ts, None);
        let wrapped = wrap_line_cells(&cells, wrap_cols);
        let row_count = wrapped.len().max(1);

        if screen_row < current_vrow + row_count {
            let subrow = screen_row - current_vrow;
            if let Some(sub_cells) = wrapped.get(subrow) {
                // Find the grapheme covering `screen_col` on this sub-row.
                for cell in sub_cells {
                    let cell_end = cell.row_col + cell.width.max(1);
                    if screen_col < cell_end {
                        return buffer
                            .clamp_position(Position::new(line_idx, cell.grapheme_idx), allow_eol);
                    }
                }
                if let Some(last) = sub_cells.last() {
                    let target_col = if allow_eol {
                        last.grapheme_idx + 1
                    } else {
                        last.grapheme_idx
                    };
                    return buffer.clamp_position(Position::new(line_idx, target_col), allow_eol);
                }
            }
            return buffer.clamp_position(Position::new(line_idx, 0), allow_eol);
        }
        current_vrow += row_count;
    }

    let last_line = total_lines.saturating_sub(1);
    buffer.clamp_position(Position::new(last_line, usize::MAX), allow_eol)
}

/// A single positioned grapheme cell on a logical buffer line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct GraphemeCell<'a> {
    grapheme_idx: usize,
    text: &'a str,
    visual_col: usize,
    width: usize,
    is_tab: bool,
}

/// A grapheme cell positioned within a single visual screen row (wrapped or unwrapped).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct VisualCell<'a> {
    grapheme_idx: usize,
    text: &'a str,
    /// 0-based display column relative to the left edge of `text_rect`.
    row_col: usize,
    /// Visual cell width occupied on screen.
    width: usize,
    /// Original 0-based visual column on the logical buffer line.
    logical_vcol: usize,
    is_tab: bool,
}

/// Line-local visual selection descriptor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LineSelection {
    None,
    FullLine,
    GraphemeRange {
        start_col: usize,
        end_col_inclusive: Option<usize>,
        include_eol: bool,
    },
    VisualColRange {
        start_vcol: usize,
        end_vcol_inclusive: usize,
    },
}

impl LineSelection {
    fn from_selection(
        line_idx: usize,
        selection: Selection,
        block_vcol_bounds: Option<(usize, usize)>,
    ) -> Self {
        let norm = selection.normalized_range();
        match selection.kind {
            SelectionKind::Line => {
                if line_idx >= norm.start.line && line_idx <= norm.end.line {
                    Self::FullLine
                } else {
                    Self::None
                }
            }
            SelectionKind::Char => {
                if line_idx < norm.start.line || line_idx > norm.end.line {
                    Self::None
                } else if norm.start.line == norm.end.line {
                    Self::GraphemeRange {
                        start_col: norm.start.col_grapheme,
                        end_col_inclusive: Some(norm.end.col_grapheme),
                        include_eol: false,
                    }
                } else if line_idx == norm.start.line {
                    Self::GraphemeRange {
                        start_col: norm.start.col_grapheme,
                        end_col_inclusive: None,
                        include_eol: true,
                    }
                } else if line_idx == norm.end.line {
                    Self::GraphemeRange {
                        start_col: 0,
                        end_col_inclusive: Some(norm.end.col_grapheme),
                        include_eol: false,
                    }
                } else {
                    Self::GraphemeRange {
                        start_col: 0,
                        end_col_inclusive: None,
                        include_eol: true,
                    }
                }
            }
            SelectionKind::Block => {
                let min_line = selection.anchor.line.min(selection.head.line);
                let max_line = selection.anchor.line.max(selection.head.line);
                if line_idx < min_line || line_idx > max_line {
                    Self::None
                } else {
                    let (start_vcol, end_vcol_inclusive) = block_vcol_bounds.unwrap_or_else(|| {
                        (
                            selection
                                .anchor
                                .col_grapheme
                                .min(selection.head.col_grapheme),
                            selection
                                .anchor
                                .col_grapheme
                                .max(selection.head.col_grapheme),
                        )
                    });
                    Self::VisualColRange {
                        start_vcol,
                        end_vcol_inclusive,
                    }
                }
            }
        }
    }

    const fn contains_cell(self, grapheme_idx: usize, logical_vcol: usize, width: usize) -> bool {
        match self {
            Self::None => false,
            Self::FullLine => true,
            Self::GraphemeRange {
                start_col,
                end_col_inclusive,
                ..
            } => {
                if grapheme_idx < start_col {
                    return false;
                }
                match end_col_inclusive {
                    Some(end) => grapheme_idx <= end,
                    None => true,
                }
            }
            Self::VisualColRange {
                start_vcol,
                end_vcol_inclusive,
            } => {
                let effective_w = if width == 0 { 1 } else { width };
                let cell_end = logical_vcol + effective_w;
                logical_vcol <= end_vcol_inclusive && cell_end > start_vcol
            }
        }
    }
}

/// Splits a logical line into grapheme cells with expanded tabs and display widths.
fn collect_line_cells(
    line: &str,
    tabstop: usize,
    max_visual_col: Option<usize>,
) -> Vec<GraphemeCell<'_>> {
    let ts = tabstop.max(1);
    let mut cells = Vec::new();
    let mut byte_idx = 0usize;
    let mut grapheme_idx = 0usize;
    let mut vcol = 0usize;

    while byte_idx < line.len() {
        if let Some(limit) = max_visual_col {
            if vcol >= limit {
                break;
            }
        }

        let next_idx = next_grapheme_boundary(line, byte_idx);
        if next_idx <= byte_idx || next_idx > line.len() {
            break;
        }
        let g = &line[byte_idx..next_idx];
        let is_tab = g == "\t";
        let width = if is_tab {
            ts - (vcol % ts)
        } else {
            grapheme_display_width(g)
        };

        cells.push(GraphemeCell {
            grapheme_idx,
            text: g,
            visual_col: vcol,
            width,
            is_tab,
        });

        vcol = vcol.saturating_add(width);
        grapheme_idx += 1;
        byte_idx = next_idx;
    }

    cells
}

/// Wraps a logical line's grapheme cells across visual rows of width `wrap_cols`,
/// never splitting a wide (width-2) grapheme across a row boundary.
fn wrap_line_cells<'a>(cells: &[GraphemeCell<'a>], wrap_cols: usize) -> Vec<Vec<VisualCell<'a>>> {
    let max_cols = wrap_cols.max(1);
    let mut rows: Vec<Vec<VisualCell<'a>>> = vec![Vec::new()];
    let mut row_col = 0usize;

    for cell in cells {
        let cell_w = cell.width;
        if row_col > 0 && row_col + cell_w > max_cols {
            rows.push(Vec::new());
            row_col = 0;
        }
        if let Some(current_row) = rows.last_mut() {
            current_row.push(VisualCell {
                grapheme_idx: cell.grapheme_idx,
                text: cell.text,
                row_col,
                width: cell_w,
                logical_vcol: cell.visual_col,
                is_tab: cell.is_tab,
            });
        }
        row_col += cell_w;
        if row_col >= max_cols {
            // Note: do not eagerly push an empty trailing row unless another cell follows.
        }
    }

    rows
}

/// Clips a non-wrapped logical line's grapheme cells to `[scroll_col .. scroll_col + visible_cols)`.
fn slice_unwrapped_cells<'a>(
    cells: &[GraphemeCell<'a>],
    scroll_col: usize,
    visible_cols: usize,
) -> Vec<VisualCell<'a>> {
    let end_col = scroll_col.saturating_add(visible_cols);
    let mut row = Vec::new();
    for cell in cells {
        let cell_end = cell.visual_col + cell.width.max(1);
        if cell_end <= scroll_col {
            continue;
        }
        if cell.visual_col >= end_col {
            break;
        }
        if cell.visual_col < scroll_col {
            // Wide glyph or tab straddles the left horizontal scroll edge; show remaining cells as blank/clipped.
            let remaining = cell_end.saturating_sub(scroll_col);
            row.push(VisualCell {
                grapheme_idx: cell.grapheme_idx,
                text: if cell.is_tab { "\t" } else { " " },
                row_col: 0,
                width: remaining,
                logical_vcol: cell.visual_col,
                is_tab: true,
            });
            continue;
        }
        row.push(VisualCell {
            grapheme_idx: cell.grapheme_idx,
            text: cell.text,
            row_col: cell.visual_col - scroll_col,
            width: cell.width,
            logical_vcol: cell.visual_col,
            is_tab: cell.is_tab,
        });
    }
    row
}

/// Projects half-open [`Span`]s into per-visible-line `(start_col, end_col, color)` buckets.
fn bucket_syntax_spans(
    spans: &[Span],
    start_line: usize,
    visible_rows: usize,
    color_fn: impl Fn(vimrs::syntax::HighlightGroup) -> egui::Color32,
) -> Vec<Vec<(usize, usize, egui::Color32)>> {
    let mut buckets: Vec<Vec<(usize, usize, egui::Color32)>> = vec![Vec::new(); visible_rows];
    if visible_rows == 0 {
        return buckets;
    }
    let end_line_excl = start_line.saturating_add(visible_rows);

    for span in spans {
        let norm = span.range.normalized();
        if norm.is_empty() {
            continue;
        }
        let color = color_fn(span.group);
        let first = norm.start.line.max(start_line);
        let last = norm.end.line.min(end_line_excl.saturating_sub(1));
        if first > last {
            continue;
        }
        for line_idx in first..=last {
            if line_idx == norm.end.line && norm.end.col_grapheme == 0 {
                continue;
            }
            let col_start = if line_idx == norm.start.line {
                norm.start.col_grapheme
            } else {
                0
            };
            let col_end = if line_idx == norm.end.line {
                norm.end.col_grapheme
            } else {
                usize::MAX
            };
            if col_start < col_end {
                if let Some(bucket) = buckets.get_mut(line_idx - start_line) {
                    bucket.push((col_start, col_end, color));
                }
            }
        }
    }

    buckets
}

/// Projects half-open [`SearchMatch`]es into per-visible-line `(start_col, end_col)` buckets.
fn bucket_search_matches(
    matches: &[SearchMatch],
    start_line: usize,
    visible_rows: usize,
) -> Vec<Vec<(usize, usize)>> {
    let mut buckets: Vec<Vec<(usize, usize)>> = vec![Vec::new(); visible_rows];
    if visible_rows == 0 {
        return buckets;
    }
    let end_line_excl = start_line.saturating_add(visible_rows);

    for m in matches {
        let norm = m.range.normalized();
        if norm.is_empty() {
            continue;
        }
        let first = norm.start.line.max(start_line);
        let last = norm.end.line.min(end_line_excl.saturating_sub(1));
        if first > last {
            continue;
        }
        for line_idx in first..=last {
            if line_idx == norm.end.line && norm.end.col_grapheme == 0 {
                continue;
            }
            let col_start = if line_idx == norm.start.line {
                norm.start.col_grapheme
            } else {
                0
            };
            let col_end = if line_idx == norm.end.line {
                norm.end.col_grapheme
            } else {
                usize::MAX
            };
            if col_start < col_end {
                if let Some(bucket) = buckets.get_mut(line_idx - start_line) {
                    bucket.push((col_start, col_end));
                }
            }
        }
    }

    buckets
}

fn syntax_color_at(
    spans: &[(usize, usize, egui::Color32)],
    grapheme_idx: usize,
    default_fg: egui::Color32,
) -> egui::Color32 {
    let mut color = default_fg;
    for &(start, end, span_color) in spans {
        if grapheme_idx >= start && grapheme_idx < end {
            color = span_color;
        }
    }
    color
}

fn is_in_search_match(matches: &[(usize, usize)], grapheme_idx: usize) -> bool {
    matches
        .iter()
        .any(|&(start, end)| grapheme_idx >= start && grapheme_idx < end)
}

/// Computes the exact cursor geometry rectangle for a given [`CursorShape`] within `cell_rect`.
#[must_use]
pub fn cursor_rect_for_shape(
    cell_rect: egui::Rect,
    shape: CursorShape,
    pixels_per_point: f32,
) -> egui::Rect {
    let ppp = pixels_per_point.max(0.5);
    let thin = CURSOR_THIN_THICKNESS.max(1.0 / ppp);
    match shape {
        CursorShape::Block => cell_rect,
        CursorShape::Bar => {
            egui::Rect::from_min_size(cell_rect.min, egui::Vec2::new(thin, cell_rect.height()))
        }
        CursorShape::Underline => egui::Rect::from_min_max(
            egui::Pos2::new(
                cell_rect.min.x,
                (cell_rect.max.y - thin).max(cell_rect.min.y),
            ),
            cell_rect.max,
        ),
    }
}

/// Computes the slender macOS overlay scrollbar thumb rectangle for a pane when the buffer
/// exceeds the visible viewport height.
#[must_use]
pub fn scrollbar_thumb_rect(
    window_rect: egui::Rect,
    scroll_line: usize,
    visible_rows: usize,
    total_lines: usize,
    pixels_per_point: f32,
) -> Option<egui::Rect> {
    if total_lines <= visible_rows || window_rect.height() < SCROLLBAR_MIN_THUMB + 12.0 {
        return None;
    }
    let track_top = window_rect.min.y + 6.0;
    let track_bot = window_rect.max.y - 6.0;
    let track_h = (track_bot - track_top).max(1.0);

    let ratio = (visible_rows as f32 / total_lines as f32).clamp(0.05, 1.0);
    let thumb_h = (track_h * ratio).clamp(SCROLLBAR_MIN_THUMB, track_h);
    let max_scroll = total_lines.saturating_sub(1).max(1) as f32;
    let progress = (scroll_line as f32 / max_scroll).clamp(0.0, 1.0);
    let thumb_y = track_top + progress * (track_h - thumb_h);

    let thumb = egui::Rect::from_min_size(
        egui::Pos2::new(
            window_rect.max.x - SCROLLBAR_MARGIN - SCROLLBAR_WIDTH,
            thumb_y,
        ),
        egui::Vec2::new(SCROLLBAR_WIDTH, thumb_h),
    );
    Some(snap_rect_to_pixels(thumb, pixels_per_point))
}

/// Converts a vertical pointer coordinate inside `window_rect` to a target 0-based `scroll_line`
/// when dragging the macOS overlay scrollbar.
#[must_use]
pub fn scroll_line_from_pointer_y(
    window_rect: egui::Rect,
    pointer_y: f32,
    total_lines: usize,
) -> usize {
    let track_top = window_rect.min.y + 6.0;
    let track_h = (window_rect.height() - 12.0).max(1.0);
    let t = ((pointer_y - track_top) / track_h).clamp(0.0, 1.0);
    let max_scroll = total_lines.saturating_sub(1);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let target = (t * max_scroll as f32).round() as usize;
    target.min(max_scroll)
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
    let _ = paint_window_and_cursor_rect(painter, rect, editor, window_id, is_active, metrics);
}

/// Paints a single editor [`vimrs::Window`] inside `rect` and returns the screen rectangle of
/// its cursor cell (if currently visible), which callers can forward to OS IME positioning.
#[must_use]
pub fn paint_window_and_cursor_rect(
    painter: &egui::Painter,
    rect: egui::Rect,
    editor: &mut Editor,
    window_id: WindowId,
    is_active: bool,
    metrics: GridMetrics,
) -> Option<egui::Rect> {
    let spans = editor.highlights_for_window(window_id);
    paint_window_with_spans(
        painter, rect, editor, window_id, is_active, metrics, &spans, None,
    )
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct GridRowKey {
    buffer_id: BufferId,
    version: u64,
    line_idx: usize,
    subrow_idx: usize,
    scroll_col: usize,
    visible_cols: usize,
    wrap: bool,
    tabstop: usize,
    font_size_bits: u32,
    ppp_bits: u32,
    default_fg: [u8; 4],
    search_match_fg: [u8; 4],
    skip_cursor_grapheme: Option<usize>,
    spans_hash: u64,
    matches_hash: u64,
}

#[derive(Clone)]
struct CachedTextRun {
    start_col: usize,
    color: egui::Color32,
    galley: Arc<egui::Galley>,
}

/// Bounded LRU row-shaping cache stored inside `egui` context temp data.
#[derive(Clone)]
struct GridRowCache {
    inner: Arc<Mutex<LruCache<GridRowKey, Arc<Vec<CachedTextRun>>>>>,
}

impl GridRowCache {
    fn for_ctx(ctx: &egui::Context) -> Self {
        let id = egui::Id::new("vimrs_grid_row_cache_v1");
        ctx.data_mut(|d| {
            if let Some(existing) = d.get_temp::<Self>(id) {
                return existing;
            }
            let cap = NonZeroUsize::new(GRID_ROW_CACHE_CAP).unwrap_or(NonZeroUsize::MIN);
            let fresh = Self {
                inner: Arc::new(Mutex::new(LruCache::new(cap))),
            };
            d.insert_temp(id, fresh.clone());
            fresh
        })
    }
}

fn hash_line_spans(spans: &[(usize, usize, egui::Color32)]) -> u64 {
    if spans.is_empty() {
        return 0;
    }
    let mut h = DefaultHasher::new();
    spans.len().hash(&mut h);
    for &(s, e, c) in spans {
        s.hash(&mut h);
        e.hash(&mut h);
        c.to_array().hash(&mut h);
    }
    h.finish()
}

fn hash_line_matches(matches: &[(usize, usize)]) -> u64 {
    if matches.is_empty() {
        return 0;
    }
    let mut h = DefaultHasher::new();
    matches.len().hash(&mut h);
    for &(s, e) in matches {
        s.hash(&mut h);
        e.hash(&mut h);
    }
    h.finish()
}

/// Paints a single editor [`vimrs::Window`] using precomputed syntax `spans` (avoiding per-frame
/// tree-sitter re-queries and allocations when buffer content and scroll position are unchanged).
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn paint_window_with_spans(
    painter: &egui::Painter,
    rect: egui::Rect,
    editor: &mut Editor,
    window_id: WindowId,
    is_active: bool,
    metrics: GridMetrics,
    spans: &[Span],
    hover_pos: Option<egui::Pos2>,
) -> Option<egui::Rect> {
    let painter = painter.with_clip_rect(rect);
    let ppp = painter.pixels_per_point().max(1.0);

    let search_matches = editor.search_matches_for_window(window_id);
    let matching_brackets = if is_active {
        editor.matching_bracket_for_window(window_id)
    } else {
        None
    };
    let selection = if is_active {
        editor.visual_selection()
    } else {
        None
    };

    let mode = editor.mode();
    let cursor_shape = mode.cursor_shape();
    let config = &editor.config().editor;
    let theme = editor.theme();
    let ui_colors = theme.ui;
    let is_light = theme.is_light();

    let window = editor.windows().iter().find(|w| w.id == window_id)?;

    let buffer = editor.buffer(window.buffer_id)?;
    let total_lines = buffer.len_lines().max(1);
    let tabstop = config.tabstop.max(1);
    let font_size = config.font_size.max(6.0);
    let font_id = egui::FontId::monospace(font_size);

    let layout = WindowLayout::compute(
        rect,
        total_lines,
        config.number,
        config.relativenumber,
        metrics,
        ppp,
    );

    // 1. Background and seamless gutter fill.
    painter.rect_filled(
        rect,
        egui::CornerRadius::ZERO,
        to_color32(ui_colors.background),
    );
    if layout.gutter_cols > 0 {
        if ui_colors.gutter_bg != ui_colors.background {
            painter.rect_filled(
                layout.gutter_rect,
                egui::CornerRadius::ZERO,
                to_color32(ui_colors.gutter_bg),
            );
        }
        let sep_x = snap_to_pixel(layout.gutter_rect.max.x, ppp);
        let sep_color = to_color32(ui_colors.split_border).linear_multiply(0.55);
        painter.vline(
            sep_x,
            rect.y_range(),
            egui::Stroke::new(1.0_f32 / ppp, sep_color),
        );
    }

    // Precompute block-selection visual column bounds once per frame if in Visual Block mode.
    let block_vcol_bounds = selection.and_then(|sel| {
        if sel.kind == SelectionKind::Block {
            let a = buffer.visual_col(sel.anchor, tabstop);
            let h = buffer.visual_col(sel.head, tabstop);
            Some((a.min(h), a.max(h)))
        } else {
            None
        }
    });

    let start_line = window.scroll_line;
    let span_buckets = bucket_syntax_spans(spans, start_line, layout.visible_rows, |group| {
        to_color32(editor.color_for_highlight(group))
    });
    let match_buckets = bucket_search_matches(&search_matches, start_line, layout.visible_rows);

    let default_fg = to_color32(ui_colors.foreground);
    let current_line_bg = to_color32(ui_colors.current_line_bg);
    let gutter_fg = to_color32(ui_colors.gutter_fg);
    let gutter_active_fg = to_color32(ui_colors.gutter_active_fg);
    let selection_bg = to_color32(ui_colors.selection_bg);
    let search_match_bg = to_color32(ui_colors.search_match_bg);
    let search_match_fg = to_color32(ui_colors.search_match_fg);
    let cursor_bg = to_color32(ui_colors.cursor_bg);
    let cursor_fg = to_color32(ui_colors.cursor_fg);

    let text_origin_x = snap_to_pixel(layout.text_rect.min.x, ppp);
    let text_origin_y = snap_to_pixel(layout.text_rect.min.y, ppp);
    let gutter_right_x = snap_to_pixel(layout.gutter_rect.max.x - metrics.cell_width * 0.75, ppp);

    // Reusable ASCII run buffer across all visible lines to minimize per-frame heap allocations.
    let mut ascii_run = String::with_capacity(128);
    let row_cache = GridRowCache::for_ctx(painter.ctx());
    let buffer_id = buffer.id();
    let buffer_version = buffer.version();
    let effective_scroll_col = if config.wrap { 0 } else { window.scroll_col };
    let font_size_bits = font_size.to_bits();
    let ppp_bits = ppp.to_bits();

    let mut rendered_cursor_rect: Option<egui::Rect> = None;
    let mut visual_row = 0usize;
    let mut line_idx = start_line;

    while visual_row < layout.visible_rows && line_idx < total_lines {
        let bucket_idx = line_idx - start_line;
        let line_spans = span_buckets.get(bucket_idx).map_or(&[][..], Vec::as_slice);
        let line_matches = match_buckets.get(bucket_idx).map_or(&[][..], Vec::as_slice);
        let spans_hash = hash_line_spans(line_spans);
        let matches_hash = hash_line_matches(line_matches);

        let line_bytes = buffer.rope().line(line_idx).len_bytes();
        let line_text: Cow<'_, str> = if line_bytes <= MAX_GRID_LINE_BYTES {
            buffer
                .borrow_line_without_newline(line_idx)
                .unwrap_or(Cow::Borrowed(""))
        } else {
            Cow::Owned(
                buffer
                    .line_byte_window(line_idx, 0, MAX_GRID_LINE_BYTES)
                    .unwrap_or_default(),
            )
        };
        let max_vcol = if config.wrap {
            None
        } else {
            Some(window.scroll_col.saturating_add(layout.visible_cols + 4))
        };
        let cells = collect_line_cells(&line_text, tabstop, max_vcol);
        let is_cursor_line = line_idx == window.cursor.pos.line;
        let line_sel = selection.map_or(LineSelection::None, |sel| {
            LineSelection::from_selection(line_idx, sel, block_vcol_bounds)
        });

        let visual_rows_for_line: Vec<Vec<VisualCell<'_>>> = if config.wrap {
            wrap_line_cells(&cells, layout.visible_cols)
        } else {
            vec![slice_unwrapped_cells(
                &cells,
                window.scroll_col,
                layout.visible_cols,
            )]
        };

        let last_subrow_idx = visual_rows_for_line.len().saturating_sub(1);
        let mut cursor_painted_on_line = false;

        for (subrow_idx, row_cells) in visual_rows_for_line.iter().enumerate() {
            if visual_row >= layout.visible_rows {
                break;
            }

            let row_y = snap_to_pixel(text_origin_y + visual_row as f32 * metrics.cell_height, ppp);
            let row_center_y = row_y + metrics.cell_height * 0.5;
            let row_rect = snap_rect_to_pixels(
                egui::Rect::from_min_size(
                    egui::Pos2::new(layout.text_rect.min.x, row_y),
                    egui::Vec2::new(layout.text_rect.width(), metrics.cell_height),
                ),
                ppp,
            );

            // 2. Current line highlight on active window (respects `:set cursorline`).
            if is_active && is_cursor_line && config.cursorline {
                let full_row_rect = snap_rect_to_pixels(
                    egui::Rect::from_min_size(
                        egui::Pos2::new(rect.min.x, row_y),
                        egui::Vec2::new(rect.width(), metrics.cell_height),
                    ),
                    ppp,
                );
                painter.rect_filled(full_row_rect, egui::CornerRadius::ZERO, current_line_bg);
            }

            // 2b. Subtle vertical indentation guides on leading whitespace (like VS Code / Zed).
            if subrow_idx == 0 && !line_text.is_empty() && tabstop >= 2 {
                let mut lead_vcols = 0usize;
                for ch in line_text.chars() {
                    if ch == ' ' {
                        lead_vcols += 1;
                    } else if ch == '\t' {
                        lead_vcols += tabstop - (lead_vcols % tabstop);
                    } else {
                        break;
                    }
                }
                let guide_col_color = to_color32(ui_colors.split_border).linear_multiply(0.45);
                let mut gcol = tabstop;
                while gcol < lead_vcols {
                    if gcol >= window.scroll_col
                        && gcol < window.scroll_col.saturating_add(layout.visible_cols)
                    {
                        let gx = snap_to_pixel(
                            text_origin_x + (gcol - window.scroll_col) as f32 * metrics.cell_width,
                            ppp,
                        );
                        painter.vline(
                            gx,
                            row_y..=(row_y + metrics.cell_height),
                            egui::Stroke::new(1.0_f32 / ppp, guide_col_color),
                        );
                    }
                    gcol += tabstop;
                }
            }

            // 3. Gutter line number (shown on the first visual sub-row of the logical line).
            if subrow_idx == 0 && layout.gutter_cols > 0 {
                if let Some((num, is_curr)) = format_line_number(
                    line_idx,
                    window.cursor.pos.line,
                    config.number,
                    config.relativenumber,
                ) {
                    let num_color = if is_active && is_curr {
                        gutter_active_fg
                    } else {
                        gutter_fg
                    };
                    painter.text(
                        egui::Pos2::new(gutter_right_x, row_center_y),
                        egui::Align2::RIGHT_CENTER,
                        num.to_string(),
                        font_id.clone(),
                        num_color,
                    );
                }
            }

            // 4. Visual selection & search match background highlights (coalesced horizontally per row).
            if line_sel == LineSelection::FullLine {
                painter.rect_filled(row_rect, egui::CornerRadius::ZERO, selection_bg);
            }

            let mut row_end_col = 0usize;
            let mut active_block_cursor_cell: Option<(&VisualCell<'_>, egui::Rect)> = None;
            let mut cursor_rect_on_row: Option<egui::Rect> = None;
            let mut sel_run: Option<(usize, usize)> = None;
            let mut match_run: Option<(usize, usize)> = None;
            let mut bracket_rects: Vec<egui::Rect> = Vec::new();

            let flush_bg_run =
                |run: Option<(usize, usize)>, corner: egui::CornerRadius, color: egui::Color32| {
                    if let Some((start_c, end_c)) = run {
                        if end_c > start_c {
                            let x = text_origin_x + start_c as f32 * metrics.cell_width;
                            let w = (end_c - start_c) as f32 * metrics.cell_width;
                            let run_rect = snap_rect_to_pixels(
                                egui::Rect::from_min_size(
                                    egui::Pos2::new(x, row_y),
                                    egui::Vec2::new(w, metrics.cell_height),
                                ),
                                ppp,
                            );
                            painter.rect_filled(run_rect, corner, color);
                        }
                    }
                };

            for cell in row_cells {
                let cell_w = cell.width.max(1);
                row_end_col = row_end_col.max(cell.row_col + cell_w);

                if line_sel != LineSelection::None
                    && line_sel != LineSelection::FullLine
                    && line_sel.contains_cell(cell.grapheme_idx, cell.logical_vcol, cell_w)
                {
                    if let Some((_, ref mut end_col)) = sel_run {
                        if *end_col == cell.row_col {
                            *end_col = cell.row_col + cell_w;
                        } else {
                            flush_bg_run(sel_run.take(), egui::CornerRadius::ZERO, selection_bg);
                            sel_run = Some((cell.row_col, cell.row_col + cell_w));
                        }
                    } else {
                        sel_run = Some((cell.row_col, cell.row_col + cell_w));
                    }
                }

                if is_in_search_match(line_matches, cell.grapheme_idx) {
                    if let Some((_, ref mut end_col)) = match_run {
                        if *end_col == cell.row_col {
                            *end_col = cell.row_col + cell_w;
                        } else {
                            flush_bg_run(
                                match_run.take(),
                                egui::CornerRadius::same(2),
                                search_match_bg,
                            );
                            match_run = Some((cell.row_col, cell.row_col + cell_w));
                        }
                    } else {
                        match_run = Some((cell.row_col, cell.row_col + cell_w));
                    }
                }

                // Matching bracket pair outline (`()`, `[]`, `{}`).
                if let Some((b1, b2)) = matching_brackets {
                    let here = Position::new(line_idx, cell.grapheme_idx);
                    if here == b1 || here == b2 {
                        let cell_x = text_origin_x + cell.row_col as f32 * metrics.cell_width;
                        let cell_rect = snap_rect_to_pixels(
                            egui::Rect::from_min_size(
                                egui::Pos2::new(cell_x, row_y),
                                egui::Vec2::new(
                                    cell_w as f32 * metrics.cell_width,
                                    metrics.cell_height,
                                ),
                            ),
                            ppp,
                        );
                        bracket_rects.push(cell_rect);
                    }
                }

                if is_cursor_line && cell.grapheme_idx == window.cursor.pos.col_grapheme {
                    cursor_painted_on_line = true;
                    let cell_x = text_origin_x + cell.row_col as f32 * metrics.cell_width;
                    let cur_w = if cell.is_tab { 1 } else { cell_w };
                    let cur_cell_rect = snap_rect_to_pixels(
                        egui::Rect::from_min_size(
                            egui::Pos2::new(cell_x, row_y),
                            egui::Vec2::new(cur_w as f32 * metrics.cell_width, metrics.cell_height),
                        ),
                        ppp,
                    );
                    if is_active && cursor_shape == CursorShape::Block {
                        active_block_cursor_cell = Some((cell, cur_cell_rect));
                    }
                    cursor_rect_on_row = Some(cur_cell_rect);
                    rendered_cursor_rect = Some(cur_cell_rect);
                }
            }

            // Highlight EOL cell for multi-line Char visual selections (coalesced when contiguous).
            if subrow_idx == last_subrow_idx {
                if let LineSelection::GraphemeRange {
                    include_eol: true, ..
                } = line_sel
                {
                    if row_end_col < layout.visible_cols {
                        if let Some((_, ref mut end_col)) = sel_run {
                            if *end_col == row_end_col {
                                *end_col = row_end_col + 1;
                            } else {
                                flush_bg_run(
                                    sel_run.take(),
                                    egui::CornerRadius::ZERO,
                                    selection_bg,
                                );
                                sel_run = Some((row_end_col, row_end_col + 1));
                            }
                        } else {
                            sel_run = Some((row_end_col, row_end_col + 1));
                        }
                    }
                }
            }

            flush_bg_run(sel_run.take(), egui::CornerRadius::ZERO, selection_bg);
            flush_bg_run(
                match_run.take(),
                egui::CornerRadius::same(2),
                search_match_bg,
            );

            if !bracket_rects.is_empty() {
                let accent = to_color32(ui_colors.split_border_active);
                let fill = egui::Color32::from_rgba_unmultiplied(
                    accent.r(),
                    accent.g(),
                    accent.b(),
                    if is_light { 0x22 } else { 0x2A },
                );
                let stroke = egui::Stroke::new(1.0_f32 / ppp, accent.linear_multiply(0.85));
                for cell_rect in bracket_rects {
                    painter.rect_filled(cell_rect, egui::CornerRadius::same(3), fill);
                    painter.rect_stroke(
                        cell_rect,
                        egui::CornerRadius::same(3),
                        stroke,
                        egui::StrokeKind::Inside,
                    );
                }
            }

            // 5. Text glyphs: reuse cached shaped `Galley` runs from bounded `GridRowCache`,
            //    or build & cache contiguous ASCII runs + individual non-ASCII graphemes.
            let skip_cursor_grapheme = active_block_cursor_cell.map(|(cur, _)| cur.grapheme_idx);
            let row_key = GridRowKey {
                buffer_id,
                version: buffer_version,
                line_idx,
                subrow_idx,
                scroll_col: effective_scroll_col,
                visible_cols: layout.visible_cols,
                wrap: config.wrap,
                tabstop,
                font_size_bits,
                ppp_bits,
                default_fg: default_fg.to_array(),
                search_match_fg: search_match_fg.to_array(),
                skip_cursor_grapheme,
                spans_hash,
                matches_hash,
            };

            let cached_runs = row_cache
                .inner
                .lock()
                .ok()
                .and_then(|mut guard| guard.get(&row_key).cloned());

            let runs = if let Some(hit) = cached_runs {
                hit
            } else {
                let mut built: Vec<CachedTextRun> = Vec::with_capacity(8);
                ascii_run.clear();
                let mut run_start_col = 0usize;
                let mut run_next_col = 0usize;
                let mut run_color = default_fg;

                let push_ascii_run =
                    |run: &mut String,
                     start_col: usize,
                     color: egui::Color32,
                     out: &mut Vec<CachedTextRun>| {
                        if run.is_empty() {
                            return;
                        }
                        let owned = std::mem::take(run);
                        let galley =
                            painter.fonts(|f| f.layout_no_wrap(owned, font_id.clone(), color));
                        out.push(CachedTextRun {
                            start_col,
                            color,
                            galley,
                        });
                    };

                for cell in row_cells {
                    let is_under_block_cursor = skip_cursor_grapheme == Some(cell.grapheme_idx);
                    if cell.is_tab || is_under_block_cursor {
                        push_ascii_run(&mut ascii_run, run_start_col, run_color, &mut built);
                        continue;
                    }

                    let fg = if is_in_search_match(line_matches, cell.grapheme_idx) {
                        search_match_fg
                    } else {
                        syntax_color_at(line_spans, cell.grapheme_idx, default_fg)
                    };

                    let is_single_ascii = cell.width == 1
                        && cell.text.len() == 1
                        && cell.text.as_bytes()[0].is_ascii_graphic();

                    if is_single_ascii {
                        if ascii_run.is_empty() {
                            run_start_col = cell.row_col;
                            run_next_col = cell.row_col + 1;
                            run_color = fg;
                            ascii_run.push_str(cell.text);
                        } else if fg == run_color && cell.row_col == run_next_col {
                            ascii_run.push_str(cell.text);
                            run_next_col += 1;
                        } else {
                            push_ascii_run(&mut ascii_run, run_start_col, run_color, &mut built);
                            run_start_col = cell.row_col;
                            run_next_col = cell.row_col + 1;
                            run_color = fg;
                            ascii_run.push_str(cell.text);
                        }
                    } else {
                        push_ascii_run(&mut ascii_run, run_start_col, run_color, &mut built);
                        if cell.text != " " {
                            let galley = painter.fonts(|f| {
                                f.layout_no_wrap(cell.text.to_owned(), font_id.clone(), fg)
                            });
                            built.push(CachedTextRun {
                                start_col: cell.row_col,
                                color: fg,
                                galley,
                            });
                        }
                    }
                }
                push_ascii_run(&mut ascii_run, run_start_col, run_color, &mut built);

                let arc = Arc::new(built);
                if let Ok(mut guard) = row_cache.inner.lock() {
                    guard.put(row_key, Arc::clone(&arc));
                }
                arc
            };

            for run in runs.iter() {
                let x = text_origin_x + run.start_col as f32 * metrics.cell_width;
                let y = row_center_y - run.galley.size().y * 0.5;
                painter.galley(egui::Pos2::new(x, y), Arc::clone(&run.galley), run.color);
            }

            // 6. Cursor on a cell inside this visual sub-row.
            if let Some((cur_cell, cur_rect)) = active_block_cursor_cell {
                painter.rect_filled(cur_rect, egui::CornerRadius::same(2), cursor_bg);
                if !cur_cell.is_tab && cur_cell.text != " " {
                    painter.text(
                        egui::Pos2::new(cur_rect.min.x, row_center_y),
                        egui::Align2::LEFT_CENTER,
                        cur_cell.text,
                        font_id.clone(),
                        cursor_fg,
                    );
                }
            } else if let Some(cur_rect) = cursor_rect_on_row {
                paint_non_block_or_inactive_cursor(
                    &painter,
                    cur_rect,
                    is_active,
                    cursor_shape,
                    cursor_bg,
                    gutter_fg,
                    ppp,
                );
            }

            // Handle EOL / empty-line cursor on the final visual sub-row of `cursor_line`.
            if is_cursor_line
                && !cursor_painted_on_line
                && subrow_idx == last_subrow_idx
                && window.cursor.pos.col_grapheme >= cells.len()
            {
                let line_end_vcol = cells.last().map_or(0, |c| c.visual_col + c.width.max(1));
                let was_truncated = max_vcol.is_some_and(|limit| line_end_vcol >= limit);
                let eol_screen_col = if was_truncated {
                    None
                } else if config.wrap {
                    Some(row_end_col.min(layout.visible_cols.saturating_sub(1)))
                } else if line_end_vcol >= window.scroll_col
                    && line_end_vcol < window.scroll_col.saturating_add(layout.visible_cols)
                {
                    Some(line_end_vcol - window.scroll_col)
                } else {
                    None
                };

                if let Some(col) = eol_screen_col {
                    let cur_x = text_origin_x + col as f32 * metrics.cell_width;
                    let cur_rect = snap_rect_to_pixels(
                        egui::Rect::from_min_size(
                            egui::Pos2::new(cur_x, row_y),
                            egui::Vec2::new(metrics.cell_width, metrics.cell_height),
                        ),
                        ppp,
                    );
                    rendered_cursor_rect = Some(cur_rect);
                    if is_active && cursor_shape == CursorShape::Block {
                        painter.rect_filled(cur_rect, egui::CornerRadius::same(2), cursor_bg);
                    } else {
                        paint_non_block_or_inactive_cursor(
                            &painter,
                            cur_rect,
                            is_active,
                            cursor_shape,
                            cursor_bg,
                            gutter_fg,
                            ppp,
                        );
                    }
                }
            }

            visual_row += 1;
        }

        line_idx += 1;
    }

    // 7. Clean Vimrs Quick-Start card on empty scratch buffers (disappears on first keystroke).
    if is_active
        && buffer.path().is_none()
        && buffer.is_empty()
        && layout.text_rect.height() > 180.0
    {
        let palette = AiPalette::from_theme(theme);
        let center = layout.text_rect.center();
        let card_w = 460.0_f32.min((layout.text_rect.width() - 32.0).max(240.0));
        let show_grid = layout.text_rect.height() >= 250.0 && card_w >= 340.0;
        let card_h = if show_grid { 194.0 } else { 96.0 };
        let card_rect = snap_rect_to_pixels(
            egui::Rect::from_center_size(center, egui::Vec2::new(card_w, card_h)),
            ppp,
        );

        painter.rect_filled(card_rect, egui::CornerRadius::same(8), palette.card_bg);
        painter.rect_stroke(
            card_rect,
            egui::CornerRadius::same(8),
            egui::Stroke::new(1.0 / ppp, palette.border),
            egui::StrokeKind::Inside,
        );

        // Header row: Vimrs emblem + title + current mode badge.
        let header_y = card_rect.min.y + 28.0;
        let logo_rect = egui::Rect::from_center_size(
            egui::Pos2::new(card_rect.min.x + 28.0, header_y),
            egui::Vec2::splat(22.0),
        );
        crate::icons::paint_vimrs_logo(&painter, logo_rect, palette.accent, palette.text_primary);
        painter.text(
            egui::Pos2::new(card_rect.min.x + 48.0, header_y),
            egui::Align2::LEFT_CENTER,
            "Vimrs",
            egui::FontId::proportional(17.0),
            palette.text_primary,
        );
        let mode_pill = if editor.is_vim_mode() {
            "Vim Mode"
        } else {
            "Standard Mode"
        };
        let pill_font = egui::FontId::proportional(11.0);
        let pill_galley =
            painter.layout_no_wrap(mode_pill.to_owned(), pill_font, palette.accent_fg);
        let pill_w = pill_galley.size().x + 14.0;
        let pill_rect = snap_rect_to_pixels(
            egui::Rect::from_min_size(
                egui::Pos2::new(card_rect.max.x - 16.0 - pill_w, header_y - 10.0),
                egui::Vec2::new(pill_w, 20.0),
            ),
            ppp,
        );
        painter.rect_filled(pill_rect, egui::CornerRadius::same(4), palette.accent_soft);
        painter.rect_stroke(
            pill_rect,
            egui::CornerRadius::same(4),
            egui::Stroke::new(1.0 / ppp, with_alpha(palette.accent, 0x55)),
            egui::StrokeKind::Inside,
        );
        painter.galley(
            egui::Pos2::new(
                pill_rect.center().x - pill_galley.size().x * 0.5,
                pill_rect.center().y - pill_galley.size().y * 0.5,
            ),
            pill_galley,
            palette.accent_fg,
        );

        let sub = if editor.is_vim_mode() {
            "Press i to start typing, or click STANDARD in the status bar"
        } else {
            "Start typing right away, or pick a file from the Explorer on the left"
        };
        painter.text(
            egui::Pos2::new(card_rect.min.x + 18.0, card_rect.min.y + 56.0),
            egui::Align2::LEFT_CENTER,
            sub,
            egui::FontId::proportional(12.0),
            palette.text_secondary,
        );

        if show_grid {
            let div_y = snap_to_pixel(card_rect.min.y + 74.0, ppp);
            painter.hline(
                (card_rect.min.x + 16.0)..=(card_rect.max.x - 16.0),
                div_y,
                egui::Stroke::new(1.0 / ppp, palette.border),
            );
            let shortcuts = [
                ("Ctrl+C / V", "Copy & Paste"),
                ("Ctrl+S", "Save File"),
                ("Ctrl+F", "Find in File"),
                ("Ctrl+K", "AI Code Assist"),
                ("F2", "Files Explorer"),
                ("Ctrl+,", "Settings"),
            ];
            let key_font = egui::FontId::monospace(11.0);
            let desc_font = egui::FontId::proportional(11.5);
            let col_w = (card_rect.width() - 36.0) * 0.5;
            for (idx, (key_label, desc)) in shortcuts.into_iter().enumerate() {
                let col = idx % 2;
                let row = idx / 2;
                let x = card_rect.min.x + 18.0 + col as f32 * col_w;
                let y = card_rect.min.y + 96.0 + row as f32 * 30.0;
                let k_galley =
                    painter.layout_no_wrap(key_label.to_owned(), key_font.clone(), palette.text_primary);
                let kw = (k_galley.size().x + 12.0).max(74.0);
                let k_rect = snap_rect_to_pixels(
                    egui::Rect::from_min_size(egui::Pos2::new(x, y - 10.0), egui::Vec2::new(kw, 20.0)),
                    ppp,
                );
                painter.rect_filled(k_rect, egui::CornerRadius::same(4), palette.pill_bg);
                painter.rect_stroke(
                    k_rect,
                    egui::CornerRadius::same(4),
                    egui::Stroke::new(1.0 / ppp, palette.border),
                    egui::StrokeKind::Inside,
                );
                painter.galley(
                    egui::Pos2::new(
                        k_rect.center().x - k_galley.size().x * 0.5,
                        k_rect.center().y - k_galley.size().y * 0.5,
                    ),
                    k_galley,
                    palette.text_primary,
                );
                painter.text(
                    egui::Pos2::new(k_rect.max.x + 10.0, y),
                    egui::Align2::LEFT_CENTER,
                    desc,
                    desc_font.clone(),
                    palette.text_muted,
                );
            }
        }
    }

    // 8. Clean flat editor scrollbar with subtle hover track when the document overflows.
    if let Some(thumb_rect) = scrollbar_thumb_rect(
        rect,
        window.scroll_line,
        layout.visible_rows,
        total_lines,
        ppp,
    ) {
        let track_rect = egui::Rect::from_min_max(
            egui::Pos2::new(thumb_rect.min.x - 2.0, rect.min.y),
            egui::Pos2::new(rect.max.x, rect.max.y),
        );
        let track_hovered = hover_pos.is_some_and(|p| track_rect.contains(p));
        let hovered = hover_pos.is_some_and(|p| thumb_rect.expand(4.0).contains(p));
        if track_hovered {
            let track_alpha = if is_light { 0x10 } else { 0x14 };
            let track_color = if is_light {
                egui::Color32::from_rgba_unmultiplied(0x0F, 0x17, 0x2A, track_alpha)
            } else {
                egui::Color32::from_rgba_unmultiplied(0xE8, 0xEE, 0xF7, track_alpha)
            };
            painter.rect_filled(track_rect, egui::CornerRadius::ZERO, track_color);
        }
        let alpha = if hovered { 0x99 } else { 0x4C };
        let thumb_color = if is_light {
            egui::Color32::from_rgba_unmultiplied(0x0F, 0x17, 0x2A, alpha)
        } else {
            egui::Color32::from_rgba_unmultiplied(0xE8, 0xEE, 0xF7, alpha)
        };
        painter.rect_filled(thumb_rect, egui::CornerRadius::same(2), thumb_color);
    }

    rendered_cursor_rect
}

/// Maximum number of additional lines previewed inside the floating ghost-code card below the cursor.
pub const MAX_GHOST_PREVIEW_LINES: usize = 6;

/// Paints muted inline AI ghost text (e.g. GitHub Copilot or local CLI Assist) directly after
/// `cursor_rect`.
///
/// If `first_line` contains newlines, this automatically delegates to [`paint_multiline_ghost_text`].
/// Otherwise line 1 renders inline followed by a compact keycap hint pill (`Tab Accept · Alt+→ Word · Esc`).
pub fn paint_inline_ghost_text(
    painter: &egui::Painter,
    clip_rect: egui::Rect,
    cursor_rect: egui::Rect,
    first_line: &str,
    extra_lines: usize,
    font_size: f32,
    theme: &vimrs::config::Theme,
) {
    if first_line.is_empty() && extra_lines == 0 {
        return;
    }
    if first_line.contains('\n') {
        let lines: Vec<&str> = first_line.split('\n').collect();
        paint_multiline_ghost_text(painter, clip_rect, cursor_rect, &lines, font_size, theme);
        return;
    }
    let painter = painter.with_clip_rect(clip_rect);
    let ghost_col = to_color32(theme.ui.gutter_fg).linear_multiply(1.08);
    let font_id = egui::FontId::monospace(font_size.max(6.0));
    let center_y = cursor_rect.center().y;
    let start_x = cursor_rect.min.x + 2.0;

    let mut next_x = start_x;
    if !first_line.is_empty() {
        let galley = painter.layout_no_wrap(first_line.to_owned(), font_id, ghost_col);
        next_x += galley.size().x + 8.0;
        painter.galley(
            egui::Pos2::new(start_x, center_y - galley.size().y * 0.5),
            galley,
            ghost_col,
        );
    }

    paint_ghost_hint_pill(
        &painter,
        clip_rect,
        egui::Pos2::new(next_x, center_y),
        extra_lines,
        ghost_col,
        theme,
    );
}

/// Paints single-line or multi-line muted AI ghost text anchored at `cursor_rect`.
///
/// - Line 1 (`preview_lines[0]`) renders inline directly after `cursor_rect`.
/// - When only 1 line is present, a compact keycap hint pill (`Tab Accept · Alt+→ Word · Esc`)
///   renders immediately after line 1.
/// - When 2+ lines are present, lines `2..=N` (up to [`MAX_GHOST_PREVIEW_LINES`], with a
///   `+M more` overflow indicator when truncated) render inside a translucent floating ghost-code
///   card directly below the cursor line (flipping above if near the bottom edge) without shifting
///   editor buffer rows.
pub fn paint_multiline_ghost_text(
    painter: &egui::Painter,
    clip_rect: egui::Rect,
    cursor_rect: egui::Rect,
    preview_lines: &[&str],
    font_size: f32,
    theme: &vimrs::config::Theme,
) {
    let Some((&first_line, tail_lines)) = preview_lines.split_first() else {
        return;
    };
    if first_line.is_empty() && tail_lines.is_empty() {
        return;
    }

    let painter = painter.with_clip_rect(clip_rect);
    let ppp = painter.pixels_per_point().max(1.0);
    let is_light = theme.is_light();
    let ghost_col = to_color32(theme.ui.gutter_fg).linear_multiply(1.08);
    let accent = to_color32(theme.ui.split_border_active);
    let border = to_color32(theme.ui.split_border);
    let mono_size = font_size.max(6.0);
    let font_id = egui::FontId::monospace(mono_size);
    let center_y = cursor_rect.center().y;
    let start_x = cursor_rect.min.x + 2.0;

    // 1. Render first line inline at cursor.
    let mut next_x = start_x;
    if !first_line.is_empty() {
        let galley = painter.layout_no_wrap(first_line.to_owned(), font_id.clone(), ghost_col);
        next_x += galley.size().x + 8.0;
        painter.galley(
            egui::Pos2::new(start_x, center_y - galley.size().y * 0.5),
            galley,
            ghost_col,
        );
    }

    if tail_lines.is_empty() {
        paint_ghost_hint_pill(
            &painter,
            clip_rect,
            egui::Pos2::new(next_x, center_y),
            0,
            ghost_col,
            theme,
        );
        return;
    }

    // 2. Render lines 2..=N in a crisp translucent floating ghost-code card below cursor.
    let shown_count = tail_lines.len().min(MAX_GHOST_PREVIEW_LINES);
    let overflow_count = tail_lines.len().saturating_sub(shown_count);
    let line_h = (mono_size * 1.38).max(16.0);
    let footer_h = 20.0;
    let pad_x = 10.0;
    let pad_top = 6.0;
    let pad_bot = 5.0;

    let mut galleys = Vec::with_capacity(shown_count);
    let mut max_line_w = 0.0_f32;
    for &line in &tail_lines[..shown_count] {
        let g = painter.layout_no_wrap(line.to_owned(), font_id.clone(), ghost_col);
        max_line_w = max_line_w.max(g.size().x);
        galleys.push(g);
    }

    let hint_text = if overflow_count > 0 {
        format!("+{overflow_count} more · Tab Accept · Alt+→ Word · Esc")
    } else {
        String::from("Tab Accept · Alt+→ Word · Esc")
    };
    let hint_font = egui::FontId::proportional(10.0);
    let hint_galley = painter.layout_no_wrap(hint_text, hint_font, ghost_col);

    let avail_w = (clip_rect.width() - 16.0).max(180.0);
    let card_w = (max_line_w.max(hint_galley.size().x) + pad_x * 2.0 + 4.0)
        .clamp(210.0_f32.min(avail_w), avail_w);
    let card_h = pad_top + shown_count as f32 * line_h + footer_h + pad_bot;

    let card_x = cursor_rect.min.x.clamp(
        clip_rect.min.x + 8.0,
        (clip_rect.max.x - card_w - 8.0).max(clip_rect.min.x + 8.0),
    );
    let below_y = cursor_rect.max.y + 3.0;
    let card_y = if below_y + card_h <= clip_rect.max.y - 4.0 {
        below_y
    } else {
        (cursor_rect.min.y - card_h - 3.0).max(clip_rect.min.y + 4.0)
    };
    let card_rect = snap_rect_to_pixels(
        egui::Rect::from_min_size(
            egui::Pos2::new(card_x, card_y),
            egui::Vec2::new(card_w, card_h),
        ),
        ppp,
    );

    // Soft floating drop shadow.
    painter.rect_filled(
        card_rect.expand(3.0).translate(egui::Vec2::new(0.0, 2.5)),
        egui::CornerRadius::same(9),
        egui::Color32::from_rgba_unmultiplied(0, 0, 0, if is_light { 16 } else { 42 }),
    );

    // Translucent frosted ghost surface + hairline border + subtle left accent bar.
    let card_bg = if is_light {
        egui::Color32::from_rgba_unmultiplied(0xFA, 0xFB, 0xFE, 0xEE)
    } else {
        egui::Color32::from_rgba_unmultiplied(0x23, 0x25, 0x2E, 0xEC)
    };
    painter.rect_filled(card_rect, egui::CornerRadius::same(7), card_bg);
    painter.rect_stroke(
        card_rect,
        egui::CornerRadius::same(7),
        egui::Stroke::new(1.0 / ppp, border),
        egui::StrokeKind::Inside,
    );
    let accent_bar = egui::Rect::from_min_size(
        egui::Pos2::new(card_rect.min.x + 1.0, card_rect.min.y + 4.0),
        egui::Vec2::new(2.5, (card_rect.height() - 8.0).max(2.0)),
    );
    painter.rect_filled(
        accent_bar,
        egui::CornerRadius::same(2),
        egui::Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 0xAA),
    );

    let inner_clip = painter.with_clip_rect(card_rect.shrink2(egui::Vec2::new(6.0, 2.0)));
    for (idx, g) in galleys.into_iter().enumerate() {
        let row_cy = card_rect.min.y + pad_top + (idx as f32 + 0.5) * line_h;
        inner_clip.galley(
            egui::Pos2::new(card_rect.min.x + pad_x + 2.0, row_cy - g.size().y * 0.5),
            g,
            ghost_col,
        );
    }

    // Subtle divider + keycap footer row.
    let footer_top = card_rect.max.y - footer_h - pad_bot + 2.0;
    inner_clip.hline(
        (card_rect.min.x + pad_x)..=(card_rect.max.x - pad_x),
        footer_top,
        egui::Stroke::new(1.0 / ppp, border.linear_multiply(0.65)),
    );
    let footer_cy = footer_top + footer_h * 0.52;
    inner_clip.galley(
        egui::Pos2::new(
            card_rect.min.x + pad_x + 2.0,
            footer_cy - hint_galley.size().y * 0.5,
        ),
        hint_galley,
        ghost_col,
    );
}

fn paint_ghost_hint_pill(
    painter: &egui::Painter,
    clip_rect: egui::Rect,
    anchor: egui::Pos2,
    extra_lines: usize,
    ghost_col: egui::Color32,
    theme: &vimrs::config::Theme,
) {
    let hint_font = egui::FontId::proportional(10.0);
    let full_hint = if extra_lines > 0 {
        format!("+{extra_lines}L · Tab Accept · Alt+→ Word · Esc")
    } else {
        String::from("Tab Accept · Alt+→ Word · Esc")
    };
    let short_hint = if extra_lines > 0 {
        format!("+{extra_lines}L · Tab")
    } else {
        String::from("Tab")
    };

    let avail = clip_rect.max.x - anchor.x - 6.0;
    let full_galley = painter.layout_no_wrap(full_hint, hint_font.clone(), ghost_col);
    let galley = if full_galley.size().x + 10.0 <= avail {
        full_galley
    } else {
        painter.layout_no_wrap(short_hint, hint_font, ghost_col)
    };

    let pill = egui::Rect::from_min_size(
        egui::Pos2::new(anchor.x, anchor.y - 8.0),
        egui::Vec2::new(galley.size().x + 10.0, 16.0),
    );
    if pill.max.x < clip_rect.max.x - 4.0 {
        let pill_bg = egui::Color32::from_rgba_unmultiplied(
            ghost_col.r(),
            ghost_col.g(),
            ghost_col.b(),
            if theme.is_light() { 0x1C } else { 0x24 },
        );
        painter.rect_filled(pill, egui::CornerRadius::same(4), pill_bg);
        painter.galley(
            egui::Pos2::new(pill.min.x + 5.0, anchor.y - galley.size().y * 0.5),
            galley,
            ghost_col,
        );
    }
}

fn paint_non_block_or_inactive_cursor(
    painter: &egui::Painter,
    cell_rect: egui::Rect,
    is_active: bool,
    shape: CursorShape,
    cursor_bg: egui::Color32,
    inactive_color: egui::Color32,
    ppp: f32,
) {
    if is_active {
        let geom = snap_rect_to_pixels(cursor_rect_for_shape(cell_rect, shape, ppp), ppp);
        painter.rect_filled(geom, egui::CornerRadius::same(1), cursor_bg);
    } else {
        painter.rect_stroke(
            cell_rect,
            egui::CornerRadius::same(2),
            egui::Stroke::new(1.0_f32, inactive_color),
            egui::StrokeKind::Inside,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vimrs::core::Range;
    use vimrs::syntax::HighlightGroup;

    #[test]
    fn gutter_width_scales_dynamically_with_line_count() {
        assert_eq!(gutter_cols(100, false, false), 0);
        assert_eq!(gutter_cols(1, true, false), 5); // 3 min digits + 2 padding
        assert_eq!(gutter_cols(999, true, false), 5);
        assert_eq!(gutter_cols(1_000, true, false), 6);
        assert_eq!(gutter_cols(1_000_000, true, true), 9); // 7 digits + 2 padding
        assert_eq!(gutter_cols(50, false, true), 5);
    }

    #[test]
    fn line_number_modes_absolute_relative_hybrid_and_off() {
        // Off
        assert_eq!(format_line_number(5, 5, false, false), None);

        // Absolute
        assert_eq!(format_line_number(0, 5, true, false), Some((1, false)));
        assert_eq!(format_line_number(5, 5, true, false), Some((6, true)));

        // Pure relative
        assert_eq!(format_line_number(3, 5, false, true), Some((2, false)));
        assert_eq!(format_line_number(5, 5, false, true), Some((0, true)));
        assert_eq!(format_line_number(9, 5, false, true), Some((4, false)));

        // Hybrid (both enabled): current line absolute, others relative
        assert_eq!(format_line_number(3, 5, true, true), Some((2, false)));
        assert_eq!(format_line_number(5, 5, true, true), Some((6, true)));
        assert_eq!(format_line_number(8, 5, true, true), Some((3, false)));
    }

    #[test]
    fn window_layout_computes_gutter_text_and_pointer_cells() {
        let metrics = GridMetrics {
            cell_width: 10.0,
            cell_height: 20.0,
        };
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::new(860.0, 400.0));
        let layout = WindowLayout::compute(rect, 50, true, false, metrics, 2.0);

        assert_eq!(layout.gutter_cols, 5);
        assert_eq!(layout.gutter_rect.width(), 50.0);
        assert_eq!(layout.visible_rows, 20);
        assert_eq!(layout.visible_cols, 80); // (860 - 50 - 6) / 10 = 80.4 -> 80

        // Clicking inside gutter selects col 0 on that row.
        assert_eq!(
            layout.screen_cell_at(egui::Pos2::new(15.0, 45.0), metrics),
            Some((2, 0))
        );
        // Clicking inside text area selects exact row/col.
        assert_eq!(
            layout.screen_cell_at(egui::Pos2::new(56.0 + 35.0, 65.0), metrics),
            Some((3, 3))
        );
        // Clicking outside returns None.
        assert_eq!(
            layout.screen_cell_at(egui::Pos2::new(900.0, 50.0), metrics),
            None
        );
    }

    #[test]
    fn line_selection_handles_char_line_and_block_modes() {
        // Reversed single-line char selection
        let char_sel = Selection::new(
            Position::new(2, 5),
            Position::new(2, 2),
            SelectionKind::Char,
        );
        let ls = LineSelection::from_selection(2, char_sel, None);
        assert!(!ls.contains_cell(1, 1, 1));
        assert!(ls.contains_cell(2, 2, 1));
        assert!(ls.contains_cell(5, 5, 1));
        assert!(!ls.contains_cell(6, 6, 1));
        assert_eq!(
            LineSelection::from_selection(1, char_sel, None),
            LineSelection::None
        );

        // Multi-line char selection
        let multi = Selection::new(
            Position::new(1, 3),
            Position::new(3, 2),
            SelectionKind::Char,
        );
        assert!(LineSelection::from_selection(1, multi, None).contains_cell(3, 3, 1));
        assert!(!LineSelection::from_selection(1, multi, None).contains_cell(2, 2, 1));
        assert!(LineSelection::from_selection(2, multi, None).contains_cell(0, 0, 1));
        assert!(LineSelection::from_selection(3, multi, None).contains_cell(2, 2, 1));
        assert!(!LineSelection::from_selection(3, multi, None).contains_cell(3, 3, 1));

        // Linewise selection
        let line_sel = Selection::new(
            Position::new(4, 9),
            Position::new(2, 1),
            SelectionKind::Line,
        );
        assert_eq!(
            LineSelection::from_selection(1, line_sel, None),
            LineSelection::None
        );
        assert_eq!(
            LineSelection::from_selection(2, line_sel, None),
            LineSelection::FullLine
        );
        assert_eq!(
            LineSelection::from_selection(4, line_sel, None),
            LineSelection::FullLine
        );

        // Blockwise selection with wide grapheme overlapping column bounds
        let block = Selection::new(
            Position::new(1, 2),
            Position::new(3, 4),
            SelectionKind::Block,
        );
        let bls = LineSelection::from_selection(2, block, Some((2, 4)));
        assert!(!bls.contains_cell(0, 0, 1));
        // Wide grapheme starting at col 1 with width 2 overlaps col 2!
        assert!(bls.contains_cell(1, 1, 2));
        assert!(bls.contains_cell(2, 4, 1));
        assert!(!bls.contains_cell(3, 5, 1));
    }

    #[test]
    fn wrap_line_cells_keeps_wide_graphemes_intact_and_handles_thai_and_emoji() {
        let cells = vec![
            GraphemeCell {
                grapheme_idx: 0,
                text: "ก้",
                visual_col: 0,
                width: 1,
                is_tab: false,
            },
            GraphemeCell {
                grapheme_idx: 1,
                text: "a",
                visual_col: 1,
                width: 1,
                is_tab: false,
            },
            GraphemeCell {
                grapheme_idx: 2,
                text: "b",
                visual_col: 2,
                width: 1,
                is_tab: false,
            },
            // Width-2 emoji at col 3 when wrap_cols = 4 must wrap cleanly to row 1 col 0!
            GraphemeCell {
                grapheme_idx: 3,
                text: "👨‍👩‍👧‍👦",
                visual_col: 3,
                width: 2,
                is_tab: false,
            },
            GraphemeCell {
                grapheme_idx: 4,
                text: "ผู้",
                visual_col: 5,
                width: 1,
                is_tab: false,
            },
        ];

        let wrapped = wrap_line_cells(&cells, 4);
        assert_eq!(wrapped.len(), 2);
        assert_eq!(wrapped[0].len(), 3);
        assert_eq!(wrapped[0][0].text, "ก้");
        assert_eq!(wrapped[0][0].row_col, 0);
        assert_eq!(wrapped[1].len(), 2);
        assert_eq!(wrapped[1][0].text, "👨‍👩‍👧‍👦");
        assert_eq!(wrapped[1][0].row_col, 0);
        assert_eq!(wrapped[1][0].width, 2);
        assert_eq!(wrapped[1][1].text, "ผู้");
        assert_eq!(wrapped[1][1].row_col, 2);

        // Empty line still produces 1 visual row.
        assert_eq!(wrap_line_cells(&[], 80).len(), 1);
    }

    #[test]
    fn slice_unwrapped_cells_respects_horizontal_scroll_and_wide_boundary() {
        let cells = vec![
            GraphemeCell {
                grapheme_idx: 0,
                text: "a",
                visual_col: 0,
                width: 1,
                is_tab: false,
            },
            GraphemeCell {
                grapheme_idx: 1,
                text: "中",
                visual_col: 1,
                width: 2,
                is_tab: false,
            },
            GraphemeCell {
                grapheme_idx: 2,
                text: "ก้",
                visual_col: 3,
                width: 1,
                is_tab: false,
            },
            GraphemeCell {
                grapheme_idx: 3,
                text: "z",
                visual_col: 4,
                width: 1,
                is_tab: false,
            },
        ];

        // Scroll to col 2 (right half of '中' at vcol 1..3 is visible as 1-cell padding, 'ก้' at col 1).
        let sliced = slice_unwrapped_cells(&cells, 2, 3);
        assert_eq!(sliced.len(), 3);
        assert_eq!(sliced[0].row_col, 0);
        assert_eq!(sliced[0].width, 1);
        assert_eq!(sliced[1].text, "ก้");
        assert_eq!(sliced[1].row_col, 1);
        assert_eq!(sliced[2].text, "z");
        assert_eq!(sliced[2].row_col, 2);
    }

    #[test]
    fn syntax_span_and_search_match_bucketing_restricts_to_visible_lines() {
        let spans = vec![
            Span::new(
                Range::new(Position::new(0, 0), Position::new(0, 2)),
                HighlightGroup::Keyword,
            ),
            Span::new(
                Range::new(Position::new(10, 2), Position::new(12, 4)),
                HighlightGroup::Comment,
            ),
        ];
        let kw_color = egui::Color32::RED;
        let cmt_color = egui::Color32::GRAY;
        let buckets = bucket_syntax_spans(&spans, 10, 5, |g| match g {
            HighlightGroup::Keyword => kw_color,
            HighlightGroup::Comment => cmt_color,
            _ => egui::Color32::WHITE,
        });

        assert_eq!(buckets.len(), 5);
        assert_eq!(
            syntax_color_at(&buckets[0], 1, egui::Color32::WHITE),
            egui::Color32::WHITE
        );
        assert_eq!(
            syntax_color_at(&buckets[0], 2, egui::Color32::WHITE),
            cmt_color
        );
        assert_eq!(
            syntax_color_at(&buckets[1], 0, egui::Color32::WHITE),
            cmt_color
        );
        assert_eq!(
            syntax_color_at(&buckets[2], 3, egui::Color32::WHITE),
            cmt_color
        );
        assert_eq!(
            syntax_color_at(&buckets[2], 4, egui::Color32::WHITE),
            egui::Color32::WHITE
        );
        assert!(buckets[3].is_empty());

        let matches = vec![SearchMatch {
            range: Range::new(Position::new(11, 3), Position::new(11, 6)),
        }];
        let mb = bucket_search_matches(&matches, 10, 5);
        assert!(mb[0].is_empty());
        assert!(!is_in_search_match(&mb[1], 2));
        assert!(is_in_search_match(&mb[1], 3));
        assert!(is_in_search_match(&mb[1], 5));
        assert!(!is_in_search_match(&mb[1], 6));
    }

    #[test]
    fn cursor_rect_shapes_match_block_bar_and_underline() {
        let cell =
            egui::Rect::from_min_size(egui::Pos2::new(100.0, 40.0), egui::Vec2::new(10.0, 20.0));

        let block = cursor_rect_for_shape(cell, CursorShape::Block, 2.0);
        assert_eq!(block, cell);

        let bar = cursor_rect_for_shape(cell, CursorShape::Bar, 2.0);
        assert_eq!(bar.min, cell.min);
        assert_eq!(bar.width(), 2.0);
        assert_eq!(bar.height(), 20.0);

        let ul = cursor_rect_for_shape(cell, CursorShape::Underline, 2.0);
        assert_eq!(ul.min.x, 100.0);
        assert_eq!(ul.max, cell.max);
        assert_eq!(ul.width(), 10.0);
        assert_eq!(ul.height(), 2.0);
    }

    #[test]
    fn grid_metrics_measure_works_with_headless_egui_context() {
        let ctx = egui::Context::default();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            let m = GridMetrics::measure(ctx, 14.0);
            assert!(m.cell_width > 0.0);
            assert!(m.cell_height >= 14.0);
        });
    }

    #[test]
    fn inline_and_multiline_ghost_text_render_headlessly_in_dark_and_light() {
        let ctx = egui::Context::default();
        let clip = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::new(900.0, 500.0));
        let cursor =
            egui::Rect::from_min_size(egui::Pos2::new(120.0, 80.0), egui::Vec2::new(8.5, 19.0));
        let bottom_cursor =
            egui::Rect::from_min_size(egui::Pos2::new(120.0, 470.0), egui::Vec2::new(8.5, 19.0));
        let many_lines = [
            "fn compute(x: i32) -> i32 {",
            "    let a = x + 1;",
            "    let b = a * 2;",
            "    let c = b - 3;",
            "    let d = c + 4;",
            "    let e = d * 5;",
            "    let f = e - 6;",
            "    let g = f + 7;",
            "    g",
            "}",
        ];

        for theme in [
            vimrs::config::Theme::macos_dark(),
            vimrs::config::Theme::macos_light(),
        ] {
            let output = ctx.run(egui::RawInput::default(), |ctx| {
                let painter = ctx.layer_painter(egui::LayerId::background());
                paint_inline_ghost_text(&painter, clip, cursor, "let x = 42;", 0, 14.0, &theme);
                paint_inline_ghost_text(
                    &painter,
                    clip,
                    cursor,
                    "fn a() {\n    1\n}",
                    2,
                    14.0,
                    &theme,
                );
                paint_multiline_ghost_text(&painter, clip, cursor, &many_lines, 14.0, &theme);
                // Near bottom edge flips card above cursor cleanly without panicking.
                paint_multiline_ghost_text(
                    &painter,
                    clip,
                    bottom_cursor,
                    &many_lines,
                    14.0,
                    &theme,
                );
            });
            assert!(!output.shapes.is_empty());
        }
    }
}
