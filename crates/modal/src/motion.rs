//! Cursor motion resolution and grapheme-aware word/bracket/paragraph helpers.

use vimrs_core::grapheme::next_grapheme_boundary;
use vimrs_core::{Buffer, Cursor, Position, Range};

use crate::action::{Motion, MotionResult, Operator, ViewportContext};

/// Sentinel `desired_col` value meaning "stick to end of line" (set by `$`).
pub(crate) const STICKY_EOL: usize = usize::MAX;

/// Stored parameters for repeating inline character search with `;` and `,`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LastFind {
    pub(crate) ch: char,
    pub(crate) forward: bool,
    pub(crate) till: bool,
}

/// Grapheme character class for Vim word motions and word text objects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CharClass {
    Whitespace,
    Word,
    Punctuation,
}

/// Internal motion result carrying whether the motion found a valid target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ResolvedMotion {
    pub(crate) result: MotionResult,
    pub(crate) matched: bool,
    pub(crate) sets_sticky_eol: bool,
}

/// Splits a single line string into Unicode extended grapheme cluster slices using `vimrs-core`.
pub(crate) fn line_graphemes(line: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut offset = 0;
    while offset < line.len() {
        let next = next_grapheme_boundary(line, offset);
        if next <= offset || next > line.len() {
            break;
        }
        out.push(&line[offset..next]);
        offset = next;
    }
    out
}

/// Classifies a single grapheme cluster as whitespace, word, or punctuation.
pub(crate) fn classify_grapheme(grapheme: &str, big_word: bool) -> CharClass {
    if grapheme.chars().all(char::is_whitespace) {
        CharClass::Whitespace
    } else if big_word || grapheme.chars().any(|c| c.is_alphanumeric() || c == '_') {
        CharClass::Word
    } else {
        CharClass::Punctuation
    }
}

/// Returns the 0-based grapheme column of the first non-whitespace grapheme on `line`, or `0`.
pub(crate) fn first_non_blank_col(buffer: &Buffer, line: usize) -> usize {
    let Some(text) = buffer.line_text(line) else {
        return 0;
    };
    let graphemes = line_graphemes(&text);
    for (idx, g) in graphemes.iter().enumerate() {
        if !g.chars().all(char::is_whitespace) {
            return idx;
        }
    }
    0
}

/// Returns the first non-blank column of an already-fetched line string.
pub(crate) fn first_non_blank_in_str(line: &str) -> usize {
    let graphemes = line_graphemes(line);
    for (idx, g) in graphemes.iter().enumerate() {
        if !g.chars().all(char::is_whitespace) {
            return idx;
        }
    }
    0
}

/// Returns `true` if `line` is empty or contains only whitespace.
pub(crate) fn is_blank_line(buffer: &Buffer, line: usize) -> bool {
    buffer.line_text(line).is_none_or(|s| s.trim().is_empty())
}

/// Resolves `motion` repeated `count` times from `cursor`.
pub(crate) fn resolve_motion_internal(
    buffer: &Buffer,
    cursor: Cursor,
    motion: Motion,
    count: usize,
    viewport: ViewportContext,
    last_find: Option<LastFind>,
) -> ResolvedMotion {
    let count = count.max(1);
    let len_lines = buffer.len_lines().max(1);
    let last_line = len_lines - 1;
    let pos = buffer.clamp_position(cursor.pos, false);
    let line_len = buffer.line_grapheme_len(pos.line);
    let tabstop = viewport.tabstop.max(1);

    match motion {
        Motion::Left => {
            let new_col = pos.col_grapheme.saturating_sub(count);
            ResolvedMotion {
                result: MotionResult {
                    target: Position::new(pos.line, new_col),
                    inclusive: false,
                    linewise: false,
                },
                matched: pos.col_grapheme > 0,
                sets_sticky_eol: false,
            }
        }
        Motion::Right => {
            let max_col = line_len.saturating_sub(1);
            let new_col = pos.col_grapheme.saturating_add(count).min(max_col);
            ResolvedMotion {
                result: MotionResult {
                    target: Position::new(pos.line, new_col),
                    inclusive: false,
                    linewise: false,
                },
                matched: line_len > 0 && pos.col_grapheme < line_len,
                sets_sticky_eol: false,
            }
        }
        Motion::Down => {
            let target_line = pos.line.saturating_add(count).min(last_line);
            let target = vertical_target(buffer, target_line, cursor.desired_col, tabstop);
            ResolvedMotion {
                result: MotionResult {
                    target,
                    inclusive: true,
                    linewise: true,
                },
                matched: pos.line < last_line,
                sets_sticky_eol: false,
            }
        }
        Motion::Up => {
            let target_line = pos.line.saturating_sub(count);
            let target = vertical_target(buffer, target_line, cursor.desired_col, tabstop);
            ResolvedMotion {
                result: MotionResult {
                    target,
                    inclusive: true,
                    linewise: true,
                },
                matched: pos.line > 0,
                sets_sticky_eol: false,
            }
        }
        Motion::LineStart => ResolvedMotion {
            result: MotionResult {
                target: Position::new(pos.line, 0),
                inclusive: false,
                linewise: false,
            },
            matched: pos.col_grapheme > 0,
            sets_sticky_eol: false,
        },
        Motion::FirstNonBlank => {
            let col = first_non_blank_col(buffer, pos.line);
            let target = Position::new(pos.line, col);
            ResolvedMotion {
                result: MotionResult {
                    target,
                    inclusive: false,
                    linewise: false,
                },
                matched: target != pos,
                sets_sticky_eol: false,
            }
        }
        Motion::LineEnd => {
            let target_line = pos
                .line
                .saturating_add(count.saturating_sub(1))
                .min(last_line);
            let target_len = buffer.line_grapheme_len(target_line);
            let target_col = target_len.saturating_sub(1);
            ResolvedMotion {
                result: MotionResult {
                    target: Position::new(target_line, target_col),
                    inclusive: true,
                    linewise: false,
                },
                matched: target_len > 0 || target_line != pos.line,
                sets_sticky_eol: true,
            }
        }
        Motion::DocStart => {
            let target_line = if count > 1 {
                count.saturating_sub(1).min(last_line)
            } else {
                0
            };
            let target = Position::new(target_line, first_non_blank_col(buffer, target_line));
            ResolvedMotion {
                result: MotionResult {
                    target,
                    inclusive: true,
                    linewise: true,
                },
                matched: true,
                sets_sticky_eol: false,
            }
        }
        Motion::DocEnd => {
            let target = Position::new(last_line, first_non_blank_col(buffer, last_line));
            ResolvedMotion {
                result: MotionResult {
                    target,
                    inclusive: true,
                    linewise: true,
                },
                matched: true,
                sets_sticky_eol: false,
            }
        }
        Motion::GotoLine(line_1based) => {
            let target_line = line_1based.saturating_sub(1).min(last_line);
            let target = Position::new(target_line, first_non_blank_col(buffer, target_line));
            ResolvedMotion {
                result: MotionResult {
                    target,
                    inclusive: true,
                    linewise: true,
                },
                matched: true,
                sets_sticky_eol: false,
            }
        }
        Motion::WordForward => {
            let target = word_forward(buffer, pos, count, false);
            ResolvedMotion {
                result: MotionResult {
                    target,
                    inclusive: false,
                    linewise: false,
                },
                matched: line_len > 0 || pos.line < last_line,
                sets_sticky_eol: false,
            }
        }
        Motion::BigWordForward => {
            let target = word_forward(buffer, pos, count, true);
            ResolvedMotion {
                result: MotionResult {
                    target,
                    inclusive: false,
                    linewise: false,
                },
                matched: line_len > 0 || pos.line < last_line,
                sets_sticky_eol: false,
            }
        }
        Motion::WordBackward => {
            let target = word_backward(buffer, pos, count, false);
            ResolvedMotion {
                result: MotionResult {
                    target,
                    inclusive: false,
                    linewise: false,
                },
                matched: target < pos,
                sets_sticky_eol: false,
            }
        }
        Motion::BigWordBackward => {
            let target = word_backward(buffer, pos, count, true);
            ResolvedMotion {
                result: MotionResult {
                    target,
                    inclusive: false,
                    linewise: false,
                },
                matched: target < pos,
                sets_sticky_eol: false,
            }
        }
        Motion::WordEnd => {
            let target = word_end(buffer, pos, count, false);
            ResolvedMotion {
                result: MotionResult {
                    target,
                    inclusive: true,
                    linewise: false,
                },
                matched: line_len > 0 || pos.line < last_line,
                sets_sticky_eol: false,
            }
        }
        Motion::BigWordEnd => {
            let target = word_end(buffer, pos, count, true);
            ResolvedMotion {
                result: MotionResult {
                    target,
                    inclusive: true,
                    linewise: false,
                },
                matched: line_len > 0 || pos.line < last_line,
                sets_sticky_eol: false,
            }
        }
        Motion::FindChar { ch, forward, till } => {
            resolve_find_char(buffer, pos, ch, forward, till, count, false)
        }
        Motion::RepeatFind { reverse } => {
            if let Some(last) = last_find {
                let forward = if reverse { !last.forward } else { last.forward };
                resolve_find_char(buffer, pos, last.ch, forward, last.till, count, true)
            } else {
                ResolvedMotion {
                    result: MotionResult {
                        target: pos,
                        inclusive: false,
                        linewise: false,
                    },
                    matched: false,
                    sets_sticky_eol: false,
                }
            }
        }
        Motion::MatchingBracket => match find_matching_bracket(buffer, pos) {
            Some(target) => ResolvedMotion {
                result: MotionResult {
                    target,
                    inclusive: true,
                    linewise: false,
                },
                matched: true,
                sets_sticky_eol: false,
            },
            None => ResolvedMotion {
                result: MotionResult {
                    target: pos,
                    inclusive: true,
                    linewise: false,
                },
                matched: false,
                sets_sticky_eol: false,
            },
        },
        Motion::ParagraphPrev => {
            let target = paragraph_prev(buffer, pos, count);
            ResolvedMotion {
                result: MotionResult {
                    target,
                    inclusive: false,
                    linewise: false,
                },
                matched: target < pos,
                sets_sticky_eol: false,
            }
        }
        Motion::ParagraphNext => {
            let (target, reached_nonblank_eof) = paragraph_next(buffer, pos, count);
            ResolvedMotion {
                result: MotionResult {
                    target,
                    inclusive: reached_nonblank_eof,
                    linewise: false,
                },
                matched: target > pos || (reached_nonblank_eof && line_len > 0),
                sets_sticky_eol: false,
            }
        }
        Motion::ScreenTop => {
            let top = viewport.top_line.min(last_line);
            let visible_bottom = top
                .saturating_add(viewport.height.saturating_sub(1))
                .min(last_line);
            let target_line = top
                .saturating_add(count.saturating_sub(1))
                .min(visible_bottom);
            ResolvedMotion {
                result: MotionResult {
                    target: Position::new(target_line, first_non_blank_col(buffer, target_line)),
                    inclusive: true,
                    linewise: true,
                },
                matched: true,
                sets_sticky_eol: false,
            }
        }
        Motion::ScreenMiddle => {
            let top = viewport.top_line.min(last_line);
            let visible_bottom = top
                .saturating_add(viewport.height.saturating_sub(1))
                .min(last_line);
            let target_line = top + (visible_bottom.saturating_sub(top)) / 2;
            ResolvedMotion {
                result: MotionResult {
                    target: Position::new(target_line, first_non_blank_col(buffer, target_line)),
                    inclusive: true,
                    linewise: true,
                },
                matched: true,
                sets_sticky_eol: false,
            }
        }
        Motion::ScreenBottom => {
            let top = viewport.top_line.min(last_line);
            let visible_bottom = top
                .saturating_add(viewport.height.saturating_sub(1))
                .min(last_line);
            let target_line = visible_bottom
                .saturating_sub(count.saturating_sub(1))
                .max(top)
                .min(last_line);
            ResolvedMotion {
                result: MotionResult {
                    target: Position::new(target_line, first_non_blank_col(buffer, target_line)),
                    inclusive: true,
                    linewise: true,
                },
                matched: true,
                sets_sticky_eol: false,
            }
        }
    }
}

/// Target region derived from applying an [`Operator`] to a [`Motion`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OperatorSpan {
    /// Characterwise half-open grapheme range `[start, end)`.
    Charwise(Range),
    /// Inclusive line range `[start_line ..= end_line]`.
    Linewise { start_line: usize, end_line: usize },
}

/// Resolves a motion into an [`OperatorSpan`] honoring Neovim operator-pending special cases
/// (`cw`/`cW`, `dw`/`dW` at EOL, `dl` at last char, `d}` / `d{`, linewise motions, failed searches).
pub(crate) fn resolve_operator_motion(
    buffer: &Buffer,
    cursor: Cursor,
    operator: Operator,
    motion: Motion,
    count: usize,
    viewport: ViewportContext,
    last_find: Option<LastFind>,
) -> Option<OperatorSpan> {
    let count = count.max(1);
    let pos = buffer.clamp_position(cursor.pos, false);
    let line_len = buffer.line_grapheme_len(pos.line);

    // Special case 1: `l` (`Motion::Right`) under an operator includes the last char of the line.
    if motion == Motion::Right {
        if line_len == 0 || pos.col_grapheme >= line_len {
            return None;
        }
        let end_col = pos.col_grapheme.saturating_add(count).min(line_len);
        return Some(OperatorSpan::Charwise(Range::new(
            pos,
            Position::new(pos.line, end_col),
        )));
    }

    // Special case 2: `w` / `W` under an operator (`cw`/`cW` acts like `ce`/`cE` on non-whitespace,
    // and `dw`/`dW` stops at EOL instead of swallowing the newline onto the next line).
    if matches!(motion, Motion::WordForward | Motion::BigWordForward) {
        let big_word = motion == Motion::BigWordForward;
        return resolve_word_forward_operator(buffer, pos, operator, count, big_word);
    }

    let resolved = resolve_motion_internal(buffer, cursor, motion, count, viewport, last_find);
    if !resolved.matched {
        return None;
    }

    let target = resolved.result.target;
    if resolved.result.linewise {
        let start_line = pos.line.min(target.line);
        let end_line = pos.line.max(target.line);
        return Some(OperatorSpan::Linewise {
            start_line,
            end_line,
        });
    }

    // Exclusive linewise rule for paragraph motions landing on col 0 of another line.
    let (start, end) = if pos <= target {
        (pos, target)
    } else {
        (target, pos)
    };

    if !resolved.result.inclusive && end.line > start.line && end.col_grapheme == 0 {
        if start.col_grapheme == 0 {
            return Some(OperatorSpan::Linewise {
                start_line: start.line,
                end_line: end.line - 1,
            });
        }
        let prev_line = end.line - 1;
        let prev_len = buffer.line_grapheme_len(prev_line);
        return Some(OperatorSpan::Charwise(Range::new(
            start,
            Position::new(prev_line, prev_len),
        )));
    }

    let end_exclusive = if resolved.result.inclusive {
        let end_line_len = buffer.line_grapheme_len(end.line);
        Position::new(end.line, (end.col_grapheme + 1).min(end_line_len))
    } else {
        end
    };

    if start == end_exclusive {
        None
    } else {
        Some(OperatorSpan::Charwise(Range::new(start, end_exclusive)))
    }
}

fn vertical_target(
    buffer: &Buffer,
    target_line: usize,
    desired_col: usize,
    tabstop: usize,
) -> Position {
    if desired_col == STICKY_EOL {
        let target_len = buffer.line_grapheme_len(target_line);
        Position::new(target_line, target_len.saturating_sub(1))
    } else {
        buffer.pos_from_visual_col(target_line, desired_col, tabstop, false)
    }
}

fn word_forward(buffer: &Buffer, start: Position, count: usize, big_word: bool) -> Position {
    let last_line = buffer.len_lines().saturating_sub(1);
    let mut line = start.line.min(last_line);
    let mut col = start.col_grapheme;

    for _ in 0..count {
        let text = buffer.line_text(line).unwrap_or_default();
        let graphemes = line_graphemes(&text);
        let len = graphemes.len();

        if len == 0 {
            if line < last_line {
                line += 1;
                // Skip leading whitespace on the new line (stop if new line is also empty).
                if let Some(next_pos) = skip_whitespace_forward(buffer, line, 0, true) {
                    line = next_pos.line;
                    col = next_pos.col_grapheme;
                } else {
                    line = last_line;
                    col = buffer.line_grapheme_len(last_line).saturating_sub(1);
                    break;
                }
            }
            continue;
        }

        let cur_col = col.min(len - 1);
        let start_class = classify_grapheme(graphemes[cur_col], big_word);
        let mut idx = cur_col;

        if start_class != CharClass::Whitespace {
            while idx < len && classify_grapheme(graphemes[idx], big_word) == start_class {
                idx += 1;
            }
        }
        while idx < len && classify_grapheme(graphemes[idx], big_word) == CharClass::Whitespace {
            idx += 1;
        }

        if idx < len {
            col = idx;
        } else if line < last_line {
            line += 1;
            if let Some(next_pos) = skip_whitespace_forward(buffer, line, 0, true) {
                line = next_pos.line;
                col = next_pos.col_grapheme;
            } else {
                line = last_line;
                col = buffer.line_grapheme_len(last_line).saturating_sub(1);
                break;
            }
        } else {
            col = len.saturating_sub(1);
            break;
        }
    }

    Position::new(line, col)
}

fn skip_whitespace_forward(
    buffer: &Buffer,
    start_line: usize,
    start_col: usize,
    stop_on_empty_line: bool,
) -> Option<Position> {
    let len_lines = buffer.len_lines();
    let mut line = start_line;
    let mut col = start_col;

    while line < len_lines {
        let text = buffer.line_text(line).unwrap_or_default();
        let graphemes = line_graphemes(&text);
        if graphemes.is_empty() {
            if stop_on_empty_line {
                return Some(Position::new(line, 0));
            }
            line += 1;
            col = 0;
            continue;
        }
        while col < graphemes.len() && graphemes[col].chars().all(char::is_whitespace) {
            col += 1;
        }
        if col < graphemes.len() {
            return Some(Position::new(line, col));
        }
        line += 1;
        col = 0;
    }
    None
}

fn resolve_word_forward_operator(
    buffer: &Buffer,
    start: Position,
    operator: Operator,
    count: usize,
    big_word: bool,
) -> Option<OperatorSpan> {
    let last_line = buffer.len_lines().saturating_sub(1);
    let text = buffer.line_text(start.line).unwrap_or_default();
    let graphemes = line_graphemes(&text);
    let len = graphemes.len();

    if len == 0 {
        return None;
    }

    let cur_col = start.col_grapheme.min(len - 1);
    let start_class = classify_grapheme(graphemes[cur_col], big_word);

    // Neovim `cw` / `cW` special case: when starting on non-whitespace, change through end of word
    // (preserving trailing whitespace), equivalent to `ce` without skipping a 1-char word.
    if operator == Operator::Change && start_class != CharClass::Whitespace {
        let mut end_col = cur_col;
        while end_col + 1 < len
            && classify_grapheme(graphemes[end_col + 1], big_word) == start_class
        {
            end_col += 1;
        }
        let end_pos = if count > 1 {
            word_end(
                buffer,
                Position::new(start.line, end_col),
                count - 1,
                big_word,
            )
        } else {
            Position::new(start.line, end_col)
        };
        let end_line_len = buffer.line_grapheme_len(end_pos.line);
        return Some(OperatorSpan::Charwise(Range::new(
            start,
            Position::new(end_pos.line, (end_pos.col_grapheme + 1).min(end_line_len)),
        )));
    }

    // Standard `w` / `W` operator (e.g. `dw`, `yw`, `gUw`, `cw` on whitespace):
    // Steps `count` words, stopping at EOL of the final line instead of swallowing the newline
    // when the final step crosses onto column 0 (or leading whitespace) of the next line.
    let mut line = start.line;
    let mut col = cur_col;

    for step in 0..count {
        let is_last_step = step + 1 == count;
        let cur_text = buffer.line_text(line).unwrap_or_default();
        let cur_graphemes = line_graphemes(&cur_text);
        let cur_len = cur_graphemes.len();

        if cur_len == 0 {
            if is_last_step || line >= last_line {
                break;
            }
            line += 1;
            col = 0;
            continue;
        }

        let c = col.min(cur_len - 1);
        let cls = classify_grapheme(cur_graphemes[c], big_word);
        let mut idx = c;
        if cls != CharClass::Whitespace {
            while idx < cur_len && classify_grapheme(cur_graphemes[idx], big_word) == cls {
                idx += 1;
            }
        }
        while idx < cur_len
            && classify_grapheme(cur_graphemes[idx], big_word) == CharClass::Whitespace
        {
            idx += 1;
        }

        if idx < cur_len {
            col = idx;
        } else if is_last_step || line >= last_line {
            // Stop at EOL of `line` (exclusive of `\n`).
            col = cur_len;
            break;
        } else {
            line += 1;
            if let Some(next_pos) = skip_whitespace_forward(buffer, line, 0, true) {
                line = next_pos.line;
                col = next_pos.col_grapheme;
            } else {
                line = last_line;
                col = buffer.line_grapheme_len(last_line);
                break;
            }
        }
    }

    let end = Position::new(line, col);
    if end <= start {
        None
    } else {
        Some(OperatorSpan::Charwise(Range::new(start, end)))
    }
}

fn word_backward(buffer: &Buffer, start: Position, count: usize, big_word: bool) -> Position {
    let mut line = start.line.min(buffer.len_lines().saturating_sub(1));
    let mut col = start.col_grapheme;

    for _ in 0..count {
        if line == 0 && col == 0 {
            break;
        }

        // Step one grapheme backward.
        if col > 0 {
            col -= 1;
        } else {
            line -= 1;
            let prev_len = buffer.line_grapheme_len(line);
            if prev_len == 0 {
                col = 0;
                continue;
            }
            col = prev_len - 1;
        }

        // Skip whitespace backward across lines, stopping on empty lines.
        loop {
            let text = buffer.line_text(line).unwrap_or_default();
            let graphemes = line_graphemes(&text);
            if graphemes.is_empty() {
                col = 0;
                break;
            }
            let c = col.min(graphemes.len() - 1);
            if classify_grapheme(graphemes[c], big_word) != CharClass::Whitespace {
                let target_class = classify_grapheme(graphemes[c], big_word);
                let mut idx = c;
                while idx > 0 && classify_grapheme(graphemes[idx - 1], big_word) == target_class {
                    idx -= 1;
                }
                col = idx;
                break;
            }
            if c > 0 {
                col = c - 1;
            } else if line > 0 {
                line -= 1;
                let prev_len = buffer.line_grapheme_len(line);
                if prev_len == 0 {
                    col = 0;
                    break;
                }
                col = prev_len - 1;
            } else {
                col = 0;
                break;
            }
        }
    }

    Position::new(line, col)
}

fn word_end(buffer: &Buffer, start: Position, count: usize, big_word: bool) -> Position {
    let last_line = buffer.len_lines().saturating_sub(1);
    let mut line = start.line.min(last_line);
    let mut col = start.col_grapheme;

    for _ in 0..count {
        // Step one position forward before searching for end of word.
        let cur_len = buffer.line_grapheme_len(line);
        if cur_len > 0 && col + 1 < cur_len {
            col += 1;
        } else if line < last_line {
            line += 1;
            col = 0;
        } else {
            col = cur_len.saturating_sub(1);
            break;
        }

        // Skip whitespace forward (crossing blank lines) to find the next non-whitespace grapheme.
        let Some(next_pos) = skip_whitespace_forward(buffer, line, col, false) else {
            line = last_line;
            col = buffer.line_grapheme_len(last_line).saturating_sub(1);
            break;
        };
        line = next_pos.line;
        col = next_pos.col_grapheme;

        let text = buffer.line_text(line).unwrap_or_default();
        let graphemes = line_graphemes(&text);
        if graphemes.is_empty() {
            col = 0;
            continue;
        }
        col = col.min(graphemes.len() - 1);
        let target_class = classify_grapheme(graphemes[col], big_word);
        while col + 1 < graphemes.len()
            && classify_grapheme(graphemes[col + 1], big_word) == target_class
        {
            col += 1;
        }
    }

    Position::new(line, col)
}

fn grapheme_matches_char(grapheme: &str, ch: char) -> bool {
    grapheme.starts_with(ch)
}

fn resolve_find_char(
    buffer: &Buffer,
    pos: Position,
    ch: char,
    forward: bool,
    till: bool,
    count: usize,
    is_repeat: bool,
) -> ResolvedMotion {
    let text = buffer.line_text(pos.line).unwrap_or_default();
    let graphemes = line_graphemes(&text);
    let len = graphemes.len();

    let found_idx = if forward {
        let mut start_idx = pos.col_grapheme.saturating_add(1);
        // When repeating `t` with `;`, advance past an immediately-adjacent match so `;` moves.
        if is_repeat && till && start_idx < len && grapheme_matches_char(graphemes[start_idx], ch) {
            start_idx += 1;
        }
        let mut remaining = count;
        let mut found = None;
        for (idx, g) in graphemes.iter().enumerate().skip(start_idx) {
            if grapheme_matches_char(g, ch) {
                remaining -= 1;
                if remaining == 0 {
                    found = Some(idx);
                    break;
                }
            }
        }
        found
    } else if pos.col_grapheme == 0 || len == 0 {
        None
    } else {
        let mut start_idx = (pos.col_grapheme - 1).min(len - 1);
        if is_repeat && till && grapheme_matches_char(graphemes[start_idx], ch) {
            if start_idx == 0 {
                return ResolvedMotion {
                    result: MotionResult {
                        target: pos,
                        inclusive: false,
                        linewise: false,
                    },
                    matched: false,
                    sets_sticky_eol: false,
                };
            }
            start_idx -= 1;
        }
        let mut remaining = count;
        let mut found = None;
        for idx in (0..=start_idx).rev() {
            if grapheme_matches_char(graphemes[idx], ch) {
                remaining -= 1;
                if remaining == 0 {
                    found = Some(idx);
                    break;
                }
            }
        }
        found
    };

    match found_idx {
        Some(idx) => {
            let target_col = match (forward, till) {
                (true, false) | (false, false) => idx,
                (true, true) => idx.saturating_sub(1),
                (false, true) => (idx + 1).min(len.saturating_sub(1)),
            };
            ResolvedMotion {
                result: MotionResult {
                    target: Position::new(pos.line, target_col),
                    inclusive: forward,
                    linewise: false,
                },
                matched: true,
                sets_sticky_eol: false,
            }
        }
        None => ResolvedMotion {
            result: MotionResult {
                target: pos,
                inclusive: forward,
                linewise: false,
            },
            matched: false,
            sets_sticky_eol: false,
        },
    }
}

fn bracket_pair(g: &str) -> Option<(char, char, bool)> {
    match g {
        "(" => Some(('(', ')', true)),
        ")" => Some(('(', ')', false)),
        "[" => Some(('[', ']', true)),
        "]" => Some(('[', ']', false)),
        "{" => Some(('{', '}', true)),
        "}" => Some(('{', '}', false)),
        _ => None,
    }
}

fn find_matching_bracket(buffer: &Buffer, pos: Position) -> Option<Position> {
    let line_text = buffer.line_text(pos.line)?;
    let graphemes = line_graphemes(&line_text);
    if graphemes.is_empty() {
        return None;
    }

    // Locate bracket at cursor, or scan forward on the current line.
    let mut start_col = pos.col_grapheme.min(graphemes.len() - 1);
    let mut info = bracket_pair(graphemes[start_col]);
    if info.is_none() {
        for (idx, g) in graphemes.iter().enumerate().skip(start_col + 1) {
            if let Some(found) = bracket_pair(g) {
                start_col = idx;
                info = Some(found);
                break;
            }
        }
    }

    let (open_ch, close_ch, is_open) = info?;
    let mut open_buf = [0u8; 4];
    let mut close_buf = [0u8; 4];
    let open_str = open_ch.encode_utf8(&mut open_buf);
    let close_str = close_ch.encode_utf8(&mut close_buf);

    let len_lines = buffer.len_lines();

    if is_open {
        let mut depth: usize = 1;
        for line_idx in pos.line..len_lines {
            let text = buffer.line_text(line_idx)?;
            let gs = line_graphemes(&text);
            let first_col = if line_idx == pos.line {
                start_col + 1
            } else {
                0
            };
            for (c, &g) in gs.iter().enumerate().skip(first_col) {
                if g == open_str {
                    depth += 1;
                } else if g == close_str {
                    depth -= 1;
                    if depth == 0 {
                        return Some(Position::new(line_idx, c));
                    }
                }
            }
        }
        None
    } else {
        let mut depth: usize = 1;
        for line_idx in (0..=pos.line).rev() {
            let text = buffer.line_text(line_idx)?;
            let gs = line_graphemes(&text);
            if gs.is_empty() {
                continue;
            }
            let last_col = if line_idx == pos.line {
                if start_col == 0 {
                    continue;
                }
                start_col - 1
            } else {
                gs.len() - 1
            };
            for c in (0..=last_col).rev() {
                if gs[c] == close_str {
                    depth += 1;
                } else if gs[c] == open_str {
                    depth -= 1;
                    if depth == 0 {
                        return Some(Position::new(line_idx, c));
                    }
                }
            }
        }
        None
    }
}

fn paragraph_prev(buffer: &Buffer, pos: Position, count: usize) -> Position {
    let mut line = pos.line.min(buffer.len_lines().saturating_sub(1));
    for _ in 0..count {
        if line == 0 {
            return Position::zero();
        }
        line -= 1;
        while line > 0 && is_blank_line(buffer, line) {
            line -= 1;
        }
        while line > 0 && !is_blank_line(buffer, line) {
            line -= 1;
        }
    }
    Position::new(line, 0)
}

fn paragraph_next(buffer: &Buffer, pos: Position, count: usize) -> (Position, bool) {
    let last_line = buffer.len_lines().saturating_sub(1);
    let mut line = pos.line.min(last_line);

    for _ in 0..count {
        if line >= last_line {
            let last_len = buffer.line_grapheme_len(last_line);
            let reached_nonblank_eof = !is_blank_line(buffer, last_line);
            return (
                Position::new(last_line, last_len.saturating_sub(1)),
                reached_nonblank_eof,
            );
        }
        while line < last_line && is_blank_line(buffer, line) {
            line += 1;
        }
        while line < last_line && !is_blank_line(buffer, line) {
            line += 1;
        }
        if line == last_line && !is_blank_line(buffer, last_line) {
            let last_len = buffer.line_grapheme_len(last_line);
            return (Position::new(last_line, last_len.saturating_sub(1)), true);
        }
    }

    (Position::new(line, 0), false)
}
