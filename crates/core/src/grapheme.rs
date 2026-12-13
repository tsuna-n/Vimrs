//! Unicode extended grapheme cluster and display-width utilities.
//!
//! All cursor navigation and column indexing in Vimrs operates on extended grapheme
//! clusters so Thai combining vowels/tone marks (e.g. `ก้`, `ผู้`, `น้ำ`) and
//! multi-codepoint emoji (e.g. ZWJ families, skin-tone modifiers, flags) move and
//! delete as single logical units.

use unicode_segmentation::{GraphemeCursor, UnicodeSegmentation};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Returns `true` if `s` is pure ASCII without `\r` (so every byte is one grapheme cluster).
#[inline]
fn is_simple_ascii(s: &str) -> bool {
    s.is_ascii() && !s.as_bytes().contains(&b'\r')
}

/// Returns `true` if `ch` is in the Thai Unicode block (`U+0E00..=U+0E7F`).
#[inline]
fn is_thai_char(ch: char) -> bool {
    ('\u{0E00}'..='\u{0E7F}').contains(&ch)
}

/// Returns `true` if `ch` is a Thai combining vowel, tone mark, or SARA AM (`ำ`).
#[inline]
fn is_thai_cluster_mark(ch: char) -> bool {
    matches!(ch, '\u{0E31}' | '\u{0E33}'..='\u{0E3A}' | '\u{0E47}'..='\u{0E4E}')
}

/// Returns `true` if `ch` is a Unicode Regional Indicator Symbol (`🇦`..=`🇿`).
#[inline]
fn is_regional_indicator(ch: char) -> bool {
    ('\u{1F1E6}'..='\u{1F1FF}').contains(&ch)
}

/// Returns `true` if `ch` is an Emoji Fitzpatrick skin-tone modifier.
#[inline]
fn is_skin_tone_modifier(ch: char) -> bool {
    ('\u{1F3FB}'..='\u{1F3FF}').contains(&ch)
}

/// Returns `true` if `ch` is a Unicode emoji or pictographic base symbol.
#[inline]
fn is_emoji_symbol(ch: char) -> bool {
    matches!(
        ch,
        '\u{2300}'..='\u{23FF}'
            | '\u{2600}'..='\u{27BF}'
            | '\u{2B00}'..='\u{2BFF}'
            | '\u{1F000}'..='\u{1FAFF}'
    )
}

/// Returns `true` if `grapheme` is a multi-codepoint emoji sequence whose terminal/grid
/// display width is 2 cells (ZWJ sequences, flags, skin-tone modifiers, VS16 emoji, keycaps).
fn is_wide_emoji_cluster(grapheme: &str) -> bool {
    let mut chars = grapheme.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    let Some(second) = chars.next() else {
        return false;
    };

    // Regional indicator flag pairs (e.g. `🇹🇭`, `🇺🇸`).
    if is_regional_indicator(first) && is_regional_indicator(second) {
        return true;
    }

    let mut has_zwj = false;
    let mut has_vs16 = false;
    let mut has_keycap = false;
    let mut has_skin_tone = false;
    let mut has_tag = false;
    let mut has_emoji_symbol = is_emoji_symbol(first);

    for ch in std::iter::once(second).chain(chars) {
        if ch == '\u{200D}' {
            has_zwj = true;
        } else if ch == '\u{FE0F}' {
            has_vs16 = true;
        } else if ch == '\u{20E3}' {
            has_keycap = true;
        } else if is_skin_tone_modifier(ch) {
            has_skin_tone = true;
        } else if ('\u{E0020}'..='\u{E007F}').contains(&ch) {
            has_tag = true;
        }
        if is_emoji_symbol(ch) {
            has_emoji_symbol = true;
        }
    }

    has_keycap
        || has_skin_tone
        || (first == '\u{1F3F4}' && has_tag)
        || (has_vs16 && !first.is_ascii())
        || (has_zwj && has_emoji_symbol)
}

/// Counts the number of extended grapheme clusters in `s`.
#[must_use]
pub fn grapheme_count(s: &str) -> usize {
    if is_simple_ascii(s) {
        return s.len();
    }
    UnicodeSegmentation::graphemes(s, true).count()
}

/// Returns the terminal/grid display cell width of a single grapheme cluster.
///
/// Correctly accounts for Thai combining vowels/tone marks (zero additional width over
/// their base consonant) and wide CJK / emoji clusters (width 2).
#[must_use]
pub fn grapheme_display_width(grapheme: &str) -> usize {
    if grapheme.is_empty() {
        return 0;
    }

    if grapheme.len() == 1 {
        let byte = grapheme.as_bytes()[0];
        return usize::from((0x20..=0x7E).contains(&byte));
    }

    if grapheme.bytes().all(|b| b < 0x20 || b == 0x7F) {
        return 0;
    }

    let mut chars = grapheme.chars();
    let Some(first) = chars.next() else {
        return 0;
    };

    // Thai clusters (e.g. `ก้`, `ผู้`, `น้ำ`, `ที่`): width equals the base character's width.
    if is_thai_char(first) && chars.all(is_thai_cluster_mark) {
        return UnicodeWidthChar::width(first).unwrap_or(0);
    }

    // Multi-codepoint emoji clusters (ZWJ families, skin-tone modifiers, flags, VS16, keycaps)
    // occupy 2 monospace grid cells.
    if is_wide_emoji_cluster(grapheme) {
        return 2;
    }

    UnicodeWidthStr::width(grapheme)
}

/// Converts a 0-based grapheme index within `s` into a UTF-8 byte offset.
///
/// Clamps to `s.len()` if `col_grapheme` is at or past the end of `s`.
#[must_use]
pub fn grapheme_to_byte_offset(s: &str, col_grapheme: usize) -> usize {
    if is_simple_ascii(s) {
        return col_grapheme.min(s.len());
    }
    if col_grapheme == 0 {
        return 0;
    }
    UnicodeSegmentation::grapheme_indices(s, true)
        .nth(col_grapheme)
        .map_or(s.len(), |(byte_idx, _)| byte_idx)
}

/// Converts a UTF-8 byte offset within `s` into the containing 0-based grapheme index.
///
/// Clamps to `grapheme_count(s)` if `byte_offset >= s.len()`.
#[must_use]
pub fn byte_offset_to_grapheme(s: &str, byte_offset: usize) -> usize {
    if is_simple_ascii(s) {
        return byte_offset.min(s.len());
    }
    if byte_offset >= s.len() {
        return grapheme_count(s);
    }
    for (grapheme_idx, (start, g)) in UnicodeSegmentation::grapheme_indices(s, true).enumerate() {
        if byte_offset < start + g.len() {
            return grapheme_idx;
        }
    }
    grapheme_count(s)
}

/// Moves `byte_offset` down to the nearest UTF-8 character boundary at or before `byte_offset`.
fn floor_char_boundary(s: &str, byte_offset: usize) -> usize {
    let mut idx = byte_offset.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

/// Moves `byte_offset` up to the nearest UTF-8 character boundary at or after `byte_offset`.
fn ceil_char_boundary(s: &str, byte_offset: usize) -> usize {
    let mut idx = byte_offset.min(s.len());
    while idx < s.len() && !s.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}

/// Returns the UTF-8 byte offset of the next grapheme boundary strictly after `byte_offset`.
#[must_use]
pub fn next_grapheme_boundary(s: &str, byte_offset: usize) -> usize {
    let bytes = s.as_bytes();
    if byte_offset >= bytes.len() {
        return bytes.len();
    }
    let start = floor_char_boundary(s, byte_offset);
    // O(1) fast path: an ASCII byte (other than '\r') followed by EOF or an ASCII byte cannot join
    // any combining/ZWJ/SpacingMark cluster under UAX #29.
    if bytes[start] < 0x80
        && bytes[start] != b'\r'
        && bytes.get(start + 1).is_none_or(|&next| next < 0x80)
    {
        return start + 1;
    }
    let mut cursor = GraphemeCursor::new(start, s.len(), true);
    cursor.next_boundary(s, 0).ok().flatten().unwrap_or(s.len())
}

/// Returns the UTF-8 byte offset of the previous grapheme boundary strictly before `byte_offset`.
#[must_use]
pub fn prev_grapheme_boundary(s: &str, byte_offset: usize) -> usize {
    let bytes = s.as_bytes();
    if byte_offset == 0 || bytes.is_empty() {
        return 0;
    }
    let start = ceil_char_boundary(s, byte_offset);
    // O(1) fast path: if `prev` and its immediate predecessor are plain ASCII (no '\r'/'\n' and no
    // non-ASCII Prepend/Extend neighbor), `start - 1` is an exact UAX #29 grapheme boundary.
    if start >= 1 {
        let prev = bytes[start - 1];
        let is_plain_prev = prev < 0x80 && prev != b'\r' && prev != b'\n';
        let is_safe_before = start == 1
            || (bytes[start - 2] < 0x80 && bytes[start - 2] != b'\r' && bytes[start - 2] != b'\n');
        let is_safe_at = bytes.get(start).is_none_or(|&b| b < 0x80);
        if is_plain_prev && is_safe_before && is_safe_at {
            return start - 1;
        }
    }
    let mut cursor = GraphemeCursor::new(start, s.len(), true);
    cursor.prev_boundary(s, 0).ok().flatten().unwrap_or(0)
}

/// Converts a 0-based grapheme index within `line` into a UTF-16 code-unit offset for LSP coordinates.
#[must_use]
pub fn utf16_offset_of_grapheme(line: &str, col_grapheme: usize) -> usize {
    if is_simple_ascii(line) {
        return col_grapheme.min(line.len());
    }
    let byte_end = grapheme_to_byte_offset(line, col_grapheme);
    line[..byte_end].encode_utf16().count()
}

/// Returns the display column of `col_grapheme` within `line`, expanding `\t` to `tabstop`.
#[must_use]
pub fn visual_col_of_grapheme(line: &str, col_grapheme: usize, tabstop: usize) -> usize {
    let tabstop = tabstop.max(1);
    if is_simple_ascii(line) {
        let limit = col_grapheme.min(line.len());
        let mut col = 0usize;
        for &b in &line.as_bytes()[..limit] {
            if b == b'\t' {
                col += tabstop - (col % tabstop);
            } else if (0x20..=0x7E).contains(&b) {
                col += 1;
            }
        }
        return col;
    }
    let mut col = 0;
    for (idx, g) in UnicodeSegmentation::graphemes(line, true).enumerate() {
        if idx == col_grapheme {
            break;
        }
        if g == "\t" {
            col += tabstop - (col % tabstop);
        } else {
            col += grapheme_display_width(g);
        }
    }
    col
}

/// Maps a target display column back to the closest 0-based grapheme index on `line`.
#[must_use]
pub fn grapheme_from_visual_col(line: &str, visual_col: usize, tabstop: usize) -> usize {
    if visual_col == 0 || line.is_empty() {
        return 0;
    }
    let tabstop = tabstop.max(1);
    if is_simple_ascii(line) {
        let mut col = 0usize;
        for (idx, &b) in line.as_bytes().iter().enumerate() {
            let width = if b == b'\t' {
                tabstop - (col % tabstop)
            } else if (0x20..=0x7E).contains(&b) {
                1
            } else {
                0
            };
            let next_col = col + width;
            if next_col > visual_col {
                return idx;
            }
            col = next_col;
        }
        return line.len();
    }
    let mut col = 0;
    let mut count = 0;
    for (idx, g) in UnicodeSegmentation::graphemes(line, true).enumerate() {
        let width = if g == "\t" {
            tabstop - (col % tabstop)
        } else {
            grapheme_display_width(g)
        };
        let next_col = col + width;
        if next_col > visual_col {
            return idx;
        }
        col = next_col;
        count = idx + 1;
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference_next_boundary(s: &str, byte_offset: usize) -> usize {
        if byte_offset >= s.len() {
            return s.len();
        }
        for (start, g) in UnicodeSegmentation::grapheme_indices(s, true) {
            let end = start + g.len();
            if end > byte_offset {
                return end;
            }
        }
        s.len()
    }

    fn reference_prev_boundary(s: &str, byte_offset: usize) -> usize {
        let mut prev = 0;
        for (start, _) in UnicodeSegmentation::grapheme_indices(s, true) {
            if start < byte_offset {
                prev = start;
            } else {
                break;
            }
        }
        prev
    }

    #[test]
    fn grapheme_count_ascii_thai_and_emoji() {
        assert_eq!(grapheme_count(""), 0);
        assert_eq!(grapheme_count("hello"), 5);
        assert_eq!(grapheme_count("a\r\nb"), 3);

        // Thai combining vowels and tone marks as single grapheme clusters.
        assert_eq!(grapheme_count("ก้"), 1);
        assert_eq!(grapheme_count("ผู้"), 1);
        assert_eq!(grapheme_count("น้ำ"), 1);
        assert_eq!(grapheme_count("ที่"), 1);
        assert_eq!(grapheme_count("สวัสดีครับ"), 7);

        // Multi-codepoint emoji clusters.
        assert_eq!(grapheme_count("👨‍👩‍👧‍👦"), 1);
        assert_eq!(grapheme_count("👍🏽"), 1);
        assert_eq!(grapheme_count("🇹🇭"), 1);
        assert_eq!(grapheme_count("❤️"), 1);
        assert_eq!(grapheme_count("#️⃣"), 1);
        assert_eq!(grapheme_count("🏳️‍🌈"), 1);
        assert_eq!(grapheme_count("🇹🇭🇺🇸"), 2);

        // Mixed ASCII + Thai + Emoji + CJK.
        assert_eq!(grapheme_count("aก้ผู้น้ำ👨‍👩‍👧‍👦👍🏽🇹🇭❤️中"), 9);
    }

    #[test]
    fn grapheme_display_width_all_categories() {
        assert_eq!(grapheme_display_width(""), 0);
        assert_eq!(grapheme_display_width("\t"), 0);
        assert_eq!(grapheme_display_width("\n"), 0);
        assert_eq!(grapheme_display_width("\r\n"), 0);
        assert_eq!(grapheme_display_width("a"), 1);
        assert_eq!(grapheme_display_width(" "), 1);
        assert_eq!(grapheme_display_width("e\u{0301}"), 1);
        assert_eq!(grapheme_display_width("a\u{200D}"), 1);

        // Thai clusters equal their base consonant width (1).
        for cluster in ["ก", "ก้", "ผู้", "น้ำ", "ที่", "วั", "ดี", "รั", "ก็", "ก์"]
        {
            assert_eq!(
                grapheme_display_width(cluster),
                1,
                "expected width 1 for Thai cluster {cluster:?}"
            );
        }
        assert_eq!(grapheme_display_width("\u{0E49}"), 0);

        // Wide CJK and multi-codepoint emoji clusters have display width 2.
        for wide in [
            "中",
            "日",
            "😀",
            "👨‍👩‍👧‍👦",
            "👩‍💻",
            "👍🏽",
            "🇹🇭",
            "❤️",
            "☀️",
            "#️⃣",
            "🏳️‍🌈",
            "🏴󠁧󠁢󠁥󠁮󠁧󠁿",
        ] {
            assert_eq!(
                grapheme_display_width(wide),
                2,
                "expected width 2 for wide cluster {wide:?}"
            );
        }
    }

    #[test]
    fn grapheme_byte_offset_conversions_and_clamping() {
        let s = "aก้ผู้👨‍👩‍👧‍👦b";
        let expected_offsets: Vec<usize> = UnicodeSegmentation::grapheme_indices(s, true)
            .map(|(i, _)| i)
            .collect();
        assert_eq!(expected_offsets.len(), 5);

        for (idx, &byte_off) in expected_offsets.iter().enumerate() {
            assert_eq!(grapheme_to_byte_offset(s, idx), byte_off);
            assert_eq!(byte_offset_to_grapheme(s, byte_off), idx);
        }
        // Clamping past end.
        assert_eq!(grapheme_to_byte_offset(s, 5), s.len());
        assert_eq!(grapheme_to_byte_offset(s, 99), s.len());
        assert_eq!(byte_offset_to_grapheme(s, s.len()), 5);
        assert_eq!(byte_offset_to_grapheme(s, s.len() + 50), 5);

        // Mid-grapheme and mid-UTF8-char byte offsets map to the containing grapheme index.
        let thai_start = expected_offsets[1];
        let thai_end = expected_offsets[2];
        for b in thai_start..thai_end {
            assert_eq!(byte_offset_to_grapheme(s, b), 1);
        }

        let emoji_start = expected_offsets[3];
        let emoji_end = expected_offsets[4];
        for b in emoji_start..emoji_end {
            assert_eq!(byte_offset_to_grapheme(s, b), 3);
        }

        // Empty string.
        assert_eq!(grapheme_to_byte_offset("", 0), 0);
        assert_eq!(grapheme_to_byte_offset("", 3), 0);
        assert_eq!(byte_offset_to_grapheme("", 0), 0);
        assert_eq!(byte_offset_to_grapheme("", 3), 0);
    }

    #[test]
    fn next_and_prev_grapheme_boundaries_match_reference_at_every_byte() {
        let samples = [
            "",
            "abc",
            "a\r\nb",
            "ก้ผู้น้ำที่สวัสดีครับ",
            "👨‍👩‍👧‍👦👍🏽🇹🇭🇹🇭❤️",
            "🇹🇭🇺🇸🇯🇵🇬🇧",
            "x\tก้👨‍👩‍👧‍👦y",
        ];

        for sample in samples {
            for offset in 0..=sample.len() + 2 {
                assert_eq!(
                    next_grapheme_boundary(sample, offset),
                    reference_next_boundary(sample, offset),
                    "next_grapheme_boundary mismatch on {sample:?} at offset {offset}"
                );
                assert_eq!(
                    prev_grapheme_boundary(sample, offset),
                    reference_prev_boundary(sample, offset),
                    "prev_grapheme_boundary mismatch on {sample:?} at offset {offset}"
                );
            }
        }
    }

    #[test]
    fn visual_col_and_tab_expansion() {
        let line = "ab\tcd\te";
        // Tabstop 4: 'a'(0), 'b'(1), '\t'(2..4), 'c'(4), 'd'(5), '\t'(6..8), 'e'(8), eol(9)
        assert_eq!(visual_col_of_grapheme(line, 0, 4), 0);
        assert_eq!(visual_col_of_grapheme(line, 1, 4), 1);
        assert_eq!(visual_col_of_grapheme(line, 2, 4), 2);
        assert_eq!(visual_col_of_grapheme(line, 3, 4), 4);
        assert_eq!(visual_col_of_grapheme(line, 4, 4), 5);
        assert_eq!(visual_col_of_grapheme(line, 5, 4), 6);
        assert_eq!(visual_col_of_grapheme(line, 6, 4), 8);
        assert_eq!(visual_col_of_grapheme(line, 7, 4), 9);
        assert_eq!(visual_col_of_grapheme(line, 99, 4), 9);

        // Reverse mapping, including cells inside a tab.
        assert_eq!(grapheme_from_visual_col(line, 0, 4), 0);
        assert_eq!(grapheme_from_visual_col(line, 1, 4), 1);
        assert_eq!(grapheme_from_visual_col(line, 2, 4), 2);
        assert_eq!(grapheme_from_visual_col(line, 3, 4), 2);
        assert_eq!(grapheme_from_visual_col(line, 4, 4), 3);
        assert_eq!(grapheme_from_visual_col(line, 5, 4), 4);
        assert_eq!(grapheme_from_visual_col(line, 6, 4), 5);
        assert_eq!(grapheme_from_visual_col(line, 7, 4), 5);
        assert_eq!(grapheme_from_visual_col(line, 8, 4), 6);
        assert_eq!(grapheme_from_visual_col(line, 9, 4), 7);
        assert_eq!(grapheme_from_visual_col(line, 50, 4), 7);

        // Tabstop 0 must be guarded via `.max(1)`.
        assert_eq!(visual_col_of_grapheme("\ta", 1, 0), 1);
        assert_eq!(grapheme_from_visual_col("\ta", 1, 0), 1);

        // Mixed Thai + wide emoji visual columns.
        let mixed = "ก้👨‍👩‍👧‍👦น้ำ🇹🇭a";
        // col 0: ก้ (w=1 -> [0,1))
        // col 1: 👨‍👩‍👧‍👦 (w=2 -> [1,3))
        // col 2: น้ำ (w=1 -> [3,4))
        // col 3: 🇹🇭 (w=2 -> [4,6))
        // col 4: a (w=1 -> [6,7))
        assert_eq!(visual_col_of_grapheme(mixed, 0, 4), 0);
        assert_eq!(visual_col_of_grapheme(mixed, 1, 4), 1);
        assert_eq!(visual_col_of_grapheme(mixed, 2, 4), 3);
        assert_eq!(visual_col_of_grapheme(mixed, 3, 4), 4);
        assert_eq!(visual_col_of_grapheme(mixed, 4, 4), 6);
        assert_eq!(visual_col_of_grapheme(mixed, 5, 4), 7);

        assert_eq!(grapheme_from_visual_col(mixed, 0, 4), 0);
        assert_eq!(grapheme_from_visual_col(mixed, 1, 4), 1);
        assert_eq!(grapheme_from_visual_col(mixed, 2, 4), 1);
        assert_eq!(grapheme_from_visual_col(mixed, 3, 4), 2);
        assert_eq!(grapheme_from_visual_col(mixed, 4, 4), 3);
        assert_eq!(grapheme_from_visual_col(mixed, 5, 4), 3);
        assert_eq!(grapheme_from_visual_col(mixed, 6, 4), 4);
        assert_eq!(grapheme_from_visual_col(mixed, 7, 4), 5);
    }

    #[test]
    fn utf16_offsets_and_unicode_prepend_match_reference() {
        let samples = ["\u{0600}ab", "a👍🏽b\r\nc", "ก้x👨‍👩‍👧‍👦y"];
        for sample in samples {
            for offset in 0..=sample.len() {
                assert_eq!(
                    next_grapheme_boundary(sample, offset),
                    reference_next_boundary(sample, offset),
                    "next boundary mismatch on {sample:?}@{offset}"
                );
                assert_eq!(
                    prev_grapheme_boundary(sample, offset),
                    reference_prev_boundary(sample, offset),
                    "prev boundary mismatch on {sample:?}@{offset}"
                );
            }
        }
        // Surrogate pair '👍' (2 UTF-16 units) + '🏽' (2 UTF-16 units) => 4 UTF-16 units.
        assert_eq!(utf16_offset_of_grapheme("a👍🏽b", 0), 0);
        assert_eq!(utf16_offset_of_grapheme("a👍🏽b", 1), 1);
        assert_eq!(utf16_offset_of_grapheme("a👍🏽b", 2), 5);
        assert_eq!(utf16_offset_of_grapheme("a👍🏽b", 3), 6);
    }
}
