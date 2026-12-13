//! Core text model for Vimrs.
//!
//! Provides the `ropey`-backed [`Buffer`], grapheme-aware [`Position`] and [`Cursor`],
//! [`Range`] and [`Selection`], [`Transaction`]/[`Edit`] undo-redo primitives, and local
//! [`Marks`].
//!
//! # Line and Newline Semantics
//!
//! - Every [`Buffer`] has at least one logical line (`len_lines() >= 1`).
//! - Line endings inside the internal [`ropey::Rope`] are normalized to `\n`; the
//!   original [`LineEnding`] (`Lf` or `CrLf`) and `trailing_newline` flag are preserved
//!   as buffer metadata so file saves round-trip faithfully.
//! - [`Buffer::from_text`] preserves the exact provided text without stripping trailing
//!   newlines so property tests against a naive `String` model match byte-for-byte.
//! - [`Buffer::from_file_contents`] stores file metadata (`encoding`, `line_ending`,
//!   `trailing_newline`) alongside normalized buffer contents.
//! - Column coordinates (`col_grapheme`) always count **Unicode extended grapheme
//!   clusters** on the line (excluding the trailing `\n`), never raw bytes or `char`s.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]
#![warn(missing_docs)]

pub mod buffer;
pub mod grapheme;
pub mod marks;
pub mod position;
pub mod transaction;

pub use buffer::{
    Buffer, BufferId, IncrementalEdit, LineEnding, TextEncoding, VersionedEdit,
    DEFAULT_MAX_UNDO_BYTES, DEFAULT_MAX_UNDO_NODES,
};
pub use marks::{Mark, Marks};
pub use position::{Cursor, Position, Range, Selection, SelectionKind};
pub use transaction::{Edit, Transaction};

use thiserror::Error;

/// Errors returned by `vimrs-core` buffer and mark operations.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum CoreError {
    /// A line index was out of bounds for the buffer.
    #[error("line index {line} out of bounds (buffer has {len_lines} lines)")]
    LineOutOfBounds {
        /// Requested 0-based line index.
        line: usize,
        /// Current total line count in the buffer.
        len_lines: usize,
    },

    /// A [`Range`] was malformed or out of bounds.
    #[error("invalid range {start:?}..{end:?}")]
    InvalidRange {
        /// Start position of the invalid range.
        start: Position,
        /// End position of the invalid range.
        end: Position,
    },

    /// A [`Transaction`] contained overlapping edits.
    #[error("transaction contains overlapping edits")]
    OverlappingEdits,

    /// An invalid mark name was supplied (local marks must be ASCII lowercase `'a'..='z'`).
    #[error("invalid mark name '{0}': expected 'a'..='z'")]
    InvalidMarkName(char),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn position_range_cursor_selection_and_error_display() {
        let p0 = Position::zero();
        let p1 = Position::new(2, 3);
        assert!(p0 < p1);

        let rev = Range::new(p1, p0);
        let norm = rev.normalized();
        assert_eq!(norm, Range::new(p0, p1));
        assert!(!norm.is_empty());
        assert!(Range::new(p0, p0).is_empty());
        assert!(rev.contains(Position::new(1, 0)));
        assert!(!rev.contains(p1));
        assert_eq!(
            Range::lines(1, 4),
            Range::new(Position::new(1, 0), Position::new(4, 0))
        );

        let c = Cursor::at(3, 7);
        assert_eq!(c.pos, Position::new(3, 7));
        assert_eq!(c.desired_col, 7);

        let sel = Selection::new(p1, p0, SelectionKind::Block);
        assert_eq!(sel.normalized_range(), Range::new(p0, p1));
        assert_eq!(sel.kind, SelectionKind::Block);

        let tx = Transaction::single(Edit::insert(p0, "hi"), p0, Position::new(0, 2))
            .with_description("insert hi");
        assert!(!tx.is_empty());
        assert_eq!(tx.description.as_deref(), Some("insert hi"));
        assert!(Transaction::new(Vec::new(), p0, p0).is_empty());

        assert!(CoreError::LineOutOfBounds {
            line: 5,
            len_lines: 2
        }
        .to_string()
        .contains("out of bounds"));
        assert!(CoreError::InvalidRange { start: p0, end: p1 }
            .to_string()
            .contains("invalid range"));
        assert!(CoreError::OverlappingEdits
            .to_string()
            .contains("overlapping"));
        assert!(CoreError::InvalidMarkName('A')
            .to_string()
            .contains("invalid mark name"));
    }
}
