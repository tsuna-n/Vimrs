//! Local buffer marks (`a..=z`).

use std::collections::BTreeMap;

use crate::grapheme::grapheme_count;
use crate::position::Position;
use crate::transaction::Edit;
use crate::CoreError;

/// A single named mark inside a buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Mark {
    /// Stored grapheme position of the mark.
    pub pos: Position,
}

/// Collection of local marks (`'a'..='z'`) belonging to a [`crate::Buffer`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Marks {
    entries: BTreeMap<char, Mark>,
}

/// Computes the ending [`Position`] of `replacement` if inserted starting at `start`,
/// matching `ropey`'s line-break semantics.
fn replacement_end_position(start: Position, replacement: &str) -> Position {
    if replacement.is_empty() {
        return start;
    }

    let mut line_breaks = 0usize;
    let mut last_line_start = 0usize;
    let bytes = replacement.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\n' || b == 0x0B || b == 0x0C {
            line_breaks += 1;
            i += 1;
            last_line_start = i;
        } else if b == b'\r' {
            line_breaks += 1;
            if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                i += 2;
            } else {
                i += 1;
            }
            last_line_start = i;
        } else if b >= 0x80 {
            if let Some(ch) = replacement[i..].chars().next() {
                let len = ch.len_utf8();
                if matches!(ch, '\u{0085}' | '\u{2028}' | '\u{2029}') {
                    line_breaks += 1;
                    i += len;
                    last_line_start = i;
                } else {
                    i += len;
                }
            } else {
                break;
            }
        } else {
            i += 1;
        }
    }

    if line_breaks == 0 {
        Position::new(start.line, start.col_grapheme + grapheme_count(replacement))
    } else {
        Position::new(
            start.line + line_breaks,
            grapheme_count(&replacement[last_line_start..]),
        )
    }
}

impl Marks {
    /// Creates an empty mark table.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets local mark `name` (`'a'..='z'`) to `pos`.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::InvalidMarkName`] if `name` is not in `'a'..='z'`.
    pub fn set(&mut self, name: char, pos: Position) -> Result<(), CoreError> {
        if !name.is_ascii_lowercase() {
            return Err(CoreError::InvalidMarkName(name));
        }
        self.entries.insert(name, Mark { pos });
        Ok(())
    }

    /// Retrieves the position of local mark `name`, if set.
    #[must_use]
    pub fn get(&self, name: char) -> Option<Position> {
        self.entries.get(&name).map(|mark| mark.pos)
    }

    /// Removes local mark `name` if present.
    pub fn remove(&mut self, name: char) -> Option<Position> {
        self.entries.remove(&name).map(|mark| mark.pos)
    }

    /// Adjusts all stored mark positions after an [`Edit`] is applied to the buffer.
    pub fn adjust_for_edit(&mut self, edit: &Edit) {
        let range = edit.range.normalized();
        let start = range.start;
        let end = range.end;
        let new_end = replacement_end_position(start, &edit.replacement);

        for mark in self.entries.values_mut() {
            let pos = mark.pos;
            if pos < start {
                // Strictly before the edit: unchanged.
                continue;
            }

            if pos >= end {
                // At or after the edited range (including pure insertions at `pos == start == end`).
                if pos.line == end.line {
                    mark.pos = Position::new(
                        new_end.line,
                        new_end.col_grapheme + (pos.col_grapheme - end.col_grapheme),
                    );
                } else {
                    mark.pos =
                        Position::new(new_end.line + (pos.line - end.line), pos.col_grapheme);
                }
            } else {
                // Strictly inside a replaced/deleted range `[start, end)`: clamp to `start`.
                mark.pos = start;
            }
        }
    }

    /// Iterates over all stored `(name, Mark)` pairs in sorted order.
    pub fn iter(&self) -> impl Iterator<Item = (char, Mark)> + '_ {
        self.entries.iter().map(|(&k, &v)| (k, v))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::position::Range;

    #[test]
    fn set_get_remove_and_validation() {
        let mut marks = Marks::new();
        assert_eq!(marks.get('a'), None);

        marks.set('a', Position::new(1, 2)).unwrap();
        marks.set('z', Position::new(4, 0)).unwrap();
        assert_eq!(marks.get('a'), Some(Position::new(1, 2)));
        assert_eq!(marks.get('z'), Some(Position::new(4, 0)));

        // Overwrite existing mark.
        marks.set('a', Position::new(3, 5)).unwrap();
        assert_eq!(marks.get('a'), Some(Position::new(3, 5)));

        // Sorted iteration order.
        let collected: Vec<(char, Mark)> = marks.iter().collect();
        assert_eq!(
            collected,
            vec![
                (
                    'a',
                    Mark {
                        pos: Position::new(3, 5)
                    }
                ),
                (
                    'z',
                    Mark {
                        pos: Position::new(4, 0)
                    }
                ),
            ]
        );

        // Invalid mark names rejected.
        for bad in ['A', 'Z', '0', '9', '\'', '`', 'ก', ' '] {
            assert_eq!(
                marks.set(bad, Position::zero()),
                Err(CoreError::InvalidMarkName(bad))
            );
            assert_eq!(marks.get(bad), None);
        }

        // Remove returns old position.
        assert_eq!(marks.remove('a'), Some(Position::new(3, 5)));
        assert_eq!(marks.remove('a'), None);
        assert_eq!(marks.get('a'), None);
    }

    #[test]
    fn adjust_for_single_line_insert_delete_replace() {
        let mut marks = Marks::new();
        marks.set('a', Position::new(1, 1)).unwrap(); // before edit
        marks.set('b', Position::new(1, 3)).unwrap(); // at edit start
        marks.set('c', Position::new(1, 5)).unwrap(); // inside / after edit
        marks.set('d', Position::new(2, 4)).unwrap(); // next line

        // Pure insertion of 2 Thai graphemes at (1, 3).
        marks.adjust_for_edit(&Edit::insert(Position::new(1, 3), "ก้ผู้"));
        assert_eq!(marks.get('a'), Some(Position::new(1, 1)));
        assert_eq!(marks.get('b'), Some(Position::new(1, 5)));
        assert_eq!(marks.get('c'), Some(Position::new(1, 7)));
        assert_eq!(marks.get('d'), Some(Position::new(2, 4)));

        // Replacement of (1, 3)..(1, 6) with "X" (shrinks by 2).
        // 'a' at (1, 1) < start -> unchanged
        // 'b' at (1, 5) inside [3, 6) -> clamped to start (1, 3)
        // 'c' at (1, 7) >= end (1, 6) -> (1, 4 + 1) = (1, 5)
        // 'd' at (2, 4) -> unchanged
        marks.adjust_for_edit(&Edit::replace(
            Range::new(Position::new(1, 3), Position::new(1, 6)),
            "X",
        ));
        assert_eq!(marks.get('a'), Some(Position::new(1, 1)));
        assert_eq!(marks.get('b'), Some(Position::new(1, 3)));
        assert_eq!(marks.get('c'), Some(Position::new(1, 5)));
        assert_eq!(marks.get('d'), Some(Position::new(2, 4)));

        // Deletion of (1, 2)..(1, 5).
        marks.adjust_for_edit(&Edit::delete(Range::new(
            Position::new(1, 2),
            Position::new(1, 5),
        )));
        assert_eq!(marks.get('a'), Some(Position::new(1, 1)));
        assert_eq!(marks.get('b'), Some(Position::new(1, 2)));
        assert_eq!(marks.get('c'), Some(Position::new(1, 2)));
        assert_eq!(marks.get('d'), Some(Position::new(2, 4)));
    }

    #[test]
    fn adjust_for_multiline_insert_delete_and_replace() {
        let mut marks = Marks::new();
        marks.set('a', Position::new(0, 2)).unwrap();
        marks.set('b', Position::new(1, 2)).unwrap();
        marks.set('c', Position::new(1, 5)).unwrap();
        marks.set('d', Position::new(3, 4)).unwrap();

        // Insert 2 newlines at (1, 2): "XX\nYY\nZZ" (new_end = (3, 2)).
        marks.adjust_for_edit(&Edit::insert(Position::new(1, 2), "XX\nYY\nZZ"));
        assert_eq!(marks.get('a'), Some(Position::new(0, 2)));
        assert_eq!(marks.get('b'), Some(Position::new(3, 2)));
        assert_eq!(marks.get('c'), Some(Position::new(3, 5)));
        assert_eq!(marks.get('d'), Some(Position::new(5, 4)));

        // Multi-line deletion spanning (1, 1)..(3, 3) (reduces lines by 2).
        // 'a' at (0, 2) -> unchanged
        // 'b' at (3, 2) is inside [(1, 1), (3, 3)) -> clamped to (1, 1)
        // 'c' at (3, 5) >= (3, 3) on end line -> (1, 1 + (5 - 3)) = (1, 3)
        // 'd' at (5, 4) > end line -> (1 + (5 - 3), 4) = (3, 4)
        marks.adjust_for_edit(&Edit::delete(Range::new(
            Position::new(1, 1),
            Position::new(3, 3),
        )));
        assert_eq!(marks.get('a'), Some(Position::new(0, 2)));
        assert_eq!(marks.get('b'), Some(Position::new(1, 1)));
        assert_eq!(marks.get('c'), Some(Position::new(1, 3)));
        assert_eq!(marks.get('d'), Some(Position::new(3, 4)));

        // Reversed range is normalized before adjustment.
        marks.adjust_for_edit(&Edit::replace(
            Range::new(Position::new(2, 0), Position::new(1, 2)),
            "👨‍👩‍👧‍👦\nน้ำ",
        ));
        // Normalized: (1, 2)..(2, 0) replaced by 1 newline + 1 grapheme -> new_end = (2, 1).
        // 'a' (0, 2) unchanged
        // 'b' (1, 1) < (1, 2) unchanged
        // 'c' (1, 3) inside [(1, 2), (2, 0)) -> clamped to (1, 2)
        // 'd' (3, 4) > end line 2 -> (2 + (3 - 2), 4) = (3, 4)
        assert_eq!(marks.get('a'), Some(Position::new(0, 2)));
        assert_eq!(marks.get('b'), Some(Position::new(1, 1)));
        assert_eq!(marks.get('c'), Some(Position::new(1, 2)));
        assert_eq!(marks.get('d'), Some(Position::new(3, 4)));
    }
}
