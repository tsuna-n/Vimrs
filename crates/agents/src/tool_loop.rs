//! Reliable Single-Agent Tool Loop with lean 5-tool registry, Auto-LSP/Tree-sitter diagnostic
//! feedback, staged in-memory diffs, instant cancellation, and live `watch` telemetry.
//!
//! # Guarantees
//! - Only 5 lean, tightly guarded tools: `read_file`, `list_directory`, `grep_search`,
//!   `patch_file`, and `run_command`.
//! - `patch_file` **never** writes directly to disk; all edits stage into [`StagedDiffStore`]
//!   and immediately trigger incremental in-memory syntax/LSP checks fed back into the agent's
//!   observation step for self-correction.
//! - Every tool output is capped at [`MAX_TOOL_OUTPUT_BYTES`] (8 KiB) and message history is
//!   strictly bounded so RAM remains flat.
//! - Instant cancellation (`Ctrl+C` / `Esc`) via [`StopController`] using `tokio::select!`.
//! - Zero `egui` deps, zero `unwrap`/`expect` in library code, 0% idle CPU.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use vimrs_config::{SecretRedactor, SecurityPolicy};
use vimrs_syntax::{
    check_path_syntax_diagnostics, SyntaxDiagnosticSeverity, DEFAULT_REPO_MAP_MAX_BYTES,
};

use crate::bounds::{truncate_with_head_tail_summary, MAX_TOOL_OUTPUT_BYTES};
use crate::error::AgentsError;
use crate::exec_gate::ShellExecutionGate;
use crate::file_tools::{
    resolve_workspace_path, safe_grep_search, safe_list_directory, safe_read_file_lines_with_staged,
};
use crate::pipeline::{WorkspaceRepoMap, DEFAULT_PLANNER_MAP_BYTES};
use crate::router::StopController;
use crate::staged_diff::{PatchBlock, StagedDiffStore};

/// Default maximum agent reasoning/tool iterations per task (`Step X/12`).
pub const DEFAULT_AGENT_LOOP_MAX_STEPS: u32 = 12;

/// Hard cap on messages retained in the single-agent conversation history.
pub const MAX_AGENT_LOOP_HISTORY_MESSAGES: usize = 64;

/// Hard cap on total UTF-8 bytes retained in the single-agent conversation history (`64 KiB`).
pub const MAX_AGENT_LOOP_HISTORY_BYTES: usize = 64 * 1024;

/// Maximum diagnostics summarized per observation turn.
pub const MAX_DIAGNOSTICS_IN_OBSERVATION: usize = 16;

/// Maximum distinct file entries cached inside [`CachedLspDiagnosticChecker`].
pub const MAX_CACHED_LSP_FILES: usize = 256;

/// Default timeout for a single LLM inference step inside [`SingleAgentToolLoop`].
pub const DEFAULT_MODEL_STEP_TIMEOUT: Duration = Duration::from_secs(90);

/// Severity level of an LSP diagnostic bridged into [`CachedLspDiagnosticChecker`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticSeverity {
    /// Blocking compiler / type / syntax error.
    #[default]
    Error,
    /// Non-blocking compiler or linter warning.
    Warning,
    /// Informational diagnostic.
    Information,
    /// Subtle editor hint.
    Hint,
}

/// Single diagnostic item received from a live LSP client (e.g. `rust-analyzer`, `tsserver`)
/// and stored in [`CachedLspDiagnosticChecker`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LspDiagnosticEntry {
    /// 1-based line number.
    pub line: usize,
    /// 1-based column number.
    pub col: usize,
    /// Diagnostic severity.
    pub severity: DiagnosticSeverity,
    /// Concise diagnostic message.
    pub message: String,
}

/// Thread-safe cache bridging live LSP diagnostics into the Auto-LSP [`DiagnosticChecker`]
/// feedback loop alongside [`TreeSitterDiagnosticChecker`].
#[derive(Clone, Debug, Default)]
pub struct CachedLspDiagnosticChecker {
    cache: Arc<RwLock<HashMap<PathBuf, Vec<LspDiagnosticEntry>>>>,
}

impl CachedLspDiagnosticChecker {
    /// Creates an empty [`CachedLspDiagnosticChecker`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Wraps an externally shared `Arc<RwLock<HashMap<PathBuf, Vec<LspDiagnosticEntry>>>>`
    /// updated by the editor's LSP client.
    #[must_use]
    pub const fn from_shared(
        cache: Arc<RwLock<HashMap<PathBuf, Vec<LspDiagnosticEntry>>>>,
    ) -> Self {
        Self { cache }
    }

    /// Returns a cloned handle to the underlying shared LSP diagnostic map.
    #[must_use]
    pub fn shared_cache(&self) -> Arc<RwLock<HashMap<PathBuf, Vec<LspDiagnosticEntry>>>> {
        Arc::clone(&self.cache)
    }

    /// Replaces cached LSP diagnostics for `path`, bounding per-file entries and total cached
    /// files so RAM stays strictly bounded over long sessions.
    pub fn set_diagnostics(&self, path: impl Into<PathBuf>, mut entries: Vec<LspDiagnosticEntry>) {
        let raw_path = path.into();
        let key = std::fs::canonicalize(&raw_path).unwrap_or(raw_path);
        entries.truncate(MAX_DIAGNOSTICS_IN_OBSERVATION);
        for item in &mut entries {
            item.message = truncate_with_head_tail_summary(&item.message, 256).into_owned();
        }

        let mut guard = self
            .cache
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if entries.is_empty() {
            guard.remove(&key);
            return;
        }
        if !guard.contains_key(&key) && guard.len() >= MAX_CACHED_LSP_FILES {
            if let Some(evict_key) = guard.keys().next().cloned() {
                guard.remove(&evict_key);
            }
        }
        guard.insert(key, entries);
    }

    /// Clears cached diagnostics for a single file path.
    pub fn clear_file(&self, path: &Path) {
        let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let mut guard = self
            .cache
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.remove(path);
        guard.remove(&canonical);
    }

    /// Clears all cached LSP diagnostics.
    pub fn clear_all(&self) {
        let mut guard = self
            .cache
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.clear();
    }
}

impl DiagnosticChecker for CachedLspDiagnosticChecker {
    fn check(&self, workspace_root: &Path, path: &Path, _content: &str) -> Vec<FileDiagnostic> {
        let rel_path = path.strip_prefix(workspace_root).unwrap_or(path);
        let rel = rel_path.to_string_lossy().replace('\\', "/");
        let joined = if path.is_absolute() {
            path.to_path_buf()
        } else {
            workspace_root.join(path)
        };
        let canonical = std::fs::canonicalize(&joined).unwrap_or_else(|_| joined.clone());

        let guard = self
            .cache
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entries = guard
            .get(&canonical)
            .or_else(|| guard.get(&joined))
            .or_else(|| guard.get(path))
            .or_else(|| guard.get(rel_path));

        let Some(entries) = entries else {
            return Vec::new();
        };

        entries
            .iter()
            .take(MAX_DIAGNOSTICS_IN_OBSERVATION)
            .map(|entry| FileDiagnostic {
                path: rel.clone(),
                line: entry.line.max(1),
                col: entry.col.max(1),
                is_error: matches!(entry.severity, DiagnosticSeverity::Error),
                message: truncate_with_head_tail_summary(&entry.message, 256).into_owned(),
            })
            .collect()
    }
}

/// Single diagnostic item produced by the Auto-LSP / Tree-sitter feedback loop.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileDiagnostic {
    /// Workspace-relative file path.
    pub path: String,
    /// 1-based line number.
    pub line: usize,
    /// 1-based column number.
    pub col: usize,
    /// `true` for errors that require self-correction, `false` for warnings.
    pub is_error: bool,
    /// Concise diagnostic message.
    pub message: String,
}

/// Pluggable syntax / LSP diagnostic provider executed automatically after every `patch_file`.
pub trait DiagnosticChecker: Send + Sync {
    /// Runs incremental syntax and/or cached LSP checks against `content` staged for `path`.
    fn check(&self, workspace_root: &Path, path: &Path, content: &str) -> Vec<FileDiagnostic>;
}

/// Built-in zero-disk-write Tree-sitter syntax checker backed by `vimrs-syntax`.
#[derive(Clone, Copy, Debug, Default)]
pub struct TreeSitterDiagnosticChecker;

impl DiagnosticChecker for TreeSitterDiagnosticChecker {
    fn check(&self, workspace_root: &Path, path: &Path, content: &str) -> Vec<FileDiagnostic> {
        let rel = path
            .strip_prefix(workspace_root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        check_path_syntax_diagnostics(path, content)
            .into_iter()
            .map(|d| FileDiagnostic {
                path: rel.clone(),
                line: d.line,
                col: d.col,
                is_error: matches!(d.severity, SyntaxDiagnosticSeverity::Error),
                message: d.message,
            })
            .collect()
    }
}

/// Combines multiple [`DiagnosticChecker`] implementations (e.g., Tree-sitter + live LSP cache).
#[derive(Default)]
pub struct CompositeDiagnosticChecker {
    checkers: Vec<Arc<dyn DiagnosticChecker>>,
}

impl std::fmt::Debug for CompositeDiagnosticChecker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompositeDiagnosticChecker")
            .field("count", &self.checkers.len())
            .finish()
    }
}

impl CompositeDiagnosticChecker {
    /// Creates a composite checker seeded with [`TreeSitterDiagnosticChecker`].
    #[must_use]
    pub fn with_treesitter() -> Self {
        Self {
            checkers: vec![Arc::new(TreeSitterDiagnosticChecker)],
        }
    }

    /// Creates a composite checker combining [`TreeSitterDiagnosticChecker`] and a live
    /// [`CachedLspDiagnosticChecker`].
    #[must_use]
    pub fn with_treesitter_and_lsp(lsp: Arc<CachedLspDiagnosticChecker>) -> Self {
        Self {
            checkers: vec![Arc::new(TreeSitterDiagnosticChecker), lsp],
        }
    }

    /// Appends an additional diagnostic checker (e.g. live LSP diagnostic cache bridge).
    pub fn push(&mut self, checker: Arc<dyn DiagnosticChecker>) {
        self.checkers.push(checker);
    }
}

impl DiagnosticChecker for CompositeDiagnosticChecker {
    fn check(&self, workspace_root: &Path, path: &Path, content: &str) -> Vec<FileDiagnostic> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for checker in &self.checkers {
            for diag in checker.check(workspace_root, path, content) {
                let key = (
                    diag.path.clone(),
                    diag.line,
                    diag.col,
                    diag.is_error,
                    diag.message.clone(),
                );
                if seen.insert(key) {
                    out.push(diag);
                    if out.len() >= MAX_DIAGNOSTICS_IN_OBSERVATION {
                        return out;
                    }
                }
            }
        }
        out
    }
}

/// Lean schema descriptor advertised to an LLM for each of the 5 built-in tools.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolDefinition {
    /// Canonical tool identifier (`read_file`, `list_directory`, `grep_search`, `patch_file`, `run_command`).
    pub name: &'static str,
    /// Short one-line tool purpose description.
    pub description: &'static str,
}

/// Structured invocation targeting one of the 5 lean tools in [`ToolRegistry`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "tool", rename_all = "snake_case")]
pub enum ToolCall {
    /// Line-ranged streaming file read (reads staged overlay if modified).
    ReadFile {
        /// Workspace-relative file path.
        path: String,
        /// Optional 1-based inclusive start line.
        #[serde(default)]
        start_line: Option<usize>,
        /// Optional 1-based inclusive end line.
        #[serde(default)]
        end_line: Option<usize>,
    },
    /// `.gitignore`-respecting directory listing via `ignore`.
    ListDirectory {
        /// Optional workspace-relative subdirectory (default: workspace root).
        #[serde(default)]
        subpath: Option<String>,
        /// Optional maximum depth (default 3, max 8).
        #[serde(default)]
        max_depth: Option<usize>,
        /// Optional maximum entry cap (default 200, max 500).
        #[serde(default)]
        max_entries: Option<usize>,
    },
    /// Ripgrep-backed (`.gitignore`-aware) regex search with result limits.
    GrepSearch {
        /// Regex pattern.
        pattern: String,
        /// Optional workspace-relative subdirectory or file.
        #[serde(default)]
        subpath: Option<String>,
        /// Optional maximum match count (default 50, max 200).
        #[serde(default)]
        max_matches: Option<usize>,
    },
    /// Exact Search & Replace patch staged strictly in memory (triggers Auto-LSP check).
    PatchFile {
        /// Workspace-relative file path.
        path: String,
        /// Ordered exact Search & Replace blocks.
        edits: Vec<PatchBlock>,
    },
    /// Shell command gated behind human-in-the-loop UI confirmation.
    RunCommand {
        /// Command string or executable.
        command: String,
        /// Optional explicit arguments.
        #[serde(default)]
        args: Vec<String>,
        /// Optional workspace-relative working directory.
        #[serde(default)]
        working_dir: Option<String>,
        /// Optional rationale displayed in the confirmation prompt.
        #[serde(default)]
        reason: Option<String>,
    },
    /// On-demand compact Tree-sitter Repo Map query (full workspace or targeted files).
    RepoMap {
        /// Optional list of workspace-relative file paths to render signatures for.
        #[serde(default)]
        files: Option<Vec<String>>,
        /// Optional UTF-8 byte budget (clamped to `256..=16384`).
        #[serde(default)]
        max_bytes: Option<usize>,
    },
}

impl ToolCall {
    /// Canonical tool name in the guarded tool registry.
    #[must_use]
    pub const fn tool_name(&self) -> &'static str {
        match self {
            Self::ReadFile { .. } => "read_file",
            Self::ListDirectory { .. } => "list_directory",
            Self::GrepSearch { .. } => "grep_search",
            Self::PatchFile { .. } => "patch_file",
            Self::RunCommand { .. } => "run_command",
            Self::RepoMap { .. } => "repo_map",
        }
    }

    /// Concise live telemetry description (e.g. `"Patching src/main.rs"`).
    #[must_use]
    pub fn telemetry_label(&self) -> String {
        match self {
            Self::ReadFile { path, .. } => format!("Reading {path}"),
            Self::ListDirectory { subpath, .. } => {
                let target = subpath.as_deref().filter(|s| !s.is_empty()).unwrap_or(".");
                format!("Listing {target}")
            }
            Self::GrepSearch { pattern, .. } => {
                let clipped: String = pattern.chars().take(28).collect();
                format!("Searching '{clipped}'")
            }
            Self::PatchFile { path, .. } => format!("Patching {path}"),
            Self::RunCommand { command, .. } => {
                let clipped: String = command.chars().take(32).collect();
                format!("Running {clipped}")
            }
            Self::RepoMap { files, .. } => match files.as_deref() {
                Some(list) if !list.is_empty() => format!("Mapping {} file(s)", list.len()),
                _ => "Mapping repository".to_owned(),
            },
        }
    }
}

/// Bounded result returned by [`ToolRegistry::execute`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolObservation {
    /// Executed tool name.
    pub tool_name: &'static str,
    /// `true` when the tool succeeded, `false` when blocked or errored.
    pub ok: bool,
    /// Bounded, secret-redacted text observation fed back to the LLM (<= 8 KiB).
    pub output: String,
    /// Incremental syntax / LSP diagnostics produced when `patch_file` staged edits.
    pub diagnostics: Vec<FileDiagnostic>,
}

/// Lean 5-tool registry backed by [`SecurityPolicy`], [`StagedDiffStore`], [`ShellExecutionGate`],
/// and [`DiagnosticChecker`].
pub struct ToolRegistry {
    workspace_root: PathBuf,
    security_policy: Arc<RwLock<SecurityPolicy>>,
    staged_diffs: Arc<RwLock<StagedDiffStore>>,
    shell_gate: Option<ShellExecutionGate>,
    diagnostics: Arc<dyn DiagnosticChecker>,
    repo_map: Option<WorkspaceRepoMap>,
}

impl std::fmt::Debug for ToolRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolRegistry")
            .field("workspace_root", &self.workspace_root)
            .field("has_shell_gate", &self.shell_gate.is_some())
            .field("has_repo_map", &self.repo_map.is_some())
            .finish_non_exhaustive()
    }
}

impl ToolRegistry {
    /// Creates a [`ToolRegistry`] rooted at `workspace_root` using [`TreeSitterDiagnosticChecker`].
    #[must_use]
    pub fn new(
        workspace_root: PathBuf,
        security_policy: Arc<RwLock<SecurityPolicy>>,
        staged_diffs: Arc<RwLock<StagedDiffStore>>,
        shell_gate: Option<ShellExecutionGate>,
    ) -> Self {
        Self {
            workspace_root,
            security_policy,
            staged_diffs,
            shell_gate,
            diagnostics: Arc::new(CompositeDiagnosticChecker::with_treesitter()),
            repo_map: None,
        }
    }

    /// Replaces the [`DiagnosticChecker`] used in the Auto-LSP feedback loop after `patch_file`.
    #[must_use]
    pub fn with_diagnostic_checker(mut self, checker: Arc<dyn DiagnosticChecker>) -> Self {
        self.diagnostics = checker;
        self
    }

    /// Attaches a shared incremental [`WorkspaceRepoMap`] used by [`ToolCall::RepoMap`].
    #[must_use]
    pub fn with_repo_map(mut self, repo_map: WorkspaceRepoMap) -> Self {
        self.repo_map = Some(repo_map);
        self
    }

    /// Returns a reference to the configured workspace root.
    #[must_use]
    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    /// Returns a reference to the optional human-in-the-loop [`ShellExecutionGate`].
    #[must_use]
    pub const fn shell_gate(&self) -> Option<&ShellExecutionGate> {
        self.shell_gate.as_ref()
    }

    /// Returns a reference to the shared [`StagedDiffStore`].
    #[must_use]
    pub const fn staged_diffs(&self) -> &Arc<RwLock<StagedDiffStore>> {
        &self.staged_diffs
    }

    /// Returns the guarded tool schema definitions (`read_file`, `list_directory`, `grep_search`,
    /// `patch_file`, `run_command`, `repo_map`).
    #[must_use]
    pub fn tool_definitions() -> Vec<ToolDefinition> {
        vec![
            ToolDefinition {
                name: "read_file",
                description: "Read a 1-based line range from a workspace file (sees staged edits; blocks sensitive files).",
            },
            ToolDefinition {
                name: "list_directory",
                description: "List workspace files and subdirectories respecting .gitignore and SecurityPolicy.",
            },
            ToolDefinition {
                name: "grep_search",
                description: "Search workspace files with a regex respecting .gitignore with bounded match limits.",
            },
            ToolDefinition {
                name: "patch_file",
                description: "Stage exact Search & Replace blocks in memory (never writes disk directly) and return syntax/LSP diagnostics.",
            },
            ToolDefinition {
                name: "run_command",
                description: "Execute a shell command in the workspace only after explicit human-in-the-loop confirmation.",
            },
            ToolDefinition {
                name: "repo_map",
                description: "Query a compact incremental Tree-sitter Repo Map of public symbol signatures (full workspace or targeted files).",
            },
        ]
    }

    /// Runs `self.diagnostics` across every file currently staged in [`StagedDiffStore`].
    #[must_use]
    pub fn check_all_staged_diagnostics(&self) -> Vec<FileDiagnostic> {
        let staged_snapshots: Vec<(PathBuf, String)> = {
            let store = self
                .staged_diffs
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            store
                .files()
                .map(|f| (f.path.clone(), f.staged_text.clone()))
                .collect()
        };
        let mut all = Vec::new();
        for (path, content) in staged_snapshots {
            all.extend(self.diagnostics.check(&self.workspace_root, &path, &content));
            if all.len() >= MAX_DIAGNOSTICS_IN_OBSERVATION {
                all.truncate(MAX_DIAGNOSTICS_IN_OBSERVATION);
                break;
            }
        }
        all
    }

    /// Executes a single [`ToolCall`] off the async reactor, enforcing [`SecurityPolicy`],
    /// staging diffs strictly in memory, and feeding Auto-LSP diagnostics back into the result.
    pub async fn execute(&self, agent_name: &str, call: ToolCall) -> ToolObservation {
        let tool_name = call.tool_name();
        let policy = self
            .security_policy
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let root = self.workspace_root.clone();

        match call {
            ToolCall::ReadFile {
                path,
                start_line,
                end_line,
            } => {
                let staged_arc = Arc::clone(&self.staged_diffs);
                let res = tokio::task::spawn_blocking(move || {
                    let store = staged_arc
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    safe_read_file_lines_with_staged(
                        &root,
                        &path,
                        start_line,
                        end_line,
                        &policy,
                        Some(&store),
                    )
                })
                .await;
                match res {
                    Ok(Ok(read)) => ToolObservation {
                        tool_name,
                        ok: true,
                        output: format_json_bounded(&read),
                        diagnostics: Vec::new(),
                    },
                    Ok(Err(err)) => error_observation(tool_name, err.to_string()),
                    Err(err) => error_observation(tool_name, format!("worker error: {err}")),
                }
            }
            ToolCall::ListDirectory {
                subpath,
                max_depth,
                max_entries,
            } => {
                let res = tokio::task::spawn_blocking(move || {
                    safe_list_directory(&root, subpath.as_deref(), max_depth, max_entries, &policy)
                })
                .await;
                match res {
                    Ok(Ok(listed)) => ToolObservation {
                        tool_name,
                        ok: true,
                        output: format_json_bounded(&listed),
                        diagnostics: Vec::new(),
                    },
                    Ok(Err(err)) => error_observation(tool_name, err.to_string()),
                    Err(err) => error_observation(tool_name, format!("worker error: {err}")),
                }
            }
            ToolCall::GrepSearch {
                pattern,
                subpath,
                max_matches,
            } => {
                let res = tokio::task::spawn_blocking(move || {
                    safe_grep_search(&root, &pattern, subpath.as_deref(), max_matches, &policy)
                })
                .await;
                match res {
                    Ok(Ok(grep)) => ToolObservation {
                        tool_name,
                        ok: true,
                        output: format_json_bounded(&grep),
                        diagnostics: Vec::new(),
                    },
                    Ok(Err(err)) => error_observation(tool_name, err.to_string()),
                    Err(err) => error_observation(tool_name, format!("worker error: {err}")),
                }
            }
            ToolCall::PatchFile { path, edits } => {
                let staged_arc = Arc::clone(&self.staged_diffs);
                let diag_checker = Arc::clone(&self.diagnostics);
                let res = tokio::task::spawn_blocking(move || {
                    let resolved = resolve_workspace_path(&root, &path)?;
                    let (stage_res, staged_text_opt) = {
                        let mut store = staged_arc
                            .write()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let stage_res = store.stage_patch(&root, &path, &edits, None, &policy)?;
                        let staged_text = store.staged_text_for(&resolved).map(str::to_owned);
                        (stage_res, staged_text)
                    };
                    let diagnostics = match staged_text_opt {
                        Some(text) => diag_checker.check(&root, &resolved, &text),
                        None => Vec::new(),
                    };
                    Ok::<_, AgentsError>((stage_res, diagnostics))
                })
                .await;

                match res {
                    Ok(Ok((stage_res, diagnostics))) => {
                        let mut body = format!(
                            "Staged {} patch block(s) ({} replacement(s), {} pending hunk(s)) on '{}' (disk untouched until user approves).\n{}",
                            stage_res.blocks_applied,
                            stage_res.replacements,
                            stage_res.pending_hunks,
                            stage_res.path,
                            stage_res.diff_preview
                        );
                        if !diagnostics.is_empty() {
                            body.push_str("\n\n");
                            body.push_str(&format_diagnostics_feedback(&diagnostics));
                        }
                        ToolObservation {
                            tool_name,
                            ok: true,
                            output: truncate_with_head_tail_summary(&body, MAX_TOOL_OUTPUT_BYTES)
                                .into_owned(),
                            diagnostics,
                        }
                    }
                    Ok(Err(err)) => error_observation(tool_name, err.to_string()),
                    Err(err) => error_observation(tool_name, format!("worker error: {err}")),
                }
            }
            ToolCall::RunCommand {
                command,
                args,
                working_dir,
                reason,
            } => {
                let Some(gate) = self.shell_gate.clone() else {
                    return error_observation(
                        tool_name,
                        "run_command denied: human-in-the-loop ShellExecutionGate is not attached"
                            .to_owned(),
                    );
                };
                let effective_cwd = match working_dir
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(sub) => match resolve_workspace_path(&root, sub) {
                        Ok(p) => p,
                        Err(err) => return error_observation(tool_name, err.to_string()),
                    },
                    None => root,
                };
                match gate
                    .request_and_execute(agent_name, effective_cwd, command, args, reason, None)
                    .await
                {
                    Ok(out) => ToolObservation {
                        tool_name,
                        ok: out.exit_code == Some(0) && !out.timed_out,
                        output: format_json_bounded(&out),
                        diagnostics: Vec::new(),
                    },
                    Err(err) => error_observation(tool_name, err.to_string()),
                }
            }
            ToolCall::RepoMap { files, max_bytes } => {
                let repo_map = self.repo_map.clone().unwrap_or_default();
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
                match res {
                    Ok(rendered) => ToolObservation {
                        tool_name,
                        ok: true,
                        output: rendered,
                        diagnostics: Vec::new(),
                    },
                    Err(err) => error_observation(tool_name, format!("worker error: {err}")),
                }
            }
        }
    }
}

/// Real-time telemetry snapshot streamed from [`SingleAgentToolLoop`] to the UI via
/// `tokio::sync::watch` (0% idle CPU, lock-free borrow per frame).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentTelemetrySnapshot {
    /// `true` while a single-agent tool loop is actively executing.
    pub active: bool,
    /// Current 1-based step index (`1..=max_steps`).
    pub step: u32,
    /// Configured maximum step budget (e.g. `12`).
    pub max_steps: u32,
    /// Human-readable active tool or phase label (e.g. `"Patching src/main.rs"`).
    pub active_tool: Option<String>,
    /// Cumulative prompt tokens reported across steps in this task.
    pub prompt_tokens: u64,
    /// Cumulative completion tokens reported across steps in this task.
    pub completion_tokens: u64,
    /// Current number of files holding staged in-memory diffs.
    pub staged_files: usize,
    /// Current number of pending inline diff hunks awaiting user review.
    pub staged_hunks: usize,
    /// Current error count reported by Auto-LSP / Tree-sitter checks on staged files.
    pub diagnostics_count: usize,
    /// `true` if the most recent task was cancelled by `Ctrl+C` / `Esc`.
    pub cancelled: bool,
}

impl AgentTelemetrySnapshot {
    /// Total tokens consumed across prompt + completion steps.
    #[must_use]
    pub const fn total_tokens(&self) -> u64 {
        self.prompt_tokens.saturating_add(self.completion_tokens)
    }

    /// Formats a crisp single-line telemetry bar label like:
    /// `Step 3/12 • Patching src/main.rs • 1.4k tok`.
    #[must_use]
    pub fn format_bar_label(&self) -> String {
        if self.active {
            let max = self.max_steps.max(1);
            let step = self.step.max(1).min(max);
            let tool = self.active_tool.as_deref().unwrap_or("Thinking");
            let mut label = format!("Step {step}/{max} • {tool}");
            let toks = self.total_tokens();
            if toks > 0 {
                label.push_str(&format!(" • {}", format_compact_tokens(toks)));
            }
            if self.diagnostics_count > 0 {
                label.push_str(&format!(" • {} err", self.diagnostics_count));
            }
            label
        } else if self.staged_hunks > 0 {
            format!(
                "{} staged hunk{} in {} file{}",
                self.staged_hunks,
                if self.staged_hunks == 1 { "" } else { "s" },
                self.staged_files,
                if self.staged_files == 1 { "" } else { "s" }
            )
        } else if self.cancelled {
            "Agent task aborted".to_owned()
        } else {
            String::new()
        }
    }
}

/// Role of a single bounded history entry in [`SingleAgentToolLoop`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoopMessageRole {
    /// System prompt & instructions.
    System,
    /// User task prompt.
    User,
    /// Assistant reasoning / tool-call record.
    Assistant,
    /// Tool execution output + Auto-LSP diagnostic feedback.
    ToolObservation,
}

/// Single conversation message passed to [`SingleAgentModel::next_step`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoopMessage {
    /// Message role.
    pub role: LoopMessageRole,
    /// Redacted, bounded message body.
    pub content: String,
}

/// Token consumption reported by one model turn.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TokenUsage {
    /// Input / prompt tokens.
    pub prompt_tokens: u64,
    /// Output / completion tokens.
    pub completion_tokens: u64,
}

/// Output produced by [`SingleAgentModel::next_step`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModelStepOutput {
    /// Model requested one or more tool calls from the lean 5-tool registry.
    ToolCalls {
        /// Ordered tool invocations to run.
        calls: Vec<ToolCall>,
        /// Optional brief assistant thought/summary.
        thought: Option<String>,
        /// Token usage for this turn.
        usage: TokenUsage,
    },
    /// Model completed the task with a final response.
    FinalAnswer {
        /// Final human-readable answer.
        text: String,
        /// Token usage for this turn.
        usage: TokenUsage,
    },
}

/// Async model adapter driving [`SingleAgentToolLoop`] (mockable for tests or backed by
/// enterprise HTTP / ACP providers).
pub trait SingleAgentModel: Send + Sync {
    /// Produces the next tool-call batch or final answer from the bounded message transcript.
    fn next_step<'a>(
        &'a self,
        messages: &'a [LoopMessage],
        tools: &'a [ToolDefinition],
    ) -> BoxFuture<'a, Result<ModelStepOutput, AgentsError>>;
}

/// Terminal outcome of [`SingleAgentToolLoop::run`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentLoopOutcome {
    /// Agent finished cleanly (with zero remaining staged syntax errors).
    Completed {
        /// Final answer text.
        answer: String,
        /// Number of reasoning steps used.
        steps_used: u32,
        /// Total tokens consumed.
        total_tokens: u64,
        /// Pending staged files awaiting inline diff review.
        staged_files: usize,
        /// Pending staged diff hunks awaiting inline diff review.
        staged_hunks: usize,
    },
    /// Cancelled immediately via [`StopController`] (`Ctrl+C` / `Esc`).
    Cancelled {
        /// Step index at the moment of cancellation.
        steps_used: u32,
    },
    /// Reached `max_steps` without finishing cleanly.
    MaxStepsReached {
        /// Maximum step cap hit.
        max_steps: u32,
        /// Remaining syntax/LSP error count on staged files.
        remaining_diagnostics: usize,
    },
}

/// Reliable bounded single-agent tool loop with Auto-LSP self-correction, live `watch`
/// telemetry, and instant [`StopController`] cancellation.
pub struct SingleAgentToolLoop {
    agent_name: String,
    registry: Arc<ToolRegistry>,
    stop: StopController,
    max_steps: u32,
    step_timeout: Duration,
    telemetry_tx: watch::Sender<AgentTelemetrySnapshot>,
}

impl std::fmt::Debug for SingleAgentToolLoop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SingleAgentToolLoop")
            .field("agent_name", &self.agent_name)
            .field("max_steps", &self.max_steps)
            .finish_non_exhaustive()
    }
}

impl SingleAgentToolLoop {
    /// Constructs a new [`SingleAgentToolLoop`] alongside its lock-free live telemetry receiver.
    #[must_use]
    pub fn new(
        agent_name: impl Into<String>,
        registry: Arc<ToolRegistry>,
        stop: StopController,
    ) -> (Self, watch::Receiver<AgentTelemetrySnapshot>) {
        let initial = AgentTelemetrySnapshot {
            max_steps: DEFAULT_AGENT_LOOP_MAX_STEPS,
            ..AgentTelemetrySnapshot::default()
        };
        let (telemetry_tx, telemetry_rx) = watch::channel(initial);
        (
            Self {
                agent_name: agent_name.into(),
                registry,
                stop,
                max_steps: DEFAULT_AGENT_LOOP_MAX_STEPS,
                step_timeout: DEFAULT_MODEL_STEP_TIMEOUT,
                telemetry_tx,
            },
            telemetry_rx,
        )
    }

    /// Overrides the maximum step budget (clamped to `1..=32`).
    #[must_use]
    pub fn with_max_steps(mut self, max_steps: u32) -> Self {
        self.max_steps = max_steps.clamp(1, 32);
        self
    }

    /// Overrides the per-step LLM inference timeout.
    #[must_use]
    pub const fn with_step_timeout(mut self, timeout: Duration) -> Self {
        self.step_timeout = timeout;
        self
    }

    /// Subscribes an additional lock-free telemetry observer.
    #[must_use]
    pub fn subscribe_telemetry(&self) -> watch::Receiver<AgentTelemetrySnapshot> {
        self.telemetry_tx.subscribe()
    }

    /// Executes `user_task` using `model` and the lean 5-tool registry until completion,
    /// cancellation (`StopController`), or `max_steps`.
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError`] if the model fails or times out.
    pub async fn run(
        &self,
        system_prompt: &str,
        user_task: &str,
        model: &dyn SingleAgentModel,
    ) -> Result<AgentLoopOutcome, AgentsError> {
        self.stop.reset();
        let tools = ToolRegistry::tool_definitions();
        let redact = self
            .registry
            .security_policy
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .redact_outgoing_secrets();

        let pinned_cap = MAX_AGENT_LOOP_HISTORY_BYTES / 4;
        let sys_msg = LoopMessage {
            role: LoopMessageRole::System,
            content: truncate_with_head_tail_summary(
                &maybe_redact(system_prompt, redact),
                pinned_cap,
            )
            .into_owned(),
        };
        let user_msg = LoopMessage {
            role: LoopMessageRole::User,
            content: truncate_with_head_tail_summary(&maybe_redact(user_task, redact), pinned_cap)
                .into_owned(),
        };
        let ring_byte_budget = MAX_AGENT_LOOP_HISTORY_BYTES
            .saturating_sub(sys_msg.content.len().saturating_add(user_msg.content.len()));
        let mut ring: VecDeque<LoopMessage> = VecDeque::with_capacity(16);
        let mut ring_bytes = 0usize;

        let mut prompt_tokens = 0u64;
        let mut completion_tokens = 0u64;
        let mut stop_sig = self.stop.signal();

        for step in 1..=self.max_steps {
            if self.stop.is_stopped() {
                self.publish_telemetry(false, step, None, prompt_tokens, completion_tokens, 0, true);
                return Ok(AgentLoopOutcome::Cancelled {
                    steps_used: step.saturating_sub(1),
                });
            }

            self.publish_telemetry(
                true,
                step,
                Some("Planning".to_owned()),
                prompt_tokens,
                completion_tokens,
                0,
                false,
            );

            let mut transcript = Vec::with_capacity(2 + ring.len());
            transcript.push(sys_msg.clone());
            transcript.push(user_msg.clone());
            transcript.extend(ring.iter().cloned());

            let step_res = tokio::select! {
                biased;
                () = stop_sig.cancelled() => {
                    self.publish_telemetry(false, step, None, prompt_tokens, completion_tokens, 0, true);
                    return Ok(AgentLoopOutcome::Cancelled { steps_used: step.saturating_sub(1) });
                }
                res = tokio::time::timeout(self.step_timeout, model.next_step(&transcript, &tools)) => res,
            };

            let model_out = match step_res {
                Ok(Ok(out)) => out,
                Ok(Err(err)) => {
                    self.publish_telemetry(false, step, None, prompt_tokens, completion_tokens, 0, false);
                    return Err(err);
                }
                Err(_) => {
                    self.publish_telemetry(false, step, None, prompt_tokens, completion_tokens, 0, false);
                    return Err(AgentsError::Timeout(self.step_timeout));
                }
            };

            match model_out {
                ModelStepOutput::FinalAnswer { text, usage } => {
                    prompt_tokens = prompt_tokens.saturating_add(usage.prompt_tokens);
                    completion_tokens = completion_tokens.saturating_add(usage.completion_tokens);

                    // Auto-LSP completion gate: if staged files still contain syntax/LSP errors
                    // and step budget remains, feed diagnostics back so the agent self-corrects!
                    let remaining_diags: Vec<FileDiagnostic> = self
                        .registry
                        .check_all_staged_diagnostics()
                        .into_iter()
                        .filter(|d| d.is_error)
                        .collect();
                    if !remaining_diags.is_empty() && step < self.max_steps {
                        let diag_count = remaining_diags.len();
                        self.publish_telemetry(
                            true,
                            step,
                            Some("Checking diagnostics".to_owned()),
                            prompt_tokens,
                            completion_tokens,
                            diag_count,
                            false,
                        );
                        push_bounded(
                            &mut ring,
                            &mut ring_bytes,
                            ring_byte_budget,
                            LoopMessage {
                                role: LoopMessageRole::Assistant,
                                content: maybe_redact(&text, redact),
                            },
                        );
                        push_bounded(
                            &mut ring,
                            &mut ring_bytes,
                            ring_byte_budget,
                            LoopMessage {
                                role: LoopMessageRole::ToolObservation,
                                content: format!(
                                    "Cannot finish yet: staged edits still have {diag_count} error(s).\n{}",
                                    format_diagnostics_feedback(&remaining_diags)
                                ),
                            },
                        );
                        continue;
                    }

                    let (staged_files, staged_hunks) = self.staged_counts();
                    self.publish_telemetry(
                        false,
                        step,
                        None,
                        prompt_tokens,
                        completion_tokens,
                        remaining_diags.len(),
                        false,
                    );
                    return Ok(AgentLoopOutcome::Completed {
                        answer: text,
                        steps_used: step,
                        total_tokens: prompt_tokens.saturating_add(completion_tokens),
                        staged_files,
                        staged_hunks,
                    });
                }
                ModelStepOutput::ToolCalls {
                    calls,
                    thought,
                    usage,
                } => {
                    prompt_tokens = prompt_tokens.saturating_add(usage.prompt_tokens);
                    completion_tokens = completion_tokens.saturating_add(usage.completion_tokens);

                    if let Some(note) = thought.filter(|s| !s.trim().is_empty()) {
                        push_bounded(
                            &mut ring,
                            &mut ring_bytes,
                            ring_byte_budget,
                            LoopMessage {
                                role: LoopMessageRole::Assistant,
                                content: maybe_redact(&note, redact),
                            },
                        );
                    }

                    for call in calls {
                        if self.stop.is_stopped() {
                            self.publish_telemetry(
                                false,
                                step,
                                None,
                                prompt_tokens,
                                completion_tokens,
                                0,
                                true,
                            );
                            return Ok(AgentLoopOutcome::Cancelled { steps_used: step });
                        }

                        let label = call.telemetry_label();
                        self.publish_telemetry(
                            true,
                            step,
                            Some(label),
                            prompt_tokens,
                            completion_tokens,
                            0,
                            false,
                        );

                        let obs = tokio::select! {
                            biased;
                            () = stop_sig.cancelled() => {
                                self.publish_telemetry(
                                    false,
                                    step,
                                    None,
                                    prompt_tokens,
                                    completion_tokens,
                                    0,
                                    true,
                                );
                                return Ok(AgentLoopOutcome::Cancelled { steps_used: step });
                            }
                            obs = self.registry.execute(&self.agent_name, call) => obs,
                        };

                        let err_count = obs.diagnostics.iter().filter(|d| d.is_error).count();
                        if err_count > 0 {
                            self.publish_telemetry(
                                true,
                                step,
                                Some(format!("Fixing {err_count} diagnostic(s)")),
                                prompt_tokens,
                                completion_tokens,
                                err_count,
                                false,
                            );
                        }

                        let formatted_obs = format!(
                            "[tool:{} ok={}]\n{}",
                            obs.tool_name, obs.ok, obs.output
                        );
                        push_bounded(
                            &mut ring,
                            &mut ring_bytes,
                            ring_byte_budget,
                            LoopMessage {
                                role: LoopMessageRole::ToolObservation,
                                content: maybe_redact(&formatted_obs, redact),
                            },
                        );
                    }
                }
            }
        }

        let remaining_diags = self
            .registry
            .check_all_staged_diagnostics()
            .into_iter()
            .filter(|d| d.is_error)
            .count();
        self.publish_telemetry(
            false,
            self.max_steps,
            None,
            prompt_tokens,
            completion_tokens,
            remaining_diags,
            false,
        );
        Ok(AgentLoopOutcome::MaxStepsReached {
            max_steps: self.max_steps,
            remaining_diagnostics: remaining_diags,
        })
    }

    fn staged_counts(&self) -> (usize, usize) {
        let store = self
            .registry
            .staged_diffs
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (store.staged_file_count(), store.total_pending_hunks())
    }

    #[allow(clippy::too_many_arguments)]
    fn publish_telemetry(
        &self,
        active: bool,
        step: u32,
        active_tool: Option<String>,
        prompt_tokens: u64,
        completion_tokens: u64,
        diagnostics_count: usize,
        cancelled: bool,
    ) {
        let (staged_files, staged_hunks) = self.staged_counts();
        let _ = self.telemetry_tx.send(AgentTelemetrySnapshot {
            active,
            step,
            max_steps: self.max_steps,
            active_tool,
            prompt_tokens,
            completion_tokens,
            staged_files,
            staged_hunks,
            diagnostics_count,
            cancelled,
        });
    }
}

fn push_bounded(
    ring: &mut VecDeque<LoopMessage>,
    ring_bytes: &mut usize,
    max_ring_bytes: usize,
    mut msg: LoopMessage,
) {
    if max_ring_bytes == 0 {
        ring.clear();
        *ring_bytes = 0;
        return;
    }
    if msg.content.len() > max_ring_bytes {
        msg.content = truncate_with_head_tail_summary(&msg.content, max_ring_bytes).into_owned();
    }
    while ring.len() >= MAX_AGENT_LOOP_HISTORY_MESSAGES
        || ring_bytes.saturating_add(msg.content.len()) > max_ring_bytes
    {
        if let Some(evicted) = ring.pop_front() {
            *ring_bytes = ring_bytes.saturating_sub(evicted.content.len());
        } else {
            break;
        }
    }
    *ring_bytes = ring_bytes.saturating_add(msg.content.len());
    ring.push_back(msg);
}

fn maybe_redact(text: &str, redact: bool) -> String {
    if redact {
        SecretRedactor::redact(text)
    } else {
        text.to_owned()
    }
}

fn error_observation(tool_name: &'static str, error: String) -> ToolObservation {
    ToolObservation {
        tool_name,
        ok: false,
        output: truncate_with_head_tail_summary(&format!("Error: {error}"), MAX_TOOL_OUTPUT_BYTES)
            .into_owned(),
        diagnostics: Vec::new(),
    }
}

fn format_json_bounded(value: &impl Serialize) -> String {
    let raw = serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".to_owned());
    truncate_with_head_tail_summary(&raw, MAX_TOOL_OUTPUT_BYTES).into_owned()
}

fn format_diagnostics_feedback(diags: &[FileDiagnostic]) -> String {
    let mut out = format!(
        "Auto-LSP / Syntax diagnostics ({} issue(s) — fix with patch_file before finishing):",
        diags.len()
    );
    for d in diags.iter().take(MAX_DIAGNOSTICS_IN_OBSERVATION) {
        let sev = if d.is_error { "error" } else { "warning" };
        out.push_str(&format!(
            "\n- {}:{}:{} [{}]: {}",
            d.path, d.line, d.col, sev, d.message
        ));
    }
    out
}

fn format_compact_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}M tok", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{:.1}k tok", tokens as f64 / 1_000.0)
    } else {
        format!("{tokens} tok")
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::file_tools::atomic_write_text_file;

    struct SelfCorrectingMockModel {
        step_counter: AtomicUsize,
    }

    impl SingleAgentModel for SelfCorrectingMockModel {
        fn next_step<'a>(
            &'a self,
            messages: &'a [LoopMessage],
            _tools: &'a [ToolDefinition],
        ) -> BoxFuture<'a, Result<ModelStepOutput, AgentsError>> {
            let turn = self.step_counter.fetch_add(1, Ordering::SeqCst);
            let saw_diag = messages
                .iter()
                .any(|m| m.content.contains("Auto-LSP / Syntax diagnostics"));
            Box::pin(async move {
                let usage = TokenUsage {
                    prompt_tokens: 300,
                    completion_tokens: 100,
                };
                match turn {
                    0 => Ok(ModelStepOutput::ToolCalls {
                        calls: vec![ToolCall::ReadFile {
                            path: "src/lib.rs".to_owned(),
                            start_line: Some(1),
                            end_line: Some(50),
                        }],
                        thought: Some("Read src/lib.rs first".to_owned()),
                        usage,
                    }),
                    1 => Ok(ModelStepOutput::ToolCalls {
                        // Deliberately introduce a Rust syntax error to exercise Auto-LSP feedback!
                        calls: vec![ToolCall::PatchFile {
                            path: "src/lib.rs".to_owned(),
                            edits: vec![PatchBlock {
                                search: "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}"
                                    .to_owned(),
                                replace: "pub fn add(a: i32, b: i32 -> i32 {\n    a + b +\n}"
                                    .to_owned(),
                                replace_all: false,
                            }],
                        }],
                        thought: Some("Patching add function".to_owned()),
                        usage,
                    }),
                    2 => {
                        assert!(
                            saw_diag,
                            "expected Auto-LSP syntax diagnostic feedback in observation"
                        );
                        // Self-correct the staged broken patch cleanly!
                        Ok(ModelStepOutput::ToolCalls {
                            calls: vec![ToolCall::PatchFile {
                                path: "src/lib.rs".to_owned(),
                                edits: vec![PatchBlock {
                                    search: "pub fn add(a: i32, b: i32 -> i32 {\n    a + b +\n}"
                                        .to_owned(),
                                    replace:
                                        "pub fn add(a: i32, b: i32) -> i32 {\n    a.saturating_add(b)\n}"
                                            .to_owned(),
                                    replace_all: false,
                                }],
                            }],
                            thought: Some("Fixing syntax error reported by Auto-LSP".to_owned()),
                            usage,
                        })
                    }
                    _ => Ok(ModelStepOutput::FinalAnswer {
                        text: "Updated `add` to use `saturating_add` with clean syntax.".to_owned(),
                        usage,
                    }),
                }
            })
        }
    }

    struct HangingModel;

    impl SingleAgentModel for HangingModel {
        fn next_step<'a>(
            &'a self,
            _messages: &'a [LoopMessage],
            _tools: &'a [ToolDefinition],
        ) -> BoxFuture<'a, Result<ModelStepOutput, AgentsError>> {
            Box::pin(async {
                tokio::time::sleep(Duration::from_secs(30)).await;
                Ok(ModelStepOutput::FinalAnswer {
                    text: "never".to_owned(),
                    usage: TokenUsage::default(),
                })
            })
        }
    }

    #[tokio::test]
    async fn single_agent_loop_self_corrects_via_auto_lsp_and_keeps_disk_untouched() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("canonicalize");
        fs::create_dir_all(root.join("src")).expect("mkdir src");
        let file = root.join("src/lib.rs");
        let original = "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n";
        fs::write(&file, original).expect("seed src/lib.rs");

        let policy = Arc::new(RwLock::new(SecurityPolicy::default()));
        let staged = Arc::new(RwLock::new(StagedDiffStore::new()));
        let registry = Arc::new(ToolRegistry::new(
            root.clone(),
            policy,
            Arc::clone(&staged),
            None,
        ));
        let stop = StopController::new();
        let (agent_loop, telemetry_rx) = SingleAgentToolLoop::new("coder", registry, stop);

        let model = SelfCorrectingMockModel {
            step_counter: AtomicUsize::new(0),
        };
        let outcome = agent_loop
            .run("You are a Rust coding assistant.", "Use saturating_add", &model)
            .await
            .expect("agent loop run");

        match outcome {
            AgentLoopOutcome::Completed {
                steps_used,
                total_tokens,
                staged_files,
                staged_hunks,
                ..
            } => {
                assert_eq!(steps_used, 4);
                assert_eq!(total_tokens, 1600);
                assert_eq!(staged_files, 1);
                assert_eq!(staged_hunks, 1);
            }
            other => panic!("expected Completed, got {other:?}"),
        }

        // Disk file MUST still be completely untouched until explicit user Accept!
        assert_eq!(fs::read_to_string(&file).expect("read disk"), original);

        // Telemetry reflects clean final staged summary.
        let snap = telemetry_rx.borrow().clone();
        assert!(!snap.active);
        assert_eq!(snap.staged_files, 1);
        assert_eq!(snap.staged_hunks, 1);
        assert_eq!(snap.diagnostics_count, 0);
        assert_eq!(snap.format_bar_label(), "1 staged hunk in 1 file");

        // Accepting staged edits and writing atomically produces the self-corrected file!
        let approved = staged
            .write()
            .expect("lock staged")
            .accept_all_files();
        assert_eq!(approved.len(), 1);
        atomic_write_text_file(&approved[0].path, &approved[0].content).expect("atomic commit");
        assert_eq!(
            fs::read_to_string(&file).expect("read committed"),
            "pub fn add(a: i32, b: i32) -> i32 {\n    a.saturating_add(b)\n}\n"
        );
    }

    #[tokio::test]
    async fn single_agent_loop_cancels_instantly_on_stop_signal() {
        let dir = tempfile::tempdir().expect("tempdir");
        let policy = Arc::new(RwLock::new(SecurityPolicy::default()));
        let staged = Arc::new(RwLock::new(StagedDiffStore::new()));
        let registry = Arc::new(ToolRegistry::new(
            dir.path().to_path_buf(),
            policy,
            staged,
            None,
        ));
        let stop = StopController::new();
        let stop_trigger = stop.clone();
        let (agent_loop, telemetry_rx) = SingleAgentToolLoop::new("coder", registry, stop);

        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(25)).await;
            stop_trigger.stop_all();
        });

        let started = std::time::Instant::now();
        let outcome = agent_loop
            .run("sys", "hang", &HangingModel)
            .await
            .expect("cancelled cleanly");
        assert!(matches!(outcome, AgentLoopOutcome::Cancelled { .. }));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "cancellation must be immediate"
        );
        assert!(telemetry_rx.borrow().cancelled);
    }

    #[test]
    fn cached_lsp_diagnostic_checker_combines_with_treesitter_in_composite() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("canonicalize");
        fs::create_dir_all(root.join("src")).expect("mkdir src");
        let file = root.join("src/main.rs");
        fs::write(&file, "fn main() {}\n").expect("seed main.rs");

        let lsp_checker = Arc::new(CachedLspDiagnosticChecker::new());
        lsp_checker.set_diagnostics(
            &file,
            vec![
                LspDiagnosticEntry {
                    line: 3,
                    col: 10,
                    severity: DiagnosticSeverity::Error,
                    message: "mismatched types: expected `u32`, found `&str`".to_owned(),
                },
                LspDiagnosticEntry {
                    line: 5,
                    col: 1,
                    severity: DiagnosticSeverity::Warning,
                    message: "unused variable `x`".to_owned(),
                },
            ],
        );

        let composite = CompositeDiagnosticChecker::with_treesitter_and_lsp(Arc::clone(&lsp_checker));
        let broken_rs = "pub fn broken(a: i32 -> i32 { a + }\n";
        let diags = composite.check(&root, &file, broken_rs);

        assert!(
            diags.iter().any(|d| d.message.contains("mismatched types") && d.is_error),
            "expected real LSP error in composite diagnostics: {diags:?}"
        );
        assert!(
            diags.iter().any(|d| d.message.contains("unused variable") && !d.is_error),
            "expected real LSP warning in composite diagnostics: {diags:?}"
        );
        assert!(
            diags.len() >= 3,
            "expected both Tree-sitter syntax errors and cached LSP diagnostics, got {diags:?}"
        );

        lsp_checker.clear_file(&file);
        let after_clear = lsp_checker.check(&root, &file, broken_rs);
        assert!(after_clear.is_empty());
    }

    #[tokio::test]
    async fn single_agent_tool_loop_bounds_history_bytes_and_executes_repo_map() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("canonicalize");
        fs::create_dir_all(root.join("src")).expect("mkdir src");
        fs::write(
            root.join("src/alpha.rs"),
            "pub fn alpha_entry(n: usize) -> usize { n + 1 }\n",
        )
        .expect("seed alpha.rs");

        let policy = Arc::new(RwLock::new(SecurityPolicy::default()));
        let staged = Arc::new(RwLock::new(StagedDiffStore::new()));
        let repo_map = WorkspaceRepoMap::default();
        let registry = Arc::new(
            ToolRegistry::new(root.clone(), policy, staged, None).with_repo_map(repo_map),
        );

        // On-demand RepoMap tool returns targeted signatures cleanly.
        let map_obs = registry
            .execute(
                "planner",
                ToolCall::RepoMap {
                    files: Some(vec!["src/alpha.rs".to_owned()]),
                    max_bytes: Some(2048),
                },
            )
            .await;
        assert!(map_obs.ok);
        assert!(map_obs.output.contains("alpha_entry"));

        // Verify byte-bounded + count-bounded history eviction across verbose steps.
        struct NoisyLoopModel {
            max_seen_bytes: std::sync::Mutex<usize>,
            max_seen_msgs: std::sync::Mutex<usize>,
        }

        impl SingleAgentModel for NoisyLoopModel {
            fn next_step<'a>(
                &'a self,
                messages: &'a [LoopMessage],
                _tools: &'a [ToolDefinition],
            ) -> BoxFuture<'a, Result<ModelStepOutput, AgentsError>> {
                let total_bytes: usize = messages.iter().map(|m| m.content.len()).sum();
                {
                    let mut mb = self.max_seen_bytes.lock().expect("lock");
                    *mb = (*mb).max(total_bytes);
                    let mut mm = self.max_seen_msgs.lock().expect("lock");
                    *mm = (*mm).max(messages.len());
                }
                Box::pin(async move {
                    Ok(ModelStepOutput::ToolCalls {
                        calls: vec![ToolCall::RepoMap {
                            files: None,
                            max_bytes: Some(4096),
                        }],
                        thought: Some("T".repeat(12 * 1024)),
                        usage: TokenUsage {
                            prompt_tokens: 50,
                            completion_tokens: 20,
                        },
                    })
                })
            }
        }

        let stop = StopController::new();
        let (agent_loop, _rx) = SingleAgentToolLoop::new("coder", registry, stop);
        let agent_loop = agent_loop.with_max_steps(8);
        let model = NoisyLoopModel {
            max_seen_bytes: std::sync::Mutex::new(0),
            max_seen_msgs: std::sync::Mutex::new(0),
        };
        let outcome = agent_loop
            .run(&"S".repeat(32 * 1024), &"U".repeat(32 * 1024), &model)
            .await
            .expect("loop runs to max steps");
        assert!(matches!(
            outcome,
            AgentLoopOutcome::MaxStepsReached { max_steps: 8, .. }
        ));
        let peak_bytes = *model.max_seen_bytes.lock().expect("lock");
        let peak_msgs = *model.max_seen_msgs.lock().expect("lock");
        assert!(
            peak_bytes <= MAX_AGENT_LOOP_HISTORY_BYTES,
            "history must remain <= {MAX_AGENT_LOOP_HISTORY_BYTES} bytes, got {peak_bytes}"
        );
        assert!(
            peak_msgs <= MAX_AGENT_LOOP_HISTORY_MESSAGES + 2,
            "history message count must stay bounded, got {peak_msgs}"
        );
    }
}
