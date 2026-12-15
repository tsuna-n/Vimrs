//! Bounded text reading, binary detection, literal matching, and line preview formatting.

use std::{
    fs::{self, File},
    io::Read,
    path::Path,
};
use unicode_segmentation::UnicodeSegmentation;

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

    /// Returns `(byte_start, byte_len)` of the first literal match within `line`.
    pub(crate) fn find_in_line(&self, line: &str) -> Option<(usize, usize)> {
        if self.query.is_empty() || line.is_empty() {
            return None;
        }
        if self.case_sensitive {
            return line.find(self.query).map(|start| (start, self.query.len()));
        }
        if self.ascii_query {
            let needle = self.query.as_bytes();
            return line
                .as_bytes()
                .windows(needle.len())
                .position(|window| window.eq_ignore_ascii_case(needle))
                .map(|start| (start, needle.len()));
        }
        let mut lower_line = String::with_capacity(line.len());
        let mut byte_map: Vec<(usize, usize)> = Vec::with_capacity(line.len());
        for (orig_byte, ch) in line.char_indices() {
            let lower_start = lower_line.len();
            for lc in ch.to_lowercase() {
                lower_line.push(lc);
            }
            byte_map.push((lower_start, orig_byte));
        }
        let lower_start = lower_line.find(&self.lower_query)?;
        let lower_end = lower_start.saturating_add(self.lower_query.len());
        let orig_start = byte_map
            .partition_point(|&(lb, _)| lb <= lower_start)
            .checked_sub(1)
            .map_or(0, |idx| byte_map[idx].1);
        let orig_end = if lower_end >= lower_line.len() {
            line.len()
        } else {
            let idx = byte_map.partition_point(|&(lb, _)| lb < lower_end);
            byte_map.get(idx).map_or(line.len(), |&(_, ob)| ob)
        };
        Some((orig_start, orig_end.saturating_sub(orig_start)))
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
/// the match visible without splitting Unicode/Thai grapheme clusters when truncating long lines.
pub(crate) fn format_line_preview(
    line: &str,
    match_byte: usize,
    match_len: usize,
    max_chars: usize,
) -> String {
    if max_chars == 0 {
        return String::new();
    }

    let trimmed_start = line.trim_start();
    let leading_bytes = line.len().saturating_sub(trimmed_start.len());
    let trimmed = trimmed_start.trim_end();
    let adjusted_start = match_byte.saturating_sub(leading_bytes).min(trimmed.len());
    let adjusted_end = match_byte
        .saturating_add(match_len)
        .saturating_sub(leading_bytes)
        .min(trimmed.len())
        .max(adjusted_start);

    struct Cluster {
        text: String,
        char_len: usize,
    }

    let mut clusters: Vec<Cluster> = Vec::new();
    let mut total_chars = 0usize;
    let mut match_start_idx: Option<usize> = None;
    let mut match_end_idx: Option<usize> = None;

    for (byte_idx, grapheme) in trimmed.grapheme_indices(true) {
        let cluster_idx = clusters.len();
        let grapheme_end = byte_idx.saturating_add(grapheme.len());
        if match_start_idx.is_none() && grapheme_end > adjusted_start {
            match_start_idx = Some(cluster_idx);
        }
        if adjusted_end > adjusted_start && byte_idx < adjusted_end {
            match_end_idx = Some(cluster_idx.saturating_add(1));
        }

        let sanitized: String = grapheme
            .chars()
            .map(|ch| if ch.is_control() { ' ' } else { ch })
            .collect();
        let char_len = sanitized.chars().count();
        total_chars = total_chars.saturating_add(char_len);
        clusters.push(Cluster {
            text: sanitized,
            char_len,
        });
    }

    if total_chars <= max_chars {
        let mut out = String::with_capacity(trimmed.len());
        for cluster in &clusters {
            out.push_str(&cluster.text);
        }
        return out;
    }

    if max_chars <= 3 {
        let mut out = String::new();
        let mut used = 0usize;
        for cluster in &clusters {
            if used.saturating_add(cluster.char_len) > max_chars {
                break;
            }
            out.push_str(&cluster.text);
            used = used.saturating_add(cluster.char_len);
        }
        if out.is_empty() {
            if let Some(first) = clusters.first() {
                out.extend(first.text.chars().take(max_chars));
            }
        }
        return out;
    }

    let match_start = match_start_idx.unwrap_or_else(|| clusters.len().saturating_sub(1));
    let match_end = match_end_idx
        .unwrap_or_else(|| match_start.saturating_add(1).min(clusters.len()))
        .min(clusters.len());

    let chars_through_match: usize = clusters[..match_end].iter().map(|c| c.char_len).sum();
    if chars_through_match < max_chars {
        let budget = max_chars - 1;
        let mut out = String::new();
        let mut used = 0usize;
        for cluster in &clusters {
            if used.saturating_add(cluster.char_len) > budget {
                break;
            }
            out.push_str(&cluster.text);
            used = used.saturating_add(cluster.char_len);
        }
        out.push('…');
        return out;
    }

    let window_budget = max_chars - 2;
    let mut start = match_start;
    let mut end = match_start;
    let mut used = 0usize;

    // 1. Fit as much of the matched span as possible within `window_budget`.
    while end < match_end && used.saturating_add(clusters[end].char_len) <= window_budget {
        used = used.saturating_add(clusters[end].char_len);
        end += 1;
    }

    // 2. Add up to a third of the remaining budget as leading context before the match.
    let lead_target = (window_budget.saturating_sub(used)) / 3;
    let mut lead_used = 0usize;
    while start > 0 {
        let prev_len = clusters[start - 1].char_len;
        if lead_used.saturating_add(prev_len) > lead_target
            || used.saturating_add(prev_len) > window_budget
        {
            break;
        }
        start -= 1;
        lead_used = lead_used.saturating_add(prev_len);
        used = used.saturating_add(prev_len);
    }

    // 3. Fill trailing context after the match.
    while end < clusters.len() && used.saturating_add(clusters[end].char_len) <= window_budget {
        used = used.saturating_add(clusters[end].char_len);
        end += 1;
    }

    // 4. If we reached the end of the line with spare budget, pull in more leading context.
    while start > 0 && used.saturating_add(clusters[start - 1].char_len) <= window_budget {
        start -= 1;
        used = used.saturating_add(clusters[start].char_len);
    }

    let mut out = String::with_capacity(max_chars);
    if start > 0 {
        out.push('…');
    }
    for cluster in &clusters[start..end] {
        out.push_str(&cluster.text);
    }
    if end < clusters.len() {
        out.push('…');
    }
    out
}
