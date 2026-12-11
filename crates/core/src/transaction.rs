//! Atomic edits and undoable transactions.

use crate::position::{Position, Range};

/// A single text replacement over a half-open grapheme [`Range`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Edit {
    /// Half-open `[start, end)` range to replace (normalized before application).
    pub range: Range,
    /// Replacement UTF-8 text (empty string for pure deletion).
    pub replacement: String,
}

impl Edit {
    /// Creates a replacement edit over `range`.
    #[must_use]
    pub fn replace(range: Range, replacement: impl Into<String>) -> Self {
        Self {
            range,
            replacement: replacement.into(),
        }
    }

    /// Creates a pure insertion edit at `pos`.
    #[must_use]
    pub fn insert(pos: Position, text: impl Into<String>) -> Self {
        Self {
            range: Range::new(pos, pos),
            replacement: text.into(),
        }
    }

    /// Creates a pure deletion edit over `range`.
    #[must_use]
    pub fn delete(range: Range) -> Self {
        Self {
            range,
            replacement: String::new(),
        }
    }
}

/// An atomic group of non-overlapping [`Edit`]s forming a single undo/redo step.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Transaction {
    /// Edits applied atomically against the pre-transaction buffer coordinates.
    pub edits: Vec<Edit>,
    /// Cursor position before applying the transaction (restored on undo).
    pub cursor_before: Position,
    /// Cursor position after applying the transaction (restored on redo).
    pub cursor_after: Position,
    /// Optional human-readable description for debugging or undo inspection.
    pub description: Option<String>,
}

impl Transaction {
    /// Creates a new [`Transaction`] containing `edits`.
    #[must_use]
    pub fn new(edits: Vec<Edit>, cursor_before: Position, cursor_after: Position) -> Self {
        Self {
            edits,
            cursor_before,
            cursor_after,
            description: None,
        }
    }

    /// Creates a single-edit [`Transaction`].
    #[must_use]
    pub fn single(edit: Edit, cursor_before: Position, cursor_after: Position) -> Self {
        Self::new(vec![edit], cursor_before, cursor_after)
    }

    /// Attaches a human-readable description to this transaction.
    #[must_use]
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Returns `true` if this transaction contains no edits.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.edits.is_empty()
    }
}
