//! Unicode extended grapheme cluster and display-width utilities.
//!
//! All cursor navigation and column indexing in Vimrs operates on extended grapheme
//! clusters so Thai combining vowels/tone marks (e.g. `ก้`, `ผู้`, `น้ำ`) and
//! multi-codepoint emoji (e.g. ZWJ families, skin-tone modifiers, flags) move and
//! delete as single logical units.

/// Counts the number of extended grapheme clusters in `s`.
#[must_use]
pub fn grapheme_count(s: &str) -> usize {
    let _ = s;
    todo!("Phase 1 (CORE): implement grapheme_count")
}

/// Returns the terminal/grid display cell width of a single grapheme cluster.
///
/// Correctly accounts for Thai combining vowels/tone marks (zero additional width over
/// their base consonant) and wide CJK / emoji clusters (width 2).
#[must_use]
pub fn grapheme_display_width(grapheme: &str) -> usize {
    let _ = grapheme;
    todo!("Phase 1 (CORE): implement grapheme_display_width")
}

/// Converts a 0-based grapheme index within `s` into a UTF-8 byte offset.
///
/// Clamps to `s.len()` if `col_grapheme` is at or past the end of `s`.
#[must_use]
pub fn grapheme_to_byte_offset(s: &str, col_grapheme: usize) -> usize {
    let _ = (s, col_grapheme);
    todo!("Phase 1 (CORE): implement grapheme_to_byte_offset")
}

/// Converts a UTF-8 byte offset within `s` into the containing 0-based grapheme index.
///
/// Clamps to `grapheme_count(s)` if `byte_offset >= s.len()`.
#[must_use]
pub fn byte_offset_to_grapheme(s: &str, byte_offset: usize) -> usize {
    let _ = (s, byte_offset);
    todo!("Phase 1 (CORE): implement byte_offset_to_grapheme")
}

/// Returns the UTF-8 byte offset of the next grapheme boundary strictly after `byte_offset`.
#[must_use]
pub fn next_grapheme_boundary(s: &str, byte_offset: usize) -> usize {
    let _ = (s, byte_offset);
    todo!("Phase 1 (CORE): implement next_grapheme_boundary")
}

/// Returns the UTF-8 byte offset of the previous grapheme boundary strictly before `byte_offset`.
#[must_use]
pub fn prev_grapheme_boundary(s: &str, byte_offset: usize) -> usize {
    let _ = (s, byte_offset);
    todo!("Phase 1 (CORE): implement prev_grapheme_boundary")
}

/// Returns the display column of `col_grapheme` within `line`, expanding `\t` to `tabstop`.
#[must_use]
pub fn visual_col_of_grapheme(line: &str, col_grapheme: usize, tabstop: usize) -> usize {
    let _ = (line, col_grapheme, tabstop);
    todo!("Phase 1 (CORE): implement visual_col_of_grapheme")
}

/// Maps a target display column back to the closest 0-based grapheme index on `line`.
#[must_use]
pub fn grapheme_from_visual_col(line: &str, visual_col: usize, tabstop: usize) -> usize {
    let _ = (line, visual_col, tabstop);
    todo!("Phase 1 (CORE): implement grapheme_from_visual_col")
}
