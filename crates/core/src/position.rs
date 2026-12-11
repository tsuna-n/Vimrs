//! Grapheme-aware positions, ranges, cursors, and visual selections.

/// A 0-based buffer position expressed in lines and Unicode extended grapheme clusters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Position {
    /// 0-based line index.
    pub line: usize,
    /// 0-based grapheme-cluster column index within `line`.
    pub col_grapheme: usize,
}

impl Position {
    /// Creates a new [`Position`] at `(line, col_grapheme)`.
    #[must_use]
    pub const fn new(line: usize, col_grapheme: usize) -> Self {
        Self { line, col_grapheme }
    }

    /// Returns the origin position `(0, 0)`.
    #[must_use]
    pub const fn zero() -> Self {
        Self {
            line: 0,
            col_grapheme: 0,
        }
    }
}

/// A half-open `[start, end)` range of [`Position`]s in a buffer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Range {
    /// Start position (inclusive).
    pub start: Position,
    /// End position (exclusive).
    pub end: Position,
}

impl Range {
    /// Creates a new [`Range`] from `start` to `end`.
    #[must_use]
    pub const fn new(start: Position, end: Position) -> Self {
        Self { start, end }
    }

    /// Creates a range spanning whole lines from `start_line` through `end_line` (exclusive).
    #[must_use]
    pub const fn lines(start_line: usize, end_line: usize) -> Self {
        Self {
            start: Position::new(start_line, 0),
            end: Position::new(end_line, 0),
        }
    }

    /// Returns a range with `start <= end`.
    #[must_use]
    pub fn normalized(self) -> Self {
        if self.start <= self.end {
            self
        } else {
            Self {
                start: self.end,
                end: self.start,
            }
        }
    }

    /// Returns `true` if the range has zero length (`start == end`).
    #[must_use]
    pub fn is_empty(self) -> bool {
        self.start == self.end
    }

    /// Returns `true` if `pos` lies within `[start, end)` after normalization.
    #[must_use]
    pub fn contains(self, pos: Position) -> bool {
        let norm = self.normalized();
        pos >= norm.start && pos < norm.end
    }
}

/// A cursor position together with its sticky desired visual column for vertical motion.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Cursor {
    /// Current grapheme position of the cursor.
    pub pos: Position,
    /// Desired display/visual column preserved across vertical (`j`/`k`) movement.
    pub desired_col: usize,
}

impl Cursor {
    /// Creates a new [`Cursor`] at `pos` with `desired_col` initialized to `pos.col_grapheme`.
    #[must_use]
    pub const fn new(pos: Position) -> Self {
        Self {
            pos,
            desired_col: pos.col_grapheme,
        }
    }

    /// Creates a new [`Cursor`] at `(line, col_grapheme)`.
    #[must_use]
    pub const fn at(line: usize, col_grapheme: usize) -> Self {
        Self::new(Position::new(line, col_grapheme))
    }
}

/// Visual selection mode kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SelectionKind {
    /// Characterwise selection (`v`).
    Char,
    /// Linewise selection (`V`).
    Line,
    /// Blockwise / rectangular selection (`Ctrl-v`).
    Block,
}

/// An active selection defined by an anchor and a moving cursor head.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Selection {
    /// Fixed anchor position where selection started.
    pub anchor: Position,
    /// Active head (cursor) position.
    pub head: Position,
    /// Kind of visual selection (char, line, or block).
    pub kind: SelectionKind,
}

impl Selection {
    /// Creates a new [`Selection`].
    #[must_use]
    pub const fn new(anchor: Position, head: Position, kind: SelectionKind) -> Self {
        Self { anchor, head, kind }
    }

    /// Returns the normalized [`Range`] between `anchor` and `head`.
    #[must_use]
    pub fn normalized_range(self) -> Range {
        Range::new(self.anchor, self.head).normalized()
    }
}
