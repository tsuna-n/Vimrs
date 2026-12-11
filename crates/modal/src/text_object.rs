//! Text object resolution (`iw`/`aw`, `iW`/`aW`, quotes, brackets, paragraphs).

use vimrs_core::{Buffer, Position, Range};

use crate::action::{TextObject, TextObjectScope};
use crate::motion::{classify_grapheme, is_blank_line, line_graphemes, CharClass};

/// Resolves a [`TextObject`] with `scope` and `count` around `pos`.
pub(crate) fn resolve_text_object(
    buffer: &Buffer,
    pos: Position,
    scope: TextObjectScope,
    object: TextObject,
    count: usize,
) -> Option<Range> {
    let count = count.max(1);
    let clamped = buffer.clamp_position(pos, false);

    match object {
        TextObject::Word => resolve_word_object(buffer, clamped, scope, count, false),
        TextObject::BigWord => resolve_word_object(buffer, clamped, scope, count, true),
        TextObject::DoubleQuote => resolve_quote_object(buffer, clamped, scope, '"'),
        TextObject::SingleQuote => resolve_quote_object(buffer, clamped, scope, '\''),
        TextObject::Backtick => resolve_quote_object(buffer, clamped, scope, '`'),
        TextObject::Paren => resolve_delim_object(buffer, clamped, scope, '(', ')', count),
        TextObject::Brace => resolve_delim_object(buffer, clamped, scope, '{', '}', count),
        TextObject::Bracket => resolve_delim_object(buffer, clamped, scope, '[', ']', count),
        TextObject::Paragraph => {
            let (start_line, end_line) = resolve_paragraph_lines(buffer, clamped, scope, count)?;
            let len_lines = buffer.len_lines().max(1);
            if end_line + 1 < len_lines {
                Some(Range::new(
                    Position::new(start_line, 0),
                    Position::new(end_line + 1, 0),
                ))
            } else {
                Some(Range::new(
                    Position::new(start_line, 0),
                    Position::new(end_line, buffer.line_grapheme_len(end_line)),
                ))
            }
        }
    }
}

/// Resolves a paragraph text object (`ip` / `ap`) as an inclusive `(start_line, end_line)` pair.
pub(crate) fn resolve_paragraph_lines(
    buffer: &Buffer,
    pos: Position,
    scope: TextObjectScope,
    count: usize,
) -> Option<(usize, usize)> {
    let len_lines = buffer.len_lines();
    if len_lines == 0 {
        return None;
    }
    let count = count.max(1);
    let last_line = len_lines - 1;
    let cur = pos.line.min(last_line);
    let cur_blank = is_blank_line(buffer, cur);

    let mut start = cur;
    while start > 0 && is_blank_line(buffer, start - 1) == cur_blank {
        start -= 1;
    }

    let mut end = cur;
    while end < last_line && is_blank_line(buffer, end + 1) == cur_blank {
        end += 1;
    }

    match scope {
        TextObjectScope::Inner => {
            // Each additional count extends across the next alternating block.
            for _ in 1..count {
                if end >= last_line {
                    break;
                }
                end += 1;
                let block_blank = is_blank_line(buffer, end);
                while end < last_line && is_blank_line(buffer, end + 1) == block_blank {
                    end += 1;
                }
            }
        }
        TextObjectScope::Around => {
            if cur_blank {
                // Blank paragraph: include following non-blank paragraph if present.
                if end < last_line && !is_blank_line(buffer, end + 1) {
                    end += 1;
                    while end < last_line && !is_blank_line(buffer, end + 1) {
                        end += 1;
                    }
                }
            } else if end < last_line && is_blank_line(buffer, end + 1) {
                // Non-blank paragraph with trailing blank lines: include trailing blanks.
                while end < last_line && is_blank_line(buffer, end + 1) {
                    end += 1;
                }
            } else if start > 0 && is_blank_line(buffer, start - 1) {
                // Non-blank paragraph at EOF with leading blank lines: include leading blanks.
                while start > 0 && is_blank_line(buffer, start - 1) {
                    start -= 1;
                }
            }

            // Additional counts extend over subsequent paragraph + trailing blank pairs.
            for _ in 1..count {
                if end >= last_line {
                    break;
                }
                end += 1;
                while end < last_line && !is_blank_line(buffer, end + 1) {
                    end += 1;
                }
                while end < last_line && is_blank_line(buffer, end + 1) {
                    end += 1;
                }
            }
        }
    }

    Some((start, end))
}

fn resolve_word_object(
    buffer: &Buffer,
    pos: Position,
    scope: TextObjectScope,
    count: usize,
    big_word: bool,
) -> Option<Range> {
    let text = buffer.line_text(pos.line)?;
    let graphemes = line_graphemes(&text);
    let len = graphemes.len();
    if len == 0 {
        return None;
    }

    let col = pos.col_grapheme.min(len - 1);
    let cls = classify_grapheme(graphemes[col], big_word);

    let mut start = col;
    while start > 0 && classify_grapheme(graphemes[start - 1], big_word) == cls {
        start -= 1;
    }

    let mut end = col + 1;
    while end < len && classify_grapheme(graphemes[end], big_word) == cls {
        end += 1;
    }

    match scope {
        TextObjectScope::Inner => {
            for _ in 1..count {
                if end >= len {
                    break;
                }
                let next_cls = classify_grapheme(graphemes[end], big_word);
                while end < len && classify_grapheme(graphemes[end], big_word) == next_cls {
                    end += 1;
                }
            }
        }
        TextObjectScope::Around => {
            if cls == CharClass::Whitespace {
                if end < len {
                    let next_cls = classify_grapheme(graphemes[end], big_word);
                    while end < len && classify_grapheme(graphemes[end], big_word) == next_cls {
                        end += 1;
                    }
                }
            } else if end < len
                && classify_grapheme(graphemes[end], big_word) == CharClass::Whitespace
            {
                while end < len
                    && classify_grapheme(graphemes[end], big_word) == CharClass::Whitespace
                {
                    end += 1;
                }
            } else if start > 0
                && classify_grapheme(graphemes[start - 1], big_word) == CharClass::Whitespace
            {
                while start > 0
                    && classify_grapheme(graphemes[start - 1], big_word) == CharClass::Whitespace
                {
                    start -= 1;
                }
            }

            for _ in 1..count {
                if end >= len {
                    break;
                }
                let next_cls = classify_grapheme(graphemes[end], big_word);
                while end < len && classify_grapheme(graphemes[end], big_word) == next_cls {
                    end += 1;
                }
                while end < len
                    && classify_grapheme(graphemes[end], big_word) == CharClass::Whitespace
                {
                    end += 1;
                }
            }
        }
    }

    Some(Range::new(
        Position::new(pos.line, start),
        Position::new(pos.line, end),
    ))
}

fn is_escaped(graphemes: &[&str], idx: usize) -> bool {
    let mut backslashes = 0usize;
    let mut i = idx;
    while i > 0 {
        i -= 1;
        if graphemes[i] == "\\" {
            backslashes += 1;
        } else {
            break;
        }
    }
    backslashes % 2 == 1
}

fn resolve_quote_object(
    buffer: &Buffer,
    pos: Position,
    scope: TextObjectScope,
    quote: char,
) -> Option<Range> {
    let text = buffer.line_text(pos.line)?;
    let graphemes = line_graphemes(&text);
    if graphemes.is_empty() {
        return None;
    }

    let mut qbuf = [0u8; 4];
    let qstr = quote.encode_utf8(&mut qbuf);

    let mut positions = Vec::new();
    for (idx, &g) in graphemes.iter().enumerate() {
        if g == qstr && !is_escaped(&graphemes, idx) {
            positions.push(idx);
        }
    }

    let col = pos.col_grapheme.min(graphemes.len() - 1);
    let mut pairs = Vec::new();
    let mut i = 0;
    while i + 1 < positions.len() {
        pairs.push((positions[i], positions[i + 1]));
        i += 2;
    }

    // First look for a pair containing the cursor; otherwise search forward on the same line.
    let chosen = pairs
        .iter()
        .copied()
        .find(|&(open, close)| open <= col && col <= close)
        .or_else(|| pairs.iter().copied().find(|&(open, _)| open > col))?;

    let (open, close) = chosen;
    match scope {
        TextObjectScope::Inner => Some(Range::new(
            Position::new(pos.line, open + 1),
            Position::new(pos.line, close),
        )),
        TextObjectScope::Around => Some(Range::new(
            Position::new(pos.line, open),
            Position::new(pos.line, close + 1),
        )),
    }
}

fn resolve_delim_object(
    buffer: &Buffer,
    pos: Position,
    scope: TextObjectScope,
    open_ch: char,
    close_ch: char,
    count: usize,
) -> Option<Range> {
    let mut obuf = [0u8; 4];
    let mut cbuf = [0u8; 4];
    let open_str = open_ch.encode_utf8(&mut obuf);
    let close_str = close_ch.encode_utf8(&mut cbuf);

    let (mut open_pos, mut close_pos) =
        find_innermost_delim_pair(buffer, pos, open_str, close_str)?;

    for _ in 1..count {
        let before = prev_position(buffer, open_pos)?;
        let next_open = find_enclosing_open(buffer, before, open_str, close_str)?;
        let next_close = find_matching_close(buffer, next_open, open_str, close_str)?;
        open_pos = next_open;
        close_pos = next_close;
    }

    match scope {
        TextObjectScope::Inner => Some(Range::new(
            Position::new(open_pos.line, open_pos.col_grapheme + 1),
            close_pos,
        )),
        TextObjectScope::Around => Some(Range::new(
            open_pos,
            Position::new(close_pos.line, close_pos.col_grapheme + 1),
        )),
    }
}

fn find_innermost_delim_pair(
    buffer: &Buffer,
    pos: Position,
    open_str: &str,
    close_str: &str,
) -> Option<(Position, Position)> {
    let line_text = buffer.line_text(pos.line)?;
    let gs = line_graphemes(&line_text);

    if !gs.is_empty() {
        let col = pos.col_grapheme.min(gs.len() - 1);
        let at_cursor = gs[col];
        if at_cursor == open_str {
            let open_pos = Position::new(pos.line, col);
            if let Some(close_pos) = find_matching_close(buffer, open_pos, open_str, close_str) {
                return Some((open_pos, close_pos));
            }
        } else if at_cursor == close_str {
            let close_pos = Position::new(pos.line, col);
            if let Some(open_pos) = find_matching_open(buffer, close_pos, open_str, close_str) {
                return Some((open_pos, close_pos));
            }
        }
    }

    // Search backward for an unmatched enclosing opening delimiter.
    if let Some(before) = prev_position(buffer, pos) {
        if let Some(open_pos) = find_enclosing_open(buffer, before, open_str, close_str) {
            if let Some(close_pos) = find_matching_close(buffer, open_pos, open_str, close_str) {
                if close_pos >= pos {
                    return Some((open_pos, close_pos));
                }
            }
        }
    }

    // Otherwise scan forward on the current line for the next opening delimiter.
    if !gs.is_empty() {
        let col = pos.col_grapheme.min(gs.len() - 1);
        for (idx, &g) in gs.iter().enumerate().skip(col + 1) {
            if g == open_str {
                let open_pos = Position::new(pos.line, idx);
                if let Some(close_pos) = find_matching_close(buffer, open_pos, open_str, close_str)
                {
                    return Some((open_pos, close_pos));
                }
            }
        }
    }

    None
}

fn prev_position(buffer: &Buffer, pos: Position) -> Option<Position> {
    if pos.col_grapheme > 0 {
        return Some(Position::new(pos.line, pos.col_grapheme - 1));
    }
    let mut line = pos.line;
    while line > 0 {
        line -= 1;
        let len = buffer.line_grapheme_len(line);
        if len > 0 {
            return Some(Position::new(line, len - 1));
        }
    }
    None
}

fn find_enclosing_open(
    buffer: &Buffer,
    from: Position,
    open_str: &str,
    close_str: &str,
) -> Option<Position> {
    let mut depth: usize = 0;
    for line_idx in (0..=from.line).rev() {
        let text = buffer.line_text(line_idx)?;
        let gs = line_graphemes(&text);
        if gs.is_empty() {
            continue;
        }
        let max_col = if line_idx == from.line {
            from.col_grapheme.min(gs.len() - 1)
        } else {
            gs.len() - 1
        };
        for col in (0..=max_col).rev() {
            if gs[col] == close_str {
                depth += 1;
            } else if gs[col] == open_str {
                if depth == 0 {
                    return Some(Position::new(line_idx, col));
                }
                depth -= 1;
            }
        }
    }
    None
}

fn find_matching_open(
    buffer: &Buffer,
    close_pos: Position,
    open_str: &str,
    close_str: &str,
) -> Option<Position> {
    let before = prev_position(buffer, close_pos)?;
    find_enclosing_open(buffer, before, open_str, close_str)
}

fn find_matching_close(
    buffer: &Buffer,
    open_pos: Position,
    open_str: &str,
    close_str: &str,
) -> Option<Position> {
    let len_lines = buffer.len_lines();
    let mut depth: usize = 1;

    for line_idx in open_pos.line..len_lines {
        let text = buffer.line_text(line_idx)?;
        let gs = line_graphemes(&text);
        let start_col = if line_idx == open_pos.line {
            open_pos.col_grapheme + 1
        } else {
            0
        };
        for (col, &g) in gs.iter().enumerate().skip(start_col) {
            if g == open_str {
                depth += 1;
            } else if g == close_str {
                depth -= 1;
                if depth == 0 {
                    return Some(Position::new(line_idx, col));
                }
            }
        }
    }

    None
}
