//! Safe-Mode-compliant headless AI Code Assist engine for Vimrs.
//!
//! Provides:
//! - Quick code actions (`Explain`, `Fix`, `Refactor`, `Generate`, `WriteTests`, `AddDocs`,
//!   `Optimize`, `Review`, `Custom`) with active buffer/selection/surrounding context and
//!   optional local [`Skill`] prompt injection.
//! - Structured Markdown response parsing extracting primary fenced code blocks, prose
//!   explanations, and minimal LCS unified diff lines (`DiffLine`).
//! - Lightweight FIM-style inline completion requests with single-flight cancellation.
//! - Non-blocking async streaming via [`AssistEvent`] over bounded `mpsc` channels.
//!
//! # Safe Mode & Resource Guarantees
//! - Zero direct HTTP clients; executes exclusively through [`AgentManager`] with mandatory
//!   [`ComplianceGuard`] and shared [`crate::RateGuard`] enforcement.
//! - Code Assist sessions run read-only by default (incoming ACP tool permission requests are
//!   automatically denied so inline code actions never silently execute shell commands).
//! - Zero `egui` deps, zero `unsafe`, zero `unwrap`/`expect` in library code, 0% idle CPU.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::future::BoxFuture;
use tokio::sync::{mpsc, watch, Mutex as AsyncMutex};
use vimrs_config::{SecretRedactor, SecurityPolicy};

use crate::acp::{
    AgentEvent, AgentManager, ManagedAgent, PermissionDecision, PermissionRequestEvent,
    DEFAULT_EVENT_CHANNEL_CAPACITY, DEFAULT_PERMISSION_CHANNEL_CAPACITY,
};
use crate::compliance::{ComplianceGuard, OfficialProvider, OsBinaryVerifier};
use crate::config::{AgentSpec, DEFAULT_AGENT_COLOR};
use crate::error::AgentsError;
use crate::skills::{render_skill_injection, Skill};

/// Cooperative cancellation controller backed by `tokio::sync::watch` (0% idle CPU).
///
/// Clone this handle freely to trigger [`Self::stop_all`] from the UI while a Code Assist
/// request is in flight.
#[derive(Clone, Debug)]
pub struct StopController {
    tx: Arc<watch::Sender<bool>>,
}

impl StopController {
    /// Creates a new non-stopped [`StopController`].
    #[must_use]
    pub fn new() -> Self {
        let (tx, _rx) = watch::channel(false);
        Self { tx: Arc::new(tx) }
    }

    /// Immediately triggers cancellation across every active task watching this controller.
    pub fn stop_all(&self) {
        let _ = self.tx.send(true);
    }

    /// Resets the stop flag to `false` before starting a fresh user-initiated run.
    pub fn reset(&self) {
        let _ = self.tx.send(false);
    }

    /// Returns `true` if cancellation is currently active.
    #[must_use]
    pub fn is_stopped(&self) -> bool {
        *self.tx.borrow()
    }

    /// Subscribes a lightweight [`StopSignal`] for `tokio::select!` racing.
    #[must_use]
    pub fn signal(&self) -> StopSignal {
        StopSignal {
            rx: self.tx.subscribe(),
        }
    }
}

impl Default for StopController {
    fn default() -> Self {
        Self::new()
    }
}

/// Async cancellation signal derived from [`StopController`].
#[derive(Clone, Debug)]
pub struct StopSignal {
    rx: watch::Receiver<bool>,
}

impl StopSignal {
    /// Returns `true` if cancellation has already been triggered.
    #[must_use]
    pub fn is_stopped(&self) -> bool {
        *self.rx.borrow()
    }

    /// Resolves immediately if stopped, otherwise parks with 0% CPU until [`StopController::stop_all`].
    pub async fn cancelled(&mut self) {
        if *self.rx.borrow() {
            return;
        }
        while self.rx.changed().await.is_ok() {
            if *self.rx.borrow() {
                return;
            }
        }
    }
}

/// Maximum prefix/suffix characters included in a Code Action prompt window.
const MAX_ACTION_CONTEXT_CHARS: usize = 6_000;

/// Maximum prefix/suffix characters included in a fast inline completion FIM prompt.
const MAX_INLINE_CONTEXT_CHARS: usize = 2_000;

/// Default timeout for a full Code Action turn.
const DEFAULT_ACTION_TIMEOUT: Duration = Duration::from_secs(90);

/// Default timeout for an inline ghost-text completion turn.
const DEFAULT_INLINE_TIMEOUT: Duration = Duration::from_secs(12);

/// Maximum `m * n` dynamic programming table entries for exact LCS line diffing.
const MAX_LCS_CELLS: usize = 250_000;

/// Supported AI Code Assist action kinds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CodeActionKind {
    /// Explain what the selected code or symbol does.
    Explain,
    /// Diagnose and fix bugs, logic errors, or compiler issues.
    Fix,
    /// Clean up, simplify, or restructure code while preserving behavior.
    Refactor,
    /// Generate new code at the cursor or from a comment/specification.
    Generate,
    /// Generate unit/integration tests for the selected code.
    WriteTests,
    /// Add concise doc comments / type documentation.
    AddDocs,
    /// Improve runtime performance or memory efficiency.
    Optimize,
    /// Perform a focused code review highlighting bugs and edge cases.
    Review,
    /// Free-form user instruction (e.g. from the `Ctrl+K` composer).
    Custom(String),
}

impl CodeActionKind {
    /// All 8 built-in quick actions shown in the `Ctrl+K` palette.
    pub const BUILTINS: [Self; 8] = [
        Self::Explain,
        Self::Fix,
        Self::Refactor,
        Self::Generate,
        Self::WriteTests,
        Self::AddDocs,
        Self::Optimize,
        Self::Review,
    ];

    /// Short UI display label for this code action.
    #[must_use]
    pub fn label(&self) -> &str {
        match self {
            Self::Explain => "Explain",
            Self::Fix => "Fix",
            Self::Refactor => "Refactor",
            Self::Generate => "Generate",
            Self::WriteTests => "Write Tests",
            Self::AddDocs => "Add Docs",
            Self::Optimize => "Optimize",
            Self::Review => "Review",
            Self::Custom(title) if !title.trim().is_empty() => title.as_str(),
            Self::Custom(_) => "Ask AI",
        }
    }

    /// One-line description shown in action menus and tooltips.
    #[must_use]
    pub const fn short_description(&self) -> &'static str {
        match self {
            Self::Explain => "Explain how the selected code works step by step",
            Self::Fix => "Find and fix bugs or edge-case errors in selection",
            Self::Refactor => "Improve readability and structure without changing behavior",
            Self::Generate => "Generate implementation code at the cursor position",
            Self::WriteTests => "Create focused unit tests covering happy & edge paths",
            Self::AddDocs => "Add idiomatic doc comments matching the file's language",
            Self::Optimize => "Reduce allocations, complexity, or unnecessary work",
            Self::Review => "Review for bugs, safety issues, and maintainability",
            Self::Custom(_) => "Run a custom AI instruction on the active buffer context",
        }
    }

    /// Returns `true` if this action typically produces code meant to replace the active selection.
    #[must_use]
    pub const fn replaces_selection(&self) -> bool {
        matches!(
            self,
            Self::Fix | Self::Refactor | Self::Generate | Self::AddDocs | Self::Optimize
        )
    }

    fn system_directive(&self) -> String {
        match self {
            Self::Explain => {
                "Explain the provided code clearly and concisely. Highlight control flow, invariants, and subtle edge cases."
                    .to_string()
            }
            Self::Fix => {
                "Identify any bugs or edge-case issues in the code and return the corrected replacement code inside a single fenced code block, followed by a brief summary of what was fixed."
                    .to_string()
            }
            Self::Refactor => {
                "Refactor the code to be cleaner, more idiomatic, and easier to maintain while preserving exact behavior. Return the full replacement code in a single fenced code block."
                    .to_string()
            }
            Self::Generate => {
                "Generate clean, idiomatic code matching the surrounding file style and language. Return the generated code inside a single fenced code block."
                    .to_string()
            }
            Self::WriteTests => {
                "Write thorough, idiomatic unit tests for the selected code covering normal and edge cases. Return the test code in a single fenced code block."
                    .to_string()
            }
            Self::AddDocs => {
                "Add clear, concise documentation comments to the selected code matching the language conventions. Return the updated code in a single fenced code block."
                    .to_string()
            }
            Self::Optimize => {
                "Optimize the selected code for better performance or lower memory usage without changing semantics. Return the optimized code in a single fenced code block and explain the speedup briefly."
                    .to_string()
            }
            Self::Review => {
                "Review the provided code for correctness bugs, security/safety risks, edge cases, and maintainability improvements. Be concrete and concise."
                    .to_string()
            }
            Self::Custom(prompt) => {
                if prompt.trim().is_empty() {
                    "Assist the user with the provided code context. If proposing code changes, include the replacement code in a single fenced code block."
                        .to_string()
                } else {
                    format!(
                        "Follow the user's instruction carefully: {}. If proposing code edits, return the replacement code in a single fenced code block.",
                        prompt.trim()
                    )
                }
            }
        }
    }
}

/// Snapshot of the active editor buffer, cursor, and optional selection passed to Code Assist.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CodeContext {
    /// File path of the active buffer, if saved/named.
    pub file_path: Option<PathBuf>,
    /// Language identifier (e.g. `"rust"`, `"typescript"`, `"python"`).
    pub language: String,
    /// 0-based cursor line index.
    pub cursor_line: usize,
    /// 0-based cursor grapheme column index.
    pub cursor_col: usize,
    /// Optional 0-based inclusive `(start_line, end_line)` selection span.
    pub selection_range: Option<(usize, usize)>,
    /// Selected text, if any.
    pub selected_text: Option<String>,
    /// Bounded surrounding lines before the cursor/selection.
    pub prefix_context: String,
    /// Bounded surrounding lines after the cursor/selection.
    pub suffix_context: String,
}

impl CodeContext {
    /// Validates `self.file_path` against [`SecurityPolicy`] and scrubs inline secrets from
    /// selected/prefix/suffix snippets when [`SecurityPolicy::redact_outgoing_secrets`] is active.
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError::SecurityBlocked`] if `file_path` points to a protected sensitive
    /// file (such as `.env`, `*.pem`, `*.key`, credentials, or SSH keys) and is not whitelisted.
    pub fn sanitized_for_policy(
        &self,
        workspace_root: Option<&Path>,
        policy: &SecurityPolicy,
    ) -> Result<Self, AgentsError> {
        if let Some(path) = &self.file_path {
            if let Err(reason) = policy.check_path(workspace_root, path) {
                return Err(AgentsError::SecurityBlocked(format!(
                    "blocked editor context for '{}': {reason}",
                    path.display()
                )));
            }
        }
        let mut out = self.clone();
        if policy.redact_outgoing_secrets() {
            out.selected_text = out.selected_text.map(|s| SecretRedactor::redact(&s));
            out.prefix_context = SecretRedactor::redact(&out.prefix_context);
            out.suffix_context = SecretRedactor::redact(&out.suffix_context);
        }
        Ok(out)
    }

    /// Formats a compact Markdown context section suitable for injecting into code-assist prompts.
    #[must_use]
    pub fn render_summary_block(&self) -> String {
        let file_label = self
            .file_path
            .as_ref()
            .map_or_else(|| "[untitled]".to_string(), |p| p.display().to_string());
        let lang = if self.language.trim().is_empty() {
            "text"
        } else {
            self.language.trim()
        };
        let location = match self.selection_range {
            Some((start, end)) => format!(
                "lines {}-{} (cursor {}:{})",
                start + 1,
                end + 1,
                self.cursor_line + 1,
                self.cursor_col + 1
            ),
            None => format!("cursor {}:{}", self.cursor_line + 1, self.cursor_col + 1),
        };

        let mut parts = vec![format!(
            "Active Editor Context — File: `{file_label}` | Language: `{lang}` | Location: {location}"
        )];

        if let Some(sel) = &self.selected_text {
            if !sel.is_empty() {
                let bounded = tail_chars(sel, MAX_ACTION_CONTEXT_CHARS);
                parts.push(format!("Selected code:\n```{lang}\n{bounded}\n```"));
            }
        }
        if !self.prefix_context.trim().is_empty() {
            let bounded = tail_chars(&self.prefix_context, MAX_ACTION_CONTEXT_CHARS / 2);
            parts.push(format!("Code before cursor:\n```{lang}\n{bounded}\n```"));
        }
        if !self.suffix_context.trim().is_empty() {
            let bounded = head_chars(&self.suffix_context, MAX_ACTION_CONTEXT_CHARS / 2);
            parts.push(format!("Code after cursor:\n```{lang}\n{bounded}\n```"));
        }

        parts.join("\n\n")
    }
}

/// Request payload dispatched to [`CodeAssistEngine::run_action`].
#[derive(Clone, Debug)]
pub struct AssistRequest {
    /// Caller-assigned monotonic request identifier.
    pub id: u64,
    /// Code action to execute.
    pub action: CodeActionKind,
    /// Optional extra user instruction (refines built-in actions or drives `Custom`).
    pub instruction: String,
    /// Active editor buffer & selection context.
    pub context: CodeContext,
    /// Optional local skills invoked alongside this code action.
    pub skills: Vec<Skill>,
}

/// Single line of a unified diff preview rendered in Code Assist cards.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiffLine {
    /// Unchanged context line (`' '`).
    Context(String),
    /// Newly added line (`'+'`).
    Added(String),
    /// Removed original line (`'-'`).
    Removed(String),
}

impl DiffLine {
    /// Returns the unified-diff marker character (`' '`, `'+'`, or `'-'`).
    #[must_use]
    pub const fn prefix_char(&self) -> char {
        match self {
            Self::Context(_) => ' ',
            Self::Added(_) => '+',
            Self::Removed(_) => '-',
        }
    }

    /// Returns the line text without any leading diff marker.
    #[must_use]
    pub fn text(&self) -> &str {
        match self {
            Self::Context(s) | Self::Added(s) | Self::Removed(s) => s.as_str(),
        }
    }
}

/// Parsed result returned by [`CodeAssistEngine::run_action`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssistResponse {
    /// Matching request identifier.
    pub request_id: u64,
    /// Executed code action kind.
    pub action: CodeActionKind,
    /// Complete raw Markdown response produced by the agent.
    pub raw_markdown: String,
    /// Prose explanation separated from the primary fenced code block.
    pub explanation: String,
    /// Extracted primary replacement/generated code block, if present.
    pub proposed_code: Option<String>,
    /// Line-level diff between the original selection and `proposed_code`.
    pub diff_lines: Vec<DiffLine>,
}

/// Real-time streaming lifecycle events emitted by [`CodeAssistEngine`].
#[derive(Clone, Debug)]
pub enum AssistEvent {
    /// Code Assist request started executing on `provider`.
    Started {
        /// Request identifier.
        request_id: u64,
        /// Official provider serving this request.
        provider: OfficialProvider,
    },
    /// Incremental streamed text delta from the agent.
    Chunk {
        /// Request identifier.
        request_id: u64,
        /// Newly arrived Markdown text fragment.
        delta: String,
    },
    /// Code Assist request finished and was parsed into [`AssistResponse`].
    Completed(AssistResponse),
    /// Request failed with a human-readable redacted error.
    Failed {
        /// Request identifier.
        request_id: u64,
        /// Error description.
        error: String,
    },
    /// Request was cancelled by user action or superseded by a newer request.
    Cancelled {
        /// Request identifier.
        request_id: u64,
    },
}

/// Request payload for a lightweight FIM-style inline completion via [`CodeAssistEngine`].
#[derive(Clone, Debug)]
pub struct InlineCompletionRequest {
    /// Caller-assigned monotonic request identifier.
    pub id: u64,
    /// Active cursor and surrounding prefix/suffix context.
    pub context: CodeContext,
}

/// Single inline ghost-text suggestion produced by [`CodeAssistEngine::request_inline_completion`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InlineCompletionResult {
    /// Matching request identifier.
    pub request_id: u64,
    /// Clean code text ready to render as ghost text and insert at cursor.
    pub insert_text: String,
}

/// Backend execution trait for [`CodeAssistEngine`].
///
/// Production code uses [`AcpAssistExecutor`] (backed by a compliance-verified official ACP
/// CLI via [`AgentManager`]); tests inject deterministic mock executors.
pub trait AssistExecutor: Send + Sync {
    /// Executes `prompt`, optionally streaming text deltas into `chunk_tx`, and returns the
    /// complete response text.
    fn run_prompt<'a>(
        &'a self,
        prompt: &'a str,
        chunk_tx: Option<mpsc::Sender<String>>,
    ) -> BoxFuture<'a, Result<String, AgentsError>>;

    /// Best-effort immediate cancellation of any active prompt turn.
    fn cancel(&self) {}
}

/// Production Safe-Mode-compliant [`AssistExecutor`] backed by a lazily spawned official ACP
/// CLI subprocess managed through [`AgentManager`] + [`ComplianceGuard`].
///
/// Consumes **0% idle CPU** (never spawns a subprocess until the first code-assist request)
/// and auto-denies incoming tool permission requests so inline code actions stay strictly
/// read-only and never block waiting on tool approval modals.
pub struct AcpAssistExecutor {
    spec: AgentSpec,
    cwd: PathBuf,
    compliance: Arc<ComplianceGuard>,
    session: AsyncMutex<Option<Arc<ManagedAgent>>>,
    active_agent: Mutex<Option<Arc<ManagedAgent>>>,
}

impl std::fmt::Debug for AcpAssistExecutor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AcpAssistExecutor")
            .field("spec", &self.spec)
            .field("cwd", &self.cwd)
            .finish_non_exhaustive()
    }
}

// Codex CLI does not speak ACP. Keep the prompt off argv and avoid loading
// workspace instructions, local MCP servers or writable project paths.
const CODEX_ARGS: &[&str] = &[
    "--ask-for-approval",
    "never",
    "exec",
    "--ignore-user-config",
    "--ephemeral",
    "--skip-git-repo-check",
    "--sandbox",
    "read-only",
    "--disable",
    "shell_tool",
    "--json",
    "-",
];

fn codex_response(stdout: &[u8], success: bool) -> Result<String, AgentsError> {
    use crate::compliance::redact_sensitive_text;
    let mut answer = None;
    for line in stdout
        .split(|b| *b == b'\n')
        .filter(|line| !line.is_empty())
    {
        let event: serde_json::Value = serde_json::from_slice(line)
            .map_err(|_| AgentsError::SessionClosed("Invalid Codex JSON response".into()))?;
        match event["type"].as_str() {
            Some("item.completed") if event["item"]["type"] == "agent_message" => {
                answer = event["item"]["text"].as_str().map(str::to_owned);
            }
            Some("turn.failed") => {
                let msg = event["error"]["message"]
                    .as_str()
                    .unwrap_or("Codex turn failed");
                return Err(AgentsError::SessionClosed(redact_sensitive_text(msg)));
            }
            Some("turn.completed") if success => {
                if let Some(text) = answer.filter(|s| !s.trim().is_empty()) {
                    return Ok(text);
                }
                break;
            }
            _ => {}
        }
    }
    Err(AgentsError::SessionClosed(
        "Codex exec returned no complete answer. Check codex login status and codex exec --help."
            .into(),
    ))
}

impl AcpAssistExecutor {
    async fn run_codex(&self, prompt: &str) -> Result<String, AgentsError> {
        use std::process::Stdio;
        use tokio::io::AsyncWriteExt;
        self.spec.validate_syntax()?;
        let approved = self.compliance.authorize_launch(&self.spec).await?;
        let provider = approved.binary.provider;
        let rates = self.compliance.rate_guard();
        let limits = &approved.rate_limits;
        let _permit = rates.try_acquire(provider, limits)?;
        let dir = tempfile::tempdir()?;
        let mut child = tokio::process::Command::new(approved.binary.resolved_path)
            .args(CODEX_ARGS)
            .current_dir(dir.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| AgentsError::SessionClosed("Codex stdin unavailable".into()))?;
        let (_, output) = tokio::try_join!(
            async move { stdin.write_all(prompt.as_bytes()).await },
            child.wait_with_output()
        )?;
        let result = codex_response(&output.stdout, output.status.success());
        match &result {
            Ok(_) => rates.record_success(provider),
            Err(err) if crate::compliance::looks_like_rate_limit_error(&err.to_string()) => {
                rates.record_rate_limited(provider, limits);
            }
            _ => {}
        }
        result
    }
}

impl AcpAssistExecutor {
    /// Creates a lazy [`AcpAssistExecutor`] targeting `provider` with its default Code Assist arguments
    /// and Safe Mode authentication mode.
    #[must_use]
    pub fn new(provider: OfficialProvider, cwd: PathBuf, compliance: Arc<ComplianceGuard>) -> Self {
        let args: Vec<String> = if provider == OfficialProvider::Codex {
            CODEX_ARGS
        } else {
            provider.default_acp_args()
        }
        .iter()
        .map(|arg| (*arg).to_string())
        .collect();
        let spec = AgentSpec {
            name: format!("assist-{}", provider.binary_name()),
            provider: Some(provider),
            auth: provider.default_safe_auth(),
            command: provider.binary_name().to_string(),
            args,
            env: BTreeMap::new(),
            color: DEFAULT_AGENT_COLOR.to_string(),
        };
        Self::from_spec(spec, cwd, compliance)
    }

    /// Creates a lazy [`AcpAssistExecutor`] from an explicit [`AgentSpec`].
    #[must_use]
    pub fn from_spec(spec: AgentSpec, cwd: PathBuf, compliance: Arc<ComplianceGuard>) -> Self {
        Self {
            spec,
            cwd,
            compliance,
            session: AsyncMutex::new(None),
            active_agent: Mutex::new(None),
        }
    }

    async fn ensure_agent(&self) -> Result<Arc<ManagedAgent>, AgentsError> {
        let mut slot = self.session.lock().await;
        if let Some(existing) = slot.as_ref() {
            return Ok(Arc::clone(existing));
        }

        let (event_tx, mut event_rx) = mpsc::channel::<AgentEvent>(DEFAULT_EVENT_CHANNEL_CAPACITY);
        let (perm_tx, mut perm_rx) =
            mpsc::channel::<PermissionRequestEvent>(DEFAULT_PERMISSION_CHANNEL_CAPACITY);

        // Drain ACP event notifications so the bounded event channel never backpressures;
        // streaming text chunks are delivered directly via `ManagedAgent::send_prompt_streaming`.
        tokio::spawn(async move { while event_rx.recv().await.is_some() {} });

        // Code Assist runs read-only: reject unsolicited tool execution requests immediately
        // so inline actions never stall or modify files without user diff approval.
        tokio::spawn(async move {
            while let Some(perm) = perm_rx.recv().await {
                let _ = perm.respond(PermissionDecision::Deny);
            }
        });

        let guard = ComplianceGuard::with_components(
            self.compliance.policies().clone(),
            Arc::new(OsBinaryVerifier),
            self.compliance.rate_guard(),
        );
        let manager = AgentManager::new(guard);
        let agent = Arc::new(
            manager
                .spawn_agent(&self.spec, self.cwd.clone(), event_tx, perm_tx)
                .await?,
        );
        *slot = Some(Arc::clone(&agent));
        *self
            .active_agent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::clone(&agent));
        Ok(agent)
    }
}

impl AssistExecutor for AcpAssistExecutor {
    fn run_prompt<'a>(
        &'a self,
        prompt: &'a str,
        chunk_tx: Option<mpsc::Sender<String>>,
    ) -> BoxFuture<'a, Result<String, AgentsError>> {
        let prompt_owned = prompt.to_string();
        Box::pin(async move {
            self.compliance.rate_guard().record_user_interaction();
            if self.spec.provider == Some(OfficialProvider::Codex) && self.spec.args == CODEX_ARGS {
                let text = self.run_codex(prompt).await?;
                if let Some(tx) = chunk_tx {
                    let _ = tx.send(text.clone()).await;
                }
                return Ok(text);
            }
            let agent = self.ensure_agent().await?;
            let result = agent.send_prompt_streaming(prompt_owned, chunk_tx).await;
            match result {
                Ok(turn) => Ok(turn.text),
                Err(err) => {
                    if matches!(err, AgentsError::SessionClosed(_)) {
                        let mut slot = self.session.lock().await;
                        *slot = None;
                        *self
                            .active_agent
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                    }
                    Err(err)
                }
            }
        })
    }

    fn cancel(&self) {
        if let Some(agent) = self
            .active_agent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            agent.cancel();
        }
    }
}

/// High-level headless AI Code Assist orchestrator supporting quick code actions, streaming
/// updates, diff extraction, inline completions, and instant cancellation.
pub struct CodeAssistEngine {
    executor: Arc<dyn AssistExecutor>,
    provider: OfficialProvider,
    stop: StopController,
    action_timeout: Duration,
    inline_timeout: Duration,
}

impl std::fmt::Debug for CodeAssistEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CodeAssistEngine")
            .field("provider", &self.provider)
            .field("action_timeout", &self.action_timeout)
            .field("inline_timeout", &self.inline_timeout)
            .finish_non_exhaustive()
    }
}

impl CodeAssistEngine {
    /// Builds a [`CodeAssistEngine`] with an injectable [`AssistExecutor`] (ideal for unit tests
    /// and custom bridges).
    #[must_use]
    pub fn with_executor(executor: Arc<dyn AssistExecutor>, provider: OfficialProvider) -> Self {
        Self {
            executor,
            provider,
            stop: StopController::new(),
            action_timeout: DEFAULT_ACTION_TIMEOUT,
            inline_timeout: DEFAULT_INLINE_TIMEOUT,
        }
    }

    /// Builds a production Safe-Mode-compliant [`CodeAssistEngine`] backed by `provider`'s
    /// official ACP CLI.
    #[must_use]
    pub fn for_provider(
        provider: OfficialProvider,
        cwd: PathBuf,
        compliance: Arc<ComplianceGuard>,
    ) -> Self {
        let executor = Arc::new(AcpAssistExecutor::new(provider, cwd, compliance));
        Self::with_executor(executor, provider)
    }

    /// Overrides the timeout used for code actions and inline completions.
    #[must_use]
    pub const fn with_timeouts(
        mut self,
        action_timeout: Duration,
        inline_timeout: Duration,
    ) -> Self {
        self.action_timeout = action_timeout;
        self.inline_timeout = inline_timeout;
        self
    }

    /// Returns the official provider configured for this engine.
    #[must_use]
    pub const fn provider(&self) -> OfficialProvider {
        self.provider
    }

    /// Returns a clonable [`StopController`] handle for cancelling active assist requests from UI.
    #[must_use]
    pub fn stop_controller(&self) -> StopController {
        self.stop.clone()
    }

    /// Immediately cancels any in-flight code action or inline completion request.
    pub fn cancel_current(&self) {
        self.stop.stop_all();
        self.executor.cancel();
    }

    /// Executes a code action asynchronously, streaming [`AssistEvent`] progress to `evt_tx`.
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError::StoppedAll`] if cancelled, [`AgentsError::Timeout`] on timeout,
    /// or underlying compliance/ACP errors.
    pub async fn run_action(
        &self,
        req: AssistRequest,
        evt_tx: Option<&mpsc::Sender<AssistEvent>>,
    ) -> Result<AssistResponse, AgentsError> {
        self.stop.reset();
        let request_id = req.id;
        emit_assist(
            evt_tx,
            AssistEvent::Started {
                request_id,
                provider: self.provider,
            },
        )
        .await;

        let prompt = build_code_action_prompt(&req);
        let (chunk_tx, fwd_handle) = if let Some(tx) = evt_tx {
            let (ct, mut cr) = mpsc::channel::<String>(64);
            let out_tx = tx.clone();
            let handle = tokio::spawn(async move {
                while let Some(delta) = cr.recv().await {
                    if !delta.is_empty() {
                        let _ = out_tx.send(AssistEvent::Chunk { request_id, delta }).await;
                    }
                }
            });
            (Some(ct), Some(handle))
        } else {
            (None, None)
        };

        let mut stop_sig = self.stop.signal();
        let outcome = tokio::select! {
            biased;
            () = stop_sig.cancelled() => {
                self.executor.cancel();
                if let Some(h) = fwd_handle {
                    h.abort();
                }
                emit_assist(evt_tx, AssistEvent::Cancelled { request_id }).await;
                return Err(AgentsError::StoppedAll);
            }
            res = tokio::time::timeout(self.action_timeout, self.executor.run_prompt(&prompt, chunk_tx)) => res,
        };

        match outcome {
            Ok(Ok(raw)) => {
                if let Some(h) = fwd_handle {
                    let _ = h.await;
                }
                let response = parse_assist_response(
                    request_id,
                    req.action,
                    req.context.selected_text.as_deref(),
                    &raw,
                );
                emit_assist(evt_tx, AssistEvent::Completed(response.clone())).await;
                Ok(response)
            }
            Ok(Err(err)) => {
                if let Some(h) = fwd_handle {
                    let _ = h.await;
                }
                let msg = err.to_string();
                emit_assist(
                    evt_tx,
                    AssistEvent::Failed {
                        request_id,
                        error: msg,
                    },
                )
                .await;
                Err(err)
            }
            Err(_) => {
                self.executor.cancel();
                if let Some(h) = fwd_handle {
                    h.abort();
                }
                let err = AgentsError::Timeout(self.action_timeout);
                emit_assist(
                    evt_tx,
                    AssistEvent::Failed {
                        request_id,
                        error: err.to_string(),
                    },
                )
                .await;
                Err(err)
            }
        }
    }

    /// Requests a lightweight FIM-style inline ghost-text completion at the active cursor.
    ///
    /// Cancels any previous active request before dispatching so stale cursor positions never
    /// pile up.
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError`] if cancelled, timed out, or the provider returned an error.
    pub async fn request_inline_completion(
        &self,
        req: InlineCompletionRequest,
    ) -> Result<Option<InlineCompletionResult>, AgentsError> {
        self.stop.reset();
        let prompt = build_inline_completion_prompt(&req);
        let mut stop_sig = self.stop.signal();

        let outcome = tokio::select! {
            biased;
            () = stop_sig.cancelled() => {
                self.executor.cancel();
                return Err(AgentsError::StoppedAll);
            }
            res = tokio::time::timeout(self.inline_timeout, self.executor.run_prompt(&prompt, None)) => res,
        };

        match outcome {
            Ok(Ok(raw)) => {
                let cleaned = clean_inline_completion(&raw);
                if cleaned.is_empty() {
                    Ok(None)
                } else {
                    Ok(Some(InlineCompletionResult {
                        request_id: req.id,
                        insert_text: cleaned,
                    }))
                }
            }
            Ok(Err(err)) => Err(err),
            Err(_) => {
                self.executor.cancel();
                Err(AgentsError::Timeout(self.inline_timeout))
            }
        }
    }
}

async fn emit_assist(tx: Option<&mpsc::Sender<AssistEvent>>, event: AssistEvent) {
    if let Some(tx) = tx {
        let _ = tx.send(event).await;
    }
}

/// Builds a crisp, structured prompt for a Code Action request, incorporating active local
/// skills, file metadata, selection, surrounding context, and user instructions.
#[must_use]
pub fn build_code_action_prompt(req: &AssistRequest) -> String {
    let mut sections: Vec<String> = Vec::new();

    sections.push(format!(
        "You are Vimrs AI Code Assist.\nAction: {}\nDirective: {}",
        req.action.label(),
        req.action.system_directive()
    ));

    if !req.skills.is_empty() {
        let skill_refs: Vec<&Skill> = req.skills.iter().collect();
        sections.push(render_skill_injection(&skill_refs, ""));
    }

    if !req.instruction.trim().is_empty() {
        sections.push(format!("User instruction:\n{}", req.instruction.trim()));
    }

    sections.push(req.context.render_summary_block());
    SecretRedactor::redact(&sections.join("\n\n"))
}

/// Builds a compact Fill-In-the-Middle (FIM) prompt for fast inline ghost-text completion.
#[must_use]
pub fn build_inline_completion_prompt(req: &InlineCompletionRequest) -> String {
    let file_label = req
        .context
        .file_path
        .as_ref()
        .map_or_else(|| "untitled".to_string(), |p| p.display().to_string());
    let lang = if req.context.language.trim().is_empty() {
        "text"
    } else {
        req.context.language.trim()
    };
    let prefix = tail_chars(&req.context.prefix_context, MAX_INLINE_CONTEXT_CHARS);
    let suffix = head_chars(&req.context.suffix_context, MAX_INLINE_CONTEXT_CHARS);

    let prompt = format!(
        "Complete the code at `<CURSOR>` in `{file_label}` ({lang}).\n\
Return ONLY the exact text to insert at `<CURSOR>` with no explanation and no markdown fences.\n\n\
<PREFIX>\n{prefix}\n</PREFIX>\n<CURSOR>\n<SUFFIX>\n{suffix}\n</SUFFIX>"
    );
    SecretRedactor::redact(&prompt)
}

/// Extracts the primary fenced code block (` ```...``` `) from a Markdown response, if any.
#[must_use]
pub fn extract_primary_code_block(markdown: &str) -> Option<String> {
    let (_, code) = split_primary_code_block(markdown);
    code
}

/// Parses a raw Markdown AI response into an [`AssistResponse`] with separated prose
/// explanation, extracted code replacement block, and unified [`DiffLine`] preview.
#[must_use]
pub fn parse_assist_response(
    request_id: u64,
    action: CodeActionKind,
    original: Option<&str>,
    raw: &str,
) -> AssistResponse {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    let (explanation, proposed_code) = split_primary_code_block(&normalized);

    let diff_lines = match (original, proposed_code.as_deref()) {
        (Some(orig), Some(prop)) => compute_simple_diff(orig, prop),
        (None, Some(prop)) => prop
            .lines()
            .map(|l| DiffLine::Added(l.to_string()))
            .collect(),
        _ => Vec::new(),
    };

    AssistResponse {
        request_id,
        action,
        raw_markdown: normalized,
        explanation,
        proposed_code,
        diff_lines,
    }
}

/// Computes a clean, minimal line-level unified diff between `original` and `proposed`.
///
/// Uses exact Longest Common Subsequence (LCS) when `orig_lines * prop_lines <= 250_000`,
/// falling back gracefully to common-prefix/suffix diffing on very large blocks to keep RAM
/// strictly bounded.
#[must_use]
pub fn compute_simple_diff(original: &str, proposed: &str) -> Vec<DiffLine> {
    let orig_lines: Vec<&str> = original.lines().collect();
    let prop_lines: Vec<&str> = proposed.lines().collect();

    if orig_lines.is_empty() && prop_lines.is_empty() {
        return Vec::new();
    }

    // Trim shared prefix and suffix first to shrink the DP table on real edits.
    let mut prefix = 0usize;
    let min_len = orig_lines.len().min(prop_lines.len());
    while prefix < min_len && orig_lines[prefix] == prop_lines[prefix] {
        prefix += 1;
    }

    let mut suffix = 0usize;
    while suffix < (min_len - prefix)
        && orig_lines[orig_lines.len() - 1 - suffix] == prop_lines[prop_lines.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let mid_orig = &orig_lines[prefix..orig_lines.len() - suffix];
    let mid_prop = &prop_lines[prefix..prop_lines.len() - suffix];

    let mut out = Vec::with_capacity(orig_lines.len().max(prop_lines.len()));
    for &line in &orig_lines[..prefix] {
        out.push(DiffLine::Context(line.to_string()));
    }

    if mid_orig.len().saturating_mul(mid_prop.len()) <= MAX_LCS_CELLS {
        append_lcs_diff(mid_orig, mid_prop, &mut out);
    } else {
        for &line in mid_orig {
            out.push(DiffLine::Removed(line.to_string()));
        }
        for &line in mid_prop {
            out.push(DiffLine::Added(line.to_string()));
        }
    }

    for &line in &orig_lines[orig_lines.len() - suffix..] {
        out.push(DiffLine::Context(line.to_string()));
    }

    out
}

fn append_lcs_diff(a: &[&str], b: &[&str], out: &mut Vec<DiffLine>) {
    let m = a.len();
    let n = b.len();
    if m == 0 {
        for &line in b {
            out.push(DiffLine::Added(line.to_string()));
        }
        return;
    }
    if n == 0 {
        for &line in a {
            out.push(DiffLine::Removed(line.to_string()));
        }
        return;
    }

    let cols = n + 1;
    let mut dp = vec![0_u32; (m + 1) * cols];
    for i in (0..m).rev() {
        for j in (0..n).rev() {
            dp[i * cols + j] = if a[i] == b[j] {
                dp[(i + 1) * cols + (j + 1)] + 1
            } else {
                dp[(i + 1) * cols + j].max(dp[i * cols + (j + 1)])
            };
        }
    }

    let mut i = 0usize;
    let mut j = 0usize;
    while i < m && j < n {
        if a[i] == b[j] {
            out.push(DiffLine::Context(a[i].to_string()));
            i += 1;
            j += 1;
        } else if dp[(i + 1) * cols + j] >= dp[i * cols + (j + 1)] {
            out.push(DiffLine::Removed(a[i].to_string()));
            i += 1;
        } else {
            out.push(DiffLine::Added(b[j].to_string()));
            j += 1;
        }
    }
    while i < m {
        out.push(DiffLine::Removed(a[i].to_string()));
        i += 1;
    }
    while j < n {
        out.push(DiffLine::Added(b[j].to_string()));
        j += 1;
    }
}

fn split_primary_code_block(markdown: &str) -> (String, Option<String>) {
    let mut prose_lines: Vec<&str> = Vec::new();
    let mut code_lines: Vec<&str> = Vec::new();
    let mut in_primary_fence = false;
    let mut captured_primary = false;
    let mut fence_marker: Option<&str> = None;

    for line in markdown.lines() {
        let trimmed = line.trim_start();
        if !in_primary_fence && !captured_primary {
            if let Some(marker) = opening_fence_marker(trimmed) {
                in_primary_fence = true;
                fence_marker = Some(marker);
                continue;
            }
            prose_lines.push(line);
        } else if in_primary_fence {
            if let Some(marker) = fence_marker {
                if is_closing_fence(trimmed, marker) {
                    in_primary_fence = false;
                    captured_primary = true;
                    continue;
                }
            }
            code_lines.push(line);
        } else {
            prose_lines.push(line);
        }
    }

    let explanation = prose_lines.join("\n").trim().to_string();
    let code = if captured_primary || in_primary_fence {
        Some(code_lines.join("\n"))
    } else {
        None
    };
    (explanation, code)
}

fn opening_fence_marker(trimmed: &str) -> Option<&'static str> {
    if trimmed.starts_with("````") {
        Some("````")
    } else if trimmed.starts_with("```") {
        Some("```")
    } else if trimmed.starts_with("~~~") {
        Some("~~~")
    } else {
        None
    }
}

fn is_closing_fence(trimmed: &str, marker: &str) -> bool {
    trimmed.starts_with(marker) && trimmed[marker.len()..].trim().is_empty()
}

fn clean_inline_completion(raw: &str) -> String {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    let candidate = extract_primary_code_block(&normalized).unwrap_or(normalized);
    // Preserve leading indentation/spaces on the first line, strip only trailing blank newlines.
    let trimmed_end = candidate.trim_end_matches(['\n', '\r']);
    if trimmed_end.trim().is_empty() {
        String::new()
    } else {
        trimmed_end.to_string()
    }
}

fn head_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

fn tail_chars(text: &str, max_chars: usize) -> String {
    let total = text.chars().count();
    if total <= max_chars {
        text.to_string()
    } else {
        text.chars().skip(total - max_chars).collect()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;
    use crate::skills::{parse_skill_markdown, SkillScope};

    #[test]
    fn codex_exec_args_pass_safe_mode() {
        let args = CODEX_ARGS.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        crate::compliance::validate_no_credential_access_or_spoofing(
            OfficialProvider::Codex.default_safe_auth(),
            &args,
            &BTreeMap::new(),
        )
        .unwrap();
    }

    #[test]
    fn codex_requires_complete_successful_turn() {
        let data = br#"{"type":"item.completed","item":{"type":"agent_message","text":"draft"}}
{"type":"item.completed","item":{"type":"agent_message","text":"final"}}
{"type":"turn.completed"}"#;
        assert_eq!(codex_response(data, true).unwrap(), "final");
        assert!(codex_response(data, false).is_err());
        assert!(codex_response(&data[..data.len() - 25], true).is_err());
        assert!(codex_response(
            br#"{"type":"turn.failed","error":{"message":"rate limit"}}"#,
            false
        )
        .unwrap_err()
        .to_string()
        .contains("rate limit"));
    }

    #[tokio::test]
    #[ignore = "uses a signed-in Codex CLI and consumes one request"]
    async fn live_codex_go_selection() {
        let engine = CodeAssistEngine::for_provider(
            OfficialProvider::Codex,
            std::env::current_dir().unwrap(),
            Arc::new(ComplianceGuard::load_default().unwrap()),
        );
        let instruction =
            "ให้มัน log port ตอนรันด้วย ใช้ fmt.Println ตอบเป็นโค้ด Go ใน fenced code block".to_owned();
        let result = engine
            .run_action(
                AssistRequest {
                    id: 1,
                    action: CodeActionKind::Custom(instruction.clone()),
                    instruction,
                    context: CodeContext {
                        language: "go".into(),
                        selected_text: Some(
                            "func main() { r := gin.Default(); r.Run(\":8080\") }".into(),
                        ),
                        ..Default::default()
                    },
                    skills: vec![],
                },
                None,
            )
            .await
            .unwrap();
        let code = result.proposed_code.unwrap();
        assert!(code.contains("Println") && code.contains("8080"));
        assert!(!result.diff_lines.is_empty());
    }

    struct MockAssistExecutor {
        chunks: Vec<String>,
        delay_ms: u64,
        cancelled: Arc<AtomicBool>,
    }

    impl AssistExecutor for MockAssistExecutor {
        fn run_prompt<'a>(
            &'a self,
            _prompt: &'a str,
            chunk_tx: Option<mpsc::Sender<String>>,
        ) -> BoxFuture<'a, Result<String, AgentsError>> {
            let chunks = self.chunks.clone();
            let delay_ms = self.delay_ms;
            Box::pin(async move {
                let mut full = String::new();
                for chunk in chunks {
                    if delay_ms > 0 {
                        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    }
                    full.push_str(&chunk);
                    if let Some(tx) = &chunk_tx {
                        let _ = tx.send(chunk).await;
                    }
                }
                Ok(full)
            })
        }

        fn cancel(&self) {
            self.cancelled.store(true, Ordering::SeqCst);
        }
    }

    fn sample_context() -> CodeContext {
        CodeContext {
            file_path: Some(PathBuf::from("src/math.rs")),
            language: "rust".to_string(),
            cursor_line: 3,
            cursor_col: 4,
            selection_range: Some((1, 3)),
            selected_text: Some("fn add(a: i32, b: i32) -> i32 {\n    a - b\n}".to_string()),
            prefix_context: "// math helpers".to_string(),
            suffix_context: "// end".to_string(),
        }
    }

    #[test]
    fn builds_prompts_extracts_code_blocks_and_computes_minimal_lcs_diff() {
        let skill = parse_skill_markdown(
            "---\nname: rust-style\ndescription: Idiomatic Rust rules\n---\nPrefer checked arithmetic.",
            "rust-style",
            SkillScope::Workspace,
            ".agents/skills".to_string(),
            PathBuf::from("/ws/.agents/skills/rust-style/SKILL.md"),
        )
        .expect("skill");

        let req = AssistRequest {
            id: 7,
            action: CodeActionKind::Fix,
            instruction: "Fix the subtraction typo".to_string(),
            context: sample_context(),
            skills: vec![skill],
        };
        let prompt = build_code_action_prompt(&req);
        assert!(prompt.contains("Action: Fix"));
        assert!(prompt.contains("src/math.rs"));
        assert!(prompt.contains("<skill name=\"rust-style\""));
        assert!(prompt.contains("Fix the subtraction typo"));

        let raw = "Fixed the operator from `-` to `+`.\n\n```rust\nfn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n```\n\nAll tests should pass now.";
        let parsed = parse_assist_response(
            7,
            CodeActionKind::Fix,
            req.context.selected_text.as_deref(),
            raw,
        );
        assert_eq!(
            parsed.proposed_code.as_deref(),
            Some("fn add(a: i32, b: i32) -> i32 {\n    a + b\n}")
        );
        assert!(parsed.explanation.contains("Fixed the operator"));
        assert!(parsed.explanation.contains("All tests should pass now."));
        assert_eq!(
            parsed.diff_lines,
            vec![
                DiffLine::Context("fn add(a: i32, b: i32) -> i32 {".to_string()),
                DiffLine::Removed("    a - b".to_string()),
                DiffLine::Added("    a + b".to_string()),
                DiffLine::Context("}".to_string()),
            ]
        );
    }

    #[tokio::test]
    async fn streams_chunks_and_completes_code_action_and_inline_completion() {
        let cancelled = Arc::new(AtomicBool::new(false));
        let exec = Arc::new(MockAssistExecutor {
            chunks: vec![
                "Here is the fix:\n```rust\n".to_string(),
                "fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n```".to_string(),
            ],
            delay_ms: 0,
            cancelled: Arc::clone(&cancelled),
        });
        let engine = CodeAssistEngine::with_executor(exec, OfficialProvider::Agy);

        let (tx, mut rx) = mpsc::channel(32);
        let req = AssistRequest {
            id: 42,
            action: CodeActionKind::Fix,
            instruction: String::new(),
            context: sample_context(),
            skills: Vec::new(),
        };

        let resp = engine
            .run_action(req, Some(&tx))
            .await
            .expect("action completes");
        assert_eq!(resp.request_id, 42);
        assert!(resp
            .proposed_code
            .as_deref()
            .is_some_and(|c| c.contains("a + b")));

        let mut saw_started = false;
        let mut chunk_count = 0usize;
        let mut saw_completed = false;
        drop(tx);
        while let Some(evt) = rx.recv().await {
            match evt {
                AssistEvent::Started { request_id: 42, .. } => saw_started = true,
                AssistEvent::Chunk { request_id: 42, .. } => chunk_count += 1,
                AssistEvent::Completed(r) if r.request_id == 42 => saw_completed = true,
                _ => {}
            }
        }
        assert!(saw_started);
        assert_eq!(chunk_count, 2);
        assert!(saw_completed);

        // Inline completion strips markdown fences cleanly.
        let inline_exec = Arc::new(MockAssistExecutor {
            chunks: vec!["```rust\n    a + b\n```".to_string()],
            delay_ms: 0,
            cancelled,
        });
        let inline_engine = CodeAssistEngine::with_executor(inline_exec, OfficialProvider::Agy);
        let sug = inline_engine
            .request_inline_completion(InlineCompletionRequest {
                id: 99,
                context: sample_context(),
            })
            .await
            .expect("inline succeeds")
            .expect("suggestion present");
        assert_eq!(sug.request_id, 99);
        assert_eq!(sug.insert_text, "    a + b");
    }

    #[tokio::test]
    async fn cancels_in_flight_code_action_cleanly() {
        let cancelled = Arc::new(AtomicBool::new(false));
        let exec = Arc::new(MockAssistExecutor {
            chunks: vec!["slow".to_string(), "chunk".to_string()],
            delay_ms: 250,
            cancelled: Arc::clone(&cancelled),
        });
        let engine = Arc::new(CodeAssistEngine::with_executor(exec, OfficialProvider::Agy));
        let (tx, mut rx) = mpsc::channel(16);

        let engine_cancel = Arc::clone(&engine);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            engine_cancel.cancel_current();
        });

        let err = engine
            .run_action(
                AssistRequest {
                    id: 11,
                    action: CodeActionKind::Explain,
                    instruction: String::new(),
                    context: sample_context(),
                    skills: Vec::new(),
                },
                Some(&tx),
            )
            .await
            .expect_err("should cancel");
        assert!(matches!(err, AgentsError::StoppedAll));
        assert!(cancelled.load(Ordering::SeqCst));

        drop(tx);
        let mut saw_cancelled = false;
        while let Some(evt) = rx.recv().await {
            if matches!(evt, AssistEvent::Cancelled { request_id: 11 }) {
                saw_cancelled = true;
            }
        }
        assert!(saw_cancelled);
    }

    struct HungAssistExecutor {
        held_sender: Mutex<Option<mpsc::Sender<String>>>,
        cancelled: Arc<AtomicBool>,
    }

    impl AssistExecutor for HungAssistExecutor {
        fn run_prompt<'a>(
            &'a self,
            _prompt: &'a str,
            chunk_tx: Option<mpsc::Sender<String>>,
        ) -> BoxFuture<'a, Result<String, AgentsError>> {
            // Hold `chunk_tx` open past the engine timeout to prove `run_action` aborts its
            // chunk forwarder rather than deadlocking on `fwd_handle.await`.
            *self.held_sender.lock().expect("lock held_sender") = chunk_tx;
            Box::pin(async move {
                tokio::time::sleep(Duration::from_secs(30)).await;
                Ok("never".to_string())
            })
        }

        fn cancel(&self) {
            self.cancelled.store(true, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn timeout_with_held_chunk_sender_aborts_without_deadlocking() {
        let cancelled = Arc::new(AtomicBool::new(false));
        let exec = Arc::new(HungAssistExecutor {
            held_sender: Mutex::new(None),
            cancelled: Arc::clone(&cancelled),
        });
        let engine = CodeAssistEngine::with_executor(exec, OfficialProvider::Agy)
            .with_timeouts(Duration::from_millis(60), Duration::from_millis(60));
        let (tx, mut rx) = mpsc::channel(16);

        let started = tokio::time::Instant::now();
        let err = tokio::time::timeout(
            Duration::from_secs(2),
            engine.run_action(
                AssistRequest {
                    id: 77,
                    action: CodeActionKind::Refactor,
                    instruction: String::new(),
                    context: sample_context(),
                    skills: Vec::new(),
                },
                Some(&tx),
            ),
        )
        .await
        .expect("timeout must not deadlock waiting on held chunk_tx")
        .expect_err("must time out");

        assert!(matches!(err, AgentsError::Timeout(_)));
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(cancelled.load(Ordering::SeqCst));

        drop(tx);
        let mut saw_failed = false;
        while let Some(evt) = rx.recv().await {
            if matches!(evt, AssistEvent::Failed { request_id: 77, .. }) {
                saw_failed = true;
            }
        }
        assert!(saw_failed);
    }
}
