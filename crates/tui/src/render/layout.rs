//! Screen partitioning, recursive split-window rectangles, dividers, and pane gutters.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;
use vimrs::config::Theme;
use vimrs::{Editor, SplitDirection, SplitNode, WindowId};

use super::style::to_color;

/// Top-level vertical partition of the terminal frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ScreenLayout {
    /// Area reserved for split editor panes.
    pub editor_area: Option<Rect>,
    /// 1-row bottom statusline.
    pub status_area: Option<Rect>,
    /// 1-row bottom command-line / message bar.
    pub cmdline_area: Option<Rect>,
}

impl ScreenLayout {
    /// Computes the vertical screen partition with graceful degradation on tiny terminals.
    #[must_use]
    pub(super) fn compute(area: Rect, cmdline_active: bool, has_message: bool) -> Self {
        if area.width == 0 || area.height == 0 {
            return Self {
                editor_area: None,
                status_area: None,
                cmdline_area: None,
            };
        }

        match area.height {
            1 => {
                if cmdline_active || has_message {
                    Self {
                        editor_area: None,
                        status_area: None,
                        cmdline_area: Some(area),
                    }
                } else {
                    Self {
                        editor_area: Some(area),
                        status_area: None,
                        cmdline_area: None,
                    }
                }
            }
            2 => {
                let top = Rect::new(area.x, area.y, area.width, 1);
                let bot = Rect::new(area.x, area.y.saturating_add(1), area.width, 1);
                if cmdline_active || has_message {
                    Self {
                        editor_area: Some(top),
                        status_area: None,
                        cmdline_area: Some(bot),
                    }
                } else {
                    Self {
                        editor_area: Some(top),
                        status_area: Some(bot),
                        cmdline_area: None,
                    }
                }
            }
            h => {
                let ed_h = h.saturating_sub(2);
                Self {
                    editor_area: Some(Rect::new(area.x, area.y, area.width, ed_h)),
                    status_area: Some(Rect::new(
                        area.x,
                        area.y.saturating_add(ed_h),
                        area.width,
                        1,
                    )),
                    cmdline_area: Some(Rect::new(
                        area.x,
                        area.y.saturating_add(ed_h).saturating_add(1),
                        area.width,
                        1,
                    )),
                }
            }
        }
    }
}

/// Computed screen geometry for a single editor split window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PaneSlot {
    /// Target [`WindowId`].
    pub window_id: WindowId,
    /// Full bounding rectangle of this pane.
    pub pane_rect: Rect,
    /// Optional 1-row pane header bar (shown when multiple splits are open and height permits).
    pub header_rect: Option<Rect>,
    /// Line-number gutter rectangle (width 0 when disabled or pane is too narrow).
    pub gutter_rect: Rect,
    /// Editable code text viewport rectangle.
    pub text_rect: Rect,
    /// Whether this pane is the currently active/focused editor window.
    pub is_active: bool,
}

/// A 1-cell divider strip separating two split subtrees.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SplitDivider {
    /// Orientation of the divider line.
    pub direction: SplitDirection,
    /// Exact 1-cell-wide (vertical) or 1-cell-tall (horizontal) rectangle.
    pub rect: Rect,
}

/// Output of splitting `editor_area` across the binary [`vimrs::SplitLayout`] tree.
#[derive(Clone, Debug, Default)]
pub(super) struct SplitLayoutResult {
    /// Concrete geometry for every visible leaf window.
    pub panes: Vec<PaneSlot>,
    /// 1-cell separator lines between splits.
    pub dividers: Vec<SplitDivider>,
}

/// Computes the number of decimal digits required to display `n` (at least 1).
#[must_use]
pub(super) const fn decimal_digits(mut n: usize) -> usize {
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

/// Computes desired gutter column count (digits + left/right padding), or `0` if disabled.
#[must_use]
pub(super) fn gutter_cols(total_lines: usize, number: bool, relativenumber: bool) -> usize {
    if !number && !relativenumber {
        return 0;
    }
    decimal_digits(total_lines.max(1)).max(3) + 2
}

/// Computes the line number value to display for 0-based `line_idx` relative to `cursor_line`.
#[must_use]
pub(super) const fn format_line_number(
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

/// Computes integer `Rect`s for every split pane and divider inside `area`.
#[must_use]
pub(super) fn compute_split_layout(area: Rect, editor: &Editor) -> SplitLayoutResult {
    let mut raw_leaves = Vec::new();
    let mut dividers = Vec::new();
    collect_split_rects(
        editor.split_layout().root(),
        area,
        &mut raw_leaves,
        &mut dividers,
    );

    let multi_pane = raw_leaves.len() > 1;
    let active_id = editor.active_window_id();
    let cfg = &editor.config().editor;

    let mut panes = Vec::with_capacity(raw_leaves.len());
    for (window_id, pane_rect) in raw_leaves {
        if pane_rect.width == 0 || pane_rect.height == 0 {
            continue;
        }
        let total_lines = editor
            .windows()
            .iter()
            .find(|w| w.id == window_id)
            .and_then(|w| editor.buffer(w.buffer_id))
            .map_or(1, |b| b.len_lines().max(1));

        let (header_rect, body_rect) = if multi_pane && pane_rect.height >= 3 {
            (
                Some(Rect::new(pane_rect.x, pane_rect.y, pane_rect.width, 1)),
                Rect::new(
                    pane_rect.x,
                    pane_rect.y.saturating_add(1),
                    pane_rect.width,
                    pane_rect.height.saturating_sub(1),
                ),
            )
        } else {
            (None, pane_rect)
        };

        let desired_gutter = gutter_cols(total_lines, cfg.number, cfg.relativenumber);
        let gutter_w = if desired_gutter == 0 || body_rect.width <= 1 {
            0
        } else {
            let desired_u16 = u16::try_from(desired_gutter).unwrap_or(u16::MAX);
            if body_rect.width > desired_u16 {
                desired_u16
            } else {
                // Keep at least 1 text column on narrow panes.
                let min_digits =
                    u16::try_from(decimal_digits(total_lines.max(1)) + 1).unwrap_or(u16::MAX);
                if body_rect.width > min_digits {
                    min_digits
                } else {
                    0
                }
            }
        };

        let gutter_rect = Rect::new(body_rect.x, body_rect.y, gutter_w, body_rect.height);
        let text_rect = Rect::new(
            body_rect.x.saturating_add(gutter_w),
            body_rect.y,
            body_rect.width.saturating_sub(gutter_w),
            body_rect.height,
        );

        panes.push(PaneSlot {
            window_id,
            pane_rect,
            header_rect,
            gutter_rect,
            text_rect,
            is_active: window_id == active_id,
        });
    }

    SplitLayoutResult { panes, dividers }
}

fn normalized_ratio(ratio: f32) -> f32 {
    if ratio.is_finite() {
        ratio.clamp(0.05, 0.95)
    } else {
        0.5
    }
}

fn split_dimension(total: u16, ratio: f32) -> (u16, bool, u16) {
    if total >= 3 {
        let avail = total.saturating_sub(1);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let first = ((f32::from(avail) * normalized_ratio(ratio)).round() as u16)
            .clamp(1, avail.saturating_sub(1).max(1));
        let second = avail.saturating_sub(first);
        (first, true, second)
    } else if total == 2 {
        (1, false, 1)
    } else {
        (total, false, 0)
    }
}

fn collect_split_rects(
    node: &SplitNode,
    rect: Rect,
    leaves: &mut Vec<(WindowId, Rect)>,
    dividers: &mut Vec<SplitDivider>,
) {
    if rect.width == 0 || rect.height == 0 {
        return;
    }
    match node {
        SplitNode::Leaf(window_id) => {
            leaves.push((*window_id, rect));
        }
        SplitNode::Split {
            direction,
            ratio,
            first,
            second,
        } => match direction {
            SplitDirection::Vertical => {
                let (w1, has_div, w2) = split_dimension(rect.width, *ratio);
                let r1 = Rect::new(rect.x, rect.y, w1, rect.height);
                collect_split_rects(first, r1, leaves, dividers);
                if has_div {
                    let div_x = rect.x.saturating_add(w1);
                    dividers.push(SplitDivider {
                        direction: SplitDirection::Vertical,
                        rect: Rect::new(div_x, rect.y, 1, rect.height),
                    });
                    if w2 > 0 {
                        let r2 = Rect::new(div_x.saturating_add(1), rect.y, w2, rect.height);
                        collect_split_rects(second, r2, leaves, dividers);
                    }
                } else if w2 > 0 {
                    let r2 = Rect::new(rect.x.saturating_add(w1), rect.y, w2, rect.height);
                    collect_split_rects(second, r2, leaves, dividers);
                }
            }
            SplitDirection::Horizontal => {
                let (h1, has_div, h2) = split_dimension(rect.height, *ratio);
                let r1 = Rect::new(rect.x, rect.y, rect.width, h1);
                collect_split_rects(first, r1, leaves, dividers);
                if has_div {
                    let div_y = rect.y.saturating_add(h1);
                    dividers.push(SplitDivider {
                        direction: SplitDirection::Horizontal,
                        rect: Rect::new(rect.x, div_y, rect.width, 1),
                    });
                    if h2 > 0 {
                        let r2 = Rect::new(rect.x, div_y.saturating_add(1), rect.width, h2);
                        collect_split_rects(second, r2, leaves, dividers);
                    }
                } else if h2 > 0 {
                    let r2 = Rect::new(rect.x, rect.y.saturating_add(h1), rect.width, h2);
                    collect_split_rects(second, r2, leaves, dividers);
                }
            }
        },
    }
}

/// Paints 1-cell split dividers (`│`, `─`, and `┼` at intersections) into `buf`.
pub(super) fn draw_dividers(buf: &mut Buffer, dividers: &[SplitDivider], theme: &Theme) {
    let style = Style::default()
        .fg(to_color(theme.ui.split_border))
        .bg(to_color(theme.ui.background));

    for div in dividers {
        match div.direction {
            SplitDirection::Vertical => {
                let x = div.rect.x;
                for y in div.rect.y..div.rect.bottom() {
                    if let Some(cell) = buf.cell_mut((x, y)) {
                        let sym = if cell.symbol() == "─" { "┼" } else { "│" };
                        cell.set_symbol(sym).set_style(style);
                    }
                }
            }
            SplitDirection::Horizontal => {
                let y = div.rect.y;
                for x in div.rect.x..div.rect.right() {
                    if let Some(cell) = buf.cell_mut((x, y)) {
                        let sym = if cell.symbol() == "│" { "┼" } else { "─" };
                        cell.set_symbol(sym).set_style(style);
                    }
                }
            }
        }
    }
}
