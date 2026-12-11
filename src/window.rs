//! Window viewports and binary-tree horizontal/vertical split layout.

use vimrs_core::{BufferId, Cursor};

/// Unique identifier for an editor [`Window`] viewport.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WindowId(pub u64);

/// A viewport displaying a [`vimrs_core::Buffer`] with its own independent cursor and scroll offset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Window {
    /// Unique window identifier.
    pub id: WindowId,
    /// Buffer currently displayed in this window.
    pub buffer_id: BufferId,
    /// Per-window cursor position and sticky desired column.
    pub cursor: Cursor,
    /// 0-based top visible line index.
    pub scroll_line: usize,
    /// 0-based leftmost visible display column (when line wrap is disabled).
    pub scroll_col: usize,
    /// Visible height in text rows (updated by UI on layout).
    pub viewport_lines: usize,
    /// Visible width in monospace columns (updated by UI on layout).
    pub viewport_cols: usize,
}

impl Window {
    /// Creates a new [`Window`] viewing `buffer_id` at `(0, 0)`.
    #[must_use]
    pub const fn new(id: WindowId, buffer_id: BufferId) -> Self {
        Self {
            id,
            buffer_id,
            cursor: Cursor::at(0, 0),
            scroll_line: 0,
            scroll_col: 0,
            viewport_lines: 24,
            viewport_cols: 80,
        }
    }
}

/// Split orientation (`:sp` horizontal vs `:vsp` vertical).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SplitDirection {
    /// Top/bottom split (`:sp`).
    Horizontal,
    /// Left/right split (`:vsp`).
    Vertical,
}

/// Directional focus navigation (`Ctrl-w h/j/k/l`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NavDirection {
    /// Left (`Ctrl-w h`).
    Left,
    /// Down (`Ctrl-w j`).
    Down,
    /// Up (`Ctrl-w k`).
    Up,
    /// Right (`Ctrl-w l`).
    Right,
}

/// Binary tree node representing nested window splits.
#[derive(Clone, Debug, PartialEq)]
pub enum SplitNode {
    /// A leaf pane hosting a single [`WindowId`].
    Leaf(WindowId),
    /// A container dividing space between `first` and `second`.
    Split {
        /// Horizontal (top/bottom) or vertical (left/right) division.
        direction: SplitDirection,
        /// Fraction of space allocated to `first` in `(0.0, 1.0)`.
        ratio: f32,
        /// First child (top or left).
        first: Box<SplitNode>,
        /// Second child (bottom or right).
        second: Box<SplitNode>,
    },
}

/// Computed screen rectangle for a [`WindowId`] within a given parent bounding box.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WindowRect {
    /// Target window identifier.
    pub window_id: WindowId,
    /// Left X coordinate.
    pub x: f32,
    /// Top Y coordinate.
    pub y: f32,
    /// Width in logical pixels or normalized units.
    pub width: f32,
    /// Height in logical pixels or normalized units.
    pub height: f32,
}

/// Manages the binary split tree of open editor windows.
#[derive(Clone, Debug, PartialEq)]
pub struct SplitLayout {
    root: SplitNode,
}

impl SplitLayout {
    /// Creates a single-window layout rooted at `initial`.
    #[must_use]
    pub const fn new(initial: WindowId) -> Self {
        Self {
            root: SplitNode::Leaf(initial),
        }
    }

    /// Returns the root [`SplitNode`] of the layout tree.
    #[must_use]
    pub const fn root(&self) -> &SplitNode {
        &self.root
    }

    /// Splits the leaf node matching `target` into `target` and `new_window`.
    ///
    /// If `target` is not present in the layout or `new_window` already exists in the tree,
    /// this method leaves the layout unchanged.
    pub fn split(&mut self, target: WindowId, new_window: WindowId, direction: SplitDirection) {
        if target == new_window || contains_window(&self.root, new_window) {
            return;
        }
        let _ = split_node(&mut self.root, target, new_window, direction);
    }

    /// Removes `target` from the split tree, returning a fallback [`WindowId`] to focus
    /// (or `None` if `target` was the last remaining window or was not present in the layout).
    pub fn close(&mut self, target: WindowId) -> Option<WindowId> {
        let placeholder = SplitNode::Leaf(WindowId(0));
        let root = std::mem::replace(&mut self.root, placeholder);
        let (new_root, result) = remove_node(root, target);
        self.root = new_root;
        match result {
            RemoveResult::Removed { fallback } => Some(fallback),
            RemoveResult::RemoveSelf | RemoveResult::NotFound => None,
        }
    }

    /// Computes flat [`WindowRect`]s for every leaf window inside `(x, y, width, height)`.
    #[must_use]
    pub fn layout_rects(&self, x: f32, y: f32, width: f32, height: f32) -> Vec<WindowRect> {
        let mut rects = Vec::new();
        let clamped_w = if width.is_finite() {
            width.max(0.0)
        } else {
            0.0
        };
        let clamped_h = if height.is_finite() {
            height.max(0.0)
        } else {
            0.0
        };
        collect_rects(&self.root, x, y, clamped_w, clamped_h, &mut rects);
        rects
    }

    /// Finds the neighboring window from `active` in `direction` (`Ctrl-w h/j/k/l`).
    #[must_use]
    pub fn navigate(&self, active: WindowId, direction: NavDirection) -> Option<WindowId> {
        const EPS: f64 = 1e-9;

        let mut rects = Vec::new();
        collect_rects_f64(&self.root, 0.0, 0.0, 1.0, 1.0, &mut rects);

        let current = *rects.iter().find(|r| r.window_id == active)?;
        let cur_cx = current.center_x();
        let cur_cy = current.center_y();

        let mut best: Option<NavCandidate> = None;

        for &cand in &rects {
            if cand.window_id == active {
                continue;
            }

            let (in_direction, primary_gap, overlap, perp_dist, tie) = match direction {
                NavDirection::Left => (
                    cand.right() <= current.x + EPS && cand.x < current.x - EPS,
                    (current.x - cand.right()).max(0.0),
                    current.bottom().min(cand.bottom()) - current.y.max(cand.y),
                    (cand.center_y() - cur_cy).abs(),
                    cand.y,
                ),
                NavDirection::Right => (
                    cand.x >= current.right() - EPS && cand.right() > current.right() + EPS,
                    (cand.x - current.right()).max(0.0),
                    current.bottom().min(cand.bottom()) - current.y.max(cand.y),
                    (cand.center_y() - cur_cy).abs(),
                    cand.y,
                ),
                NavDirection::Up => (
                    cand.bottom() <= current.y + EPS && cand.y < current.y - EPS,
                    (current.y - cand.bottom()).max(0.0),
                    current.right().min(cand.right()) - current.x.max(cand.x),
                    (cand.center_x() - cur_cx).abs(),
                    cand.x,
                ),
                NavDirection::Down => (
                    cand.y >= current.bottom() - EPS && cand.bottom() > current.bottom() + EPS,
                    (cand.y - current.bottom()).max(0.0),
                    current.right().min(cand.right()) - current.x.max(cand.x),
                    (cand.center_x() - cur_cx).abs(),
                    cand.x,
                ),
            };

            if !in_direction || overlap <= EPS {
                continue;
            }

            let candidate = NavCandidate {
                window_id: cand.window_id,
                primary_gap,
                perp_dist,
                tie,
            };

            let replace = match best {
                None => true,
                Some(prev) => is_better_candidate(candidate, prev, EPS),
            };
            if replace {
                best = Some(candidate);
            }
        }

        best.map(|c| c.window_id)
    }

    /// Returns the next window in layout traversal order (`Ctrl-w w`), wrapping around to the
    /// first window after the last.
    ///
    /// Returns `None` if `active` is not present in the layout.
    #[must_use]
    pub fn next_window(&self, active: WindowId) -> Option<WindowId> {
        let mut leaves = Vec::new();
        collect_leaves(&self.root, &mut leaves);
        let idx = leaves.iter().position(|&id| id == active)?;
        leaves.get((idx + 1) % leaves.len()).copied()
    }
}

enum RemoveResult {
    NotFound,
    RemoveSelf,
    Removed { fallback: WindowId },
}

#[derive(Clone, Copy)]
struct Rect64 {
    window_id: WindowId,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

impl Rect64 {
    fn right(self) -> f64 {
        self.x + self.width
    }

    fn bottom(self) -> f64 {
        self.y + self.height
    }

    fn center_x(self) -> f64 {
        self.x + self.width * 0.5
    }

    fn center_y(self) -> f64 {
        self.y + self.height * 0.5
    }
}

#[derive(Clone, Copy)]
struct NavCandidate {
    window_id: WindowId,
    primary_gap: f64,
    perp_dist: f64,
    tie: f64,
}

fn is_better_candidate(cand: NavCandidate, prev: NavCandidate, eps: f64) -> bool {
    if (cand.primary_gap - prev.primary_gap).abs() > eps {
        return cand.primary_gap < prev.primary_gap;
    }
    if (cand.perp_dist - prev.perp_dist).abs() > eps {
        return cand.perp_dist < prev.perp_dist;
    }
    if (cand.tie - prev.tie).abs() > eps {
        return cand.tie < prev.tie;
    }
    cand.window_id < prev.window_id
}

fn contains_window(node: &SplitNode, target: WindowId) -> bool {
    match node {
        SplitNode::Leaf(id) => *id == target,
        SplitNode::Split { first, second, .. } => {
            contains_window(first, target) || contains_window(second, target)
        }
    }
}

fn split_node(
    node: &mut SplitNode,
    target: WindowId,
    new_window: WindowId,
    direction: SplitDirection,
) -> bool {
    match node {
        SplitNode::Leaf(id) => {
            if *id == target {
                *node = SplitNode::Split {
                    direction,
                    ratio: 0.5,
                    first: Box::new(SplitNode::Leaf(target)),
                    second: Box::new(SplitNode::Leaf(new_window)),
                };
                true
            } else {
                false
            }
        }
        SplitNode::Split { first, second, .. } => {
            split_node(first, target, new_window, direction)
                || split_node(second, target, new_window, direction)
        }
    }
}

fn first_leaf(node: &SplitNode) -> WindowId {
    match node {
        SplitNode::Leaf(id) => *id,
        SplitNode::Split { first, .. } => first_leaf(first),
    }
}

fn last_leaf(node: &SplitNode) -> WindowId {
    match node {
        SplitNode::Leaf(id) => *id,
        SplitNode::Split { second, .. } => last_leaf(second),
    }
}

fn remove_node(node: SplitNode, target: WindowId) -> (SplitNode, RemoveResult) {
    match node {
        SplitNode::Leaf(id) => {
            if id == target {
                (SplitNode::Leaf(id), RemoveResult::RemoveSelf)
            } else {
                (SplitNode::Leaf(id), RemoveResult::NotFound)
            }
        }
        SplitNode::Split {
            direction,
            ratio,
            first,
            second,
        } => {
            let (first_node, first_res) = remove_node(*first, target);
            match first_res {
                RemoveResult::RemoveSelf => {
                    let fallback = first_leaf(&second);
                    return (*second, RemoveResult::Removed { fallback });
                }
                RemoveResult::Removed { fallback } => {
                    return (
                        SplitNode::Split {
                            direction,
                            ratio,
                            first: Box::new(first_node),
                            second,
                        },
                        RemoveResult::Removed { fallback },
                    );
                }
                RemoveResult::NotFound => {}
            }

            let (second_node, second_res) = remove_node(*second, target);
            match second_res {
                RemoveResult::RemoveSelf => {
                    let fallback = last_leaf(&first_node);
                    (first_node, RemoveResult::Removed { fallback })
                }
                RemoveResult::Removed { fallback } => (
                    SplitNode::Split {
                        direction,
                        ratio,
                        first: Box::new(first_node),
                        second: Box::new(second_node),
                    },
                    RemoveResult::Removed { fallback },
                ),
                RemoveResult::NotFound => (
                    SplitNode::Split {
                        direction,
                        ratio,
                        first: Box::new(first_node),
                        second: Box::new(second_node),
                    },
                    RemoveResult::NotFound,
                ),
            }
        }
    }
}

fn normalized_ratio(ratio: f32) -> f32 {
    if ratio.is_finite() {
        ratio.clamp(0.0, 1.0)
    } else {
        0.5
    }
}

fn collect_rects(
    node: &SplitNode,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    out: &mut Vec<WindowRect>,
) {
    match node {
        SplitNode::Leaf(window_id) => {
            out.push(WindowRect {
                window_id: *window_id,
                x,
                y,
                width,
                height,
            });
        }
        SplitNode::Split {
            direction,
            ratio,
            first,
            second,
        } => {
            let r = normalized_ratio(*ratio);
            match direction {
                SplitDirection::Horizontal => {
                    let first_h = height * r;
                    let second_h = (height - first_h).max(0.0);
                    collect_rects(first, x, y, width, first_h, out);
                    collect_rects(second, x, y + first_h, width, second_h, out);
                }
                SplitDirection::Vertical => {
                    let first_w = width * r;
                    let second_w = (width - first_w).max(0.0);
                    collect_rects(first, x, y, first_w, height, out);
                    collect_rects(second, x + first_w, y, second_w, height, out);
                }
            }
        }
    }
}

fn collect_rects_f64(
    node: &SplitNode,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    out: &mut Vec<Rect64>,
) {
    match node {
        SplitNode::Leaf(window_id) => {
            out.push(Rect64 {
                window_id: *window_id,
                x,
                y,
                width,
                height,
            });
        }
        SplitNode::Split {
            direction,
            ratio,
            first,
            second,
        } => {
            let r = f64::from(normalized_ratio(*ratio));
            match direction {
                SplitDirection::Horizontal => {
                    let first_h = height * r;
                    let second_h = (height - first_h).max(0.0);
                    collect_rects_f64(first, x, y, width, first_h, out);
                    collect_rects_f64(second, x, y + first_h, width, second_h, out);
                }
                SplitDirection::Vertical => {
                    let first_w = width * r;
                    let second_w = (width - first_w).max(0.0);
                    collect_rects_f64(first, x, y, first_w, height, out);
                    collect_rects_f64(second, x + first_w, y, second_w, height, out);
                }
            }
        }
    }
}

fn collect_leaves(node: &SplitNode, out: &mut Vec<WindowId>) {
    match node {
        SplitNode::Leaf(id) => out.push(*id),
        SplitNode::Split { first, second, .. } => {
            collect_leaves(first, out);
            collect_leaves(second, out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect_for(rects: &[WindowRect], id: WindowId) -> WindowRect {
        rects
            .iter()
            .copied()
            .find(|r| r.window_id == id)
            .expect("window rect should exist")
    }

    fn assert_approx(actual: f32, expected: f32) {
        assert!(
            (actual - expected).abs() < 1e-4,
            "expected {expected}, got {actual}"
        );
    }

    #[test]
    fn single_window_layout_navigation_cycle_and_close() {
        let w1 = WindowId(1);
        let unknown = WindowId(99);
        let mut layout = SplitLayout::new(w1);

        assert_eq!(layout.root(), &SplitNode::Leaf(w1));

        let rects = layout.layout_rects(10.0, 20.0, 200.0, 100.0);
        assert_eq!(rects.len(), 1);
        assert_eq!(rects[0].window_id, w1);
        assert_approx(rects[0].x, 10.0);
        assert_approx(rects[0].y, 20.0);
        assert_approx(rects[0].width, 200.0);
        assert_approx(rects[0].height, 100.0);

        for dir in [
            NavDirection::Left,
            NavDirection::Down,
            NavDirection::Up,
            NavDirection::Right,
        ] {
            assert_eq!(layout.navigate(w1, dir), None);
        }

        assert_eq!(layout.next_window(w1), Some(w1));
        assert_eq!(layout.next_window(unknown), None);

        assert_eq!(layout.close(unknown), None);
        assert_eq!(layout.root(), &SplitNode::Leaf(w1));

        assert_eq!(layout.close(w1), None);
        assert_eq!(layout.root(), &SplitNode::Leaf(w1));
    }

    #[test]
    fn horizontal_split_layout_navigation_and_cycle() {
        let (w1, w2) = (WindowId(1), WindowId(2));
        let mut layout = SplitLayout::new(w1);
        layout.split(w1, w2, SplitDirection::Horizontal);

        let rects = layout.layout_rects(0.0, 0.0, 100.0, 80.0);
        assert_eq!(rects.len(), 2);
        let r1 = rect_for(&rects, w1);
        let r2 = rect_for(&rects, w2);
        assert_approx(r1.x, 0.0);
        assert_approx(r1.y, 0.0);
        assert_approx(r1.width, 100.0);
        assert_approx(r1.height, 40.0);
        assert_approx(r2.x, 0.0);
        assert_approx(r2.y, 40.0);
        assert_approx(r2.width, 100.0);
        assert_approx(r2.height, 40.0);

        assert_eq!(layout.navigate(w1, NavDirection::Down), Some(w2));
        assert_eq!(layout.navigate(w2, NavDirection::Up), Some(w1));
        assert_eq!(layout.navigate(w1, NavDirection::Up), None);
        assert_eq!(layout.navigate(w1, NavDirection::Left), None);
        assert_eq!(layout.navigate(w1, NavDirection::Right), None);
        assert_eq!(layout.navigate(w2, NavDirection::Down), None);
        assert_eq!(layout.navigate(w2, NavDirection::Left), None);
        assert_eq!(layout.navigate(w2, NavDirection::Right), None);

        assert_eq!(layout.next_window(w1), Some(w2));
        assert_eq!(layout.next_window(w2), Some(w1));
    }

    #[test]
    fn vertical_split_layout_navigation_and_cycle() {
        let (w1, w2) = (WindowId(1), WindowId(2));
        let mut layout = SplitLayout::new(w1);
        layout.split(w1, w2, SplitDirection::Vertical);

        let rects = layout.layout_rects(5.0, 10.0, 120.0, 60.0);
        assert_eq!(rects.len(), 2);
        let r1 = rect_for(&rects, w1);
        let r2 = rect_for(&rects, w2);
        assert_approx(r1.x, 5.0);
        assert_approx(r1.y, 10.0);
        assert_approx(r1.width, 60.0);
        assert_approx(r1.height, 60.0);
        assert_approx(r2.x, 65.0);
        assert_approx(r2.y, 10.0);
        assert_approx(r2.width, 60.0);
        assert_approx(r2.height, 60.0);

        assert_eq!(layout.navigate(w1, NavDirection::Right), Some(w2));
        assert_eq!(layout.navigate(w2, NavDirection::Left), Some(w1));
        assert_eq!(layout.navigate(w1, NavDirection::Left), None);
        assert_eq!(layout.navigate(w1, NavDirection::Up), None);
        assert_eq!(layout.navigate(w1, NavDirection::Down), None);
        assert_eq!(layout.navigate(w2, NavDirection::Right), None);
        assert_eq!(layout.navigate(w2, NavDirection::Up), None);
        assert_eq!(layout.navigate(w2, NavDirection::Down), None);

        assert_eq!(layout.next_window(w1), Some(w2));
        assert_eq!(layout.next_window(w2), Some(w1));
    }

    #[test]
    fn nested_2x2_grid_layout_navigation_and_wrap_around() {
        // +-------+-------+
        // |   1   |   3   |
        // +-------+-------+
        // |   2   |   4   |
        // +-------+-------+
        let (w1, w2, w3, w4) = (WindowId(1), WindowId(2), WindowId(3), WindowId(4));
        let mut layout = SplitLayout::new(w1);
        layout.split(w1, w3, SplitDirection::Vertical);
        layout.split(w1, w2, SplitDirection::Horizontal);
        layout.split(w3, w4, SplitDirection::Horizontal);

        let rects = layout.layout_rects(0.0, 0.0, 100.0, 100.0);
        assert_eq!(rects.len(), 4);
        assert_approx(rect_for(&rects, w1).x, 0.0);
        assert_approx(rect_for(&rects, w1).y, 0.0);
        assert_approx(rect_for(&rects, w2).x, 0.0);
        assert_approx(rect_for(&rects, w2).y, 50.0);
        assert_approx(rect_for(&rects, w3).x, 50.0);
        assert_approx(rect_for(&rects, w3).y, 0.0);
        assert_approx(rect_for(&rects, w4).x, 50.0);
        assert_approx(rect_for(&rects, w4).y, 50.0);
        for r in &rects {
            assert_approx(r.width, 50.0);
            assert_approx(r.height, 50.0);
        }

        // All 16 directional queries
        assert_eq!(layout.navigate(w1, NavDirection::Right), Some(w3));
        assert_eq!(layout.navigate(w1, NavDirection::Down), Some(w2));
        assert_eq!(layout.navigate(w1, NavDirection::Left), None);
        assert_eq!(layout.navigate(w1, NavDirection::Up), None);

        assert_eq!(layout.navigate(w2, NavDirection::Right), Some(w4));
        assert_eq!(layout.navigate(w2, NavDirection::Up), Some(w1));
        assert_eq!(layout.navigate(w2, NavDirection::Left), None);
        assert_eq!(layout.navigate(w2, NavDirection::Down), None);

        assert_eq!(layout.navigate(w3, NavDirection::Left), Some(w1));
        assert_eq!(layout.navigate(w3, NavDirection::Down), Some(w4));
        assert_eq!(layout.navigate(w3, NavDirection::Right), None);
        assert_eq!(layout.navigate(w3, NavDirection::Up), None);

        assert_eq!(layout.navigate(w4, NavDirection::Left), Some(w2));
        assert_eq!(layout.navigate(w4, NavDirection::Up), Some(w3));
        assert_eq!(layout.navigate(w4, NavDirection::Right), None);
        assert_eq!(layout.navigate(w4, NavDirection::Down), None);

        // Ctrl-w w traversal wrap-around: 1 -> 2 -> 3 -> 4 -> 1
        assert_eq!(layout.next_window(w1), Some(w2));
        assert_eq!(layout.next_window(w2), Some(w3));
        assert_eq!(layout.next_window(w3), Some(w4));
        assert_eq!(layout.next_window(w4), Some(w1));
    }

    #[test]
    fn nested_t_split_and_asymmetric_directional_navigation() {
        // +-------+-------+
        // |       |   2   |
        // |   1   +---+---+
        // |       | 3 | 4 |
        // +-------+---+---+
        let (w1, w2, w3, w4) = (WindowId(1), WindowId(2), WindowId(3), WindowId(4));
        let mut layout = SplitLayout::new(w1);
        layout.split(w1, w2, SplitDirection::Vertical);
        layout.split(w2, w3, SplitDirection::Horizontal);
        layout.split(w3, w4, SplitDirection::Vertical);

        // Moving right from tall pane 1 breaks symmetry toward top-most neighbor 2.
        assert_eq!(layout.navigate(w1, NavDirection::Right), Some(w2));
        assert_eq!(layout.navigate(w2, NavDirection::Left), Some(w1));
        assert_eq!(layout.navigate(w3, NavDirection::Left), Some(w1));
        assert_eq!(layout.navigate(w4, NavDirection::Left), Some(w3));
        assert_eq!(layout.navigate(w3, NavDirection::Right), Some(w4));
        assert_eq!(layout.navigate(w2, NavDirection::Down), Some(w3));
        assert_eq!(layout.navigate(w3, NavDirection::Up), Some(w2));
        assert_eq!(layout.navigate(w4, NavDirection::Up), Some(w2));
        assert_eq!(layout.navigate(w4, NavDirection::Right), None);
        assert_eq!(layout.navigate(w4, NavDirection::Down), None);
    }

    #[test]
    fn three_column_split_prefers_immediately_adjacent_pane() {
        // +------+---+----+
        // |  1   | 2 | 3  |
        // +------+---+----+
        let (w1, w2, w3) = (WindowId(1), WindowId(2), WindowId(3));
        let mut layout = SplitLayout::new(w1);
        layout.split(w1, w2, SplitDirection::Vertical);
        layout.split(w2, w3, SplitDirection::Vertical);

        assert_eq!(layout.navigate(w1, NavDirection::Right), Some(w2));
        assert_eq!(layout.navigate(w2, NavDirection::Right), Some(w3));
        assert_eq!(layout.navigate(w3, NavDirection::Left), Some(w2));
        assert_eq!(layout.navigate(w2, NavDirection::Left), Some(w1));

        assert_eq!(layout.next_window(w1), Some(w2));
        assert_eq!(layout.next_window(w2), Some(w3));
        assert_eq!(layout.next_window(w3), Some(w1));
    }

    #[test]
    fn close_nested_splits_collapses_tree_until_last_window() {
        let (w1, w2, w3, w4) = (WindowId(1), WindowId(2), WindowId(3), WindowId(4));
        let mut layout = SplitLayout::new(w1);
        layout.split(w1, w3, SplitDirection::Vertical);
        layout.split(w1, w2, SplitDirection::Horizontal);
        layout.split(w3, w4, SplitDirection::Horizontal);

        // Close top-left (w1): sibling w2 takes over full left half.
        assert_eq!(layout.close(w1), Some(w2));
        let rects = layout.layout_rects(0.0, 0.0, 100.0, 100.0);
        assert_eq!(rects.len(), 3);
        let r2 = rect_for(&rects, w2);
        assert_approx(r2.x, 0.0);
        assert_approx(r2.y, 0.0);
        assert_approx(r2.width, 50.0);
        assert_approx(r2.height, 100.0);
        assert_eq!(layout.navigate(w3, NavDirection::Left), Some(w2));
        assert_eq!(layout.navigate(w4, NavDirection::Left), Some(w2));

        // Close bottom-right (w4): sibling w3 takes over full right half.
        assert_eq!(layout.close(w4), Some(w3));
        let rects = layout.layout_rects(0.0, 0.0, 100.0, 100.0);
        assert_eq!(rects.len(), 2);
        let r3 = rect_for(&rects, w3);
        assert_approx(r3.x, 50.0);
        assert_approx(r3.y, 0.0);
        assert_approx(r3.width, 50.0);
        assert_approx(r3.height, 100.0);

        // Close left (w2): w3 becomes sole root leaf.
        assert_eq!(layout.close(w2), Some(w3));
        assert_eq!(layout.root(), &SplitNode::Leaf(w3));

        // Closing last remaining window returns None and keeps w3 as root.
        assert_eq!(layout.close(w3), None);
        assert_eq!(layout.root(), &SplitNode::Leaf(w3));
    }

    #[test]
    fn close_with_subtree_sibling_selects_spatially_adjacent_leaf() {
        let (w1, w2, w3) = (WindowId(1), WindowId(2), WindowId(3));

        // Vertical(1, Vertical(2, 3)) -> closing 1 returns first leaf of sibling (2).
        let mut left_heavy = SplitLayout::new(w1);
        left_heavy.split(w1, w2, SplitDirection::Vertical);
        left_heavy.split(w2, w3, SplitDirection::Vertical);
        assert_eq!(left_heavy.close(w1), Some(w2));

        // Vertical(Vertical(1, 2), 3) -> closing 3 returns last leaf of sibling (2).
        let mut right_heavy = SplitLayout::new(w1);
        right_heavy.split(w1, w3, SplitDirection::Vertical);
        right_heavy.split(w1, w2, SplitDirection::Vertical);
        assert_eq!(right_heavy.close(w3), Some(w2));
    }

    #[test]
    fn split_close_and_navigate_handle_unknown_and_duplicate_ids_safely() {
        let (w1, w2, unknown) = (WindowId(1), WindowId(2), WindowId(42));
        let mut layout = SplitLayout::new(w1);

        // Unknown target and self-split are no-ops.
        layout.split(unknown, w2, SplitDirection::Vertical);
        assert_eq!(layout.root(), &SplitNode::Leaf(w1));
        layout.split(w1, w1, SplitDirection::Horizontal);
        assert_eq!(layout.root(), &SplitNode::Leaf(w1));

        // Duplicate new_window is rejected.
        layout.split(w1, w2, SplitDirection::Horizontal);
        let snapshot = layout.clone();
        layout.split(w2, w1, SplitDirection::Vertical);
        assert_eq!(layout, snapshot);

        // Unknown close and navigate return None without mutating layout.
        assert_eq!(layout.close(unknown), None);
        assert_eq!(layout, snapshot);
        assert_eq!(layout.navigate(unknown, NavDirection::Right), None);
    }

    #[test]
    fn layout_rects_preserves_total_area_and_handles_degenerate_bounds() {
        let mut layout = SplitLayout::new(WindowId(1));
        layout.split(WindowId(1), WindowId(2), SplitDirection::Vertical);
        layout.split(WindowId(2), WindowId(3), SplitDirection::Horizontal);
        layout.split(WindowId(3), WindowId(4), SplitDirection::Vertical);
        layout.split(WindowId(1), WindowId(5), SplitDirection::Horizontal);

        let rects = layout.layout_rects(12.5, 7.5, 320.0, 240.0);
        assert_eq!(rects.len(), 5);
        let total_area: f32 = rects.iter().map(|r| r.width * r.height).sum();
        assert_approx(total_area, 320.0 * 240.0);

        let neg_rects = layout.layout_rects(0.0, 0.0, -10.0, f32::NAN);
        assert_eq!(neg_rects.len(), 5);
        for r in neg_rects {
            assert_approx(r.width, 0.0);
            assert_approx(r.height, 0.0);
        }
    }
}
