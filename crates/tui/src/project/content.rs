//! Bounded text reading, binary detection, literal matching, and line preview formatting.

use std::{
    fs::{self, File},
    io::Read,
    path::Path,
};

/// Number of initial bytes inspected for binary control-character heuristics.
const BINARY_SNIFF_BYTES: usize = 8192;

/// Literal substring matcher with smart-case behavior.
///
/// Queries containing any uppercase character match case-sensitively; all-lowercase queries
/// match case-insensitively. All regex metacharacters are treated literally.
pub(crate) struct LiteralMatcher<'a> {
    query: &'a str,
    case_sensitive: bool,
    ascii_query: bool,
    lower_query: String,
}

impl<'a> LiteralMatcher<'a> {
    pub(crate) fn new(query: &'a str) -> Self {
        let case_sensitive = query.chars().any(char::is_uppercase);
        let ascii_query = query.is_ascii();
        let lower_query = if case_sensitive || ascii_query {
            String::new()
        } else {
            query.to_lowercase()
        };
        Self {
            query,
            case_sensitive,
            ascii_query,
            lower_query,
        }
    }

    /// Returns the approximate byte offset of the first literal match within `line`.
    pub(crate) fn find_in_line(&self, line: &str) -> Option<usize> {
        if self.query.is_empty() || line.is_empty() {
            return None;
        }
        if self.case_sensitive {
            return line.find(self.query);
        }
        if self.ascii_query {
            let needle = self.query.as_bytes();
            return line
                .as_bytes()
                .windows(needle.len())
                .position(|window| window.eq_ignore_ascii_case(needle));
        }
        line.to_lowercase().find(&self.lower_query)
    }
}

/// Reads a regular UTF-8 text file up to `max_bytes`, returning `None` for non-regular files,
/// empty files, oversized files, binary files, or unreadable paths.
pub(crate) fn read_text_file(path: &Path, max_bytes: u64) -> Option<String> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > max_bytes {
        return None;
    }

    let file = File::open(path).ok()?;
    let capacity = usize::try_from(meta.len().min(max_bytes)).unwrap_or(0);
    let mut buf = Vec::with_capacity(capacity);
    let read_limit = max_bytes.saturating_add(1);
    file.take(read_limit).read_to_end(&mut buf).ok()?;

    if buf.is_empty() || (buf.len() as u64) > max_bytes {
        return None;
    }
    if is_binary_bytes(&buf) {
        return None;
    }

    String::from_utf8(buf).ok()
}

/// Detects binary content via NUL bytes or excessive non-text control characters.
pub(crate) fn is_binary_bytes(bytes: &[u8]) -> bool {
    if bytes.contains(&0) {
        return true;
    }

    let sample_len = bytes.len().min(BINARY_SNIFF_BYTES);
    let sample = &bytes[..sample_len];
    let mut suspicious = 0usize;
    for &b in sample {
        let is_suspicious =
            (b < 0x20 && !matches!(b, b'\t' | b'\n' | b'\r' | 0x0c | 0x1b)) || b == 0x7f;
        if is_suspicious {
            suspicious += 1;
        }
    }
    // Reject if >10% of the sniffed prefix consists of raw control bytes.
    suspicious.saturating_mul(10) > sample_len
}

/// Formats a single matched line for picker display, sanitizing control characters and keeping
/// the match visible when truncating very long lines.
pub(crate) fn format_line_preview(line: &str, match_byte: usize, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }

    let trimmed_start = line.trim_start();
    let leading_bytes = line.len().saturating_sub(trimmed_start.len());
    let trimmed = trimmed_start.trim_end();
    let adjusted_byte = match_byte.saturating_sub(leading_bytes).min(trimmed.len());

    let mut sanitized = Vec::new();
    let mut match_char_idx = 0usize;
    let mut found_match_idx = false;

    for (byte_idx, ch) in trimmed.char_indices() {
        if !found_match_idx && byte_idx >= adjusted_byte {
            match_char_idx = sanitized.len();
            found_match_idx = true;
        }
        sanitized.push(if ch.is_control() { ' ' } else { ch });
    }
    if !found_match_idx {
        match_char_idx = sanitized.len().saturating_sub(1);
    }

    let total = sanitized.len();
    if total <= max_chars {
        return sanitized.into_iter().collect();
    }

    if max_chars <= 3 {
        return sanitized.into_iter().take(max_chars).collect();
    }

    if match_char_idx.saturating_add(16) < max_chars {
        let mut out: String = sanitized.into_iter().take(max_chars - 1).collect();
        out.push('…');
        return out;
    }

    let window = max_chars - 2;
    let start = match_char_idx
        .saturating_sub(window / 3)
        .min(total.saturating_sub(window));
    let end = (start + window).min(total);

    let mut out = String::with_capacity(max_chars);
    if start > 0 {
        out.push('…');
    }
    for &ch in &sanitized[start..end] {
        out.push(ch);
    }
    if end < total {
        out.push('…');
    }
    out
}
