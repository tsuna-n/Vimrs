//! Regex incremental search engine (`/`, `?`, `n`, `N`, `*`, `#`).

use std::ops::Range as StdRange;

use vimrs_core::{Buffer, Position, Range};

use crate::ExError;

/// Search travel direction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SearchDirection {
    /// Forward search (`/` and `*`).
    #[default]
    Forward,
    /// Backward search (`?` and `#`).
    Backward,
}

/// A single regex match expressed in grapheme [`Range`] coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SearchMatch {
    /// Half-open grapheme range of the match.
    pub range: Range,
}

/// Incremental regex search state and matcher.
#[derive(Clone, Debug, Default)]
pub struct SearchEngine {
    pattern: Option<String>,
    direction: SearchDirection,
    highlighted: bool,
}

impl SearchEngine {
    /// Creates an empty [`SearchEngine`] with no active pattern.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Compiles and activates `pattern` in `direction`, enabling match highlighting.
    ///
    /// # Errors
    ///
    /// Returns [`ExError::InvalidRegex`] if `pattern` is not a valid regular expression.
    pub fn set_pattern(
        &mut self,
        pattern: &str,
        direction: SearchDirection,
    ) -> Result<(), ExError> {
        let _ = (self, pattern, direction);
        todo!("Phase 1 (EX): implement SearchEngine::set_pattern")
    }

    /// Returns the active regex pattern string, if any.
    #[must_use]
    pub fn pattern(&self) -> Option<&str> {
        self.pattern.as_deref()
    }

    /// Returns the active search direction.
    #[must_use]
    pub fn direction(&self) -> SearchDirection {
        self.direction
    }

    /// Returns `true` if search highlights should currently be rendered.
    #[must_use]
    pub fn is_highlighted(&self) -> bool {
        self.highlighted
    }

    /// Clears active highlight (`:noh`) while keeping the last pattern available for `n`/`N`.
    pub fn clear_highlight(&mut self) {
        self.highlighted = false;
    }

    /// Finds all matches inside `visible_lines` (0-based half-open line range) for fast rendering.
    ///
    /// Returns an empty `Vec` if no pattern is active or highlighting is cleared.
    #[must_use]
    pub fn matches_in_lines(
        &self,
        buffer: &Buffer,
        visible_lines: StdRange<usize>,
    ) -> Vec<SearchMatch> {
        let _ = (self, buffer, visible_lines);
        todo!("Phase 1 (EX): implement SearchEngine::matches_in_lines")
    }

    /// Finds the next match starting from `from`, wrapping around buffer ends.
    ///
    /// Respects the engine's stored [`SearchDirection`], inverted when `reverse` is `true` (`N`).
    #[must_use]
    pub fn find_next(
        &self,
        buffer: &Buffer,
        from: Position,
        reverse: bool,
        count: usize,
    ) -> Option<SearchMatch> {
        let _ = (self, buffer, from, reverse, count);
        todo!("Phase 1 (EX): implement SearchEngine::find_next")
    }

    /// Evaluates an incremental preview query without permanently committing it to history.
    ///
    /// Returns the first match from `from` in `direction`, or `None` if pattern is invalid/missing.
    #[must_use]
    pub fn incremental_preview(
        buffer: &Buffer,
        pattern: &str,
        direction: SearchDirection,
        from: Position,
    ) -> Option<SearchMatch> {
        let _ = (buffer, pattern, direction, from);
        todo!("Phase 1 (EX): implement SearchEngine::incremental_preview")
    }

    /// Extracts the word under `pos` as an exact whole-word regex pattern (`\b...\b`) for `*`/`#`.
    #[must_use]
    pub fn word_pattern_under_cursor(buffer: &Buffer, pos: Position) -> Option<String> {
        let _ = (buffer, pos);
        todo!("Phase 1 (EX): implement SearchEngine::word_pattern_under_cursor")
    }
}
