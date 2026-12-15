//! Project file finder and literal content search for the terminal IDE.

mod content;
mod fuzzy;

#[cfg(test)]
mod tests;

use ignore::WalkBuilder;
use std::{
    cmp::Reverse,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

/// Default maximum number of hits returned by [`search`].
const MAX_RESULTS: usize = 200;

/// Default maximum number of files inspected in a single search pass.
const MAX_SCANNED_FILES: usize = 20_000;

/// Default maximum file size (in bytes) eligible for literal content search (1 MiB).
const MAX_FILE_BYTES: u64 = 1024 * 1024;

/// Maximum directory nesting depth traversed while walking a project tree.
const MAX_WALK_DEPTH: usize = 64;

/// Maximum character width of a line preview in content search labels.
const MAX_PREVIEW_CHARS: usize = 160;

/// A single project file or content search match.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Hit {
    /// Absolute path to the matched file.
    pub(crate) path: PathBuf,
    /// Zero-based line number within the file (`0` for file-only hits).
    pub(crate) line: usize,
    /// Human-readable display row shown in the terminal picker.
    pub(crate) label: String,
}

#[derive(Debug, Clone, Copy)]
struct SearchLimits {
    max_results: usize,
    max_scanned_files: usize,
    max_file_bytes: u64,
    max_preview_chars: usize,
}

impl Default for SearchLimits {
    fn default() -> Self {
        Self {
            max_results: MAX_RESULTS,
            max_scanned_files: MAX_SCANNED_FILES,
            max_file_bytes: MAX_FILE_BYTES,
            max_preview_chars: MAX_PREVIEW_CHARS,
        }
    }
}

/// Searches `root` either by fuzzy relative file path (`content == false`) or by literal file
/// content (`content == true`), honoring ignore files and stopping promptly when `cancelled`
/// becomes `true`.
pub(crate) fn search(root: &Path, query: &str, content: bool, cancelled: &AtomicBool) -> Vec<Hit> {
    search_with_limits(root, query, content, cancelled, SearchLimits::default())
}

fn search_with_limits(
    root: &Path,
    query: &str,
    content_mode: bool,
    cancelled: &AtomicBool,
    limits: SearchLimits,
) -> Vec<Hit> {
    if cancelled.load(Ordering::Relaxed) || limits.max_results == 0 || !root.is_dir() {
        return Vec::new();
    }

    let abs_root = absolute_path(root);
    if content_mode {
        search_content(&abs_root, query, cancelled, limits)
    } else {
        search_files(&abs_root, query, cancelled, limits)
    }
}

fn build_walker(abs_root: &Path) -> ignore::Walk {
    let mut builder = WalkBuilder::new(abs_root);
    builder
        .hidden(false)
        .ignore(true)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .parents(true)
        .require_git(false)
        .follow_links(false)
        .max_depth(Some(MAX_WALK_DEPTH))
        .sort_by_file_path(Ord::cmp)
        .filter_entry(|entry| {
            if entry.depth() == 0 {
                return true;
            }
            entry.file_name() != ".git"
        });
    builder.build()
}

fn search_files(
    abs_root: &Path,
    query: &str,
    cancelled: &AtomicBool,
    limits: SearchLimits,
) -> Vec<Hit> {
    if query.is_empty() {
        let mut hits = Vec::new();
        for entry in build_walker(abs_root) {
            if cancelled.load(Ordering::Relaxed) {
                return Vec::new();
            }
            let Ok(dent) = entry else {
                continue;
            };
            if dent.depth() == 0 || !dent.file_type().is_some_and(|ft| ft.is_file()) {
                continue;
            }
            let path = absolute_path(dent.path());
            let label = sanitize_path_label(&relative_display_path(abs_root, &path));
            hits.push(Hit {
                path,
                line: 0,
                label,
            });
            if hits.len() >= limits.max_results {
                break;
            }
        }
        return hits;
    }

    let mut scored: Vec<(i32, usize, Hit)> = Vec::new();
    let mut scanned = 0usize;

    for entry in build_walker(abs_root) {
        if cancelled.load(Ordering::Relaxed) {
            return Vec::new();
        }
        let Ok(dent) = entry else {
            continue;
        };
        if dent.depth() == 0 || !dent.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        scanned += 1;
        if scanned > limits.max_scanned_files {
            break;
        }

        let path = absolute_path(dent.path());
        let rel = relative_display_path(abs_root, &path);
        if let Some(score) = fuzzy::fuzzy_score(query, &rel) {
            let label = sanitize_path_label(&rel);
            let char_len = label.chars().count();
            scored.push((
                score,
                char_len,
                Hit {
                    path,
                    line: 0,
                    label,
                },
            ));
        }
    }

    if cancelled.load(Ordering::Relaxed) {
        return Vec::new();
    }

    scored.sort_by(|a, b| {
        Reverse(a.0)
            .cmp(&Reverse(b.0))
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.label.cmp(&b.2.label))
    });
    scored.truncate(limits.max_results);
    scored.into_iter().map(|(_, _, hit)| hit).collect()
}

fn search_content(
    abs_root: &Path,
    query: &str,
    cancelled: &AtomicBool,
    limits: SearchLimits,
) -> Vec<Hit> {
    if query.is_empty() {
        return Vec::new();
    }

    let matcher = content::LiteralMatcher::new(query);
    let mut hits = Vec::new();
    let mut scanned = 0usize;

    for entry in build_walker(abs_root) {
        if cancelled.load(Ordering::Relaxed) {
            return Vec::new();
        }
        let Ok(dent) = entry else {
            continue;
        };
        if dent.depth() == 0 || !dent.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        scanned += 1;
        if scanned > limits.max_scanned_files {
            break;
        }

        let path = absolute_path(dent.path());
        let Some(text) = content::read_text_file(&path, limits.max_file_bytes) else {
            continue;
        };

        let rel_label = sanitize_path_label(&relative_display_path(abs_root, &path));
        for (line_idx, raw_line) in text.lines().enumerate() {
            if line_idx & 0xff == 0 && cancelled.load(Ordering::Relaxed) {
                return Vec::new();
            }
            let line = if line_idx == 0 {
                raw_line.strip_prefix('\u{feff}').unwrap_or(raw_line)
            } else {
                raw_line
            };
            if let Some((match_byte, match_len)) = matcher.find_in_line(line) {
                let preview = content::format_line_preview(
                    line,
                    match_byte,
                    match_len,
                    limits.max_preview_chars,
                );
                let label = format!("{rel_label}:{}: {preview}", line_idx + 1);
                hits.push(Hit {
                    path: path.clone(),
                    line: line_idx,
                    label,
                });
                if hits.len() >= limits.max_results {
                    return hits;
                }
            }
        }
    }

    hits
}

fn absolute_path(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

fn relative_display_path(abs_root: &Path, abs_path: &Path) -> String {
    let rel = abs_path.strip_prefix(abs_root).unwrap_or(abs_path);
    let text = rel.to_string_lossy();
    if std::path::MAIN_SEPARATOR == '/' {
        text.into_owned()
    } else {
        text.replace(std::path::MAIN_SEPARATOR, "/")
    }
}

fn sanitize_path_label(path: &str) -> String {
    path.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}
