//! Regex incremental search engine (`/`, `?`, `n`, `N`, `*`, `#`).

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::num::NonZeroUsize;
use std::ops::Range as StdRange;
use std::path::Path;

use lru::LruCache;
use regex::{Regex, RegexBuilder};
use vimrs_core::{Buffer, Position, Range};

use crate::ExError;

const MAX_REGEX_COMPILED_BYTES: usize = 4 * 1024 * 1024;
const MAX_REGEX_CACHE_CAP: usize = 64;
const STREAM_READ_BUF_BYTES: usize = 64 * 1024;
const MAX_STREAM_LINE_BYTES: usize = 1024 * 1024;
const DEFAULT_MAX_STREAM_MATCHES: usize = 2_000;

/// Compiles a regex with strict memory bounds (`4 MiB` NFA + `4 MiB` DFA) to prevent pathological
/// pattern memory spikes.
fn compile_bounded_regex(pattern: &str) -> Result<Regex, ExError> {
    RegexBuilder::new(pattern)
        .size_limit(MAX_REGEX_COMPILED_BYTES)
        .dfa_size_limit(MAX_REGEX_COMPILED_BYTES)
        .build()
        .map_err(|err| ExError::InvalidRegex(err.to_string()))
}

struct CompiledRegexCache(LruCache<String, Regex>);

impl Default for CompiledRegexCache {
    fn default() -> Self {
        let cap = NonZeroUsize::new(MAX_REGEX_CACHE_CAP).unwrap_or(NonZeroUsize::MIN);
        Self(LruCache::new(cap))
    }
}

impl Clone for CompiledRegexCache {
    fn clone(&self) -> Self {
        let mut copy = Self::default();
        for (k, v) in self.0.iter() {
            copy.0.put(k.clone(), v.clone());
        }
        copy
    }
}

impl std::fmt::Debug for CompiledRegexCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompiledRegexCache")
            .field("len", &self.0.len())
            .finish()
    }
}

/// Options controlling streaming file regex search via [`stream_search_file`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamSearchOptions {
    /// 0-based inclusive starting line.
    pub start_line: usize,
    /// Optional 0-based exclusive ending line (`None` searches to EOF).
    pub end_line: Option<usize>,
    /// Case-insensitive regex flag.
    pub case_insensitive: bool,
    /// Maximum matches to collect before stopping cleanly (`DEFAULT_MAX_STREAM_MATCHES` if `0`).
    pub max_matches: usize,
}

impl Default for StreamSearchOptions {
    fn default() -> Self {
        Self {
            start_line: 0,
            end_line: None,
            case_insensitive: false,
            max_matches: DEFAULT_MAX_STREAM_MATCHES,
        }
    }
}

/// Single line match discovered by [`stream_search_file`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamSearchMatch {
    /// 0-based line index.
    pub line: usize,
    /// UTF-8 byte range within the line (trimmed of trailing newline).
    pub byte_range: (usize, usize),
    /// Bounded preview of the matched line (without loading the full file into memory).
    pub line_preview: String,
}

/// Bounded streaming search result returned by [`stream_search_file`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamSearchResult {
    /// Collected matches up to `max_matches`.
    pub matches: Vec<StreamSearchMatch>,
    /// Total lines scanned within the file.
    pub lines_scanned: usize,
    /// `true` if stopped early upon reaching `max_matches`.
    pub truncated: bool,
}

/// Streams `path` line-by-line via `BufReader` over `opts.start_line..opts.end_line` with a
/// single reusable line buffer, never allocating the entire file into a `String`.
///
/// # Errors
///
/// Returns [`ExError::InvalidRegex`], [`ExError::BinaryFile`], or [`ExError::Io`].
pub fn stream_search_file(
    path: &Path,
    pattern: &str,
    opts: &StreamSearchOptions,
) -> Result<StreamSearchResult, ExError> {
    if pattern.is_empty() {
        return Err(ExError::InvalidRegex("empty search pattern".to_string()));
    }
    let regex = RegexBuilder::new(pattern)
        .case_insensitive(opts.case_insensitive)
        .size_limit(MAX_REGEX_COMPILED_BYTES)
        .dfa_size_limit(MAX_REGEX_COMPILED_BYTES)
        .build()
        .map_err(|err| ExError::InvalidRegex(err.to_string()))?;

    let end_limit = opts.end_line.unwrap_or(usize::MAX);
    let max_matches = if opts.max_matches == 0 {
        DEFAULT_MAX_STREAM_MATCHES
    } else {
        opts.max_matches
    };
    if opts.start_line >= end_limit {
        return Ok(StreamSearchResult {
            matches: Vec::new(),
            lines_scanned: 0,
            truncated: false,
        });
    }

    let file = File::open(path)?;
    let mut reader = BufReader::with_capacity(STREAM_READ_BUF_BYTES, file);
    let mut line_buf = Vec::with_capacity(512);
    let mut line_idx = 0usize;
    let mut checked_binary = false;
    let mut matches = Vec::new();
    let mut truncated = false;

    loop {
        if line_idx >= end_limit {
            break;
        }
        line_buf.clear();
        let n = reader.read_until(b'\n', &mut line_buf)?;
        if n == 0 {
            break;
        }
        if !checked_binary {
            checked_binary = true;
            let probe = &line_buf[..line_buf.len().min(8 * 1024)];
            if probe.contains(&0) {
                return Err(ExError::BinaryFile {
                    path: path.display().to_string(),
                });
            }
        }
        if line_idx < opts.start_line {
            line_idx = line_idx.saturating_add(1);
            continue;
        }

        let mut slice = line_buf.as_slice();
        if let Some(stripped) = slice.strip_suffix(b"\n") {
            slice = stripped.strip_suffix(b"\r").unwrap_or(stripped);
        }
        let capped = &slice[..slice.len().min(MAX_STREAM_LINE_BYTES)];
        let line_str = String::from_utf8_lossy(capped);
        if let Some(m) = regex.find(&line_str) {
            if matches.len() >= max_matches {
                truncated = true;
                break;
            }
            let preview_cap = 256.min(line_str.len());
            let mut end_preview = preview_cap;
            while end_preview > 0 && !line_str.is_char_boundary(end_preview) {
                end_preview -= 1;
            }
            matches.push(StreamSearchMatch {
                line: line_idx,
                byte_range: (m.start(), m.end()),
                line_preview: line_str[..end_preview].to_string(),
            });
        }
        line_idx = line_idx.saturating_add(1);
    }

    Ok(StreamSearchResult {
        matches,
        lines_scanned: line_idx.saturating_sub(opts.start_line),
        truncated,
    })
}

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

/// Incremental regex search state and matcher with an LRU cache of compiled regexes.
#[derive(Clone, Debug, Default)]
pub struct SearchEngine {
    pattern: Option<String>,
    regex: Option<Regex>,
    direction: SearchDirection,
    highlighted: bool,
    cache: CompiledRegexCache,
}

impl SearchEngine {
    /// Creates an empty [`SearchEngine`] with no active pattern.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Compiles (or hits the bounded LRU regex cache) and activates `pattern` in `direction`,
    /// enabling match highlighting.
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
        let compiled = if let Some(cached) = self.cache.0.get(pattern) {
            cached.clone()
        } else {
            let built = compile_bounded_regex(pattern)?;
            self.cache.0.put(pattern.to_string(), built.clone());
            built
        };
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
        self.matches_in_lines_bounded(buffer, visible_lines, usize::MAX, usize::MAX)
    }

    /// Finds matches inside `visible_lines` capped per-line (`max_line_bytes`) and in total count
    /// (`max_matches`) so giant single-line files never stall UI frame painting.
    #[must_use]
    pub fn matches_in_lines_bounded(
        &self,
        buffer: &Buffer,
        visible_lines: StdRange<usize>,
        max_line_bytes: usize,
        max_matches: usize,
    ) -> Vec<SearchMatch> {
        if !self.highlighted || max_matches == 0 {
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
            let line_opt = if max_line_bytes == usize::MAX {
                buffer.borrow_line_without_newline(line_idx)
            } else {
                buffer
                    .line_byte_window(line_idx, 0, max_line_bytes)
                    .map(std::borrow::Cow::Owned)
            };
            let Some(line_text) = line_opt else {
                continue;
            };
            for m in regex.find_iter(&line_text) {
                matches.push(match_from_line(line_idx, &line_text, m.start(), m.end()));
                if matches.len() >= max_matches {
                    return matches;
                }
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
        let regex = compile_bounded_regex(pattern).ok()?;
        find_one(buffer, &regex, from, direction)
    }

    /// Extracts the word under `pos` as an exact whole-word regex pattern (`\b...\b`) for `*`/`#`.
    #[must_use]
    pub fn word_pattern_under_cursor(buffer: &Buffer, pos: Position) -> Option<String> {
        let line_text = buffer.borrow_line_without_newline(pos.line)?;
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
            if let Some(line_text) = buffer.borrow_line_without_newline(line_idx) {
                if let Some(m) = regex.find(&line_text) {
                    return Some(match_from_line(line_idx, &line_text, m.start(), m.end()));
                }
            }
        }
        return None;
    }

    let mut wrap_on_from_line = None;
    if let Some(line_text) = buffer.borrow_line_without_newline(from.line) {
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
        if let Some(line_text) = buffer.borrow_line_without_newline(line_idx) {
            if let Some(m) = regex.find(&line_text) {
                return Some(match_from_line(line_idx, &line_text, m.start(), m.end()));
            }
        }
    }

    for line_idx in 0..from.line {
        if let Some(line_text) = buffer.borrow_line_without_newline(line_idx) {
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
            if let Some(line_text) = buffer.borrow_line_without_newline(line_idx) {
                if let Some(m) = regex.find_iter(&line_text).last() {
                    return Some(match_from_line(line_idx, &line_text, m.start(), m.end()));
                }
            }
        }
        return None;
    }

    let mut last_before = None;
    let mut last_at_or_after = None;
    if let Some(line_text) = buffer.borrow_line_without_newline(from.line) {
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
        if let Some(line_text) = buffer.borrow_line_without_newline(line_idx) {
            if let Some(m) = regex.find_iter(&line_text).last() {
                return Some(match_from_line(line_idx, &line_text, m.start(), m.end()));
            }
        }
    }

    for line_idx in ((from.line + 1)..total_lines).rev() {
        if let Some(line_text) = buffer.borrow_line_without_newline(line_idx) {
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

    #[test]
    fn stream_search_file_inspects_line_range_without_full_read() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("big.log");
        let mut raw = String::new();
        for i in 0..50 {
            if i == 15 || i == 25 || i == 45 {
                raw.push_str(&format!("line {i}: ERROR critical fault\n"));
            } else {
                raw.push_str(&format!("line {i}: ok\n"));
            }
        }
        std::fs::write(&path, raw).unwrap();

        let opts = StreamSearchOptions {
            start_line: 10,
            end_line: Some(30),
            case_insensitive: false,
            max_matches: 10,
        };
        let res = stream_search_file(&path, "ERROR", &opts).unwrap();
        assert_eq!(res.lines_scanned, 20);
        assert_eq!(res.matches.len(), 2);
        assert_eq!(res.matches[0].line, 15);
        assert_eq!(res.matches[1].line, 25);
        assert!(!res.truncated);
    }
}
