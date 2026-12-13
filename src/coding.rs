//! Pure headless coding-editor helpers: auto-closing pairs, smart Enter indentation,
//! matching bracket lookup, line-comment toggling, indent/dedent, line duplication, and
//! double-click word bounds.

use vimrs_core::grapheme::{grapheme_count, grapheme_to_byte_offset};
use vimrs_core::{Buffer, Edit, Position, Range, Transaction};

/// Returns the matching closing delimiter for `ch` when auto-pairs is enabled.
#[must_use]
pub const fn closing_pair_for(ch: char) -> Option<char> {
    match ch {
        '(' => Some(')'),
        '[' => Some(']'),
        '{' => Some('}'),
        '"' => Some('"'),
        '\'' => Some('\''),
        '`' => Some('`'),
        _ => None,
    }
}

/// Returns `true` if `ch` is a closing delimiter eligible for skip-over when typing.
#[must_use]
pub const fn is_closing_pair_char(ch: char) -> bool {
    matches!(ch, ')' | ']' | '}' | '"' | '\'' | '`')
}

/// Computes the replacement string and relative `(delta_line, new_col)` cursor target when pressing
/// `Enter` on `line` at `col_grapheme` with smart auto-indent enabled.
#[must_use]
pub fn smart_enter_plan(
    line: &str,
    col_grapheme: usize,
    tabstop: usize,
    expandtab: bool,
) -> (String, usize, usize) {
    let byte_idx = grapheme_to_byte_offset(line, col_grapheme).min(line.len());
    let before = &line[..byte_idx];
    let after = &line[byte_idx..];

    let base_indent: String = line
        .chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .collect();
    let base_indent_cols = grapheme_count(&base_indent);

    let indent_unit = if expandtab {
        " ".repeat(tabstop.max(1))
    } else {
        String::from("\t")
    };
    let indent_unit_cols = grapheme_count(&indent_unit);

    let prev_non_ws = before.trim_end().chars().last();
    let next_non_ws = after.trim_start().chars().next();

    // Expanding `{|}`, `[|]`, `(|)` into a clean 3-line indented block.
    let split_pair = matches!(
        (prev_non_ws, next_non_ws),
        (Some('{'), Some('}')) | (Some('['), Some(']')) | (Some('('), Some(')'))
    );
    if split_pair {
        let mut text = String::new();
        text.push('\n');
        text.push_str(&base_indent);
        text.push_str(&indent_unit);
        text.push('\n');
        text.push_str(&base_indent);
        return (text, 1, base_indent_cols + indent_unit_cols);
    }

    // Increase indentation after opening block delimiters or Python/YAML colon.
    let should_indent = matches!(prev_non_ws, Some('{' | '[' | '(' | ':'));
    let mut text = String::new();
    text.push('\n');
    text.push_str(&base_indent);
    if should_indent {
        text.push_str(&indent_unit);
        (text, 1, base_indent_cols + indent_unit_cols)
    } else {
        (text, 1, base_indent_cols)
    }
}

/// Finds the matching bracket pair `(cursor_bracket_pos, partner_pos)` around `cursor` within
/// ±250 lines using borrowed rope slices and a single reusable character scratch buffer.
#[must_use]
pub fn find_matching_bracket(buffer: &Buffer, cursor: Position) -> Option<(Position, Position)> {
    let total_lines = buffer.len_lines();
    if cursor.line >= total_lines {
        return None;
    }

    let mut scratch: Vec<char> = Vec::with_capacity(128);
    // Check char at cursor first, then char immediately left of cursor (helpful in Bar/Insert mode).
    let line_str = buffer.borrow_line_without_newline(cursor.line)?;
    scratch.extend(line_str.chars().take(cursor.col_grapheme.saturating_add(2)));
    let candidate = scratch
        .get(cursor.col_grapheme)
        .copied()
        .and_then(|c| bracket_info(c).map(|info| (cursor, info)))
        .or_else(|| {
            cursor.col_grapheme.checked_sub(1).and_then(|prev_col| {
                scratch.get(prev_col).copied().and_then(|c| {
                    bracket_info(c).map(|info| (Position::new(cursor.line, prev_col), info))
                })
            })
        })?;

    let (origin, (open_ch, close_ch, forward)) = candidate;
    let max_scan_lines = 250usize;

    if forward {
        let end_line = (origin.line + max_scan_lines).min(total_lines);
        let mut depth = 0usize;
        for line_idx in origin.line..end_line {
            let Some(text) = buffer.borrow_line_without_newline(line_idx) else {
                continue;
            };
            let start_col = if line_idx == origin.line {
                origin.col_grapheme
            } else {
                0
            };
            for (col, ch) in text.chars().enumerate().skip(start_col) {
                if ch == open_ch {
                    depth += 1;
                } else if ch == close_ch {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return Some((origin, Position::new(line_idx, col)));
                    }
                }
            }
        }
    } else {
        let start_line = origin.line.saturating_sub(max_scan_lines);
        let mut depth = 0usize;
        for line_idx in (start_line..=origin.line).rev() {
            let Some(text) = buffer.borrow_line_without_newline(line_idx) else {
                continue;
            };
            scratch.clear();
            scratch.extend(text.chars());
            let max_col = if line_idx == origin.line {
                origin.col_grapheme.min(scratch.len().saturating_sub(1))
            } else {
                scratch.len().saturating_sub(1)
            };
            if scratch.is_empty() {
                continue;
            }
            for col in (0..=max_col).rev() {
                let ch = scratch[col];
                if ch == close_ch {
                    depth += 1;
                } else if ch == open_ch {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return Some((origin, Position::new(line_idx, col)));
                    }
                }
            }
        }
    }

    None
}

const fn bracket_info(ch: char) -> Option<(char, char, bool)> {
    match ch {
        '(' => Some(('(', ')', true)),
        ')' => Some(('(', ')', false)),
        '[' => Some(('[', ']', true)),
        ']' => Some(('[', ']', false)),
        '{' => Some(('{', '}', true)),
        '}' => Some(('{', '}', false)),
        _ => None,
    }
}

/// Builds a single atomic [`Transaction`] toggling `prefix` (`"//"` / `"#"` / `"--"`) across
/// `[start_line..=end_line]`.
#[must_use]
pub fn build_toggle_comment_transaction(
    buffer: &Buffer,
    start_line: usize,
    end_line: usize,
    prefix: &str,
    cursor_before: Position,
) -> Option<Transaction> {
    let total = buffer.len_lines();
    if total == 0 {
        return None;
    }
    let first = start_line.min(total - 1);
    let last = end_line.min(total - 1);
    if first > last {
        return None;
    }

    let mut non_empty_lines = Vec::new();
    let mut min_indent = usize::MAX;
    let mut all_commented = true;

    for line_idx in first..=last {
        let line = buffer.line_text(line_idx)?;
        let trimmed = line.trim_start();
        if trimmed.is_empty() {
            continue;
        }
        let indent = grapheme_count(&line[..line.len() - trimmed.len()]);
        min_indent = min_indent.min(indent);
        if !trimmed.starts_with(prefix) {
            all_commented = false;
        }
        non_empty_lines.push((line_idx, line, indent));
    }

    if non_empty_lines.is_empty() {
        // Empty single line: insert `{prefix} `.
        let rep = format!("{prefix} ");
        let add_cols = grapheme_count(&rep);
        let edit = Edit::insert(Position::new(first, 0), rep);
        let after = Position::new(first, add_cols);
        return Some(Transaction::single(edit, cursor_before, after));
    }

    let mut edits = Vec::with_capacity(non_empty_lines.len());
    let prefix_cols = grapheme_count(prefix);
    let mut cursor_col_delta: isize = 0;

    if all_commented {
        for (line_idx, line, indent) in non_empty_lines {
            let trimmed = line.trim_start();
            let remove_cols = if trimmed
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with(' '))
            {
                prefix_cols + 1
            } else {
                prefix_cols
            };
            edits.push(Edit::delete(Range::new(
                Position::new(line_idx, indent),
                Position::new(line_idx, indent + remove_cols),
            )));
            if line_idx == cursor_before.line {
                cursor_col_delta = -(remove_cols as isize);
            }
        }
    } else {
        let insert_col = if min_indent == usize::MAX {
            0
        } else {
            min_indent
        };
        let rep = format!("{prefix} ");
        let add_cols = grapheme_count(&rep);
        for (line_idx, _, _) in non_empty_lines {
            edits.push(Edit::insert(
                Position::new(line_idx, insert_col),
                rep.clone(),
            ));
            if line_idx == cursor_before.line {
                cursor_col_delta = add_cols as isize;
            }
        }
    }

    let new_col = if cursor_col_delta >= 0 {
        cursor_before
            .col_grapheme
            .saturating_add(cursor_col_delta.unsigned_abs())
    } else {
        cursor_before
            .col_grapheme
            .saturating_sub(cursor_col_delta.unsigned_abs())
    };
    Some(Transaction::new(
        edits,
        cursor_before,
        Position::new(cursor_before.line, new_col),
    ))
}

/// Builds a single atomic [`Transaction`] to indent or dedent `[start_line..=end_line]`.
#[must_use]
pub fn build_indent_transaction(
    buffer: &Buffer,
    start_line: usize,
    end_line: usize,
    tabstop: usize,
    expandtab: bool,
    dedent: bool,
    cursor_before: Position,
) -> Option<Transaction> {
    let total = buffer.len_lines();
    if total == 0 {
        return None;
    }
    let first = start_line.min(total - 1);
    let last = end_line.min(total - 1);
    let ts = tabstop.max(1);
    let unit = if expandtab {
        " ".repeat(ts)
    } else {
        String::from("\t")
    };
    let unit_cols = grapheme_count(&unit);

    let mut edits = Vec::new();
    let mut cursor_delta: isize = 0;

    for line_idx in first..=last {
        let line = buffer.line_text(line_idx)?;
        if dedent {
            let remove_cols = if line.starts_with('\t') {
                1
            } else {
                line.chars().take(ts).take_while(|c| *c == ' ').count()
            };
            if remove_cols > 0 {
                edits.push(Edit::delete(Range::new(
                    Position::new(line_idx, 0),
                    Position::new(line_idx, remove_cols),
                )));
                if line_idx == cursor_before.line {
                    cursor_delta = -(remove_cols as isize);
                }
            }
        } else {
            edits.push(Edit::insert(Position::new(line_idx, 0), unit.clone()));
            if line_idx == cursor_before.line {
                cursor_delta = unit_cols as isize;
            }
        }
    }

    if edits.is_empty() {
        return None;
    }

    let new_col = if cursor_delta >= 0 {
        cursor_before
            .col_grapheme
            .saturating_add(cursor_delta.unsigned_abs())
    } else {
        cursor_before
            .col_grapheme
            .saturating_sub(cursor_delta.unsigned_abs())
    };
    Some(Transaction::new(
        edits,
        cursor_before,
        Position::new(cursor_before.line, new_col),
    ))
}

/// Builds a single atomic [`Transaction`] duplicating lines `[start_line..=end_line]` directly below.
#[must_use]
pub fn build_duplicate_lines_transaction(
    buffer: &Buffer,
    start_line: usize,
    end_line: usize,
    cursor_before: Position,
) -> Option<Transaction> {
    let total = buffer.len_lines();
    if total == 0 {
        return None;
    }
    let first = start_line.min(total - 1);
    let last = end_line.min(total - 1);
    if first > last {
        return None;
    }

    let mut block = String::new();
    for line_idx in first..=last {
        block.push('\n');
        block.push_str(&buffer.line_text(line_idx)?);
    }
    let end_col = buffer.line_grapheme_len(last);
    let line_count = last - first + 1;
    let edit = Edit::insert(Position::new(last, end_col), block);
    let cursor_after = Position::new(cursor_before.line + line_count, cursor_before.col_grapheme);
    Some(Transaction::single(edit, cursor_before, cursor_after))
}

/// Returns inclusive grapheme bounds `(start_col, end_col_inclusive)` of the word at `col_grapheme`
/// on `line` (for double-click word selection).
#[must_use]
pub fn word_bounds_at(line: &str, col_grapheme: usize) -> Option<(usize, usize)> {
    let chars: Vec<char> = line.chars().collect();
    if chars.is_empty() {
        return None;
    }
    let idx = col_grapheme.min(chars.len() - 1);
    let class = char_word_class(chars[idx]);
    let mut start = idx;
    while start > 0 && char_word_class(chars[start - 1]) == class {
        start -= 1;
    }
    let mut end = idx;
    while end + 1 < chars.len() && char_word_class(chars[end + 1]) == class {
        end += 1;
    }
    Some((start, end))
}

fn char_word_class(ch: char) -> u8 {
    if ch.is_alphanumeric() || ch == '_' {
        1
    } else if ch.is_whitespace() {
        2
    } else {
        3
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vimrs_core::BufferId;

    #[test]
    fn smart_enter_expands_braces_and_indents_after_colon() {
        let (text, dl, col) = smart_enter_plan("    fn main() {}", 15, 4, true);
        assert_eq!(text, "\n        \n    ");
        assert_eq!((dl, col), (1, 8));

        let (py_text, py_dl, py_col) = smart_enter_plan("def hi():", 9, 4, true);
        assert_eq!(py_text, "\n    ");
        assert_eq!((py_dl, py_col), (1, 4));
    }

    #[test]
    fn matching_bracket_finds_nested_pairs_forward_and_backward() {
        let buf = Buffer::from_text(BufferId(1), "fn f(a: (i32)) {\n    return;\n}");
        let pair = find_matching_bracket(&buf, Position::new(0, 4)).expect("match (");
        assert_eq!(pair, (Position::new(0, 4), Position::new(0, 13)));

        let rev = find_matching_bracket(&buf, Position::new(2, 0)).expect("match }");
        assert_eq!(rev, (Position::new(2, 0), Position::new(0, 15)));
    }

    #[test]
    fn toggle_comment_comments_and_uncomments_atomically() {
        let mut buf = Buffer::from_text(BufferId(1), "    let x = 1;\n    let y = 2;");
        let tx = build_toggle_comment_transaction(&buf, 0, 1, "//", Position::new(0, 4)).unwrap();
        buf.apply(tx).unwrap();
        assert_eq!(buf.text(), "    // let x = 1;\n    // let y = 2;");

        let tx2 = build_toggle_comment_transaction(&buf, 0, 1, "//", Position::new(0, 7)).unwrap();
        buf.apply(tx2).unwrap();
        assert_eq!(buf.text(), "    let x = 1;\n    let y = 2;");
    }
}
