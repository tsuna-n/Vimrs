//! Ex `:s` / `:%s` regular-expression substitution.

use vimrs_core::{Buffer, Position};

use crate::command::{LineRange, SubstituteFlags};
use crate::ExError;

/// Summary returned after applying `:s` substitution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SubstituteResult {
    /// Total number of regex matches replaced.
    pub replacements: usize,
    /// Number of distinct lines modified.
    pub lines_changed: usize,
    /// Suggested cursor position after substitution (last modified line, col 0).
    pub cursor_after: Position,
}

/// Applies regex substitution across `range` as a single atomic [`vimrs_core::Transaction`].
///
/// # Errors
///
/// Returns [`ExError::InvalidRegex`] on bad regex, [`ExError::InvalidRange`] if `range` is
/// out of bounds, [`ExError::PatternNotFound`] if zero matches were found, or [`ExError::Core`].
pub fn substitute(
    buffer: &mut Buffer,
    current_line: usize,
    range: LineRange,
    pattern: &str,
    replacement: &str,
    flags: SubstituteFlags,
) -> Result<SubstituteResult, ExError> {
    let _ = (buffer, current_line, range, pattern, replacement, flags);
    todo!("Phase 1 (EX): implement ex::substitute")
}
