//! In-memory staged inline diff store for safe AI `patch_file` edits.
//!
//! # Safety Guarantee
//! AI edits **NEVER** write directly to disk. Every `patch_file` call applies exact
//! Search & Replace blocks against the file's in-memory staged overlay, computes minimal
//! line-level [`DiffHunk`]s via `similar`, and keeps disk completely untouched until the
//! user explicitly invokes **Accept Hunk** or **Accept All** (which commits atomically).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use similar::{ChangeTag, TextDiff};
use vimrs_config::SecurityPolicy;

use crate::error::AgentsError;
use crate::file_tools::resolve_workspace_path;

/// Maximum individual file size eligible for in-memory AI patching (4 MiB).
pub const MAX_PATCH_FILE_BYTES: usize = 4 * 1024 * 1024;

/// Maximum total estimated RAM retained across all staged file diffs (16 MiB).
pub const MAX_STAGED_STORE_BYTES: usize = 16 * 1024 * 1024;

/// Maximum number of distinct files simultaneously staged in [`StagedDiffStore`].
pub const MAX_STAGED_FILES: usize = 64;

static NEXT_HUNK_ID: AtomicU64 = AtomicU64::new(1);

/// Single exact Search & Replace edit block supplied to `patch_file`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PatchBlock {
    /// Exact literal text block that must match the current file content.
    pub search: String,
    /// Replacement text substituted in place of `search`.
    pub replace: String,
    /// When `false` (default), `search` must match **exactly once** to prevent ambiguous edits.
    #[serde(default)]
    pub replace_all: bool,
}

/// Lifecycle state of a single [`DiffHunk`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HunkStatus {
    /// Staged in memory awaiting explicit user review.
    Pending,
    /// Accepted by the user.
    Accepted,
    /// Rejected by the user (rolled back to baseline).
    Rejected,
}

/// Single contiguous line-level diff hunk between baseline and staged file content.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffHunk {
    /// Monotonic identifier unique within the running process.
    pub id: u64,
    /// 0-based start line index in the current baseline buffer.
    pub old_start_line: usize,
    /// Number of baseline lines replaced/removed by this hunk.
    pub old_line_count: usize,
    /// 0-based start line index in the staged target text.
    pub new_start_line: usize,
    /// Number of staged lines inserted/replacing `old_line_count`.
    pub new_line_count: usize,
    /// Raw baseline lines removed (preserving their original line endings).
    pub removed_lines: Vec<String>,
    /// Raw proposed lines added (preserving their line endings).
    pub added_lines: Vec<String>,
    /// Current review status (`Pending` while stored in [`StagedFileDiff`]).
    pub status: HunkStatus,
}

impl DiffHunk {
    /// 0-based exclusive end line index in the baseline buffer.
    #[must_use]
    pub const fn old_end_line(&self) -> usize {
        self.old_start_line.saturating_add(self.old_line_count)
    }

    /// Returns a compact human-readable header like `@@ -12,3 +12,5 @@`.
    #[must_use]
    pub fn unified_header(&self) -> String {
        format!(
            "@@ -{},{} +{},{} @@",
            self.old_start_line.saturating_add(1),
            self.old_line_count,
            self.new_start_line.saturating_add(1),
            self.new_line_count
        )
    }
}

/// Staged in-memory diff state for a single workspace file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StagedFileDiff {
    /// Resolved absolute path on disk.
    pub path: PathBuf,
    /// Normalized workspace-relative display path.
    pub display_path: String,
    /// Current committed baseline text (matches disk / live editor buffer before pending hunks;
    /// empty when `is_new_file` is `true`).
    pub original_text: String,
    /// Current AI-proposed target text in RAM (never written to disk automatically).
    pub staged_text: String,
    /// Ordered non-overlapping pending diff hunks from `original_text` to `staged_text`.
    pub hunks: Vec<DiffHunk>,
    /// `true` when this staged entry creates a new file that does not yet exist on disk.
    pub is_new_file: bool,
}

impl StagedFileDiff {
    /// Number of pending hunks awaiting user approval for this file.
    #[must_use]
    pub fn pending_hunk_count(&self) -> usize {
        self.hunks.len()
    }

    /// Estimated heap memory footprint of this staged file diff in bytes.
    #[must_use]
    pub fn estimated_bytes(&self) -> usize {
        let hunks_bytes: usize = self
            .hunks
            .iter()
            .map(|h| {
                let rem: usize = h.removed_lines.iter().map(String::len).sum();
                let add: usize = h.added_lines.iter().map(String::len).sum();
                rem.saturating_add(add).saturating_add(64)
            })
            .sum();
        self.path
            .as_os_str()
            .len()
            .saturating_add(self.display_path.len())
            .saturating_add(self.original_text.len())
            .saturating_add(self.staged_text.len())
            .saturating_add(hunks_bytes)
    }

    /// Finds the pending hunk covering `cursor_line` (0-based), or the nearest pending hunk.
    #[must_use]
    pub fn hunk_near_line(&self, cursor_line: usize) -> Option<&DiffHunk> {
        if let Some(exact) = self.hunks.iter().find(|h| {
            let end = h.old_end_line().max(h.old_start_line.saturating_add(1));
            cursor_line >= h.old_start_line && cursor_line < end
        }) {
            return Some(exact);
        }
        self.hunks
            .iter()
            .min_by_key(|h| h.old_start_line.abs_diff(cursor_line))
    }

    /// Renders a compact unified diff preview of all pending hunks for tool observations / logs.
    #[must_use]
    pub fn render_unified_diff(&self, max_bytes: usize) -> String {
        let mut out = if self.is_new_file {
            format!("--- /dev/null\n+++ b/{}\n", self.display_path)
        } else {
            format!("--- a/{}\n+++ b/{}\n", self.display_path, self.display_path)
        };
        for hunk in &self.hunks {
            out.push_str(&hunk.unified_header());
            out.push('\n');
            for line in &hunk.removed_lines {
                out.push('-');
                out.push_str(line.trim_end_matches(['\r', '\n']));
                out.push('\n');
            }
            for line in &hunk.added_lines {
                out.push('+');
                out.push_str(line.trim_end_matches(['\r', '\n']));
                out.push('\n');
            }
            if out.len() >= max_bytes {
                break;
            }
        }
        crate::bounds::truncate_with_head_tail_summary(&out, max_bytes).into_owned()
    }
}

/// Summary returned by [`StagedDiffStore::stage_patch`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PatchStageResult {
    /// Normalized workspace-relative path of the patched file.
    pub path: String,
    /// Number of Search & Replace blocks applied in this call.
    pub blocks_applied: usize,
    /// Total replacements made across all blocks.
    pub replacements: usize,
    /// Total pending hunks now staged for this file.
    pub pending_hunks: usize,
    /// Compact unified diff preview (<= 8 KiB).
    pub diff_preview: String,
}

/// Result of accepting or rejecting a single hunk via [`StagedDiffStore::accept_hunk`] or
/// [`StagedDiffStore::reject_hunk`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HunkDecisionOutcome {
    /// Resolved absolute path of the affected file.
    pub path: PathBuf,
    /// Workspace-relative display path.
    pub display_path: String,
    /// Updated committed text to apply to the editor buffer/disk (present on `accept_hunk`,
    /// `None` on `reject_hunk`).
    pub committed_text: Option<String>,
    /// Remaining pending hunks for this file after the decision.
    pub remaining_hunks: usize,
}

/// Approved file content produced by [`StagedDiffStore::accept_all_files`] or
/// [`StagedDiffStore::accept_file`], ready for atomic write and editor buffer sync.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApprovedFileEdit {
    /// Resolved absolute file path.
    pub path: PathBuf,
    /// Workspace-relative display path.
    pub display_path: String,
    /// Final approved content to apply atomically.
    pub content: String,
}

/// Cheap copy-on-write snapshot of [`StagedDiffStore`] state for transactional rollback
/// (clones only `Arc` handles without duplicating file buffers).
#[derive(Debug, Clone)]
pub struct StagedDiffSnapshot {
    files: BTreeMap<PathBuf, Arc<StagedFileDiff>>,
    total_bytes: usize,
}

/// Thread-safe-friendly bounded in-memory registry of all staged AI diffs across the workspace.
#[derive(Clone, Debug, Default)]
pub struct StagedDiffStore {
    files: BTreeMap<PathBuf, Arc<StagedFileDiff>>,
    total_bytes: usize,
}

impl StagedDiffStore {
    /// Creates an empty [`StagedDiffStore`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `true` when no staged diffs are pending.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// Number of files currently holding staged pending diffs.
    #[must_use]
    pub fn staged_file_count(&self) -> usize {
        self.files.len()
    }

    /// Number of files currently holding staged pending diffs.
    #[must_use]
    pub fn file_count(&self) -> usize {
        self.files.len()
    }

    /// Total estimated heap memory footprint in bytes across all staged file diffs.
    #[must_use]
    pub const fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    /// Total number of pending hunks across all staged files.
    #[must_use]
    pub fn total_pending_hunks(&self) -> usize {
        self.files
            .values()
            .map(|entry| entry.pending_hunk_count())
            .sum()
    }

    /// Iterates over all files with staged pending diffs.
    pub fn files(&self) -> impl Iterator<Item = &StagedFileDiff> {
        self.files.values().map(Arc::as_ref)
    }

    /// Looks up a staged diff by path (matching either exact or normalized ancestor-canonical path).
    #[must_use]
    pub fn get(&self, path: &Path) -> Option<&StagedFileDiff> {
        let key = normalize_store_key(path);
        self.files
            .get(&key)
            .or_else(|| self.files.get(path))
            .map(Arc::as_ref)
    }

    /// Looks up a staged diff by path and returns a cheap `Arc` clone without copying file buffers.
    #[must_use]
    pub fn get_arc(&self, path: &Path) -> Option<Arc<StagedFileDiff>> {
        let key = normalize_store_key(path);
        self.files
            .get(&key)
            .or_else(|| self.files.get(path))
            .map(Arc::clone)
    }

    /// Returns cheap `Arc` handles to every currently staged file diff in deterministic path order.
    #[must_use]
    pub fn list_arcs(&self) -> Vec<Arc<StagedFileDiff>> {
        self.files.values().map(Arc::clone).collect()
    }

    /// Captures a cheap copy-on-write snapshot of the current staged diff store for rollback.
    #[must_use]
    pub fn snapshot(&self) -> StagedDiffSnapshot {
        StagedDiffSnapshot {
            files: self.files.clone(),
            total_bytes: self.total_bytes,
        }
    }

    /// Restores the store to a previously captured [`StagedDiffSnapshot`], discarding any
    /// subsequent staged edits without touching disk.
    pub fn restore(&mut self, snapshot: StagedDiffSnapshot) {
        self.files = snapshot.files;
        self.total_bytes = snapshot.total_bytes;
    }

    /// Returns the current in-memory staged text for `path`, if staged.
    #[must_use]
    pub fn staged_text_for(&self, path: &Path) -> Option<&str> {
        self.get(path).map(|f| f.staged_text.as_str())
    }

    /// Applies exact Search & Replace `blocks` to `raw_path` **strictly in memory** after
    /// enforcing [`SecurityPolicy`], [`MAX_STAGED_FILES`], and [`MAX_STAGED_STORE_BYTES`]. Never
    /// writes to disk!
    ///
    /// Supports creating a brand-new staged file when the target does not yet exist on disk and
    /// the first [`PatchBlock`] has an empty `search` string (with non-empty `replace` content).
    ///
    /// When `baseline_override` is `Some(text)` and the file is not yet staged, uses `text`
    /// (for example, unsaved open editor buffer contents) as the baseline instead of reading disk.
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError::SecurityBlocked`] for protected files,
    /// [`AgentsError::PermissionDenied`] for paths escaping `workspace_root`,
    /// [`AgentsError::Config`] when a `search` block is invalid/missing/ambiguous or when store
    /// byte/file limits would be exceeded, or [`AgentsError::Io`] if reading the baseline fails.
    pub fn stage_patch(
        &mut self,
        workspace_root: &Path,
        raw_path: &str,
        blocks: &[PatchBlock],
        baseline_override: Option<String>,
        policy: &SecurityPolicy,
    ) -> Result<PatchStageResult, AgentsError> {
        if blocks.is_empty() {
            return Err(AgentsError::Config(
                "patch_file requires at least one search/replace block".to_owned(),
            ));
        }

        let resolved = resolve_workspace_path(workspace_root, raw_path)?;
        if let Err(reason) = policy.check_path(Some(workspace_root), &resolved) {
            return Err(AgentsError::SecurityBlocked(format!(
                "patch_file blocked '{}': {reason}",
                display_relative(workspace_root, &resolved)
            )));
        }

        let key = normalize_store_key(&resolved);
        let display_path = display_relative(workspace_root, &resolved);

        let (original_text, mut working_text, is_new_file) =
            if let Some(existing) = self.files.get(&key) {
                (
                    existing.original_text.clone(),
                    existing.staged_text.clone(),
                    existing.is_new_file,
                )
            } else if let Some(text) = baseline_override {
                let new_file = !resolved.exists() && text.is_empty();
                (text.clone(), text, new_file)
            } else {
                match fs::metadata(&resolved) {
                    Ok(_) => {
                        let baseline = read_baseline_text(&resolved)?;
                        (baseline.clone(), baseline, false)
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        if blocks.first().is_some_and(|b| b.search.is_empty()) {
                            (String::new(), String::new(), true)
                        } else {
                            return Err(AgentsError::Io(err));
                        }
                    }
                    Err(err) => return Err(AgentsError::Io(err)),
                }
            };

        let mut total_replacements = 0usize;
        for (idx, block) in blocks.iter().enumerate() {
            if block.replace.as_bytes().contains(&0) {
                return Err(AgentsError::Config(format!(
                    "patch_file block #{} contains binary NUL byte for '{display_path}'",
                    idx + 1
                )));
            }

            if block.search.is_empty() {
                if is_new_file && working_text.is_empty() {
                    if block.replace.is_empty() {
                        return Err(AgentsError::Config(format!(
                            "patch_file block #{} for new file '{display_path}' must provide non-empty replacement content",
                            idx + 1
                        )));
                    }
                    working_text = block.replace.clone();
                    total_replacements = total_replacements.saturating_add(1);
                } else {
                    return Err(AgentsError::Config(format!(
                        "patch_file block #{} has an empty `search` string (only allowed when creating a new file)",
                        idx + 1
                    )));
                }
            } else {
                let match_count = working_text.matches(&block.search).count();
                if match_count == 0 {
                    return Err(AgentsError::Config(format!(
                        "patch_file block #{} failed on '{display_path}': exact search block not found; call read_file to verify exact lines and indentation",
                        idx + 1
                    )));
                }
                if match_count > 1 && !block.replace_all {
                    return Err(AgentsError::Config(format!(
                        "patch_file block #{} is ambiguous on '{display_path}': matched {match_count} locations (include more surrounding context lines or set replace_all = true)",
                        idx + 1
                    )));
                }

                if block.replace_all {
                    working_text = working_text.replace(&block.search, &block.replace);
                    total_replacements = total_replacements.saturating_add(match_count);
                } else {
                    working_text = working_text.replacen(&block.search, &block.replace, 1);
                    total_replacements = total_replacements.saturating_add(1);
                }
            }

            if working_text.len() > MAX_PATCH_FILE_BYTES {
                return Err(AgentsError::Config(format!(
                    "patch_file result for '{display_path}' exceeds {MAX_PATCH_FILE_BYTES}-byte limit"
                )));
            }
        }

        let hunks = compute_line_hunks(&original_text, &working_text);
        let pending_hunks = hunks.len();

        let diff_preview = if hunks.is_empty() {
            if let Some(removed) = self.files.remove(&key) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.estimated_bytes());
            }
            String::from("(no net changes after patch)")
        } else {
            let entry = StagedFileDiff {
                path: key.clone(),
                display_path: display_path.clone(),
                original_text,
                staged_text: working_text,
                hunks,
                is_new_file,
            };
            let preview = entry.render_unified_diff(crate::bounds::MAX_TOOL_OUTPUT_BYTES);
            self.insert_entry_bounded(key, entry, &display_path)?;
            preview
        };

        Ok(PatchStageResult {
            path: display_path,
            blocks_applied: blocks.len(),
            replacements: total_replacements,
            pending_hunks,
            diff_preview,
        })
    }

    /// Stages a complete replacement `new_text` for `path` against `baseline_text` in memory
    /// (for example, from Code Assist proposed code edits) after enforcing [`SecurityPolicy`],
    /// [`MAX_STAGED_FILES`], and [`MAX_STAGED_STORE_BYTES`].
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError::SecurityBlocked`] if `path` is protected by `policy`, or
    /// [`AgentsError::Config`] if per-file or total store limits are exceeded.
    pub fn stage_full_replacement(
        &mut self,
        workspace_root: Option<&Path>,
        path: &Path,
        baseline_text: String,
        new_text: String,
        policy: &SecurityPolicy,
    ) -> Result<usize, AgentsError> {
        if let Err(reason) = policy.check_path(workspace_root, path) {
            return Err(AgentsError::SecurityBlocked(format!(
                "staging diff blocked '{}': {reason}",
                path.display()
            )));
        }
        if new_text.len() > MAX_PATCH_FILE_BYTES || baseline_text.len() > MAX_PATCH_FILE_BYTES {
            return Err(AgentsError::Config(format!(
                "staged replacement for '{}' exceeds {MAX_PATCH_FILE_BYTES}-byte per-file limit",
                path.display()
            )));
        }
        let key = normalize_store_key(path);
        let display_path = workspace_root.map_or_else(
            || path.to_string_lossy().replace('\\', "/"),
            |root| display_relative(root, path),
        );
        let is_new_file = self
            .files
            .get(&key)
            .map_or_else(|| !path.exists() && baseline_text.is_empty(), |e| e.is_new_file);
        let hunks = compute_line_hunks(&baseline_text, &new_text);
        let count = hunks.len();
        if count == 0 {
            if let Some(removed) = self.files.remove(&key) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.estimated_bytes());
            }
        } else {
            let entry = StagedFileDiff {
                path: key.clone(),
                display_path: display_path.clone(),
                original_text: baseline_text,
                staged_text: new_text,
                hunks,
                is_new_file,
            };
            self.insert_entry_bounded(key, entry, &display_path)?;
        }
        Ok(count)
    }

    fn insert_entry_bounded(
        &mut self,
        key: PathBuf,
        entry: StagedFileDiff,
        display_path: &str,
    ) -> Result<(), AgentsError> {
        let existing_bytes = self
            .files
            .get(&key)
            .map_or(0, |existing| existing.estimated_bytes());
        let is_new_key = !self.files.contains_key(&key);
        if is_new_key && self.files.len() >= MAX_STAGED_FILES {
            return Err(AgentsError::Config(format!(
                "staging diff for '{display_path}' exceeds {MAX_STAGED_FILES}-file staged diff store limit"
            )));
        }

        let new_bytes = entry.estimated_bytes();
        let projected_total = self
            .total_bytes
            .saturating_sub(existing_bytes)
            .saturating_add(new_bytes);
        if projected_total > MAX_STAGED_STORE_BYTES {
            return Err(AgentsError::Config(format!(
                "staging diff for '{display_path}' would use {projected_total} bytes, exceeding {MAX_STAGED_STORE_BYTES}-byte staged diff store limit"
            )));
        }

        self.files.insert(key, Arc::new(entry));
        self.total_bytes = projected_total;
        Ok(())
    }

    /// Accepts a single pending hunk (`hunk_id`) in `path`, advancing that file's committed
    /// baseline text while preserving any remaining pending hunks with freshly updated line indices.
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError::Config`] if the file or hunk ID is not found.
    pub fn accept_hunk(
        &mut self,
        path: &Path,
        hunk_id: u64,
    ) -> Result<HunkDecisionOutcome, AgentsError> {
        let key = normalize_store_key(path);
        let entry_arc = self.files.get_mut(&key).ok_or_else(|| {
            AgentsError::Config(format!("no staged diff found for '{}'", path.display()))
        })?;
        let old_bytes = entry_arc.estimated_bytes();
        let hunk_idx = entry_arc
            .hunks
            .iter()
            .position(|h| h.id == hunk_id)
            .ok_or_else(|| AgentsError::Config(format!("staged hunk #{hunk_id} not found")))?;

        let entry = Arc::make_mut(entry_arc);
        let hunk = entry.hunks[hunk_idx].clone();
        let new_baseline = apply_single_hunk_to_lines(
            &entry.original_text,
            hunk.old_start_line,
            hunk.old_line_count,
            &hunk.added_lines,
        );
        let display_path = entry.display_path.clone();
        let entry_path = entry.path.clone();

        entry.original_text = new_baseline.clone();
        entry.hunks = compute_line_hunks(&entry.original_text, &entry.staged_text);
        let remaining_hunks = entry.hunks.len();
        let new_bytes = entry.estimated_bytes();
        if remaining_hunks == 0 {
            self.files.remove(&key);
            self.total_bytes = self.total_bytes.saturating_sub(old_bytes);
        } else {
            self.total_bytes = self
                .total_bytes
                .saturating_sub(old_bytes)
                .saturating_add(new_bytes);
        }

        Ok(HunkDecisionOutcome {
            path: entry_path,
            display_path,
            committed_text: Some(new_baseline),
            remaining_hunks,
        })
    }

    /// Rejects a single pending hunk (`hunk_id`) in `path`, rolling back ONLY that hunk in the
    /// staged overlay while leaving the committed baseline and disk completely untouched.
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError::Config`] if the file or hunk ID is not found.
    pub fn reject_hunk(
        &mut self,
        path: &Path,
        hunk_id: u64,
    ) -> Result<HunkDecisionOutcome, AgentsError> {
        let key = normalize_store_key(path);
        let entry_arc = self.files.get_mut(&key).ok_or_else(|| {
            AgentsError::Config(format!("no staged diff found for '{}'", path.display()))
        })?;
        let old_bytes = entry_arc.estimated_bytes();
        let hunk_idx = entry_arc
            .hunks
            .iter()
            .position(|h| h.id == hunk_id)
            .ok_or_else(|| AgentsError::Config(format!("staged hunk #{hunk_id} not found")))?;

        let entry = Arc::make_mut(entry_arc);
        let hunk = entry.hunks[hunk_idx].clone();
        let new_staged = apply_single_hunk_to_lines(
            &entry.staged_text,
            hunk.new_start_line,
            hunk.new_line_count,
            &hunk.removed_lines,
        );
        let display_path = entry.display_path.clone();
        let entry_path = entry.path.clone();

        entry.staged_text = new_staged;
        entry.hunks = compute_line_hunks(&entry.original_text, &entry.staged_text);
        let remaining_hunks = entry.hunks.len();
        let new_bytes = entry.estimated_bytes();
        if remaining_hunks == 0 {
            self.files.remove(&key);
            self.total_bytes = self.total_bytes.saturating_sub(old_bytes);
        } else {
            self.total_bytes = self
                .total_bytes
                .saturating_sub(old_bytes)
                .saturating_add(new_bytes);
        }

        Ok(HunkDecisionOutcome {
            path: entry_path,
            display_path,
            committed_text: None,
            remaining_hunks,
        })
    }

    /// Accepts all pending hunks for a single file, removing it from the staging store and
    /// returning its final approved text.
    #[must_use]
    pub fn accept_file(&mut self, path: &Path) -> Option<ApprovedFileEdit> {
        let key = normalize_store_key(path);
        let entry = self.files.remove(&key)?;
        self.total_bytes = self.total_bytes.saturating_sub(entry.estimated_bytes());
        let diff = Arc::try_unwrap(entry).unwrap_or_else(|arc| (*arc).clone());
        Some(ApprovedFileEdit {
            path: diff.path,
            display_path: diff.display_path,
            content: diff.staged_text,
        })
    }

    /// Accepts all pending hunks across every staged file, clearing the store and returning
    /// every approved file edit for atomic persistence.
    #[must_use]
    pub fn accept_all_files(&mut self) -> Vec<ApprovedFileEdit> {
        self.total_bytes = 0;
        std::mem::take(&mut self.files)
            .into_values()
            .map(|entry| {
                let diff = Arc::try_unwrap(entry).unwrap_or_else(|arc| (*arc).clone());
                ApprovedFileEdit {
                    path: diff.path,
                    display_path: diff.display_path,
                    content: diff.staged_text,
                }
            })
            .collect()
    }

    /// Rejects all pending hunks for a single file (rolling it back cleanly with zero disk writes).
    pub fn reject_file(&mut self, path: &Path) -> bool {
        let key = normalize_store_key(path);
        if let Some(removed) = self.files.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(removed.estimated_bytes());
            true
        } else {
            false
        }
    }

    /// Rejects and rolls back every staged hunk across all files (zero disk writes).
    pub fn reject_all_files(&mut self) -> usize {
        let count = self.files.len();
        self.files.clear();
        self.total_bytes = 0;
        count
    }
}

/// Computes minimal ordered non-overlapping line-level [`DiffHunk`]s between `original` and
/// `staged` using `similar::TextDiff::from_lines`.
#[must_use]
pub fn compute_line_hunks(original: &str, staged: &str) -> Vec<DiffHunk> {
    if original == staged {
        return Vec::new();
    }

    let diff = TextDiff::from_lines(original, staged);
    let mut hunks = Vec::new();
    let mut old_line = 0usize;
    let mut new_line = 0usize;

    let mut cur_old_start: Option<usize> = None;
    let mut cur_new_start: Option<usize> = None;
    let mut removed: Vec<String> = Vec::new();
    let mut added: Vec<String> = Vec::new();

    let flush_hunk = |hunks: &mut Vec<DiffHunk>,
                      cur_old_start: &mut Option<usize>,
                      cur_new_start: &mut Option<usize>,
                      removed: &mut Vec<String>,
                      added: &mut Vec<String>| {
        if let (Some(os), Some(ns)) = (cur_old_start.take(), cur_new_start.take()) {
            let rem = std::mem::take(removed);
            let add = std::mem::take(added);
            if !rem.is_empty() || !add.is_empty() {
                hunks.push(DiffHunk {
                    id: NEXT_HUNK_ID.fetch_add(1, Ordering::Relaxed),
                    old_start_line: os,
                    old_line_count: rem.len(),
                    new_start_line: ns,
                    new_line_count: add.len(),
                    removed_lines: rem,
                    added_lines: add,
                    status: HunkStatus::Pending,
                });
            }
        }
    };

    for change in diff.iter_all_changes() {
        match change.tag() {
            ChangeTag::Equal => {
                flush_hunk(
                    &mut hunks,
                    &mut cur_old_start,
                    &mut cur_new_start,
                    &mut removed,
                    &mut added,
                );
                old_line += 1;
                new_line += 1;
            }
            ChangeTag::Delete => {
                if cur_old_start.is_none() {
                    cur_old_start = Some(old_line);
                    cur_new_start = Some(new_line);
                }
                removed.push(change.value().to_owned());
                old_line += 1;
            }
            ChangeTag::Insert => {
                if cur_old_start.is_none() {
                    cur_old_start = Some(old_line);
                    cur_new_start = Some(new_line);
                }
                added.push(change.value().to_owned());
                new_line += 1;
            }
        }
    }

    flush_hunk(
        &mut hunks,
        &mut cur_old_start,
        &mut cur_new_start,
        &mut removed,
        &mut added,
    );

    hunks
}

fn split_lines_preserving_endings(text: &str) -> Vec<&str> {
    if text.is_empty() {
        Vec::new()
    } else {
        text.split_inclusive('\n').collect()
    }
}

fn apply_single_hunk_to_lines(
    source: &str,
    start_line: usize,
    remove_count: usize,
    insert_lines: &[String],
) -> String {
    let lines = split_lines_preserving_endings(source);
    let clamped_start = start_line.min(lines.len());
    let clamped_end = clamped_start.saturating_add(remove_count).min(lines.len());

    let mut out = String::with_capacity(source.len());
    for line in &lines[..clamped_start] {
        out.push_str(line);
    }
    for line in insert_lines {
        out.push_str(line);
    }
    for line in &lines[clamped_end..] {
        out.push_str(line);
    }
    out
}

fn read_baseline_text(path: &Path) -> Result<String, AgentsError> {
    let meta = fs::metadata(path)?;
    if meta.len() > MAX_PATCH_FILE_BYTES as u64 {
        return Err(AgentsError::Config(format!(
            "refusing to patch file larger than {MAX_PATCH_FILE_BYTES} bytes: {}",
            path.display()
        )));
    }
    let bytes = fs::read(path)?;
    if bytes.contains(&0) {
        return Err(AgentsError::Config(format!(
            "refusing to patch binary file '{}'",
            path.display()
        )));
    }
    String::from_utf8(bytes)
        .map_err(|_| AgentsError::Config(format!("file '{}' is not valid UTF-8", path.display())))
}

fn normalize_store_key(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    // For non-existent staged new files, canonicalize the deepest existing ancestor and append
    // the remaining normal components so lookups match regardless of ancestor symlinks.
    let mut tail = Vec::new();
    let mut cur = path;
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            tail.push(name.to_os_string());
        } else {
            break;
        }
        if parent.as_os_str().is_empty() {
            break;
        }
        if let Ok(mut canon) = fs::canonicalize(parent) {
            for seg in tail.into_iter().rev() {
                canon.push(seg);
            }
            return canon;
        }
        cur = parent;
    }
    // Fallback lexical normalization without panicking.
    let mut normalized = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage_patch_never_writes_disk_and_supports_partial_hunk_accept_and_reject() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let file = root.join("lib.rs");
        let original = "fn alpha() -> i32 {\n    1\n}\n\nfn beta() -> i32 {\n    2\n}\n\nfn gamma() -> i32 {\n    3\n}\n";
        fs::write(&file, original).expect("seed lib.rs");

        let policy = SecurityPolicy::default();
        let mut store = StagedDiffStore::new();

        // Stage 3 disjoint Search & Replace blocks in memory.
        let res = store
            .stage_patch(
                root,
                "lib.rs",
                &[
                    PatchBlock {
                        search: "fn alpha() -> i32 {\n    1\n}".to_owned(),
                        replace: "fn alpha() -> i32 {\n    10\n}".to_owned(),
                        replace_all: false,
                    },
                    PatchBlock {
                        search: "fn beta() -> i32 {\n    2\n}".to_owned(),
                        replace: "fn beta() -> i32 {\n    20\n}".to_owned(),
                        replace_all: false,
                    },
                    PatchBlock {
                        search: "fn gamma() -> i32 {\n    3\n}".to_owned(),
                        replace: "fn gamma() -> i32 {\n    30\n}".to_owned(),
                        replace_all: false,
                    },
                ],
                None,
                &policy,
            )
            .expect("stage patch");
        assert_eq!(res.blocks_applied, 3);
        assert_eq!(res.pending_hunks, 3);

        // Disk file MUST remain 100% untouched!
        assert_eq!(fs::read_to_string(&file).expect("read disk"), original);

        // Accept hunk #2 (beta -> 20), reject hunk #1 (alpha stays 1), then accept hunk #3 (gamma -> 30).
        let hunks_initial = store.get(&file).expect("staged").hunks.clone();
        assert_eq!(hunks_initial.len(), 3);

        let accept_beta = store
            .accept_hunk(&file, hunks_initial[1].id)
            .expect("accept hunk 2");
        assert_eq!(accept_beta.remaining_hunks, 2);
        let committed_after_beta = accept_beta.committed_text.expect("committed text");
        assert!(committed_after_beta.contains("    1\n"));
        assert!(committed_after_beta.contains("    20\n"));
        assert!(committed_after_beta.contains("    3\n"));

        // Reject alpha (now hunk index 0 in freshly recomputed hunks).
        let hunks_after_beta = store.get(&file).expect("staged").hunks.clone();
        assert_eq!(hunks_after_beta.len(), 2);
        let reject_alpha = store
            .reject_hunk(&file, hunks_after_beta[0].id)
            .expect("reject hunk 1");
        assert!(reject_alpha.committed_text.is_none());
        assert_eq!(reject_alpha.remaining_hunks, 1);

        // Accept remaining gamma hunk.
        let last_hunk_id = store.get(&file).expect("staged").hunks[0].id;
        let accept_gamma = store.accept_hunk(&file, last_hunk_id).expect("accept gamma");
        assert_eq!(accept_gamma.remaining_hunks, 0);
        assert!(store.is_empty());

        let final_text = accept_gamma.committed_text.expect("final committed text");
        assert_eq!(
            final_text,
            "fn alpha() -> i32 {\n    1\n}\n\nfn beta() -> i32 {\n    20\n}\n\nfn gamma() -> i32 {\n    30\n}\n"
        );
        // Disk STILL untouched until host commits atomically.
        assert_eq!(fs::read_to_string(&file).expect("read disk"), original);
    }

    #[test]
    fn stage_patch_rejects_ambiguous_missing_and_sensitive_files_and_supports_full_rollback() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let code = root.join("dup.rs");
        let env_file = root.join(".env");
        fs::write(&code, "let x = 1;\nlet x = 1;\n").expect("write dup.rs");
        fs::write(&env_file, "API_KEY=secret\n").expect("write .env");

        let policy = SecurityPolicy::default();
        let mut store = StagedDiffStore::new();

        // Sensitive file blocked by SecurityPolicy.
        let blocked = store.stage_patch(
            root,
            ".env",
            &[PatchBlock {
                search: "API_KEY=secret".to_owned(),
                replace: "API_KEY=other".to_owned(),
                replace_all: false,
            }],
            None,
            &policy,
        );
        assert!(matches!(blocked, Err(AgentsError::SecurityBlocked(_))));

        // Ambiguous match rejected unless replace_all = true.
        let ambig = store.stage_patch(
            root,
            "dup.rs",
            &[PatchBlock {
                search: "let x = 1;".to_owned(),
                replace: "let x = 2;".to_owned(),
                replace_all: false,
            }],
            None,
            &policy,
        );
        assert!(matches!(ambig, Err(AgentsError::Config(_))));

        // Missing search block rejected cleanly.
        let missing = store.stage_patch(
            root,
            "dup.rs",
            &[PatchBlock {
                search: "does_not_exist".to_owned(),
                replace: "nope".to_owned(),
                replace_all: false,
            }],
            None,
            &policy,
        );
        assert!(matches!(missing, Err(AgentsError::Config(_))));

        // Explicit replace_all stages cleanly, and reject_all rolls back completely.
        let staged = store
            .stage_patch(
                root,
                "dup.rs",
                &[PatchBlock {
                    search: "let x = 1;".to_owned(),
                    replace: "let x = 2;".to_owned(),
                    replace_all: true,
                }],
                None,
                &policy,
            )
            .expect("replace_all stage");
        assert_eq!(staged.replacements, 2);
        assert_eq!(store.staged_file_count(), 1);
        assert_eq!(store.reject_all_files(), 1);
        assert!(store.is_empty());
        assert_eq!(
            fs::read_to_string(&code).expect("disk unchanged"),
            "let x = 1;\nlet x = 1;\n"
        );
    }

    #[test]
    fn stage_patch_supports_new_file_creation_readback_arc_access_and_snapshot_rollback() {
        use crate::file_tools::{atomic_write_text_file_in_workspace, safe_read_file_lines_with_staged};

        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let policy = SecurityPolicy::default();
        let mut store = StagedDiffStore::new();

        // Capture empty snapshot before staging.
        let snap_empty = store.snapshot();
        assert_eq!(store.file_count(), 0);
        assert_eq!(store.total_bytes(), 0);

        // Stage a brand-new file inside a non-existent subdirectory using empty `search`.
        let staged = store
            .stage_patch(
                root,
                "src/new_mod/helper.rs",
                &[PatchBlock {
                    search: String::new(),
                    replace: "pub fn answer() -> u32 {\n    42\n}\n".to_owned(),
                    replace_all: false,
                }],
                None,
                &policy,
            )
            .expect("stage new file");
        assert_eq!(staged.path, "src/new_mod/helper.rs");
        assert_eq!(staged.pending_hunks, 1);
        assert!(staged.diff_preview.contains("--- /dev/null"));
        assert!(!root.join("src/new_mod/helper.rs").exists());

        let arc = store
            .get_arc(&root.join("src/new_mod/helper.rs"))
            .expect("get_arc new file");
        assert!(arc.is_new_file);
        assert_eq!(arc.original_text, "");
        assert!(arc.staged_text.contains("42"));
        assert_eq!(store.list_arcs().len(), 1);
        assert_eq!(store.file_count(), 1);
        assert!(store.total_bytes() > 0);

        // Transparent read-back of the staged new file via safe_read_file_lines_with_staged.
        let read_back = safe_read_file_lines_with_staged(
            root,
            "src/new_mod/helper.rs",
            Some(1),
            Some(10),
            &policy,
            Some(&store),
        )
        .expect("read back staged new file");
        assert!(read_back.content.contains("42"));

        // Follow-up patch on the already-staged new file preserves is_new_file and updates content.
        let snap_v1 = store.snapshot();
        let bytes_v1 = store.total_bytes();
        store
            .stage_patch(
                root,
                "src/new_mod/helper.rs",
                &[PatchBlock {
                    search: "42".to_owned(),
                    replace: "99".to_owned(),
                    replace_all: false,
                }],
                None,
                &policy,
            )
            .expect("update staged new file");
        assert!(store
            .get_arc(&root.join("src/new_mod/helper.rs"))
            .expect("updated")
            .staged_text
            .contains("99"));

        // Rollback to v1 snapshot restores old content and byte count cleanly (Arc copy-on-write).
        store.restore(snap_v1);
        assert_eq!(store.total_bytes(), bytes_v1);
        assert!(store
            .get(&root.join("src/new_mod/helper.rs"))
            .expect("restored v1")
            .staged_text
            .contains("42"));

        // Accepting and committing writes safely with parent dir creation.
        let approved = store
            .accept_file(&root.join("src/new_mod/helper.rs"))
            .expect("accept new file");
        assert_eq!(store.total_bytes(), 0);
        atomic_write_text_file_in_workspace(root, &approved.path, &approved.content)
            .expect("commit new file");
        assert_eq!(
            fs::read_to_string(root.join("src/new_mod/helper.rs")).expect("read committed"),
            "pub fn answer() -> u32 {\n    42\n}\n"
        );

        // Restoring empty snapshot clears everything cleanly.
        store.restore(snap_empty);
        assert!(store.is_empty());
        assert_eq!(store.total_bytes(), 0);

        // Creating a sensitive new file like `.env` is still blocked by SecurityPolicy.
        let blocked = store.stage_patch(
            root,
            ".env",
            &[PatchBlock {
                search: String::new(),
                replace: "SECRET=123\n".to_owned(),
                replace_all: false,
            }],
            None,
            &policy,
        );
        assert!(matches!(blocked, Err(AgentsError::SecurityBlocked(_))));
    }

    #[test]
    fn staged_diff_store_enforces_max_files_and_max_total_bytes_with_replacement_delta() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let policy = SecurityPolicy::default();

        // 1. Enforce MAX_STAGED_FILES = 64 while allowing updates to already-staged files.
        let mut store = StagedDiffStore::new();
        for i in 0..MAX_STAGED_FILES {
            let rel = format!("f{i}.rs");
            store
                .stage_patch(
                    root,
                    &rel,
                    &[PatchBlock {
                        search: String::new(),
                        replace: format!("pub const V{i}: usize = {i};\n"),
                        replace_all: false,
                    }],
                    None,
                    &policy,
                )
                .expect("within MAX_STAGED_FILES");
        }
        assert_eq!(store.file_count(), MAX_STAGED_FILES);

        // 65th distinct file must be rejected.
        let over_files = store.stage_patch(
            root,
            "overflow.rs",
            &[PatchBlock {
                search: String::new(),
                replace: "pub const OVER: usize = 1;\n".to_owned(),
                replace_all: false,
            }],
            None,
            &policy,
        );
        assert!(matches!(over_files, Err(AgentsError::Config(_))));
        assert_eq!(store.file_count(), MAX_STAGED_FILES);

        // Updating an already-staged file at the 64-file cap MUST still succeed.
        store
            .stage_patch(
                root,
                "f0.rs",
                &[PatchBlock {
                    search: "V0: usize = 0;".to_owned(),
                    replace: "V0: usize = 100;".to_owned(),
                    replace_all: false,
                }],
                None,
                &policy,
            )
            .expect("updating existing file at cap should succeed");

        // 2. Enforce MAX_STAGED_STORE_BYTES (16 MiB) accounting for replacement delta.
        let mut big_store = StagedDiffStore::new();
        let big_body = "a".repeat(3 * 1024 * 1024) + "\n"; // ~3 MiB -> ~6 MiB estimated w/ hunk
        // Two 3 MiB new files (~12 MiB total) fit under 16 MiB.
        for name in ["big1.txt", "big2.txt"] {
            big_store
                .stage_patch(
                    root,
                    name,
                    &[PatchBlock {
                        search: String::new(),
                        replace: big_body.clone(),
                        replace_all: false,
                    }],
                    None,
                    &policy,
                )
                .expect("within 16 MiB store cap");
        }
        assert!(big_store.total_bytes() <= MAX_STAGED_STORE_BYTES);

        // Updating big1.txt with the same size must succeed (net delta ~0 bytes!).
        let mut updated_body = big_body.clone();
        updated_body.replace_range(0..1, "b");
        big_store
            .stage_full_replacement(
                Some(root),
                &root.join("big1.txt"),
                String::new(),
                updated_body,
                &policy,
            )
            .expect("in-place replacement delta should stay within 16 MiB");

        // A third 3 MiB new file (~18 MiB total) must be rejected without mutating store state.
        let prev_bytes = big_store.total_bytes();
        let over_bytes = big_store.stage_patch(
            root,
            "big3.txt",
            &[PatchBlock {
                search: String::new(),
                replace: big_body,
                replace_all: false,
            }],
            None,
            &policy,
        );
        assert!(matches!(over_bytes, Err(AgentsError::Config(_))));
        assert_eq!(big_store.file_count(), 2);
        assert_eq!(big_store.total_bytes(), prev_bytes);
    }
}
