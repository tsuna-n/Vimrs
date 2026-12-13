//! Ex `:s` / `:%s` regular-expression substitution.

use regex::RegexBuilder;
use vimrs_core::{Buffer, Edit, Position, Range, Transaction};

use crate::command::{LineRange, SubstituteFlags};
use crate::search::byte_span_to_grapheme_cols;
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
    let (tx, result) = plan_substitute(buffer, current_line, range, pattern, replacement, flags)?;
    buffer.apply(tx)?;
    Ok(result)
}

/// Computes an atomic [`Transaction`] and [`SubstituteResult`] for `:s` / `:%s` without
/// mutating `buffer` (enables offloading large regex substitutions onto worker threads).
///
/// # Errors
///
/// Returns [`ExError::InvalidRegex`], [`ExError::InvalidRange`], or [`ExError::PatternNotFound`].
pub fn plan_substitute(
    buffer: &Buffer,
    current_line: usize,
    range: LineRange,
    pattern: &str,
    replacement: &str,
    flags: SubstituteFlags,
) -> Result<(Transaction, SubstituteResult), ExError> {
    if pattern.is_empty() {
        return Err(ExError::InvalidRegex(
            "empty substitution pattern".to_string(),
        ));
    }

    let regex = RegexBuilder::new(pattern)
        .case_insensitive(flags.case_insensitive)
        .size_limit(4 * 1024 * 1024)
        .dfa_size_limit(4 * 1024 * 1024)
        .build()
        .map_err(|err| ExError::InvalidRegex(err.to_string()))?;

    let len_lines = buffer.len_lines();
    let (start_line, end_line) = resolve_line_range(range, current_line, len_lines)?;

    let expand_captures = replacement.contains('$')
        && (regex.captures_len() > 1
            || replacement.contains("$0")
            || replacement.contains("${0}")
            || replacement.contains("$$"));

    let mut edits = Vec::new();
    let mut replacements = 0usize;
    let mut lines_changed = 0usize;
    let mut last_modified_line = start_line;
    let mut total_added_newlines = 0usize;
    let mut added_newlines_before_last = 0usize;

    for line_idx in start_line..=end_line {
        let Some(line_text) = buffer.borrow_line_without_newline(line_idx) else {
            continue;
        };

        let mut line_matches: Vec<(usize, usize, String)> = Vec::new();
        if expand_captures {
            if flags.global {
                for caps in regex.captures_iter(&line_text) {
                    if let Some(m) = caps.get(0) {
                        let mut expanded = String::new();
                        caps.expand(replacement, &mut expanded);
                        line_matches.push((m.start(), m.end(), expanded));
                    }
                }
            } else if let Some(caps) = regex.captures(&line_text) {
                if let Some(m) = caps.get(0) {
                    let mut expanded = String::new();
                    caps.expand(replacement, &mut expanded);
                    line_matches.push((m.start(), m.end(), expanded));
                }
            }
        } else if flags.global {
            for m in regex.find_iter(&line_text) {
                line_matches.push((m.start(), m.end(), replacement.to_string()));
            }
        } else if let Some(m) = regex.find(&line_text) {
            line_matches.push((m.start(), m.end(), replacement.to_string()));
        }

        if line_matches.is_empty() {
            continue;
        }

        lines_changed += 1;
        replacements += line_matches.len();
        added_newlines_before_last = total_added_newlines;
        last_modified_line = line_idx;

        for (_, _, rep) in &line_matches {
            total_added_newlines += rep.matches('\n').count();
        }

        append_line_edits(line_idx, &line_text, line_matches, &mut edits);
    }

    if replacements == 0 {
        return Err(ExError::PatternNotFound(pattern.to_string()));
    }

    let cursor_before = Position::new(current_line.min(len_lines.saturating_sub(1)), 0);
    let cursor_after = Position::new(last_modified_line + added_newlines_before_last, 0);
    let tx = Transaction::new(edits, cursor_before, cursor_after)
        .with_description(format!("s/{pattern}/{replacement}/"));

    Ok((
        tx,
        SubstituteResult {
            replacements,
            lines_changed,
            cursor_after,
        },
    ))
}

fn resolve_line_range(
    range: LineRange,
    current_line: usize,
    len_lines: usize,
) -> Result<(usize, usize), ExError> {
    if len_lines == 0 {
        return Err(ExError::InvalidRange("empty buffer".to_string()));
    }

    match range {
        LineRange::Current => {
            let line = current_line.min(len_lines - 1);
            Ok((line, line))
        }
        LineRange::All => Ok((0, len_lines - 1)),
        LineRange::Single(line_1based) => {
            if line_1based == 0 {
                return Err(ExError::InvalidRange("0".to_string()));
            }
            let line = line_1based.min(len_lines) - 1;
            Ok((line, line))
        }
        LineRange::Lines { start, end } => {
            if start == 0 || end == 0 || start > end {
                return Err(ExError::InvalidRange(format!("{start},{end}")));
            }
            let start_idx = start.min(len_lines) - 1;
            let end_idx = end.min(len_lines) - 1;
            Ok((start_idx, end_idx))
        }
    }
}

struct LineEditGroup {
    start_col: usize,
    end_col: usize,
    g_start_byte: usize,
    g_end_byte: usize,
    matches: Vec<(usize, usize, String)>,
}

fn append_line_edits(
    line_idx: usize,
    line_text: &str,
    line_matches: Vec<(usize, usize, String)>,
    out_edits: &mut Vec<Edit>,
) {
    if line_text.is_ascii() && !line_text.contains('\r') {
        let mut merged: Vec<(usize, usize, String)> = Vec::with_capacity(line_matches.len());
        for (start, end, rep) in line_matches {
            if let Some(prev) = merged.last_mut() {
                if prev.1 == start && (start == end || prev.0 == prev.1) {
                    prev.1 = end;
                    prev.2.push_str(&rep);
                    continue;
                }
            }
            merged.push((start, end, rep));
        }
        for (start, end, rep) in merged {
            out_edits.push(Edit::replace(
                Range::new(Position::new(line_idx, start), Position::new(line_idx, end)),
                rep,
            ));
        }
        return;
    }

    let mut groups: Vec<LineEditGroup> = Vec::with_capacity(line_matches.len());
    for (m_start, m_end, rep) in line_matches {
        let (start_col, mut end_col) = byte_span_to_grapheme_cols(line_text, m_start, m_end);
        let g_start_byte = vimrs_core::grapheme::grapheme_to_byte_offset(line_text, start_col);
        let mut g_end_byte = vimrs_core::grapheme::grapheme_to_byte_offset(line_text, end_col);
        if m_end > g_end_byte {
            end_col += 1;
            g_end_byte = vimrs_core::grapheme::grapheme_to_byte_offset(line_text, end_col);
        }

        let overlaps_prev = groups.last().is_some_and(|prev| {
            prev.end_col > start_col
                || (prev.end_col == start_col
                    && (start_col == end_col || prev.start_col == prev.end_col))
        });
        if overlaps_prev {
            if let Some(prev) = groups.last_mut() {
                if end_col > prev.end_col {
                    prev.end_col = end_col;
                    prev.g_end_byte = g_end_byte;
                }
                prev.matches.push((m_start, m_end, rep));
            }
        } else {
            groups.push(LineEditGroup {
                start_col,
                end_col,
                g_start_byte,
                g_end_byte,
                matches: vec![(m_start, m_end, rep)],
            });
        }
    }

    for group in groups {
        let range = Range::new(
            Position::new(line_idx, group.start_col),
            Position::new(line_idx, group.end_col),
        );
        if group.matches.len() == 1 {
            if let Some((m_start, m_end, rep)) = group.matches.into_iter().next() {
                if m_start == group.g_start_byte && m_end == group.g_end_byte {
                    out_edits.push(Edit::replace(range, rep));
                } else {
                    let mut spliced = String::new();
                    spliced.push_str(&line_text[group.g_start_byte..m_start]);
                    spliced.push_str(&rep);
                    spliced.push_str(&line_text[m_end..group.g_end_byte]);
                    out_edits.push(Edit::replace(range, spliced));
                }
            }
        } else {
            let mut spliced = String::new();
            let mut cursor = group.g_start_byte;
            for (m_start, m_end, rep) in group.matches {
                spliced.push_str(&line_text[cursor..m_start]);
                spliced.push_str(&rep);
                cursor = m_end;
            }
            spliced.push_str(&line_text[cursor..group.g_end_byte]);
            out_edits.push(Edit::replace(range, spliced));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vimrs_core::BufferId;

    #[test]
    fn resolve_line_range_validates_and_clamps() {
        assert_eq!(
            resolve_line_range(LineRange::Current, 2, 5).unwrap(),
            (2, 2)
        );
        assert_eq!(
            resolve_line_range(LineRange::Current, 99, 5).unwrap(),
            (4, 4)
        );
        assert_eq!(resolve_line_range(LineRange::All, 0, 5).unwrap(), (0, 4));
        assert_eq!(
            resolve_line_range(LineRange::Single(1), 0, 5).unwrap(),
            (0, 0)
        );
        assert_eq!(
            resolve_line_range(LineRange::Single(usize::MAX), 0, 5).unwrap(),
            (4, 4)
        );
        assert_eq!(
            resolve_line_range(LineRange::Lines { start: 2, end: 4 }, 0, 5).unwrap(),
            (1, 3)
        );
        assert_eq!(
            resolve_line_range(
                LineRange::Lines {
                    start: 2,
                    end: usize::MAX,
                },
                0,
                5,
            )
            .unwrap(),
            (1, 4)
        );
        assert!(matches!(
            resolve_line_range(LineRange::Single(0), 0, 5),
            Err(ExError::InvalidRange(_))
        ));
        assert!(matches!(
            resolve_line_range(LineRange::Lines { start: 4, end: 2 }, 0, 5),
            Err(ExError::InvalidRange(_))
        ));
    }

    #[test]
    fn substitute_global_and_single_undo_atomicity() {
        let mut buf = Buffer::from_text(BufferId(1), "foo bar foo\nFOO baz\nfoo foo");
        let res = substitute(
            &mut buf,
            0,
            LineRange::All,
            "foo",
            "qux",
            SubstituteFlags {
                global: true,
                case_insensitive: true,
            },
        )
        .unwrap();

        assert_eq!(res.replacements, 5);
        assert_eq!(res.lines_changed, 3);
        assert_eq!(res.cursor_after, Position::new(2, 0));
        assert_eq!(buf.text(), "qux bar qux\nqux baz\nqux qux");

        // One undo reverts the entire :%s substitution.
        assert!(buf.undo().is_some());
        assert_eq!(buf.text(), "foo bar foo\nFOO baz\nfoo foo");
    }

    #[test]
    fn substitute_respects_range_first_match_only_and_pattern_not_found() {
        let mut buf = Buffer::from_text(BufferId(1), "a a\na a\na a\na a");
        let res = substitute(
            &mut buf,
            0,
            LineRange::Lines { start: 2, end: 3 },
            "a",
            "b",
            SubstituteFlags::default(),
        )
        .unwrap();

        assert_eq!(res.replacements, 2);
        assert_eq!(res.lines_changed, 2);
        assert_eq!(res.cursor_after, Position::new(2, 0));
        assert_eq!(buf.text(), "a a\nb a\nb a\na a");

        let err = substitute(
            &mut buf,
            0,
            LineRange::All,
            "missing",
            "x",
            SubstituteFlags::default(),
        );
        assert!(matches!(err, Err(ExError::PatternNotFound(_))));
    }

    #[test]
    fn substitute_handles_thai_and_emoji_graphemes() {
        let mut buf = Buffer::from_text(BufferId(1), "ก้ foo 👍🏽 foo");
        let res = substitute(
            &mut buf,
            0,
            LineRange::Current,
            "foo",
            "สวัสดี",
            SubstituteFlags {
                global: true,
                case_insensitive: false,
            },
        )
        .unwrap();

        assert_eq!(res.replacements, 2);
        assert_eq!(buf.text(), "ก้ สวัสดี 👍🏽 สวัสดี");
    }

    #[test]
    fn substitute_supports_capture_groups_zero_width_and_partial_graphemes() {
        let mut buf = Buffer::from_text(BufferId(1), "foo=12 bar=34");
        let res = substitute(
            &mut buf,
            0,
            LineRange::Current,
            r"(\w+)=(\d+)",
            "$2:$1",
            SubstituteFlags {
                global: true,
                case_insensitive: false,
            },
        )
        .unwrap();
        assert_eq!(res.replacements, 2);
        assert_eq!(buf.text(), "12:foo 34:bar");

        // Zero-width start-of-line anchor across all lines.
        let mut anchored = Buffer::from_text(BufferId(1), "a\nb");
        let res = substitute(
            &mut anchored,
            0,
            LineRange::All,
            "^",
            "> ",
            SubstituteFlags::default(),
        )
        .unwrap();
        assert_eq!(res.replacements, 2);
        assert_eq!(anchored.text(), "> a\n> b");

        // Partial-grapheme match preserves combining tone mark without overlapping edits.
        let mut thai = Buffer::from_text(BufferId(1), "ก้");
        let res = substitute(
            &mut thai,
            0,
            LineRange::Current,
            "ก",
            "ข",
            SubstituteFlags::default(),
        )
        .unwrap();
        assert_eq!(res.replacements, 1);
        assert_eq!(thai.text(), "ข้");

        // Zero-width match strictly inside a multi-codepoint grapheme cluster must not panic.
        let mut zw = Buffer::from_text(BufferId(1), "ก้");
        let res = substitute(
            &mut zw,
            0,
            LineRange::Current,
            "a*",
            "X",
            SubstituteFlags {
                global: true,
                case_insensitive: false,
            },
        )
        .unwrap();
        assert_eq!(res.replacements, 3);
        assert_eq!(zw.text(), "XกX้X");

        // Multiple scalar matches inside one grapheme cluster coalesce cleanly and undo atomically.
        let mut dots = Buffer::from_text(BufferId(1), "ก้");
        let res = substitute(
            &mut dots,
            0,
            LineRange::Current,
            ".",
            "x",
            SubstituteFlags {
                global: true,
                case_insensitive: false,
            },
        )
        .unwrap();
        assert_eq!(res.replacements, 2);
        assert_eq!(dots.text(), "xx");
        assert!(dots.undo().is_some());
        assert_eq!(dots.text(), "ก้");
    }

    #[test]
    fn substitute_dollar_ranges_and_invalid_regex_leaves_buffer_clean() {
        let mut buf = Buffer::from_text(BufferId(1), "one\ntwo\nthree");
        assert!(matches!(
            substitute(
                &mut buf,
                0,
                LineRange::All,
                "[bad",
                "x",
                SubstituteFlags::default()
            ),
            Err(ExError::InvalidRegex(_))
        ));
        assert!(!buf.is_dirty());
        assert_eq!(buf.text(), "one\ntwo\nthree");

        let res = substitute(
            &mut buf,
            0,
            LineRange::Lines {
                start: 2,
                end: usize::MAX,
            },
            "t",
            "T",
            SubstituteFlags::default(),
        )
        .unwrap();
        assert_eq!(res.replacements, 2);
        assert_eq!(res.lines_changed, 2);
        assert_eq!(res.cursor_after, Position::new(2, 0));
        assert_eq!(buf.text(), "one\nTwo\nThree");
    }
}
