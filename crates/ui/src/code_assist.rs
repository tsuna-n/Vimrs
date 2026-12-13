//! Spotlight-style floating AI Code Assist palette (`Ctrl+K`), selection quick chip,
//! and optional local-CLI inline completion fallback for Vimrs.
//!
//! # Architecture & Guarantees
//! - Runs [`CodeAssistEngine`] (powered by Safe-Mode-verified [`vimrs_agents::AcpAssistExecutor`] and
//!   [`preferred_assist_provider`]) on a lazy background `tokio` runtime communicating over
//!   bounded `mpsc` channels so the `egui` UI thread never blocks.
//! - **0% idle CPU**: background runtime is created lazily on first request, and repaints
//!   are requested **only** while an assist or inline completion request is actively running.
//! - Uses [`AiPalette`] and vector icons from [`crate::icons`] exclusively (zero emoji) so
//!   the palette looks native in both `macos-dark` and `macos-light`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use egui::{
    Align, Color32, CornerRadius, FontId, Key, Layout, Margin, Modifiers, Order, Pos2, Rect,
    RichText, Sense, Stroke, StrokeKind, Vec2,
};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use vimrs::config::{SecurityPolicy, Theme};
use vimrs::Editor;
use vimrs_agents::{
    preferred_assist_provider, probe_installed_providers_verified, render_skill_injection,
    truncate_with_head_tail_summary, AssistEvent, AssistRequest, AssistResponse, CodeActionKind,
    CodeAssistEngine, CodeContext, ComplianceGuard, DetectedProvider, DiffLine,
    InlineCompletionRequest, InlineCompletionResult, OfficialProvider, PolicyTable,
    ProviderReadiness, Skill, SkillDiscoveryReport, SkillRegistry, MAX_ACTIVE_TURN_BYTES,
};
use vimrs_core::{Buffer, Position, Range};

use crate::grid::snap_rect_to_pixels;
use crate::icons::{
    paint_ai_team_icon, paint_check_icon, paint_close_icon, paint_copy_icon, paint_insert_icon,
    paint_refresh_icon, paint_send_icon, paint_skill_icon, paint_sparkle_icon, paint_stop_icon,
};
use crate::markdown::{render_diff_block, render_markdown, DiffViewLine, MarkdownAction};
use crate::ui_theme::{
    blend_color, elevated_frame, icon_button, keycap_chip, pill_badge, removable_pill, status_dot,
    truncate_text_to_width, with_alpha, AiPalette,
};
use crate::worker_pool::UiWorkerPool;

/// Maximum UTF-8 bytes materialized for a single visual selection snapshot (32 KiB).
const MAX_SELECTED_CONTEXT_BYTES: usize = 32 * 1024;

/// Bounded capacity for asynchronous provider & skill discovery updates.
const DISCOVERY_CHANNEL_CAP: usize = 8;

#[derive(Debug)]
enum DiscoveryUpdate {
    Skills(SkillRegistry),
    Providers(Vec<DetectedProvider>),
}

/// Maximum surrounding lines included before or after the cursor/selection in [`CodeContext`].
const MAX_CONTEXT_LINES: usize = 40;

/// Maximum UTF-8 characters kept in `prefix_context` or `suffix_context`.
const MAX_CONTEXT_CHARS: usize = 4_000;

/// Default floating palette width in logical pixels.
const PALETTE_MAX_WIDTH: f32 = 540.0;

/// Minimum floating palette width in logical pixels (fits narrow split panes without clipping).
const PALETTE_MIN_WIDTH: f32 = 220.0;

/// Maximum floating palette height in logical pixels.
const PALETTE_MAX_HEIGHT: f32 = 440.0;

/// Bounded capacity for streaming [`AssistEvent`] updates from the background engine.
const ASSIST_EVENT_CHANNEL_CAP: usize = 128;

/// Bounded capacity for local-CLI inline completion fallback results.
const INLINE_RESULT_CHANNEL_CAP: usize = 8;

/// Quick actions bound to keys `1`–`6` in the `Ctrl+K` Code Assist palette.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct QuickActionEntry {
    key_label: &'static str,
    key: Key,
    label: &'static str,
    kind: QuickActionVariant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QuickActionVariant {
    Explain,
    Fix,
    Refactor,
    Generate,
    Docs,
    Tests,
}

impl QuickActionVariant {
    const fn to_code_action(self) -> CodeActionKind {
        match self {
            Self::Explain => CodeActionKind::Explain,
            Self::Fix => CodeActionKind::Fix,
            Self::Refactor => CodeActionKind::Refactor,
            Self::Generate => CodeActionKind::Generate,
            Self::Docs => CodeActionKind::AddDocs,
            Self::Tests => CodeActionKind::WriteTests,
        }
    }
}

const QUICK_ACTIONS: [QuickActionEntry; 6] = [
    QuickActionEntry {
        key_label: "1",
        key: Key::Num1,
        label: "Explain",
        kind: QuickActionVariant::Explain,
    },
    QuickActionEntry {
        key_label: "2",
        key: Key::Num2,
        label: "Fix",
        kind: QuickActionVariant::Fix,
    },
    QuickActionEntry {
        key_label: "3",
        key: Key::Num3,
        label: "Refactor",
        kind: QuickActionVariant::Refactor,
    },
    QuickActionEntry {
        key_label: "4",
        key: Key::Num4,
        label: "Generate",
        kind: QuickActionVariant::Generate,
    },
    QuickActionEntry {
        key_label: "5",
        key: Key::Num5,
        label: "Docs",
        kind: QuickActionVariant::Docs,
    },
    QuickActionEntry {
        key_label: "6",
        key: Key::Num6,
        label: "Tests",
        kind: QuickActionVariant::Tests,
    },
];

/// Action returned by [`CodeAssistController::show`] for the editor host (`VimrsApp`) to apply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CodeAssistAction {
    /// Atomically replace `range` in the active buffer via [`Editor::replace_range`]
    /// (single `Ctrl+Z` / `u` undo step).
    ApplyReplace {
        /// Half-open buffer [`Range`] to replace.
        range: Range,
        /// Replacement code text.
        text: String,
    },
    /// Atomically insert `text` below 0-based `line` via [`Editor::insert_below_line`].
    InsertBelow {
        /// 0-based anchor line index.
        line: usize,
        /// Code text to insert on the lines following `line`.
        text: String,
    },
    /// Copy text (code block or Markdown explanation) to the system clipboard.
    Copy(String),
    /// Escalate the active code context and prompt/response summary into the AI Team panel.
    SendToAiTeam(CodeContext, String),
}

/// Internal lifecycle state of the floating Code Assist palette.
#[derive(Clone, Debug)]
enum PaletteState {
    Idle,
    Running {
        request_id: u64,
        action: CodeActionKind,
        provider: OfficialProvider,
        streamed_text: String,
    },
    Completed {
        response: AssistResponse,
        show_markdown: bool,
    },
    Error {
        message: String,
    },
}

/// Last submitted request metadata used to power the one-click `Retry` button.
#[derive(Clone, Debug)]
struct LastSubmission {
    action: CodeActionKind,
    instruction: String,
}

/// Snapshot of a pending local-CLI inline completion result sent back from the worker runtime.
#[derive(Clone, Debug)]
struct InlineOutcome {
    request_id: u64,
    result: Option<InlineCompletionResult>,
}

/// Controller for the Spotlight-style `Ctrl+K` AI Code Assist palette and optional local-CLI
/// inline completion fallback.
pub struct CodeAssistController {
    open: bool,
    anchor: Pos2,
    context: CodeContext,
    replace_range: Option<Range>,
    prompt: String,
    focus_prompt_next_frame: bool,
    state: PaletteState,
    last_submission: Option<LastSubmission>,

    workspace_root: Option<PathBuf>,
    security_policy: SecurityPolicy,
    compliance: Option<Arc<ComplianceGuard>>,
    detected_providers: Vec<DetectedProvider>,
    selected_provider: Option<OfficialProvider>,
    skills: SkillRegistry,
    attached_skills: Vec<Skill>,
    skill_picker_open: bool,
    skill_filter: String,

    next_request_id: u64,
    worker_pool: Option<Arc<UiWorkerPool>>,
    engine: Option<Arc<CodeAssistEngine>>,
    engine_provider: Option<OfficialProvider>,
    custom_engine: bool,

    action_rx: Option<mpsc::Receiver<AssistEvent>>,
    action_task: Option<JoinHandle<()>>,

    inline_request_id: Option<u64>,
    inline_rx: Option<mpsc::Receiver<InlineOutcome>>,
    inline_task: Option<JoinHandle<()>>,
    inline_ready: Option<InlineCompletionResult>,

    discovery_tx: mpsc::Sender<DiscoveryUpdate>,
    discovery_rx: mpsc::Receiver<DiscoveryUpdate>,
    discovery_dirty: bool,
}

impl Drop for CodeAssistController {
    fn drop(&mut self) {
        if let Some(task) = self.action_task.take() {
            task.abort();
        }
        if let Some(task) = self.inline_task.take() {
            task.abort();
        }
    }
}

impl std::fmt::Debug for CodeAssistController {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CodeAssistController")
            .field("open", &self.open)
            .field("selected_provider", &self.selected_provider)
            .field("skills_count", &self.skills.len())
            .field("attached_skills", &self.attached_skills.len())
            .finish_non_exhaustive()
    }
}

impl Default for CodeAssistController {
    fn default() -> Self {
        Self::new(None)
    }
}

impl CodeAssistController {
    /// Creates a new [`CodeAssistController`], probing installed Safe-Mode-compliant CLIs
    /// on `PATH` and discovering local skills (fast filesystem scan; zero subprocesses spawned).
    #[must_use]
    pub fn new(workspace_root: Option<PathBuf>) -> Self {
        let compliance = build_default_compliance_guard();
        Self::new_inner(workspace_root, compliance)
    }

    /// Creates a new [`CodeAssistController`] sharing an existing [`ComplianceGuard`] (so
    /// `RateGuard` budgets and pause state are enforced globally across AI Team & Code Assist).
    #[must_use]
    pub fn with_compliance(
        workspace_root: Option<PathBuf>,
        compliance: Arc<ComplianceGuard>,
    ) -> Self {
        Self::new_inner(workspace_root, Some(compliance))
    }

    fn new_inner(
        workspace_root: Option<PathBuf>,
        compliance: Option<Arc<ComplianceGuard>>,
    ) -> Self {
        let (discovery_tx, discovery_rx) = mpsc::channel(DISCOVERY_CHANNEL_CAP);

        Self {
            open: false,
            anchor: Pos2::new(120.0, 120.0),
            context: CodeContext::default(),
            replace_range: None,
            prompt: String::new(),
            focus_prompt_next_frame: false,
            state: PaletteState::Idle,
            last_submission: None,
            workspace_root,
            security_policy: SecurityPolicy::default(),
            compliance,
            detected_providers: Vec::new(),
            selected_provider: None,
            skills: SkillRegistry::from_report(SkillDiscoveryReport::default()),
            attached_skills: Vec::new(),
            skill_picker_open: false,
            skill_filter: String::new(),
            next_request_id: 1,
            worker_pool: None,
            engine: None,
            engine_provider: None,
            custom_engine: false,
            action_rx: None,
            action_task: None,
            inline_request_id: None,
            inline_rx: None,
            inline_task: None,
            inline_ready: None,
            discovery_tx,
            discovery_rx,
            discovery_dirty: false,
        }
    }

    /// Attaches the shared [`UiWorkerPool`] so Code Assist inference, verified CLI probing,
    /// and local skill discovery run asynchronously off the UI thread.
    pub fn set_worker_pool(&mut self, pool: Arc<UiWorkerPool>) {
        self.worker_pool = Some(pool);
        self.spawn_skill_discovery(None);
        self.spawn_provider_probe(None);
    }

    /// Updates the active [`SecurityPolicy`] enforced on all Code Assist and inline completion
    /// requests (blocking sensitive files and redacting outgoing secrets).
    pub fn set_security_policy(&mut self, workspace_root: Option<PathBuf>, policy: SecurityPolicy) {
        if workspace_root.is_some() {
            self.workspace_root = workspace_root;
        }
        self.security_policy = policy;
    }

    /// Replaces the [`ComplianceGuard`] used by Code Assist (for sharing global `RateGuard`
    /// budgets with `AiTeamController`) and schedules background provider probing.
    pub fn set_compliance(&mut self, compliance: Arc<ComplianceGuard>) {
        self.compliance = Some(compliance);
        self.spawn_provider_probe(None);
        if !self.custom_engine {
            self.cancel_action();
            self.cancel_inline();
            self.engine = None;
            self.engine_provider = None;
        }
    }

    /// Creates a [`CodeAssistController`] backed by an injectable [`CodeAssistEngine`] and
    /// explicit [`SkillRegistry`] (ideal for deterministic tests and custom bridges).
    #[must_use]
    pub fn with_engine(engine: Arc<CodeAssistEngine>, skills: SkillRegistry) -> Self {
        let provider = engine.provider();
        let (discovery_tx, discovery_rx) = mpsc::channel(DISCOVERY_CHANNEL_CAP);
        Self {
            open: false,
            anchor: Pos2::new(120.0, 120.0),
            context: CodeContext::default(),
            replace_range: None,
            prompt: String::new(),
            focus_prompt_next_frame: false,
            state: PaletteState::Idle,
            last_submission: None,
            workspace_root: None,
            security_policy: SecurityPolicy::default(),
            compliance: None,
            detected_providers: Vec::new(),
            selected_provider: Some(provider),
            skills,
            attached_skills: Vec::new(),
            skill_picker_open: false,
            skill_filter: String::new(),
            next_request_id: 1,
            worker_pool: None,
            engine: Some(engine),
            engine_provider: Some(provider),
            custom_engine: true,
            action_rx: None,
            action_task: None,
            inline_request_id: None,
            inline_rx: None,
            inline_task: None,
            inline_ready: None,
            discovery_tx,
            discovery_rx,
            discovery_dirty: false,
        }
    }

    /// Opens the floating Code Assist palette anchored near `anchor` with `ctx`.
    pub fn open(&mut self, ctx: CodeContext, anchor: Pos2) {
        let derived = fallback_range_from_context(&ctx);
        self.open_with_range(ctx, derived, anchor);
    }

    /// Opens the floating Code Assist palette with an explicit half-open editor [`Range`]
    /// for atomic [`CodeAssistAction::ApplyReplace`] edits.
    pub fn open_with_range(
        &mut self,
        ctx: CodeContext,
        replace_range: Option<Range>,
        anchor: Pos2,
    ) {
        self.cancel_action();
        self.context = ctx;
        self.replace_range = replace_range;
        self.anchor = anchor;
        self.prompt.clear();
        self.skill_picker_open = false;
        self.skill_filter.clear();
        self.state = PaletteState::Idle;
        self.last_submission = None;
        self.focus_prompt_next_frame = true;
        self.open = true;
    }

    /// Captures the active buffer, cursor, selection, and bounded context from `editor`
    /// and opens the Code Assist palette anchored near `anchor`.
    pub fn open_from_editor(&mut self, editor: &Editor, anchor: Pos2) {
        let (ctx, range) = capture_editor_context(editor);
        self.open_with_range(ctx, range, anchor);
    }

    /// Closes the palette and immediately cancels any in-flight code action request.
    pub fn close(&mut self) {
        self.cancel_action();
        self.open = false;
        self.skill_picker_open = false;
        self.state = PaletteState::Idle;
    }

    /// Returns `true` while the `Ctrl+K` floating palette is visible.
    #[must_use]
    pub const fn is_open(&self) -> bool {
        self.open
    }

    /// Returns `true` when the palette should capture keyboard input before the editor.
    #[must_use]
    pub const fn captures_keyboard(&self) -> bool {
        self.open
    }

    /// Returns `true` if either a code action or an inline completion request is currently
    /// running in the background.
    #[must_use]
    pub fn is_busy(&self) -> bool {
        matches!(self.state, PaletteState::Running { .. }) || self.inline_request_id.is_some()
    }

    /// Returns `true` while a local-CLI inline completion request is in flight.
    #[must_use]
    pub const fn is_inline_thinking(&self) -> bool {
        self.inline_request_id.is_some()
    }

    /// Returns the currently selected official CLI provider, if any is available.
    #[must_use]
    pub const fn active_provider(&self) -> Option<OfficialProvider> {
        self.selected_provider
    }

    /// Returns all probed providers discovered at startup or after [`Self::refresh_providers`].
    #[must_use]
    pub fn detected_providers(&self) -> &[DetectedProvider] {
        &self.detected_providers
    }

    /// Returns binary names of all installed, Safe-Mode-allowed providers.
    #[must_use]
    pub fn ready_provider_names(&self) -> Vec<String> {
        self.detected_providers
            .iter()
            .filter(|d| d.is_ready_for_orchestration())
            .map(|d| d.provider.binary_name().to_owned())
            .collect()
    }

    /// Overrides the preferred local CLI provider (`None` restores automatic priority selection).
    pub fn set_preferred_provider(&mut self, provider: Option<OfficialProvider>) {
        let resolved = provider.or_else(|| preferred_assist_provider(&self.detected_providers));
        if self.selected_provider != resolved {
            self.selected_provider = resolved;
            if !self.custom_engine {
                self.cancel_action();
                self.cancel_inline();
                self.engine = None;
                self.engine_provider = None;
            }
        }
    }

    /// Sets the preferred provider by binary name (`"agy"`, `"codex"`, `"opencode"`, `"claude"`),
    /// or `None` / `"auto"` to use automatic priority detection.
    pub fn set_preferred_provider_name(&mut self, name: Option<&str>) {
        let parsed = name.and_then(|raw| match raw.trim().to_ascii_lowercase().as_str() {
            "agy" => Some(OfficialProvider::Agy),
            "codex" => Some(OfficialProvider::Codex),
            "claude" => Some(OfficialProvider::Claude),
            "opencode" => Some(OfficialProvider::OpenCode),
            _ => None,
        });
        self.set_preferred_provider(parsed);
    }

    /// Re-probes installed official CLI binaries asynchronously off the UI thread.
    pub fn refresh_providers(&mut self) {
        self.spawn_provider_probe(None);
    }

    /// Triggers background skill discovery on the worker pool and returns the current cached
    /// skill count without blocking the UI thread.
    pub fn reload_skills(&mut self, workspace_root: Option<&Path>) -> usize {
        if let Some(root) = workspace_root {
            self.workspace_root = Some(root.to_path_buf());
        }
        self.spawn_skill_discovery(None);
        self.skills.len()
    }

    /// Drains any completed asynchronous skill/provider discovery results, returning `true` if
    /// visible provider lists or skill counts changed.
    pub fn poll_background(&mut self) -> bool {
        let mut changed = self.discovery_dirty;
        self.discovery_dirty = false;
        while let Ok(update) = self.discovery_rx.try_recv() {
            match update {
                DiscoveryUpdate::Skills(registry) => {
                    self.skills = registry;
                    self.attached_skills
                        .retain(|attached| self.skills.get(attached.name()).is_some());
                    changed = true;
                }
                DiscoveryUpdate::Providers(detected) => {
                    self.detected_providers = detected;
                    if self.selected_provider.is_none() {
                        self.selected_provider = preferred_assist_provider(&self.detected_providers);
                    }
                    changed = true;
                }
            }
        }
        changed
    }

    fn spawn_skill_discovery(&mut self, wake: Option<egui::Context>) {
        let Some(pool) = self.worker_handle() else {
            return;
        };
        let root = self.workspace_root.clone();
        let tx = self.discovery_tx.clone();
        pool.spawn_blocking_io_supervised("code-assist-skills", move || {
            let registry = SkillRegistry::discover(root.as_deref());
            let _ = tx.try_send(DiscoveryUpdate::Skills(registry));
            if let Some(ctx) = wake {
                ctx.request_repaint();
            }
        });
    }

    fn spawn_provider_probe(&mut self, wake: Option<egui::Context>) {
        let Some(compliance) = self
            .compliance
            .as_ref()
            .map(Arc::clone)
            .or_else(build_default_compliance_guard)
        else {
            return;
        };
        let Some(pool) = self.worker_handle() else {
            return;
        };
        let tx = self.discovery_tx.clone();
        pool.spawn_io_supervised("code-assist-probe", async move {
            let detected = probe_installed_providers_verified(&compliance).await;
            let _ = tx.try_send(DiscoveryUpdate::Providers(detected));
            if let Some(ctx) = wake {
                ctx.request_repaint();
            }
        });
    }

    /// Returns the number of local skills currently discovered in the registry.
    #[must_use]
    pub fn skills_count(&self) -> usize {
        self.skills.len()
    }

    /// Attaches a local skill by name (if present in the registry and not already attached).
    pub fn attach_skill_by_name(&mut self, name: &str) -> bool {
        if self
            .attached_skills
            .iter()
            .any(|s| s.name().eq_ignore_ascii_case(name))
        {
            return false;
        }
        if let Some(skill) = self.skills.get(name).cloned() {
            self.attached_skills.push(skill);
            true
        } else {
            false
        }
    }

    /// Requests a lightweight FIM-style inline completion via the local CLI provider
    /// (fallback when GitHub Copilot LSP is unavailable).
    ///
    /// Cancels any previous in-flight inline request and never blocks the UI thread. When
    /// `egui_ctx` is supplied, the worker wakes the UI immediately upon completion.
    /// Returns the assigned request ID, or `None` if no ready provider is available.
    pub fn request_inline(
        &mut self,
        ctx: CodeContext,
        egui_ctx: Option<&egui::Context>,
    ) -> Option<u64> {
        self.cancel_inline();
        let safe_ctx = ctx
            .sanitized_for_policy(self.workspace_root.as_deref(), &self.security_policy)
            .ok()?;
        let engine = self.ensure_engine()?;
        let request_id = self.next_request_id;
        self.next_request_id = self.next_request_id.saturating_add(1);
        let pool = self.worker_handle()?;

        let (tx, rx) = mpsc::channel::<InlineOutcome>(INLINE_RESULT_CHANNEL_CAP);
        let req = InlineCompletionRequest {
            id: request_id,
            context: safe_ctx,
        };
        let wake = egui_ctx.cloned();
        let handle = pool.spawn_supervised("code-assist-inline", async move {
            let result = engine.request_inline_completion(req).await.ok().flatten();
            let _ = tx.send(InlineOutcome { request_id, result }).await;
            if let Some(w) = wake {
                w.request_repaint();
            }
        });

        self.inline_request_id = Some(request_id);
        self.inline_rx = Some(rx);
        self.inline_task = Some(handle);
        self.inline_ready = None;
        Some(request_id)
    }

    /// Non-blocking poll for the latest completed local-CLI inline completion fallback result.
    pub fn poll_inline_result(&mut self) -> Option<InlineCompletionResult> {
        self.drain_inline_events();
        self.inline_ready.take()
    }

    /// Cancels any in-flight local-CLI inline completion request and clears pending results.
    pub fn cancel_inline(&mut self) {
        if let Some(task) = self.inline_task.take() {
            task.abort();
        }
        if self.inline_request_id.take().is_some() {
            if let Some(engine) = &self.engine {
                engine.cancel_current();
            }
        }
        self.inline_rx = None;
        self.inline_ready = None;
    }

    /// Polls background streaming events and renders the Spotlight-style floating palette
    /// inside `editor_rect` when open.
    ///
    /// Returns `Some(CodeAssistAction)` when the user accepts an edit, inserts code, copies
    /// output, or escalates the context to AI Team.
    pub fn show(
        &mut self,
        ctx: &egui::Context,
        theme: &Theme,
        editor_rect: Rect,
    ) -> Option<CodeAssistAction> {
        self.drain_action_events();
        self.drain_inline_events();
        if self.poll_background() {
            self.discovery_dirty = true;
        }

        if self.is_busy() {
            // Only schedule repaints while a background request is actively in flight (0% idle CPU).
            ctx.request_repaint_after(Duration::from_millis(50));
        }

        if !self.open {
            return None;
        }

        let palette = AiPalette::from_theme(theme);
        let mut emitted: Option<CodeAssistAction> = None;
        let opened_this_frame = self.focus_prompt_next_frame;

        // 1. Handle palette-level keyboard shortcuts before rendering widgets.
        let esc_pressed = ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape));
        if esc_pressed {
            if self.skill_picker_open {
                self.skill_picker_open = false;
                self.skill_filter.clear();
            } else {
                self.close();
                return None;
            }
        }

        let ctrl_enter = ctx.input_mut(|i| {
            i.consume_key(Modifiers::COMMAND, Key::Enter)
                || i.consume_key(Modifiers::CTRL, Key::Enter)
        });
        if ctrl_enter {
            if let Some(act) = self.accept_current_result() {
                self.close();
                return Some(act);
            }
        }

        // Quick-action numeric hotkeys (1-6) when idle and prompt is empty.
        let mut triggered_quick_action: Option<CodeActionKind> = None;
        if matches!(self.state, PaletteState::Idle)
            && self.prompt.is_empty()
            && !self.skill_picker_open
        {
            ctx.input_mut(|i| {
                for entry in QUICK_ACTIONS {
                    if i.consume_key(Modifiers::NONE, entry.key) {
                        i.events.retain(
                            |ev| !matches!(ev, egui::Event::Text(t) if t == entry.key_label),
                        );
                        triggered_quick_action = Some(entry.kind.to_code_action());
                        break;
                    }
                }
            });
        }

        // 2. Compute clamped floating position anchored near cursor/selection.
        let avail_w = (editor_rect.width() - 16.0).max(PALETTE_MIN_WIDTH);
        let width = PALETTE_MAX_WIDTH.min(avail_w);
        let est_height = self.estimated_palette_height(editor_rect);
        let rect = compute_palette_rect(self.anchor, editor_rect, width, est_height);

        let mut should_close = false;
        let mut submit_prompt = false;
        let mut retry_requested = false;
        let mut cancel_requested = false;
        let mut cycle_provider = false;
        let mut reload_skills_clicked = false;
        let mut remove_skill_idx: Option<usize> = None;
        let mut attach_skill_name: Option<String> = None;
        let mut toggle_markdown_view: Option<bool> = None;

        let area_resp = egui::Area::new(egui::Id::new("vimrs_code_assist_palette"))
            .order(Order::Foreground)
            .fixed_pos(rect.min)
            .constrain_to(editor_rect)
            .show(ctx, |ui| {
                ui.set_width(rect.width());
                ui.set_max_height(PALETTE_MAX_HEIGHT.min((editor_rect.height() - 16.0).max(200.0)));

                elevated_frame(&palette).show(ui, |ui| {
                    let inner_w = (rect.width() - 24.0).max(180.0);
                    ui.set_width(inner_w);
                    ui.set_max_width(inner_w);
                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 8.0);

                    // --- Header: Sparkle + Context summary + Provider + Skills + Close ---
                    let selected_det = self.selected_provider.and_then(|p| {
                        self.detected_providers.iter().find(|d| d.provider == p)
                    });
                    let warn_pill_fill = blend_color(
                        palette.elevated_bg,
                        palette.warning,
                        if palette.is_light { 0.14 } else { 0.18 },
                    );
                    let (prov_label, prov_fill, prov_fg) = match (
                        self.selected_provider,
                        selected_det.map(DetectedProvider::readiness),
                    ) {
                        (Some(p), Some(ProviderReadiness::NeedsApiKey)) => (
                            format!("{} · Needs API Key", p.binary_name()),
                            warn_pill_fill,
                            palette.warning,
                        ),
                        (Some(p), _) => (
                            p.binary_name().to_owned(),
                            palette.accent_soft,
                            palette.accent_fg,
                        ),
                        (None, _) => (String::from("No CLI"), warn_pill_fill, palette.warning),
                    };

                    ui.horizontal(|ui| {
                        let row_w = ui.available_width();
                        let (icon_rect, _) =
                            ui.allocate_exact_size(Vec2::splat(18.0), Sense::hover());
                        paint_sparkle_icon(ui.painter(), icon_rect, palette.accent);

                        let prov_pill_w = ui
                            .painter()
                            .layout_no_wrap(
                                prov_label.clone(),
                                FontId::proportional(11.0),
                                prov_fg,
                            )
                            .size()
                            .x
                            + 16.0;
                        // Reserve space for Close (24) + Skills (24) + Provider pill + gaps so
                        // `demo.rs · L1` never overlaps the provider pill on narrow palettes.
                        let right_reserved = 24.0 + 6.0 + 24.0 + 6.0 + prov_pill_w + 10.0;
                        let max_ctx_text_w = (row_w - 18.0 - 6.0 - right_reserved - 16.0).max(36.0);
                        let raw_ctx_label = format_context_header(&self.context);
                        let ctx_label = truncate_text_to_width(
                            ui.painter(),
                            &raw_ctx_label,
                            &FontId::proportional(11.0),
                            max_ctx_text_w,
                        );
                        let ctx_resp =
                            pill_badge(ui, &ctx_label, palette.pill_bg, palette.text_secondary);
                        if ctx_label != raw_ctx_label {
                            let _ = ctx_resp.on_hover_text(raw_ctx_label);
                        }

                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if icon_button(
                                ui,
                                &palette,
                                false,
                                "Close (Esc)",
                                paint_close_icon,
                            )
                            .clicked()
                            {
                                should_close = true;
                            }

                            let skill_tip = if self.skills.is_empty() {
                                "No local skills discovered".to_owned()
                            } else {
                                format!("Attach local skill ({} available)", self.skills.len())
                            };
                            if icon_button(
                                ui,
                                &palette,
                                self.skill_picker_open || !self.attached_skills.is_empty(),
                                &skill_tip,
                                paint_skill_icon,
                            )
                            .clicked()
                            {
                                self.skill_picker_open = !self.skill_picker_open;
                            }

                            // Provider badge (clickable to cycle ready providers when > 1, or
                            // re-scan PATH when no ready provider is selected).
                            let prov_resp = paint_clickable_pill(
                                ui,
                                &prov_label,
                                prov_fill,
                                prov_fg,
                                &palette,
                            );
                            if prov_resp.clicked() {
                                cycle_provider = true;
                            }
                            let ready_count = self
                                .detected_providers
                                .iter()
                                .filter(|d| d.is_ready_for_orchestration())
                                .count();
                            let prov_tip = match (self.selected_provider, selected_det) {
                                (Some(_), Some(det))
                                    if det.readiness() == ProviderReadiness::NeedsApiKey =>
                                {
                                    det.readiness_reason()
                                        .unwrap_or_else(|| det.policy_note.clone())
                                }
                                (Some(p), _) if ready_count > 1 => format!(
                                    "Provider: {} (click to switch among {} ready CLIs)",
                                    p.display_name(),
                                    ready_count
                                ),
                                (Some(p), _) => format!("Provider: {}", p.display_name()),
                                (None, _) => {
                                    let missing_keys: Vec<String> = self
                                        .detected_providers
                                        .iter()
                                        .filter(|d| d.needs_api_key())
                                        .filter_map(DetectedProvider::readiness_reason)
                                        .collect();
                                    if missing_keys.is_empty() {
                                        "No ready official CLI detected on PATH — click to re-scan (agy, codex, opencode, claude)"
                                            .to_owned()
                                    } else {
                                        format!(
                                            "{} Click to re-scan.",
                                            missing_keys.join(" ")
                                        )
                                    }
                                }
                            };
                            let _ = prov_resp.on_hover_text(prov_tip);
                        });
                    });

                    // --- Active Skill Pills + Optional Skill Picker ---
                    if !self.attached_skills.is_empty() {
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                            for (idx, skill) in self.attached_skills.iter().enumerate() {
                                let label = format!("/{}", skill.name());
                                if removable_pill(ui, &label, palette.accent, &palette) {
                                    remove_skill_idx = Some(idx);
                                }
                            }
                        });
                    }

                    if self.skill_picker_open {
                        egui::Frame::NONE
                            .fill(palette.card_bg)
                            .stroke(Stroke::new(1.0_f32, palette.border))
                            .corner_radius(CornerRadius::same(8))
                            .inner_margin(Margin::same(8))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.skill_filter)
                                            .hint_text("Filter local skills...")
                                            .desired_width((rect.width() - 96.0).max(120.0)),
                                    );
                                    if icon_button(
                                        ui,
                                        &palette,
                                        false,
                                        "Reload local skills",
                                        paint_refresh_icon,
                                    )
                                    .clicked()
                                    {
                                        reload_skills_clicked = true;
                                    }
                                });

                                let matches = self.skills.search(&self.skill_filter);
                                if matches.is_empty() {
                                    ui.label(
                                        RichText::new("No matching skills found in ~/.agents/skills or workspace.")
                                            .size(11.5)
                                            .color(palette.text_muted),
                                    );
                                } else {
                                    egui::ScrollArea::vertical()
                                        .id_salt("code_assist_skill_picker")
                                        .max_height(110.0)
                                        .show(ui, |ui| {
                                            for skill in matches.into_iter().take(12) {
                                                let already = self
                                                    .attached_skills
                                                    .iter()
                                                    .any(|s| s.name() == skill.name());
                                                let row_resp = ui.horizontal(|ui| {
                                                    let btn = paint_clickable_pill(
                                                        ui,
                                                        &format!("/{}", skill.name()),
                                                        if already {
                                                            palette.accent_soft
                                                        } else {
                                                            palette.pill_bg
                                                        },
                                                        if already {
                                                            palette.accent_fg
                                                        } else {
                                                            palette.text_primary
                                                        },
                                                        &palette,
                                                    );
                                                    let desc = truncate_single_line(
                                                        skill.description(),
                                                        54,
                                                    );
                                                    ui.label(
                                                        RichText::new(desc)
                                                            .size(11.0)
                                                            .color(palette.text_muted),
                                                    );
                                                    btn
                                                });
                                                if row_resp.inner.clicked() && !already {
                                                    attach_skill_name =
                                                        Some(skill.name().to_owned());
                                                }
                                            }
                                        });
                                }
                            });
                    }

                    // --- Quick Action Chips (1-6) ---
                    let active_action = match &self.state {
                        PaletteState::Running { action, .. } => Some(action),
                        PaletteState::Completed { response, .. } => Some(&response.action),
                        PaletteState::Idle | PaletteState::Error { .. } => None,
                    };
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(5.0, 5.0);
                        for entry in QUICK_ACTIONS {
                            let target_kind = entry.kind.to_code_action();
                            let is_active = active_action == Some(&target_kind);
                            if paint_quick_action_chip(
                                ui,
                                entry.key_label,
                                entry.label,
                                is_active,
                                &palette,
                            )
                            .clicked()
                            {
                                triggered_quick_action = Some(target_kind);
                            }
                        }
                    });

                    // --- Custom Prompt Composer ---
                    let is_running = matches!(self.state, PaletteState::Running { .. });
                    egui::Frame::NONE
                        .fill(palette.composer_bg)
                        .stroke(Stroke::new(
                            1.0_f32,
                            if is_running {
                                palette.accent
                            } else {
                                palette.border_strong
                            },
                        ))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::symmetric(10, 6))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                let input_width = (ui.available_width() - 36.0).max(120.0);
                                let resp = ui.add_sized(
                                    Vec2::new(input_width, 22.0),
                                    egui::TextEdit::singleline(&mut self.prompt)
                                        .frame(false)
                                        .hint_text(
                                            RichText::new(
                                                "Ask AI to edit or explain, or press 1–6...",
                                            )
                                            .color(palette.text_muted),
                                        ),
                                );
                                if self.focus_prompt_next_frame {
                                    resp.request_focus();
                                    self.focus_prompt_next_frame = false;
                                }
                                if resp.lost_focus()
                                    && ui.input(|i| i.key_pressed(Key::Enter))
                                    && !self.prompt.trim().is_empty()
                                {
                                    submit_prompt = true;
                                }

                                if is_running {
                                    if icon_button(
                                        ui,
                                        &palette,
                                        true,
                                        "Stop generation (Esc)",
                                        |p, r, _| paint_stop_icon(p, r, palette.danger),
                                    )
                                    .clicked()
                                    {
                                        cancel_requested = true;
                                    }
                                } else if icon_button(
                                    ui,
                                    &palette,
                                    !self.prompt.trim().is_empty(),
                                    "Run prompt (Enter)",
                                    paint_send_icon,
                                )
                                .clicked()
                                    && !self.prompt.trim().is_empty()
                                {
                                    submit_prompt = true;
                                }
                            });
                        });

                    // --- Body: Idle Hints / Running Stream / Completed Diff or Markdown / Error ---
                    match &self.state {
                        PaletteState::Idle => {
                            ui.horizontal(|ui| {
                                keycap_chip(ui, "1–6", &palette);
                                ui.label(
                                    RichText::new("Quick actions")
                                        .size(11.0)
                                        .color(palette.text_muted),
                                );
                                ui.add_space(6.0);
                                keycap_chip(ui, "Enter", &palette);
                                ui.label(
                                    RichText::new("Run")
                                        .size(11.0)
                                        .color(palette.text_muted),
                                );
                                ui.add_space(6.0);
                                keycap_chip(ui, "Esc", &palette);
                                ui.label(
                                    RichText::new("Close")
                                        .size(11.0)
                                        .color(palette.text_muted),
                                );
                            });
                        }
                        PaletteState::Running {
                            action,
                            provider,
                            streamed_text,
                            ..
                        } => {
                            ui.separator();
                            ui.horizontal(|ui| {
                                status_dot(ui, palette.accent, true);
                                let status_text = if streamed_text.is_empty() {
                                    format!(
                                        "{} · Thinking with {}...",
                                        action.label(),
                                        provider.binary_name()
                                    )
                                } else {
                                    format!(
                                        "{} · Streaming from {}...",
                                        action.label(),
                                        provider.binary_name()
                                    )
                                };
                                ui.label(
                                    RichText::new(status_text)
                                        .size(11.5)
                                        .color(palette.text_secondary),
                                );
                            });

                            if !streamed_text.is_empty() {
                                egui::ScrollArea::vertical()
                                    .id_salt("code_assist_stream_scroll")
                                    .max_height(200.0)
                                    .stick_to_bottom(true)
                                    .show(ui, |ui| {
                                        let _ = render_markdown(
                                            ui,
                                            "code_assist_stream_md",
                                            streamed_text,
                                            &palette,
                                        );
                                    });
                            }
                        }
                        PaletteState::Completed {
                            response,
                            show_markdown,
                        } => {
                            ui.separator();
                            let edit_mode = response_supports_diff_view(response);
                            let render_as_diff = edit_mode && !*show_markdown;

                            if edit_mode {
                                let (added, removed) = count_diff_stats(response);
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new(response.action.label())
                                            .size(11.5)
                                            .strong()
                                            .color(palette.text_primary),
                                    );
                                    if added > 0 {
                                        ui.label(
                                            RichText::new(format!("+{added}"))
                                                .size(11.0)
                                                .monospace()
                                                .color(palette.diff_add_fg),
                                        );
                                    }
                                    if removed > 0 {
                                        ui.label(
                                            RichText::new(format!("-{removed}"))
                                                .size(11.0)
                                                .monospace()
                                                .color(palette.diff_del_fg),
                                        );
                                    }
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        let toggle_label =
                                            if render_as_diff { "Markdown" } else { "Diff" };
                                        if paint_clickable_pill(
                                            ui,
                                            toggle_label,
                                            palette.pill_bg,
                                            palette.text_secondary,
                                            &palette,
                                        )
                                        .clicked()
                                        {
                                            toggle_markdown_view = Some(!*show_markdown);
                                        }
                                    });
                                });
                            }

                            if render_as_diff {
                                if !response.explanation.trim().is_empty() {
                                    let summary =
                                        truncate_single_line(response.explanation.trim(), 120);
                                    ui.label(
                                        RichText::new(summary)
                                            .size(11.5)
                                            .color(palette.text_secondary),
                                    );
                                }
                                let owned_lines = build_diff_display_lines(response);
                                let view_lines: Vec<DiffViewLine<'_>> = owned_lines
                                    .iter()
                                    .map(|(k, t)| DiffViewLine::new(*k, t.as_str()))
                                    .collect();
                                egui::ScrollArea::vertical()
                                    .id_salt("code_assist_diff_scroll")
                                    .max_height(205.0)
                                    .show(ui, |ui| {
                                        render_diff_block(ui, &palette, &view_lines);
                                    });

                                // Edit action bar: Accept (Ctrl+Enter), Insert Below, Copy, Retry, Reject (Esc)
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                                    if paint_action_button(
                                        ui,
                                        "Accept",
                                        Some("Ctrl+Enter"),
                                        true,
                                        &palette,
                                        paint_check_icon,
                                    )
                                    .clicked()
                                    {
                                        if let Some(act) =
                                            build_accept_action(&self.context, self.replace_range, response)
                                        {
                                            emitted = Some(act);
                                            should_close = true;
                                        }
                                    }

                                    if paint_action_button(
                                        ui,
                                        "Insert Below",
                                        None,
                                        false,
                                        &palette,
                                        paint_insert_icon,
                                    )
                                    .clicked()
                                    {
                                        if let Some(code) = &response.proposed_code {
                                            emitted = Some(CodeAssistAction::InsertBelow {
                                                line: insert_below_target_line(&self.context),
                                                text: code.clone(),
                                            });
                                            should_close = true;
                                        }
                                    }

                                    if paint_action_button(
                                        ui,
                                        "Copy",
                                        None,
                                        false,
                                        &palette,
                                        paint_copy_icon,
                                    )
                                    .clicked()
                                    {
                                        let copy_text = response
                                            .proposed_code
                                            .clone()
                                            .unwrap_or_else(|| response.raw_markdown.clone());
                                        emitted = Some(CodeAssistAction::Copy(copy_text));
                                    }

                                    if paint_action_button(
                                        ui,
                                        "Continue in AI Team",
                                        None,
                                        false,
                                        &palette,
                                        paint_ai_team_icon,
                                    )
                                    .clicked()
                                    {
                                        let handoff = build_ai_team_handoff_prompt(
                                            response,
                                            &self.attached_skills,
                                        );
                                        emitted = Some(CodeAssistAction::SendToAiTeam(
                                            self.context.clone(),
                                            handoff,
                                        ));
                                        should_close = true;
                                    }

                                    if paint_action_button(
                                        ui,
                                        "Retry",
                                        None,
                                        false,
                                        &palette,
                                        paint_refresh_icon,
                                    )
                                    .clicked()
                                    {
                                        retry_requested = true;
                                    }

                                    if paint_action_button(
                                        ui,
                                        "Reject",
                                        Some("Esc"),
                                        false,
                                        &palette,
                                        paint_close_icon,
                                    )
                                    .clicked()
                                    {
                                        should_close = true;
                                    }
                                });
                            } else {
                                // Markdown explanation / ask / review view
                                egui::ScrollArea::vertical()
                                    .id_salt("code_assist_md_scroll")
                                    .max_height(215.0)
                                    .show(ui, |ui| {
                                        if let Some(md_act) = render_markdown(
                                            ui,
                                            "code_assist_result_md",
                                            &response.raw_markdown,
                                            &palette,
                                        ) {
                                            match md_act {
                                                MarkdownAction::Copy(code) => {
                                                    emitted = Some(CodeAssistAction::Copy(code));
                                                }
                                                MarkdownAction::InsertCode(code) => {
                                                    emitted = Some(CodeAssistAction::InsertBelow {
                                                        line: insert_below_target_line(
                                                            &self.context,
                                                        ),
                                                        text: code,
                                                    });
                                                    should_close = true;
                                                }
                                            }
                                        }
                                    });

                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                                    if paint_action_button(
                                        ui,
                                        "Continue in AI Team",
                                        None,
                                        true,
                                        &palette,
                                        paint_ai_team_icon,
                                    )
                                    .clicked()
                                    {
                                        let handoff = build_ai_team_handoff_prompt(
                                            response,
                                            &self.attached_skills,
                                        );
                                        emitted = Some(CodeAssistAction::SendToAiTeam(
                                            self.context.clone(),
                                            handoff,
                                        ));
                                        should_close = true;
                                    }

                                    if paint_action_button(
                                        ui,
                                        "Copy",
                                        None,
                                        false,
                                        &palette,
                                        paint_copy_icon,
                                    )
                                    .clicked()
                                    {
                                        emitted = Some(CodeAssistAction::Copy(
                                            response.raw_markdown.clone(),
                                        ));
                                    }

                                    if paint_action_button(
                                        ui,
                                        "Continue in AI Team",
                                        None,
                                        false,
                                        &palette,
                                        paint_ai_team_icon,
                                    )
                                    .clicked()
                                    {
                                        let handoff = build_ai_team_handoff_prompt(
                                            response,
                                            &self.attached_skills,
                                        );
                                        emitted = Some(CodeAssistAction::SendToAiTeam(
                                            self.context.clone(),
                                            handoff,
                                        ));
                                        should_close = true;
                                    }

                                    if paint_action_button(
                                        ui,
                                        "Retry",
                                        None,
                                        false,
                                        &palette,
                                        paint_refresh_icon,
                                    )
                                    .clicked()
                                    {
                                        retry_requested = true;
                                    }

                                    if paint_action_button(
                                        ui,
                                        "Close",
                                        Some("Esc"),
                                        false,
                                        &palette,
                                        paint_close_icon,
                                    )
                                    .clicked()
                                    {
                                        should_close = true;
                                    }
                                });
                            }
                        }
                        PaletteState::Error { message } => {
                            ui.separator();
                            egui::Frame::NONE
                                .fill(with_alpha(
                                    palette.danger,
                                    if palette.is_light { 0x16 } else { 0x24 },
                                ))
                                .stroke(Stroke::new(1.0_f32, with_alpha(palette.danger, 0x80)))
                                .corner_radius(CornerRadius::same(8))
                                .inner_margin(Margin::symmetric(10, 8))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new(message)
                                            .size(12.0)
                                            .color(palette.danger),
                                    );
                                });
                            ui.horizontal(|ui| {
                                if self.last_submission.is_some()
                                    && paint_action_button(
                                        ui,
                                        "Retry",
                                        None,
                                        false,
                                        &palette,
                                        paint_refresh_icon,
                                    )
                                    .clicked()
                                {
                                    retry_requested = true;
                                }
                                if paint_action_button(
                                    ui,
                                    "Close",
                                    Some("Esc"),
                                    false,
                                    &palette,
                                    paint_close_icon,
                                )
                                .clicked()
                                {
                                    should_close = true;
                                }
                            });
                        }
                    }
                });
            });

        // Dismiss on outside primary click (skipping the opening frame so clicks on the
        // statusline pill, topbar sparkle button, or selection chip never self-close).
        if !opened_this_frame && !should_close {
            let clicked_outside = ctx.input(|i| {
                i.pointer.primary_pressed()
                    && i.pointer
                        .interact_pos()
                        .is_some_and(|p| !area_resp.response.rect.contains(p))
            });
            if clicked_outside {
                should_close = true;
            }
        }

        // 3. Apply deferred UI state transitions cleanly.
        if let Some(idx) = remove_skill_idx {
            if idx < self.attached_skills.len() {
                self.attached_skills.remove(idx);
            }
        }
        if let Some(skill_name) = attach_skill_name {
            let _ = self.attach_skill_by_name(&skill_name);
            self.skill_picker_open = false;
            self.skill_filter.clear();
        }
        if reload_skills_clicked {
            let _ = self.reload_skills(None);
        }
        if cycle_provider {
            if self.selected_provider.is_none() {
                self.refresh_providers();
            } else {
                self.cycle_ready_provider();
            }
        }
        if let Some(flag) = toggle_markdown_view {
            if let PaletteState::Completed { show_markdown, .. } = &mut self.state {
                *show_markdown = flag;
            }
        }
        if cancel_requested {
            self.cancel_action();
            self.state = PaletteState::Idle;
        }
        if let Some(kind) = triggered_quick_action {
            let extra = self.prompt.trim().to_owned();
            self.start_action(kind, extra, ctx);
        } else if submit_prompt {
            let trimmed = self.prompt.trim().to_owned();
            if !trimmed.is_empty() {
                self.start_action(CodeActionKind::Custom(trimmed.clone()), trimmed, ctx);
            }
        } else if retry_requested {
            if let Some(last) = self.last_submission.clone() {
                self.start_action(last.action, last.instruction, ctx);
            }
        }
        if should_close {
            self.close();
        }

        emitted
    }

    /// Starts executing `action` with optional `instruction` on the background tokio runtime.
    pub fn start_action(
        &mut self,
        action: CodeActionKind,
        instruction: String,
        ctx: &egui::Context,
    ) {
        self.cancel_inline();
        self.cancel_action();
        self.last_submission = Some(LastSubmission {
            action: action.clone(),
            instruction: instruction.clone(),
        });

        let Some(engine) = self.ensure_engine() else {
            self.state = PaletteState::Error {
                message: "No official AI CLI found on PATH. Install agy, codex, opencode, or claude to use Code Assist.".to_owned(),
            };
            return;
        };
        let request_id = self.next_request_id;
        self.next_request_id = self.next_request_id.saturating_add(1);
        let provider = engine.provider();

        let safe_context = match self
            .context
            .sanitized_for_policy(self.workspace_root.as_deref(), &self.security_policy)
        {
            Ok(c) => c,
            Err(err) => {
                self.state = PaletteState::Error {
                    message: err.to_string(),
                };
                return;
            }
        };

        let request = AssistRequest {
            id: request_id,
            action: action.clone(),
            instruction,
            context: safe_context,
            skills: self.attached_skills.clone(),
        };

        let Some(pool) = self.worker_handle() else {
            self.state = PaletteState::Error {
                message: "Failed to initialize background async runtime for Code Assist."
                    .to_owned(),
            };
            return;
        };

        let (tx, rx) = mpsc::channel::<AssistEvent>(ASSIST_EVENT_CHANNEL_CAP);
        let egui_ctx = ctx.clone();
        let dispatcher = pool.dispatcher();
        let handle = pool.spawn_supervised("code-assist-action", async move {
            let tx_inner = tx.clone();
            let inner = dispatcher.spawn(async move {
                let _ = engine.run_action(request, Some(&tx_inner)).await;
            });
            if let Err(err) = inner.await {
                if err.is_panic() {
                    let msg = "Code Assist background task panicked safely (isolated)".to_owned();
                    dispatcher.report_failure("code-assist-action", &msg);
                    let _ = tx
                        .send(AssistEvent::Failed {
                            request_id,
                            error: msg,
                        })
                        .await;
                }
            }
            egui_ctx.request_repaint();
        });

        self.action_rx = Some(rx);
        self.action_task = Some(handle);
        self.state = PaletteState::Running {
            request_id,
            action,
            provider,
            streamed_text: String::new(),
        };
        ctx.request_repaint();
    }

    fn cancel_action(&mut self) {
        if let Some(task) = self.action_task.take() {
            task.abort();
        }
        if matches!(self.state, PaletteState::Running { .. }) {
            if let Some(engine) = &self.engine {
                engine.cancel_current();
            }
        }
        self.action_rx = None;
    }

    fn drain_action_events(&mut self) {
        let mut disconnect = false;
        let mut pending = Vec::new();
        if let Some(rx) = &mut self.action_rx {
            loop {
                match rx.try_recv() {
                    Ok(event) => pending.push(event),
                    Err(mpsc::error::TryRecvError::Empty) => break,
                    Err(mpsc::error::TryRecvError::Disconnected) => {
                        disconnect = true;
                        break;
                    }
                }
            }
        }
        for event in pending {
            self.apply_assist_event(event);
        }
        if disconnect {
            self.action_rx = None;
            self.action_task = None;
        }
    }

    fn apply_assist_event(&mut self, event: AssistEvent) {
        match event {
            AssistEvent::Started {
                request_id,
                provider,
            } => {
                if let PaletteState::Running {
                    request_id: active_id,
                    provider: active_provider,
                    ..
                } = &mut self.state
                {
                    if *active_id == request_id {
                        *active_provider = provider;
                    }
                }
            }
            AssistEvent::Chunk { request_id, delta } => {
                if let PaletteState::Running {
                    request_id: active_id,
                    streamed_text,
                    ..
                } = &mut self.state
                {
                    if *active_id == request_id {
                        streamed_text.push_str(&delta);
                        if streamed_text.len() > MAX_ACTIVE_TURN_BYTES {
                            let bounded = truncate_with_head_tail_summary(
                                streamed_text,
                                MAX_ACTIVE_TURN_BYTES,
                            )
                            .into_owned();
                            *streamed_text = bounded;
                        }
                    }
                }
            }
            AssistEvent::Completed(response) => {
                let matches_active = matches!(
                    self.state,
                    PaletteState::Running { request_id, .. } if request_id == response.request_id
                );
                if matches_active {
                    let show_markdown = !response_supports_diff_view(&response);
                    self.state = PaletteState::Completed {
                        response,
                        show_markdown,
                    };
                    self.action_rx = None;
                    self.action_task = None;
                }
            }
            AssistEvent::Failed { request_id, error } => {
                let matches_active = matches!(
                    self.state,
                    PaletteState::Running { request_id: id, .. } if id == request_id
                );
                if matches_active {
                    self.state = PaletteState::Error { message: error };
                    self.action_rx = None;
                    self.action_task = None;
                }
            }
            AssistEvent::Cancelled { request_id } => {
                let matches_active = matches!(
                    self.state,
                    PaletteState::Running { request_id: id, .. } if id == request_id
                );
                if matches_active {
                    self.state = PaletteState::Idle;
                    self.action_rx = None;
                    self.action_task = None;
                }
            }
        }
    }

    fn drain_inline_events(&mut self) {
        let mut disconnect = false;
        if let Some(rx) = &mut self.inline_rx {
            loop {
                match rx.try_recv() {
                    Ok(outcome) => {
                        if self.inline_request_id == Some(outcome.request_id) {
                            self.inline_request_id = None;
                            self.inline_ready = outcome.result;
                        }
                    }
                    Err(mpsc::error::TryRecvError::Empty) => break,
                    Err(mpsc::error::TryRecvError::Disconnected) => {
                        disconnect = true;
                        break;
                    }
                }
            }
        }
        if disconnect {
            self.inline_rx = None;
            self.inline_task = None;
            self.inline_request_id = None;
        }
    }

    fn worker_handle(&mut self) -> Option<Arc<UiWorkerPool>> {
        if let Some(pool) = &self.worker_pool {
            return Some(Arc::clone(pool));
        }
        // Fallback ONLY for standalone usage outside `VimrsApp` (e.g., isolated widget tests).
        let built = UiWorkerPool::new().ok().map(Arc::new)?;
        self.worker_pool = Some(Arc::clone(&built));
        Some(built)
    }

    fn ensure_engine(&mut self) -> Option<Arc<CodeAssistEngine>> {
        if self.custom_engine {
            return self.engine.as_ref().map(Arc::clone);
        }
        let provider = self.selected_provider?;
        if self.engine_provider != Some(provider) || self.engine.is_none() {
            let cwd = self
                .workspace_root
                .clone()
                .or_else(|| std::env::current_dir().ok())
                .unwrap_or_else(|| PathBuf::from("."));
            let compliance = self
                .compliance
                .as_ref()
                .map(Arc::clone)
                .or_else(build_default_compliance_guard)?;
            let engine = Arc::new(CodeAssistEngine::for_provider(provider, cwd, compliance));
            self.engine = Some(Arc::clone(&engine));
            self.engine_provider = Some(provider);
        }
        self.engine.as_ref().map(Arc::clone)
    }

    fn cycle_ready_provider(&mut self) {
        let ready: Vec<OfficialProvider> = self
            .detected_providers
            .iter()
            .filter(|d| d.is_ready_for_orchestration())
            .map(|d| d.provider)
            .collect();
        if ready.len() <= 1 {
            return;
        }
        let next = match self.selected_provider {
            Some(cur) => {
                let pos = ready.iter().position(|&p| p == cur).unwrap_or(0);
                ready[(pos + 1) % ready.len()]
            }
            None => ready[0],
        };
        self.set_preferred_provider(Some(next));
    }

    fn accept_current_result(&self) -> Option<CodeAssistAction> {
        if let PaletteState::Completed { response, .. } = &self.state {
            build_accept_action(&self.context, self.replace_range, response)
        } else {
            None
        }
    }

    fn estimated_palette_height(&self, editor_rect: Rect) -> f32 {
        let base: f32 = match &self.state {
            PaletteState::Idle => 148.0,
            PaletteState::Running { streamed_text, .. } => {
                if streamed_text.is_empty() {
                    195.0
                } else {
                    340.0
                }
            }
            PaletteState::Completed { .. } => 380.0,
            PaletteState::Error { .. } => 230.0,
        };
        let extra_skill: f32 = if self.skill_picker_open { 130.0 } else { 0.0 };
        (base + extra_skill).min((editor_rect.height() - 24.0).max(160.0))
    }

    #[cfg(test)]
    fn set_completed_for_test(&mut self, response: AssistResponse) {
        let show_markdown = !response_supports_diff_view(&response);
        self.state = PaletteState::Completed {
            response,
            show_markdown,
        };
    }
}

/// Captures a bounded [`CodeContext`] and optional exact half-open selection [`Range`]
/// from the active buffer and window in `editor`.
fn clamp_rope_start_char_boundary(buf: &Buffer, byte_idx: usize) -> usize {
    let rope = buf.rope();
    let len = rope.len_bytes();
    let mut idx = byte_idx.min(len);
    while idx < len && (rope.byte(idx) & 0xC0) == 0x80 {
        idx += 1;
    }
    idx
}

fn clamp_rope_end_char_boundary(buf: &Buffer, min_byte: usize, byte_idx: usize) -> usize {
    let rope = buf.rope();
    let len = rope.len_bytes();
    let mut idx = byte_idx.min(len);
    while idx > min_byte && idx < len && (rope.byte(idx) & 0xC0) == 0x80 {
        idx -= 1;
    }
    idx
}

/// Captures a bounded [`CodeContext`] and optional exact half-open selection [`Range`]
/// from the active buffer and window in `editor` without copying large selections or lines.
#[must_use]
pub fn capture_editor_context(editor: &Editor) -> (CodeContext, Option<Range>) {
    let buf = editor.active_buffer();
    let status = editor.status();
    let cursor = editor.active_window().cursor.pos;
    let total_lines = buf.len_lines();

    let (selected_text, replace_range, selection_range, prefix_anchor, suffix_anchor) =
        if let Some(range) = editor.selected_range() {
            let start_byte = buf.pos_to_byte(range.start);
            let end_byte = buf.pos_to_byte(range.end);
            let text = if end_byte <= start_byte {
                String::new()
            } else if end_byte - start_byte <= MAX_SELECTED_CONTEXT_BYTES {
                buf.rope().byte_slice(start_byte..end_byte).to_string()
            } else {
                let half = (MAX_SELECTED_CONTEXT_BYTES / 2).saturating_sub(64);
                let head_end = clamp_rope_end_char_boundary(
                    buf,
                    start_byte,
                    start_byte.saturating_add(half),
                );
                let tail_start = clamp_rope_start_char_boundary(
                    buf,
                    end_byte.saturating_sub(half),
                )
                .max(head_end);
                let head = buf.rope().byte_slice(start_byte..head_end).to_string();
                let tail = buf.rope().byte_slice(tail_start..end_byte).to_string();
                let omitted = tail_start.saturating_sub(head_end);
                format!("{head}\n... [truncated {omitted} bytes] ...\n{tail}")
            };
            let start_line = range.start.line;
            let end_line = if range.end.col_grapheme == 0 && range.end.line > range.start.line {
                range.end.line.saturating_sub(1)
            } else {
                range.end.line
            };
            (
                Some(text),
                Some(range),
                Some((start_line, end_line)),
                range.start,
                range.end,
            )
        } else {
            (None, None, None, cursor, cursor)
        };

    // Bounded byte window BEFORE materializing a String (safe against multi-MB minified lines).
    let max_window_bytes = MAX_CONTEXT_CHARS.saturating_mul(4);

    let prefix_start_line = prefix_anchor.line.saturating_sub(MAX_CONTEXT_LINES);
    let prefix_start_byte = buf.pos_to_byte(Position::new(prefix_start_line, 0));
    let prefix_end_byte = buf.pos_to_byte(prefix_anchor);
    let prefix_context = if prefix_end_byte > prefix_start_byte {
        let clamped_start = clamp_rope_start_char_boundary(
            buf,
            prefix_end_byte
                .saturating_sub(max_window_bytes)
                .max(prefix_start_byte),
        )
        .min(prefix_end_byte);
        let raw = buf
            .rope()
            .byte_slice(clamped_start..prefix_end_byte)
            .to_string();
        clamp_tail_chars(&raw, MAX_CONTEXT_CHARS)
    } else {
        String::new()
    };

    let suffix_end_line = suffix_anchor
        .line
        .saturating_add(MAX_CONTEXT_LINES)
        .min(total_lines);
    let suffix_start_byte = buf.pos_to_byte(suffix_anchor);
    let suffix_end_byte = if suffix_end_line >= total_lines {
        buf.rope().len_bytes()
    } else {
        buf.pos_to_byte(Position::new(suffix_end_line, 0))
    };
    let suffix_context = if suffix_end_byte > suffix_start_byte {
        let clamped_end = clamp_rope_end_char_boundary(
            buf,
            suffix_start_byte,
            suffix_start_byte
                .saturating_add(max_window_bytes)
                .min(suffix_end_byte),
        );
        let raw = buf
            .rope()
            .byte_slice(suffix_start_byte..clamped_end)
            .to_string();
        clamp_head_chars(&raw, MAX_CONTEXT_CHARS)
    } else {
        String::new()
    };

    let ctx = CodeContext {
        file_path: buf.path().map(Path::to_path_buf),
        language: status.filetype.to_owned(),
        cursor_line: cursor.line,
        cursor_col: cursor.col_grapheme,
        selection_range,
        selected_text,
        prefix_context,
        suffix_context,
    };

    (ctx, replace_range)
}

/// Convenience helper returning just the bounded [`CodeContext`] snapshot for `editor`.
#[must_use]
pub fn build_code_context_from_editor(editor: &Editor) -> CodeContext {
    capture_editor_context(editor).0
}

/// Computes the Spotlight floating palette rectangle anchored near `anchor` and strictly
/// clamped inside `editor_rect`.
#[must_use]
pub fn compute_palette_rect(anchor: Pos2, editor_rect: Rect, width: f32, est_height: f32) -> Rect {
    let margin = 12.0;
    let clamped_w = width.min((editor_rect.width() - margin * 2.0).max(160.0));
    let clamped_h = est_height.min((editor_rect.height() - margin * 2.0).max(120.0));

    let min_x = editor_rect.min.x + margin;
    let max_x = (editor_rect.max.x - margin - clamped_w).max(min_x);
    let x = (anchor.x - 24.0).clamp(min_x, max_x);

    let min_y = editor_rect.min.y + margin;
    let max_y = (editor_rect.max.y - margin - clamped_h).max(min_y);
    let below_y = anchor.y + 22.0;
    let y = if below_y <= max_y {
        below_y
    } else {
        (anchor.y - clamped_h - 10.0).clamp(min_y, max_y)
    };

    Rect::from_min_size(Pos2::new(x, y), Vec2::new(clamped_w, clamped_h))
}

/// Paints a subtle non-intrusive floating `AI  Ctrl+K` quick chip near a multi-line selection.
///
/// Returns `(clicked, hovered)` so the host can open [`CodeAssistController`] on click
/// and update the cursor icon on hover.
#[must_use]
pub fn paint_selection_chip(
    painter: &egui::Painter,
    editor_rect: Rect,
    selection_anchor: Pos2,
    theme: &Theme,
    hover_pos: Option<Pos2>,
    primary_click: Option<Pos2>,
) -> (bool, bool) {
    let palette = AiPalette::from_theme(theme);
    let ppp = painter.pixels_per_point().max(1.0);

    let label_font = FontId::proportional(11.0);
    let key_font = FontId::monospace(10.0);
    let label_galley = painter.layout_no_wrap(String::from("AI"), label_font, palette.text_primary);
    let key_galley = painter.layout_no_wrap(String::from("Ctrl+K"), key_font, palette.text_muted);

    let chip_h = 24.0;
    let chip_w = 18.0 + label_galley.size().x + 8.0 + key_galley.size().x + 14.0;
    let min_x = editor_rect.min.x + 8.0;
    let max_x = (editor_rect.max.x - 8.0 - chip_w).max(min_x);
    let min_y = editor_rect.min.y + 8.0;
    let max_y = (editor_rect.max.y - 8.0 - chip_h).max(min_y);
    let pos = Pos2::new(
        (selection_anchor.x + 6.0).clamp(min_x, max_x),
        (selection_anchor.y - chip_h - 6.0).clamp(min_y, max_y),
    );
    let chip_rect = snap_rect_to_pixels(Rect::from_min_size(pos, Vec2::new(chip_w, chip_h)), ppp);

    let hovered = hover_pos.is_some_and(|p| chip_rect.contains(p));
    let bg = if hovered {
        palette.hover_bg
    } else {
        palette.elevated_bg
    };
    let border = if hovered {
        palette.accent
    } else {
        palette.border_strong
    };

    painter.rect_filled(
        chip_rect.expand(1.5).translate(Vec2::new(0.0, 2.0)),
        CornerRadius::same(12),
        with_alpha(palette.shadow_color, 0x22),
    );
    painter.rect_filled(chip_rect, CornerRadius::same(12), bg);
    painter.rect_stroke(
        chip_rect,
        CornerRadius::same(12),
        Stroke::new(1.0 / ppp, border),
        StrokeKind::Inside,
    );

    let icon_rect = Rect::from_center_size(
        Pos2::new(chip_rect.min.x + 12.0, chip_rect.center().y),
        Vec2::splat(14.0),
    );
    paint_sparkle_icon(painter, icon_rect, palette.accent);

    let label_x = icon_rect.max.x + 3.0;
    painter.galley(
        Pos2::new(label_x, chip_rect.center().y - label_galley.size().y * 0.5),
        label_galley.clone(),
        palette.text_primary,
    );
    let key_x = label_x + label_galley.size().x + 7.0;
    painter.galley(
        Pos2::new(key_x, chip_rect.center().y - key_galley.size().y * 0.5),
        key_galley,
        palette.text_muted,
    );

    let clicked = primary_click.is_some_and(|p| chip_rect.contains(p));
    (clicked, hovered)
}

/// Formats the compact context header label (`Selection Lx–Ly` or `File · Lx`).
#[must_use]
pub fn format_context_header(ctx: &CodeContext) -> String {
    let file_name = ctx
        .file_path
        .as_ref()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("Buffer");
    match ctx.selection_range {
        Some((start, end)) if start == end => {
            format!("{file_name} · Selection L{}", start + 1)
        }
        Some((start, end)) => {
            format!("{file_name} · Selection L{}–L{}", start + 1, end + 1)
        }
        None => format!("{file_name} · L{}", ctx.cursor_line + 1),
    }
}

fn build_default_compliance_guard() -> Option<Arc<ComplianceGuard>> {
    let policies = PolicyTable::load_default()
        .or_else(|_| PolicyTable::bundled_default())
        .ok()?;
    Some(Arc::new(ComplianceGuard::new(policies)))
}

fn fallback_range_from_context(ctx: &CodeContext) -> Option<Range> {
    if let Some((start_line, end_line)) = ctx.selection_range {
        let end_col = ctx
            .selected_text
            .as_deref()
            .and_then(|s| s.lines().last())
            .map_or(0, |last| last.chars().count());
        Some(Range::new(
            Position::new(start_line, 0),
            Position::new(end_line, end_col),
        ))
    } else {
        None
    }
}

fn insert_below_target_line(ctx: &CodeContext) -> usize {
    ctx.selection_range
        .map_or(ctx.cursor_line, |(_, end_line)| end_line)
}

fn response_supports_diff_view(response: &AssistResponse) -> bool {
    response.proposed_code.is_some()
        && (!response.diff_lines.is_empty()
            || response.action.replaces_selection()
            || matches!(response.action, CodeActionKind::WriteTests))
}

fn build_diff_display_lines(response: &AssistResponse) -> Vec<(char, String)> {
    if !response.diff_lines.is_empty() {
        return response
            .diff_lines
            .iter()
            .map(|line| (line.prefix_char(), line.text().to_owned()))
            .collect();
    }
    if let Some(code) = &response.proposed_code {
        return code.lines().map(|line| ('+', line.to_owned())).collect();
    }
    Vec::new()
}

fn count_diff_stats(response: &AssistResponse) -> (usize, usize) {
    if !response.diff_lines.is_empty() {
        let mut added = 0;
        let mut removed = 0;
        for line in &response.diff_lines {
            match line {
                DiffLine::Added(_) => added += 1,
                DiffLine::Removed(_) => removed += 1,
                DiffLine::Context(_) => {}
            }
        }
        return (added, removed);
    }
    let added = response
        .proposed_code
        .as_deref()
        .map_or(0, |c| c.lines().count());
    (added, 0)
}

fn build_accept_action(
    ctx: &CodeContext,
    replace_range: Option<Range>,
    response: &AssistResponse,
) -> Option<CodeAssistAction> {
    let code = response.proposed_code.clone()?;
    if matches!(response.action, CodeActionKind::WriteTests) {
        return Some(CodeAssistAction::InsertBelow {
            line: insert_below_target_line(ctx),
            text: code,
        });
    }
    if let Some(range) = replace_range {
        Some(CodeAssistAction::ApplyReplace { range, text: code })
    } else {
        Some(CodeAssistAction::InsertBelow {
            line: insert_below_target_line(ctx),
            text: code,
        })
    }
}

fn build_ai_team_handoff_prompt(response: &AssistResponse, skills: &[Skill]) -> String {
    let mut parts = vec![format!(
        "Follow up on AI Code Assist ({}):\n\n{}",
        response.action.label(),
        response.raw_markdown.trim()
    )];
    if !skills.is_empty() {
        let refs: Vec<&Skill> = skills.iter().collect();
        parts.push(render_skill_injection(&refs, ""));
    }
    parts.join("\n\n")
}

fn paint_clickable_pill(
    ui: &mut egui::Ui,
    label: &str,
    fill: Color32,
    text_color: Color32,
    palette: &AiPalette,
) -> egui::Response {
    let font = FontId::proportional(11.0);
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font, text_color);
    let size = Vec2::new(galley.size().x + 14.0, (galley.size().y + 6.0).max(20.0));
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    if ui.is_rect_visible(rect) {
        let bg = if resp.hovered() {
            palette.hover_bg
        } else {
            fill
        };
        ui.painter().rect_filled(rect, CornerRadius::same(10), bg);
        ui.painter().galley(
            Pos2::new(
                rect.center().x - galley.size().x * 0.5,
                rect.center().y - galley.size().y * 0.5,
            ),
            galley,
            text_color,
        );
    }
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp
}

fn paint_quick_action_chip(
    ui: &mut egui::Ui,
    key_label: &str,
    label: &str,
    active: bool,
    palette: &AiPalette,
) -> egui::Response {
    let key_font = FontId::monospace(10.0);
    let label_font = FontId::proportional(11.5);
    let key_color = if active {
        palette.accent_fg
    } else {
        palette.text_muted
    };
    let text_color = if active {
        palette.accent_fg
    } else {
        palette.text_primary
    };
    let key_galley = ui
        .painter()
        .layout_no_wrap(key_label.to_owned(), key_font, key_color);
    let label_galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), label_font, text_color);

    let size = Vec2::new(key_galley.size().x + label_galley.size().x + 18.0, 24.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    if ui.is_rect_visible(rect) {
        let fill = if active {
            palette.pill_active_bg
        } else if resp.hovered() {
            palette.hover_bg
        } else {
            palette.pill_bg
        };
        let stroke = if active {
            with_alpha(palette.accent, 0x99)
        } else if resp.hovered() {
            palette.border_strong
        } else {
            palette.border
        };
        let p = ui.painter();
        p.rect_filled(rect, CornerRadius::same(7), fill);
        p.rect_stroke(
            rect,
            CornerRadius::same(7),
            Stroke::new(1.0_f32, stroke),
            StrokeKind::Inside,
        );

        let key_x = rect.min.x + 7.0;
        let key_w = key_galley.size().x;
        p.galley(
            Pos2::new(key_x, rect.center().y - key_galley.size().y * 0.5),
            key_galley,
            key_color,
        );
        p.galley(
            Pos2::new(
                key_x + key_w + 5.0,
                rect.center().y - label_galley.size().y * 0.5,
            ),
            label_galley,
            text_color,
        );
    }
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp
}

fn paint_action_button(
    ui: &mut egui::Ui,
    label: &str,
    shortcut: Option<&str>,
    primary: bool,
    palette: &AiPalette,
    paint_icon: impl FnOnce(&egui::Painter, Rect, Color32),
) -> egui::Response {
    let fg = if primary {
        palette.accent_text
    } else {
        palette.text_primary
    };
    let label_galley =
        ui.painter()
            .layout_no_wrap(label.to_owned(), FontId::proportional(11.5), fg);
    let key_galley = shortcut.map(|s| {
        ui.painter().layout_no_wrap(
            s.to_owned(),
            FontId::monospace(9.5),
            if primary {
                with_alpha(palette.accent_text, 0xCC)
            } else {
                palette.text_muted
            },
        )
    });

    let key_w = key_galley.as_ref().map_or(0.0, |g| g.size().x + 6.0);
    let size = Vec2::new(22.0 + label_galley.size().x + key_w + 10.0, 26.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    if ui.is_rect_visible(rect) {
        let bg = if primary {
            if resp.hovered() {
                palette.accent.linear_multiply(1.08)
            } else {
                palette.accent
            }
        } else if resp.hovered() {
            palette.hover_bg
        } else {
            palette.pill_bg
        };
        let p = ui.painter();
        p.rect_filled(rect, CornerRadius::same(7), bg);
        if !primary {
            p.rect_stroke(
                rect,
                CornerRadius::same(7),
                Stroke::new(
                    1.0_f32,
                    if resp.hovered() {
                        palette.border_strong
                    } else {
                        palette.border
                    },
                ),
                StrokeKind::Inside,
            );
        }

        let icon_rect = Rect::from_center_size(
            Pos2::new(rect.min.x + 13.0, rect.center().y),
            Vec2::splat(14.0),
        );
        paint_icon(p, icon_rect, fg);

        let text_x = rect.min.x + 23.0;
        let label_w = label_galley.size().x;
        p.galley(
            Pos2::new(text_x, rect.center().y - label_galley.size().y * 0.5),
            label_galley,
            fg,
        );
        if let Some(kg) = key_galley {
            p.galley(
                Pos2::new(text_x + label_w + 6.0, rect.center().y - kg.size().y * 0.5),
                kg,
                if primary {
                    with_alpha(palette.accent_text, 0xCC)
                } else {
                    palette.text_muted
                },
            );
        }
    }
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp
}

fn clamp_head_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    text.chars().take(max_chars).collect()
}

fn clamp_tail_chars(text: &str, max_chars: usize) -> String {
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_owned();
    }
    text.chars().skip(total - max_chars).collect()
}

fn truncate_single_line(text: &str, max_chars: usize) -> String {
    let single = text.lines().next().unwrap_or("").trim();
    if single.chars().count() <= max_chars {
        return single.to_owned();
    }
    let prefix: String = single.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{prefix}…")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::pin::Pin;
    use vimrs::config::Config;
    use vimrs_agents::{parse_assist_response, AgentsError, AssistExecutor, SkillDiscoveryReport};

    struct MockExecutor {
        reply: String,
    }

    impl AssistExecutor for MockExecutor {
        fn run_prompt<'a>(
            &'a self,
            _prompt: &'a str,
            chunk_tx: Option<mpsc::Sender<String>>,
        ) -> Pin<Box<dyn Future<Output = Result<String, AgentsError>> + Send + 'a>> {
            let reply = self.reply.clone();
            Box::pin(async move {
                if let Some(tx) = chunk_tx {
                    let _ = tx.send(reply.clone()).await;
                }
                Ok(reply)
            })
        }
    }

    fn sample_context() -> CodeContext {
        CodeContext {
            file_path: Some(PathBuf::from("src/math.rs")),
            language: String::from("rust"),
            cursor_line: 9,
            cursor_col: 4,
            selection_range: Some((9, 12)),
            selected_text: Some(String::from(
                "fn add(a: i32, b: i32) -> i32 {\n    a - b\n}",
            )),
            prefix_context: String::from("// math helpers"),
            suffix_context: String::from("fn main() {}"),
        }
    }

    #[test]
    fn palette_rect_clamps_within_editor_bounds() {
        let editor = Rect::from_min_size(Pos2::new(200.0, 40.0), Vec2::new(800.0, 600.0));
        // Near bottom-right corner should flip above anchor and stay inside editor_rect.
        let r = compute_palette_rect(Pos2::new(980.0, 620.0), editor, 540.0, 360.0);
        assert!(r.min.x >= editor.min.x);
        assert!(r.min.y >= editor.min.y);
        assert!(r.max.x <= editor.max.x);
        assert!(r.max.y <= editor.max.y);

        // Near top-left corner should stay inside editor_rect.
        let r2 = compute_palette_rect(Pos2::new(202.0, 42.0), editor, 540.0, 150.0);
        assert!(r2.min.x >= editor.min.x);
        assert!(r2.min.y >= editor.min.y);
        assert!(r2.max.x <= editor.max.x);
        assert!(r2.max.y <= editor.max.y);
    }

    #[test]
    fn context_header_formats_selection_and_cursor_modes() {
        let sel_ctx = sample_context();
        assert_eq!(
            format_context_header(&sel_ctx),
            "math.rs · Selection L10–L13"
        );

        let mut cursor_ctx = sel_ctx;
        cursor_ctx.selection_range = None;
        cursor_ctx.selected_text = None;
        assert_eq!(format_context_header(&cursor_ctx), "math.rs · L10");
    }

    #[test]
    fn capture_editor_context_reads_buffer_cursor_and_surrounding_lines() {
        let mut editor = Editor::new(Config::default());
        let _ = editor.replace_range(
            Range::new(Position::new(0, 0), Position::new(0, 0)),
            "line 1\nline 2\nline 3\nline 4",
        );
        let (ctx, _range) = capture_editor_context(&editor);
        assert!(ctx.prefix_context.contains("line 1"));
        assert_eq!(
            format!("{}{}", ctx.prefix_context, ctx.suffix_context),
            "line 1\nline 2\nline 3\nline 4"
        );
    }

    #[test]
    fn capture_editor_context_splits_single_and_mid_line_at_cursor_and_selection() {
        // 1. Single-line buffer split at mid-line cursor.
        let mut editor = Editor::new(Config::default());
        let _ = editor.replace_range(
            Range::new(Position::new(0, 0), Position::new(0, 0)),
            "let sum = a + b;",
        );
        let win_id = editor.active_window_id();
        editor.set_cursor_in_window(win_id, Position::new(0, 10));
        let (ctx, range) = capture_editor_context(&editor);
        assert!(range.is_none());
        assert_eq!(ctx.cursor_line, 0);
        assert_eq!(ctx.cursor_col, 10);
        assert_eq!(ctx.prefix_context, "let sum = ");
        assert_eq!(ctx.suffix_context, "a + b;");

        // 2. Multi-line buffer split at mid-line cursor preserves same-line prefix & suffix.
        let mut multi = Editor::new(Config::default());
        let _ = multi.replace_range(
            Range::new(Position::new(0, 0), Position::new(0, 0)),
            "fn demo() {\n    let x = foo(bar);\n}",
        );
        let multi_win = multi.active_window_id();
        multi.set_cursor_in_window(multi_win, Position::new(1, 12));
        let (ctx_m, _) = capture_editor_context(&multi);
        assert_eq!(ctx_m.prefix_context, "fn demo() {\n    let x = ");
        assert_eq!(ctx_m.suffix_context, "foo(bar);\n}");

        // 3. Partial-line selection preserves non-selected same-line prefix & suffix.
        multi.begin_mouse_selection(multi_win, Position::new(1, 12));
        multi.extend_mouse_selection(multi_win, Position::new(1, 12), Position::new(1, 19));
        let (ctx_sel, sel_range) = capture_editor_context(&multi);
        assert!(sel_range.is_some());
        assert_eq!(ctx_sel.selected_text.as_deref(), Some("foo(bar)"));
        assert_eq!(ctx_sel.prefix_context, "fn demo() {\n    let x = ");
        assert_eq!(ctx_sel.suffix_context, ";\n}");
    }

    #[test]
    fn palette_open_closed_and_diff_view_render_headlessly_in_dark_and_light() {
        let exec = Arc::new(MockExecutor {
            reply: String::from(
                "Fixed sign bug.\n```rust\nfn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n```",
            ),
        });
        let engine = Arc::new(CodeAssistEngine::with_executor(exec, OfficialProvider::Agy));

        for theme in [Theme::macos_dark(), Theme::macos_light()] {
            let mut ctrl = CodeAssistController::with_engine(
                Arc::clone(&engine),
                SkillRegistry::from_report(SkillDiscoveryReport::default()),
            );
            let ctx = egui::Context::default();
            let editor_rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(1024.0, 720.0));

            // 1. Closed palette emits nothing and captures no keyboard.
            assert!(!ctrl.is_open());
            assert!(!ctrl.captures_keyboard());
            let _ = ctx.run(egui::RawInput::default(), |ctx| {
                assert!(ctrl.show(ctx, &theme, editor_rect).is_none());
            });

            // 2. Open idle palette renders cleanly in dark and light.
            let sample = sample_context();
            let range = Range::new(Position::new(9, 0), Position::new(11, 1));
            ctrl.open_with_range(sample.clone(), Some(range), Pos2::new(260.0, 180.0));
            assert!(ctrl.is_open());
            assert!(ctrl.captures_keyboard());
            let idle_out = ctx.run(egui::RawInput::default(), |ctx| {
                assert!(ctrl.show(ctx, &theme, editor_rect).is_none());
            });
            assert!(!idle_out.shapes.is_empty());

            // 3. Completed diff view renders cleanly + Ctrl+Enter accepts with ApplyReplace.
            let resp = parse_assist_response(
                1,
                CodeActionKind::Fix,
                sample.selected_text.as_deref(),
                "Fixed sign bug.\n```rust\nfn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n```",
            );
            ctrl.set_completed_for_test(resp);
            let diff_out = ctx.run(egui::RawInput::default(), |ctx| {
                assert!(ctrl.show(ctx, &theme, editor_rect).is_none());
            });
            assert!(!diff_out.shapes.is_empty());

            let mut accept_input = egui::RawInput {
                modifiers: Modifiers::CTRL,
                ..Default::default()
            };
            accept_input.events.push(egui::Event::Key {
                key: Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::CTRL,
            });
            let mut action = None;
            let _ = ctx.run(accept_input, |ctx| {
                action = ctrl.show(ctx, &theme, editor_rect);
            });
            assert!(matches!(
                action,
                Some(CodeAssistAction::ApplyReplace { range: r, .. }) if r == range
            ));
            assert!(!ctrl.is_open());

            // 4. Explain result renders Markdown view cleanly.
            ctrl.open(sample, Pos2::new(220.0, 140.0));
            let explain_resp = parse_assist_response(
                2,
                CodeActionKind::Explain,
                None,
                "### Summary\nSubtracts `b` from `a` instead of adding.",
            );
            ctrl.set_completed_for_test(explain_resp);
            let md_out = ctx.run(egui::RawInput::default(), |ctx| {
                let _ = ctrl.show(ctx, &theme, editor_rect);
            });
            assert!(!md_out.shapes.is_empty());

            // 5. Esc closes the palette cleanly.
            let mut esc_input = egui::RawInput::default();
            esc_input.events.push(egui::Event::Key {
                key: Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            });
            let _ = ctx.run(esc_input, |ctx| {
                assert!(ctrl.show(ctx, &theme, editor_rect).is_none());
            });
            assert!(!ctrl.is_open());
        }
    }

    #[test]
    fn selection_chip_renders_and_detects_click_in_dark_and_light() {
        for theme in [Theme::macos_dark(), Theme::macos_light()] {
            let ctx = egui::Context::default();
            let editor_rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0));
            let anchor = Pos2::new(200.0, 160.0);
            let mut clicked = false;
            let _ = ctx.run(egui::RawInput::default(), |ctx| {
                let painter = ctx.layer_painter(egui::LayerId::background());
                let (c, h) = paint_selection_chip(
                    &painter,
                    editor_rect,
                    anchor,
                    &theme,
                    Some(Pos2::new(220.0, 142.0)),
                    Some(Pos2::new(220.0, 142.0)),
                );
                clicked = c && h;
            });
            assert!(clicked);
        }
    }

    #[test]
    fn async_inline_completion_fallback_delivers_result_without_blocking() {
        let exec = Arc::new(MockExecutor {
            reply: String::from("```rust\n    a + b\n```"),
        });
        let engine = Arc::new(CodeAssistEngine::with_executor(exec, OfficialProvider::Agy));
        let mut ctrl = CodeAssistController::with_engine(
            engine,
            SkillRegistry::from_report(SkillDiscoveryReport::default()),
        );
        let req_id = ctrl.request_inline(sample_context(), None);
        assert!(req_id.is_some());

        let mut received = None;
        for _ in 0..100 {
            if let Some(res) = ctrl.poll_inline_result() {
                received = Some(res);
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let res = received.expect("expected inline completion result");
        assert_eq!(res.insert_text.trim(), "a + b");
        assert!(!ctrl.is_inline_thinking());
    }

    #[test]
    fn async_action_streams_chunks_to_completed_diff_and_cancels_on_close() {
        let exec = Arc::new(MockExecutor {
            reply: String::from(
                "Refactored helper.\n```rust\nfn add(a: i32, b: i32) -> i32 {\n    a.saturating_add(b)\n}\n```",
            ),
        });
        let engine = Arc::new(CodeAssistEngine::with_executor(exec, OfficialProvider::Agy));
        let mut ctrl = CodeAssistController::with_engine(
            engine,
            SkillRegistry::from_report(SkillDiscoveryReport::default()),
        );
        let ctx = egui::Context::default();
        let theme = Theme::macos_dark();
        let editor_rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(1024.0, 720.0));

        // Idle closed palette must not schedule repaints after initial egui warmup (0% idle CPU).
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            assert!(ctrl.show(ctx, &theme, editor_rect).is_none());
        });
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            assert!(ctrl.show(ctx, &theme, editor_rect).is_none());
        });
        let idle_out = ctx.run(egui::RawInput::default(), |ctx| {
            assert!(ctrl.show(ctx, &theme, editor_rect).is_none());
        });
        assert!(!ctrl.is_busy());
        assert!(idle_out
            .viewport_output
            .values()
            .all(|v| v.repaint_delay == Duration::MAX));

        // Open and dispatch Refactor action asynchronously.
        ctrl.open(sample_context(), Pos2::new(200.0, 140.0));
        ctrl.start_action(CodeActionKind::Refactor, String::new(), &ctx);
        assert!(ctrl.is_busy());

        for _ in 0..100 {
            let _ = ctx.run(egui::RawInput::default(), |ctx| {
                let _ = ctrl.show(ctx, &theme, editor_rect);
            });
            if !ctrl.is_busy() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        assert!(!ctrl.is_busy());
        assert!(matches!(ctrl.state, PaletteState::Completed { .. }));

        // Closing cleans up state and stops capturing keyboard.
        ctrl.close();
        assert!(!ctrl.is_open());
        assert!(!ctrl.captures_keyboard());
    }

    #[test]
    fn esc_closes_skill_picker_before_palette_and_outside_click_dismisses() {
        let mut ctrl = CodeAssistController::new(None);
        let ctx = egui::Context::default();
        let theme = Theme::macos_dark();
        let editor_rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(1024.0, 720.0));

        ctrl.open(sample_context(), Pos2::new(200.0, 140.0));
        ctrl.skill_picker_open = true;
        ctrl.skill_filter = String::from("review");

        // Opening frame renders palette cleanly (even if pointer pressed elsewhere).
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            let _ = ctrl.show(ctx, &theme, editor_rect);
        });
        assert!(ctrl.is_open());
        assert!(ctrl.skill_picker_open);

        // First Esc closes skill_picker_open while keeping palette open.
        let mut esc_input = egui::RawInput::default();
        esc_input.events.push(egui::Event::Key {
            key: Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        });
        let _ = ctx.run(esc_input.clone(), |ctx| {
            let _ = ctrl.show(ctx, &theme, editor_rect);
        });
        assert!(ctrl.is_open());
        assert!(!ctrl.skill_picker_open);
        assert!(ctrl.skill_filter.is_empty());

        // Second Esc closes palette.
        let _ = ctx.run(esc_input, |ctx| {
            let _ = ctrl.show(ctx, &theme, editor_rect);
        });
        assert!(!ctrl.is_open());

        // Re-open, settle one frame, then outside click dismisses cleanly.
        ctrl.open(sample_context(), Pos2::new(200.0, 140.0));
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            let _ = ctrl.show(ctx, &theme, editor_rect);
        });
        assert!(ctrl.is_open());
        let mut outside_click = egui::RawInput::default();
        outside_click.events.push(egui::Event::PointerButton {
            pos: Pos2::new(980.0, 690.0),
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: Modifiers::NONE,
        });
        let _ = ctx.run(outside_click, |ctx| {
            let _ = ctrl.show(ctx, &theme, editor_rect);
        });
        assert!(!ctrl.is_open());
    }

    #[test]
    fn shared_compliance_guard_is_preserved_via_with_compliance_and_setter() {
        let policies = PolicyTable::bundled_default().expect("bundled policies");
        let shared = Arc::new(ComplianceGuard::new(policies));
        let mut ctrl = CodeAssistController::with_compliance(None, Arc::clone(&shared));
        assert!(ctrl
            .compliance
            .as_ref()
            .is_some_and(|g| Arc::ptr_eq(g, &shared)));

        let policies2 = PolicyTable::bundled_default().expect("bundled policies");
        let shared2 = Arc::new(ComplianceGuard::new(policies2));
        ctrl.set_compliance(Arc::clone(&shared2));
        assert!(ctrl
            .compliance
            .as_ref()
            .is_some_and(|g| Arc::ptr_eq(g, &shared2)));
    }
}
