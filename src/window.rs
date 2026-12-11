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
    pub fn split(&mut self, target: WindowId, new_window: WindowId, direction: SplitDirection) {
        let _ = (self, target, new_window, direction);
        todo!("Phase 2 (Integration): implement SplitLayout::split")
    }

    /// Removes `target` from the split tree, returning a fallback [`WindowId`] to focus
    /// (or `None` if `target` was the last remaining window).
    pub fn close(&mut self, target: WindowId) -> Option<WindowId> {
        let _ = (self, target);
        todo!("Phase 2 (Integration): implement SplitLayout::close")
    }

    /// Computes flat [`WindowRect`]s for every leaf window inside `(x, y, width, height)`.
    #[must_use]
    pub fn layout_rects(&self, x: f32, y: f32, width: f32, height: f32) -> Vec<WindowRect> {
        let _ = (self, x, y, width, height);
        todo!("Phase 2 (Integration): implement SplitLayout::layout_rects")
    }

    /// Finds the neighboring window from `active` in `direction` (`Ctrl-w h/j/k/l`).
    #[must_use]
    pub fn navigate(&self, active: WindowId, direction: NavDirection) -> Option<WindowId> {
        let _ = (self, active, direction);
        todo!("Phase 2 (Integration): implement SplitLayout::navigate")
    }

    /// Returns the next window in layout traversal order (`Ctrl-w w`).
    #[must_use]
    pub fn next_window(&self, active: WindowId) -> Option<WindowId> {
        let _ = (self, active);
        todo!("Phase 2 (Integration): implement SplitLayout::next_window")
    }
}
