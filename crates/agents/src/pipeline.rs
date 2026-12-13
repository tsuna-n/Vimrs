//! Token-efficient structured AI Team Pipeline (**Planner → Coder → Reviewer**) with strict
//! role-scoped tool isolation, bounded inter-agent context compression, and a security-guarded
//! incremental Tree-sitter [`WorkspaceRepoMap`].
//!
//! # Phase 4 Architecture Guarantees
//! - **Zero `egui` deps**, **zero `unsafe`**, **zero `unwrap`/`expect`** in non-test code, and
//!   **0% idle CPU** (all orchestration is purely event/future-driven with `tokio::select!`).
//! - **Strict Role Tool Isolation** ([`ScopedToolExecutor`]):
//!   - [`PipelineRole::Planner`] (Read-Only): `read_file`, `list_directory`, `grep_search` (+ compact RepoMap).
//!   - [`PipelineRole::Coder`] (Patch-Only): `read_file`, `patch_file` (stages in-memory diffs into
//!     [`crate::staged_diff::StagedDiffStore`] with Auto-LSP feedback; disk stays untouched).
//!   - [`PipelineRole::Reviewer`] (Verify-Only): `read_file`, `grep_search`, `run_command` (gated
//!     through [`crate::exec_gate::ShellExecutionGate`]).
//! - **Strict Context Compression**: raw multi-agent reasoning transcripts are NEVER forwarded
//!   between roles. Only bounded structured contracts ([`ExecutionPlan`], [`CoderSubtaskInput`],
//!   [`CoderSubtaskSummary`] <= 8 KiB, [`ReviewFailureBrief`] <= 4 KiB, [`ReviewerInput`]) cross
//!   role boundaries.
//! - **Bounded Retries**: Coder ↔ Reviewer self-correction loops are strictly capped at
//!   [`MAX_REVIEW_RETRIES`] (`2` retries = at most 3 total attempts per subtask).

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use vimrs_config::{SecretRedactor, SecurityPolicy};
use vimrs_syntax::{
    RepoFileSummary, RepoMap, RepoMapStats, DEFAULT_REPO_MAP_MAX_BYTES, DEFAULT_REPO_MAP_MAX_FILES,
};

use crate::bounds::{truncate_with_head_tail_summary, MAX_TOOL_OUTPUT_BYTES};
use crate::endpoint_client::{
    ChatMessage, ChatRole, EndpointToolCall, EndpointToolSpec, EnterpriseEndpointClient,
};
use crate::error::AgentsError;
use crate::file_tools::resolve_workspace_path;
use crate::router::StopController;
use crate::staged_diff::PatchBlock;
use crate::tool_loop::{
    AgentTelemetrySnapshot, FileDiagnostic, TokenUsage, ToolCall, ToolDefinition, ToolObservation,
    ToolRegistry, MAX_AGENT_LOOP_HISTORY_BYTES, MAX_DIAGNOSTICS_IN_OBSERVATION,
};

/// Hard cap on Reviewer → Coder self-correction retries per subtask (initial attempt + 2 retries = 3 max).
pub const MAX_REVIEW_RETRIES: u32 = 2;

/// Maximum number of subtasks accepted from a Planner's [`ExecutionPlan`].
pub const MAX_PIPELINE_SUBTASKS: usize = 12;

/// Default UTF-8 byte budget for the compact Tree-sitter Repo Map sent to the Planner (`12 KiB`).
pub const DEFAULT_PLANNER_MAP_BYTES: usize = 12 * 1024;

/// Maximum UTF-8 byte size for a compressed [`CoderSubtaskSummary`] handed to the Reviewer (`8 KiB`).
pub const MAX_CODER_SUMMARY_BYTES: usize = 8 * 1024;

/// Maximum UTF-8 byte size for a concise [`ReviewFailureBrief`] looped back to the Coder (`4 KiB`).
pub const MAX_REVIEW_FAILURE_BRIEF_BYTES: usize = 4 * 1024;

/// Maximum UTF-8 byte size for target-file signatures injected into [`CoderSubtaskInput`] (`4 KiB`).
pub const MAX_TARGET_SIGNATURES_BYTES: usize = 4 * 1024;

/// Maximum UTF-8 byte size for prior completed subtask one-line summaries (`2 KiB`).
pub const MAX_PRIOR_SUMMARIES_BYTES: usize = 2 * 1024;

/// Maximum UTF-8 byte size for the compressed plan summary forwarded to Coder turns (`1 KiB`).
pub const MAX_PLAN_SUMMARY_BYTES: usize = 1024;

/// Maximum UTF-8 byte size for individual subtask text fields (`title` / `acceptance_criteria`).
pub const MAX_SUBTASK_TEXT_BYTES: usize = 1024;

/// Maximum number of target files recorded on a single [`SubtaskSpec`].
pub const MAX_TARGET_FILES_PER_SUBTASK: usize = 16;

/// Maximum number of modified files tracked in a [`CoderSubtaskSummary`].
pub const MAX_MODIFIED_FILES_PER_SUMMARY: usize = 32;

/// Maximum UTF-8 byte size for `ReviewerInput.auto_lsp_diagnostics` paths + messages (`4 KiB`).
pub const MAX_REVIEWER_DIAGNOSTICS_BYTES: usize = 4 * 1024;

/// Default per-turn timeout for Planner, Coder, and Reviewer model calls.
pub const DEFAULT_PIPELINE_STEP_TIMEOUT: Duration = Duration::from_secs(90);

/// Optional live progress/telemetry callback invoked on every pipeline phase transition.
pub type TelemetryCallback = Arc<dyn Fn(AgentTelemetrySnapshot) + Send + Sync>;

const PLANNER_ALLOWED_TOOLS: &[&str] = &["read_file", "list_directory", "grep_search", "repo_map"];
const CODER_ALLOWED_TOOLS: &[&str] = &["read_file", "patch_file"];
const REVIEWER_ALLOWED_TOOLS: &[&str] = &["read_file", "grep_search", "run_command"];

const MAX_OVERLAY_COPY_FILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_OVERLAY_TOTAL_COPY_BYTES: u64 = 64 * 1024 * 1024;
const MAX_OVERLAY_WALK_DEPTH: usize = 32;

static NEXT_OVERLAY_ID: AtomicU64 = AtomicU64::new(1);

// ---------------------------------------------------------------------------
// 0. Ephemeral Staged Verification Overlay (RAII Temp Workspace for Reviewer)
// ---------------------------------------------------------------------------

/// RAII ephemeral workspace overlay that materializes Coder's in-memory staged files from
/// [`crate::staged_diff::StagedDiffStore`] into an isolated temporary directory so Reviewer's
/// `run_command` verifies the **staged edits** without ever mutating the user's real workspace
/// on disk prior to explicit HITL approval.
///
/// Dropping [`StagedVerificationOverlay`] deletes the temporary overlay directory cleanly
/// (without following symlinks into `target/`).
#[derive(Debug)]
pub struct StagedVerificationOverlay {
    overlay_root: PathBuf,
    staged_file_count: usize,
}

impl Drop for StagedVerificationOverlay {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.overlay_root);
    }
}

impl StagedVerificationOverlay {
    /// Materializes `workspace_root` plus `staged_files` (`(workspace_relative_path, content)`)
    /// into a fresh, isolated temporary directory.
    ///
    /// - Skips `.git` completely so repository Git metadata can never be mutated.
    /// - Symlinks `target` / `node_modules` (on Unix) when untouched by staged edits so builds
    ///   and tests reuse compiled dependencies quickly without copying gigabytes.
    /// - Writes ONLY staged contents from RAM over their target relative paths (supporting new
    ///   files and nested subdirectories) while leaving `workspace_root` 100% untouched.
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError::PermissionDenied`] if any staged relative path escapes the overlay,
    /// or [`AgentsError::Io`] if creating or populating the temporary directory fails.
    pub fn materialize(
        workspace_root: &Path,
        staged_files: &[(PathBuf, String)],
    ) -> Result<Self, AgentsError> {
        let mut staged_rel_set = HashSet::with_capacity(staged_files.len());
        let mut staged_ancestors = HashSet::new();
        for (rel, _) in staged_files {
            validate_overlay_relative_path(rel)?;
            staged_rel_set.insert(rel.clone());
            let mut cur = rel.parent();
            while let Some(parent) = cur {
                if parent.as_os_str().is_empty() {
                    break;
                }
                staged_ancestors.insert(parent.to_path_buf());
                cur = parent.parent();
            }
        }

        let overlay_root = create_unique_overlay_dir()?;
        let overlay = Self {
            overlay_root: overlay_root.clone(),
            staged_file_count: staged_files.len(),
        };

        let mut copied_bytes = 0u64;
        if workspace_root.is_dir() {
            populate_overlay_dir(
                workspace_root,
                &overlay_root,
                Path::new(""),
                &staged_rel_set,
                &staged_ancestors,
                &mut copied_bytes,
                0,
            )?;
        }

        for (rel, content) in staged_files {
            let dst = overlay_root.join(rel);
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&dst, content)?;
        }

        Ok(overlay)
    }

    /// Returns the root path of the isolated temporary overlay workspace.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.overlay_root
    }

    /// Number of staged files materialized into this overlay.
    #[must_use]
    pub const fn staged_file_count(&self) -> usize {
        self.staged_file_count
    }
}

fn validate_overlay_relative_path(rel: &Path) -> Result<(), AgentsError> {
    if rel.as_os_str().is_empty() {
        return Err(AgentsError::PermissionDenied(
            "empty staged file path cannot be materialized into verification overlay".to_owned(),
        ));
    }
    for comp in rel.components() {
        if !matches!(comp, Component::Normal(_)) {
            return Err(AgentsError::PermissionDenied(format!(
                "refusing to materialize non-relative staged path '{}' into verification overlay",
                rel.display()
            )));
        }
    }
    Ok(())
}

fn create_unique_overlay_dir() -> Result<PathBuf, AgentsError> {
    let base = std::env::temp_dir();
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());

    for _ in 0..64 {
        let seq = NEXT_OVERLAY_ID.fetch_add(1, Ordering::Relaxed);
        let candidate = base.join(format!("vimrs-staged-verify-{pid}-{nanos}-{seq}"));
        match fs::create_dir(&candidate) {
            Ok(()) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = fs::set_permissions(&candidate, fs::Permissions::from_mode(0o700));
                }
                return Ok(candidate);
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(AgentsError::Io(err)),
        }
    }

    Err(AgentsError::Io(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "failed to allocate unique staged verification overlay directory",
    )))
}

fn populate_overlay_dir(
    src_dir: &Path,
    dst_dir: &Path,
    rel_dir: &Path,
    staged_rel_set: &HashSet<PathBuf>,
    staged_ancestors: &HashSet<PathBuf>,
    copied_bytes: &mut u64,
    depth: usize,
) -> Result<(), AgentsError> {
    if depth >= MAX_OVERLAY_WALK_DEPTH {
        return Ok(());
    }

    for entry_res in fs::read_dir(src_dir)? {
        let entry = entry_res?;
        let name = entry.file_name();
        if name == ".git" {
            continue;
        }
        let src_path = entry.path();
        let entry_rel = if rel_dir.as_os_str().is_empty() {
            PathBuf::from(&name)
        } else {
            rel_dir.join(&name)
        };
        let dst_path = dst_dir.join(&name);

        let ft = entry.file_type()?;
        if ft.is_symlink() {
            // Skip workspace symlinks so verification commands cannot follow escapes into host files.
            continue;
        }

        if ft.is_dir() {
            let is_heavy_cache_dir = name == "target" || name == "node_modules";
            if is_heavy_cache_dir && !staged_ancestors.contains(&entry_rel) {
                #[cfg(unix)]
                {
                    let _ = std::os::unix::fs::symlink(&src_path, &dst_path);
                }
                continue;
            }
            fs::create_dir_all(&dst_path)?;
            populate_overlay_dir(
                &src_path,
                &dst_path,
                &entry_rel,
                staged_rel_set,
                staged_ancestors,
                copied_bytes,
                depth.saturating_add(1),
            )?;
        } else if ft.is_file() {
            if staged_rel_set.contains(&entry_rel) {
                // Staged RAM content will be written in the final materialization pass.
                continue;
            }
            let file_len = entry.metadata().map_or(0, |m| m.len());
            if file_len <= MAX_OVERLAY_COPY_FILE_BYTES
                && copied_bytes.saturating_add(file_len) <= MAX_OVERLAY_TOTAL_COPY_BYTES
            {
                fs::copy(&src_path, &dst_path)?;
                *copied_bytes = copied_bytes.saturating_add(file_len);
            } else {
                #[cfg(unix)]
                {
                    let _ = std::os::unix::fs::symlink(&src_path, &dst_path);
                }
            }
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// 1. Security-Guarded Incremental WorkspaceRepoMap
// ---------------------------------------------------------------------------

/// Thread-safe, security-guarded wrapper around [`vimrs_syntax::RepoMap`].
///
/// Cloning [`WorkspaceRepoMap`] shares the same underlying `RwLock<RepoMap>` so the MCP server,
/// AI Team Pipeline, and editor buffer-save hooks all update and query one incremental index
/// without re-parsing unchanged files or ever opening [`SecurityPolicy`]-blocked paths.
#[derive(Clone, Debug)]
pub struct WorkspaceRepoMap {
    inner: Arc<RwLock<RepoMap>>,
}

impl Default for WorkspaceRepoMap {
    fn default() -> Self {
        Self::new(DEFAULT_REPO_MAP_MAX_FILES)
    }
}

impl WorkspaceRepoMap {
    /// Creates a new [`WorkspaceRepoMap`] bounded to `max_files` tracked summaries in RAM.
    #[must_use]
    pub fn new(max_files: usize) -> Self {
        Self {
            inner: Arc::new(RwLock::new(RepoMap::new(max_files))),
        }
    }

    /// Incrementally scans `workspace_root`, skipping `.gitignore` entries and every path
    /// rejected by `policy.is_blocked(...)` **before opening any file**.
    pub fn refresh(&self, workspace_root: &Path, policy: &SecurityPolicy) -> RepoMapStats {
        let mut guard = self
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.scan_workspace(workspace_root, |path| {
            policy.is_blocked(Some(workspace_root), path)
        })
    }

    /// Incrementally updates **only** `path` in the Repo Map after enforcing [`SecurityPolicy`].
    ///
    /// - If `path` is blocked by `policy`, removes any stale entry and returns `false` without
    ///   reading or indexing the file.
    /// - When `content_opt` is `Some(text)` (e.g. a staged in-memory diff or dirty editor buffer),
    ///   re-parses only if the content hash changed.
    /// - When `content_opt` is `None`, reads from disk if the file exists, or evicts it if deleted.
    pub fn on_file_modified(
        &self,
        workspace_root: &Path,
        path: &Path,
        content_opt: Option<&str>,
        policy: &SecurityPolicy,
    ) -> bool {
        let full_path = absolutize_in_workspace(workspace_root, path);
        let mut guard = self
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        if policy.is_blocked(Some(workspace_root), &full_path) {
            let _ = guard.remove_file(workspace_root, &full_path);
            return false;
        }

        match content_opt {
            Some(content) => guard.update_file_from_text(workspace_root, &full_path, content),
            None => {
                if full_path.is_file() {
                    guard.update_file_from_disk(workspace_root, &full_path)
                } else {
                    guard.remove_file(workspace_root, &full_path)
                }
            }
        }
    }

    /// Removes `path` from the tracked Repo Map (e.g. after a file deletion).
    pub fn remove_file(&self, workspace_root: &Path, path: &Path) -> bool {
        let full_path = absolutize_in_workspace(workspace_root, path);
        let mut guard = self
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.remove_file(workspace_root, &full_path)
    }

    /// Renders a compact, deterministic Repo Map outline strictly bounded to `max_bytes`
    /// (typically [`DEFAULT_PLANNER_MAP_BYTES`], 12 KiB) for the Planner role.
    #[must_use]
    pub fn render_for_planner(&self, max_bytes: usize) -> String {
        let guard = self
            .inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.render_compact(max_bytes)
    }

    /// Renders compact symbol signatures for a targeted list of workspace-relative file paths,
    /// strictly bounded to `max_bytes`.
    #[must_use]
    pub fn render_for_files(&self, rel_paths: &[&str], max_bytes: usize) -> String {
        let guard = self
            .inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.render_for_files(rel_paths, max_bytes)
    }

    /// Returns a cloned [`RepoFileSummary`] for a single workspace-relative path, if tracked.
    #[must_use]
    pub fn get(&self, rel_path: &str) -> Option<RepoFileSummary> {
        let guard = self
            .inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.get(rel_path).cloned()
    }

    /// Returns lightweight cache and memory statistics for the tracked Repo Map.
    #[must_use]
    pub fn stats(&self) -> RepoMapStats {
        let guard = self
            .inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.stats()
    }
}

// ---------------------------------------------------------------------------
// 2. Role-Scoped Tool Isolation
// ---------------------------------------------------------------------------

/// Strict execution role inside [`AiTeamPipeline`], each bound to a least-privilege tool allowlist.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PipelineRole {
    /// Read-only architecture and decomposition role (`read_file`, `list_directory`, `grep_search`).
    Planner,
    /// Patch-only implementation role executing one subtask at a time (`read_file`, `patch_file`).
    Coder,
    /// Verify-only review and test role (`read_file`, `grep_search`, `run_command`).
    Reviewer,
}

impl PipelineRole {
    /// Lowercase canonical identifier (`"planner"`, `"coder"`, `"reviewer"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Planner => "planner",
            Self::Coder => "coder",
            Self::Reviewer => "reviewer",
        }
    }

    /// Human-readable role name used in telemetry and error messages.
    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Planner => "Planner",
            Self::Coder => "Coder",
            Self::Reviewer => "Reviewer",
        }
    }

    /// Exact slice of tool names permitted for this role.
    #[must_use]
    pub const fn allowed_tools(self) -> &'static [&'static str] {
        match self {
            Self::Planner => PLANNER_ALLOWED_TOOLS,
            Self::Coder => CODER_ALLOWED_TOOLS,
            Self::Reviewer => REVIEWER_ALLOWED_TOOLS,
        }
    }

    /// Returns `true` if `tool_name` is explicitly permitted for this role.
    #[must_use]
    pub fn allows_tool(self, tool_name: &str) -> bool {
        self.allowed_tools().contains(&tool_name)
    }

    /// Returns `true` if `call` is explicitly permitted for this role.
    #[must_use]
    pub fn allows_call(self, call: &ToolCall) -> bool {
        self.allows_tool(call.tool_name())
    }

    /// Returns ONLY the [`ToolDefinition`] schemas exposed to this role.
    #[must_use]
    pub fn tool_definitions(self) -> Vec<ToolDefinition> {
        ToolRegistry::tool_definitions()
            .into_iter()
            .filter(|def| self.allows_tool(def.name))
            .collect()
    }
}

/// Role-scoped facade over [`ToolRegistry`] that enforces strict least-privilege tool isolation
/// before dispatching any tool call and incrementally refreshes [`WorkspaceRepoMap`] after
/// staged Coder patches.
pub struct ScopedToolExecutor {
    role: PipelineRole,
    agent_name: String,
    workspace_root: PathBuf,
    security_policy: Arc<RwLock<SecurityPolicy>>,
    registry: Arc<ToolRegistry>,
    repo_map: WorkspaceRepoMap,
    allowed_target_files: Option<BTreeSet<String>>,
    touched_files: RwLock<BTreeSet<String>>,
}

impl std::fmt::Debug for ScopedToolExecutor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScopedToolExecutor")
            .field("role", &self.role)
            .field("agent_name", &self.agent_name)
            .field("workspace_root", &self.workspace_root)
            .field("allowed_target_files", &self.allowed_target_files)
            .finish_non_exhaustive()
    }
}

impl ScopedToolExecutor {
    /// Constructs a new role-scoped executor bound to `role`.
    #[must_use]
    pub fn new(
        role: PipelineRole,
        workspace_root: PathBuf,
        security_policy: Arc<RwLock<SecurityPolicy>>,
        registry: Arc<ToolRegistry>,
        repo_map: WorkspaceRepoMap,
    ) -> Self {
        Self {
            role,
            agent_name: role.as_str().to_owned(),
            workspace_root,
            security_policy,
            registry,
            repo_map,
            allowed_target_files: None,
            touched_files: RwLock::new(BTreeSet::new()),
        }
    }

    /// Restricts `patch_file` calls executed through this [`ScopedToolExecutor`] to the normalized
    /// workspace-relative paths in `target_files` (no-op when `target_files` is empty).
    #[must_use]
    pub fn with_allowed_target_files(mut self, target_files: &[String]) -> Self {
        let mut set = BTreeSet::new();
        for raw in target_files {
            let norm = normalize_relative_display(raw);
            if !norm.is_empty() {
                set.insert(norm);
            }
        }
        self.allowed_target_files = if set.is_empty() { None } else { Some(set) };
        self
    }

    /// Returns the [`PipelineRole`] enforced by this executor.
    #[must_use]
    pub const fn role(&self) -> PipelineRole {
        self.role
    }

    /// Returns the exact slice of tool names permitted for this executor.
    #[must_use]
    pub const fn allowed_tools(&self) -> &'static [&'static str] {
        self.role.allowed_tools()
    }

    /// Returns the filtered [`ToolDefinition`] list visible to this role.
    #[must_use]
    pub fn tool_definitions(&self) -> Vec<ToolDefinition> {
        self.role.tool_definitions()
    }

    /// Executes `call` after verifying it belongs to `self.role.allowed_tools()`, enforcing
    /// `subtask.target_files` scope for Coder patches, serving Planner `repo_map` queries from
    /// the live incremental [`WorkspaceRepoMap`], and running Reviewer `run_command` inside an
    /// isolated [`StagedVerificationOverlay`] whenever staged edits exist.
    ///
    /// When [`PipelineRole::Coder`] succeeds with [`ToolCall::PatchFile`], records the modified
    /// workspace-relative path and incrementally updates [`WorkspaceRepoMap`] from the in-memory
    /// staged text without touching disk.
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError::PermissionDenied`] on role violations or subtask-scope violations.
    pub async fn execute(&self, call: ToolCall) -> Result<ToolObservation, AgentsError> {
        if !self.role.allows_call(&call) {
            return Err(AgentsError::PermissionDenied(format!(
                "role-violation: {} role is not allowed to invoke '{}' (allowed tools: {})",
                self.role.display_name(),
                call.tool_name(),
                self.role.allowed_tools().join(", ")
            )));
        }

        // Enforce Coder subtask `target_files` scoping before dispatching `patch_file`.
        if let ToolCall::PatchFile { path, .. } = &call {
            if let Some(allowed) = &self.allowed_target_files {
                let resolved = resolve_workspace_path(&self.workspace_root, path)?;
                let rel = display_relative_path(&self.workspace_root, &resolved);
                if !allowed.contains(&rel) {
                    let allowed_list = allowed.iter().cloned().collect::<Vec<_>>().join(", ");
                    return Err(AgentsError::PermissionDenied(format!(
                        "subtask-scope: {} role may only patch target_files [{allowed_list}], rejected '{rel}'",
                        self.role.display_name()
                    )));
                }
            }
        }

        // Planner `repo_map` queries directly use the pipeline's live incremental WorkspaceRepoMap.
        if let ToolCall::RepoMap { files, max_bytes } = call {
            let repo_map = self.repo_map.clone();
            let root = self.workspace_root.clone();
            let policy = self
                .security_policy
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let budget = max_bytes
                .unwrap_or(DEFAULT_PLANNER_MAP_BYTES)
                .clamp(256, DEFAULT_REPO_MAP_MAX_BYTES);
            let res = tokio::task::spawn_blocking(move || {
                if repo_map.stats().tracked_files == 0 {
                    let _ = repo_map.refresh(&root, &policy);
                }
                let rendered = match files.as_deref() {
                    Some(list) if !list.is_empty() => {
                        let refs: Vec<&str> = list.iter().map(String::as_str).collect();
                        repo_map.render_for_files(&refs, budget)
                    }
                    _ => repo_map.render_for_planner(budget),
                };
                if policy.redact_outgoing_secrets() {
                    let scrubbed = SecretRedactor::redact(&rendered);
                    truncate_with_head_tail_summary(&scrubbed, budget).into_owned()
                } else {
                    truncate_with_head_tail_summary(&rendered, budget).into_owned()
                }
            })
            .await;

            return Ok(match res {
                Ok(rendered) => ToolObservation {
                    tool_name: "repo_map",
                    ok: true,
                    output: rendered,
                    diagnostics: Vec::new(),
                },
                Err(err) => ToolObservation {
                    tool_name: "repo_map",
                    ok: false,
                    output: format!("Error: repo_map worker failed: {err}"),
                    diagnostics: Vec::new(),
                },
            });
        }

        // Reviewer `run_command` executes inside an isolated RAII StagedVerificationOverlay whenever
        // staged edits exist, verifying Coder's staged edits while real disk files stay untouched!
        if self.role == PipelineRole::Reviewer {
            if let ToolCall::RunCommand {
                command,
                args,
                working_dir,
                reason,
            } = call
            {
                return self
                    .execute_reviewer_command_with_overlay(command, args, working_dir, reason)
                    .await;
            }
        }

        let patched_raw_path = match &call {
            ToolCall::PatchFile { path, .. } => Some(path.clone()),
            _ => None,
        };

        let obs = self.registry.execute(&self.agent_name, call).await;

        if obs.ok {
            if let Some(raw_path) = patched_raw_path {
                self.record_staged_patch_and_refresh_map(&raw_path).await;
            }
        }

        Ok(obs)
    }

    async fn execute_reviewer_command_with_overlay(
        &self,
        command: String,
        args: Vec<String>,
        working_dir: Option<String>,
        reason: Option<String>,
    ) -> Result<ToolObservation, AgentsError> {
        let staged_entries = self.snapshot_staged_entries_for_overlay();
        if staged_entries.is_empty() {
            let obs = self
                .registry
                .execute(
                    &self.agent_name,
                    ToolCall::RunCommand {
                        command,
                        args,
                        working_dir,
                        reason,
                    },
                )
                .await;
            return Ok(obs);
        }

        let Some(gate) = self.registry.shell_gate().cloned() else {
            return Ok(ToolObservation {
                tool_name: "run_command",
                ok: false,
                output: "Error: run_command denied: human-in-the-loop ShellExecutionGate is not attached"
                    .to_owned(),
                diagnostics: Vec::new(),
            });
        };

        let rel_subdir = match working_dir
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(sub) => match resolve_workspace_path(&self.workspace_root, sub) {
                Ok(resolved) => {
                    let canonical_root = fs::canonicalize(&self.workspace_root)
                        .unwrap_or_else(|_| self.workspace_root.clone());
                    let rel = resolved
                        .strip_prefix(&canonical_root)
                        .or_else(|_| resolved.strip_prefix(&self.workspace_root))
                        .map(Path::to_path_buf)
                        .unwrap_or_default();
                    Some(rel)
                }
                Err(err) => {
                    return Ok(ToolObservation {
                        tool_name: "run_command",
                        ok: false,
                        output: truncate_with_head_tail_summary(
                            &format!("Error: {err}"),
                            MAX_TOOL_OUTPUT_BYTES,
                        )
                        .into_owned(),
                        diagnostics: Vec::new(),
                    });
                }
            },
            None => None,
        };

        let ws_root = self.workspace_root.clone();
        let overlay = match tokio::task::spawn_blocking(move || {
            StagedVerificationOverlay::materialize(&ws_root, &staged_entries)
        })
        .await
        {
            Ok(Ok(overlay)) => overlay,
            Ok(Err(err)) => {
                return Ok(ToolObservation {
                    tool_name: "run_command",
                    ok: false,
                    output: truncate_with_head_tail_summary(
                        &format!("Error: failed to materialize staged verification overlay: {err}"),
                        MAX_TOOL_OUTPUT_BYTES,
                    )
                    .into_owned(),
                    diagnostics: Vec::new(),
                });
            }
            Err(err) => {
                return Ok(ToolObservation {
                    tool_name: "run_command",
                    ok: false,
                    output: format!("Error: staged verification overlay worker failed: {err}"),
                    diagnostics: Vec::new(),
                });
            }
        };

        let effective_cwd = match rel_subdir {
            Some(rel) if !rel.as_os_str().is_empty() => overlay.root().join(rel),
            _ => overlay.root().to_path_buf(),
        };

        let exec_res = gate
            .request_and_execute(&self.agent_name, effective_cwd, command, args, reason, None)
            .await;

        // Explicitly drop the RAII overlay immediately after command completion so temp files are removed.
        drop(overlay);

        Ok(match exec_res {
            Ok(out) => {
                let raw = serde_json::to_string_pretty(&out).unwrap_or_else(|_| "{}".to_owned());
                ToolObservation {
                    tool_name: "run_command",
                    ok: out.exit_code == Some(0) && !out.timed_out,
                    output: truncate_with_head_tail_summary(&raw, MAX_TOOL_OUTPUT_BYTES)
                        .into_owned(),
                    diagnostics: Vec::new(),
                }
            }
            Err(err) => ToolObservation {
                tool_name: "run_command",
                ok: false,
                output: truncate_with_head_tail_summary(
                    &format!("Error: {err}"),
                    MAX_TOOL_OUTPUT_BYTES,
                )
                .into_owned(),
                diagnostics: Vec::new(),
            },
        })
    }

    fn snapshot_staged_entries_for_overlay(&self) -> Vec<(PathBuf, String)> {
        let store = self
            .registry
            .staged_diffs()
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let canonical_root = fs::canonicalize(&self.workspace_root)
            .unwrap_or_else(|_| self.workspace_root.clone());
        store
            .files()
            .filter_map(|entry| {
                let rel = entry
                    .path
                    .strip_prefix(&canonical_root)
                    .or_else(|_| entry.path.strip_prefix(&self.workspace_root))
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|_| PathBuf::from(normalize_relative_display(&entry.display_path)));
                if validate_overlay_relative_path(&rel).is_ok() {
                    Some((rel, entry.staged_text.clone()))
                } else {
                    None
                }
            })
            .collect()
    }

    /// Returns the sorted list of workspace-relative paths patched through this executor.
    #[must_use]
    pub fn touched_files(&self) -> Vec<String> {
        self.touched_files
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .cloned()
            .collect()
    }

    /// Runs configured Auto-LSP / Tree-sitter diagnostic checks over staged files.
    #[must_use]
    pub fn check_staged_diagnostics(&self) -> Vec<FileDiagnostic> {
        self.registry.check_all_staged_diagnostics()
    }

    async fn record_staged_patch_and_refresh_map(&self, raw_path: &str) {
        let Ok(resolved) = resolve_workspace_path(&self.workspace_root, raw_path) else {
            return;
        };

        let (display_path, staged_text) = {
            let store = self
                .registry
                .staged_diffs()
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match store.get(&resolved) {
                Some(entry) => (entry.display_path.clone(), Some(entry.staged_text.clone())),
                None => (display_relative_path(&self.workspace_root, &resolved), None),
            }
        };

        {
            let mut touched = self
                .touched_files
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            touched.insert(display_path);
        }

        let policy = self
            .security_policy
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let repo_map = self.repo_map.clone();
        let root = self.workspace_root.clone();

        let _ = tokio::task::spawn_blocking(move || {
            repo_map.on_file_modified(&root, &resolved, staged_text.as_deref(), &policy)
        })
        .await;
    }
}

// ---------------------------------------------------------------------------
// 3. Structured Handoff Contracts & Strict Context Compression
// ---------------------------------------------------------------------------

/// Atomic coding subtask emitted by the Planner and executed one at a time by the Coder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubtaskSpec {
    /// 1-based subtask identifier.
    pub id: u32,
    /// Short imperative subtask title.
    pub title: String,
    /// Workspace-relative files scoped to this subtask.
    pub target_files: Vec<String>,
    /// Concise acceptance criteria checked by the Reviewer.
    pub acceptance_criteria: String,
}

impl SubtaskSpec {
    /// Returns a strictly bounded and normalized copy of this subtask specification.
    #[must_use]
    pub fn into_bounded(mut self, redact: bool) -> Self {
        self.title = bound_and_redact(&self.title, MAX_SUBTASK_TEXT_BYTES, redact);
        self.acceptance_criteria =
            bound_and_redact(&self.acceptance_criteria, MAX_SUBTASK_TEXT_BYTES, redact);
        let mut seen = BTreeSet::new();
        let mut clean_files = Vec::new();
        for raw in self.target_files {
            if clean_files.len() >= MAX_TARGET_FILES_PER_SUBTASK {
                break;
            }
            let norm = bound_and_redact(&normalize_relative_display(&raw), 256, redact);
            if !norm.is_empty() && seen.insert(norm.clone()) {
                clean_files.push(norm);
            }
        }
        self.target_files = clean_files;
        self
    }

    /// Approximate UTF-8 byte footprint of this subtask payload.
    #[must_use]
    pub fn estimated_bytes(&self) -> usize {
        self.title
            .len()
            .saturating_add(self.acceptance_criteria.len())
            .saturating_add(self.target_files.iter().map(String::len).sum::<usize>())
    }
}

/// Structured execution plan produced by the Read-Only Planner role.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionPlan {
    /// High-level plan summary (compressed; never raw Planner chain-of-thought).
    pub summary: String,
    /// Ordered subtasks executed one at a time (strictly capped at [`MAX_PIPELINE_SUBTASKS`]).
    pub subtasks: Vec<SubtaskSpec>,
}

impl ExecutionPlan {
    /// Compresses this plan to [`MAX_PIPELINE_SUBTASKS`] subtasks and bounded summary fields.
    #[must_use]
    pub fn into_bounded(mut self, redact: bool) -> Self {
        self.summary = bound_and_redact(&self.summary, MAX_PLAN_SUMMARY_BYTES, redact);
        self.subtasks.truncate(MAX_PIPELINE_SUBTASKS);
        self.subtasks = self
            .subtasks
            .into_iter()
            .enumerate()
            .map(|(idx, mut sub)| {
                if sub.id == 0 {
                    sub.id = u32::try_from(idx.saturating_add(1)).unwrap_or(u32::MAX);
                }
                sub.into_bounded(redact)
            })
            .collect();
        self
    }
}

/// Compressed input handed to the Read-Only Planner role.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannerInput {
    /// User task objective.
    pub task: String,
    /// Compact Tree-sitter workspace Repo Map (`<= DEFAULT_PLANNER_MAP_BYTES` by default).
    pub repo_map: String,
    /// Number of tracked source files currently indexed in the Repo Map.
    pub tracked_files: usize,
    /// Total public/key symbol signatures extracted across tracked files.
    pub total_symbols: usize,
}

/// Output returned by [`PlannerModel::plan`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlannerOutput {
    /// Structured execution plan forwarded downstream (after compression).
    pub plan: ExecutionPlan,
    /// Token usage consumed during planning.
    pub usage: TokenUsage,
    /// Optional internal Planner reasoning transcript — **always discarded** by
    /// [`AiTeamPipeline`] and never forwarded to Coder or Reviewer roles.
    pub raw_transcript: Option<String>,
}

impl PlannerOutput {
    /// Creates a [`PlannerOutput`] with no raw transcript attached.
    #[must_use]
    pub const fn new(plan: ExecutionPlan, usage: TokenUsage) -> Self {
        Self {
            plan,
            usage,
            raw_transcript: None,
        }
    }
}

/// Strictly compressed input handed to the Patch-Only Coder role for a single subtask.
///
/// Contains NO raw Planner or Reviewer chat transcripts — only the compressed plan summary,
/// the single active [`SubtaskSpec`], targeted RepoMap symbol signatures, compact one-line
/// summaries of prior completed subtasks, and (on retry) the concise [`ReviewFailureBrief`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoderSubtaskInput {
    /// Compressed plan summary (`<= MAX_PLAN_SUMMARY_BYTES`).
    pub plan_summary: String,
    /// The single subtask assigned to this Coder invocation.
    pub subtask: SubtaskSpec,
    /// Relevant symbol signatures from [`WorkspaceRepoMap`] for `subtask.target_files` (`<= 4 KiB`).
    pub target_file_signatures: String,
    /// Concise single-line summaries of previously approved subtasks (`<= 2 KiB` total).
    pub prior_completed_summaries: Vec<String>,
    /// Concise failure brief from the previous Reviewer turn on retry (`<= 4 KiB`), or `None` on attempt 1.
    pub review_feedback: Option<ReviewFailureBrief>,
}

impl CoderSubtaskInput {
    /// Approximate UTF-8 byte footprint of the entire compressed Coder handoff payload.
    #[must_use]
    pub fn estimated_bytes(&self) -> usize {
        self.plan_summary
            .len()
            .saturating_add(self.subtask.estimated_bytes())
            .saturating_add(self.target_file_signatures.len())
            .saturating_add(
                self.prior_completed_summaries
                    .iter()
                    .map(String::len)
                    .sum::<usize>(),
            )
            .saturating_add(
                self.review_feedback
                    .as_ref()
                    .map_or(0, ReviewFailureBrief::estimated_bytes),
            )
    }
}

/// Output returned by [`CoderModel::implement_subtask`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CoderOutput {
    /// Concise summary of staged changes for this subtask.
    pub summary: String,
    /// Additional modified workspace-relative file paths reported by the Coder (merged with
    /// paths actually patched via [`ScopedToolExecutor`]).
    pub modified_files: Vec<String>,
    /// Token usage consumed during this Coder turn.
    pub usage: TokenUsage,
    /// Optional internal Coder reasoning transcript — **always discarded** by
    /// [`AiTeamPipeline`] and never forwarded to Reviewer or subsequent Coder turns.
    pub raw_transcript: Option<String>,
}

impl CoderOutput {
    /// Creates a [`CoderOutput`] with no raw transcript attached.
    #[must_use]
    pub const fn new(summary: String, modified_files: Vec<String>, usage: TokenUsage) -> Self {
        Self {
            summary,
            modified_files,
            usage,
            raw_transcript: None,
        }
    }
}

/// Strictly bounded summary of staged Coder edits handed to the Reviewer (`<= 8 KiB`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoderSubtaskSummary {
    /// Identifier of the subtask implemented.
    pub subtask_id: u32,
    /// Concise change summary (never raw Coder transcript).
    pub summary: String,
    /// Deduplicated workspace-relative paths modified in this subtask.
    pub modified_files: Vec<String>,
    /// Compact unified diff rendered directly from [`crate::staged_diff::StagedDiffStore`].
    pub compact_diff: String,
}

impl CoderSubtaskSummary {
    /// Approximate UTF-8 byte footprint of this compressed summary payload.
    #[must_use]
    pub fn estimated_bytes(&self) -> usize {
        self.summary
            .len()
            .saturating_add(self.compact_diff.len())
            .saturating_add(self.modified_files.iter().map(String::len).sum::<usize>())
    }

    /// Enforces a strict `max_bytes` UTF-8 budget (default [`MAX_CODER_SUMMARY_BYTES`], 8 KiB).
    #[must_use]
    pub fn into_bounded(mut self, max_bytes: usize, redact: bool) -> Self {
        let mut seen = BTreeSet::new();
        let mut files = Vec::new();
        let mut files_bytes = 0usize;
        let files_budget = if max_bytes >= 4 {
            max_bytes / 4
        } else {
            max_bytes
        };
        for raw in self.modified_files {
            if files.len() >= MAX_MODIFIED_FILES_PER_SUMMARY {
                break;
            }
            let mut norm = normalize_relative_display(&raw);
            if redact {
                norm = SecretRedactor::redact(&norm);
            }
            if norm.is_empty() {
                continue;
            }
            let avail = files_budget.saturating_sub(files_bytes);
            if avail == 0 {
                break;
            }
            if norm.len() > avail {
                if !files.is_empty() {
                    break;
                }
                norm = truncate_utf8_prefix(&norm, avail);
                if norm.is_empty() {
                    break;
                }
            }
            if !seen.insert(norm.clone()) {
                continue;
            }
            files_bytes = files_bytes.saturating_add(norm.len());
            files.push(norm);
        }
        self.modified_files = files;

        let remaining = max_bytes.saturating_sub(files_bytes);
        let summary_cap = (remaining / 4).clamp(64.min(remaining), 1024.min(remaining));
        self.summary = bound_and_redact(&self.summary, summary_cap, redact);
        let diff_budget = remaining.saturating_sub(self.summary.len());
        self.compact_diff = bound_and_redact(&self.compact_diff, diff_budget, redact);

        debug_assert!(self.estimated_bytes() <= max_bytes);
        self
    }
}

/// Strictly bounded failure feedback returned by the Reviewer on rejection (`<= 4 KiB`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewFailureBrief {
    /// 1-based attempt number that failed review (`1`, `2`, or `3`).
    pub attempt: u32,
    /// Concise failure summary explaining what must be fixed.
    pub summary: String,
    /// Relevant Auto-LSP / Tree-sitter diagnostics (`<= 16` items).
    pub diagnostics: Vec<FileDiagnostic>,
    /// Optional bounded test/command failure excerpt.
    pub test_output: Option<String>,
}

impl ReviewFailureBrief {
    /// Approximate UTF-8 byte footprint of this failure brief.
    #[must_use]
    pub fn estimated_bytes(&self) -> usize {
        let diag_bytes: usize = self
            .diagnostics
            .iter()
            .map(|d| d.path.len().saturating_add(d.message.len()))
            .sum();
        let test_bytes = self.test_output.as_ref().map_or(0, String::len);
        self.summary
            .len()
            .saturating_add(diag_bytes)
            .saturating_add(test_bytes)
    }

    /// Enforces a strict `max_bytes` UTF-8 budget (default [`MAX_REVIEW_FAILURE_BRIEF_BYTES`], 4 KiB).
    #[must_use]
    pub fn into_bounded(mut self, max_bytes: usize, redact: bool) -> Self {
        let diag_budget = max_bytes / 2;
        let mut bounded_diags = Vec::new();
        let mut diag_bytes = 0usize;
        for mut diag in self.diagnostics.into_iter().take(MAX_DIAGNOSTICS_IN_OBSERVATION) {
            diag.path = bound_and_redact(&diag.path, 160, redact);
            diag.message = bound_and_redact(&diag.message, 192, redact);
            let item_bytes = diag.path.len().saturating_add(diag.message.len());
            if diag_bytes.saturating_add(item_bytes) > diag_budget {
                break;
            }
            diag_bytes = diag_bytes.saturating_add(item_bytes);
            bounded_diags.push(diag);
        }
        self.diagnostics = bounded_diags;

        let remaining = max_bytes.saturating_sub(diag_bytes);
        if let Some(raw_test) = self.test_output.take() {
            let summary_cap = (remaining * 40 / 100).max(128.min(remaining));
            self.summary = bound_and_redact(&self.summary, summary_cap, redact);
            let test_budget = remaining.saturating_sub(self.summary.len());
            let bounded_test = bound_and_redact(&raw_test, test_budget, redact);
            if !bounded_test.is_empty() {
                self.test_output = Some(bounded_test);
            }
        } else {
            self.summary = bound_and_redact(&self.summary, remaining, redact);
        }

        debug_assert!(self.estimated_bytes() <= max_bytes);
        self
    }
}

/// Strictly compressed input handed to the Verify-Only Reviewer role.
///
/// Never receives raw Planner or Coder transcripts — only the active [`SubtaskSpec`], the
/// bounded [`CoderSubtaskSummary`], and current Auto-LSP/Tree-sitter diagnostics.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewerInput {
    /// Active subtask specification and acceptance criteria.
    pub subtask: SubtaskSpec,
    /// Compressed summary and staged diff produced by the Coder (`<= 8 KiB`).
    pub coder_summary: CoderSubtaskSummary,
    /// Incremental Auto-LSP / Tree-sitter diagnostics for modified/target staged files.
    pub auto_lsp_diagnostics: Vec<FileDiagnostic>,
}

impl ReviewerInput {
    /// Approximate UTF-8 byte footprint of this Reviewer handoff payload.
    #[must_use]
    pub fn estimated_bytes(&self) -> usize {
        let diag_bytes: usize = self
            .auto_lsp_diagnostics
            .iter()
            .map(|d| d.path.len().saturating_add(d.message.len()))
            .sum();
        self.subtask
            .estimated_bytes()
            .saturating_add(self.coder_summary.estimated_bytes())
            .saturating_add(diag_bytes)
    }
}

/// Structured verdict returned by the Verify-Only Reviewer role.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReviewerVerdict {
    /// Subtask satisfies acceptance criteria and has no blocking diagnostics or test failures.
    Approved {
        /// Concise approval notes.
        notes: String,
    },
    /// Subtask requires targeted fixes described in the bounded [`ReviewFailureBrief`].
    ChangesRequested(ReviewFailureBrief),
}

/// Output returned by [`ReviewerModel::review_subtask`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewerOutput {
    /// Approval or concise failure brief.
    pub verdict: ReviewerVerdict,
    /// Token usage consumed during this Reviewer turn.
    pub usage: TokenUsage,
    /// Optional internal Reviewer reasoning transcript — **always discarded** by
    /// [`AiTeamPipeline`] and never forwarded back to the Coder.
    pub raw_transcript: Option<String>,
}

impl ReviewerOutput {
    /// Creates a [`ReviewerOutput`] with no raw transcript attached.
    #[must_use]
    pub const fn new(verdict: ReviewerVerdict, usage: TokenUsage) -> Self {
        Self {
            verdict,
            usage,
            raw_transcript: None,
        }
    }
}

// ---------------------------------------------------------------------------
// 4. Injectable Role Model Traits & AiTeamPipeline Orchestrator
// ---------------------------------------------------------------------------

/// Async model adapter for the Read-Only **Planner** role.
pub trait PlannerModel: Send + Sync {
    /// Analyzes the compact Repo Map using read-only tools and returns a structured [`ExecutionPlan`].
    fn plan<'a>(
        &'a self,
        input: &'a PlannerInput,
        tools: &'a ScopedToolExecutor,
    ) -> BoxFuture<'a, Result<PlannerOutput, AgentsError>>;
}

/// Async model adapter for the Patch-Only **Coder** role.
pub trait CoderModel: Send + Sync {
    /// Implements a single subtask using only `read_file` and `patch_file` (staged in memory).
    fn implement_subtask<'a>(
        &'a self,
        input: &'a CoderSubtaskInput,
        tools: &'a ScopedToolExecutor,
    ) -> BoxFuture<'a, Result<CoderOutput, AgentsError>>;
}

/// Async model adapter for the Verify-Only **Reviewer** role.
pub trait ReviewerModel: Send + Sync {
    /// Verifies a subtask's staged diff, Auto-LSP diagnostics, and optional test commands.
    fn review_subtask<'a>(
        &'a self,
        input: &'a ReviewerInput,
        tools: &'a ScopedToolExecutor,
    ) -> BoxFuture<'a, Result<ReviewerOutput, AgentsError>>;
}

/// Terminal execution status of a single subtask inside [`AiTeamPipeline`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SubtaskStatus {
    /// Approved by the Reviewer.
    Approved {
        /// Concise reviewer approval notes.
        notes: String,
    },
    /// Stopped cleanly after exhausting [`MAX_REVIEW_RETRIES`] (`2` retries = 3 total attempts).
    FailedAfterRetries {
        /// Final bounded failure brief reported by the Reviewer.
        last_failure: ReviewFailureBrief,
    },
    /// Halted immediately by [`StopController`].
    Cancelled,
}

/// Execution report recorded for each subtask attempted by [`AiTeamPipeline`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubtaskReport {
    /// Subtask specification that was executed.
    pub subtask: SubtaskSpec,
    /// Terminal outcome of this subtask.
    pub status: SubtaskStatus,
    /// Total Coder attempts executed (`1` = initial pass; max `1 + MAX_REVIEW_RETRIES` = `3`).
    pub attempts: u32,
    /// Number of Reviewer → Coder retries executed (`0..=MAX_REVIEW_RETRIES`).
    pub retries_used: u32,
    /// Latest compressed [`CoderSubtaskSummary`] produced for this subtask.
    pub latest_summary: Option<CoderSubtaskSummary>,
}

/// Terminal outcome returned by [`AiTeamPipeline::run`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PipelineOutcome {
    /// All planned subtasks were processed (inspect `subtask_reports` for approved vs failed items).
    Completed {
        /// Compressed execution plan produced by the Planner.
        plan: ExecutionPlan,
        /// Per-subtask outcome reports in execution order.
        subtask_reports: Vec<SubtaskReport>,
        /// Cumulative tokens consumed across Planner, Coder, and Reviewer turns.
        total_tokens: u64,
        /// Number of files holding pending staged diffs in RAM (disk remains untouched).
        staged_files: usize,
        /// Total pending staged diff hunks awaiting explicit user review.
        staged_hunks: usize,
    },
    /// Pipeline halted immediately via [`StopController`] (`Ctrl+C` / `Esc`).
    Cancelled {
        /// Execution plan if planning had completed before cancellation.
        plan: Option<ExecutionPlan>,
        /// Subtask reports collected before cancellation.
        subtask_reports: Vec<SubtaskReport>,
        /// Cumulative tokens consumed prior to cancellation.
        total_tokens: u64,
    },
}

impl PipelineOutcome {
    /// Returns `true` if the pipeline completed and every planned subtask was approved.
    #[must_use]
    pub fn all_approved(&self) -> bool {
        match self {
            Self::Completed { subtask_reports, .. } => subtask_reports
                .iter()
                .all(|r| matches!(r.status, SubtaskStatus::Approved { .. })),
            Self::Cancelled { .. } => false,
        }
    }

    /// Returns the number of subtasks that ended in [`SubtaskStatus::FailedAfterRetries`].
    #[must_use]
    pub fn failed_subtasks(&self) -> usize {
        let reports = match self {
            Self::Completed { subtask_reports, .. } | Self::Cancelled { subtask_reports, .. } => {
                subtask_reports
            }
        };
        reports
            .iter()
            .filter(|r| matches!(r.status, SubtaskStatus::FailedAfterRetries { .. }))
            .count()
    }
}

/// Token-efficient structured AI Team Pipeline (**Planner → Coder → Reviewer**) with role-scoped
/// tool isolation, incremental [`WorkspaceRepoMap`] updates, strict context compression, instant
/// [`StopController`] cancellation, and live `watch` [`AgentTelemetrySnapshot`] streaming.
pub struct AiTeamPipeline {
    workspace_root: PathBuf,
    security_policy: Arc<RwLock<SecurityPolicy>>,
    registry: Arc<ToolRegistry>,
    repo_map: WorkspaceRepoMap,
    stop: StopController,
    planner_map_bytes: usize,
    max_review_retries: u32,
    step_timeout: Duration,
    telemetry_tx: watch::Sender<AgentTelemetrySnapshot>,
    telemetry_callback: Option<TelemetryCallback>,
}

impl std::fmt::Debug for AiTeamPipeline {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AiTeamPipeline")
            .field("workspace_root", &self.workspace_root)
            .field("planner_map_bytes", &self.planner_map_bytes)
            .field("max_review_retries", &self.max_review_retries)
            .field("has_telemetry_callback", &self.telemetry_callback.is_some())
            .finish_non_exhaustive()
    }
}

impl AiTeamPipeline {
    /// Constructs a new [`AiTeamPipeline`] alongside a lock-free telemetry receiver.
    #[must_use]
    pub fn new(
        workspace_root: PathBuf,
        security_policy: Arc<RwLock<SecurityPolicy>>,
        registry: Arc<ToolRegistry>,
        repo_map: WorkspaceRepoMap,
        stop: StopController,
    ) -> (Self, watch::Receiver<AgentTelemetrySnapshot>) {
        let (telemetry_tx, telemetry_rx) = watch::channel(AgentTelemetrySnapshot::default());
        (
            Self {
                workspace_root,
                security_policy,
                registry,
                repo_map,
                stop,
                planner_map_bytes: DEFAULT_PLANNER_MAP_BYTES,
                max_review_retries: MAX_REVIEW_RETRIES,
                step_timeout: DEFAULT_PIPELINE_STEP_TIMEOUT,
                telemetry_tx,
                telemetry_callback: None,
            },
            telemetry_rx,
        )
    }

    /// Overrides the byte budget for the compact Repo Map handed to the Planner
    /// (clamped to `256..=32 KiB`).
    #[must_use]
    pub fn with_planner_map_bytes(mut self, max_bytes: usize) -> Self {
        self.planner_map_bytes = max_bytes.clamp(256, 32 * 1024);
        self
    }

    /// Overrides the maximum review retry count (strictly clamped to `0..=MAX_REVIEW_RETRIES`,
    /// never allowing more than 2 retries per subtask).
    #[must_use]
    pub fn with_max_review_retries(mut self, max_retries: u32) -> Self {
        self.max_review_retries = max_retries.min(MAX_REVIEW_RETRIES);
        self
    }

    /// Overrides the per-role model turn timeout.
    #[must_use]
    pub const fn with_step_timeout(mut self, timeout: Duration) -> Self {
        self.step_timeout = timeout;
        self
    }

    /// Replaces the internal telemetry channel with an existing sender (for sharing one UI
    /// telemetry bar between single-agent and AI team pipeline runs).
    #[must_use]
    pub fn with_telemetry_sender(mut self, tx: watch::Sender<AgentTelemetrySnapshot>) -> Self {
        self.telemetry_tx = tx;
        self
    }

    /// Attaches an optional live progress callback invoked on every phase transition (Planner /
    /// Coder / Reviewer), step count, retry count, diagnostics count, and token update.
    #[must_use]
    pub fn with_telemetry_callback(mut self, callback: TelemetryCallback) -> Self {
        self.telemetry_callback = Some(callback);
        self
    }

    /// Subscribes an additional lock-free [`AgentTelemetrySnapshot`] receiver.
    #[must_use]
    pub fn subscribe_telemetry(&self) -> watch::Receiver<AgentTelemetrySnapshot> {
        self.telemetry_tx.subscribe()
    }

    /// Returns a cloned handle to the shared [`WorkspaceRepoMap`].
    #[must_use]
    pub fn repo_map(&self) -> WorkspaceRepoMap {
        self.repo_map.clone()
    }

    /// Executes the full **Planner → Coder → Reviewer** pipeline for `user_task`.
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError`] if a role model fails or exceeds its step timeout.
    pub async fn run(
        &self,
        user_task: &str,
        planner: &dyn PlannerModel,
        coder: &dyn CoderModel,
        reviewer: &dyn ReviewerModel,
    ) -> Result<PipelineOutcome, AgentsError> {
        self.stop.reset();
        let mut stop_sig = self.stop.signal();
        let mut prompt_tokens = 0u64;
        let mut completion_tokens = 0u64;

        let policy = self.security_policy_snapshot();
        let redact = policy.redact_outgoing_secrets();

        if self.stop.is_stopped() {
            self.publish_telemetry(false, 1, 1, None, 0, 0, 0, true);
            return Ok(PipelineOutcome::Cancelled {
                plan: None,
                subtask_reports: Vec::new(),
                total_tokens: 0,
            });
        }

        // Phase 1: Incrementally refresh WorkspaceRepoMap (respecting .gitignore & SecurityPolicy).
        self.publish_telemetry(
            true,
            1,
            1,
            Some("Planner: mapping repo".to_owned()),
            prompt_tokens,
            completion_tokens,
            0,
            false,
        );

        let map_handle = self.repo_map.clone();
        let root_for_scan = self.workspace_root.clone();
        let policy_for_scan = policy.clone();
        let map_budget = self.planner_map_bytes;
        let scan_res = tokio::select! {
            biased;
            () = stop_sig.cancelled() => {
                self.publish_telemetry(false, 1, 1, None, prompt_tokens, completion_tokens, 0, true);
                return Ok(PipelineOutcome::Cancelled {
                    plan: None,
                    subtask_reports: Vec::new(),
                    total_tokens: 0,
                });
            }
            res = tokio::task::spawn_blocking(move || {
                let stats = map_handle.refresh(&root_for_scan, &policy_for_scan);
                let rendered = map_handle.render_for_planner(map_budget);
                (stats, rendered)
            }) => res,
        };

        let (map_stats, raw_repo_map) = scan_res.map_err(|err| {
            AgentsError::Protocol(format!("repo_map refresh worker failed: {err}"))
        })?;
        let bounded_repo_map = bound_and_redact(&raw_repo_map, self.planner_map_bytes, redact);

        let planner_input = PlannerInput {
            task: bound_and_redact(user_task, MAX_PLAN_SUMMARY_BYTES * 4, redact),
            repo_map: bounded_repo_map,
            tracked_files: map_stats.tracked_files,
            total_symbols: map_stats.total_symbols,
        };

        // Phase 2: Invoke Read-Only Planner.
        self.publish_telemetry(
            true,
            1,
            1,
            Some("Planner: designing plan".to_owned()),
            prompt_tokens,
            completion_tokens,
            0,
            false,
        );

        let planner_tools = self.scoped_executor(PipelineRole::Planner);
        let plan_res = tokio::select! {
            biased;
            () = stop_sig.cancelled() => {
                self.publish_telemetry(false, 1, 1, None, prompt_tokens, completion_tokens, 0, true);
                return Ok(PipelineOutcome::Cancelled {
                    plan: None,
                    subtask_reports: Vec::new(),
                    total_tokens: 0,
                });
            }
            res = tokio::time::timeout(self.step_timeout, planner.plan(&planner_input, &planner_tools)) => res,
        };

        let planner_out = match plan_res {
            Ok(Ok(out)) => out,
            Ok(Err(err)) => {
                self.publish_telemetry(false, 1, 1, None, prompt_tokens, completion_tokens, 0, false);
                return Err(err);
            }
            Err(_) => {
                self.publish_telemetry(false, 1, 1, None, prompt_tokens, completion_tokens, 0, false);
                return Err(AgentsError::Timeout(self.step_timeout));
            }
        };

        prompt_tokens = prompt_tokens.saturating_add(planner_out.usage.prompt_tokens);
        completion_tokens = completion_tokens.saturating_add(planner_out.usage.completion_tokens);

        // Intentionally drop `planner_out.raw_transcript`: NEVER forwarded downstream!
        let _discarded_planner_transcript = planner_out.raw_transcript;
        let plan = planner_out.plan.into_bounded(redact);

        let total_subtasks = plan.subtasks.len();
        let max_steps = u32::try_from(total_subtasks.saturating_add(1)).unwrap_or(u32::MAX);
        let mut subtask_reports = Vec::with_capacity(total_subtasks);
        let mut prior_completed_summaries: Vec<String> = Vec::new();

        // Phase 3: Execute one subtask at a time (Coder -> Reviewer, strictly <= MAX_REVIEW_RETRIES).
        for (idx, subtask) in plan.subtasks.iter().enumerate() {
            let subtask_num = idx.saturating_add(1);
            let step_index = u32::try_from(subtask_num.saturating_add(1)).unwrap_or(max_steps);

            if self.stop.is_stopped() {
                subtask_reports.push(SubtaskReport {
                    subtask: subtask.clone(),
                    status: SubtaskStatus::Cancelled,
                    attempts: 0,
                    retries_used: 0,
                    latest_summary: None,
                });
                self.publish_telemetry(
                    false,
                    step_index,
                    max_steps,
                    None,
                    prompt_tokens,
                    completion_tokens,
                    0,
                    true,
                );
                return Ok(PipelineOutcome::Cancelled {
                    plan: Some(plan),
                    subtask_reports,
                    total_tokens: prompt_tokens.saturating_add(completion_tokens),
                });
            }

            let mut review_feedback: Option<ReviewFailureBrief> = None;
            let mut latest_summary: Option<CoderSubtaskSummary> = None;
            let mut final_report: Option<SubtaskReport> = None;
            let mut subtask_touched_files: BTreeSet<String> = BTreeSet::new();
            let subtask_start_snapshot = {
                let store = self
                    .registry
                    .staged_diffs()
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                store.snapshot()
            };

            for retry in 0..=self.max_review_retries {
                let attempt = retry.saturating_add(1);

                if self.stop.is_stopped() {
                    subtask_reports.push(SubtaskReport {
                        subtask: subtask.clone(),
                        status: SubtaskStatus::Cancelled,
                        attempts: retry,
                        retries_used: retry,
                        latest_summary,
                    });
                    self.publish_telemetry(
                        false,
                        step_index,
                        max_steps,
                        None,
                        prompt_tokens,
                        completion_tokens,
                        0,
                        true,
                    );
                    return Ok(PipelineOutcome::Cancelled {
                        plan: Some(plan),
                        subtask_reports,
                        total_tokens: prompt_tokens.saturating_add(completion_tokens),
                    });
                }

                let target_refs: Vec<&str> = subtask.target_files.iter().map(String::as_str).collect();
                let raw_sigs = if target_refs.is_empty() {
                    String::new()
                } else {
                    self.repo_map
                        .render_for_files(&target_refs, MAX_TARGET_SIGNATURES_BYTES)
                };

                let coder_input = CoderSubtaskInput {
                    plan_summary: plan.summary.clone(),
                    subtask: subtask.clone(),
                    target_file_signatures: bound_and_redact(
                        &raw_sigs,
                        MAX_TARGET_SIGNATURES_BYTES,
                        redact,
                    ),
                    prior_completed_summaries: bound_prior_summaries(
                        &prior_completed_summaries,
                        MAX_PRIOR_SUMMARIES_BYTES,
                    ),
                    review_feedback: review_feedback.clone(),
                };

                let coder_target_label = subtask
                    .target_files
                    .first()
                    .map_or_else(|| subtask.title.clone(), |p| format!("Patching {p}"));
                let coder_label = if retry == 0 {
                    format!("Coder [{subtask_num}/{total_subtasks}]: {coder_target_label}")
                } else {
                    format!(
                        "Coder [{subtask_num}/{total_subtasks}] retry {retry}/{}: {coder_target_label}",
                        self.max_review_retries
                    )
                };
                self.publish_telemetry(
                    true,
                    step_index,
                    max_steps,
                    Some(coder_label),
                    prompt_tokens,
                    completion_tokens,
                    0,
                    false,
                );

                let coder_tools = self
                    .scoped_executor(PipelineRole::Coder)
                    .with_allowed_target_files(&subtask.target_files);
                let coder_res = tokio::select! {
                    biased;
                    () = stop_sig.cancelled() => {
                        subtask_reports.push(SubtaskReport {
                            subtask: subtask.clone(),
                            status: SubtaskStatus::Cancelled,
                            attempts: attempt,
                            retries_used: retry,
                            latest_summary,
                        });
                        self.publish_telemetry(
                            false,
                            step_index,
                            max_steps,
                            None,
                            prompt_tokens,
                            completion_tokens,
                            0,
                            true,
                        );
                        return Ok(PipelineOutcome::Cancelled {
                            plan: Some(plan),
                            subtask_reports,
                            total_tokens: prompt_tokens.saturating_add(completion_tokens),
                        });
                    }
                    res = tokio::time::timeout(
                        self.step_timeout,
                        coder.implement_subtask(&coder_input, &coder_tools),
                    ) => res,
                };

                let coder_out = match coder_res {
                    Ok(Ok(out)) => out,
                    Ok(Err(err)) => {
                        self.publish_telemetry(
                            false,
                            step_index,
                            max_steps,
                            None,
                            prompt_tokens,
                            completion_tokens,
                            0,
                            false,
                        );
                        return Err(err);
                    }
                    Err(_) => {
                        self.publish_telemetry(
                            false,
                            step_index,
                            max_steps,
                            None,
                            prompt_tokens,
                            completion_tokens,
                            0,
                            false,
                        );
                        return Err(AgentsError::Timeout(self.step_timeout));
                    }
                };

                prompt_tokens = prompt_tokens.saturating_add(coder_out.usage.prompt_tokens);
                completion_tokens =
                    completion_tokens.saturating_add(coder_out.usage.completion_tokens);

                // Intentionally drop `coder_out.raw_transcript`: NEVER forwarded downstream!
                let _discarded_coder_transcript = coder_out.raw_transcript;

                let modified_files =
                    merge_modified_files(coder_tools.touched_files(), coder_out.modified_files);
                for f in &modified_files {
                    subtask_touched_files.insert(f.clone());
                }
                let compact_diff = self.render_staged_diff_for_files(
                    &modified_files,
                    MAX_CODER_SUMMARY_BYTES,
                );
                let coder_summary = CoderSubtaskSummary {
                    subtask_id: subtask.id,
                    summary: coder_out.summary,
                    modified_files,
                    compact_diff,
                }
                .into_bounded(MAX_CODER_SUMMARY_BYTES, redact);

                let auto_lsp_diagnostics = self.scoped_staged_diagnostics(
                    &coder_summary.modified_files,
                    &subtask.target_files,
                    redact,
                );
                let diag_errors = auto_lsp_diagnostics.iter().filter(|d| d.is_error).count();

                let reviewer_label = if retry == 0 {
                    format!("Reviewer [{subtask_num}/{total_subtasks}]: Verifying")
                } else {
                    format!(
                        "Reviewer [{subtask_num}/{total_subtasks}] retry {retry}/{}: Verifying",
                        self.max_review_retries
                    )
                };
                self.publish_telemetry(
                    true,
                    step_index,
                    max_steps,
                    Some(reviewer_label),
                    prompt_tokens,
                    completion_tokens,
                    diag_errors,
                    false,
                );

                let reviewer_input = ReviewerInput {
                    subtask: subtask.clone(),
                    coder_summary: coder_summary.clone(),
                    auto_lsp_diagnostics,
                };
                latest_summary = Some(coder_summary);

                let reviewer_tools = self.scoped_executor(PipelineRole::Reviewer);
                let review_res = tokio::select! {
                    biased;
                    () = stop_sig.cancelled() => {
                        subtask_reports.push(SubtaskReport {
                            subtask: subtask.clone(),
                            status: SubtaskStatus::Cancelled,
                            attempts: attempt,
                            retries_used: retry,
                            latest_summary,
                        });
                        self.publish_telemetry(
                            false,
                            step_index,
                            max_steps,
                            None,
                            prompt_tokens,
                            completion_tokens,
                            diag_errors,
                            true,
                        );
                        return Ok(PipelineOutcome::Cancelled {
                            plan: Some(plan),
                            subtask_reports,
                            total_tokens: prompt_tokens.saturating_add(completion_tokens),
                        });
                    }
                    res = tokio::time::timeout(
                        self.step_timeout,
                        reviewer.review_subtask(&reviewer_input, &reviewer_tools),
                    ) => res,
                };

                let reviewer_out = match review_res {
                    Ok(Ok(out)) => out,
                    Ok(Err(err)) => {
                        self.publish_telemetry(
                            false,
                            step_index,
                            max_steps,
                            None,
                            prompt_tokens,
                            completion_tokens,
                            diag_errors,
                            false,
                        );
                        return Err(err);
                    }
                    Err(_) => {
                        self.publish_telemetry(
                            false,
                            step_index,
                            max_steps,
                            None,
                            prompt_tokens,
                            completion_tokens,
                            diag_errors,
                            false,
                        );
                        return Err(AgentsError::Timeout(self.step_timeout));
                    }
                };

                prompt_tokens = prompt_tokens.saturating_add(reviewer_out.usage.prompt_tokens);
                completion_tokens =
                    completion_tokens.saturating_add(reviewer_out.usage.completion_tokens);

                // Intentionally drop `reviewer_out.raw_transcript`: NEVER forwarded downstream!
                let _discarded_reviewer_transcript = reviewer_out.raw_transcript;

                match reviewer_out.verdict {
                    ReviewerVerdict::Approved { notes } => {
                        let bounded_notes =
                            bound_and_redact(&notes, MAX_SUBTASK_TEXT_BYTES, redact);
                        let compact_done_line = format_completed_subtask_line(
                            subtask,
                            latest_summary.as_ref(),
                            &bounded_notes,
                            redact,
                        );
                        prior_completed_summaries.push(compact_done_line);
                        final_report = Some(SubtaskReport {
                            subtask: subtask.clone(),
                            status: SubtaskStatus::Approved {
                                notes: bounded_notes,
                            },
                            attempts: attempt,
                            retries_used: retry,
                            latest_summary: latest_summary.take(),
                        });
                        break;
                    }
                    ReviewerVerdict::ChangesRequested(mut brief) => {
                        if brief.attempt == 0 {
                            brief.attempt = attempt;
                        }
                        let bounded_brief =
                            brief.into_bounded(MAX_REVIEW_FAILURE_BRIEF_BYTES, redact);
                        if retry < self.max_review_retries {
                            review_feedback = Some(bounded_brief);
                        } else {
                            // Roll back failed subtask staged edits cleanly while preserving
                            // all previously approved subtasks' staged hunks!
                            {
                                let mut store = self
                                    .registry
                                    .staged_diffs()
                                    .write()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                store.restore(subtask_start_snapshot);
                            }
                            self.refresh_repo_map_after_rollback(
                                &subtask_touched_files,
                                &subtask.target_files,
                                &policy,
                            )
                            .await;
                            final_report = Some(SubtaskReport {
                                subtask: subtask.clone(),
                                status: SubtaskStatus::FailedAfterRetries {
                                    last_failure: bounded_brief,
                                },
                                attempts: attempt,
                                retries_used: retry,
                                latest_summary: latest_summary.take(),
                            });
                            break;
                        }
                    }
                }
            }

            if let Some(report) = final_report {
                subtask_reports.push(report);
            }
        }

        let remaining_diags = self
            .registry
            .check_all_staged_diagnostics()
            .into_iter()
            .filter(|d| d.is_error)
            .count();
        let (staged_files, staged_hunks) = self.staged_counts();
        self.publish_telemetry(
            false,
            max_steps,
            max_steps,
            None,
            prompt_tokens,
            completion_tokens,
            remaining_diags,
            false,
        );

        Ok(PipelineOutcome::Completed {
            plan,
            subtask_reports,
            total_tokens: prompt_tokens.saturating_add(completion_tokens),
            staged_files,
            staged_hunks,
        })
    }

    fn scoped_executor(&self, role: PipelineRole) -> ScopedToolExecutor {
        ScopedToolExecutor::new(
            role,
            self.workspace_root.clone(),
            Arc::clone(&self.security_policy),
            Arc::clone(&self.registry),
            self.repo_map.clone(),
        )
    }

    fn security_policy_snapshot(&self) -> SecurityPolicy {
        self.security_policy
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn staged_counts(&self) -> (usize, usize) {
        let store = self
            .registry
            .staged_diffs()
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (store.staged_file_count(), store.total_pending_hunks())
    }

    fn render_staged_diff_for_files(&self, rel_paths: &[String], max_bytes: usize) -> String {
        if rel_paths.is_empty() || max_bytes == 0 {
            return String::new();
        }
        let store = self
            .registry
            .staged_diffs()
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let per_file_cap = (max_bytes / rel_paths.len().max(1)).max(256);
        let mut out = String::new();
        for rel in rel_paths {
            let entry = store
                .files()
                .find(|f| normalize_relative_display(&f.display_path) == *rel)
                .or_else(|| {
                    resolve_workspace_path(&self.workspace_root, rel)
                        .ok()
                        .and_then(|resolved| store.get(&resolved))
                });
            if let Some(staged) = entry {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(&staged.render_unified_diff(per_file_cap));
                if out.len() >= max_bytes {
                    break;
                }
            }
        }
        truncate_with_head_tail_summary(&out, max_bytes).into_owned()
    }

    fn scoped_staged_diagnostics(
        &self,
        modified_files: &[String],
        target_files: &[String],
        redact: bool,
    ) -> Vec<FileDiagnostic> {
        let mut scope = BTreeSet::new();
        for p in modified_files.iter().chain(target_files.iter()) {
            let norm = normalize_relative_display(p);
            if !norm.is_empty() {
                scope.insert(norm);
            }
        }

        let all = self.registry.check_all_staged_diagnostics();
        let filtered: Vec<FileDiagnostic> = if scope.is_empty() {
            all
        } else {
            all.into_iter()
                .filter(|d| scope.contains(&normalize_relative_display(&d.path)))
                .collect()
        };

        let mut out = Vec::new();
        let mut used_bytes = 0usize;
        for mut d in filtered.into_iter().take(MAX_DIAGNOSTICS_IN_OBSERVATION) {
            d.path = bound_and_redact(&normalize_relative_display(&d.path), 160, redact);
            d.message = bound_and_redact(&d.message, 256, redact);
            let item_bytes = d.path.len().saturating_add(d.message.len());
            if used_bytes.saturating_add(item_bytes) > MAX_REVIEWER_DIAGNOSTICS_BYTES {
                break;
            }
            used_bytes = used_bytes.saturating_add(item_bytes);
            out.push(d);
        }
        out
    }

    async fn refresh_repo_map_after_rollback(
        &self,
        touched_files: &BTreeSet<String>,
        target_files: &[String],
        policy: &SecurityPolicy,
    ) {
        let mut to_refresh = BTreeSet::new();
        for p in touched_files.iter().chain(target_files.iter()) {
            let norm = normalize_relative_display(p);
            if !norm.is_empty() {
                to_refresh.insert(norm);
            }
        }
        if to_refresh.is_empty() {
            return;
        }

        let updates: Vec<(PathBuf, Option<String>)> = {
            let store = self
                .registry
                .staged_diffs()
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            to_refresh
                .into_iter()
                .filter_map(|rel| {
                    let resolved = resolve_workspace_path(&self.workspace_root, &rel).ok()?;
                    let restored_text = store.staged_text_for(&resolved).map(str::to_owned);
                    Some((resolved, restored_text))
                })
                .collect()
        };

        let repo_map = self.repo_map.clone();
        let root = self.workspace_root.clone();
        let policy_owned = policy.clone();
        let _ = tokio::task::spawn_blocking(move || {
            for (path, restored_text) in updates {
                let _ = repo_map.on_file_modified(
                    &root,
                    &path,
                    restored_text.as_deref(),
                    &policy_owned,
                );
            }
        })
        .await;
    }

    #[allow(clippy::too_many_arguments)]
    fn publish_telemetry(
        &self,
        active: bool,
        step: u32,
        max_steps: u32,
        active_tool: Option<String>,
        prompt_tokens: u64,
        completion_tokens: u64,
        diagnostics_count: usize,
        cancelled: bool,
    ) {
        let (staged_files, staged_hunks) = self.staged_counts();
        let snapshot = AgentTelemetrySnapshot {
            active,
            step,
            max_steps: max_steps.max(1),
            active_tool,
            prompt_tokens,
            completion_tokens,
            staged_files,
            staged_hunks,
            diagnostics_count,
            cancelled,
        };
        let _ = self.telemetry_tx.send(snapshot.clone());
        if let Some(callback) = &self.telemetry_callback {
            callback(snapshot);
        }
    }
}

// ---------------------------------------------------------------------------
// 5. Concrete Enterprise HTTP Model Adapters (Planner / Coder / Reviewer)
// ---------------------------------------------------------------------------

/// Default maximum tool-call iterations allowed per Planner turn.
const DEFAULT_ENTERPRISE_PLANNER_MAX_TURNS: u32 = 6;

/// Default maximum tool-call iterations allowed per Coder subtask turn.
const DEFAULT_ENTERPRISE_CODER_MAX_TURNS: u32 = 8;

/// Default maximum tool-call iterations allowed per Reviewer verification turn.
const DEFAULT_ENTERPRISE_REVIEWER_MAX_TURNS: u32 = 6;

/// Concrete Read-Only **Planner** model backed by [`EnterpriseEndpointClient`].
///
/// Runs a bounded tool-call loop restricted to `read_file`, `list_directory`, `grep_search`,
/// and `repo_map`, then parses a strict JSON [`ExecutionPlan`].
#[derive(Clone, Debug)]
pub struct EnterprisePlannerModel {
    client: EnterpriseEndpointClient,
    max_tool_turns: u32,
    stop: Option<StopController>,
}

impl EnterprisePlannerModel {
    /// Creates a new [`EnterprisePlannerModel`] backed by `client`.
    #[must_use]
    pub const fn new(client: EnterpriseEndpointClient) -> Self {
        Self {
            client,
            max_tool_turns: DEFAULT_ENTERPRISE_PLANNER_MAX_TURNS,
            stop: None,
        }
    }

    /// Overrides the maximum tool-call turn count (clamped `1..=16`).
    #[must_use]
    pub fn with_max_tool_turns(mut self, max_turns: u32) -> Self {
        self.max_tool_turns = max_turns.clamp(1, 16);
        self
    }

    /// Attaches a [`StopController`] so in-flight HTTP calls cancel immediately on Stop All.
    #[must_use]
    pub fn with_stop_controller(mut self, stop: StopController) -> Self {
        self.stop = Some(stop);
        self
    }
}

impl PlannerModel for EnterprisePlannerModel {
    fn plan<'a>(
        &'a self,
        input: &'a PlannerInput,
        tools: &'a ScopedToolExecutor,
    ) -> BoxFuture<'a, Result<PlannerOutput, AgentsError>> {
        Box::pin(async move {
            const SYSTEM_PROMPT: &str = "You are the Read-Only Planner in Vimrs's structured AI Team Pipeline. \
You may ONLY inspect the repository with read_file, list_directory, grep_search, and repo_map. \
Never attempt to modify files or run shell commands. \
When ready, respond with ONLY a valid JSON object matching:\n\
{\"summary\": \"<concise plan summary>\", \"subtasks\": [{\"id\": 1, \"title\": \"<short title>\", \"target_files\": [\"relative/path.rs\"], \"acceptance_criteria\": \"<verifiable criteria>\"}]}";

            let user_prompt = serde_json::to_string_pretty(input).unwrap_or_else(|_| {
                format!("Task: {}\n\nRepo Map:\n{}", input.task, input.repo_map)
            });

            let outcome = run_enterprise_role_loop(
                &self.client,
                PipelineRole::Planner,
                SYSTEM_PROMPT,
                &user_prompt,
                tools,
                self.max_tool_turns,
                self.stop.as_ref(),
            )
            .await?;

            let plan = parse_execution_plan_json(&outcome.final_content)?;
            Ok(PlannerOutput::new(plan, outcome.usage))
        })
    }
}

/// Concrete Patch-Only **Coder** model backed by [`EnterpriseEndpointClient`].
///
/// Runs a bounded tool-call loop restricted to `read_file` and `patch_file` (scoped to
/// `subtask.target_files`), then parses a strict JSON summary of staged changes.
#[derive(Clone, Debug)]
pub struct EnterpriseCoderModel {
    client: EnterpriseEndpointClient,
    max_tool_turns: u32,
    stop: Option<StopController>,
}

impl EnterpriseCoderModel {
    /// Creates a new [`EnterpriseCoderModel`] backed by `client`.
    #[must_use]
    pub const fn new(client: EnterpriseEndpointClient) -> Self {
        Self {
            client,
            max_tool_turns: DEFAULT_ENTERPRISE_CODER_MAX_TURNS,
            stop: None,
        }
    }

    /// Overrides the maximum tool-call turn count (clamped `1..=16`).
    #[must_use]
    pub fn with_max_tool_turns(mut self, max_turns: u32) -> Self {
        self.max_tool_turns = max_turns.clamp(1, 16);
        self
    }

    /// Attaches a [`StopController`] so in-flight HTTP calls cancel immediately on Stop All.
    #[must_use]
    pub fn with_stop_controller(mut self, stop: StopController) -> Self {
        self.stop = Some(stop);
        self
    }
}

impl CoderModel for EnterpriseCoderModel {
    fn implement_subtask<'a>(
        &'a self,
        input: &'a CoderSubtaskInput,
        tools: &'a ScopedToolExecutor,
    ) -> BoxFuture<'a, Result<CoderOutput, AgentsError>> {
        Box::pin(async move {
            const SYSTEM_PROMPT: &str = "You are the Patch-Only Coder in Vimrs's structured AI Team Pipeline. \
Implement ONLY the single assigned subtask using read_file and patch_file on its target_files. \
All patches stage in memory and return immediate syntax/LSP diagnostics — fix any diagnostics before finishing. \
When done, respond with ONLY a valid JSON object matching:\n\
{\"summary\": \"<concise summary of staged edits>\", \"modified_files\": [\"relative/path.rs\"]}";

            let user_prompt = serde_json::to_string_pretty(input)
                .unwrap_or_else(|_| format!("Subtask #{}: {}", input.subtask.id, input.subtask.title));

            let outcome = run_enterprise_role_loop(
                &self.client,
                PipelineRole::Coder,
                SYSTEM_PROMPT,
                &user_prompt,
                tools,
                self.max_tool_turns,
                self.stop.as_ref(),
            )
            .await?;

            let (summary, modified_files) = parse_coder_output_json(&outcome.final_content)?;
            Ok(CoderOutput::new(summary, modified_files, outcome.usage))
        })
    }
}

/// Concrete Verify-Only **Reviewer** model backed by [`EnterpriseEndpointClient`].
///
/// Runs a bounded tool-call loop restricted to `read_file`, `grep_search`, and `run_command`
/// (which runs inside an isolated [`StagedVerificationOverlay`]), then parses a strict JSON
/// [`ReviewerVerdict`].
#[derive(Clone, Debug)]
pub struct EnterpriseReviewerModel {
    client: EnterpriseEndpointClient,
    max_tool_turns: u32,
    stop: Option<StopController>,
}

impl EnterpriseReviewerModel {
    /// Creates a new [`EnterpriseReviewerModel`] backed by `client`.
    #[must_use]
    pub const fn new(client: EnterpriseEndpointClient) -> Self {
        Self {
            client,
            max_tool_turns: DEFAULT_ENTERPRISE_REVIEWER_MAX_TURNS,
            stop: None,
        }
    }

    /// Overrides the maximum tool-call turn count (clamped `1..=16`).
    #[must_use]
    pub fn with_max_tool_turns(mut self, max_turns: u32) -> Self {
        self.max_tool_turns = max_turns.clamp(1, 16);
        self
    }

    /// Attaches a [`StopController`] so in-flight HTTP calls cancel immediately on Stop All.
    #[must_use]
    pub fn with_stop_controller(mut self, stop: StopController) -> Self {
        self.stop = Some(stop);
        self
    }
}

impl ReviewerModel for EnterpriseReviewerModel {
    fn review_subtask<'a>(
        &'a self,
        input: &'a ReviewerInput,
        tools: &'a ScopedToolExecutor,
    ) -> BoxFuture<'a, Result<ReviewerOutput, AgentsError>> {
        Box::pin(async move {
            const SYSTEM_PROMPT: &str = "You are the Verify-Only Reviewer in Vimrs's structured AI Team Pipeline. \
Verify the Coder's staged diff, Auto-LSP diagnostics, and acceptance criteria using read_file, grep_search, and run_command. \
Never attempt to patch files. \
When ready, respond with ONLY a valid JSON object matching either:\n\
{\"verdict\": \"approved\", \"notes\": \"<concise verification notes>\"}\n\
or:\n\
{\"verdict\": \"changes_requested\", \"summary\": \"<concise fix instructions>\", \"test_output\": \"<optional excerpt>\"}";

            let user_prompt = serde_json::to_string_pretty(input)
                .unwrap_or_else(|_| format!("Review subtask #{}: {}", input.subtask.id, input.subtask.title));

            let outcome = run_enterprise_role_loop(
                &self.client,
                PipelineRole::Reviewer,
                SYSTEM_PROMPT,
                &user_prompt,
                tools,
                self.max_tool_turns,
                self.stop.as_ref(),
            )
            .await?;

            let verdict =
                parse_reviewer_verdict_json(&outcome.final_content, &input.auto_lsp_diagnostics)?;
            Ok(ReviewerOutput::new(verdict, outcome.usage))
        })
    }
}

struct RoleLoopOutcome {
    final_content: String,
    usage: TokenUsage,
}

async fn run_enterprise_role_loop(
    client: &EnterpriseEndpointClient,
    role: PipelineRole,
    system_prompt: &str,
    initial_user_prompt: &str,
    tools: &ScopedToolExecutor,
    max_tool_turns: u32,
    stop: Option<&StopController>,
) -> Result<RoleLoopOutcome, AgentsError> {
    let tool_specs = endpoint_tool_specs_for_role(role);
    let mut messages = vec![
        ChatMessage::system(system_prompt),
        ChatMessage::user(initial_user_prompt),
    ];
    let mut total_usage = TokenUsage::default();

    for _turn in 0..max_tool_turns {
        trim_role_messages_to_budget(&mut messages, MAX_AGENT_LOOP_HISTORY_BYTES);
        let resp = client.send_chat(&messages, &tool_specs, stop).await?;
        total_usage.prompt_tokens = total_usage
            .prompt_tokens
            .saturating_add(resp.prompt_tokens);
        total_usage.completion_tokens = total_usage
            .completion_tokens
            .saturating_add(resp.completion_tokens);

        if resp.tool_calls.is_empty() {
            return Ok(RoleLoopOutcome {
                final_content: resp.content,
                usage: total_usage,
            });
        }

        messages.push(ChatMessage::assistant_with_tool_calls(
            resp.content,
            resp.tool_calls.clone(),
        ));

        for tc in resp.tool_calls {
            let tool_output = match parse_endpoint_tool_call(&tc) {
                Ok(parsed_call) => match tools.execute(parsed_call).await {
                    Ok(obs) => format!("[tool:{} ok={}]\n{}", obs.tool_name, obs.ok, obs.output),
                    Err(AgentsError::StoppedAll) => return Err(AgentsError::StoppedAll),
                    Err(err) => format!("[tool:{} denied/error]\n{err}", tc.name),
                },
                Err(parse_err) => {
                    format!("[tool:{} invalid-arguments]\n{parse_err}", tc.name)
                }
            };
            let bounded =
                truncate_with_head_tail_summary(&tool_output, MAX_TOOL_OUTPUT_BYTES).into_owned();
            messages.push(ChatMessage::tool_result(tc.id, tc.name, bounded));
        }
    }

    // Final tool-less turn requesting the strict structured JSON output cleanly.
    messages.push(ChatMessage::user(
        "Tool budget reached. Respond NOW with ONLY the required JSON object and no tool calls.",
    ));
    trim_role_messages_to_budget(&mut messages, MAX_AGENT_LOOP_HISTORY_BYTES);
    let final_resp = client.send_chat(&messages, &[], stop).await?;
    total_usage.prompt_tokens = total_usage
        .prompt_tokens
        .saturating_add(final_resp.prompt_tokens);
    total_usage.completion_tokens = total_usage
        .completion_tokens
        .saturating_add(final_resp.completion_tokens);
    Ok(RoleLoopOutcome {
        final_content: final_resp.content,
        usage: total_usage,
    })
}

fn trim_role_messages_to_budget(messages: &mut Vec<ChatMessage>, max_bytes: usize) {
    let total = |msgs: &[ChatMessage]| -> usize {
        msgs.iter().map(ChatMessage::estimated_bytes).sum()
    };
    while messages.len() > 2 && total(messages) > max_bytes {
        // Evict the oldest post-prompt turn (index 2) plus any orphaned following Tool results.
        let removed = messages.remove(2);
        if removed.role == ChatRole::Assistant && !removed.tool_calls.is_empty() {
            while messages.len() > 2 && messages[2].role == ChatRole::Tool {
                messages.remove(2);
            }
        }
    }
}

fn endpoint_tool_specs_for_role(role: PipelineRole) -> Vec<EndpointToolSpec> {
    role.allowed_tools()
        .iter()
        .filter_map(|name| match *name {
            "read_file" => Some(EndpointToolSpec {
                name: "read_file".to_owned(),
                description: "Read a 1-based line range from a workspace file (reads staged edits).".to_owned(),
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "start_line": { "type": "integer", "minimum": 1 },
                        "end_line": { "type": "integer", "minimum": 1 }
                    },
                    "required": ["path"]
                }),
            }),
            "list_directory" => Some(EndpointToolSpec {
                name: "list_directory".to_owned(),
                description: "List workspace files respecting .gitignore and SecurityPolicy.".to_owned(),
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "subpath": { "type": "string" },
                        "max_depth": { "type": "integer", "minimum": 1 },
                        "max_entries": { "type": "integer", "minimum": 1 }
                    }
                }),
            }),
            "grep_search" => Some(EndpointToolSpec {
                name: "grep_search".to_owned(),
                description: "Search workspace files with a regex respecting .gitignore.".to_owned(),
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "pattern": { "type": "string" },
                        "subpath": { "type": "string" },
                        "max_matches": { "type": "integer", "minimum": 1 }
                    },
                    "required": ["pattern"]
                }),
            }),
            "repo_map" => Some(EndpointToolSpec {
                name: "repo_map".to_owned(),
                description: "Query compact Tree-sitter Repo Map signatures for the workspace or targeted files.".to_owned(),
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "files": { "type": "array", "items": { "type": "string" } },
                        "max_bytes": { "type": "integer", "minimum": 256 }
                    }
                }),
            }),
            "patch_file" => Some(EndpointToolSpec {
                name: "patch_file".to_owned(),
                description: "Stage exact Search & Replace edits in memory and return syntax/LSP diagnostics.".to_owned(),
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "edits": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "search": { "type": "string" },
                                    "replace": { "type": "string" },
                                    "replace_all": { "type": "boolean" }
                                },
                                "required": ["search", "replace"]
                            }
                        }
                    },
                    "required": ["path", "edits"]
                }),
            }),
            "run_command" => Some(EndpointToolSpec {
                name: "run_command".to_owned(),
                description: "Execute a human-approved verification command against staged edits in an isolated overlay.".to_owned(),
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "command": { "type": "string" },
                        "args": { "type": "array", "items": { "type": "string" } },
                        "working_dir": { "type": "string" },
                        "reason": { "type": "string" }
                    },
                    "required": ["command"]
                }),
            }),
            _ => None,
        })
        .collect()
}

fn parse_endpoint_tool_call(call: &EndpointToolCall) -> Result<ToolCall, String> {
    let args = &call.arguments;
    let opt_str = |k: &str| -> Option<String> {
        args.get(k).and_then(serde_json::Value::as_str).map(str::to_owned)
    };
    let opt_usize = |k: &str| -> Option<usize> {
        args.get(k)
            .and_then(serde_json::Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
    };
    let req_str = |k: &str| -> Result<String, String> {
        opt_str(k)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("missing required string field '{k}'"))
    };

    match call.name.as_str() {
        "read_file" => Ok(ToolCall::ReadFile {
            path: req_str("path")?,
            start_line: opt_usize("start_line"),
            end_line: opt_usize("end_line"),
        }),
        "list_directory" => Ok(ToolCall::ListDirectory {
            subpath: opt_str("subpath"),
            max_depth: opt_usize("max_depth"),
            max_entries: opt_usize("max_entries"),
        }),
        "grep_search" => Ok(ToolCall::GrepSearch {
            pattern: req_str("pattern")?,
            subpath: opt_str("subpath"),
            max_matches: opt_usize("max_matches"),
        }),
        "repo_map" => {
            let files = args.get("files").and_then(serde_json::Value::as_array).map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            });
            Ok(ToolCall::RepoMap {
                files,
                max_bytes: opt_usize("max_bytes"),
            })
        }
        "patch_file" => {
            let path = req_str("path")?;
            let raw_edits = args
                .get("edits")
                .ok_or_else(|| "missing required array field 'edits'".to_owned())?;
            let edits: Vec<PatchBlock> = serde_json::from_value(raw_edits.clone())
                .map_err(|err| format!("invalid 'edits' array: {err}"))?;
            Ok(ToolCall::PatchFile { path, edits })
        }
        "run_command" => {
            let command = req_str("command")?;
            let cmd_args = args
                .get("args")
                .and_then(serde_json::Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            Ok(ToolCall::RunCommand {
                command,
                args: cmd_args,
                working_dir: opt_str("working_dir"),
                reason: opt_str("reason"),
            })
        }
        other => Err(format!("unknown tool '{other}'")),
    }
}

fn extract_json_object(raw: &str) -> Result<serde_json::Value, AgentsError> {
    let trimmed = raw.trim();
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) {
        if val.is_object() {
            return Ok(val);
        }
    }

    // Try fenced code blocks (```json ... ``` or ``` ... ```).
    let mut search = trimmed;
    while let Some(fence_start) = search.find("```") {
        let after_fence = &search[fence_start + 3..];
        let after_header = after_fence
            .find('\n')
            .map_or(after_fence, |nl| &after_fence[nl + 1..]);
        if let Some(fence_end) = after_header.find("```") {
            let inner = after_header[..fence_end].trim();
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(inner) {
                if val.is_object() {
                    return Ok(val);
                }
            }
            search = &after_header[fence_end + 3..];
        } else {
            break;
        }
    }

    // Fallback: locate the first balanced `{ ... }` JSON object respecting string escapes.
    let bytes = trimmed.as_bytes();
    let mut start_idx: Option<usize> = None;
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;

    for (idx, &b) in bytes.iter().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' => {
                if depth == 0 {
                    start_idx = Some(idx);
                }
                depth = depth.saturating_add(1);
            }
            b'}' if depth > 0 => {
                depth -= 1;
                if depth == 0 {
                    if let Some(start) = start_idx {
                        let slice = &trimmed[start..=idx];
                        if let Ok(val) = serde_json::from_str::<serde_json::Value>(slice) {
                            if val.is_object() {
                                return Ok(val);
                            }
                        }
                    }
                    start_idx = None;
                }
            }
            _ => {}
        }
    }

    Err(AgentsError::Protocol(format!(
        "model did not return a valid JSON object: {}",
        truncate_with_head_tail_summary(trimmed, 256)
    )))
}

#[derive(Deserialize)]
struct RawSubtaskSpec {
    #[serde(default)]
    id: u32,
    title: String,
    #[serde(default)]
    target_files: Vec<String>,
    #[serde(default)]
    acceptance_criteria: String,
}

#[derive(Deserialize)]
struct RawExecutionPlan {
    summary: String,
    #[serde(default)]
    subtasks: Vec<RawSubtaskSpec>,
}

fn parse_execution_plan_json(raw: &str) -> Result<ExecutionPlan, AgentsError> {
    let val = extract_json_object(raw)?;
    let parsed: RawExecutionPlan = serde_json::from_value(val).map_err(|err| {
        AgentsError::Protocol(format!("invalid Planner ExecutionPlan JSON: {err}"))
    })?;
    let subtasks = parsed
        .subtasks
        .into_iter()
        .enumerate()
        .map(|(idx, s)| SubtaskSpec {
            id: if s.id == 0 {
                u32::try_from(idx.saturating_add(1)).unwrap_or(u32::MAX)
            } else {
                s.id
            },
            title: s.title,
            target_files: s.target_files,
            acceptance_criteria: s.acceptance_criteria,
        })
        .collect();
    Ok(ExecutionPlan {
        summary: parsed.summary,
        subtasks,
    })
}

#[derive(Deserialize)]
struct RawCoderJson {
    summary: String,
    #[serde(default)]
    modified_files: Vec<String>,
}

fn parse_coder_output_json(raw: &str) -> Result<(String, Vec<String>), AgentsError> {
    let val = extract_json_object(raw)?;
    let parsed: RawCoderJson = serde_json::from_value(val)
        .map_err(|err| AgentsError::Protocol(format!("invalid Coder output JSON: {err}")))?;
    Ok((parsed.summary, parsed.modified_files))
}

#[derive(Deserialize)]
struct RawReviewerJson {
    verdict: String,
    #[serde(default)]
    notes: Option<String>,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    test_output: Option<String>,
    #[serde(default)]
    diagnostics: Option<Vec<FileDiagnostic>>,
    #[serde(default)]
    attempt: u32,
}

fn parse_reviewer_verdict_json(
    raw: &str,
    fallback_diagnostics: &[FileDiagnostic],
) -> Result<ReviewerVerdict, AgentsError> {
    let val = extract_json_object(raw)?;
    let parsed: RawReviewerJson = serde_json::from_value(val)
        .map_err(|err| AgentsError::Protocol(format!("invalid Reviewer verdict JSON: {err}")))?;
    match parsed.verdict.trim().to_ascii_lowercase().as_str() {
        "approved" | "approve" | "pass" | "passed" => Ok(ReviewerVerdict::Approved {
            notes: parsed
                .notes
                .or(parsed.summary)
                .unwrap_or_else(|| "Approved".to_owned()),
        }),
        "changes_requested" | "reject" | "rejected" | "fail" | "failed" => {
            let diagnostics = parsed
                .diagnostics
                .filter(|d| !d.is_empty())
                .unwrap_or_else(|| fallback_diagnostics.to_vec());
            Ok(ReviewerVerdict::ChangesRequested(ReviewFailureBrief {
                attempt: parsed.attempt,
                summary: parsed
                    .summary
                    .or(parsed.notes)
                    .unwrap_or_else(|| "Reviewer requested changes".to_owned()),
                diagnostics,
                test_output: parsed.test_output,
            }))
        }
        other => Err(AgentsError::Protocol(format!(
            "unrecognized Reviewer verdict '{other}' (expected 'approved' or 'changes_requested')"
        ))),
    }
}

// ---------------------------------------------------------------------------
// Internal Compression & Normalization Helpers
// ---------------------------------------------------------------------------

fn absolutize_in_workspace(workspace_root: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        workspace_root.join(path)
    }
}

fn display_relative_path(workspace_root: &Path, path: &Path) -> String {
    let rel = path.strip_prefix(workspace_root).unwrap_or(path);
    normalize_relative_display(&rel.to_string_lossy())
}

fn normalize_relative_display(raw: &str) -> String {
    let replaced = raw.trim().replace('\\', "/");
    let mut parts = Vec::new();
    for comp in Path::new(&replaced).components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => {
                if let Some(s) = seg.to_str() {
                    parts.push(s);
                }
            }
            Component::ParentDir => {
                parts.push("..");
            }
            Component::RootDir | Component::Prefix(_) => {}
        }
    }
    parts.join("/")
}

fn merge_modified_files(touched: Vec<String>, reported: Vec<String>) -> Vec<String> {
    let mut set = BTreeSet::new();
    for path in touched.into_iter().chain(reported) {
        let norm = normalize_relative_display(&path);
        if !norm.is_empty() {
            set.insert(norm);
        }
    }
    set.into_iter()
        .take(MAX_MODIFIED_FILES_PER_SUMMARY)
        .collect()
}

fn bound_and_redact(text: &str, max_bytes: usize, redact: bool) -> String {
    if max_bytes == 0 || text.is_empty() {
        return String::new();
    }
    let cleaned = if redact {
        SecretRedactor::redact(text)
    } else {
        text.to_owned()
    };
    truncate_with_head_tail_summary(&cleaned, max_bytes).into_owned()
}

fn bound_prior_summaries(all: &[String], max_bytes: usize) -> Vec<String> {
    let mut kept_rev = Vec::new();
    let mut used = 0usize;
    for item in all.iter().rev() {
        if used.saturating_add(item.len()) > max_bytes {
            if kept_rev.is_empty() && max_bytes > 0 {
                kept_rev.push(truncate_with_head_tail_summary(item, max_bytes).into_owned());
            }
            break;
        }
        used = used.saturating_add(item.len());
        kept_rev.push(item.clone());
    }
    kept_rev.reverse();
    kept_rev
}

fn truncate_utf8_prefix(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    if max_bytes == 0 {
        return String::new();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

fn format_completed_subtask_line(
    subtask: &SubtaskSpec,
    summary: Option<&CoderSubtaskSummary>,
    notes: &str,
    redact: bool,
) -> String {
    let files = summary
        .map(|s| s.modified_files.join(", "))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "no files".to_owned());
    let detail = summary
        .map(|s| s.summary.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(notes);
    let one_line = detail.split_whitespace().collect::<Vec<_>>().join(" ");
    let raw = format!("[#{}] {} ({files}): {one_line}", subtask.id, subtask.title);
    bound_and_redact(&raw, 256, redact)
}

// ---------------------------------------------------------------------------
// Unit Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    use super::*;
    use crate::exec_gate::{ShellApprovalDecision, ShellExecutionGate};
    use crate::staged_diff::{PatchBlock, StagedDiffStore};

    const RAW_PLANNER_NOISE: &str = "RAW_PLANNER_NOISE_NEVER_FORWARD";
    const RAW_CODER_NOISE: &str = "RAW_CODER_NOISE_NEVER_FORWARD";
    const RAW_REVIEWER_NOISE: &str = "RAW_REVIEWER_NOISE_NEVER_FORWARD";

    #[tokio::test]
    async fn role_tool_isolation_enforces_planner_coder_reviewer_boundaries() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("canonicalize tempdir");
        fs::create_dir_all(root.join("src")).expect("mkdir src");
        let lib_rs = root.join("src/lib.rs");
        let original = "pub fn greet(name: &str) -> String {\n    format!(\"hi {name}\")\n}\n";
        fs::write(&lib_rs, original).expect("seed src/lib.rs");
        fs::write(root.join(".env"), "API_KEY=secret_do_not_expose\n").expect("seed .env");

        let policy = Arc::new(RwLock::new(SecurityPolicy::default()));
        let staged = Arc::new(RwLock::new(StagedDiffStore::new()));
        let (gate, mut gate_rx) = ShellExecutionGate::channel(4);
        let registry = Arc::new(ToolRegistry::new(
            root.clone(),
            Arc::clone(&policy),
            Arc::clone(&staged),
            Some(gate),
        ));
        let repo_map = WorkspaceRepoMap::default();
        repo_map.refresh(&root, &policy.read().expect("policy"));

        // 1. Planner (Read-Only): read_file, list_directory, grep_search allowed; patch_file & run_command MUST fail!
        let planner = ScopedToolExecutor::new(
            PipelineRole::Planner,
            root.clone(),
            Arc::clone(&policy),
            Arc::clone(&registry),
            repo_map.clone(),
        );
        assert_eq!(
            planner.allowed_tools(),
            &["read_file", "list_directory", "grep_search", "repo_map"]
        );
        assert_eq!(planner.tool_definitions().len(), 4);

        let planner_map_obs = planner
            .execute(ToolCall::RepoMap {
                files: Some(vec!["src/lib.rs".to_owned()]),
                max_bytes: Some(2048),
            })
            .await
            .expect("planner repo_map allowed");
        assert!(planner_map_obs.ok);
        assert!(planner_map_obs.output.contains("greet"));

        assert!(
            planner
                .execute(ToolCall::ReadFile {
                    path: "src/lib.rs".to_owned(),
                    start_line: Some(1),
                    end_line: Some(20),
                })
                .await
                .expect("planner read_file allowed")
                .ok
        );
        assert!(
            planner
                .execute(ToolCall::ListDirectory {
                    subpath: None,
                    max_depth: Some(2),
                    max_entries: Some(50),
                })
                .await
                .expect("planner list_directory allowed")
                .ok
        );
        assert!(
            planner
                .execute(ToolCall::GrepSearch {
                    pattern: "greet".to_owned(),
                    subpath: None,
                    max_matches: Some(10),
                })
                .await
                .expect("planner grep_search allowed")
                .ok
        );

        let err_patch = planner
            .execute(ToolCall::PatchFile {
                path: "src/lib.rs".to_owned(),
                edits: vec![PatchBlock {
                    search: "hi".to_owned(),
                    replace: "hello".to_owned(),
                    replace_all: false,
                }],
            })
            .await
            .expect_err("Planner MUST NOT execute patch_file");
        assert!(matches!(err_patch, AgentsError::PermissionDenied(_)));
        assert!(err_patch.to_string().contains("role-violation"));

        let err_run = planner
            .execute(ToolCall::RunCommand {
                command: "echo hi".to_owned(),
                args: Vec::new(),
                working_dir: None,
                reason: None,
            })
            .await
            .expect_err("Planner MUST NOT execute run_command");
        assert!(matches!(err_run, AgentsError::PermissionDenied(_)));
        assert!(err_run.to_string().contains("role-violation"));

        // 2. Coder (Patch-Only): read_file, patch_file allowed; run_command, list_directory, grep_search MUST fail!
        let coder = ScopedToolExecutor::new(
            PipelineRole::Coder,
            root.clone(),
            Arc::clone(&policy),
            Arc::clone(&registry),
            repo_map.clone(),
        );
        assert_eq!(coder.allowed_tools(), &["read_file", "patch_file"]);
        assert_eq!(coder.tool_definitions().len(), 2);

        let patch_obs = coder
            .execute(ToolCall::PatchFile {
                path: "src/lib.rs".to_owned(),
                edits: vec![PatchBlock {
                    search: "pub fn greet(name: &str) -> String {\n    format!(\"hi {name}\")\n}"
                        .to_owned(),
                    replace: "pub fn greet_user(name: &str) -> String {\n    format!(\"hello {name}\")\n}"
                        .to_owned(),
                    replace_all: false,
                }],
            })
            .await
            .expect("coder patch_file allowed");
        assert!(patch_obs.ok);
        assert!(patch_obs.diagnostics.is_empty());
        assert_eq!(coder.touched_files(), vec!["src/lib.rs".to_owned()]);
        // Disk stays completely untouched!
        assert_eq!(fs::read_to_string(&lib_rs).expect("read disk"), original);
        // Incremental WorkspaceRepoMap updated to reflect the new staged signature!
        let updated_map = repo_map.render_for_planner(DEFAULT_PLANNER_MAP_BYTES);
        assert!(
            updated_map.contains("greet_user"),
            "RepoMap should incrementally reflect staged patch signature: {updated_map}"
        );

        let err_coder_run = coder
            .execute(ToolCall::RunCommand {
                command: "echo nope".to_owned(),
                args: Vec::new(),
                working_dir: None,
                reason: None,
            })
            .await
            .expect_err("Coder MUST NOT execute run_command");
        assert!(matches!(err_coder_run, AgentsError::PermissionDenied(_)));

        let err_coder_list = coder
            .execute(ToolCall::ListDirectory {
                subpath: None,
                max_depth: None,
                max_entries: None,
            })
            .await
            .expect_err("Coder MUST NOT execute list_directory");
        assert!(matches!(err_coder_list, AgentsError::PermissionDenied(_)));

        let err_coder_grep = coder
            .execute(ToolCall::GrepSearch {
                pattern: "greet".to_owned(),
                subpath: None,
                max_matches: None,
            })
            .await
            .expect_err("Coder MUST NOT execute grep_search");
        assert!(matches!(err_coder_grep, AgentsError::PermissionDenied(_)));

        // 3. Reviewer (Verify-Only): read_file, grep_search, run_command allowed; patch_file MUST fail!
        let reviewer = ScopedToolExecutor::new(
            PipelineRole::Reviewer,
            root.clone(),
            Arc::clone(&policy),
            Arc::clone(&registry),
            repo_map,
        );
        assert_eq!(
            reviewer.allowed_tools(),
            &["read_file", "grep_search", "run_command"]
        );
        assert_eq!(reviewer.tool_definitions().len(), 3);

        let err_rev_patch = reviewer
            .execute(ToolCall::PatchFile {
                path: "src/lib.rs".to_owned(),
                edits: vec![PatchBlock {
                    search: "hello".to_owned(),
                    replace: "yo".to_owned(),
                    replace_all: false,
                }],
            })
            .await
            .expect_err("Reviewer MUST NOT execute patch_file");
        assert!(matches!(err_rev_patch, AgentsError::PermissionDenied(_)));

        let approver = tokio::spawn(async move {
            let pending = gate_rx.recv().await.expect("pending shell approval");
            assert_eq!(pending.request.agent_name, "reviewer");
            pending
                .respond(ShellApprovalDecision::ApproveOnce)
                .expect("approve");
        });

        let cmd_obs = reviewer
            .execute(ToolCall::RunCommand {
                command: "echo verified".to_owned(),
                args: Vec::new(),
                working_dir: None,
                reason: Some("verify unit test".to_owned()),
            })
            .await
            .expect("reviewer run_command allowed via ShellExecutionGate");
        approver.await.expect("approver task");
        assert!(cmd_obs.ok);
        assert!(cmd_obs.output.contains("verified"));
    }

    struct MockTeamPlanner {
        saw_repo_map: Mutex<String>,
    }

    impl PlannerModel for MockTeamPlanner {
        fn plan<'a>(
            &'a self,
            input: &'a PlannerInput,
            tools: &'a ScopedToolExecutor,
        ) -> BoxFuture<'a, Result<PlannerOutput, AgentsError>> {
            Box::pin(async move {
                *self.saw_repo_map.lock().expect("lock") = input.repo_map.clone();
                // Planner uses a read-only tool and confirms patch_file is blocked.
                let listed = tools
                    .execute(ToolCall::ListDirectory {
                        subpath: Some("src".to_owned()),
                        max_depth: Some(2),
                        max_entries: Some(20),
                    })
                    .await?;
                assert!(listed.ok);
                assert!(tools
                    .execute(ToolCall::PatchFile {
                        path: "src/math.rs".to_owned(),
                        edits: vec![PatchBlock {
                            search: "a + b".to_owned(),
                            replace: "a.saturating_add(b)".to_owned(),
                            replace_all: false,
                        }],
                    })
                    .await
                    .is_err());

                Ok(PlannerOutput {
                    plan: ExecutionPlan {
                        summary: "Harden arithmetic in src/math.rs and update src/text.rs".to_owned(),
                        subtasks: vec![
                            SubtaskSpec {
                                id: 1,
                                title: "Use saturating_add in math".to_owned(),
                                target_files: vec!["src/math.rs".to_owned()],
                                acceptance_criteria: "math::add uses saturating_add with clean Rust syntax"
                                    .to_owned(),
                            },
                            SubtaskSpec {
                                id: 2,
                                title: "Attempt perpetually failing text change".to_owned(),
                                target_files: vec!["src/text.rs".to_owned()],
                                acceptance_criteria: "must satisfy strict reviewer check".to_owned(),
                            },
                        ],
                    },
                    usage: TokenUsage {
                        prompt_tokens: 400,
                        completion_tokens: 120,
                    },
                    raw_transcript: Some(format!("{RAW_PLANNER_NOISE}: verbose chain of thought")),
                })
            })
        }
    }

    struct MockTeamCoder {
        subtask1_calls: AtomicUsize,
        subtask2_calls: AtomicUsize,
        max_feedback_bytes_seen: Mutex<usize>,
    }

    impl CoderModel for MockTeamCoder {
        fn implement_subtask<'a>(
            &'a self,
            input: &'a CoderSubtaskInput,
            tools: &'a ScopedToolExecutor,
        ) -> BoxFuture<'a, Result<CoderOutput, AgentsError>> {
            Box::pin(async move {
                // Strictly verify raw transcripts NEVER leak into CoderSubtaskInput!
                assert!(!input.plan_summary.contains(RAW_PLANNER_NOISE));
                assert!(!input.target_file_signatures.contains(RAW_PLANNER_NOISE));
                for prior in &input.prior_completed_summaries {
                    assert!(!prior.contains(RAW_PLANNER_NOISE));
                    assert!(!prior.contains(RAW_CODER_NOISE));
                    assert!(!prior.contains(RAW_REVIEWER_NOISE));
                }
                if let Some(fb) = &input.review_feedback {
                    assert!(!fb.summary.contains(RAW_REVIEWER_NOISE));
                    assert!(
                        fb.estimated_bytes() <= MAX_REVIEW_FAILURE_BRIEF_BYTES,
                        "ReviewFailureBrief must stay <= 4 KiB, got {}",
                        fb.estimated_bytes()
                    );
                    let mut max_seen = self.max_feedback_bytes_seen.lock().expect("lock");
                    *max_seen = (*max_seen).max(fb.estimated_bytes());
                }

                // Coder MUST NOT be able to run shell commands.
                assert!(tools
                    .execute(ToolCall::RunCommand {
                        command: "cargo test".to_owned(),
                        args: Vec::new(),
                        working_dir: None,
                        reason: None,
                    })
                    .await
                    .is_err());

                let usage = TokenUsage {
                    prompt_tokens: 250,
                    completion_tokens: 90,
                };

                if input.subtask.id == 1 {
                    let call_idx = self.subtask1_calls.fetch_add(1, Ordering::SeqCst);
                    if call_idx == 0 {
                        assert!(input.review_feedback.is_none());
                        // Initial broken patch with syntax error!
                        let obs = tools
                            .execute(ToolCall::PatchFile {
                                path: "src/math.rs".to_owned(),
                                edits: vec![PatchBlock {
                                    search: "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}"
                                        .to_owned(),
                                    replace: "pub fn add(a: i32, b: i32 -> i32 {\n    a + b +\n}"
                                        .to_owned(),
                                    replace_all: false,
                                }],
                            })
                            .await?;
                        assert!(obs.ok);
                        assert!(!obs.diagnostics.is_empty());
                        Ok(CoderOutput {
                            summary: "Attempted saturating_add update".to_owned(),
                            modified_files: vec!["src/math.rs".to_owned()],
                            usage,
                            raw_transcript: Some(format!("{RAW_CODER_NOISE}: attempt 1 scratch")),
                        })
                    } else {
                        // Retry 1 receives concise diagnostics from Reviewer and self-corrects!
                        let fb = input
                            .review_feedback
                            .as_ref()
                            .expect("retry must receive ReviewFailureBrief");
                        assert_eq!(fb.attempt, 1);
                        assert!(!fb.diagnostics.is_empty());

                        let obs = tools
                            .execute(ToolCall::PatchFile {
                                path: "src/math.rs".to_owned(),
                                edits: vec![PatchBlock {
                                    search: "pub fn add(a: i32, b: i32 -> i32 {\n    a + b +\n}"
                                        .to_owned(),
                                    replace: "pub fn add(a: i32, b: i32) -> i32 {\n    a.saturating_add(b)\n}"
                                        .to_owned(),
                                    replace_all: false,
                                }],
                            })
                            .await?;
                        assert!(obs.ok);
                        assert!(obs.diagnostics.is_empty());
                        Ok(CoderOutput {
                            summary: "Fixed syntax and switched add to saturating_add".to_owned(),
                            modified_files: vec!["src/math.rs".to_owned()],
                            usage,
                            raw_transcript: Some(format!("{RAW_CODER_NOISE}: retry 1 scratch")),
                        })
                    }
                } else {
                    let call_idx = self.subtask2_calls.fetch_add(1, Ordering::SeqCst);
                    // Subtask 2 keeps applying a valid-syntax patch that fails the Reviewer's criteria.
                    let from = if call_idx == 0 {
                        "pub fn label() -> &'static str {\n    \"v0\"\n}"
                    } else if call_idx == 1 {
                        "pub fn label() -> &'static str {\n    \"v1\"\n}"
                    } else {
                        "pub fn label() -> &'static str {\n    \"v2\"\n}"
                    };
                    let to = format!(
                        "pub fn label() -> &'static str {{\n    \"v{}\"\n}}",
                        call_idx + 1
                    );
                    let obs = tools
                        .execute(ToolCall::PatchFile {
                            path: "src/text.rs".to_owned(),
                            edits: vec![PatchBlock {
                                search: from.to_owned(),
                                replace: to,
                                replace_all: false,
                            }],
                        })
                        .await?;
                    assert!(obs.ok);
                    Ok(CoderOutput {
                        summary: format!("Updated label to v{}", call_idx + 1),
                        modified_files: vec!["src/text.rs".to_owned()],
                        usage,
                        raw_transcript: Some(format!("{RAW_CODER_NOISE}: subtask 2 scratch")),
                    })
                }
            })
        }
    }

    struct MockTeamReviewer {
        subtask1_calls: AtomicUsize,
        subtask2_calls: AtomicUsize,
    }

    impl ReviewerModel for MockTeamReviewer {
        fn review_subtask<'a>(
            &'a self,
            input: &'a ReviewerInput,
            tools: &'a ScopedToolExecutor,
        ) -> BoxFuture<'a, Result<ReviewerOutput, AgentsError>> {
            Box::pin(async move {
                // Strictly verify raw transcripts NEVER leak into ReviewerInput!
                assert!(!input.coder_summary.summary.contains(RAW_PLANNER_NOISE));
                assert!(!input.coder_summary.summary.contains(RAW_CODER_NOISE));
                assert!(!input.coder_summary.compact_diff.contains(RAW_PLANNER_NOISE));
                assert!(!input.coder_summary.compact_diff.contains(RAW_CODER_NOISE));
                assert!(input.coder_summary.estimated_bytes() <= MAX_CODER_SUMMARY_BYTES);

                // Reviewer MUST NOT be able to patch files.
                assert!(tools
                    .execute(ToolCall::PatchFile {
                        path: "src/math.rs".to_owned(),
                        edits: vec![PatchBlock {
                            search: "a".to_owned(),
                            replace: "b".to_owned(),
                            replace_all: false,
                        }],
                    })
                    .await
                    .is_err());

                let usage = TokenUsage {
                    prompt_tokens: 180,
                    completion_tokens: 60,
                };

                if input.subtask.id == 1 {
                    let call_idx = self.subtask1_calls.fetch_add(1, Ordering::SeqCst);
                    if !input.auto_lsp_diagnostics.is_empty() {
                        return Ok(ReviewerOutput {
                            verdict: ReviewerVerdict::ChangesRequested(ReviewFailureBrief {
                                attempt: u32::try_from(call_idx + 1).unwrap_or(1),
                                summary: "Syntax error in src/math.rs; fix function signature and body"
                                    .to_owned(),
                                diagnostics: input.auto_lsp_diagnostics.clone(),
                                test_output: Some("syntax check failed".to_owned()),
                            }),
                            usage,
                            raw_transcript: Some(format!("{RAW_REVIEWER_NOISE}: rejected attempt 1")),
                        });
                    }
                    // Verify via human-gated run_command on clean attempt!
                    let cmd_obs = tools
                        .execute(ToolCall::RunCommand {
                            command: "echo tests_ok".to_owned(),
                            args: Vec::new(),
                            working_dir: None,
                            reason: Some("verify math subtask".to_owned()),
                        })
                        .await?;
                    assert!(cmd_obs.ok);
                    assert!(cmd_obs.output.contains("tests_ok"));
                    Ok(ReviewerOutput {
                        verdict: ReviewerVerdict::Approved {
                            notes: "Clean syntax and verification command passed".to_owned(),
                        },
                        usage,
                        raw_transcript: Some(format!("{RAW_REVIEWER_NOISE}: approved subtask 1")),
                    })
                } else {
                    let call_idx = self.subtask2_calls.fetch_add(1, Ordering::SeqCst);
                    // Deliberately emit a huge 16 KiB test log to verify <= 4 KiB compression!
                    let huge_test_log = "FAILED test_label_contract assertion mismatch\n".repeat(400);
                    Ok(ReviewerOutput {
                        verdict: ReviewerVerdict::ChangesRequested(ReviewFailureBrief {
                            attempt: u32::try_from(call_idx + 1).unwrap_or(1),
                            summary: "label() output still does not satisfy acceptance criteria"
                                .to_owned(),
                            diagnostics: Vec::new(),
                            test_output: Some(huge_test_log),
                        }),
                        usage,
                        raw_transcript: Some(format!("{RAW_REVIEWER_NOISE}: endless rejection")),
                    })
                }
            })
        }
    }

    #[tokio::test]
    async fn pipeline_planner_coder_reviewer_compresses_context_and_retries_up_to_max_2() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("canonicalize");
        fs::create_dir_all(root.join("src")).expect("mkdir src");

        let math_rs = root.join("src/math.rs");
        let text_rs = root.join("src/text.rs");
        let math_orig = "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n";
        let text_orig = "pub fn label() -> &'static str {\n    \"v0\"\n}\n";
        fs::write(&math_rs, math_orig).expect("write math.rs");
        fs::write(&text_rs, text_orig).expect("write text.rs");
        fs::write(root.join(".env"), "TOP_SECRET=should_never_enter_repomap\n")
            .expect("write .env");

        let policy = Arc::new(RwLock::new(SecurityPolicy::default()));
        let staged = Arc::new(RwLock::new(StagedDiffStore::new()));
        let (gate, mut gate_rx) = ShellExecutionGate::channel(4);
        let registry = Arc::new(ToolRegistry::new(
            root.clone(),
            Arc::clone(&policy),
            Arc::clone(&staged),
            Some(gate),
        ));
        let repo_map = WorkspaceRepoMap::default();
        let stop = StopController::new();
        let (pipeline, telemetry_rx) =
            AiTeamPipeline::new(root.clone(), policy, registry, repo_map, stop);

        let approver = tokio::spawn(async move {
            while let Some(pending) = gate_rx.recv().await {
                pending
                    .respond(ShellApprovalDecision::ApproveOnce)
                    .expect("approve reviewer command");
            }
        });

        let planner = MockTeamPlanner {
            saw_repo_map: Mutex::new(String::new()),
        };
        let coder = MockTeamCoder {
            subtask1_calls: AtomicUsize::new(0),
            subtask2_calls: AtomicUsize::new(0),
            max_feedback_bytes_seen: Mutex::new(0),
        };
        let reviewer = MockTeamReviewer {
            subtask1_calls: AtomicUsize::new(0),
            subtask2_calls: AtomicUsize::new(0),
        };

        let outcome = pipeline
            .run("Harden math and update text", &planner, &coder, &reviewer)
            .await
            .expect("pipeline run");

        drop(pipeline);
        let _ = approver.await;

        // Planner received RepoMap with public signatures and ZERO .env exposure!
        let seen_map = planner.saw_repo_map.lock().expect("lock").clone();
        assert!(seen_map.contains("src/math.rs"));
        assert!(seen_map.contains("pub fn add"));
        assert!(!seen_map.contains(".env"));
        assert!(!seen_map.contains("TOP_SECRET"));

        // Verify strict attempt / retry bounds!
        assert_eq!(coder.subtask1_calls.load(Ordering::SeqCst), 2);
        assert_eq!(reviewer.subtask1_calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            coder.subtask2_calls.load(Ordering::SeqCst),
            3,
            "initial + max 2 retries = 3 attempts hard cap"
        );
        assert_eq!(reviewer.subtask2_calls.load(Ordering::SeqCst), 3);
        assert!(*coder.max_feedback_bytes_seen.lock().expect("lock") <= MAX_REVIEW_FAILURE_BRIEF_BYTES);

        match outcome {
            PipelineOutcome::Completed {
                subtask_reports,
                total_tokens,
                staged_files,
                staged_hunks,
                ..
            } => {
                assert_eq!(subtask_reports.len(), 2);
                assert!(matches!(
                    subtask_reports[0].status,
                    SubtaskStatus::Approved { .. }
                ));
                assert_eq!(subtask_reports[0].attempts, 2);
                assert_eq!(subtask_reports[0].retries_used, 1);

                assert!(matches!(
                    subtask_reports[1].status,
                    SubtaskStatus::FailedAfterRetries { .. }
                ));
                assert_eq!(subtask_reports[1].attempts, 3);
                assert_eq!(subtask_reports[1].retries_used, MAX_REVIEW_RETRIES);
                if let SubtaskStatus::FailedAfterRetries { last_failure } =
                    &subtask_reports[1].status
                {
                    assert!(last_failure.estimated_bytes() <= MAX_REVIEW_FAILURE_BRIEF_BYTES);
                }

                assert!(total_tokens > 0);
                // Subtask 1 (src/math.rs) stays staged; Subtask 2 (src/text.rs) was rolled back on FailedAfterRetries!
                assert_eq!(staged_files, 1);
                assert!(staged_hunks >= 1);
            }
            other => panic!("expected Completed, got {other:?}"),
        }

        // Verify rollback: src/math.rs remains staged, src/text.rs was cleanly reverted.
        {
            let store = staged.read().expect("staged read");
            assert!(store.get(&math_rs).is_some());
            assert!(store.get(&text_rs).is_none());
        }

        // Disk MUST remain 100% untouched until explicit user accept!
        assert_eq!(fs::read_to_string(&math_rs).expect("math disk"), math_orig);
        assert_eq!(fs::read_to_string(&text_rs).expect("text disk"), text_orig);

        let snap = telemetry_rx.borrow().clone();
        assert!(!snap.active);
        assert!(!snap.cancelled);
        assert_eq!(snap.staged_files, 1);
        assert!(snap.total_tokens() > 0);
    }

    struct BoundedFootprintPlanner {
        observed_map_bytes: Mutex<usize>,
    }

    impl PlannerModel for BoundedFootprintPlanner {
        fn plan<'a>(
            &'a self,
            input: &'a PlannerInput,
            _tools: &'a ScopedToolExecutor,
        ) -> BoxFuture<'a, Result<PlannerOutput, AgentsError>> {
            Box::pin(async move {
                *self.observed_map_bytes.lock().expect("lock") = input.repo_map.len();
                let subtasks = (0..4u32)
                    .map(|i| {
                        let target = if i % 2 == 0 {
                            "src/mod_01.rs"
                        } else {
                            "src/mod_02.rs"
                        };
                        SubtaskSpec {
                            id: i + 1,
                            title: format!("Refine module step {}", i + 1),
                            target_files: vec![target.to_owned()],
                            acceptance_criteria: "Keep public signature valid".to_owned(),
                        }
                    })
                    .collect();
                Ok(PlannerOutput {
                    plan: ExecutionPlan {
                        summary: "X".repeat(8192), // Intentionally oversized -> must be compressed!
                        subtasks,
                    },
                    usage: TokenUsage {
                        prompt_tokens: 500,
                        completion_tokens: 150,
                    },
                    raw_transcript: Some("HUGE_TRANSCRIPT ".repeat(2000)),
                })
            })
        }
    }

    struct BoundedFootprintCoder {
        max_input_bytes: Mutex<usize>,
    }

    impl CoderModel for BoundedFootprintCoder {
        fn implement_subtask<'a>(
            &'a self,
            input: &'a CoderSubtaskInput,
            tools: &'a ScopedToolExecutor,
        ) -> BoxFuture<'a, Result<CoderOutput, AgentsError>> {
            Box::pin(async move {
                let bytes = input.estimated_bytes();
                {
                    let mut max_seen = self.max_input_bytes.lock().expect("lock");
                    *max_seen = (*max_seen).max(bytes);
                }

                let target = input.subtask.target_files[0].clone();
                let idx = input.subtask.id;
                let (search, replace) = match idx {
                    1 => (
                        "pub fn compute_01(x: u32) -> u32 {\n    let mut acc = x;\n".to_owned(),
                        "pub fn compute_01(x: u32) -> u32 {\n    let mut acc = x.saturating_add(1);\n"
                            .to_owned(),
                    ),
                    2 => (
                        "pub fn compute_02(x: u32) -> u32 {\n    let mut acc = x;\n".to_owned(),
                        "pub fn compute_02(x: u32) -> u32 {\n    let mut acc = x.saturating_add(2);\n"
                            .to_owned(),
                    ),
                    3 => (
                        "pub fn compute_01(x: u32) -> u32 {\n    let mut acc = x.saturating_add(1);\n"
                            .to_owned(),
                        "pub fn compute_01(x: u32) -> u32 {\n    let mut acc = x.saturating_add(3);\n"
                            .to_owned(),
                    ),
                    _ => (
                        "pub fn compute_02(x: u32) -> u32 {\n    let mut acc = x.saturating_add(2);\n"
                            .to_owned(),
                        "pub fn compute_02(x: u32) -> u32 {\n    let mut acc = x.saturating_add(4);\n"
                            .to_owned(),
                    ),
                };

                let obs = tools
                    .execute(ToolCall::PatchFile {
                        path: target.clone(),
                        edits: vec![PatchBlock {
                            search,
                            replace,
                            replace_all: false,
                        }],
                    })
                    .await?;
                assert!(obs.ok);

                Ok(CoderOutput {
                    summary: "S".repeat(4096), // Intentionally oversized -> must be compressed!
                    modified_files: vec![target],
                    usage: TokenUsage {
                        prompt_tokens: 200,
                        completion_tokens: 80,
                    },
                    raw_transcript: Some("CODER_NOISE ".repeat(2000)),
                })
            })
        }
    }

    struct BoundedFootprintReviewer {
        max_reviewer_input_bytes: Mutex<usize>,
    }

    impl ReviewerModel for BoundedFootprintReviewer {
        fn review_subtask<'a>(
            &'a self,
            input: &'a ReviewerInput,
            _tools: &'a ScopedToolExecutor,
        ) -> BoxFuture<'a, Result<ReviewerOutput, AgentsError>> {
            Box::pin(async move {
                assert!(input.coder_summary.estimated_bytes() <= MAX_CODER_SUMMARY_BYTES);
                let mut max_seen = self.max_reviewer_input_bytes.lock().expect("lock");
                *max_seen = (*max_seen).max(input.estimated_bytes());
                Ok(ReviewerOutput::new(
                    ReviewerVerdict::Approved {
                        notes: "ok".to_owned(),
                    },
                    TokenUsage {
                        prompt_tokens: 120,
                        completion_tokens: 40,
                    },
                ))
            })
        }
    }

    #[tokio::test]
    async fn pipeline_keeps_memory_footprint_low_and_bounded_across_many_files_and_steps() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("canonicalize");
        fs::create_dir_all(root.join("src")).expect("mkdir src");
        fs::write(root.join(".env"), "SECRET=never_indexed\n").expect("write .env");

        // Seed 64 Rust source files with lengthy private bodies to verify low RAM & incremental updates.
        for i in 0..64usize {
            let body = format!(
                "pub struct ModuleState{i:02} {{\n    pub count: u32,\n}}\n\n\
                 pub fn compute_{i:02}(x: u32) -> u32 {{\n    let mut acc = x;\n{}\n    acc\n}}\n\n\
                 fn private_helper_{i:02}(v: u32) -> u32 {{\n    v.wrapping_mul(31)\n}}\n",
                "    acc = acc.wrapping_add(1);\n".repeat(40),
            );
            fs::write(root.join(format!("src/mod_{i:02}.rs")), body).expect("seed rust file");
        }

        let policy = Arc::new(RwLock::new(SecurityPolicy::default()));
        let staged = Arc::new(RwLock::new(StagedDiffStore::new()));
        let registry = Arc::new(ToolRegistry::new(
            root.clone(),
            Arc::clone(&policy),
            staged,
            None,
        ));
        let repo_map = WorkspaceRepoMap::default();

        // Warm initial RepoMap scan: 64 files parsed once, tiny RAM footprint!
        let stats_initial = repo_map.refresh(&root, &policy.read().expect("policy"));
        assert_eq!(stats_initial.tracked_files, 64);
        assert_eq!(stats_initial.parse_count, 64);
        assert!(
            stats_initial.estimated_bytes < 64 * 1024,
            "RepoMap RAM must stay < 64 KiB across 64 files, got {}",
            stats_initial.estimated_bytes
        );

        let stop = StopController::new();
        let (pipeline, _rx) =
            AiTeamPipeline::new(root.clone(), Arc::clone(&policy), registry, repo_map.clone(), stop);

        let planner = BoundedFootprintPlanner {
            observed_map_bytes: Mutex::new(0),
        };
        let coder = BoundedFootprintCoder {
            max_input_bytes: Mutex::new(0),
        };
        let reviewer = BoundedFootprintReviewer {
            max_reviewer_input_bytes: Mutex::new(0),
        };

        let outcome = pipeline
            .run("Refactor 2 modules in a 64-file repo", &planner, &coder, &reviewer)
            .await
            .expect("pipeline run");
        assert!(outcome.all_approved());

        // Check incremental RepoMap behavior:
        // - Pipeline refresh hit cache for all 64 unchanged files!
        // - Only the 4 incremental staged patches re-parsed their 1 modified file each (total parse_count == 64 + 4 == 68, NOT 64*5)!
        let stats_after = repo_map.stats();
        assert_eq!(stats_after.tracked_files, 64);
        assert!(
            stats_after.estimated_bytes < 64 * 1024,
            "RepoMap RAM must stay < 64 KiB after pipeline, got {}",
            stats_after.estimated_bytes
        );
        assert!(
            stats_after.cache_hits >= 64,
            "Untouched files must be served from cache, got cache_hits={}",
            stats_after.cache_hits
        );
        assert!(
            stats_after.parse_count <= stats_initial.parse_count + 4,
            "Incremental updates must NOT re-parse untouched files: initial={}, after={}",
            stats_initial.parse_count,
            stats_after.parse_count
        );

        // Verify strict inter-agent payload compression budgets!
        let map_bytes = *planner.observed_map_bytes.lock().expect("lock");
        assert!(map_bytes <= DEFAULT_PLANNER_MAP_BYTES);

        let max_coder_in = *coder.max_input_bytes.lock().expect("lock");
        assert!(
            max_coder_in
                <= MAX_PLAN_SUMMARY_BYTES
                    + MAX_SUBTASK_TEXT_BYTES * 2
                    + MAX_TARGET_SIGNATURES_BYTES
                    + MAX_PRIOR_SUMMARIES_BYTES
                    + MAX_REVIEW_FAILURE_BRIEF_BYTES
                    + 512,
            "Coder handoff payload must stay tightly bounded, got {max_coder_in} bytes"
        );

        let max_rev_in = *reviewer.max_reviewer_input_bytes.lock().expect("lock");
        assert!(
            max_rev_in <= MAX_CODER_SUMMARY_BYTES + MAX_SUBTASK_TEXT_BYTES * 2 + 1024,
            "Reviewer handoff payload must stay tightly bounded, got {max_rev_in} bytes"
        );
    }

    struct SlowPlanner;

    impl PlannerModel for SlowPlanner {
        fn plan<'a>(
            &'a self,
            _input: &'a PlannerInput,
            _tools: &'a ScopedToolExecutor,
        ) -> BoxFuture<'a, Result<PlannerOutput, AgentsError>> {
            Box::pin(async {
                tokio::time::sleep(Duration::from_secs(30)).await;
                Ok(PlannerOutput::new(
                    ExecutionPlan {
                        summary: "never".to_owned(),
                        subtasks: Vec::new(),
                    },
                    TokenUsage::default(),
                ))
            })
        }
    }

    struct UnusedCoder;
    impl CoderModel for UnusedCoder {
        fn implement_subtask<'a>(
            &'a self,
            _input: &'a CoderSubtaskInput,
            _tools: &'a ScopedToolExecutor,
        ) -> BoxFuture<'a, Result<CoderOutput, AgentsError>> {
            Box::pin(async {
                Ok(CoderOutput::new(
                    String::new(),
                    Vec::new(),
                    TokenUsage::default(),
                ))
            })
        }
    }

    struct UnusedReviewer;
    impl ReviewerModel for UnusedReviewer {
        fn review_subtask<'a>(
            &'a self,
            _input: &'a ReviewerInput,
            _tools: &'a ScopedToolExecutor,
        ) -> BoxFuture<'a, Result<ReviewerOutput, AgentsError>> {
            Box::pin(async {
                Ok(ReviewerOutput::new(
                    ReviewerVerdict::Approved {
                        notes: String::new(),
                    },
                    TokenUsage::default(),
                ))
            })
        }
    }

    #[tokio::test]
    async fn pipeline_cancels_instantly_on_stop_controller() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("canonicalize");
        let policy = Arc::new(RwLock::new(SecurityPolicy::default()));
        let staged = Arc::new(RwLock::new(StagedDiffStore::new()));
        let registry = Arc::new(ToolRegistry::new(root.clone(), Arc::clone(&policy), staged, None));
        let repo_map = WorkspaceRepoMap::default();
        let stop = StopController::new();
        let trigger = stop.clone();

        let (pipeline, rx) = AiTeamPipeline::new(root, policy, registry, repo_map, stop);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(25)).await;
            trigger.stop_all();
        });

        let started = std::time::Instant::now();
        let outcome = pipeline
            .run("cancel me", &SlowPlanner, &UnusedCoder, &UnusedReviewer)
            .await
            .expect("cancelled cleanly");

        assert!(matches!(outcome, PipelineOutcome::Cancelled { .. }));
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(rx.borrow().cancelled);
    }

    #[tokio::test]
    async fn reviewer_run_command_verifies_staged_edits_in_isolated_overlay_leaving_disk_untouched() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("canonicalize");
        fs::create_dir_all(root.join("src")).expect("mkdir src");
        fs::create_dir_all(root.join(".git")).expect("mkdir .git");
        fs::create_dir_all(root.join("target")).expect("mkdir target");

        let lib_rs = root.join("src/lib.rs");
        let original = "pub fn version() -> &'static str {\n    \"OLD_DISK_VERSION\"\n}\n";
        fs::write(&lib_rs, original).expect("write src/lib.rs");
        let git_head = root.join(".git/HEAD");
        fs::write(&git_head, "ref: refs/heads/main\n").expect("write .git/HEAD");
        let target_marker = root.join("target/cached_artifact.txt");
        fs::write(&target_marker, "keep_me").expect("write target artifact");

        // 1. Verify StagedVerificationOverlay directly: skips .git, preserves target on Drop, materializes staged + new files.
        let overlay_path = {
            let overlay = StagedVerificationOverlay::materialize(
                &root,
                &[
                    (
                        PathBuf::from("src/lib.rs"),
                        "pub fn version() -> &'static str {\n    \"STAGED_RAM_VERSION\"\n}\n"
                            .to_owned(),
                    ),
                    (
                        PathBuf::from("src/brand_new/mod.rs"),
                        "pub fn created_in_ram() -> u32 { 42 }\n".to_owned(),
                    ),
                ],
            )
            .expect("materialize overlay");

            assert!(!overlay.root().join(".git").exists(), ".git must be skipped");
            assert_eq!(
                fs::read_to_string(overlay.root().join("src/lib.rs")).expect("read overlay lib.rs"),
                "pub fn version() -> &'static str {\n    \"STAGED_RAM_VERSION\"\n}\n"
            );
            assert!(overlay.root().join("src/brand_new/mod.rs").is_file());
            #[cfg(unix)]
            assert!(
                overlay.root().join("target/cached_artifact.txt").is_file(),
                "target/ should be symlinked for fast builds"
            );
            overlay.root().to_path_buf()
        };
        assert!(
            !overlay_path.exists(),
            "RAII Drop must delete temporary overlay directory"
        );
        assert!(
            target_marker.is_file(),
            "Dropping overlay must NOT delete real workspace target/ contents"
        );
        assert_eq!(
            fs::read_to_string(&git_head).expect("read .git/HEAD"),
            "ref: refs/heads/main\n"
        );

        // 2. End-to-end Reviewer ScopedToolExecutor running a real shell command verifying Coder's staged edits!
        let policy = Arc::new(RwLock::new(SecurityPolicy::default()));
        let staged = Arc::new(RwLock::new(StagedDiffStore::new()));
        let (gate, mut gate_rx) = ShellExecutionGate::channel(4);
        let registry = Arc::new(ToolRegistry::new(
            root.clone(),
            Arc::clone(&policy),
            Arc::clone(&staged),
            Some(gate),
        ));
        let repo_map = WorkspaceRepoMap::default();

        let coder = ScopedToolExecutor::new(
            PipelineRole::Coder,
            root.clone(),
            Arc::clone(&policy),
            Arc::clone(&registry),
            repo_map.clone(),
        )
        .with_allowed_target_files(&["src/lib.rs".to_owned()]);

        // Coder attempts to patch outside subtask target_files -> rejected with PermissionDenied("subtask-scope").
        let scope_err = coder
            .execute(ToolCall::PatchFile {
                path: "src/other.rs".to_owned(),
                edits: vec![PatchBlock {
                    search: String::new(),
                    replace: "pub fn sneak() {}".to_owned(),
                    replace_all: false,
                }],
            })
            .await
            .expect_err("Coder must be blocked from patching files outside subtask.target_files");
        assert!(matches!(scope_err, AgentsError::PermissionDenied(_)));
        assert!(
            scope_err.to_string().contains("subtask-scope"),
            "expected subtask-scope error, got: {scope_err}"
        );

        // Coder stages valid patch to target file src/lib.rs.
        let patched = coder
            .execute(ToolCall::PatchFile {
                path: "src/lib.rs".to_owned(),
                edits: vec![PatchBlock {
                    search: "OLD_DISK_VERSION".to_owned(),
                    replace: "STAGED_RAM_VERSION".to_owned(),
                    replace_all: false,
                }],
            })
            .await
            .expect("coder patch src/lib.rs");
        assert!(patched.ok);
        // Real disk file is STILL untouched!
        assert_eq!(fs::read_to_string(&lib_rs).expect("read real disk"), original);

        // Reviewer runs command that FAILS on old disk file and SUCCEEDS ONLY against staged edit!
        let reviewer = ScopedToolExecutor::new(
            PipelineRole::Reviewer,
            root.clone(),
            Arc::clone(&policy),
            Arc::clone(&registry),
            repo_map,
        );
        let approver = tokio::spawn(async move {
            let pending = gate_rx.recv().await.expect("reviewer command approval");
            assert_eq!(pending.request.agent_name, "reviewer");
            assert_ne!(
                pending.request.working_dir, root,
                "Reviewer command must run inside isolated overlay, not real workspace"
            );
            pending
                .respond(ShellApprovalDecision::ApproveOnce)
                .expect("approve");
        });

        let verify_obs = reviewer
            .execute(ToolCall::RunCommand {
                command: "grep -q STAGED_RAM_VERSION src/lib.rs && test ! -d .git && echo OVERLAY_VERIFIED"
                    .to_owned(),
                args: Vec::new(),
                working_dir: None,
                reason: Some("verify staged edit without mutating disk".to_owned()),
            })
            .await
            .expect("reviewer run_command");
        approver.await.expect("approver task");
        assert!(
            verify_obs.ok,
            "Reviewer command must observe Coder's staged edits: {}",
            verify_obs.output
        );
        assert!(verify_obs.output.contains("OVERLAY_VERIFIED"));

        // Real workspace file on disk STILL remains 100% untouched!
        assert_eq!(fs::read_to_string(&lib_rs).expect("disk unchanged"), original);
    }

    #[test]
    fn coder_summary_and_reviewer_diagnostics_handle_oversized_utf8_filenames_and_redaction() {
        // Single filename far larger than max_bytes (including multi-byte Thai + emoji UTF-8!) must NEVER panic.
        let huge_utf8_name = format!("src/{}_ไฟล์_🚀.rs", "segment/".repeat(40));
        let summary = CoderSubtaskSummary {
            subtask_id: 1,
            summary: "Updated sk-proj-abcdefghijklmnopqrstuvwxyz0123456789 auth flow".to_owned(),
            modified_files: vec![huge_utf8_name.clone(), "src/second.rs".to_owned()],
            compact_diff: "+const KEY = \"AKIAIOSFODNN7EXAMPLE\";\n".repeat(20),
        }
        .into_bounded(64, true);

        assert!(summary.estimated_bytes() <= 64);
        assert!(!summary.summary.contains("sk-proj-"));
        assert!(!summary.compact_diff.contains("AKIAIOSFODNN7EXAMPLE"));

        // Edge case: tiny budgets including 0, 1, 3, 15 must never underflow or panic.
        for cap in [0usize, 1, 3, 7, 15, 32, 128] {
            let bounded = CoderSubtaskSummary {
                subtask_id: 2,
                summary: "สรุปการแก้ไขโค้ด".repeat(10),
                modified_files: vec![huge_utf8_name.clone()],
                compact_diff: "diff".repeat(50),
            }
            .into_bounded(cap, true);
            assert!(
                bounded.estimated_bytes() <= cap,
                "cap={cap}, got={}",
                bounded.estimated_bytes()
            );
        }

        // ReviewFailureBrief also redacts secrets & bounds oversized diagnostics strictly.
        let brief = ReviewFailureBrief {
            attempt: 1,
            summary: "Failed with sk-proj-abcdefghijklmnopqrstuvwxyz0123456789".to_owned(),
            diagnostics: vec![FileDiagnostic {
                path: "a/".repeat(300),
                line: 1,
                col: 1,
                is_error: true,
                message: "Error near AKIAIOSFODNN7EXAMPLE".repeat(30),
            }],
            test_output: Some("leak sk-proj-abcdefghijklmnopqrstuvwxyz0123456789\n".repeat(100)),
        }
        .into_bounded(512, true);
        assert!(brief.estimated_bytes() <= 512);
        assert!(!brief.summary.contains("sk-proj-"));
        if let Some(out) = &brief.test_output {
            assert!(!out.contains("sk-proj-"));
        }
        for d in &brief.diagnostics {
            assert!(d.path.len() <= 160);
            assert!(!d.message.contains("AKIAIOSFODNN7EXAMPLE"));
        }
    }

    #[tokio::test]
    async fn pipeline_truncates_over_12_subtasks_bridges_lsp_diagnostics_and_cancels_mid_phase() {
        use crate::tool_loop::{
            CachedLspDiagnosticChecker, CompositeDiagnosticChecker, DiagnosticSeverity,
            LspDiagnosticEntry,
        };

        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("canonicalize");
        fs::create_dir_all(root.join("src")).expect("mkdir src");
        let file = root.join("src/mod.rs");
        fs::write(&file, "pub fn val() -> i32 { 0 }\n").expect("write mod.rs");

        // 1. MAX_PIPELINE_SUBTASKS (>12) truncation + CachedLspDiagnosticChecker bridge + telemetry callback.
        let lsp = Arc::new(CachedLspDiagnosticChecker::new());
        lsp.set_diagnostics(
            &file,
            vec![LspDiagnosticEntry {
                line: 1,
                col: 23,
                severity: DiagnosticSeverity::Error,
                message: "LSP type check error near AKIAIOSFODNN7EXAMPLE".to_owned(),
            }],
        );
        let composite = Arc::new(CompositeDiagnosticChecker::with_treesitter_and_lsp(Arc::clone(
            &lsp,
        )));

        let policy = Arc::new(RwLock::new(SecurityPolicy::default()));
        let staged = Arc::new(RwLock::new(StagedDiffStore::new()));
        let registry = Arc::new(
            ToolRegistry::new(root.clone(), Arc::clone(&policy), Arc::clone(&staged), None)
                .with_diagnostic_checker(composite),
        );
        let repo_map = WorkspaceRepoMap::default();
        let stop = StopController::new();

        let telemetry_events = Arc::new(Mutex::new(Vec::<AgentTelemetrySnapshot>::new()));
        let cb_events = Arc::clone(&telemetry_events);
        let (pipeline, _rx) = AiTeamPipeline::new(
            root.clone(),
            Arc::clone(&policy),
            Arc::clone(&registry),
            repo_map.clone(),
            stop,
        );
        let pipeline = pipeline.with_telemetry_callback(Arc::new(move |snap| {
            cb_events.lock().expect("lock cb").push(snap);
        }));

        struct ManySubtasksPlanner;
        impl PlannerModel for ManySubtasksPlanner {
            fn plan<'a>(
                &'a self,
                _input: &'a PlannerInput,
                _tools: &'a ScopedToolExecutor,
            ) -> BoxFuture<'a, Result<PlannerOutput, AgentsError>> {
                Box::pin(async {
                    let subtasks = (1..=18u32)
                        .map(|i| SubtaskSpec {
                            id: i,
                            title: format!("Subtask {i}"),
                            target_files: vec!["src/mod.rs".to_owned()],
                            acceptance_criteria: "ok".to_owned(),
                        })
                        .collect();
                    Ok(PlannerOutput::new(
                        ExecutionPlan {
                            summary: "18 tasks".to_owned(),
                            subtasks,
                        },
                        TokenUsage {
                            prompt_tokens: 10,
                            completion_tokens: 5,
                        },
                    ))
                })
            }
        }

        struct PatchOnceCoder {
            counter: AtomicUsize,
        }
        impl CoderModel for PatchOnceCoder {
            fn implement_subtask<'a>(
                &'a self,
                _input: &'a CoderSubtaskInput,
                tools: &'a ScopedToolExecutor,
            ) -> BoxFuture<'a, Result<CoderOutput, AgentsError>> {
                Box::pin(async move {
                    let n = self.counter.fetch_add(1, Ordering::SeqCst);
                    let search = format!("pub fn val() -> i32 {{ {n} }}");
                    let replace = format!("pub fn val() -> i32 {{ {} }}", n + 1);
                    let obs = tools
                        .execute(ToolCall::PatchFile {
                            path: "src/mod.rs".to_owned(),
                            edits: vec![PatchBlock {
                                search,
                                replace,
                                replace_all: false,
                            }],
                        })
                        .await?;
                    assert!(obs.ok);
                    Ok(CoderOutput::new(
                        format!("bump {n}"),
                        vec!["src/mod.rs".to_owned()],
                        TokenUsage {
                            prompt_tokens: 10,
                            completion_tokens: 5,
                        },
                    ))
                })
            }
        }

        struct LspCheckingReviewer {
            saw_lsp_diag: Mutex<bool>,
        }
        impl ReviewerModel for LspCheckingReviewer {
            fn review_subtask<'a>(
                &'a self,
                input: &'a ReviewerInput,
                _tools: &'a ScopedToolExecutor,
            ) -> BoxFuture<'a, Result<ReviewerOutput, AgentsError>> {
                Box::pin(async move {
                    for d in &input.auto_lsp_diagnostics {
                        assert!(!d.message.contains("AKIAIOSFODNN7EXAMPLE"));
                        if d.message.contains("LSP type check error") {
                            *self.saw_lsp_diag.lock().expect("lock") = true;
                        }
                    }
                    Ok(ReviewerOutput::new(
                        ReviewerVerdict::Approved {
                            notes: "ok".to_owned(),
                        },
                        TokenUsage {
                            prompt_tokens: 5,
                            completion_tokens: 5,
                        },
                    ))
                })
            }
        }

        let coder = PatchOnceCoder {
            counter: AtomicUsize::new(0),
        };
        let reviewer = LspCheckingReviewer {
            saw_lsp_diag: Mutex::new(false),
        };
        let outcome = pipeline
            .run("truncation + lsp", &ManySubtasksPlanner, &coder, &reviewer)
            .await
            .expect("pipeline run");

        match outcome {
            PipelineOutcome::Completed {
                plan,
                subtask_reports,
                ..
            } => {
                assert_eq!(plan.subtasks.len(), MAX_PIPELINE_SUBTASKS);
                assert_eq!(subtask_reports.len(), MAX_PIPELINE_SUBTASKS);
            }
            other => panic!("expected Completed, got {other:?}"),
        }
        assert!(
            *reviewer.saw_lsp_diag.lock().expect("lock"),
            "Reviewer must receive real cached LSP diagnostics bridged into CompositeDiagnosticChecker"
        );
        {
            let events = telemetry_events.lock().expect("lock events");
            assert!(events
                .iter()
                .any(|e| e.active_tool.as_deref().is_some_and(|t| t.starts_with("Planner:"))));
            assert!(events
                .iter()
                .any(|e| e.active_tool.as_deref().is_some_and(|t| t.starts_with("Coder"))));
            assert!(events
                .iter()
                .any(|e| e.active_tool.as_deref().is_some_and(|t| t.starts_with("Reviewer"))));
            assert!(events.iter().any(|e| e.diagnostics_count >= 1));
        }

        // 2. Mid-phase cancellation during Reviewer turn.
        struct OneSubtaskPlanner;
        impl PlannerModel for OneSubtaskPlanner {
            fn plan<'a>(
                &'a self,
                _input: &'a PlannerInput,
                _tools: &'a ScopedToolExecutor,
            ) -> BoxFuture<'a, Result<PlannerOutput, AgentsError>> {
                Box::pin(async {
                    Ok(PlannerOutput::new(
                        ExecutionPlan {
                            summary: "single".to_owned(),
                            subtasks: vec![SubtaskSpec {
                                id: 1,
                                title: "cancel during reviewer".to_owned(),
                                target_files: vec!["src/mod.rs".to_owned()],
                                acceptance_criteria: "ok".to_owned(),
                            }],
                        },
                        TokenUsage::default(),
                    ))
                })
            }
        }
        struct HangingReviewer;
        impl ReviewerModel for HangingReviewer {
            fn review_subtask<'a>(
                &'a self,
                _input: &'a ReviewerInput,
                _tools: &'a ScopedToolExecutor,
            ) -> BoxFuture<'a, Result<ReviewerOutput, AgentsError>> {
                Box::pin(async {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    Ok(ReviewerOutput::new(
                        ReviewerVerdict::Approved {
                            notes: "never".to_owned(),
                        },
                        TokenUsage::default(),
                    ))
                })
            }
        }

        let stop2 = StopController::new();
        let trigger2 = stop2.clone();
        let (pipeline2, rx2) = AiTeamPipeline::new(root, policy, registry, repo_map, stop2);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            trigger2.stop_all();
        });
        let started = std::time::Instant::now();
        let cancelled = pipeline2
            .run("cancel mid-reviewer", &OneSubtaskPlanner, &UnusedCoder, &HangingReviewer)
            .await
            .expect("cancelled cleanly");
        assert!(matches!(
            cancelled,
            PipelineOutcome::Cancelled { plan: Some(_), .. }
        ));
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(rx2.borrow().cancelled);
    }

    #[tokio::test]
    async fn end_to_end_enterprise_http_pipeline_executes_planner_coder_reviewer_over_mock_server() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use vimrs_config::{EndpointProfile, EndpointProviderKind, ResolvedRoleEndpoint};

        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("canonicalize");
        fs::create_dir_all(root.join("src")).expect("mkdir src");
        let calc_rs = root.join("src/calc.rs");
        let orig_calc = "pub fn double(n: i32) -> i32 {\n    n + n\n}\n";
        fs::write(&calc_rs, orig_calc).expect("write calc.rs");

        // Scripted OpenAI-compatible HTTP server driving all 3 concrete Enterprise models:
        // Turn 1 (Planner): calls `repo_map` tool -> Turn 2 (Planner): returns JSON ExecutionPlan.
        // Turn 3 (Coder): calls `patch_file` tool -> Turn 4 (Coder): returns JSON Coder summary.
        // Turn 5 (Reviewer): calls `run_command` to verify staged overlay -> Turn 6 (Reviewer): returns JSON Approved.
        let responses: Vec<String> = vec![
            serde_json::json!({
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "content": null,
                        "tool_calls": [{
                            "id": "call_plan_1",
                            "type": "function",
                            "function": {
                                "name": "repo_map",
                                "arguments": "{\"files\":[\"src/calc.rs\"],\"max_bytes\":2048}"
                            }
                        }]
                    }
                }],
                "usage": { "prompt_tokens": 100, "completion_tokens": 20 }
            })
            .to_string(),
            serde_json::json!({
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "content": "```json\n{\"summary\":\"Use saturating_mul in calc\",\"subtasks\":[{\"id\":1,\"title\":\"Switch double to saturating_mul\",\"target_files\":[\"src/calc.rs\"],\"acceptance_criteria\":\"double uses saturating_mul(2)\"}]}\n```"
                    }
                }],
                "usage": { "prompt_tokens": 140, "completion_tokens": 45 }
            })
            .to_string(),
            serde_json::json!({
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "content": null,
                        "tool_calls": [{
                            "id": "call_code_1",
                            "type": "function",
                            "function": {
                                "name": "patch_file",
                                "arguments": "{\"path\":\"src/calc.rs\",\"edits\":[{\"search\":\"n + n\",\"replace\":\"n.saturating_mul(2)\"}]}"
                            }
                        }]
                    }
                }],
                "usage": { "prompt_tokens": 150, "completion_tokens": 35 }
            })
            .to_string(),
            serde_json::json!({
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "content": "{\"summary\":\"Updated double() to use saturating_mul(2)\",\"modified_files\":[\"src/calc.rs\"]}"
                    }
                }],
                "usage": { "prompt_tokens": 180, "completion_tokens": 30 }
            })
            .to_string(),
            serde_json::json!({
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "content": null,
                        "tool_calls": [{
                            "id": "call_rev_1",
                            "type": "function",
                            "function": {
                                "name": "run_command",
                                "arguments": "{\"command\":\"grep -q saturating_mul src/calc.rs && echo PASS_OVERLAY\",\"reason\":\"verify staged edit\"}"
                            }
                        }]
                    }
                }],
                "usage": { "prompt_tokens": 130, "completion_tokens": 25 }
            })
            .to_string(),
            serde_json::json!({
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "content": "{\"verdict\":\"approved\",\"notes\":\"Verified saturating_mul in isolated staged overlay\"}"
                    }
                }],
                "usage": { "prompt_tokens": 160, "completion_tokens": 25 }
            })
            .to_string(),
        ];

        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind mock llm listener");
        let addr = listener.local_addr().expect("local addr");
        let server_task = tokio::spawn(async move {
            for body in responses {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let mut hdr_end = None;
                let mut content_len = 0usize;
                while buf.len() < 256 * 1024 {
                    let n = stream.read(&mut tmp).await.expect("read req");
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if hdr_end.is_none() {
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            hdr_end = Some(pos + 4);
                            for line in String::from_utf8_lossy(&buf[..pos]).lines() {
                                if let Some((k, v)) = line.split_once(':') {
                                    if k.eq_ignore_ascii_case("content-length") {
                                        content_len = v.trim().parse().unwrap_or(0);
                                    }
                                }
                            }
                        }
                    }
                    if let Some(end) = hdr_end {
                        if buf.len().saturating_sub(end) >= content_len {
                            break;
                        }
                    }
                }
                let raw = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(raw.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });

        let policy = Arc::new(RwLock::new(SecurityPolicy::default()));
        let make_client = |role: &str| -> EnterpriseEndpointClient {
            let profile = EndpointProfile {
                provider: EndpointProviderKind::OpenAiCompatible,
                base_url: format!("http://{addr}"),
                default_model: Some("gpt-4o-enterprise".to_owned()),
                timeout_secs: 15,
                ..EndpointProfile::default()
            };
            let resolved = ResolvedRoleEndpoint {
                role: role.to_owned(),
                endpoint_name: "local_mock".to_owned(),
                chat_url: profile.chat_completions_url("gpt-4o-enterprise"),
                profile,
                model: "gpt-4o-enterprise".to_owned(),
                temperature: Some(0.0),
                max_tokens: Some(1024),
            };
            EnterpriseEndpointClient::new(resolved, Arc::clone(&policy)).expect("build client")
        };

        let staged = Arc::new(RwLock::new(StagedDiffStore::new()));
        let (gate, mut gate_rx) = ShellExecutionGate::channel(4);
        let registry = Arc::new(ToolRegistry::new(
            root.clone(),
            Arc::clone(&policy),
            Arc::clone(&staged),
            Some(gate),
        ));
        let repo_map = WorkspaceRepoMap::default();
        let stop = StopController::new();

        let planner = EnterprisePlannerModel::new(make_client("planner"))
            .with_stop_controller(stop.clone());
        let coder =
            EnterpriseCoderModel::new(make_client("coder")).with_stop_controller(stop.clone());
        let reviewer = EnterpriseReviewerModel::new(make_client("reviewer"))
            .with_stop_controller(stop.clone());

        let approver = tokio::spawn(async move {
            let pending = gate_rx.recv().await.expect("reviewer shell approval");
            assert!(pending.request.command.contains("PASS_OVERLAY"));
            pending
                .respond(ShellApprovalDecision::ApproveOnce)
                .expect("approve");
        });

        let (pipeline, rx) =
            AiTeamPipeline::new(root.clone(), Arc::clone(&policy), registry, repo_map, stop);
        let outcome = pipeline
            .run("Harden calc::double", &planner, &coder, &reviewer)
            .await
            .expect("e2e enterprise pipeline run");

        approver.await.expect("approver");
        server_task.await.expect("mock http server");

        assert!(outcome.all_approved());
        match outcome {
            PipelineOutcome::Completed {
                subtask_reports,
                total_tokens,
                staged_files,
                staged_hunks,
                ..
            } => {
                assert_eq!(subtask_reports.len(), 1);
                assert_eq!(total_tokens, 1040);
                assert_eq!(staged_files, 1);
                assert_eq!(staged_hunks, 1);
            }
            other => panic!("expected Completed, got {other:?}"),
        }
        // Staged edit is ready in memory while real disk file stays 100% untouched!
        assert_eq!(fs::read_to_string(&calc_rs).expect("read disk"), orig_calc);
        let staged_text = staged
            .read()
            .expect("staged read")
            .staged_text_for(&calc_rs)
            .expect("staged calc.rs")
            .to_owned();
        assert!(staged_text.contains("n.saturating_mul(2)"));
        assert_eq!(rx.borrow().total_tokens(), 1040);
    }

    #[cfg(target_os = "linux")]
    fn read_linux_vm_rss_kib() -> Option<usize> {
        let status = fs::read_to_string("/proc/self/status").ok()?;
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:") {
                return rest.split_whitespace().next()?.parse().ok();
            }
        }
        None
    }

    #[tokio::test]
    async fn pipeline_12_subtasks_36_turns_memory_and_rss_stay_strictly_bounded() {
        use crate::staged_diff::{MAX_STAGED_FILES, MAX_STAGED_STORE_BYTES};

        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("canonicalize");
        fs::create_dir_all(root.join("src")).expect("mkdir src");

        // Seed 128 Rust source files with sizable private bodies to stress RepoMap + StagedDiffStore.
        for i in 0..128usize {
            let body = format!(
                "pub struct ServiceState{i:03} {{\n    pub rev: u32,\n}}\n\n\
                 pub fn process_{i:03}(input: u32) -> u32 {{\n    let mut acc = input;\n{}\n    acc\n}}\n\n\
                 fn internal_worker_{i:03}(x: u32) -> u32 {{\n    x.wrapping_add(7)\n}}\n",
                "    acc = acc.wrapping_add(1);\n".repeat(40)
            );
            fs::write(root.join(format!("src/svc_{i:03}.rs")), body).expect("seed svc file");
        }

        let policy = Arc::new(RwLock::new(SecurityPolicy::default()));
        let staged = Arc::new(RwLock::new(StagedDiffStore::new()));
        let registry = Arc::new(ToolRegistry::new(
            root.clone(),
            Arc::clone(&policy),
            Arc::clone(&staged),
            None,
        ));
        let repo_map = WorkspaceRepoMap::default();
        let initial_stats = repo_map.refresh(&root, &policy.read().expect("policy"));
        assert_eq!(initial_stats.tracked_files, 128);

        #[cfg(target_os = "linux")]
        let rss_before_kib = read_linux_vm_rss_kib();

        struct StressPlanner;
        impl PlannerModel for StressPlanner {
            fn plan<'a>(
                &'a self,
                _input: &'a PlannerInput,
                _tools: &'a ScopedToolExecutor,
            ) -> BoxFuture<'a, Result<PlannerOutput, AgentsError>> {
                Box::pin(async {
                    // Emit 15 subtasks -> pipeline truncates strictly to MAX_PIPELINE_SUBTASKS (12).
                    let subtasks = (0..15u32)
                        .map(|i| SubtaskSpec {
                            id: i + 1,
                            title: format!("Stress update service {i:03}"),
                            target_files: vec![format!("src/svc_{i:03}.rs")],
                            acceptance_criteria: format!("process_{i:03} reaches rev 3"),
                        })
                        .collect();
                    Ok(PlannerOutput {
                        plan: ExecutionPlan {
                            summary: "P".repeat(4096),
                            subtasks,
                        },
                        usage: TokenUsage {
                            prompt_tokens: 600,
                            completion_tokens: 200,
                        },
                        raw_transcript: Some(format!("{RAW_PLANNER_NOISE} ").repeat(512)),
                    })
                })
            }
        }

        struct StressCoder {
            turns: AtomicUsize,
            max_prior_bytes: Mutex<usize>,
            max_feedback_bytes: Mutex<usize>,
        }
        impl CoderModel for StressCoder {
            fn implement_subtask<'a>(
                &'a self,
                input: &'a CoderSubtaskInput,
                tools: &'a ScopedToolExecutor,
            ) -> BoxFuture<'a, Result<CoderOutput, AgentsError>> {
                Box::pin(async move {
                    let turn_num = self.turns.fetch_add(1, Ordering::SeqCst);
                    assert!(!input.plan_summary.contains(RAW_PLANNER_NOISE));
                    let prior_bytes: usize = input
                        .prior_completed_summaries
                        .iter()
                        .map(String::len)
                        .sum();
                    assert!(
                        prior_bytes <= MAX_PRIOR_SUMMARIES_BYTES,
                        "prior summaries exceeded 2 KiB: {prior_bytes}"
                    );
                    for p in &input.prior_completed_summaries {
                        assert!(!p.contains(RAW_PLANNER_NOISE));
                        assert!(!p.contains(RAW_CODER_NOISE));
                        assert!(!p.contains(RAW_REVIEWER_NOISE));
                    }
                    let fb_bytes = input
                        .review_feedback
                        .as_ref()
                        .map_or(0, ReviewFailureBrief::estimated_bytes);
                    assert!(fb_bytes <= MAX_REVIEW_FAILURE_BRIEF_BYTES);
                    if let Some(fb) = &input.review_feedback {
                        assert!(!fb.summary.contains(RAW_REVIEWER_NOISE));
                    }
                    {
                        let mut mp = self.max_prior_bytes.lock().expect("lock");
                        *mp = (*mp).max(prior_bytes);
                        let mut mf = self.max_feedback_bytes.lock().expect("lock");
                        *mf = (*mf).max(fb_bytes);
                    }

                    let idx = (input.subtask.id - 1) as usize;
                    let attempt_in_subtask = turn_num % 3;
                    let target = format!("src/svc_{idx:03}.rs");
                    let search = match attempt_in_subtask {
                        0 => "let mut acc = input;".to_owned(),
                        1 => "let mut acc = input.saturating_add(1);".to_owned(),
                        _ => "let mut acc = input.saturating_add(2);".to_owned(),
                    };
                    let replace = format!(
                        "let mut acc = input.saturating_add({});",
                        attempt_in_subtask + 1
                    );

                    let obs = tools
                        .execute(ToolCall::PatchFile {
                            path: target.clone(),
                            edits: vec![PatchBlock {
                                search,
                                replace,
                                replace_all: false,
                            }],
                        })
                        .await?;
                    assert!(obs.ok);

                    Ok(CoderOutput {
                        summary: format!("Stress patch {idx} attempt {attempt_in_subtask} ")
                            .repeat(120),
                        modified_files: vec![target],
                        usage: TokenUsage {
                            prompt_tokens: 200,
                            completion_tokens: 80,
                        },
                        raw_transcript: Some(format!("{RAW_CODER_NOISE} ").repeat(512)),
                    })
                })
            }
        }

        struct StressReviewer {
            turns: AtomicUsize,
            max_summary_bytes: Mutex<usize>,
        }
        impl ReviewerModel for StressReviewer {
            fn review_subtask<'a>(
                &'a self,
                input: &'a ReviewerInput,
                _tools: &'a ScopedToolExecutor,
            ) -> BoxFuture<'a, Result<ReviewerOutput, AgentsError>> {
                Box::pin(async move {
                    let turn_num = self.turns.fetch_add(1, Ordering::SeqCst);
                    assert!(!input.coder_summary.summary.contains(RAW_CODER_NOISE));
                    assert!(!input.coder_summary.summary.contains(RAW_PLANNER_NOISE));
                    assert!(input.coder_summary.estimated_bytes() <= MAX_CODER_SUMMARY_BYTES);
                    {
                        let mut ms = self.max_summary_bytes.lock().expect("lock");
                        *ms = (*ms).max(input.coder_summary.estimated_bytes());
                    }

                    let attempt_in_subtask = turn_num % 3;
                    let usage = TokenUsage {
                        prompt_tokens: 150,
                        completion_tokens: 50,
                    };
                    if attempt_in_subtask < 2 {
                        Ok(ReviewerOutput {
                            verdict: ReviewerVerdict::ChangesRequested(ReviewFailureBrief {
                                attempt: u32::try_from(attempt_in_subtask + 1).unwrap_or(1),
                                summary: format!(
                                    "Attempt {} needs rev 3",
                                    attempt_in_subtask + 1
                                ),
                                diagnostics: Vec::new(),
                                test_output: Some(
                                    "VERBOSE_TEST_LOG_LINE_THAT_MUST_BE_COMPRESSED\n".repeat(400),
                                ),
                            }),
                            usage,
                            raw_transcript: Some(format!("{RAW_REVIEWER_NOISE} ").repeat(512)),
                        })
                    } else {
                        Ok(ReviewerOutput {
                            verdict: ReviewerVerdict::Approved {
                                notes: "rev 3 verified".to_owned(),
                            },
                            usage,
                            raw_transcript: Some(format!("{RAW_REVIEWER_NOISE} ").repeat(512)),
                        })
                    }
                })
            }
        }

        let stop = StopController::new();
        let (pipeline, _rx) = AiTeamPipeline::new(
            root.clone(),
            Arc::clone(&policy),
            Arc::clone(&registry),
            repo_map.clone(),
            stop,
        );

        let coder = StressCoder {
            turns: AtomicUsize::new(0),
            max_prior_bytes: Mutex::new(0),
            max_feedback_bytes: Mutex::new(0),
        };
        let reviewer = StressReviewer {
            turns: AtomicUsize::new(0),
            max_summary_bytes: Mutex::new(0),
        };

        let outcome = pipeline
            .run("12 subtasks x 3 attempts memory stress", &StressPlanner, &coder, &reviewer)
            .await
            .expect("36-turn stress pipeline");
        assert!(outcome.all_approved());
        assert_eq!(coder.turns.load(Ordering::SeqCst), 36);
        assert_eq!(reviewer.turns.load(Ordering::SeqCst), 36);

        // (a) RepoMap RAM strictly bounded & incremental (zero full re-parse of untouched files).
        let stats_after = repo_map.stats();
        assert_eq!(stats_after.tracked_files, 128);
        assert!(
            stats_after.estimated_bytes < 128 * 1024,
            "RepoMap RAM must stay < 128 KiB across 128 files, got {}",
            stats_after.estimated_bytes
        );
        assert!(
            stats_after.parse_count <= initial_stats.parse_count + 36,
            "Only patched files should re-parse across 36 turns: initial={}, after={}",
            initial_stats.parse_count,
            stats_after.parse_count
        );

        // (b) StagedDiffStore strictly bounded & disk 100% untouched.
        let (store_files, store_bytes) = {
            let s = staged.read().expect("staged read");
            (s.file_count(), s.total_bytes())
        };
        assert_eq!(store_files, 12);
        assert!(store_files <= MAX_STAGED_FILES);
        assert!(store_bytes <= MAX_STAGED_STORE_BYTES);
        assert!(
            fs::read_to_string(root.join("src/svc_000.rs"))
                .expect("read svc_000.rs")
                .contains("let mut acc = input;")
        );

        // (c) All compressed handoff contracts strictly bounded across all 36 turns.
        assert!(*coder.max_prior_bytes.lock().expect("lock") <= MAX_PRIOR_SUMMARIES_BYTES);
        assert!(*coder.max_feedback_bytes.lock().expect("lock") <= MAX_REVIEW_FAILURE_BRIEF_BYTES);
        assert!(*reviewer.max_summary_bytes.lock().expect("lock") <= MAX_CODER_SUMMARY_BYTES);

        // (d) Linux VmRSS before/after verification!
        #[cfg(target_os = "linux")]
        if let (Some(before), Some(after)) = (rss_before_kib, read_linux_vm_rss_kib()) {
            let delta_kib = after.saturating_sub(before);
            eprintln!(
                "[Phase4 RSS Stress 12x3=36 turns] VmRSS before={before} KiB, after={after} KiB, delta={delta_kib} KiB; RepoMap={} B, StagedDiffStore={} B ({store_files} files)",
                stats_after.estimated_bytes, store_bytes
            );
            assert!(
                delta_kib < 32 * 1024,
                "36-turn multi-step pipeline VmRSS delta must stay tightly bounded (< 32 MiB), got {delta_kib} KiB"
            );
        }
    }
}
