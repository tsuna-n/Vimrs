//! Regex incremental search engine (`/`, `?`, `n`, `N`, `*`, `#`).

use std::ops::Range as StdRange;

use regex::Regex;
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
    regex: Option<Regex>,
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
    /// Returns [`ExError::InvalidRegex`] if `pattern` is empty or not a valid regular expression.
    pub fn set_pattern(
        &mut self,
        pattern: &str,
        direction: SearchDirection,
    ) -> Result<(), ExError> {
        if pattern.is_empty() {
            return Err(ExError::InvalidRegex("empty search pattern".to_string()));
        }
        let compiled = Regex::new(pattern).map_err(|err| ExError::InvalidRegex(err.to_string()))?;
        self.pattern = Some(pattern.to_string());
        self.regex = Some(compiled);
        self.direction = direction;
        self.highlighted = true;
        Ok(())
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
        if !self.highlighted {
            return Vec::new();
        }
        let Some(regex) = self.regex.as_ref() else {
            return Vec::new();
        };

        let total_lines = buffer.len_lines();
        let start = visible_lines.start.min(total_lines);
        let end = visible_lines.end.min(total_lines);
        if start >= end {
            return Vec::new();
        }

        let mut matches = Vec::new();
        for line_idx in start..end {
            let Some(line_text) = buffer.line_text(line_idx) else {
                continue;
            };
            for m in regex.find_iter(&line_text) {
                matches.push(match_from_line(line_idx, &line_text, m.start(), m.end()));
            }
        }
        matches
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
        let regex = self.regex.as_ref()?;
        let effective_dir = match (self.direction, reverse) {
            (SearchDirection::Forward, false) | (SearchDirection::Backward, true) => {
                SearchDirection::Forward
            }
            (SearchDirection::Backward, false) | (SearchDirection::Forward, true) => {
                SearchDirection::Backward
            }
        };

        let steps = count.max(1);
        let mut cursor = from;
        let mut found = None;
        for _ in 0..steps {
            let next_match = find_one(buffer, regex, cursor, effective_dir)?;
            cursor = next_match.range.start;
            found = Some(next_match);
        }
        found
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
        if pattern.is_empty() {
            return None;
        }
        let regex = Regex::new(pattern).ok()?;
        find_one(buffer, &regex, from, direction)
    }

    /// Extracts the word under `pos` as an exact whole-word regex pattern (`\b...\b`) for `*`/`#`.
    #[must_use]
    pub fn word_pattern_under_cursor(buffer: &Buffer, pos: Position) -> Option<String> {
        let line_text = buffer.line_text(pos.line)?;
        if line_text.is_empty() {
            return None;
        }

        let cur_start = vimrs_core::grapheme::grapheme_to_byte_offset(&line_text, pos.col_grapheme);
        if cur_start >= line_text.len() {
            return None;
        }
        let cur_end = vimrs_core::grapheme::next_grapheme_boundary(&line_text, cur_start);
        if cur_end <= cur_start || !is_word_grapheme(&line_text[cur_start..cur_end]) {
            return None;
        }

        let mut start = cur_start;
        while start > 0 {
            let prev = vimrs_core::grapheme::prev_grapheme_boundary(&line_text, start);
            if prev == start {
                break;
            }
            if is_word_grapheme(&line_text[prev..start]) {
                start = prev;
            } else {
                break;
            }
        }

        let mut end = cur_end;
        while end < line_text.len() {
            let next = vimrs_core::grapheme::next_grapheme_boundary(&line_text, end);
            if next == end {
                break;
            }
            if is_word_grapheme(&line_text[end..next]) {
                end = next;
            } else {
                break;
            }
        }

        let word = &line_text[start..end];
        Some(format!(r"\b{}\b", regex::escape(word)))
    }
}

pub(crate) fn byte_span_to_grapheme_cols(
    line_text: &str,
    start_byte: usize,
    end_byte: usize,
) -> (usize, usize) {
    if line_text.is_ascii() && !line_text.contains('\r') {
        return (start_byte, end_byte);
    }
    let start_col = vimrs_core::grapheme::byte_offset_to_grapheme(line_text, start_byte);
    let mut end_col = vimrs_core::grapheme::byte_offset_to_grapheme(line_text, end_byte);
    if end_byte > start_byte
        && end_byte > vimrs_core::grapheme::grapheme_to_byte_offset(line_text, end_col)
    {
        end_col += 1;
    }
    (start_col, end_col)
}

fn match_from_line(
    line_idx: usize,
    line_text: &str,
    start_byte: usize,
    end_byte: usize,
) -> SearchMatch {
    let (start_col, end_col) = byte_span_to_grapheme_cols(line_text, start_byte, end_byte);
    SearchMatch {
        range: Range::new(
            Position::new(line_idx, start_col),
            Position::new(line_idx, end_col),
        ),
    }
}

fn is_word_grapheme(grapheme: &str) -> bool {
    grapheme.chars().any(|ch| ch.is_alphanumeric() || ch == '_')
}

fn find_one(
    buffer: &Buffer,
    regex: &Regex,
    from: Position,
    direction: SearchDirection,
) -> Option<SearchMatch> {
    let total_lines = buffer.len_lines();
    if total_lines == 0 {
        return None;
    }

    match direction {
        SearchDirection::Forward => find_one_forward(buffer, regex, from, total_lines),
        SearchDirection::Backward => find_one_backward(buffer, regex, from, total_lines),
    }
}

fn find_one_forward(
    buffer: &Buffer,
    regex: &Regex,
    from: Position,
    total_lines: usize,
) -> Option<SearchMatch> {
    if from.line >= total_lines {
        for line_idx in 0..total_lines {
            if let Some(line_text) = buffer.line_text(line_idx) {
                if let Some(m) = regex.find(&line_text) {
                    return Some(match_from_line(line_idx, &line_text, m.start(), m.end()));
                }
            }
        }
        return None;
    }

    let mut wrap_on_from_line = None;
    if let Some(line_text) = buffer.line_text(from.line) {
        for m in regex.find_iter(&line_text) {
            let sm = match_from_line(from.line, &line_text, m.start(), m.end());
            if sm.range.start.col_grapheme > from.col_grapheme {
                return Some(sm);
            }
            if wrap_on_from_line.is_none() {
                wrap_on_from_line = Some(sm);
            }
        }
    }

    for line_idx in (from.line + 1)..total_lines {
        if let Some(line_text) = buffer.line_text(line_idx) {
            if let Some(m) = regex.find(&line_text) {
                return Some(match_from_line(line_idx, &line_text, m.start(), m.end()));
            }
        }
    }

    for line_idx in 0..from.line {
        if let Some(line_text) = buffer.line_text(line_idx) {
            if let Some(m) = regex.find(&line_text) {
                return Some(match_from_line(line_idx, &line_text, m.start(), m.end()));
            }
        }
    }

    wrap_on_from_line
}

fn find_one_backward(
    buffer: &Buffer,
    regex: &Regex,
    from: Position,
    total_lines: usize,
) -> Option<SearchMatch> {
    if from.line >= total_lines {
        for line_idx in (0..total_lines).rev() {
            if let Some(line_text) = buffer.line_text(line_idx) {
                if let Some(m) = regex.find_iter(&line_text).last() {
                    return Some(match_from_line(line_idx, &line_text, m.start(), m.end()));
                }
            }
        }
        return None;
    }

    let mut last_before = None;
    let mut last_at_or_after = None;
    if let Some(line_text) = buffer.line_text(from.line) {
        for m in regex.find_iter(&line_text) {
            let sm = match_from_line(from.line, &line_text, m.start(), m.end());
            if sm.range.start.col_grapheme < from.col_grapheme {
                last_before = Some(sm);
            } else {
                last_at_or_after = Some(sm);
            }
        }
    }
    if last_before.is_some() {
        return last_before;
    }

    for line_idx in (0..from.line).rev() {
        if let Some(line_text) = buffer.line_text(line_idx) {
            if let Some(m) = regex.find_iter(&line_text).last() {
                return Some(match_from_line(line_idx, &line_text, m.start(), m.end()));
            }
        }
    }

    for line_idx in ((from.line + 1)..total_lines).rev() {
        if let Some(line_text) = buffer.line_text(line_idx) {
            if let Some(m) = regex.find_iter(&line_text).last() {
                return Some(match_from_line(line_idx, &line_text, m.start(), m.end()));
            }
        }
    }

    last_at_or_after
}

#[cfg(test)]
mod tests {
    use super::*;
    use vimrs_core::BufferId;

    #[test]
    fn set_pattern_validates_regex_and_toggles_highlight() {
        let mut engine = SearchEngine::new();
        assert_eq!(engine.pattern(), None);
        assert!(!engine.is_highlighted());

        assert!(matches!(
            engine.set_pattern("", SearchDirection::Forward),
            Err(ExError::InvalidRegex(_))
        ));
        assert!(matches!(
            engine.set_pattern("[unclosed", SearchDirection::Forward),
            Err(ExError::InvalidRegex(_))
        ));
        assert_eq!(engine.pattern(), None);

        engine
            .set_pattern("foo+", SearchDirection::Backward)
            .unwrap();
        assert_eq!(engine.pattern(), Some("foo+"));
        assert_eq!(engine.direction(), SearchDirection::Backward);
        assert!(engine.is_highlighted());

        engine.clear_highlight();
        assert!(!engine.is_highlighted());
        assert_eq!(engine.pattern(), Some("foo+"));
    }

    #[test]
    fn matches_in_lines_respects_visible_range_and_graphemes() {
        let buf = Buffer::from_text(BufferId(1), "foo line0\nก้ foo 👍🏽 foo\nfoo line2");
        let mut engine = SearchEngine::new();
        engine.set_pattern("foo", SearchDirection::Forward).unwrap();

        let visible = engine.matches_in_lines(&buf, 1..2);
        assert_eq!(
            visible,
            vec![
                SearchMatch {
                    range: Range::new(Position::new(1, 2), Position::new(1, 5)),
                },
                SearchMatch {
                    range: Range::new(Position::new(1, 8), Position::new(1, 11)),
                },
            ]
        );

        engine.clear_highlight();
        assert!(engine.matches_in_lines(&buf, 0..3).is_empty());
    }

    #[test]
    fn find_next_forward_backward_reverse_count_and_wrap() {
        let buf = Buffer::from_text(BufferId(1), "foo bar foo\nbaz\nfoo end");
        let mut engine = SearchEngine::new();
        engine.set_pattern("foo", SearchDirection::Forward).unwrap();

        // Advances past (0, 0) to (0, 8)
        let m1 = engine
            .find_next(&buf, Position::new(0, 0), false, 1)
            .unwrap();
        assert_eq!(
            m1.range,
            Range::new(Position::new(0, 8), Position::new(0, 11))
        );

        // Count 2 from (0, 0) lands on line 2
        let m2 = engine
            .find_next(&buf, Position::new(0, 0), false, 2)
            .unwrap();
        assert_eq!(
            m2.range,
            Range::new(Position::new(2, 0), Position::new(2, 3))
        );

        // Wraps around from (2, 0) back to (0, 0)
        let m3 = engine
            .find_next(&buf, Position::new(2, 0), false, 1)
            .unwrap();
        assert_eq!(
            m3.range,
            Range::new(Position::new(0, 0), Position::new(0, 3))
        );

        // Reverse (N) from (0, 0) wraps backward to (2, 0)
        let m4 = engine
            .find_next(&buf, Position::new(0, 0), true, 1)
            .unwrap();
        assert_eq!(
            m4.range,
            Range::new(Position::new(2, 0), Position::new(2, 3))
        );

        // Backward search with reverse=false and reverse=true
        engine
            .set_pattern("foo", SearchDirection::Backward)
            .unwrap();
        let b1 = engine
            .find_next(&buf, Position::new(2, 0), false, 1)
            .unwrap();
        assert_eq!(
            b1.range,
            Range::new(Position::new(0, 8), Position::new(0, 11))
        );

        let b2 = engine
            .find_next(&buf, Position::new(0, 8), true, 1)
            .unwrap();
        assert_eq!(
            b2.range,
            Range::new(Position::new(2, 0), Position::new(2, 3))
        );
    }

    #[test]
    fn incremental_preview_handles_valid_invalid_and_empty_patterns() {
        let buf = Buffer::from_text(BufferId(1), "alpha beta gamma");
        assert_eq!(
            SearchEngine::incremental_preview(&buf, "", SearchDirection::Forward, Position::zero()),
            None
        );
        assert_eq!(
            SearchEngine::incremental_preview(
                &buf,
                "[bad",
                SearchDirection::Forward,
                Position::zero()
            ),
            None
        );
        let m = SearchEngine::incremental_preview(
            &buf,
            "beta",
            SearchDirection::Forward,
            Position::zero(),
        )
        .unwrap();
        assert_eq!(
            m.range,
            Range::new(Position::new(0, 6), Position::new(0, 10))
        );
    }

    #[test]
    fn word_pattern_under_cursor_extracts_ascii_and_thai_words() {
        let buf = Buffer::from_text(BufferId(1), "let foo_bar = 42;\nสวัสดี ครับ");
        assert_eq!(
            SearchEngine::word_pattern_under_cursor(&buf, Position::new(0, 6)),
            Some(r"\bfoo_bar\b".to_string())
        );
        // Whitespace and punctuation return None.
        assert_eq!(
            SearchEngine::word_pattern_under_cursor(&buf, Position::new(0, 3)),
            None
        );
        assert_eq!(
            SearchEngine::word_pattern_under_cursor(&buf, Position::new(0, 12)),
            None
        );
        // Thai word with combining marks
        assert_eq!(
            SearchEngine::word_pattern_under_cursor(&buf, Position::new(1, 1)),
            Some(r"\bสวัสดี\b".to_string())
        );
        // Past EOL and out-of-bounds line return None.
        assert_eq!(
            SearchEngine::word_pattern_under_cursor(&buf, Position::new(0, 99)),
            None
        );
        assert_eq!(
            SearchEngine::word_pattern_under_cursor(&buf, Position::new(5, 0)),
            None
        );
        // Emoji is not a word character.
        let emoji_buf = Buffer::from_text(BufferId(2), "a 👨‍👩‍👧‍👦 b");
        assert_eq!(
            SearchEngine::word_pattern_under_cursor(&emoji_buf, Position::new(0, 2)),
            None
        );
    }

    #[test]
    fn find_next_works_after_clear_highlight_and_on_unicode_lines() {
        let buf = Buffer::from_text(BufferId(1), "ก้ foo 👍🏽 foo\nfoo_bar foo");
        let pat = SearchEngine::word_pattern_under_cursor(&buf, Position::new(0, 3)).unwrap();
        assert_eq!(pat, r"\bfoo\b");

        let mut engine = SearchEngine::new();
        engine.set_pattern(&pat, SearchDirection::Forward).unwrap();
        engine.clear_highlight();
        assert!(engine.matches_in_lines(&buf, 0..2).is_empty());

        // Whole-word pattern skips `foo_bar` on line 1 and hits standalone `foo` at col 8.
        let m1 = engine
            .find_next(&buf, Position::new(0, 2), false, 1)
            .unwrap();
        assert_eq!(
            m1.range,
            Range::new(Position::new(0, 8), Position::new(0, 11))
        );

        let m2 = engine.find_next(&buf, m1.range.start, false, 1).unwrap();
        assert_eq!(
            m2.range,
            Range::new(Position::new(1, 8), Position::new(1, 11))
        );

        // Cursor strictly inside match `(0, 9)` going backward lands on `(0, 8)`.
        let m3 = engine
            .find_next(&buf, Position::new(0, 9), true, 1)
            .unwrap();
        assert_eq!(
            m3.range,
            Range::new(Position::new(0, 8), Position::new(0, 11))
        );
    }
}
