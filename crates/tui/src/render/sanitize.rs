//! Control-character sanitization and terminal-safe grapheme rendering utilities.
//!
//! Ensures no C0/C1 control characters, escape sequences, line separators, or bidi
//! overrides are ever written raw into terminal cells, while preserving Thai combining
//! clusters, CJK wide glyphs, and emoji sequences with accurate cell widths.

use std::borrow::Cow;

use ratatui::buffer::Buffer;
use ratatui::style::Style;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Returns `true` for any control, line-separator, or bidi-override character that
/// could corrupt terminal state or spoof display layout if written raw.
#[must_use]
pub(super) const fn is_unsafe_terminal_char(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch,
            '\u{2028}'
                | '\u{2029}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
        )
}

/// Maps an unsafe control character to a safe printable representation (Vim caret notation
/// for ASCII C0/DEL, `` for C1 and Unicode control/bidi characters).
#[must_use]
pub(super) const fn control_replacement(ch: char) -> &'static str {
    match ch as u32 {
        0x00 => "^@",
        0x01 => "^A",
        0x02 => "^B",
        0x03 => "^C",
        0x04 => "^D",
        0x05 => "^E",
        0x06 => "^F",
        0x07 => "^G",
        0x08 => "^H",
        0x09 => "^I",
        0x0A => "^J",
        0x0B => "^K",
        0x0C => "^L",
        0x0D => "^M",
        0x0E => "^N",
        0x0F => "^O",
        0x10 => "^P",
        0x11 => "^Q",
        0x12 => "^R",
        0x13 => "^S",
        0x14 => "^T",
        0x15 => "^U",
        0x16 => "^V",
        0x17 => "^W",
        0x18 => "^X",
        0x19 => "^Y",
        0x1A => "^Z",
        0x1B => "^[",
        0x1C => "^\\",
        0x1D => "^]",
        0x1E => "^^",
        0x1F => "^_",
        0x7F => "^?",
        _ => "\u{FFFD}",
    }
}

/// Sanitizes an arbitrary string for single-line UI surfaces (statusline, messages,
/// filenames, command line, overlay title/query/rows).
///
/// Replaces `\t`, `\r`, `\n` with a single space and all other control / bidi-override
/// characters with safe printable notation (`^[`, `^G`, ``, etc.).
#[must_use]
pub(super) fn sanitize_inline(input: &str) -> Cow<'_, str> {
    if !input.chars().any(is_unsafe_terminal_char) {
        return Cow::Borrowed(input);
    }
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\t' | '\n' | '\r' => out.push(' '),
            c if is_unsafe_terminal_char(c) => out.push_str(control_replacement(c)),
            c => out.push(c),
        }
    }
    Cow::Owned(out)
}

/// Sanitizes a single non-tab buffer grapheme cluster into a safe printable string.
#[must_use]
pub(super) fn sanitize_buffer_grapheme(grapheme: &str) -> Cow<'_, str> {
    if !grapheme.chars().any(is_unsafe_terminal_char) {
        return Cow::Borrowed(grapheme);
    }
    let mut out = String::with_capacity(grapheme.len() + 2);
    for ch in grapheme.chars() {
        if is_unsafe_terminal_char(ch) {
            out.push_str(control_replacement(ch));
        } else {
            out.push(ch);
        }
    }
    Cow::Owned(out)
}

/// Returns the terminal cell width ratatui will advance for a sanitized grapheme cluster.
///
/// Matches `unicode_width::UnicodeWidthStr::width` used internally by `ratatui::buffer::Buffer::diff`
/// so column tracking and cursor placement stay synchronized with terminal output.
#[must_use]
pub(super) fn terminal_grapheme_width(grapheme: &str) -> usize {
    UnicodeWidthStr::width(grapheme)
}

/// Computes the terminal display width of a sanitized string by summing grapheme cell widths.
#[must_use]
pub(super) fn sanitized_display_width(s: &str) -> usize {
    let clean = sanitize_inline(s);
    clean
        .graphemes(true)
        .map(|g| {
            let w = terminal_grapheme_width(g);
            if w == 0 {
                0
            } else {
                w
            }
        })
        .sum()
}

/// Writes a single already-sanitized grapheme into `buf` at `(x, y)` if it fits within `x_end`.
///
/// Clears continuation cells for wide (width >= 2) graphemes with matching `style` so
/// stale characters never bleed through. Returns the new `x` coordinate after writing,
/// or `None` if the grapheme does not fit before `x_end`.
pub(super) fn put_grapheme(
    buf: &mut Buffer,
    x: u16,
    y: u16,
    x_end: u16,
    grapheme: &str,
    style: Style,
) -> Option<u16> {
    let w = terminal_grapheme_width(grapheme);
    if w == 0 {
        // Standalone zero-width combining mark (no base char): skip to prevent cursor drift.
        return Some(x);
    }
    let width_u16 = u16::try_from(w).unwrap_or(u16::MAX);
    if x.saturating_add(width_u16) > x_end {
        return None;
    }

    // If a control grapheme expanded into multiple ASCII chars (e.g. `^[`), write each
    // 1-cell char individually so ratatui never stores two graphemes in one cell.
    if grapheme.is_ascii() && grapheme.len() > 1 {
        let mut cx = x;
        for byte in grapheme.as_bytes() {
            if cx >= x_end {
                break;
            }
            if let Some(cell) = buf.cell_mut((cx, y)) {
                let s = [*byte];
                if let Ok(ch_str) = std::str::from_utf8(&s) {
                    cell.set_symbol(ch_str).set_style(style);
                }
            }
            cx = cx.saturating_add(1);
        }
        return Some(cx);
    }

    if let Some(cell) = buf.cell_mut((x, y)) {
        cell.set_symbol(grapheme).set_style(style);
    }
    // Clear continuation cells for wide glyphs (CJK, emoji, etc.) with matching style.
    for offset in 1..width_u16 {
        if let Some(cell) = buf.cell_mut((x.saturating_add(offset), y)) {
            cell.set_symbol(" ").set_style(style);
        }
    }

    Some(x.saturating_add(width_u16))
}

/// Writes a sanitized inline string into row `y` across `[x_start, x_end)`, truncating
/// cleanly with `…` if the text exceeds available width. Returns the final `x` coordinate.
pub(super) fn write_sanitized_truncated(
    buf: &mut Buffer,
    y: u16,
    x_start: u16,
    x_end: u16,
    text: &str,
    style: Style,
) -> u16 {
    if x_start >= x_end {
        return x_start;
    }
    let max_cols = usize::from(x_end.saturating_sub(x_start));
    let clean = sanitize_inline(text);

    // Fast path: check if entire string fits without ellipsis.
    let total_w: usize = clean.graphemes(true).map(terminal_grapheme_width).sum();
    if total_w <= max_cols {
        let mut cx = x_start;
        for g in clean.graphemes(true) {
            let Some(next_x) = put_grapheme(buf, cx, y, x_end, g, style) else {
                break;
            };
            cx = next_x;
        }
        return cx;
    }

    // Overflow: reserve 1 cell for `…` if we have at least 1 column.
    let body_limit = x_end.saturating_sub(1);
    let mut cx = x_start;
    for g in clean.graphemes(true) {
        let Some(next_x) = put_grapheme(buf, cx, y, body_limit, g, style) else {
            break;
        };
        cx = next_x;
    }
    if cx < x_end {
        if let Some(cell) = buf.cell_mut((cx, y)) {
            cell.set_symbol("…").set_style(style);
        }
        cx = cx.saturating_add(1);
    }
    cx
}

/// Writes a sanitized inline string without ellipsis, clipping cleanly at `x_end`.
/// Returns the final `x` coordinate.
pub(super) fn write_sanitized_clipped(
    buf: &mut Buffer,
    y: u16,
    x_start: u16,
    x_end: u16,
    text: &str,
    style: Style,
) -> u16 {
    if x_start >= x_end {
        return x_start;
    }
    let clean = sanitize_inline(text);
    let mut cx = x_start;
    for g in clean.graphemes(true) {
        let Some(next_x) = put_grapheme(buf, cx, y, x_end, g, style) else {
            break;
        };
        cx = next_x;
    }
    cx
}

/// Fills a single row span `[x_start, x_end)` on row `y` with spaces using `style`.
pub(super) fn fill_row(buf: &mut Buffer, y: u16, x_start: u16, x_end: u16, style: Style) {
    for x in x_start..x_end {
        if let Some(cell) = buf.cell_mut((x, y)) {
            cell.set_symbol(" ").set_style(style);
        }
    }
}
