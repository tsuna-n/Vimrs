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
//! - [`Buffer::from_str`] preserves the exact provided text without stripping trailing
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

pub use buffer::{Buffer, BufferId, LineEnding, TextEncoding};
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
