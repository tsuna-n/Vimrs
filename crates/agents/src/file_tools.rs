//! Security-guarded AI file tools (`read_file`, `grep_search`, `@file` expansion) and
//! crash-safe atomic file writes.
//!
//! All read/search operations:
//! - Enforce [`SecurityPolicy`] BEFORE opening any file (blocking `.env*`, `*.pem`, `*.key`,
//!   `*secret*`, `*credential*`, `.git/config`, SSH keys, and symlinks pointing to them unless
//!   explicitly whitelisted in project config).
//! - Use streaming [`BufReader`] line-range reads rather than loading entire large files into RAM.
//! - Scrub accidental inline secrets via [`SecretRedactor`] and cap outputs to
//!   [`MAX_TOOL_OUTPUT_BYTES`] (8 KiB).

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use ignore::WalkBuilder;
use regex::RegexBuilder;
use serde::{Deserialize, Serialize};
use vimrs_config::{SecretRedactor, SecurityPolicy};

use crate::bounds::{truncate_with_head_tail_summary, MAX_TOOL_OUTPUT_BYTES};
use crate::error::AgentsError;
use crate::staged_diff::StagedDiffStore;

/// Maximum number of lines returned in a single `read_file` call.
pub const MAX_READ_LINES_PER_CALL: usize = 500;

/// Default maximum directory traversal depth for `list_directory`.
pub const DEFAULT_LIST_DIR_DEPTH: usize = 3;

/// Hard maximum directory traversal depth for `list_directory`.
pub const MAX_LIST_DIR_DEPTH: usize = 8;

/// Default maximum entries returned by `list_directory`.
pub const DEFAULT_LIST_DIR_ENTRIES: usize = 200;

/// Hard cap on entries returned by `list_directory`.
pub const MAX_LIST_DIR_ENTRIES: usize = 500;

/// Default maximum match count returned by `grep_search`.
pub const MAX_GREP_MATCHES_DEFAULT: usize = 50;

/// Hard cap on match count returned by `grep_search`.
pub const MAX_GREP_MATCHES_HARD_CAP: usize = 200;

/// Maximum number of files visited in one `grep_search` walk to bound latency.
pub const MAX_GREP_FILES_SCANNED: usize = 4_000;

/// Maximum individual file size inspected by `grep_search` (2 MiB).
pub const MAX_GREP_FILE_BYTES: u64 = 2 * 1024 * 1024;

/// Maximum per-file payload attached by a single `@file:<path>` reference (4 KiB).
pub const MAX_AT_FILE_ATTACH_BYTES: usize = 4 * 1024;

/// Maximum `@file:<path>` references expanded per prompt.
pub const MAX_AT_FILES_PER_PROMPT: usize = 8;

static ATOMIC_TMP_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Result returned by [`safe_read_file_lines`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadFileResult {
    /// Workspace-relative display path.
    pub path: String,
    /// 1-based inclusive start line returned.
    pub start_line: usize,
    /// 1-based inclusive end line returned (0 when file is empty).
    pub end_line: usize,
    /// Total lines observed up to the scan stopping point.
    pub total_lines_scanned: usize,
    /// `true` if output was truncated by line cap or byte budget.
    pub truncated: bool,
    /// Number of secret patterns masked by [`SecretRedactor`].
    pub redactions: usize,
    /// Streaming-read, bounded, and redacted file snippet.
    pub content: String,
}

/// Single matching line returned by [`safe_grep_search`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrepMatch {
    /// Workspace-relative file path.
    pub path: String,
    /// 1-based matching line number.
    pub line_number: usize,
    /// Bounded, redacted line text.
    pub line: String,
}

/// Single entry returned by [`safe_list_directory`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirEntryInfo {
    /// Workspace-relative POSIX-normalized path.
    pub path: String,
    /// `true` for directories, `false` for files.
    pub is_dir: bool,
    /// File size in bytes (`None` for directories).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
}

/// Bounded `.gitignore`-aware directory listing returned by [`safe_list_directory`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListDirectoryResult {
    /// Workspace-relative root directory listed.
    pub root: String,
    /// Ordered entries respecting `.gitignore` and excluding sensitive files.
    pub entries: Vec<DirEntryInfo>,
    /// Number of sensitive files skipped due to [`SecurityPolicy`].
    pub sensitive_entries_skipped: usize,
    /// `true` if output was truncated at `max_entries`.
    pub truncated: bool,
}

/// Result returned by [`safe_grep_search`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrepSearchResult {
    /// Original regex pattern searched.
    pub pattern: String,
    /// Bounded matching lines from non-sensitive files.
    pub matches: Vec<GrepMatch>,
    /// Number of non-sensitive files scanned.
    pub files_scanned: usize,
    /// Number of sensitive files skipped due to [`SecurityPolicy`].
    pub sensitive_files_skipped: usize,
    /// `true` if search stopped early due to match, file, or byte budget limits.
    pub truncated: bool,
    /// Number of secret patterns redacted across returned match lines.
    pub redactions: usize,
}

/// Outcome of expanding `@file:<path>` references inside a user prompt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AtFileExpansion {
    /// Final prompt text with allowed `@file` excerpts appended and blocked notices attached.
    pub expanded_prompt: String,
    /// Paths whose excerpts were attached.
    pub included_files: Vec<String>,
    /// Sensitive paths blocked by [`SecurityPolicy`] as `(raw_path, reason)`.
    pub blocked_files: Vec<(String, String)>,
    /// Referenced paths that did not exist on disk.
    pub missing_files: Vec<String>,
    /// Total inline secret patterns redacted across attached file excerpts.
    pub redactions: usize,
}

/// Maximum symlink indirections followed while resolving a workspace path.
const MAX_SYMLINK_DEPTH: usize = 40;

/// Resolves `raw_path` (relative or absolute) strictly inside canonical `workspace_root`,
/// rejecting NUL bytes, `..` escapes, out-of-workspace absolute paths, and symlinks (existing
/// or dangling) that resolve outside `workspace_root`.
///
/// # Errors
///
/// Returns [`AgentsError::Config`] on empty paths, [`AgentsError::PermissionDenied`] on any
/// workspace escape or unsafe symlink, or [`AgentsError::Io`] on filesystem errors.
pub fn resolve_workspace_path(workspace_root: &Path, raw_path: &str) -> Result<PathBuf, AgentsError> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return Err(AgentsError::Config("file path must not be empty".to_owned()));
    }
    if trimmed.contains('\0') {
        return Err(AgentsError::PermissionDenied(
            "file path contains NUL byte".to_owned(),
        ));
    }

    let canonical_root = canonicalize_workspace_root(workspace_root)?;
    resolve_path_contained(&canonical_root, Path::new(trimmed))
}

fn canonicalize_workspace_root(workspace_root: &Path) -> Result<PathBuf, AgentsError> {
    fs::canonicalize(workspace_root).map_err(|err| {
        AgentsError::PermissionDenied(format!(
            "workspace root '{}' cannot be canonicalized: {err}",
            workspace_root.display()
        ))
    })
}

fn resolve_path_contained(
    canonical_root: &Path,
    candidate: &Path,
) -> Result<PathBuf, AgentsError> {
    if candidate.as_os_str().to_string_lossy().contains('\0') {
        return Err(AgentsError::PermissionDenied(
            "file path contains NUL byte".to_owned(),
        ));
    }
    let resolved = resolve_with_symlinks_and_tail(canonical_root, candidate, 0)?;
    if !resolved.starts_with(canonical_root) {
        return Err(AgentsError::PermissionDenied(format!(
            "path '{}' escapes workspace root '{}'",
            candidate.display(),
            canonical_root.display()
        )));
    }
    Ok(resolved)
}

/// Walks `path` component-by-component starting from `base` (for relative paths) or filesystem
/// root (for absolute paths), canonicalizing every existing prefix, resolving both live and
/// dangling symlinks up to [`MAX_SYMLINK_DEPTH`], and appending non-existent tail components
/// while rejecting any `..` inside a non-existent tail.
fn resolve_with_symlinks_and_tail(
    base: &Path,
    path: &Path,
    depth: usize,
) -> Result<PathBuf, AgentsError> {
    if depth > MAX_SYMLINK_DEPTH {
        return Err(AgentsError::PermissionDenied(format!(
            "symlink resolution depth exceeded while resolving '{}'",
            path.display()
        )));
    }

    let mut cur = if path.is_absolute() {
        PathBuf::new()
    } else {
        base.to_path_buf()
    };
    let mut in_nonexistent_tail = false;

    for comp in path.components() {
        match comp {
            Component::Prefix(prefix) => {
                cur.push(prefix.as_os_str());
            }
            Component::RootDir => {
                cur.push(Component::RootDir.as_os_str());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if in_nonexistent_tail {
                    return Err(AgentsError::PermissionDenied(format!(
                        "path '{}' contains '..' inside non-existent tail",
                        path.display()
                    )));
                }
                if !cur.pop() {
                    return Err(AgentsError::PermissionDenied(format!(
                        "path '{}' traverses above filesystem root",
                        path.display()
                    )));
                }
            }
            Component::Normal(seg) => {
                cur.push(seg);
                if in_nonexistent_tail {
                    continue;
                }
                match fs::symlink_metadata(&cur) {
                    Ok(meta) if meta.file_type().is_symlink() => match fs::canonicalize(&cur) {
                        Ok(canon) => {
                            cur = canon;
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                            let link_target = fs::read_link(&cur).map_err(|e| {
                                AgentsError::PermissionDenied(format!(
                                    "failed to inspect symlink '{}': {e}",
                                    cur.display()
                                ))
                            })?;
                            let link_parent = cur.parent().unwrap_or(base);
                            cur = resolve_with_symlinks_and_tail(
                                link_parent,
                                &link_target,
                                depth + 1,
                            )?;
                            in_nonexistent_tail = fs::symlink_metadata(&cur).is_err();
                        }
                        Err(_) => {
                            return Err(AgentsError::PermissionDenied(format!(
                                "symlink '{}' could not be resolved safely",
                                cur.display()
                            )));
                        }
                    },
                    Ok(_) => {
                        cur = fs::canonicalize(&cur).map_err(|_| {
                            AgentsError::PermissionDenied(format!(
                                "path '{}' could not be canonicalized safely",
                                cur.display()
                            ))
                        })?;
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        in_nonexistent_tail = true;
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
                        return Err(AgentsError::PermissionDenied(format!(
                            "access denied while resolving path '{}'",
                            path.display()
                        )));
                    }
                    Err(err) => {
                        return Err(AgentsError::Io(err));
                    }
                }
            }
        }
    }

    if !in_nonexistent_tail && !cur.as_os_str().is_empty() {
        if let Ok(canon) = fs::canonicalize(&cur) {
            cur = canon;
        }
    }

    Ok(cur)
}

/// Streams a 1-based inclusive line range from `raw_path` using [`BufReader`] after enforcing
/// [`SecurityPolicy`].
///
/// # Errors
///
/// Returns [`AgentsError::SecurityBlocked`] if the path (or its symlink target) matches a
/// sensitive file rule and is not whitelisted, or [`AgentsError::Io`] / [`AgentsError::Config`]
/// on read failure.
pub fn safe_read_file_lines(
    workspace_root: &Path,
    raw_path: &str,
    start_line: Option<usize>,
    end_line: Option<usize>,
    policy: &SecurityPolicy,
) -> Result<ReadFileResult, AgentsError> {
    safe_read_file_lines_with_staged(workspace_root, raw_path, start_line, end_line, policy, None)
}

/// Streams a 1-based inclusive line range from `raw_path` after enforcing [`SecurityPolicy`],
/// transparently reading from `staged` when the file has pending in-memory AI edits so the agent
/// always observes its own latest staged changes while disk remains untouched.
///
/// # Errors
///
/// Returns [`AgentsError::SecurityBlocked`] for protected files or [`AgentsError::Io`] /
/// [`AgentsError::Config`] on read failure.
pub fn safe_read_file_lines_with_staged(
    workspace_root: &Path,
    raw_path: &str,
    start_line: Option<usize>,
    end_line: Option<usize>,
    policy: &SecurityPolicy,
    staged: Option<&StagedDiffStore>,
) -> Result<ReadFileResult, AgentsError> {
    let resolved = resolve_workspace_path(workspace_root, raw_path)?;
    if let Err(reason) = policy.check_path(Some(workspace_root), &resolved) {
        return Err(AgentsError::SecurityBlocked(format!(
            "read_file blocked '{}': {reason}",
            display_relative(workspace_root, &resolved)
        )));
    }

    let start = start_line.unwrap_or(1).max(1);
    let requested_end = end_line
        .unwrap_or_else(|| start.saturating_add(MAX_READ_LINES_PER_CALL - 1))
        .max(start);
    let capped_end = requested_end.min(start.saturating_add(MAX_READ_LINES_PER_CALL - 1));

    let mut current_line = 0usize;
    let mut last_included_line = 0usize;
    let mut collected = String::new();
    let mut truncated = requested_end > capped_end;
    let mut total_scanned = 0usize;

    if let Some(staged_text) = staged.and_then(|s| s.staged_text_for(&resolved)) {
        for raw_line in staged_text.split_inclusive('\n') {
            current_line += 1;
            total_scanned = current_line;
            if current_line < start {
                continue;
            }
            if current_line > capped_end {
                truncated = true;
                break;
            }
            let trimmed_line = raw_line.trim_end_matches(['\r', '\n']);
            if !collected.is_empty() {
                collected.push('\n');
            }
            collected.push_str(&format!("{current_line}: {trimmed_line}"));
            last_included_line = current_line;
            if collected.len() > MAX_TOOL_OUTPUT_BYTES * 2 {
                truncated = true;
                break;
            }
        }
    } else {
        let file = File::open(&resolved)?;
        let mut reader = BufReader::new(file);
        let mut line_buf = String::new();

        loop {
            line_buf.clear();
            let bytes = reader.read_line(&mut line_buf)?;
            if bytes == 0 {
                break;
            }
            current_line += 1;
            total_scanned = current_line;

            if current_line < start {
                continue;
            }
            if current_line > capped_end {
                truncated = true;
                break;
            }

            // Prevent binary files with NUL bytes from polluting LLM prompts.
            if line_buf.as_bytes().contains(&0) {
                return Err(AgentsError::Config(format!(
                    "refusing to read binary file '{}'",
                    display_relative(workspace_root, &resolved)
                )));
            }

            let trimmed_line = line_buf.trim_end_matches(['\r', '\n']);
            if !collected.is_empty() {
                collected.push('\n');
            }
            collected.push_str(&format!("{current_line}: {trimmed_line}"));
            last_included_line = current_line;

            // Bound memory growth well before reaching huge allocations.
            if collected.len() > MAX_TOOL_OUTPUT_BYTES * 2 {
                truncated = true;
                break;
            }
        }
    }

    let (scrubbed, redactions) = if policy.redact_outgoing_secrets() {
        let report = SecretRedactor::redact_with_report(&collected);
        (report.text, report.redactions_count)
    } else {
        (collected, 0)
    };

    let bounded = truncate_with_head_tail_summary(&scrubbed, MAX_TOOL_OUTPUT_BYTES);
    if bounded.len() < scrubbed.len() {
        truncated = true;
    }

    Ok(ReadFileResult {
        path: display_relative(workspace_root, &resolved),
        start_line: if last_included_line == 0 { 0 } else { start },
        end_line: last_included_line,
        total_lines_scanned: total_scanned,
        truncated,
        redactions,
        content: bounded.into_owned(),
    })
}

/// Lists files and subdirectories respecting `.gitignore` (via the `ignore` crate) while
/// omitting sensitive files protected by [`SecurityPolicy`].
///
/// # Errors
///
/// Returns [`AgentsError::SecurityBlocked`] if `subpath` explicitly targets a blocked path, or
/// [`AgentsError::Config`] if the directory does not exist.
pub fn safe_list_directory(
    workspace_root: &Path,
    subpath: Option<&str>,
    max_depth: Option<usize>,
    max_entries: Option<usize>,
    policy: &SecurityPolicy,
) -> Result<ListDirectoryResult, AgentsError> {
    let canonical_root = canonicalize_workspace_root(workspace_root)?;
    let target_dir = match subpath.map(str::trim).filter(|s| !s.is_empty()) {
        Some(sub) => {
            let resolved = resolve_workspace_path(workspace_root, sub)?;
            if let Err(reason) = policy.check_path(Some(workspace_root), &resolved) {
                return Err(AgentsError::SecurityBlocked(format!(
                    "list_directory blocked '{}': {reason}",
                    display_relative(workspace_root, &resolved)
                )));
            }
            resolved
        }
        None => canonical_root.clone(),
    };

    if !target_dir.is_dir() {
        return Err(AgentsError::Config(format!(
            "list_directory target is not an existing directory: '{}'",
            display_relative(workspace_root, &target_dir)
        )));
    }

    let depth = max_depth
        .unwrap_or(DEFAULT_LIST_DIR_DEPTH)
        .clamp(1, MAX_LIST_DIR_DEPTH);
    let entry_cap = max_entries
        .unwrap_or(DEFAULT_LIST_DIR_ENTRIES)
        .clamp(1, MAX_LIST_DIR_ENTRIES);

    let ws_clone = workspace_root.to_path_buf();
    let mut builder = WalkBuilder::new(&target_dir);
    builder
        .hidden(false)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .ignore(true)
        .parents(true)
        .require_git(false)
        .max_depth(Some(depth))
        .sort_by_file_path(Ord::cmp)
        .filter_entry(move |entry| {
            if entry.depth() == 0 {
                return true;
            }
            if entry.file_type().is_some_and(|ft| ft.is_dir()) {
                if let Some(name) = entry.file_name().to_str() {
                    if should_skip_walk_dir(name, entry.path(), &ws_clone) {
                        return false;
                    }
                }
            }
            true
        });

    let mut entries = Vec::new();
    let mut sensitive_entries_skipped = 0usize;
    let mut truncated = false;

    for dent_res in builder.build() {
        let Ok(dent) = dent_res else {
            continue;
        };
        if dent.depth() == 0 {
            continue;
        }
        let path = dent.path();
        if dent.path_is_symlink() && resolve_path_contained(&canonical_root, path).is_err() {
            sensitive_entries_skipped += 1;
            continue;
        }
        let is_dir = dent.file_type().is_some_and(|ft| ft.is_dir());

        if !is_dir && policy.is_blocked(Some(workspace_root), path) {
            sensitive_entries_skipped += 1;
            continue;
        }

        if entries.len() >= entry_cap {
            truncated = true;
            break;
        }

        let size_bytes = if is_dir {
            None
        } else {
            dent.metadata().ok().map(|m| m.len())
        };

        entries.push(DirEntryInfo {
            path: display_relative(workspace_root, path),
            is_dir,
            size_bytes,
        });
    }

    let root_label = {
        let rel = display_relative(workspace_root, &target_dir);
        if rel.is_empty() {
            ".".to_owned()
        } else {
            rel
        }
    };

    Ok(ListDirectoryResult {
        root: root_label,
        entries,
        sensitive_entries_skipped,
        truncated,
    })
}

/// Ripgrep-backed (`.gitignore`-aware via `ignore` + `regex`) workspace search streaming files
/// line-by-line while skipping sensitive files protected by [`SecurityPolicy`] without opening them.
///
/// # Errors
///
/// Returns [`AgentsError::SecurityBlocked`] if `subpath` explicitly targets a blocked sensitive
/// file, or [`AgentsError::Config`] if `pattern` is empty or an invalid regex.
pub fn safe_grep_search(
    workspace_root: &Path,
    pattern: &str,
    subpath: Option<&str>,
    max_matches: Option<usize>,
    policy: &SecurityPolicy,
) -> Result<GrepSearchResult, AgentsError> {
    let trimmed_pattern = pattern.trim();
    if trimmed_pattern.is_empty() {
        return Err(AgentsError::Config(
            "grep_search pattern must not be empty".to_owned(),
        ));
    }

    let regex = RegexBuilder::new(trimmed_pattern)
        .size_limit(1024 * 1024)
        .build()
        .map_err(|err| AgentsError::Config(format!("invalid grep regex '{trimmed_pattern}': {err}")))?;

    let canonical_root = canonicalize_workspace_root(workspace_root)?;
    let root = match subpath.map(str::trim).filter(|s| !s.is_empty()) {
        Some(sub) => {
            let resolved = resolve_workspace_path(workspace_root, sub)?;
            if let Err(reason) = policy.check_path(Some(workspace_root), &resolved) {
                return Err(AgentsError::SecurityBlocked(format!(
                    "grep_search blocked '{}': {reason}",
                    display_relative(workspace_root, &resolved)
                )));
            }
            resolved
        }
        None => canonical_root.clone(),
    };

    let match_cap = max_matches
        .unwrap_or(MAX_GREP_MATCHES_DEFAULT)
        .clamp(1, MAX_GREP_MATCHES_HARD_CAP);

    let mut matches = Vec::new();
    let mut files_scanned = 0usize;
    let mut sensitive_files_skipped = 0usize;
    let mut truncated = false;
    let mut total_redactions = 0usize;
    let mut total_output_bytes = 0usize;

    let ws_clone = workspace_root.to_path_buf();
    let mut builder = WalkBuilder::new(&root);
    builder
        .hidden(false)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .ignore(true)
        .parents(true)
        .require_git(false)
        .sort_by_file_path(Ord::cmp)
        .filter_entry(move |entry| {
            if entry.depth() == 0 {
                return true;
            }
            if entry.file_type().is_some_and(|ft| ft.is_dir()) {
                if let Some(name) = entry.file_name().to_str() {
                    if should_skip_walk_dir(name, entry.path(), &ws_clone) {
                        return false;
                    }
                }
            }
            true
        });

    for dent_res in builder.build() {
        if files_scanned >= MAX_GREP_FILES_SCANNED
            || matches.len() >= match_cap
            || total_output_bytes >= MAX_TOOL_OUTPUT_BYTES
        {
            truncated = true;
            break;
        }

        let Ok(dent) = dent_res else {
            continue;
        };
        let current = dent.path();
        if dent.file_type().is_some_and(|ft| ft.is_dir()) {
            continue;
        }
        if dent.path_is_symlink() && resolve_path_contained(&canonical_root, current).is_err() {
            sensitive_files_skipped += 1;
            continue;
        }

        // Enforce SecurityPolicy BEFORE opening any file or following any symlink.
        if policy.is_blocked(Some(workspace_root), current) {
            sensitive_files_skipped += 1;
            continue;
        }

        let Ok(file_meta) = fs::metadata(current) else {
            continue;
        };
        if !file_meta.is_file() || file_meta.len() > MAX_GREP_FILE_BYTES {
            continue;
        }

        files_scanned += 1;
        let Ok(file) = File::open(current) else {
            continue;
        };
        let mut reader = BufReader::new(file);
        let mut line_buf = String::new();
        let mut line_no = 0usize;
        let rel_path = display_relative(workspace_root, current);

        loop {
            line_buf.clear();
            match reader.read_line(&mut line_buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            line_no += 1;
            if line_buf.as_bytes().contains(&0) {
                // Skip binary files immediately.
                break;
            }
            let clean_line = line_buf.trim_end_matches(['\r', '\n']);
            if regex.is_match(clean_line) {
                let (redacted_line, redactions) = if policy.redact_outgoing_secrets() {
                    let report = SecretRedactor::redact_with_report(clean_line);
                    (report.text, report.redactions_count)
                } else {
                    (clean_line.to_owned(), 0)
                };
                total_redactions += redactions;
                let bounded_line = truncate_with_head_tail_summary(&redacted_line, 512).into_owned();
                total_output_bytes = total_output_bytes.saturating_add(rel_path.len() + bounded_line.len() + 16);
                matches.push(GrepMatch {
                    path: rel_path.clone(),
                    line_number: line_no,
                    line: bounded_line,
                });
                if matches.len() >= match_cap || total_output_bytes >= MAX_TOOL_OUTPUT_BYTES {
                    truncated = true;
                    break;
                }
            }
        }
    }

    Ok(GrepSearchResult {
        pattern: trimmed_pattern.to_owned(),
        matches,
        files_scanned,
        sensitive_files_skipped,
        truncated,
        redactions: total_redactions,
    })
}

/// Parses `@file:<path>` references in `prompt`, blocking sensitive files through
/// [`SecurityPolicy`] and streaming allowed file excerpts with bounded, redacted content.
#[must_use]
pub fn expand_at_file_references(
    prompt: &str,
    workspace_root: &Path,
    policy: &SecurityPolicy,
) -> AtFileExpansion {
    let refs = extract_at_file_tokens(prompt);
    if refs.is_empty() {
        return AtFileExpansion {
            expanded_prompt: prompt.to_owned(),
            included_files: Vec::new(),
            blocked_files: Vec::new(),
            missing_files: Vec::new(),
            redactions: 0,
        };
    }

    let mut included_files = Vec::new();
    let mut blocked_files = Vec::new();
    let mut missing_files = Vec::new();
    let mut total_redactions = 0usize;
    let mut attached_sections = Vec::new();

    for raw_ref in refs.into_iter().take(MAX_AT_FILES_PER_PROMPT) {
        let resolved = match resolve_workspace_path(workspace_root, &raw_ref) {
            Ok(p) => p,
            Err(err) => {
                blocked_files.push((raw_ref.clone(), err.to_string()));
                attached_sections.push(format!(
                    "[SecurityPolicy blocked @file:{raw_ref}: {err}]"
                ));
                continue;
            }
        };

        if let Err(reason) = policy.check_path(Some(workspace_root), &resolved) {
            let reason_str = reason.to_string();
            blocked_files.push((raw_ref.clone(), reason_str.clone()));
            attached_sections.push(format!(
                "[SecurityPolicy blocked @file:{raw_ref}: {reason_str}]"
            ));
            continue;
        }

        if !resolved.is_file() {
            missing_files.push(raw_ref);
            continue;
        }

        match safe_read_file_lines(workspace_root, &raw_ref, Some(1), Some(200), policy) {
            Ok(read) => {
                total_redactions += read.redactions;
                let snippet = truncate_with_head_tail_summary(&read.content, MAX_AT_FILE_ATTACH_BYTES);
                included_files.push(read.path.clone());
                attached_sections.push(format!(
                    "Referenced file `{}` (lines {}-{}):\n```\n{}\n```",
                    read.path, read.start_line, read.end_line, snippet
                ));
            }
            Err(AgentsError::SecurityBlocked(reason) | AgentsError::PermissionDenied(reason)) => {
                blocked_files.push((raw_ref.clone(), reason.clone()));
                attached_sections.push(format!(
                    "[SecurityPolicy blocked @file:{raw_ref}: {reason}]"
                ));
            }
            Err(_) => {
                missing_files.push(raw_ref);
            }
        }
    }

    let expanded_prompt = if attached_sections.is_empty() {
        prompt.to_owned()
    } else {
        format!("{prompt}\n\n{}", attached_sections.join("\n\n"))
    };

    AtFileExpansion {
        expanded_prompt,
        included_files,
        blocked_files,
        missing_files,
        redactions: total_redactions,
    }
}

/// Atomically writes `contents` to `path` using a unique sibling temporary file in the same
/// directory, `flush()`, `sync_all()`, atomic `rename()`, and Unix parent directory sync.
///
/// Rejects symlinks whose resolved target escapes `path`'s parent directory (including dangling
/// symlinks), rejects `..` inside non-existent parent tails, creates missing parent directories
/// safely for newly staged files, and preserves existing file permissions.
///
/// For strict workspace-root containment (including rejecting symlinks anywhere in ancestor
/// directories), use [`atomic_write_text_file_in_workspace`].
///
/// # Errors
///
/// Returns [`AgentsError::PermissionDenied`] if `path` traverses or symlinks outside its target
/// directory, or [`AgentsError::Io`] if writing, syncing, or renaming fails. On failure, any
/// temporary sibling file is cleaned up and the existing target file remains completely untouched.
pub fn atomic_write_text_file(path: &Path, contents: &str) -> Result<(), AgentsError> {
    if path.as_os_str().is_empty() {
        return Err(AgentsError::Config("file path must not be empty".to_owned()));
    }
    if path.as_os_str().to_string_lossy().contains('\0') {
        return Err(AgentsError::PermissionDenied(
            "file path contains NUL byte".to_owned(),
        ));
    }

    let base = if path.is_absolute() {
        PathBuf::new()
    } else {
        std::env::current_dir()?
    };
    let target = resolve_write_target(&base, path)?;
    let target_parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let deepest_existing = find_deepest_existing_canonical(target_parent)?;
    atomic_write_resolved_target(&target, &deepest_existing, contents)
}

/// Atomically writes `contents` to `path` strictly within `workspace_root`.
///
/// Verifies that `path` (including all ancestor symlinks and leaf symlinks, existing or dangling)
/// resolves inside canonical `workspace_root`, safely creates missing parent directories inside
/// `workspace_root` for newly staged files, and writes via temp-file + `sync_all()` + `rename()`.
///
/// # Errors
///
/// Returns [`AgentsError::PermissionDenied`] if `path` or any symlink resolves outside
/// `workspace_root`, or [`AgentsError::Io`] on filesystem failure.
pub fn atomic_write_text_file_in_workspace(
    workspace_root: &Path,
    path: &Path,
    contents: &str,
) -> Result<(), AgentsError> {
    if path.as_os_str().is_empty() {
        return Err(AgentsError::Config("file path must not be empty".to_owned()));
    }
    let canonical_root = canonicalize_workspace_root(workspace_root)?;
    let target = resolve_path_contained(&canonical_root, path)?;
    atomic_write_resolved_target(&target, &canonical_root, contents)
}

fn atomic_write_resolved_target(
    target: &Path,
    containment_root: &Path,
    contents: &str,
) -> Result<(), AgentsError> {
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;

    let canonical_parent = fs::canonicalize(parent).map_err(|err| {
        AgentsError::PermissionDenied(format!(
            "failed to canonicalize parent directory '{}': {err}",
            parent.display()
        ))
    })?;
    if !canonical_parent.starts_with(containment_root) {
        return Err(AgentsError::PermissionDenied(format!(
            "parent directory '{}' resolves outside allowed root '{}'",
            parent.display(),
            containment_root.display()
        )));
    }

    let safe_target = match target.file_name() {
        Some(name) => canonical_parent.join(name),
        None => {
            return Err(AgentsError::Config(format!(
                "invalid write target path without filename: '{}'",
                target.display()
            )));
        }
    };

    // Guard against TOCTOU symlink replacement at the leaf target.
    if let Ok(meta) = fs::symlink_metadata(&safe_target) {
        if meta.file_type().is_symlink() {
            let resolved_leaf =
                resolve_with_symlinks_and_tail(&canonical_parent, &safe_target, 0)?;
            if !resolved_leaf.starts_with(containment_root) {
                return Err(AgentsError::PermissionDenied(format!(
                    "refusing atomic write through symlink '{}' resolving outside '{}'",
                    safe_target.display(),
                    containment_root.display()
                )));
            }
        }
    }

    let existing_perms = fs::metadata(&safe_target).ok().map(|m| m.permissions());
    let (tmp_path, mut tmp_file) = create_unique_sibling_temp(&canonical_parent, &safe_target)?;

    let write_res = (|| -> std::io::Result<()> {
        if let Some(perms) = existing_perms {
            let _ = tmp_file.set_permissions(perms);
        }
        tmp_file.write_all(contents.as_bytes())?;
        tmp_file.flush()?;
        tmp_file.sync_all()?;
        Ok(())
    })();

    drop(tmp_file);

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(AgentsError::Io(err));
    }

    if let Err(err) = fs::rename(&tmp_path, &safe_target) {
        let _ = fs::remove_file(&tmp_path);
        return Err(AgentsError::Io(err));
    }

    sync_parent_dir(&canonical_parent);
    Ok(())
}

fn find_deepest_existing_canonical(path: &Path) -> Result<PathBuf, AgentsError> {
    let mut cur = Some(path);
    while let Some(candidate) = cur {
        if candidate.exists() {
            return fs::canonicalize(candidate).map_err(AgentsError::Io);
        }
        cur = candidate.parent().filter(|p| !p.as_os_str().is_empty());
    }
    fs::canonicalize(Path::new(".")).map_err(AgentsError::Io)
}

fn resolve_write_target(base: &Path, path: &Path) -> Result<PathBuf, AgentsError> {
    let resolved = resolve_with_symlinks_and_tail(base, path, 0)?;
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            let parent = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            let canonical_parent = resolve_with_symlinks_and_tail(base, parent, 0)?;
            if !resolved.starts_with(&canonical_parent) {
                return Err(AgentsError::PermissionDenied(format!(
                    "refusing atomic write through symlink '{}' resolving outside '{}'",
                    path.display(),
                    canonical_parent.display()
                )));
            }
        }
    }
    Ok(resolved)
}

fn create_unique_sibling_temp(
    parent: &Path,
    target: &Path,
) -> Result<(PathBuf, File), AgentsError> {
    let stem = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let pid = std::process::id();

    for _ in 0..64 {
        let seq = ATOMIC_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{stem}.vimrs-tmp-{pid}-{seq}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok((candidate, file)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(AgentsError::Io(err)),
        }
    }

    Err(AgentsError::Io(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "failed to allocate unique sibling temp file for atomic write",
    )))
}

#[cfg(unix)]
fn sync_parent_dir(parent: &Path) {
    if let Ok(dir) = File::open(parent) {
        let _ = dir.sync_all();
    }
}

#[cfg(not(unix))]
fn sync_parent_dir(_parent: &Path) {}

fn should_skip_walk_dir(name: &str, path: &Path, workspace_root: &Path) -> bool {
    if matches!(name, ".git" | "target" | "node_modules" | ".hg" | ".svn") {
        return true;
    }
    if let Ok(rel) = path.strip_prefix(workspace_root) {
        let rel_str = rel.to_string_lossy();
        if rel_str.starts_with(".agents/worktrees") || rel_str.starts_with(".agents\\worktrees") {
            return true;
        }
    }
    false
}

fn display_relative(workspace_root: &Path, path: &Path) -> String {
    if let Ok(stripped) = path.strip_prefix(workspace_root) {
        return stripped.to_string_lossy().replace('\\', "/");
    }
    if let Ok(canon_root) = fs::canonicalize(workspace_root) {
        if let Ok(stripped) = path.strip_prefix(&canon_root) {
            return stripped.to_string_lossy().replace('\\', "/");
        }
    }
    path.to_string_lossy().replace('\\', "/")
}

fn extract_at_file_tokens(prompt: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = prompt.as_bytes();
    let mut i = 0usize;
    let marker = b"@file:";

    while i + marker.len() <= bytes.len() {
        let at_word_boundary = i == 0
            || bytes[i - 1].is_ascii_whitespace()
            || matches!(bytes[i - 1], b'(' | b'[' | b'{' | b'"' | b'\'');
        if at_word_boundary && bytes[i..].starts_with(marker) {
            let start = i + marker.len();
            if start < bytes.len() && (bytes[start] == b'"' || bytes[start] == b'\'') {
                let quote = bytes[start];
                let inner_start = start + 1;
                if let Some(rel_end) = bytes[inner_start..].iter().position(|&b| b == quote) {
                    let raw = &prompt[inner_start..inner_start + rel_end];
                    if !raw.is_empty() && !out.iter().any(|p| p == raw) {
                        out.push(raw.to_owned());
                    }
                    i = inner_start + rel_end + 1;
                    continue;
                }
            }
            let mut end = start;
            while end < bytes.len()
                && !bytes[end].is_ascii_whitespace()
                && !matches!(bytes[end], b')' | b']' | b'}' | b',' | b';')
            {
                end += 1;
            }
            let raw = prompt[start..end].trim_end_matches('.');
            if !raw.is_empty() && !out.iter().any(|p| p == raw) {
                out.push(raw.to_owned());
            }
            i = end;
        } else {
            i += 1;
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use vimrs_config::SecurityConfig;

    use super::*;

    #[test]
    fn read_file_grep_and_at_file_block_sensitive_files_by_default() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();

        // Seed sensitive files across every default blocked category.
        fs::write(root.join(".env"), "DATABASE_URL=postgres://u:p@host/db\n").expect("write .env");
        fs::write(root.join(".env.production"), "STRIPE_KEY=sk_live_secret1234567890\n")
            .expect("write .env.prod");
        fs::write(root.join("tls.pem"), "-----BEGIN PRIVATE KEY-----\nabc\n-----END PRIVATE KEY-----\n")
            .expect("write pem");
        fs::write(root.join("server.key"), "PRIVATE_KEY_MATERIAL\n").expect("write key");
        fs::write(root.join("app_secret.json"), "{\"secret\":\"TOP_SECRET_NEEDLE\"}\n")
            .expect("write secret json");
        fs::write(root.join("aws_credentials.toml"), "key = \"TOP_SECRET_NEEDLE\"\n")
            .expect("write credentials");
        fs::create_dir_all(root.join(".git")).expect("mkdir .git");
        fs::write(root.join(".git/config"), "[remote \"origin\"]\nurl = https://u:TOP_SECRET_NEEDLE@git\n")
            .expect("write git config");
        fs::create_dir_all(root.join(".ssh")).expect("mkdir .ssh");
        fs::write(root.join(".ssh/id_rsa"), "TOP_SECRET_NEEDLE\n").expect("write ssh key");
        fs::create_dir_all(root.join("src")).expect("mkdir src");
        fs::write(
            root.join("src/main.rs"),
            "fn main() {\n    // TOP_SECRET_NEEDLE in safe source\n    let demo = \"sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456789\";\n}\n",
        )
        .expect("write main.rs");

        let policy = SecurityPolicy::default();

        // 1. read_file blocks every sensitive file.
        for blocked in [
            ".env",
            ".env.production",
            "tls.pem",
            "server.key",
            "app_secret.json",
            "aws_credentials.toml",
            ".git/config",
            ".ssh/id_rsa",
        ] {
            let err = safe_read_file_lines(root, blocked, Some(1), Some(20), &policy)
                .expect_err(&format!("expected read_file to block {blocked}"));
            assert!(
                matches!(err, AgentsError::SecurityBlocked(_)),
                "unexpected error for {blocked}: {err:?}"
            );
        }

        // 2. read_file allows safe source and redacts accidental inline API tokens.
        let safe_read = safe_read_file_lines(root, "src/main.rs", Some(1), Some(10), &policy)
            .expect("read src/main.rs");
        assert!(safe_read.content.contains("fn main()"));
        assert!(safe_read.content.contains("[REDACTED"));
        assert!(!safe_read.content.contains("sk-ant-api03-"));
        assert!(safe_read.redactions >= 1);

        // 3. grep_search skips sensitive files silently and only matches safe files.
        let grep = safe_grep_search(root, "TOP_SECRET_NEEDLE", None, Some(20), &policy)
            .expect("grep workspace");
        assert_eq!(grep.matches.len(), 1);
        assert_eq!(grep.matches[0].path, "src/main.rs");
        assert!(grep.sensitive_files_skipped >= 4);

        // Direct grep on a sensitive subpath is explicitly blocked.
        let direct_err = safe_grep_search(root, "DATABASE_URL", Some(".env"), Some(10), &policy)
            .expect_err("grep on .env must be blocked");
        assert!(matches!(direct_err, AgentsError::SecurityBlocked(_)));

        // 4. @file expansion blocks sensitive paths without reading and attaches safe files.
        let expanded = expand_at_file_references(
            "Inspect @file:.env and @file:src/main.rs please",
            root,
            &policy,
        );
        assert_eq!(expanded.blocked_files.len(), 1);
        assert_eq!(expanded.blocked_files[0].0, ".env");
        assert_eq!(expanded.included_files, vec!["src/main.rs".to_owned()]);
        assert!(!expanded.expanded_prompt.contains("DATABASE_URL"));
        assert!(expanded.expanded_prompt.contains("[SecurityPolicy blocked @file:.env:"));
        assert!(expanded.expanded_prompt.contains("fn main()"));
        assert!(!expanded.expanded_prompt.contains("sk-ant-api03-"));
    }

    #[test]
    fn project_whitelist_allows_explicit_file_while_keeping_others_blocked() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        fs::write(root.join(".env.example"), "PORT=8080\n").expect("write .env.example");
        fs::write(root.join(".env.local"), "SECRET=supersecret\n").expect("write .env.local");

        let cfg = SecurityConfig {
            whitelist: vec![".env.example".to_owned()],
            ..SecurityConfig::default()
        };
        let policy = SecurityPolicy::from_config(cfg);

        let ok = safe_read_file_lines(root, ".env.example", Some(1), Some(10), &policy)
            .expect("whitelisted .env.example should be readable");
        assert!(ok.content.contains("PORT=8080"));

        let err = safe_read_file_lines(root, ".env.local", Some(1), Some(10), &policy)
            .expect_err(".env.local must stay blocked");
        assert!(matches!(err, AgentsError::SecurityBlocked(_)));
    }

    #[test]
    fn atomic_write_text_file_replaces_atomically_and_leaves_no_temp_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("accepted_edit.rs");

        atomic_write_text_file(&target, "pub fn v1() -> u32 { 1 }\n").expect("atomic write v1");
        assert_eq!(
            fs::read_to_string(&target).expect("read v1"),
            "pub fn v1() -> u32 { 1 }\n"
        );

        atomic_write_text_file(&target, "pub fn v2() -> u32 { 2 }\n").expect("atomic write v2");
        assert_eq!(
            fs::read_to_string(&target).expect("read v2"),
            "pub fn v2() -> u32 { 2 }\n"
        );

        let entries: Vec<String> = fs::read_dir(dir.path())
            .expect("read dir")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["accepted_edit.rs".to_owned()]);
    }

    #[test]
    fn list_directory_and_grep_search_respect_gitignore_and_security_policy() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();

        fs::write(root.join(".gitignore"), "ignored_out/\n*.log\n").expect("write .gitignore");
        fs::create_dir_all(root.join("src")).expect("mkdir src");
        fs::create_dir_all(root.join("ignored_out")).expect("mkdir ignored_out");
        fs::write(root.join("src/app.rs"), "pub const MARKER: &str = \"FIND_ME\";\n")
            .expect("write src/app.rs");
        fs::write(root.join("ignored_out/gen.rs"), "FIND_ME in ignored dir\n")
            .expect("write ignored gen.rs");
        fs::write(root.join("debug.log"), "FIND_ME in ignored log\n").expect("write debug.log");
        fs::write(root.join(".env"), "FIND_ME=secret\n").expect("write .env");

        let policy = SecurityPolicy::default();
        let listed = safe_list_directory(root, None, Some(4), Some(100), &policy)
            .expect("list directory");
        let paths: Vec<&str> = listed.entries.iter().map(|e| e.path.as_str()).collect();
        assert!(paths.contains(&"src/app.rs"));
        assert!(!paths.iter().any(|p| p.contains("ignored_out")));
        assert!(!paths.iter().any(|p| p.ends_with(".log")));
        assert!(!paths.contains(&".env"));
        assert!(listed.sensitive_entries_skipped >= 1);

        let grep = safe_grep_search(root, "FIND_ME", None, Some(20), &policy)
            .expect("grep respecting gitignore");
        assert_eq!(grep.matches.len(), 1);
        assert_eq!(grep.matches[0].path, "src/app.rs");
        assert!(grep.sensitive_files_skipped >= 1);
    }

    #[test]
    fn resolve_workspace_path_blocks_absolute_relative_and_sibling_escapes() {
        let outer = tempfile::tempdir().expect("outer tempdir");
        let ws = outer.path().join("workspace");
        let sibling = outer.path().join("workspace_evil");
        fs::create_dir_all(ws.join("src")).expect("mkdir src");
        fs::create_dir_all(&sibling).expect("mkdir sibling");
        fs::write(ws.join("src/lib.rs"), "pub fn ok() {}\n").expect("write lib.rs");
        fs::write(sibling.join("secret.txt"), "nope\n").expect("write sibling file");

        // Valid relative & absolute paths inside workspace (existing & non-existent new files).
        let rel = resolve_workspace_path(&ws, "src/lib.rs").expect("valid rel");
        assert!(rel.starts_with(fs::canonicalize(&ws).expect("canon ws")));
        let abs_in = resolve_workspace_path(&ws, &ws.join("src/lib.rs").to_string_lossy())
            .expect("valid abs inside ws");
        assert_eq!(abs_in, rel);
        let new_nested =
            resolve_workspace_path(&ws, "src/new_mod/sub/file.rs").expect("valid new nested file");
        assert!(new_nested.starts_with(fs::canonicalize(&ws).expect("canon ws")));

        // Relative `..` escape, non-existent tail `..`, absolute escape, and sibling-prefix escape.
        for bad in [
            "../workspace_evil/secret.txt",
            "src/../../workspace_evil/secret.txt",
            "nonexistent/../../workspace_evil/secret.txt",
            "nonexistent/../src/lib.rs",
            &sibling.join("secret.txt").to_string_lossy(),
            "/etc/passwd",
        ] {
            let err = resolve_workspace_path(&ws, bad)
                .expect_err(&format!("expected escape '{bad}' to be rejected"));
            assert!(
                matches!(err, AgentsError::PermissionDenied(_)),
                "expected PermissionDenied for '{bad}', got {err:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn resolve_workspace_path_and_atomic_write_reject_escaping_symlinks_and_create_new_parents() {
        use std::os::unix::fs::symlink;

        let outer = tempfile::tempdir().expect("outer tempdir");
        let ws = outer.path().join("ws");
        let outside = outer.path().join("outside");
        fs::create_dir_all(&ws).expect("mkdir ws");
        fs::create_dir_all(&outside).expect("mkdir outside");
        let outside_file = outside.join("victim.txt");
        fs::write(&outside_file, "untouched\n").expect("write outside");

        let link_file = ws.join("escape_file.rs");
        symlink(&outside_file, &link_file).expect("symlink file");

        let link_dir = ws.join("escape_dir");
        symlink(&outside, &link_dir).expect("symlink dir");

        let dangling_escape = ws.join("dangling.rs");
        symlink(outside.join("future_victim.rs"), &dangling_escape).expect("dangling symlink");

        // All escaping symlinks (file, dir, dangling) must be rejected with PermissionDenied.
        for bad in [
            "escape_file.rs",
            "escape_dir/victim.txt",
            "escape_dir/new_sub/new.rs",
            "dangling.rs",
        ] {
            let err = resolve_workspace_path(&ws, bad)
                .expect_err(&format!("symlink '{bad}' must be rejected"));
            assert!(
                matches!(err, AgentsError::PermissionDenied(_)),
                "expected PermissionDenied for symlink '{bad}', got {err:?}"
            );
        }

        // atomic_write_text_file and atomic_write_text_file_in_workspace reject escaping symlinks.
        assert!(matches!(
            atomic_write_text_file(&link_file, "pwned"),
            Err(AgentsError::PermissionDenied(_))
        ));
        assert!(matches!(
            atomic_write_text_file(&dangling_escape, "pwned"),
            Err(AgentsError::PermissionDenied(_))
        ));
        assert!(matches!(
            atomic_write_text_file_in_workspace(&ws, &link_dir.join("new.rs"), "pwned"),
            Err(AgentsError::PermissionDenied(_))
        ));
        assert_eq!(
            fs::read_to_string(&outside_file).expect("read outside"),
            "untouched\n"
        );
        assert!(!outside.join("future_victim.rs").exists());

        // Safe creation of nested parent directories for staged new files works cleanly.
        let nested_new = ws.join("src/generated/mod.rs");
        atomic_write_text_file_in_workspace(&ws, &nested_new, "pub const OK: bool = true;\n")
            .expect("atomic write new nested file");
        assert_eq!(
            fs::read_to_string(&nested_new).expect("read nested new"),
            "pub const OK: bool = true;\n"
        );

        // grep_search skips symlinks pointing outside workspace instead of reading them.
        let policy = SecurityPolicy::default();
        let grep = safe_grep_search(&ws, "untouched", None, Some(20), &policy).expect("grep");
        assert!(grep.matches.is_empty());
    }
}
