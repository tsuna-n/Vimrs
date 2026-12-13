//! Native macOS-styled AI Team panel & Local Skills controller for Vimrs.
//!
//! Provides a docked right drawer (default 440px, reflowing editor splits side-by-side)
//! plus an expand-to-full-workspace 3-column mode, Quick-Start onboarding backed by
//! auto-detected installed official CLIs, persistent [`TeamRoom`] sessions with live
//! streaming (`RoomEvent::TurnChunk`), local `SKILL.md` discovery & `/skill` invocation,
//! and mandatory Safe Mode (`ComplianceGuard` + `RateGuard`).
//!
//! # Low-RAM & 0% Idle CPU Design
//! - The Tokio runtime and embedded `rmcp` MCP host are initialized **lazily** on first agent
//!   connect or prompt send (zero extra threads or RAM when simply editing files).
//! - Background event receivers wake `egui` purely on-demand via `ctx.request_repaint()` when
//!   an `AgentEvent`, `RoomEvent`, or `PermissionRequestEvent` arrives (0% idle CPU when idle).
//! - Per-channel timeline history is capped strictly at `MAX_MESSAGES_IN_RAM` (500 messages).

/// Chat timeline, collapsible tool cards, permission banners, and autocomplete composer.
#[path = "ai_team_chat.rs"]
pub mod ai_team_chat;
/// Topbar/overflow dropdown menu and modal sheets (Wizard, Open Team, Add Teammate, Safe Mode).
#[path = "ai_team_modals.rs"]
pub mod ai_team_modals;
/// Docked right drawer, expanded 3-column shell, Quick-Start onboarding, Team and Tasks tabs.
#[path = "ai_team_view.rs"]
pub mod ai_team_view;
/// Local `SKILL.md` browser tab, source filtering, pinning, target-agent run, and Markdown preview.
#[path = "skills_ui.rs"]
pub mod skills_ui;

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use agent_client_protocol::v1::schema::{
    ContentBlock, PlanEntryStatus, SessionUpdate, ToolCallContent,
};
use egui::{Color32, Rect};
use lru::LruCache;
use tokio::sync::{mpsc, watch};
use vimrs::config::{EnterpriseConfig, SecretRedactor, SecurityPolicy, Theme};
use vimrs_agents::{
    build_preset_team, expand_at_file_references, extract_shell_command_preview,
    parse_embedded_skill_invocation, parse_slash_command, probe_installed_providers_fast,
    probe_installed_providers_verified, render_skill_injection, truncate_with_head_tail_summary,
    AgentEvent, AgentManager, AgentTelemetrySnapshot, AgentWorktree, AgentsError, AiTeamPipeline,
    AuthMode, CachedLspDiagnosticChecker, ChannelConfig, ChannelContext, CodeContext,
    ComplianceGuard, CompositeDiagnosticChecker, DetectedProvider, EmbeddedMcpHost,
    EnterpriseCoderModel, EnterpriseEndpointClient, EnterprisePlannerModel,
    EnterpriseReviewerModel, LoginCommand, LspDiagnosticEntry, ManagedAgent, ManagedAgentPool,
    MessageAuthor, OfficialProvider, PendingShellApproval, PermissionDecision,
    PermissionRequestEvent, PersistedAuthorKind, PersistedMessage, PipelineOutcome,
    PolicyDecision, PolicyTable, PromptExtras, RoomEvent, RoomMcpHub, RoomMessage, RunOutcome,
    SafetyLevel, SessionStore, ShellApprovalDecision, ShellExecutionGate, SkillDiscoveryReport,
    SkillRegistry, SlashCommand, StagedDiffStore, StopController, SubtaskStatus, TeamConfig,
    TeamMember, TeamMode, TeamPresetId, TeamRoom, TeamSessionManifest, ToolOutputRing,
    ToolRegistry, UserMessageRequest, WorkspaceRepoMap, WorktreeManager,
    DEFAULT_EVENT_CHANNEL_CAPACITY, DEFAULT_PERMISSION_CHANNEL_CAPACITY,
    DEFAULT_SHELL_GATE_CHANNEL_CAPACITY, MAX_ACTIVE_TURN_BYTES, MAX_CHANNEL_RAM_BYTES,
    MAX_MESSAGES_IN_RAM, MAX_TOOL_OUTPUT_BYTES,
};

use crate::agents_panel::ai_team_chat::ComposerAutocompleteState;
use crate::agents_panel::ai_team_modals::{
    show_accounts_safety_modal, show_add_teammate_modal, show_new_team_wizard,
    show_open_team_modal, show_top_dropdown_menu,
};
use crate::agents_panel::ai_team_view::{
    show_panel_shell, DEFAULT_DRAWER_WIDTH, MAX_DRAWER_WIDTH, MIN_DRAWER_WIDTH,
};
use crate::agents_panel::skills_ui::{show_skill_preview_modal, SkillsUiState};
use crate::ui_theme::{apply_egui_theme_visuals, member_text_color, AiPalette};
use crate::worker_pool::UiWorkerPool;

/// Bounded capacity for async background events sent to the AI Team UI frame loop.
const UI_EVENT_CHANNEL_CAP: usize = 256;
/// Bounded capacity for the ordered disk persistence worker queue.
const PERSISTENCE_CHANNEL_CAP: usize = 256;
/// Maximum active task/plan entries retained across agents.
const MAX_PLAN_ITEMS: usize = 200;
/// Bounded LRU capacity for cached tool card file-existence lookups.
const TOOL_PATH_CACHE_CAP: usize = 256;

/// Action emitted by [`AiTeamController::show`] for the host editor (`app.rs`) to execute.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AiTeamAction {
    /// Insert a code snippet (from a Markdown code block) into the active editor buffer.
    InsertCode(String),
    /// Open a local file (from a tool diff card or `SKILL.md` preview) in the editor.
    OpenFile(PathBuf),
    /// Open the inline AI Code Assist Spotlight palette (`Ctrl+K`).
    OpenCodeAssist,
    /// Open the Vimrs Settings modal on the AI & Assist tab (`Ctrl+,`).
    OpenSettings,
    /// Send the active editor selection or cursor context to the AI Team (`Ctrl+Shift+L`).
    SendSelectionToTeam,
}

/// Semantic accent color resolved against the active [`AiPalette`] at paint time so light
/// and dark themes maintain WCAG AA readability without hardcoded raw RGB tokens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SemanticColor {
    /// Theme primary interactive accent foreground (`palette.accent_fg`).
    Accent,
    /// Theme semantic success green (`palette.success`).
    Success,
    /// Theme semantic warning amber (`palette.warning`).
    Warning,
    /// Member-specific hex color automatically contrast-adjusted for light/dark cards.
    Member(Color32),
}

impl SemanticColor {
    /// Resolves this semantic color into a contrast-safe foreground color for `palette`.
    #[must_use]
    pub fn resolve(self, palette: &AiPalette) -> Color32 {
        match self {
            Self::Accent => palette.accent_fg,
            Self::Success => palette.success,
            Self::Warning => palette.warning,
            Self::Member(raw) => member_text_color(raw, palette.is_light),
        }
    }
}

/// Quick target-agent routing selection displayed as a pill in the chat composer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ComposerTarget {
    /// Use the active channel/team collaboration mode routing (or typed `@mentions`).
    #[default]
    Auto,
    /// Broadcast to every teammate in the active channel (`@all`).
    All,
    /// Address a specific teammate by handle (`@<name>`).
    Agent(String),
}

/// Active sub-navigation tab inside the docked AI Team drawer (or expanded inspector).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum AiTeamTab {
    /// Channel chat stream, Quick-Start onboarding, and multiline composer.
    #[default]
    Chat,
    /// Agent roster status cards, CLI readiness, and Safe Mode / RateGuard quotas.
    Team,
    /// Local `SKILL.md` browser, search, source filter pills, and active skill pinning.
    Skills,
    /// ACP plan checklist, MCP file claims, and Git worktree isolation toggles.
    Tasks,
}

/// Compliance visual badge rendered alongside every provider/auth and safety choice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SafetyBadge {
    /// Safe & allowed without special caveats.
    Green,
    /// Allowed with rate limiting or caution notice.
    Yellow,
    /// Blocked / unsafe in orchestration.
    Red,
}

impl SafetyBadge {
    /// Short human-readable compliance label (zero emojis; UI pairs this with vector status dots).
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Green => "Allowed",
            Self::Yellow => "Rate-limited",
            Self::Red => "Blocked",
        }
    }

    /// Theme-aware semantic color matching the badge severity.
    #[must_use]
    pub const fn color(self, palette: &AiPalette) -> Color32 {
        match self {
            Self::Green => palette.success,
            Self::Yellow => palette.warning,
            Self::Red => palette.danger,
        }
    }
}

/// Descriptive catalog option evaluated dynamically against [`ComplianceGuard`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderAuthOption {
    /// Official provider CLI.
    pub provider: OfficialProvider,
    /// Authentication mode.
    pub auth: AuthMode,
    /// Short bilingual option title.
    pub title: &'static str,
    /// One-line explanation shown directly underneath the option.
    pub one_line_desc: &'static str,
    /// Visual severity badge derived from `policies.toml`.
    pub badge: SafetyBadge,
    /// Whether this choice is enabled for multi-agent orchestration.
    pub enabled: bool,
    /// Hover tooltip explaining WHY when disabled (or policy note when enabled).
    pub tooltip: String,
}

/// Evaluates all official `(provider, auth)` choices against `guard` for the Wizard and
/// Add Teammate dialogs. Unsafe choices are always disabled with a tooltip explaining why.
#[must_use]
pub fn evaluate_provider_auth_options(guard: &ComplianceGuard) -> Vec<ProviderAuthOption> {
    let specs: [(OfficialProvider, AuthMode, &'static str, &'static str); 7] = [
        (
            OfficialProvider::Codex,
            AuthMode::ChatGpt,
            "Codex + ChatGPT Account",
            "Runs official Codex CLI via ACP using your local ChatGPT CLI login.",
        ),
        (
            OfficialProvider::Agy,
            AuthMode::Google,
            "Antigravity (agy) + Google Account",
            "Runs official agy CLI via ACP with automatic Safe Mode rate limiting.",
        ),
        (
            OfficialProvider::Claude,
            AuthMode::ApiKey,
            "Claude Code + API Key",
            "Runs official Claude Code CLI with pay-as-you-go API key (safe for teams).",
        ),
        (
            OfficialProvider::OpenCode,
            AuthMode::Other,
            "OpenCode + Other Provider",
            "Runs official OpenCode CLI configured with a non-Claude-subscription provider.",
        ),
        (
            OfficialProvider::Claude,
            AuthMode::TerminalOnly,
            "Claude Code + Terminal Only",
            "Interactive terminal session only; excluded from automated team orchestration.",
        ),
        (
            OfficialProvider::Claude,
            AuthMode::Subscription,
            "Claude Code + Subscription (Pro/Max)",
            "Blocked in automated team orchestration. Switch to API Key or Terminal Only.",
        ),
        (
            OfficialProvider::OpenCode,
            AuthMode::ClaudeSubscription,
            "OpenCode + Claude Subscription",
            "Blocked by Safe Mode policy: Claude Subscription cannot be routed through OpenCode.",
        ),
    ];

    specs
        .into_iter()
        .map(|(provider, auth, title, one_line_desc)| {
            let decision = guard.evaluate_policy(provider, auth);
            let (badge, enabled, tooltip) = match decision {
                PolicyDecision::Allowed { .. } => (
                    SafetyBadge::Green,
                    true,
                    "Allowed by Safe Mode for automated multi-agent orchestration via ACP."
                        .to_string(),
                ),
                PolicyDecision::AllowedWithRateLimit { .. } => (
                    SafetyBadge::Yellow,
                    true,
                    "Allowed for team orchestration with automatic Safe Mode rate limiting."
                        .to_string(),
                ),
                PolicyDecision::BlockedInOrchestration { alternatives, .. } => {
                    let alt_text = if alternatives.is_empty() {
                        String::new()
                    } else {
                        let list: Vec<&str> = alternatives.iter().map(|a| a.as_str()).collect();
                        format!(" (safe alternatives: {})", list.join(", "))
                    };
                    let badge = if auth == AuthMode::TerminalOnly {
                        SafetyBadge::Yellow
                    } else {
                        SafetyBadge::Red
                    };
                    (
                        badge,
                        false,
                        format!("Blocked in team orchestration by Safe Mode policy{alt_text}"),
                    )
                }
                PolicyDecision::Blocked { .. } => (
                    SafetyBadge::Red,
                    false,
                    "Permanently blocked by Safe Mode policy to protect provider account compliance."
                        .to_string(),
                ),
            };

            ProviderAuthOption {
                provider,
                auth,
                title,
                one_line_desc,
                badge,
                enabled,
                tooltip,
            }
        })
        .collect()
}

/// Built-in Step-1 task template for the 3-step New Team Wizard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WizardTemplate {
    /// Web & UI feature development (`lead` mode).
    WebDev,
    /// Bugfix & Code Review (`debate` 3 rounds).
    BugfixReview,
    /// Parallel Brainstorm (`parallel` mode).
    ParallelBrainstorm,
    /// Manual `@mention` Team Chat (`chat` mode).
    ManualChat,
}

impl WizardTemplate {
    /// All 4 built-in templates shown in Wizard Step 1.
    pub const ALL: [Self; 4] = [
        Self::WebDev,
        Self::BugfixReview,
        Self::ParallelBrainstorm,
        Self::ManualChat,
    ];

    /// Display title.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::WebDev => "Web & Feature Squad (Lead + Workers)",
            Self::BugfixReview => "Bugfix & Code Review (Debate 3 Rounds)",
            Self::ParallelBrainstorm => "Parallel Brainstorm (Compare Approaches)",
            Self::ManualChat => "Manual Team Chat (@mention control)",
        }
    }

    /// One-line explanation rendered directly underneath the template option.
    #[must_use]
    pub const fn one_line_desc(self) -> &'static str {
        match self {
            Self::WebDev => {
                "Lead plans and delegates work to Coder and Reviewer automatically (max depth 3)."
            }
            Self::BugfixReview => {
                "Teammates critique root causes and verify fixes across 3 structured Debate rounds."
            }
            Self::ParallelBrainstorm => {
                "Dispatches the prompt to all teammates concurrently in one round to compare ideas."
            }
            Self::ManualChat => {
                "Agents respond only when explicitly addressed via @name, @role, @all, or @ทุกคน."
            }
        }
    }

    /// Default collaboration mode for this template.
    #[must_use]
    pub const fn default_mode(self) -> TeamMode {
        match self {
            Self::WebDev => TeamMode::Lead,
            Self::BugfixReview => TeamMode::Debate,
            Self::ParallelBrainstorm => TeamMode::Parallel,
            Self::ManualChat => TeamMode::Chat,
        }
    }

    /// Default slug name for `.agents/teams/<slug>.toml`.
    #[must_use]
    pub const fn default_slug(self) -> &'static str {
        match self {
            Self::WebDev => "web-squad",
            Self::BugfixReview => "review-squad",
            Self::ParallelBrainstorm => "brainstorm-team",
            Self::ManualChat => "custom-team",
        }
    }

    /// Default starter member drafts (all compliant by default, keeping Thai roles for `@` aliases).
    #[must_use]
    pub fn default_draft_members(self) -> Vec<WizardMemberDraft> {
        match self {
            Self::WebDev => vec![
                WizardMemberDraft::new(
                    "codex",
                    "หัวหน้าทีม",
                    OfficialProvider::Codex,
                    AuthMode::ChatGpt,
                    "#10B981",
                    true,
                ),
                WizardMemberDraft::new(
                    "agy",
                    "นักพัฒนา",
                    OfficialProvider::Agy,
                    AuthMode::Google,
                    "#6366F1",
                    false,
                ),
                WizardMemberDraft::new(
                    "opencode",
                    "ผู้ตรวจโค้ด",
                    OfficialProvider::OpenCode,
                    AuthMode::Other,
                    "#EC4899",
                    false,
                ),
            ],
            Self::BugfixReview => vec![
                WizardMemberDraft::new(
                    "codex",
                    "นักแก้บั๊ก",
                    OfficialProvider::Codex,
                    AuthMode::ChatGpt,
                    "#10B981",
                    true,
                ),
                WizardMemberDraft::new(
                    "opencode",
                    "ผู้ตรวจโค้ด",
                    OfficialProvider::OpenCode,
                    AuthMode::Other,
                    "#EC4899",
                    false,
                ),
            ],
            Self::ParallelBrainstorm | Self::ManualChat => vec![
                WizardMemberDraft::new(
                    "codex",
                    "สถาปนิก",
                    OfficialProvider::Codex,
                    AuthMode::ChatGpt,
                    "#10B981",
                    true,
                ),
                WizardMemberDraft::new(
                    "agy",
                    "นักวิจัย",
                    OfficialProvider::Agy,
                    AuthMode::Google,
                    "#6366F1",
                    false,
                ),
            ],
        }
    }

    /// Default starter channels for this template.
    #[must_use]
    pub fn default_channels(self) -> Vec<ChannelConfig> {
        match self {
            Self::WebDev => vec![
                ChannelConfig::general(),
                ChannelConfig {
                    name: "frontend".to_string(),
                    description: "UI, components, styling, and layouts".to_string(),
                    mode: None,
                    members: Vec::new(),
                },
                ChannelConfig {
                    name: "review".to_string(),
                    description: "Structured code review (Debate 3 rounds)".to_string(),
                    mode: Some(TeamMode::Debate),
                    members: Vec::new(),
                },
            ],
            Self::BugfixReview => vec![
                ChannelConfig::general(),
                ChannelConfig {
                    name: "bugs".to_string(),
                    description: "Root-cause analysis and bugfixes".to_string(),
                    mode: Some(TeamMode::Debate),
                    members: Vec::new(),
                },
            ],
            Self::ParallelBrainstorm => vec![
                ChannelConfig::general(),
                ChannelConfig {
                    name: "ideas".to_string(),
                    description: "Parallel architecture and solution comparison".to_string(),
                    mode: Some(TeamMode::Parallel),
                    members: Vec::new(),
                },
            ],
            Self::ManualChat => vec![ChannelConfig::general()],
        }
    }
}

/// Editable member slot inside Step 2 of the 3-step New Team Wizard (or Add Teammate sheet).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WizardMemberDraft {
    /// Agent handle (`@name`).
    pub name: String,
    /// English or Thai role label.
    pub role: String,
    /// Selected official provider.
    pub provider: OfficialProvider,
    /// Selected authentication mode.
    pub auth: AuthMode,
    /// Display badge hex color (`#RRGGBB`).
    pub color: String,
    /// Whether this member is the team Lead.
    pub is_lead: bool,
}

impl WizardMemberDraft {
    /// Constructs a new [`WizardMemberDraft`].
    #[must_use]
    pub fn new(
        name: &str,
        role: &str,
        provider: OfficialProvider,
        auth: AuthMode,
        color: &str,
        is_lead: bool,
    ) -> Self {
        Self {
            name: name.to_string(),
            role: role.to_string(),
            provider,
            auth,
            color: color.to_string(),
            is_lead,
        }
    }

    /// Converts this draft into a [`TeamMember`].
    #[must_use]
    pub fn to_team_member(&self) -> TeamMember {
        let args = self
            .provider
            .default_acp_args()
            .iter()
            .map(|a| (*a).to_string())
            .collect();
        TeamMember {
            name: self.name.trim().to_string(),
            role: self.role.trim().to_string(),
            role_aliases: Vec::new(),
            provider: Some(self.provider),
            auth: self.auth,
            command: self.provider.binary_name().to_string(),
            args,
            env: BTreeMap::new(),
            color: self.color.clone(),
            system_prompt: None,
            is_lead: self.is_lead,
            use_worktree: false,
        }
    }
}

/// State of the 3-step New Team Wizard.
#[derive(Clone, Debug)]
pub struct NewTeamWizard {
    /// Active wizard step (`1`, `2`, or `3`).
    pub step: u8,
    /// Selected Step-1 task template.
    pub template: WizardTemplate,
    /// Editable team slug name (saved as `.agents/teams/<team_name>.toml`).
    pub team_name: String,
    /// Editable team description.
    pub description: String,
    /// Step-2 member slots.
    pub members: Vec<WizardMemberDraft>,
    /// Index of the member slot currently being configured in Step 2.
    pub selected_member_idx: usize,
    /// Step-3 selected Safe Mode strictness preset.
    pub safety: SafetyLevel,
    /// Optional per-agent Git worktree isolation (`false` by default).
    pub worktree_per_agent: bool,
    /// Optional validation error message shown inside the wizard.
    pub error_banner: Option<String>,
}

impl Default for NewTeamWizard {
    fn default() -> Self {
        let tpl = WizardTemplate::WebDev;
        Self {
            step: 1,
            template: tpl,
            team_name: tpl.default_slug().to_string(),
            description: tpl.title().to_string(),
            members: tpl.default_draft_members(),
            selected_member_idx: 0,
            safety: SafetyLevel::Standard,
            worktree_per_agent: false,
            error_banner: None,
        }
    }
}

impl NewTeamWizard {
    /// Applies a Step-1 template selection and refreshes starter name, roles, and channels.
    pub fn select_template(&mut self, tpl: WizardTemplate) {
        self.template = tpl;
        self.team_name = tpl.default_slug().to_string();
        self.description = tpl.title().to_string();
        self.members = tpl.default_draft_members();
        self.selected_member_idx = 0;
        self.error_banner = None;
    }

    /// Builds a validated [`TeamConfig`] from the wizard inputs.
    ///
    /// # Errors
    ///
    /// Returns an error message if validation fails or any member violates `guard`.
    pub fn build_team(&self, guard: &ComplianceGuard) -> Result<TeamConfig, String> {
        let mut members = Vec::with_capacity(self.members.len());
        for draft in &self.members {
            let decision = guard.evaluate_policy(draft.provider, draft.auth);
            if !decision.is_allowed() {
                return Err(format!(
                    "Member '{}' ({} + {}) is blocked by Safe Mode policy. Choose an allowed auth mode.",
                    draft.name,
                    draft.provider.display_name(),
                    draft.auth
                ));
            }
            members.push(draft.to_team_member());
        }

        let team = TeamConfig {
            name: self.team_name.trim().to_string(),
            description: self.description.trim().to_string(),
            mode: self.template.default_mode(),
            safety: self.safety,
            limits: self.safety.recommended_limits(),
            worktree_per_agent: self.worktree_per_agent,
            members,
            channels: self.template.default_channels(),
        };
        team.validate().map_err(|err| err.to_string())?;
        Ok(team)
    }
}

/// Active modal sheet opened over the AI Team panel.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AiTeamOverlay {
    /// No modal sheet open.
    #[default]
    None,
    /// 3-step New Team Wizard.
    NewTeamWizard,
    /// Open existing `.agents/teams/*.toml` or Quick-Start preset picker.
    OpenTeam,
    /// Add a teammate to the current team.
    AddTeammate,
    /// Accounts & Safe Mode policy sheet.
    AccountsSafety,
    /// Full `SKILL.md` Markdown preview sheet.
    SkillPreview,
}

/// Collapsible tool call or diff card embedded inside the timeline.
#[derive(Clone, Debug)]
pub struct ToolDiffCard {
    /// Stable card ID (e.g. ACP `tool_call_id`).
    pub id: String,
    /// Human-readable tool title.
    pub title: String,
    /// Status badge text (e.g. `"Running"`, `"Completed"`, `"Failed"`).
    pub status: String,
    /// Diff or output lines rendered inside the collapsible body (`+`/`-` colored).
    pub lines: Vec<String>,
    /// Cached resolved local file path (computed on arrival/update; avoids per-frame syscalls).
    pub resolved_path: Option<PathBuf>,
    /// Whether the card is currently expanded by the user.
    pub expanded: bool,
}

/// Kind of entry rendered in a channel's bounded 500-message timeline.
#[derive(Clone, Debug)]
pub enum TimelineKind {
    /// Standard user, agent, or system chat message.
    Message {
        /// Markdown text body.
        text: String,
        /// Optional delegation depth (`1..=3`).
        depth: u32,
        /// Optional debate round (`1..=3`).
        round: Option<u32>,
    },
    /// Collapsible tool call / code diff card.
    ToolCard(ToolDiffCard),
}

/// Single entry inside a channel timeline (strictly capped at 500 items in RAM).
#[derive(Clone, Debug)]
pub struct TimelineEntry {
    /// Unique monotonic UI entry ID.
    pub id: u64,
    /// Author display label.
    pub author_label: String,
    /// Role subtitle (empty for system pills).
    pub author_role: String,
    /// Author semantic badge color (resolved against active [`AiPalette`]).
    pub author_color: SemanticColor,
    /// Message or collapsible tool/diff card payload.
    pub kind: TimelineKind,
}

/// Lifecycle state of an ACP plan task item (rendered with vector icons, zero emojis).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PlanItemStatus {
    /// Task has not started yet.
    #[default]
    Pending,
    /// Task is actively in progress.
    InProgress,
    /// Task has completed.
    Completed,
}

/// Item shown in the Plan / Tasks tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanTaskItem {
    /// Task description.
    pub content: String,
    /// Structured task lifecycle status.
    pub status: PlanItemStatus,
    /// Agent that reported this plan entry.
    pub agent: String,
}

/// Connection state of a single team member shown in the Roster.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MemberRuntimeStatus {
    /// Not spawned yet.
    Disconnected,
    /// Currently verifying binary `--version` and running ACP handshake.
    Connecting,
    /// Connected via ACP and idle (0% CPU).
    Connected,
    /// Actively generating a turn.
    Thinking,
    /// Blocked by mandatory Safe Mode policy.
    BlockedByPolicy,
    /// Failed to connect (e.g. binary not installed).
    Error(String),
}

enum PendingPermissionSource {
    Acp(Box<PermissionRequestEvent>),
    ShellGate(PendingShellApproval),
}

/// Pending ACP `session/request_permission` or human-in-the-loop `run_command` card waiting for
/// explicit user confirmation.
pub struct PendingPermissionCard {
    /// Monotonic card ID.
    pub id: u64,
    /// Requesting agent name.
    pub agent_name: String,
    /// Tool call title.
    pub tool_title: String,
    /// Optional preview of tool call input parameters or rationale.
    pub detail_preview: String,
    /// Exact working directory associated with the requested command/tool.
    pub working_dir: PathBuf,
    /// Exact shell command string when this card gates a shell execution (`run_command` / `Execute`).
    pub shell_command: Option<String>,
    /// Underlying permission/shell-gate event carrying the `oneshot` responder.
    source: PendingPermissionSource,
}

impl PendingPermissionCard {
    fn respond(self, decision: PermissionDecision) {
        match self.source {
            PendingPermissionSource::Acp(event) => {
                let _ = event.respond(decision);
            }
            PendingPermissionSource::ShellGate(pending) => {
                let gate_decision = match decision {
                    PermissionDecision::Allow | PermissionDecision::AllowAlways => {
                        ShellApprovalDecision::ApproveOnce
                    }
                    PermissionDecision::Deny | PermissionDecision::DenyAlways => {
                        ShellApprovalDecision::Deny
                    }
                };
                let _ = pending.respond(gate_decision);
            }
        }
    }
}

/// Autocomplete suggestion for the `@` mention composer popup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MentionCandidate {
    /// Text inserted after `@` (e.g. `"all"`, `"ทุกคน"`, `"agy"`, `"ผู้ตรวจโค้ด"`).
    pub insert_token: String,
    /// Secondary bilingual label displayed beside the token.
    pub description: String,
    /// Accent dot semantic color.
    pub color: SemanticColor,
}

/// Computes `@` mention autocomplete candidates when the composer text ends with `@<prefix>`.
///
/// Supports English handles/roles as well as Thai aliases (`@ทุกคน`, `@หัวหน้าทีม`,
/// `@นักพัฒนา`, `@ผู้ตรวจโค้ด`, and `member.role_aliases`).
#[must_use]
pub fn compute_mention_candidates(
    composer_text: &str,
    members: &[&TeamMember],
) -> Option<(usize, Vec<MentionCandidate>)> {
    let at_idx = composer_text.rfind('@')?;
    if at_idx > 0 {
        let prev = composer_text[..at_idx].chars().next_back()?;
        if !prev.is_whitespace() {
            return None;
        }
    }
    let prefix = &composer_text[at_idx + 1..];
    if prefix.chars().any(char::is_whitespace) {
        return None;
    }
    let prefix_lower = prefix.to_lowercase();

    let mut out = Vec::new();

    if "all".starts_with(&prefix_lower) {
        out.push(MentionCandidate {
            insert_token: "all".to_string(),
            description: "Mention everyone in this channel".to_string(),
            color: SemanticColor::Accent,
        });
    }
    if "ทุกคน".starts_with(prefix) || prefix.is_empty() {
        out.push(MentionCandidate {
            insert_token: "ทุกคน".to_string(),
            description: "Mention everyone (@all)".to_string(),
            color: SemanticColor::Accent,
        });
    }

    for member in members {
        let color =
            parse_hex_color32(&member.color).map_or(SemanticColor::Success, SemanticColor::Member);
        if member.name.to_lowercase().starts_with(&prefix_lower) {
            out.push(MentionCandidate {
                insert_token: member.name.clone(),
                description: format!("Role: {}", member.role),
                color,
            });
        }
        if !member.role.eq_ignore_ascii_case(&member.name)
            && (member.role.to_lowercase().starts_with(&prefix_lower) || prefix.is_empty())
        {
            out.push(MentionCandidate {
                insert_token: member.role.clone(),
                description: format!("Member: @{}", member.name),
                color,
            });
        }
        for alias in &member.role_aliases {
            if !alias.eq_ignore_ascii_case(&member.name)
                && !alias.eq_ignore_ascii_case(&member.role)
                && !prefix_lower.is_empty()
                && alias.to_lowercase().starts_with(&prefix_lower)
            {
                out.push(MentionCandidate {
                    insert_token: alias.clone(),
                    description: format!("Alias for @{}", member.name),
                    color,
                });
            }
        }
    }

    if out.is_empty() {
        None
    } else {
        Some((at_idx, out))
    }
}

/// Parses `#RRGGBB` into `egui::Color32`, returning `None` on malformed hex strings.
#[must_use]
pub fn parse_hex_color32(hex: &str) -> Option<Color32> {
    let raw = hex.strip_prefix('#')?;
    if raw.len() != 6 || !raw.is_ascii() {
        return None;
    }
    let r = u8::from_str_radix(&raw[0..2], 16).ok()?;
    let g = u8::from_str_radix(&raw[2..4], 16).ok()?;
    let b = u8::from_str_radix(&raw[4..6], 16).ok()?;
    Some(Color32::from_rgb(r, g, b))
}

/// Splits leading `@mention` tokens from `input`, returning `(leading_mentions_with_space, remainder)`.
#[must_use]
pub(crate) fn split_leading_mentions(input: &str) -> (&str, &str) {
    let mut idx = 0;
    let len = input.len();
    while idx < len {
        let ws_len = input[idx..].len() - input[idx..].trim_start().len();
        let tok_start = idx + ws_len;
        if tok_start >= len || !input[tok_start..].starts_with('@') {
            break;
        }
        let rest = &input[tok_start..];
        let tok_end = rest
            .find(char::is_whitespace)
            .map_or(len, |rel| tok_start + rel);
        if tok_end <= tok_start + 1 {
            break;
        }
        idx = tok_end;
        let after_ws = input[idx..].len() - input[idx..].trim_start().len();
        idx += after_ws;
    }
    (&input[..idx], &input[idx..])
}

/// Launches an official CLI's interactive login command in a detached terminal pane.
///
/// Safe Mode guarantee: Vimrs NEVER reads, copies, stores, or logs OAuth tokens, cookies,
/// or credential files — this simply opens the CLI's own login command in the user's terminal.
///
/// # Errors
///
/// Returns a user-facing message if no supported terminal emulator is found in `PATH`.
pub fn launch_login_in_terminal(login: LoginCommand) -> Result<String, String> {
    let mut cmd_parts = vec![login.program.to_string()];
    cmd_parts.extend(login.args.iter().map(|a| (*a).to_string()));

    let candidates: &[(&str, &[&str])] = &[
        ("kitty", &["--hold", "-e"]),
        ("alacritty", &["-e"]),
        ("wezterm", &["start", "--"]),
        ("gnome-terminal", &["--"]),
        ("xterm", &["-hold", "-e"]),
    ];

    for &(term, flags) in candidates {
        if find_in_path(term).is_some() {
            let mut cmd = Command::new(term);
            cmd.args(flags)
                .args(&cmd_parts)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            cmd.spawn()
                .map_err(|err| format!("Failed to launch terminal '{term}': {err}"))?;
            return Ok(format!(
                "Launched `{}` in {term} (Vimrs never reads or stores your credentials).",
                login.command_line()
            ));
        }
    }

    Err(format!(
        "No terminal emulator found (kitty/alacritty/wezterm/gnome-terminal/xterm). Run `{}` manually.",
        login.command_line()
    ))
}

fn find_in_path(bin: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(bin);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

struct PendingAutoConnect {
    spec: vimrs_agents::AgentSpec,
    name: String,
    use_worktree: bool,
    resume_id: Option<String>,
}

enum PersistJob {
    AppendRoomMessage {
        store: SessionStore,
        team_name: String,
        message: RoomMessage,
    },
    SaveManifest {
        store: SessionStore,
        manifest: TeamSessionManifest,
    },
    ClearChannel {
        store: SessionStore,
        team_name: String,
        channel: String,
    },
}

enum UiAsyncMessage {
    Agent(AgentEvent),
    Room(RoomEvent),
    Permission(Box<PermissionRequestEvent>),
    ShellApproval(Box<PendingShellApproval>),
    SecurityNotice {
        channel: String,
        notice: String,
    },
    MemberConnected {
        name: String,
        version: String,
        session_id: String,
        resumed: bool,
        worktree: Option<AgentWorktree>,
    },
    MemberConnectFailed {
        name: String,
        error: String,
    },
    RunDone {
        channel: String,
        summary_text: String,
    },
    PipelineProgress {
        channel: String,
        role: String,
        detail: String,
    },
    PipelineDone {
        channel: String,
        summary_markdown: String,
        is_error: bool,
    },
    SkillsDiscovered(SkillRegistry),
    ProvidersDetected(Vec<DetectedProvider>),
    TeamsDiscovered(Vec<PathBuf>),
    TeamSaved {
        file_name: Result<String, String>,
    },
    WorkspaceLoaded {
        team_name: String,
        manifest: Option<TeamSessionManifest>,
        restored_channels: Vec<(String, u64, VecDeque<PersistedMessage>)>,
    },
    ToolCardPathResolved {
        channel: String,
        card_id: String,
        path: PathBuf,
    },
}

/// Complete state & lazy async bridge for the AI Team drawer/workspace, Local Skills browser,
/// 3-step Wizard, and Accounts & Safe Mode sheets.
pub struct AiTeamController {
    /// Whether the AI Team panel (docked right drawer or expanded workspace) is open.
    pub workspace_open: bool,
    /// Whether the topbar/overflow dropdown menu is currently visible.
    pub menu_open: bool,
    /// Active overlay modal sheet.
    pub overlay: AiTeamOverlay,
    /// 3-step New Team Wizard state.
    pub wizard: NewTeamWizard,

    /// Docked right drawer (`true`) vs full expanded workspace (`false`).
    docked: bool,
    /// Preferred docked drawer width in logical points (default `440.0`).
    pub(crate) drawer_width_px: f32,
    /// Actual clamped docked width rendered on the most recent frame.
    pub(crate) rendered_drawer_width_px: Option<f32>,
    /// Whether keyboard focus is currently inside the docked drawer.
    pub(crate) drawer_focused: bool,
    /// Last rendered outer rect of the panel shell.
    pub(crate) last_panel_rect: Option<Rect>,
    /// Optional anchor rect when the overflow menu was opened from the panel header gear button.
    pub(crate) header_menu_anchor: Option<Rect>,
    /// Active sub-navigation tab (`Chat`, `Team`, `Skills`, `Tasks`).
    pub(crate) active_tab: AiTeamTab,
    /// Whether the header team-switcher popover is open.
    pub(crate) team_switcher_open: bool,
    /// Anchor rect of the header team-switcher button for outside-click dismissal.
    pub(crate) team_switcher_anchor: Option<Rect>,
    /// Whether disconnected ready agents should auto-connect on send.
    auto_connect: bool,
    /// Last theme name applied to `egui::Context` visuals (prevents redundant work).
    last_applied_theme: Option<String>,

    /// Non-optional mandatory Compliance Guard (`policies.toml` + `RateGuard`).
    pub(crate) compliance: Arc<ComplianceGuard>,
    /// Auto-detected locally installed official CLIs (`probe_installed_providers_*`).
    pub(crate) detected_providers: Vec<DetectedProvider>,
    /// Active team configuration.
    pub(crate) team: TeamConfig,
    /// Active channel name (without `#`).
    pub(crate) active_channel: String,
    /// Isolated bounded timelines per channel (max 500 entries and 2 MiB RAM each).
    pub(crate) timelines: HashMap<String, VecDeque<TimelineEntry>>,
    /// Tracks approximate RAM weight per channel timeline to keep memory strictly bounded.
    timeline_bytes: HashMap<String, usize>,
    /// Evicted entry counters per channel.
    pub(crate) evicted_counts: HashMap<String, u64>,
    /// Live streaming buffers keyed by `(channel_lower, agent_lower)` (each <= 256 KiB).
    pub(crate) streaming_buffers: HashMap<(String, String), String>,
    /// Bounded ring buffer of tool execution outputs truncated to <= 8 KiB each.
    pub(crate) tool_logs: ToolOutputRing,
    /// Bounded LRU cache of resolved tool card paths.
    tool_path_cache: Arc<Mutex<LruCache<String, Option<PathBuf>>>>,
    /// Next timeline entry ID.
    next_entry_id: u64,
    /// Pending ACP permission request cards.
    pub(crate) pending_permissions: Vec<PendingPermissionCard>,
    /// Next permission card ID.
    next_perm_id: u64,
    /// Plan / task entries reported via ACP `SessionUpdate::Plan` (bounded to 200 items).
    pub(crate) plan_items: Vec<PlanTaskItem>,
    /// Member runtime connection status map.
    pub(crate) member_status: HashMap<String, MemberRuntimeStatus>,

    /// Multiline composer text input buffer.
    pub(crate) composer_text: String,
    /// Quick target-agent pill selection in the composer (`Auto`, `All`, or `@agent`).
    pub(crate) composer_target: ComposerTarget,
    /// Whether the quick target-agent picker popover is open.
    pub(crate) target_menu_open: bool,
    /// Keyboard-navigable `@` / `/` autocomplete state.
    pub(crate) composer_autocomplete: ComposerAutocompleteState,
    /// Requests keyboard focus on the composer on the next frame.
    pub(crate) focus_composer_next_frame: bool,
    /// Optional editor code selection/file context attached via `Ctrl+Shift+L`.
    pub(crate) attached_context: Option<CodeContext>,

    /// Discovered local `SKILL.md` skills registry.
    pub(crate) skills: SkillRegistry,
    /// UI filter/search/pin/preview state for the Local Skills tab.
    pub(crate) skills_ui: SkillsUiState,

    /// Workspace root path used to load/save `.agents/teams/*.toml` and workspace skills.
    pub(crate) workspace_root: PathBuf,
    /// JSONL chat log & session manifest store under `.agents/sessions/`.
    session_store: SessionStore,
    /// Active team session manifest tracking ACP `session_id`s for session resume.
    session_manifest: TeamSessionManifest,
    /// Active optional per-agent Git worktrees keyed by lowercase agent name.
    pub(crate) active_worktrees: HashMap<String, AgentWorktree>,
    /// Discovered `.agents/teams/*.toml` paths for the Open Team dialog & switcher.
    pub(crate) discovered_teams: Vec<PathBuf>,
    /// Draft state for the Add Teammate sheet.
    pub(crate) add_member_draft: WizardMemberDraft,
    /// Short transient banner/toast message shown inside the AI Team header.
    pub(crate) status_notice: Option<String>,

    /// Shared bounded Tokio worker pool (replaces per-controller runtime).
    worker_pool: Option<Arc<UiWorkerPool>>,
    /// Enables off-thread async disk/scan offload (true in GUI app, false in standalone sync tests).
    pool_offload_io: bool,
    /// Shared embedded `rmcp` room hub (created lazily on first runtime use).
    pub(crate) mcp_hub: Option<Arc<RoomMcpHub>>,
    /// Async-initialized loopback embedded `rmcp` server host.
    mcp_host: Arc<tokio::sync::Mutex<Option<EmbeddedMcpHost>>>,
    /// Tracks whether `persistent_room` has already hydrated historical JSONL messages.
    room_hydrated: Arc<AtomicBool>,
    /// Persistent [`TeamRoom`] per active team preserving multi-turn channel memory.
    persistent_room: Option<Arc<tokio::sync::Mutex<TeamRoom>>>,
    /// Connected live `ManagedAgent` pool shared with the async orchestrator.
    agent_pool: Arc<Mutex<HashMap<String, Arc<ManagedAgent>>>>,
    /// Shared cooperative Stop All handle (`:AgentStop`, `/stop`, and `VimrsApp.single_agent_stop`).
    stop_controller: Arc<StopController>,
    /// True while a routed prompt run or structured pipeline is actively executing.
    pub(crate) is_running: bool,
    /// Active structured [`AiTeamPipeline`] background task handle (aborted on shutdown/drop).
    pipeline_task: Option<tokio::task::JoinHandle<()>>,
    /// Sender backing the active pipeline's live telemetry stream so `stop_all()` clears it immediately.
    pipeline_telemetry_tx: Option<watch::Sender<AgentTelemetrySnapshot>>,
    /// Cached `egui::Context` woken when background shell-gate approval cards arrive.
    wake_ctx: Arc<Mutex<Option<egui::Context>>>,
    /// Bounded inbound queue from background async tasks to the GUI frame loop.
    ui_rx: mpsc::Receiver<UiAsyncMessage>,
    /// Bounded sender cloned into background tasks.
    ui_tx: mpsc::Sender<UiAsyncMessage>,
    /// Ordered bounded persistence queue (`append_room_message` / `save_manifest` / `clear_channel_log`).
    persist_tx: Option<mpsc::Sender<PersistJob>>,
    /// Set when background discovery updates skills so `app.rs` can sync UI counters.
    skills_dirty: bool,
    /// Active enterprise file/secret [`SecurityPolicy`] propagated from layered config.
    security_policy: SecurityPolicy,
    /// Active enterprise endpoint & per-role model configuration.
    enterprise_config: EnterpriseConfig,
    /// Human-in-the-loop execution gate guarding MCP and Reviewer `run_command` tool calls.
    shell_gate: Option<ShellExecutionGate>,
    /// Background forwarder pumping `PendingShellApproval` requests to `ui_tx`.
    shell_gate_fwd_task: Option<tokio::task::JoinHandle<()>>,
    /// Shared in-memory staged inline diff store coordinated with the editor UI and MCP `patch_file`.
    staged_diffs: Arc<RwLock<StagedDiffStore>>,
    /// Shared incremental Tree-sitter RepoMap shared with `RoomMcpHub` and `AiTeamPipeline`.
    repo_map: WorkspaceRepoMap,
    /// Live LSP diagnostic cache bridged into `CompositeDiagnosticChecker` alongside Tree-sitter.
    lsp_diagnostics: Arc<CachedLspDiagnosticChecker>,
    /// Live turn/step counter for the floating telemetry bar during AI Team runs.
    active_step: u32,
    /// Latest active tool or agent phase description for the floating telemetry bar.
    active_tool_label: Option<String>,
    /// Optional lock-free telemetry stream from a running [`vimrs_agents::SingleAgentToolLoop`] or [`AiTeamPipeline`].
    single_agent_telemetry: Option<watch::Receiver<AgentTelemetrySnapshot>>,
}

impl Drop for AiTeamController {
    fn drop(&mut self) {
        if let Some(task) = self.shell_gate_fwd_task.take() {
            task.abort();
        }
        if let Some(task) = self.pipeline_task.take() {
            task.abort();
        }
        self.stop_controller.stop_all();
        self.shutdown_all_agents();
    }
}

impl AiTeamController {
    /// Creates a new [`AiTeamController`] with **zero background threads** and **0% idle CPU**.
    ///
    /// Note: synchronous constructor preserved for standalone headless tests; GUI startup uses
    /// [`Self::new_with_pool`] so workspace skills, manifests, and chat logs load off-thread.
    #[must_use]
    pub fn new(workspace_root: PathBuf) -> Self {
        let policies = PolicyTable::load_default()
            .or_else(|_| PolicyTable::bundled_default())
            .unwrap_or(PolicyTable {
                schema_version: 1,
                rate_guard: vimrs_agents::RateGuardDefaults::default(),
                rules: Vec::new(),
            });
        let compliance = Arc::new(ComplianceGuard::new(policies));
        let detected_providers = probe_installed_providers_fast(&compliance);
        let default_team = build_preset_team(
            TeamPresetId::SmartAuto,
            &detected_providers,
            SafetyLevel::Standard,
        );
        let active_channel = default_team
            .channels
            .first()
            .map(|c| c.normalized_name().to_string())
            .unwrap_or_else(|| "general".to_string());

        let session_store = SessionStore::new(workspace_root.clone());
        let session_manifest = session_store
            .load_manifest(&default_team.name)
            .ok()
            .flatten()
            .unwrap_or_else(|| TeamSessionManifest::new(&default_team.name, &active_channel));

        let skills = SkillRegistry::discover(Some(&workspace_root));

        let default_add_provider = detected_providers
            .iter()
            .find(|d| d.is_ready_for_orchestration())
            .map_or(OfficialProvider::OpenCode, |d| d.provider);

        let (ui_tx, ui_rx) = mpsc::channel(UI_EVENT_CHANNEL_CAP);
        let path_cap = NonZeroUsize::new(TOOL_PATH_CACHE_CAP).unwrap_or(NonZeroUsize::MIN);

        let mut controller = Self {
            workspace_open: false,
            menu_open: false,
            overlay: AiTeamOverlay::None,
            wizard: NewTeamWizard::default(),
            docked: true,
            drawer_width_px: DEFAULT_DRAWER_WIDTH,
            rendered_drawer_width_px: None,
            drawer_focused: false,
            last_panel_rect: None,
            header_menu_anchor: None,
            active_tab: AiTeamTab::Chat,
            team_switcher_open: false,
            team_switcher_anchor: None,
            auto_connect: true,
            last_applied_theme: None,
            compliance,
            detected_providers,
            team: default_team,
            active_channel,
            timelines: HashMap::new(),
            timeline_bytes: HashMap::new(),
            evicted_counts: HashMap::new(),
            streaming_buffers: HashMap::new(),
            tool_logs: ToolOutputRing::default(),
            tool_path_cache: Arc::new(Mutex::new(LruCache::new(path_cap))),
            next_entry_id: 1,
            pending_permissions: Vec::new(),
            next_perm_id: 1,
            plan_items: Vec::new(),
            member_status: HashMap::new(),
            composer_text: String::new(),
            composer_target: ComposerTarget::Auto,
            target_menu_open: false,
            composer_autocomplete: ComposerAutocompleteState::default(),
            focus_composer_next_frame: false,
            attached_context: None,
            skills,
            skills_ui: SkillsUiState::default(),
            workspace_root,
            session_store,
            session_manifest,
            active_worktrees: HashMap::new(),
            discovered_teams: Vec::new(),
            add_member_draft: WizardMemberDraft::new(
                default_add_provider.binary_name(),
                "Reviewer",
                default_add_provider,
                default_add_provider.default_safe_auth(),
                "#EC4899",
                false,
            ),
            status_notice: None,
            worker_pool: None,
            pool_offload_io: false,
            mcp_hub: None,
            mcp_host: Arc::new(tokio::sync::Mutex::new(None)),
            room_hydrated: Arc::new(AtomicBool::new(false)),
            persistent_room: None,
            agent_pool: Arc::new(Mutex::new(HashMap::new())),
            stop_controller: Arc::new(StopController::new()),
            is_running: false,
            pipeline_task: None,
            pipeline_telemetry_tx: None,
            wake_ctx: Arc::new(Mutex::new(None)),
            ui_rx,
            ui_tx,
            persist_tx: None,
            skills_dirty: false,
            security_policy: SecurityPolicy::default(),
            enterprise_config: EnterpriseConfig::default(),
            shell_gate: None,
            shell_gate_fwd_task: None,
            staged_diffs: Arc::new(RwLock::new(StagedDiffStore::new())),
            repo_map: WorkspaceRepoMap::default(),
            lsp_diagnostics: Arc::new(CachedLspDiagnosticChecker::new()),
            active_step: 0,
            active_tool_label: None,
            single_agent_telemetry: None,
        };
        controller.sync_member_statuses_from_policy();
        controller.restore_persisted_channels();
        controller
    }

    /// Creates a non-blocking [`AiTeamController`] attached to `pool`, performing **zero**
    /// synchronous disk scans, JSONL loads, or CLI probes on the UI thread at startup.
    #[must_use]
    pub fn new_with_pool(workspace_root: PathBuf, pool: Arc<UiWorkerPool>) -> Self {
        let policies = PolicyTable::load_default()
            .or_else(|_| PolicyTable::bundled_default())
            .unwrap_or(PolicyTable {
                schema_version: 1,
                rate_guard: vimrs_agents::RateGuardDefaults::default(),
                rules: Vec::new(),
            });
        let compliance = Arc::new(ComplianceGuard::new(policies));
        let default_team = build_preset_team(TeamPresetId::SmartAuto, &[], SafetyLevel::Standard);
        let active_channel = default_team
            .channels
            .first()
            .map(|c| c.normalized_name().to_string())
            .unwrap_or_else(|| "general".to_string());
        let session_store = SessionStore::new(workspace_root.clone());
        let session_manifest = TeamSessionManifest::new(&default_team.name, &active_channel);
        let (ui_tx, ui_rx) = mpsc::channel(UI_EVENT_CHANNEL_CAP);
        let path_cap = NonZeroUsize::new(TOOL_PATH_CACHE_CAP).unwrap_or(NonZeroUsize::MIN);

        let mut controller = Self {
            workspace_open: false,
            menu_open: false,
            overlay: AiTeamOverlay::None,
            wizard: NewTeamWizard::default(),
            docked: true,
            drawer_width_px: DEFAULT_DRAWER_WIDTH,
            rendered_drawer_width_px: None,
            drawer_focused: false,
            last_panel_rect: None,
            header_menu_anchor: None,
            active_tab: AiTeamTab::Chat,
            team_switcher_open: false,
            team_switcher_anchor: None,
            auto_connect: true,
            last_applied_theme: None,
            compliance,
            detected_providers: Vec::new(),
            team: default_team,
            active_channel,
            timelines: HashMap::new(),
            timeline_bytes: HashMap::new(),
            evicted_counts: HashMap::new(),
            streaming_buffers: HashMap::new(),
            tool_logs: ToolOutputRing::default(),
            tool_path_cache: Arc::new(Mutex::new(LruCache::new(path_cap))),
            next_entry_id: 1,
            pending_permissions: Vec::new(),
            next_perm_id: 1,
            plan_items: Vec::new(),
            member_status: HashMap::new(),
            composer_text: String::new(),
            composer_target: ComposerTarget::Auto,
            target_menu_open: false,
            composer_autocomplete: ComposerAutocompleteState::default(),
            focus_composer_next_frame: false,
            attached_context: None,
            skills: SkillRegistry::from_report(SkillDiscoveryReport::default()),
            skills_ui: SkillsUiState::default(),
            workspace_root,
            session_store,
            session_manifest,
            active_worktrees: HashMap::new(),
            discovered_teams: Vec::new(),
            add_member_draft: WizardMemberDraft::new(
                OfficialProvider::OpenCode.binary_name(),
                "Reviewer",
                OfficialProvider::OpenCode,
                OfficialProvider::OpenCode.default_safe_auth(),
                "#EC4899",
                false,
            ),
            status_notice: None,
            worker_pool: None,
            pool_offload_io: true,
            mcp_hub: None,
            mcp_host: Arc::new(tokio::sync::Mutex::new(None)),
            room_hydrated: Arc::new(AtomicBool::new(false)),
            persistent_room: None,
            agent_pool: Arc::new(Mutex::new(HashMap::new())),
            stop_controller: Arc::new(StopController::new()),
            is_running: false,
            pipeline_task: None,
            pipeline_telemetry_tx: None,
            wake_ctx: Arc::new(Mutex::new(None)),
            ui_rx,
            ui_tx,
            persist_tx: None,
            skills_dirty: false,
            security_policy: SecurityPolicy::default(),
            enterprise_config: EnterpriseConfig::default(),
            shell_gate: None,
            shell_gate_fwd_task: None,
            staged_diffs: Arc::new(RwLock::new(StagedDiffStore::new())),
            repo_map: WorkspaceRepoMap::default(),
            lsp_diagnostics: Arc::new(CachedLspDiagnosticChecker::new()),
            active_step: 0,
            active_tool_label: None,
            single_agent_telemetry: None,
        };
        controller.sync_member_statuses_from_policy();
        controller.set_worker_pool(pool);
        controller.refresh_detected_providers();
        controller.reload_skills();
        controller.refresh_discovered_teams();
        controller.restore_persisted_channels_async();
        controller
    }

    /// Attaches the shared [`UiWorkerPool`] and starts the ordered bounded persistence actor.
    pub fn set_worker_pool(&mut self, pool: Arc<UiWorkerPool>) {
        self.pool_offload_io = true;
        if self.persist_tx.is_none() {
            let (tx, mut rx) = mpsc::channel::<PersistJob>(PERSISTENCE_CHANNEL_CAP);
            let dispatcher = pool.dispatcher();
            pool.spawn(async move {
                while let Some(job) = rx.recv().await {
                    let _ = dispatcher
                        .spawn_blocking_io(move || match job {
                            PersistJob::AppendRoomMessage {
                                store,
                                team_name,
                                message,
                            } => {
                                let _ = store.append_room_message(&team_name, &message);
                            }
                            PersistJob::SaveManifest { store, manifest } => {
                                let _ = store.save_manifest(&manifest);
                            }
                            PersistJob::ClearChannel {
                                store,
                                team_name,
                                channel,
                            } => {
                                let _ = store.clear_channel_log(&team_name, &channel);
                            }
                        })
                        .await;
                }
            });
            self.persist_tx = Some(tx);
        }
        self.worker_pool = Some(pool);
    }

    fn worker_handle(&mut self) -> Option<Arc<UiWorkerPool>> {
        if let Some(pool) = &self.worker_pool {
            return Some(Arc::clone(pool));
        }
        let built = UiWorkerPool::new().ok().map(Arc::new)?;
        self.worker_pool = Some(Arc::clone(&built));
        Some(built)
    }

    /// Updates the workspace root (e.g. when the user opens a file in another folder), resets the
    /// shared [`WorkspaceRepoMap`] and [`RoomMcpHub`] root cleanly, and reloads workspace-scoped
    /// local skills and saved team discovery asynchronously when pooled.
    pub fn set_workspace_root(&mut self, root: PathBuf) {
        self.session_store = SessionStore::new(root.clone());
        self.workspace_root = root.clone();
        self.repo_map = WorkspaceRepoMap::default();
        if let Some(hub) = &self.mcp_hub {
            hub.set_workspace_root(root);
            hub.set_repo_map(self.repo_map.clone());
        }
        if let Ok(mut cache) = self.tool_path_cache.lock() {
            cache.clear();
        }
        self.reload_skills();
        self.refresh_discovered_teams();
    }

    /// Returns a cloned handle to the shared incremental [`WorkspaceRepoMap`].
    #[must_use]
    pub fn repo_map(&self) -> WorkspaceRepoMap {
        self.repo_map.clone()
    }

    /// Incrementally updates `path` in the shared [`WorkspaceRepoMap`] off the UI thread via
    /// [`UiWorkerPool::spawn_blocking_compute_supervised`].
    ///
    /// Checks `path.exists()` inside the background worker (never on the UI thread) so deleted
    /// paths delivered by [`crate::watcher::FileWatcher`] cleanly evict stale entries from both
    /// the RepoMap and the live LSP diagnostics cache.
    pub fn notify_file_modified(&self, path: PathBuf) {
        let repo_map = self.repo_map.clone();
        let lsp_diagnostics = Arc::clone(&self.lsp_diagnostics);
        let root = self.workspace_root.clone();
        let policy = self.security_policy.clone();
        if let Some(pool) = &self.worker_pool {
            pool.spawn_blocking_compute_supervised("repo-map-update", move || {
                if path.exists() {
                    let _ = repo_map.on_file_modified(&root, &path, None, &policy);
                } else {
                    let _ = repo_map.remove_file(&root, &path);
                    lsp_diagnostics.clear_file(&path);
                }
            });
        } else if !self.pool_offload_io {
            if path.exists() {
                let _ = repo_map.on_file_modified(&root, &path, None, &policy);
            } else {
                let _ = repo_map.remove_file(&root, &path);
                lsp_diagnostics.clear_file(&path);
            }
        }
    }

    /// Incrementally evicts a deleted `path` from the shared [`WorkspaceRepoMap`] and cached LSP
    /// diagnostics off the UI thread via [`UiWorkerPool::spawn_blocking_compute_supervised`].
    pub fn notify_file_removed(&self, path: PathBuf) {
        let repo_map = self.repo_map.clone();
        let lsp_diagnostics = Arc::clone(&self.lsp_diagnostics);
        let root = self.workspace_root.clone();
        if let Some(pool) = &self.worker_pool {
            pool.spawn_blocking_compute_supervised("repo-map-remove", move || {
                let _ = repo_map.remove_file(&root, &path);
                lsp_diagnostics.clear_file(&path);
            });
        } else if !self.pool_offload_io {
            let _ = repo_map.remove_file(&root, &path);
            lsp_diagnostics.clear_file(&path);
        }
    }

    /// Replaces cached live LSP diagnostics for `path` in the shared [`CachedLspDiagnosticChecker`]
    /// bridged into [`CompositeDiagnosticChecker`] alongside Tree-sitter diagnostics.
    pub fn sync_lsp_diagnostics(&self, path: PathBuf, entries: Vec<LspDiagnosticEntry>) {
        self.lsp_diagnostics.set_diagnostics(path, entries);
    }

    /// Clears cached live LSP diagnostics for `path`.
    pub fn clear_lsp_diagnostics(&self, path: &Path) {
        self.lsp_diagnostics.clear_file(path);
    }

    /// Returns a cloned `Arc` handle to the shared [`CachedLspDiagnosticChecker`].
    #[must_use]
    pub fn lsp_diagnostics(&self) -> Arc<CachedLspDiagnosticChecker> {
        Arc::clone(&self.lsp_diagnostics)
    }

    /// Connects a shared [`StopController`] (such as `VimrsApp.single_agent_stop`) so
    /// editor-wide `Ctrl+C` / `Esc` abort actions cancel both ACP team runs and structured
    /// [`AiTeamPipeline`] executions.
    pub fn set_stop_controller(&mut self, stop: Arc<StopController>) {
        self.stop_controller = stop;
    }

    /// Returns a cloned `Arc` handle to the active [`StopController`].
    #[must_use]
    pub fn stop_controller(&self) -> Arc<StopController> {
        Arc::clone(&self.stop_controller)
    }

    fn record_wake_context(&self, ctx: &egui::Context) {
        let mut guard = self
            .wake_ctx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.is_none() {
            *guard = Some(ctx.clone());
        }
    }

    /// Returns the number of pending ACP permission requests awaiting user approval.
    #[must_use]
    pub fn pending_permission_count(&self) -> usize {
        self.pending_permissions.len()
    }

    /// Returns `true` if there is at least one pending ACP permission request.
    #[must_use]
    pub fn has_pending_permission(&self) -> bool {
        !self.pending_permissions.is_empty()
    }

    /// Returns `true` if any AI Team overlay, dropdown, drawer, or expanded workspace is active.
    #[must_use]
    pub const fn is_any_ui_open(&self) -> bool {
        self.workspace_open || self.menu_open || !matches!(self.overlay, AiTeamOverlay::None)
    }

    /// Returns `true` when the AI Team panel is configured in docked right-drawer mode.
    #[must_use]
    pub const fn is_docked(&self) -> bool {
        self.docked
    }

    /// Returns `true` when the AI Team panel is open in full expanded workspace mode.
    #[must_use]
    pub const fn is_expanded(&self) -> bool {
        self.workspace_open && !self.docked
    }

    /// Switches between docked right drawer (`true`) and expanded full workspace (`false`).
    pub fn set_docked(&mut self, docked: bool) {
        self.docked = docked;
        if !docked {
            self.drawer_focused = true;
            self.rendered_drawer_width_px = None;
        }
    }

    /// Returns the active docked right-drawer width (in logical points) so `app.rs` can reflow
    /// `MacChromeLayout`'s `splits_rect` side-by-side. Returns `0.0` when closed or expanded.
    #[must_use]
    pub fn drawer_width(&self) -> f32 {
        if self.workspace_open && self.docked {
            self.rendered_drawer_width_px
                .unwrap_or(self.drawer_width_px)
        } else {
            0.0
        }
    }

    /// Returns the user's preferred docked drawer width in logical points (even when closed)
    /// so the host can persist it to `config.toml`.
    #[must_use]
    pub const fn preferred_drawer_width(&self) -> f32 {
        self.drawer_width_px
    }

    /// Sets the preferred docked drawer width (clamped to `MIN_DRAWER_WIDTH..=MAX_DRAWER_WIDTH`).
    pub fn set_drawer_width(&mut self, width: f32) {
        if width.is_finite() {
            self.drawer_width_px = width.clamp(MIN_DRAWER_WIDTH, MAX_DRAWER_WIDTH);
        }
    }

    /// Enables or disables automatic ACP connection of disconnected ready agents on prompt send.
    pub fn set_auto_connect(&mut self, enabled: bool) {
        self.auto_connect = enabled;
    }

    /// Returns whether automatic ACP connection on send is enabled.
    #[must_use]
    pub const fn auto_connect(&self) -> bool {
        self.auto_connect
    }

    /// Returns a shared handle to the mandatory [`ComplianceGuard`] so other AI surfaces
    /// (such as `CodeAssistController`) share global Safe Mode [`vimrs_agents::RateGuard`] budgets.
    #[must_use]
    pub fn compliance_guard(&self) -> Arc<ComplianceGuard> {
        Arc::clone(&self.compliance)
    }

    /// Returns `true` if the AI Team UI should capture keyboard input instead of forwarding
    /// keystrokes to the underlying code editor.
    ///
    /// - Always `true` when the topbar dropdown menu, team switcher, a modal overlay, or the
    ///   expanded full workspace is open (so `Esc` cleanly dismisses menus and modals).
    /// - In docked right-drawer mode, `true` only while the drawer has keyboard focus (allowing
    ///   seamless side-by-side code editing when the user clicks back on the editor splits).
    #[must_use]
    pub const fn captures_keyboard(&self) -> bool {
        if self.menu_open
            || !matches!(self.overlay, AiTeamOverlay::None)
            || self.team_switcher_open
            || self.target_menu_open
        {
            return true;
        }
        if !self.workspace_open {
            return false;
        }
        !self.docked || self.drawer_focused
    }

    /// Toggles the AI Team panel (opens docked right drawer by default; focuses composer).
    pub fn toggle(&mut self) {
        self.workspace_open = !self.workspace_open;
        self.menu_open = false;
        self.header_menu_anchor = None;
        self.team_switcher_open = false;
        self.target_menu_open = false;
        if self.workspace_open {
            self.drawer_focused = true;
            self.focus_composer_next_frame = true;
            self.compliance.rate_guard().record_user_interaction();
            self.refresh_discovered_teams();
            self.refresh_detected_providers();
        } else {
            self.drawer_focused = false;
            self.rendered_drawer_width_px = None;
        }
    }

    /// Backward-compatible alias for [`Self::toggle`] (`:Agents`).
    pub fn toggle_workspace(&mut self) {
        self.toggle();
    }

    /// Opens the AI Team drawer on the Chat tab with an attached editor [`CodeContext`]
    /// (wired to `Ctrl+Shift+L` "Send selection to AI Team") and focuses the composer.
    pub fn open_with_context(&mut self, context: CodeContext) {
        self.attached_context = Some(context);
        self.workspace_open = true;
        self.active_tab = AiTeamTab::Chat;
        self.menu_open = false;
        self.drawer_focused = true;
        self.focus_composer_next_frame = true;
        self.compliance.rate_guard().record_user_interaction();
        self.refresh_discovered_teams();
    }

    /// Opens the AI Team drawer directly on the Local Skills tab and reloads local `SKILL.md`s.
    pub fn open_skills_tab(&mut self) {
        self.workspace_open = true;
        self.active_tab = AiTeamTab::Skills;
        self.menu_open = false;
        self.drawer_focused = true;
        self.reload_skills();
    }

    /// Returns `true` when the chat composer's `@` or `/` autocomplete popover is currently open
    /// and not dismissed for the current `composer_text`.
    #[must_use]
    pub fn has_active_composer_autocomplete(&self) -> bool {
        if !self.workspace_open || self.active_tab != AiTeamTab::Chat {
            return false;
        }
        if self.composer_autocomplete.dismissed_text.as_deref() == Some(self.composer_text.as_str())
        {
            return false;
        }
        let members = self.team.members_in_channel(&self.active_channel);
        ai_team_chat::compute_composer_popup(&self.composer_text, &members, &self.skills)
            .is_some_and(|p| !p.is_empty())
    }

    /// Dismisses the topmost active AI Team UI layer on `Escape`.
    ///
    /// Dismisses an active `@`/`/` composer autocomplete popover *before* unfocusing the drawer so
    /// pressing `Esc` in autocomplete keeps keyboard focus safely inside the AI Team composer
    /// (preventing follow-up `Ctrl+A` / `BackSpace` from leaking into the editor buffer).
    ///
    /// Returns `true` if a layer was dismissed.
    pub fn dismiss_top_layer(&mut self) -> bool {
        if !matches!(self.overlay, AiTeamOverlay::None) {
            self.overlay = AiTeamOverlay::None;
            self.skills_ui.preview_skill_name = None;
            return true;
        }
        if self.team_switcher_open {
            self.team_switcher_open = false;
            return true;
        }
        if self.target_menu_open {
            self.target_menu_open = false;
            return true;
        }
        if self.menu_open {
            self.menu_open = false;
            self.header_menu_anchor = None;
            return true;
        }
        if self.has_active_composer_autocomplete() {
            self.composer_autocomplete.dismissed_text = Some(self.composer_text.clone());
            self.focus_composer_next_frame = true;
            return true;
        }
        if self.workspace_open && !self.docked {
            self.docked = true;
            return true;
        }
        if self.workspace_open && self.drawer_focused {
            self.drawer_focused = false;
            return true;
        }
        false
    }

    /// Reloads all local `SKILL.md` skills asynchronously on [`UiWorkerPool`] when attached,
    /// or synchronously in standalone unit tests.
    pub fn reload_skills(&mut self) -> usize {
        if self.pool_offload_io {
            if let Some(pool) = &self.worker_pool {
                let root = self.workspace_root.clone();
                let tx = self.ui_tx.clone();
                pool.spawn_blocking_io(move || {
                    let registry = SkillRegistry::discover(Some(&root));
                    let _ = tx.try_send(UiAsyncMessage::SkillsDiscovered(registry));
                });
                return self.skills.len();
            }
        }
        let count = self.skills.reload(Some(&self.workspace_root));
        self.skills_ui.prune_missing(&self.skills);
        count
    }

    /// Returns the discovered local [`SkillRegistry`].
    #[must_use]
    pub const fn skill_registry(&self) -> &SkillRegistry {
        &self.skills
    }

    /// Returns and resets the dirty flag indicating background skill discovery updated the
    /// registry since the previous frame.
    pub fn take_skills_dirty(&mut self) -> bool {
        let dirty = self.skills_dirty;
        self.skills_dirty = false;
        dirty
    }

    /// Returns the auto-detected local CLI providers.
    #[must_use]
    pub fn detected_providers(&self) -> &[DetectedProvider] {
        &self.detected_providers
    }

    /// Probes installed CLI providers asynchronously via `probe_installed_providers_verified` on
    /// [`UiWorkerPool`] when attached, or synchronously in standalone tests.
    pub fn refresh_detected_providers(&mut self) {
        if self.pool_offload_io {
            if let Some(pool) = &self.worker_pool {
                let compliance = Arc::clone(&self.compliance);
                let tx = self.ui_tx.clone();
                pool.spawn_io(async move {
                    let detected = probe_installed_providers_verified(&compliance).await;
                    let _ = tx.try_send(UiAsyncMessage::ProvidersDetected(detected));
                });
                return;
            }
        }
        self.detected_providers = probe_installed_providers_fast(&self.compliance);
    }

    /// Applies a Quick-Start [`TeamPresetId`] built strictly from installed, policy-allowed CLIs,
    /// optionally starting ACP connection immediately when `ctx` is provided.
    pub fn apply_quick_start_preset(&mut self, preset: TeamPresetId, ctx: Option<&egui::Context>) {
        self.refresh_detected_providers();
        let team = build_preset_team(preset, &self.detected_providers, self.team.safety);
        let title = preset.title();
        self.load_team(team);
        self.set_status_notice(format!("Loaded preset: {title}"));
        if let Some(egui_ctx) = ctx {
            self.connect_all_members(egui_ctx);
        }
    }

    /// Connects all installed, policy-allowed, currently disconnected team members via ACP.
    pub fn connect_all_members(&mut self, egui_ctx: &egui::Context) {
        let targets: Vec<String> = self
            .team
            .members
            .iter()
            .filter(|m| {
                let st = self
                    .member_status
                    .get(&m.name.to_lowercase())
                    .unwrap_or(&MemberRuntimeStatus::Disconnected);
                self.is_member_cli_installed(m)
                    && matches!(
                        st,
                        MemberRuntimeStatus::Disconnected | MemberRuntimeStatus::Error(_)
                    )
            })
            .map(|m| m.name.clone())
            .collect();

        if targets.is_empty() {
            let any_connected = self.connected_member_count() > 0;
            if any_connected {
                self.set_status_notice("All ready teammates are already connected.".to_string());
            } else {
                self.set_status_notice(
                    "No installed, policy-allowed CLI binaries found for this team.".to_string(),
                );
            }
            return;
        }

        let count = targets.len();
        for name in targets {
            self.connect_member(&name, egui_ctx);
        }
        self.set_status_notice(format!("Connecting {count} teammate(s) via ACP..."));
    }

    /// Immediately triggers **Stop All** across all active agents and runs (`:AgentStop`, `/stop`).
    pub fn stop_all(&mut self) {
        self.stop_controller.stop_all();
        self.is_running = false;
        self.active_step = 0;
        self.active_tool_label = None;
        if let Some(tx) = self.pipeline_telemetry_tx.take() {
            let mut snap = tx.borrow().clone();
            snap.active = false;
            snap.active_tool = None;
            snap.cancelled = true;
            let _ = tx.send(snap);
        }
        self.streaming_buffers.clear();
        {
            let pool = self
                .agent_pool
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for agent in pool.values() {
                agent.cancel();
            }
        }
        for status in self.member_status.values_mut() {
            if *status == MemberRuntimeStatus::Thinking {
                *status = MemberRuntimeStatus::Connected;
            }
        }
        let ch = self.active_channel.clone();
        self.push_system_entry(&ch, "Stopped all active agents (Stop All).");
        self.status_notice = Some("Stopped all active agents.".to_string());
    }

    /// Quietly cancels and shuts down all active agents without mutating UI timelines (for app exit).
    pub fn shutdown_on_exit(&mut self) {
        if let Some(task) = self.pipeline_task.take() {
            task.abort();
        }
        self.stop_controller.stop_all();
        self.is_running = false;
        self.active_step = 0;
        self.active_tool_label = None;
        if let Some(tx) = self.pipeline_telemetry_tx.take() {
            let mut snap = tx.borrow().clone();
            snap.active = false;
            snap.active_tool = None;
            snap.cancelled = true;
            let _ = tx.send(snap);
        }
        self.streaming_buffers.clear();
        self.shutdown_all_agents();
    }

    /// Toggles Safe Mode pause / resume.
    pub fn toggle_pause(&mut self) {
        let rg = self.compliance.rate_guard();
        let limits = self.default_rate_limits();
        let snap = rg.snapshot(OfficialProvider::Agy, &limits);
        if snap.paused {
            rg.resume();
            self.status_notice = Some("Safe Mode resumed.".to_string());
        } else {
            rg.pause();
            self.status_notice = Some("Safe Mode paused.".to_string());
        }
    }

    /// Accesses the mandatory [`ComplianceGuard`].
    #[must_use]
    pub fn compliance(&self) -> &ComplianceGuard {
        &self.compliance
    }

    /// Accesses the active [`TeamConfig`].
    #[must_use]
    pub const fn team(&self) -> &TeamConfig {
        &self.team
    }

    /// Updates the team-wide collaboration mode and syncs it to the persistent [`TeamRoom`].
    pub fn set_team_mode(&mut self, mode: TeamMode) {
        self.team.mode = mode;
        if let Some(room_arc) = self.persistent_room.clone() {
            let locked = if let Ok(mut room) = room_arc.try_lock() {
                room.set_mode(None, mode);
                true
            } else {
                false
            };
            if !locked {
                if let Some(pool) = &self.worker_pool {
                    pool.spawn(async move {
                        let mut room = room_arc.lock().await;
                        room.set_mode(None, mode);
                    });
                }
            }
        }
        self.set_status_notice(format!("Switched team mode to {}", mode.as_str()));
    }

    pub(crate) fn set_status_notice(&mut self, notice: String) {
        self.status_notice = Some(notice);
    }

    pub(crate) fn select_channel(&mut self, channel: &str) {
        self.active_channel = channel.trim().trim_start_matches('#').to_string();
        self.session_manifest.active_channel = self.active_channel.clone();
        self.enqueue_manifest_save();
    }

    fn enqueue_manifest_save(&self) {
        if let Some(ptx) = &self.persist_tx {
            let _ = ptx.try_send(PersistJob::SaveManifest {
                store: self.session_store.clone(),
                manifest: self.session_manifest.clone(),
            });
        } else {
            let _ = self.session_store.save_manifest(&self.session_manifest);
        }
    }

    pub(crate) fn insert_skill_into_composer(&mut self, skill_name: &str) {
        let (mentions_prefix, _) = split_leading_mentions(&self.composer_text);
        let preserved = mentions_prefix.trim_end();
        if preserved.is_empty() {
            self.composer_text = format!("/{skill_name} ");
        } else {
            self.composer_text = format!("{preserved} /{skill_name} ");
        }
        self.composer_autocomplete.dismissed_text = None;
        self.focus_composer_next_frame = true;
    }

    /// Inserts `@<member_name> ` into the chat composer, switches to the Chat tab, and focuses it.
    pub fn insert_mention_into_composer(&mut self, member_name: &str) {
        let trimmed = member_name.trim();
        if trimmed.is_empty() {
            return;
        }
        if !self.composer_text.is_empty() && !self.composer_text.ends_with(' ') {
            self.composer_text.push(' ');
        }
        self.composer_text.push('@');
        self.composer_text.push_str(trimmed);
        self.composer_text.push(' ');
        self.active_tab = AiTeamTab::Chat;
        self.composer_autocomplete.dismissed_text = None;
        self.focus_composer_next_frame = true;
    }

    /// Invokes a local skill immediately on an optional target agent (or Auto when `None`).
    pub fn invoke_skill_on_agent(
        &mut self,
        skill_name: &str,
        target_agent: Option<&str>,
        args: &str,
        egui_ctx: &egui::Context,
    ) {
        let trimmed_args = args.trim();
        let command = match (
            target_agent.map(str::trim).filter(|s| !s.is_empty()),
            trimmed_args.is_empty(),
        ) {
            (Some(target), true) => format!("@{target} /{skill_name}"),
            (Some(target), false) => format!("@{target} /{skill_name} {trimmed_args}"),
            (None, true) => format!("/{skill_name}"),
            (None, false) => format!("/{skill_name} {trimmed_args}"),
        };
        self.workspace_open = true;
        self.active_tab = AiTeamTab::Chat;
        self.overlay = AiTeamOverlay::None;
        self.skills_ui.preview_skill_name = None;
        self.drawer_focused = true;
        self.composer_text = command;
        self.submit_composer(egui_ctx);
    }

    /// Disconnects a single connected team member, terminating its ACP child process cleanly.
    pub fn disconnect_member(&mut self, member_name: &str) {
        let key = member_name.to_lowercase();
        let removed = {
            let mut pool = self
                .agent_pool
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pool.remove(&key)
        };
        if let Some(agent) = removed {
            self.shutdown_agent_arc(agent);
        }
        self.streaming_buffers.retain(|(_, a), _| a != &key);
        if !matches!(
            self.member_status.get(&key),
            Some(MemberRuntimeStatus::BlockedByPolicy)
        ) {
            self.member_status
                .insert(key, MemberRuntimeStatus::Disconnected);
        }
        self.set_status_notice(format!("Disconnected '@{member_name}'"));
    }

    /// Removes a teammate from the active team (keeping at least one member).
    ///
    /// Returns `true` if the member was removed.
    pub fn remove_member(&mut self, member_name: &str) -> bool {
        if self.team.members.len() <= 1 {
            self.set_status_notice("Cannot remove the last teammate from a team.".to_string());
            return false;
        }
        let Some(pos) = self
            .team
            .members
            .iter()
            .position(|m| m.name.eq_ignore_ascii_case(member_name))
        else {
            return false;
        };
        let canonical = self.team.members[pos].name.clone();
        self.disconnect_member(&canonical);
        self.team.members.remove(pos);
        let key = canonical.to_lowercase();
        self.member_status.remove(&key);
        self.active_worktrees.remove(&key);
        if let ComposerTarget::Agent(ref cur) = self.composer_target {
            if cur.eq_ignore_ascii_case(&canonical) {
                self.composer_target = ComposerTarget::Auto;
            }
        }
        if let Some(ref target) = self.skills_ui.run_target_agent {
            if target.eq_ignore_ascii_case(&canonical) {
                self.skills_ui.run_target_agent = None;
            }
        }
        if let Some(hub) = &self.mcp_hub {
            hub.set_team(self.team.clone());
        }
        self.persistent_room = None;
        self.set_status_notice(format!("Removed teammate '@{canonical}'"));
        true
    }

    /// Saves the active team configuration to `.agents/teams/<name>.toml` off the UI thread when
    /// pooled, or synchronously in standalone tests.
    pub fn save_current_team(&mut self) {
        if self.pool_offload_io {
            if let Some(pool) = &self.worker_pool {
                let team = self.team.clone();
                let root = self.workspace_root.clone();
                let tx = self.ui_tx.clone();
                pool.spawn_blocking_io(move || {
                    let res = match team.save_to_workspace(&root) {
                        Ok(path) => {
                            let name = path
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("team.toml")
                                .to_owned();
                            if let Ok(list) = TeamConfig::list_in_workspace(&root) {
                                let _ = tx.try_send(UiAsyncMessage::TeamsDiscovered(list));
                            }
                            Ok(name)
                        }
                        Err(err) => Err(err.to_string()),
                    };
                    let _ = tx.try_send(UiAsyncMessage::TeamSaved { file_name: res });
                });
                return;
            }
        }
        match self.team.save_to_workspace(&self.workspace_root) {
            Ok(path) => {
                self.refresh_discovered_teams();
                let name = path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("team.toml");
                self.set_status_notice(format!("Saved team to .agents/teams/{name}"));
            }
            Err(err) => {
                self.set_status_notice(format!("Failed to save team: {err}"));
            }
        }
    }

    fn shutdown_agent_arc(&self, agent: Arc<ManagedAgent>) {
        agent.cancel();
        if let Ok(owned) = Arc::try_unwrap(agent) {
            if let Some(pool) = self.worker_pool.as_ref() {
                pool.spawn(async move {
                    owned.shutdown().await;
                });
            }
            // Otherwise dropping `owned` terminates the child via `kill_on_drop(true)`.
        }
    }

    fn shutdown_all_agents(&mut self) {
        let drained: Vec<Arc<ManagedAgent>> = {
            let mut pool = self
                .agent_pool
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pool.drain().map(|(_, agent)| agent).collect()
        };
        for agent in drained {
            self.shutdown_agent_arc(agent);
        }
    }

    pub(crate) fn connected_member_count(&self) -> usize {
        self.member_status
            .values()
            .filter(|st| {
                matches!(
                    st,
                    MemberRuntimeStatus::Connected | MemberRuntimeStatus::Thinking
                )
            })
            .count()
    }

    pub(crate) fn is_member_cli_installed(&self, member: &TeamMember) -> bool {
        if let Some(prov) = member.inferred_provider() {
            if let Some(det) = self.detected_providers.iter().find(|d| d.provider == prov) {
                return det.installed;
            }
        }
        find_in_path(&member.command).is_some()
    }

    /// Connects a shared [`StagedDiffStore`] so MCP `patch_file` / `read_file` coordinate directly
    /// with the editor's inline diff overlay.
    pub fn set_staged_diffs(&mut self, store: Arc<RwLock<StagedDiffStore>>) {
        if let Some(hub) = &self.mcp_hub {
            hub.set_staged_diffs(Arc::clone(&store));
        }
        self.staged_diffs = store;
    }

    /// Attaches a live `watch` telemetry receiver from an active single-agent tool loop.
    pub fn set_single_agent_telemetry(
        &mut self,
        rx: Option<watch::Receiver<AgentTelemetrySnapshot>>,
    ) {
        self.single_agent_telemetry = rx;
    }

    /// Returns `true` while either an AI Team run or a single-agent tool loop is active.
    #[must_use]
    pub fn is_task_running(&self) -> bool {
        self.is_running
            || self
                .single_agent_telemetry
                .as_ref()
                .is_some_and(|rx| rx.borrow().active)
    }

    /// Returns a lock-free [`AgentTelemetrySnapshot`] for rendering the floating Live Telemetry Bar.
    #[must_use]
    pub fn live_telemetry(&self) -> AgentTelemetrySnapshot {
        let (staged_files, staged_hunks) = {
            let store = self
                .staged_diffs
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (store.staged_file_count(), store.total_pending_hunks())
        };

        if let Some(rx) = &self.single_agent_telemetry {
            let mut snap = rx.borrow().clone();
            snap.staged_files = staged_files;
            snap.staged_hunks = staged_hunks;
            if snap.active || snap.staged_hunks > 0 {
                return snap;
            }
        }

        AgentTelemetrySnapshot {
            active: self.is_running,
            step: self.active_step.max(u32::from(self.is_running)),
            max_steps: self.team.limits.max_turns.max(1),
            active_tool: self.active_tool_label.clone(),
            prompt_tokens: 0,
            completion_tokens: 0,
            staged_files,
            staged_hunks,
            diagnostics_count: 0,
            cancelled: false,
        }
    }

    /// Updates the active [`SecurityPolicy`] and [`EnterpriseConfig`] propagated from layered
    /// user + project `.vimrs/config.toml` configuration.
    pub fn set_security_and_enterprise(
        &mut self,
        policy: SecurityPolicy,
        enterprise: EnterpriseConfig,
    ) {
        if let Some(hub) = &self.mcp_hub {
            hub.set_security_policy(policy.clone());
        }
        if let Some(gate) = &self.shell_gate {
            gate.set_require_confirmation(policy.require_shell_confirmation());
            gate.set_redact_output(policy.redact_outgoing_secrets());
        }
        self.security_policy = policy;
        self.enterprise_config = enterprise;
    }

    /// Returns the active [`EnterpriseConfig`] loaded from layered configuration.
    #[must_use]
    pub const fn enterprise_config(&self) -> &EnterpriseConfig {
        &self.enterprise_config
    }

    /// Ensures the shared bounded worker pool, embedded `rmcp` hub, and human-in-the-loop shell
    /// execution gate exist without blocking on I/O.
    fn ensure_worker_and_mcp(&mut self) -> Result<Arc<UiWorkerPool>, String> {
        let pool = self
            .worker_handle()
            .ok_or_else(|| "Failed to initialize shared async worker pool".to_string())?;
        if self.shell_gate.is_none() {
            let (gate, mut gate_rx) =
                ShellExecutionGate::channel(DEFAULT_SHELL_GATE_CHANNEL_CAPACITY);
            gate.set_require_confirmation(self.security_policy.require_shell_confirmation());
            gate.set_redact_output(self.security_policy.redact_outgoing_secrets());
            let ui_tx = self.ui_tx.clone();
            let wake_ctx = Arc::clone(&self.wake_ctx);
            let fwd = pool.spawn_supervised("shell-gate-forwarder", async move {
                while let Some(pending) = gate_rx.recv().await {
                    if ui_tx
                        .send(UiAsyncMessage::ShellApproval(Box::new(pending)))
                        .await
                        .is_err()
                    {
                        break;
                    }
                    if let Some(ctx) = wake_ctx
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone()
                    {
                        ctx.request_repaint();
                    }
                }
            });
            self.shell_gate = Some(gate);
            self.shell_gate_fwd_task = Some(fwd);
        }
        if self.mcp_hub.is_none() {
            let hub = Arc::new(RoomMcpHub::new(
                self.team.clone(),
                Arc::clone(&self.compliance),
            ));
            hub.set_workspace_root(self.workspace_root.clone());
            hub.set_security_policy(self.security_policy.clone());
            hub.set_staged_diffs(Arc::clone(&self.staged_diffs));
            hub.set_repo_map(self.repo_map.clone());
            if let Some(gate) = &self.shell_gate {
                hub.set_shell_gate(gate.clone());
            }
            self.mcp_hub = Some(hub);
        }
        Ok(pool)
    }

    /// Returns (or initializes) the persistent [`TeamRoom`] without synchronous disk hydration when
    /// pooled; async workers hydrate from JSONL off the UI thread.
    fn ensure_persistent_room(&mut self) -> Arc<tokio::sync::Mutex<TeamRoom>> {
        if let Some(existing) = &self.persistent_room {
            return Arc::clone(existing);
        }
        let mut room = TeamRoom::new(self.team.clone(), Arc::clone(&self.compliance));
        if !self.pool_offload_io {
            let cap = self
                .team
                .limits
                .max_messages_in_ram
                .clamp(1, MAX_MESSAGES_IN_RAM);
            for ch in &self.team.channels {
                let ch_name = ch.normalized_name();
                if let Ok((ctx, _)) =
                    self.session_store
                        .restore_channel_context(&self.team.name, ch_name, cap)
                {
                    room.hydrate_channel(ch_name, ctx);
                }
            }
            self.room_hydrated.store(true, Ordering::Release);
        }
        let arc = Arc::new(tokio::sync::Mutex::new(room));
        self.persistent_room = Some(Arc::clone(&arc));
        arc
    }

    /// Drains any pending background async messages into bounded UI state (non-blocking).
    pub fn poll_events(&mut self) {
        let mut pending = Vec::new();
        while let Ok(msg) = self.ui_rx.try_recv() {
            pending.push(msg);
        }
        for msg in pending {
            self.handle_async_message(msg);
        }
    }

    #[allow(clippy::too_many_lines)]
    fn handle_async_message(&mut self, msg: UiAsyncMessage) {
        match msg {
            UiAsyncMessage::Agent(evt) => self.handle_agent_event(evt),
            UiAsyncMessage::Room(evt) => self.handle_room_event(evt),
            UiAsyncMessage::Permission(perm) => {
                let perm = *perm;
                let id = self.next_perm_id;
                self.next_perm_id = self.next_perm_id.saturating_add(1);
                let tool_title = perm
                    .request
                    .tool_call
                    .fields
                    .title
                    .clone()
                    .unwrap_or_else(|| "Tool Call Permission Request".to_string());
                let detail_preview = perm
                    .request
                    .tool_call
                    .fields
                    .raw_input
                    .as_ref()
                    .map(|v| {
                        truncate_with_head_tail_summary(&v.to_string(), 180).into_owned()
                    })
                    .unwrap_or_default();
                let (working_dir, shell_command) =
                    match extract_shell_command_preview(&perm.request, &perm.working_dir) {
                        Some((cwd, cmd)) => (cwd, Some(cmd)),
                        None => (perm.working_dir.clone(), None),
                    };
                self.pending_permissions.push(PendingPermissionCard {
                    id,
                    agent_name: perm.agent_name.clone(),
                    tool_title,
                    detail_preview,
                    working_dir,
                    shell_command,
                    source: PendingPermissionSource::Acp(Box::new(perm)),
                });
            }
            UiAsyncMessage::ShellApproval(pending) => {
                let pending = *pending;
                let id = self.next_perm_id;
                self.next_perm_id = self.next_perm_id.saturating_add(1);
                let agent_name = pending.request.agent_name.clone();
                let working_dir = pending.request.working_dir.clone();
                let formatted_cmd = pending.request.formatted_command();
                let detail_preview = pending.request.reason.clone().unwrap_or_default();
                self.pending_permissions.push(PendingPermissionCard {
                    id,
                    agent_name,
                    tool_title: "Run Shell Command (run_command)".to_string(),
                    detail_preview,
                    working_dir,
                    shell_command: Some(formatted_cmd),
                    source: PendingPermissionSource::ShellGate(pending),
                });
            }
            UiAsyncMessage::SecurityNotice { channel, notice } => {
                self.push_system_entry(&channel, &notice);
                self.set_status_notice(notice);
            }
            UiAsyncMessage::MemberConnected {
                name,
                version,
                session_id,
                resumed,
                worktree,
            } => {
                self.member_status
                    .insert(name.to_lowercase(), MemberRuntimeStatus::Connected);
                let (wt_path, wt_branch) = match &worktree {
                    Some(wt) => (Some(wt.path.clone()), Some(wt.branch.clone())),
                    None => (None, None),
                };
                if let Some(wt) = worktree {
                    self.active_worktrees.insert(name.to_lowercase(), wt);
                }
                self.session_manifest.record_agent_session(
                    name.clone(),
                    session_id.clone(),
                    wt_path,
                    wt_branch.clone(),
                );
                self.enqueue_manifest_save();

                let resume_note = if resumed {
                    format!("resumed session `{session_id}`")
                } else {
                    format!("new session `{session_id}`")
                };
                let wt_note = wt_branch
                    .map(|b| format!(" | worktree `{b}`"))
                    .unwrap_or_default();
                let ch = self.active_channel.clone();
                self.push_system_entry(
                    &ch,
                    &format!("Connected '{name}' ({version}) — {resume_note}{wt_note}"),
                );
            }
            UiAsyncMessage::MemberConnectFailed { name, error } => {
                self.member_status.insert(
                    name.to_lowercase(),
                    MemberRuntimeStatus::Error(error.clone()),
                );
                let ch = self.active_channel.clone();
                self.push_system_entry(&ch, &format!("Failed to connect '{name}': {error}"));
            }
            UiAsyncMessage::RunDone {
                channel,
                summary_text,
            } => {
                self.is_running = false;
                self.active_step = 0;
                self.active_tool_label = None;
                self.pipeline_task = None;
                if let Some(tx) = self.pipeline_telemetry_tx.take() {
                    let mut snap = tx.borrow().clone();
                    if snap.active {
                        snap.active = false;
                        snap.active_tool = None;
                        let _ = tx.send(snap);
                    }
                }
                self.streaming_buffers.clear();
                if !summary_text.is_empty() {
                    self.push_system_entry(&channel, &summary_text);
                }
            }
            UiAsyncMessage::PipelineProgress {
                channel,
                role,
                detail,
            } => {
                self.active_step = self.active_step.saturating_add(1);
                self.active_tool_label = Some(detail.clone());
                let color = match role.as_str() {
                    "Planner" => SemanticColor::Accent,
                    "Coder" => SemanticColor::Success,
                    "Reviewer" => SemanticColor::Warning,
                    _ => SemanticColor::Accent,
                };
                let id = self.alloc_entry_id();
                self.push_timeline_entry(
                    &channel,
                    TimelineEntry {
                        id,
                        author_label: role,
                        author_role: "Pipeline".to_string(),
                        author_color: color,
                        kind: TimelineKind::Message {
                            text: detail,
                            depth: 0,
                            round: None,
                        },
                    },
                );
            }
            UiAsyncMessage::PipelineDone {
                channel,
                summary_markdown,
                is_error,
            } => {
                self.is_running = false;
                self.active_step = 0;
                self.active_tool_label = None;
                self.pipeline_task = None;
                if let Some(tx) = self.pipeline_telemetry_tx.take() {
                    let mut snap = tx.borrow().clone();
                    if snap.active {
                        snap.active = false;
                        snap.active_tool = None;
                        let _ = tx.send(snap);
                    }
                }
                self.streaming_buffers.clear();
                if !summary_markdown.is_empty() {
                    if is_error {
                        self.push_system_entry(&channel, &summary_markdown);
                        let first_line = summary_markdown
                            .lines()
                            .next()
                            .unwrap_or("Structured Pipeline error");
                        self.set_status_notice(first_line.to_owned());
                    } else {
                        let id = self.alloc_entry_id();
                        self.push_timeline_entry(
                            &channel,
                            TimelineEntry {
                                id,
                                author_label: "AI Pipeline".to_string(),
                                author_role: "Summary".to_string(),
                                author_color: SemanticColor::Success,
                                kind: TimelineKind::Message {
                                    text: summary_markdown,
                                    depth: 0,
                                    round: None,
                                },
                            },
                        );
                    }
                }
            }
            UiAsyncMessage::SkillsDiscovered(registry) => {
                self.skills = registry;
                self.skills_ui.prune_missing(&self.skills);
                self.skills_dirty = true;
            }
            UiAsyncMessage::ProvidersDetected(detected) => {
                self.detected_providers = detected;
            }
            UiAsyncMessage::TeamsDiscovered(list) => {
                self.discovered_teams = list;
            }
            UiAsyncMessage::TeamSaved { file_name } => match file_name {
                Ok(name) => {
                    self.set_status_notice(format!("Saved team to .agents/teams/{name}"));
                }
                Err(err) => {
                    self.set_status_notice(format!("Failed to save team: {err}"));
                }
            },
            UiAsyncMessage::WorkspaceLoaded {
                team_name,
                manifest,
                restored_channels,
            } => {
                if self.team.name == team_name {
                    if let Some(m) = manifest {
                        self.session_manifest = m;
                        if self
                            .team
                            .find_channel(&self.session_manifest.active_channel)
                            .is_some()
                        {
                            self.active_channel = self.session_manifest.active_channel.clone();
                        }
                    }
                    self.apply_restored_channels(restored_channels);
                }
            }
            UiAsyncMessage::ToolCardPathResolved {
                channel,
                card_id,
                path,
            } => {
                let ch_key = channel.to_lowercase();
                if let Some(list) = self.timelines.get_mut(&ch_key) {
                    if let Some(card) = list.iter_mut().rev().find_map(|entry| {
                        if let TimelineKind::ToolCard(card) = &mut entry.kind {
                            if card.id == card_id {
                                return Some(card);
                            }
                        }
                        None
                    }) {
                        card.resolved_path = Some(path);
                    }
                }
            }
        }
    }

    fn handle_agent_event(&mut self, evt: AgentEvent) {
        let ch = self.active_channel.clone();
        match evt {
            AgentEvent::Update {
                agent_name, update, ..
            } => match *update {
                SessionUpdate::ToolCall(tc) => {
                    self.active_tool_label = Some(format!("{agent_name}: {}", tc.title));
                    let card_id = tc.tool_call_id.to_string();
                    let status = format!("{:?}", tc.status);
                    let lines = extract_tool_call_lines(&tc.content);
                    let joined = lines.join("\n");
                    self.tool_logs.push_truncated(
                        &card_id,
                        &agent_name,
                        &tc.title,
                        &status,
                        &joined,
                    );
                    let resolved_path =
                        self.resolve_or_schedule_tool_path(&ch, &card_id, &tc.title, &lines);
                    let card = ToolDiffCard {
                        id: card_id,
                        title: tc.title,
                        status,
                        lines,
                        resolved_path,
                        expanded: false,
                    };
                    self.push_tool_card(&ch, &agent_name, card);
                }
                SessionUpdate::ToolCallUpdate(upd) => {
                    let upd_id = upd.tool_call_id.to_string();
                    let new_title = upd.fields.title;
                    let new_status = upd.fields.status.map(|s| format!("{s:?}"));
                    let new_lines = upd.fields.content.as_deref().map(extract_tool_call_lines);

                    let ch_key = ch.to_lowercase();
                    let mut async_lookup_args: Option<(String, Vec<String>)> = None;
                    let updated_in_place = self
                        .timelines
                        .get_mut(&ch_key)
                        .and_then(|list| {
                            list.iter_mut().rev().find_map(|entry| {
                                if let TimelineKind::ToolCard(card) = &mut entry.kind {
                                    if card.id == upd_id {
                                        return Some(card);
                                    }
                                }
                                None
                            })
                        })
                        .map(|existing| {
                            let mut path_dirty = false;
                            if let Some(ref title) = new_title {
                                existing.title.clone_from(title);
                                path_dirty = true;
                            }
                            if let Some(ref status) = new_status {
                                existing.status.clone_from(status);
                            }
                            if let Some(ref lines) = new_lines {
                                if !lines.is_empty() {
                                    existing.lines.clone_from(lines);
                                    path_dirty = true;
                                }
                            }
                            let joined = existing.lines.join("\n");
                            self.tool_logs.push_truncated(
                                &upd_id,
                                &agent_name,
                                &existing.title,
                                &existing.status,
                                &joined,
                            );
                            if (path_dirty || existing.resolved_path.is_none())
                                && existing.resolved_path.is_none()
                            {
                                async_lookup_args =
                                    Some((existing.title.clone(), existing.lines.clone()));
                            }
                        })
                        .is_some();

                    if let Some((title, lines)) = async_lookup_args {
                        if let Some(found) =
                            self.resolve_or_schedule_tool_path(&ch, &upd_id, &title, &lines)
                        {
                            if let Some(list) = self.timelines.get_mut(&ch_key) {
                                if let Some(card) = list.iter_mut().rev().find_map(|entry| {
                                    if let TimelineKind::ToolCard(c) = &mut entry.kind {
                                        if c.id == upd_id {
                                            return Some(c);
                                        }
                                    }
                                    None
                                }) {
                                    card.resolved_path = Some(found);
                                }
                            }
                        }
                    } else if !updated_in_place {
                        let title = new_title.unwrap_or_else(|| format!("Tool {upd_id}"));
                        let status = new_status.unwrap_or_else(|| "Updated".to_string());
                        let lines = new_lines.unwrap_or_default();
                        let joined = lines.join("\n");
                        self.tool_logs.push_truncated(
                            &upd_id,
                            &agent_name,
                            &title,
                            &status,
                            &joined,
                        );
                        let resolved_path =
                            self.resolve_or_schedule_tool_path(&ch, &upd_id, &title, &lines);
                        let card = ToolDiffCard {
                            id: upd_id,
                            title,
                            status,
                            lines,
                            resolved_path,
                            expanded: false,
                        };
                        self.push_tool_card(&ch, &agent_name, card);
                    }
                }
                SessionUpdate::Plan(plan) => {
                    self.plan_items.retain(|p| p.agent != agent_name);
                    for entry in plan.entries.into_iter().take(MAX_PLAN_ITEMS) {
                        let status = match entry.status {
                            PlanEntryStatus::Completed => PlanItemStatus::Completed,
                            PlanEntryStatus::InProgress => PlanItemStatus::InProgress,
                            _ => PlanItemStatus::Pending,
                        };
                        self.plan_items.push(PlanTaskItem {
                            content: entry.content,
                            status,
                            agent: agent_name.clone(),
                        });
                    }
                    if self.plan_items.len() > MAX_PLAN_ITEMS {
                        let drop_count = self.plan_items.len() - MAX_PLAN_ITEMS;
                        self.plan_items.drain(..drop_count);
                    }
                }
                _ => {}
            },
            AgentEvent::RateLimited {
                agent_name,
                backoff,
                ..
            } => {
                self.push_system_entry(
                    &ch,
                    &format!(
                        "Safe Mode Rate Guard: '{agent_name}' hit 429 — backing off {backoff:?}"
                    ),
                );
            }
            AgentEvent::Exited { agent_name, reason } => {
                let key = agent_name.to_lowercase();
                let evicted = {
                    let mut pool = self
                        .agent_pool
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    pool.remove(&key)
                };
                if let Some(agent) = evicted {
                    self.shutdown_agent_arc(agent);
                }
                self.streaming_buffers.retain(|(_, a), _| a != &key);
                self.member_status
                    .insert(key, MemberRuntimeStatus::Disconnected);
                let note = reason.unwrap_or_else(|| "disconnected".to_string());
                self.push_system_entry(&ch, &format!("'{agent_name}' exited ({note})"));
            }
            _ => {}
        }
    }

    pub(crate) fn handle_room_event(&mut self, evt: RoomEvent) {
        match evt {
            RoomEvent::MessagePosted { channel, message } => {
                if let Some(ptx) = &self.persist_tx {
                    let _ = ptx.try_send(PersistJob::AppendRoomMessage {
                        store: self.session_store.clone(),
                        team_name: self.team.name.clone(),
                        message: message.clone(),
                    });
                } else {
                    let _ = self
                        .session_store
                        .append_room_message(&self.team.name, &message);
                }
                if let MessageAuthor::Agent { ref name, .. } = message.author {
                    self.streaming_buffers
                        .remove(&(channel.to_lowercase(), name.to_lowercase()));
                }
                let (label, role, color) = match message.author {
                    MessageAuthor::User(u) => (u, "User".to_string(), SemanticColor::Accent),
                    MessageAuthor::Agent { name, role } => {
                        let c = self
                            .team
                            .find_member(&name)
                            .and_then(|m| parse_hex_color32(&m.color))
                            .map_or(SemanticColor::Success, SemanticColor::Member);
                        (name, role, c)
                    }
                    MessageAuthor::System => (
                        "Safe Mode".to_string(),
                        String::new(),
                        SemanticColor::Warning,
                    ),
                };
                let entry_id = self.alloc_entry_id();
                self.push_timeline_entry(
                    &channel,
                    TimelineEntry {
                        id: entry_id,
                        author_label: label,
                        author_role: role,
                        author_color: color,
                        kind: TimelineKind::Message {
                            text: truncate_with_head_tail_summary(
                                &message.content,
                                MAX_ACTIVE_TURN_BYTES,
                            )
                            .into_owned(),
                            depth: message.depth,
                            round: message.round,
                        },
                    },
                );
            }
            RoomEvent::TurnStarted { channel, agent, .. } => {
                self.member_status
                    .insert(agent.to_lowercase(), MemberRuntimeStatus::Thinking);
                self.streaming_buffers.insert(
                    (channel.to_lowercase(), agent.to_lowercase()),
                    String::new(),
                );
            }
            RoomEvent::TurnChunk {
                channel,
                agent,
                text_delta,
            } => {
                self.member_status
                    .insert(agent.to_lowercase(), MemberRuntimeStatus::Thinking);
                let buf = self
                    .streaming_buffers
                    .entry((channel.to_lowercase(), agent.to_lowercase()))
                    .or_default();
                buf.push_str(&text_delta);
                if buf.len() > MAX_ACTIVE_TURN_BYTES {
                    let bounded =
                        truncate_with_head_tail_summary(buf, MAX_ACTIVE_TURN_BYTES).into_owned();
                    *buf = bounded;
                }
            }
            RoomEvent::TurnCompleted { channel, agent, .. } => {
                let key = agent.to_lowercase();
                self.streaming_buffers
                    .remove(&(channel.to_lowercase(), key.clone()));
                if matches!(
                    self.member_status.get(&key),
                    Some(MemberRuntimeStatus::Thinking)
                ) {
                    self.member_status
                        .insert(key, MemberRuntimeStatus::Connected);
                }
            }
            RoomEvent::SkillInvoked {
                channel,
                skill_name,
                targets,
            } => {
                let target_list = if targets.is_empty() {
                    "team".to_string()
                } else {
                    targets.join(", ")
                };
                let id = self.alloc_entry_id();
                self.push_timeline_entry(
                    &channel,
                    TimelineEntry {
                        id,
                        author_label: "Skill".to_string(),
                        author_role: String::new(),
                        author_color: SemanticColor::Accent,
                        kind: TimelineKind::Message {
                            text: format!("Invoked skill /{skill_name} -> {target_list}"),
                            depth: 0,
                            round: None,
                        },
                    },
                );
            }
            RoomEvent::GuardBlocked {
                channel,
                agent,
                reason,
            } => {
                self.push_system_entry(&channel, &format!("Safe Mode blocked '{agent}': {reason}"));
            }
            RoomEvent::AgentTimedOut {
                channel,
                agent,
                timeout,
            } => {
                let key = agent.to_lowercase();
                self.streaming_buffers
                    .remove(&(channel.to_lowercase(), key.clone()));
                if matches!(
                    self.member_status.get(&key),
                    Some(MemberRuntimeStatus::Thinking)
                ) {
                    self.member_status
                        .insert(key, MemberRuntimeStatus::Connected);
                }
                self.push_system_entry(
                    &channel,
                    &format!("'{agent}' timed out after {timeout:?} (Loop Guard)"),
                );
            }
            RoomEvent::StoppedAll { channel } => {
                self.is_running = false;
                self.streaming_buffers.clear();
                self.push_system_entry(&channel, "Stopped all active agents (Stop All).");
            }
            RoomEvent::Delegated {
                channel,
                from,
                to,
                depth,
            } => {
                self.push_system_entry(
                    &channel,
                    &format!("'{from}' delegated to '{to}' (depth {depth})"),
                );
            }
            RoomEvent::RunFinished { .. } => {
                self.is_running = false;
                self.streaming_buffers.clear();
            }
        }
    }

    fn alloc_entry_id(&mut self) -> u64 {
        let id = self.next_entry_id;
        self.next_entry_id = self.next_entry_id.saturating_add(1);
        id
    }

    /// Appends a timeline entry to `channel`, strictly capping RAM at BOTH `MAX_MESSAGES_IN_RAM`
    /// (500) and `MAX_CHANNEL_RAM_BYTES` (2 MiB).
    pub fn push_timeline_entry(&mut self, channel: &str, entry: TimelineEntry) {
        let key = channel.to_lowercase();
        let cap = self
            .team
            .limits
            .max_messages_in_ram
            .clamp(1, MAX_MESSAGES_IN_RAM);
        let weight = entry_ram_bytes(&entry);
        let list = self.timelines.entry(key.clone()).or_default();
        let total_b = self.timeline_bytes.entry(key.clone()).or_insert(0);
        while list.len() >= cap
            || (!list.is_empty() && total_b.saturating_add(weight) > MAX_CHANNEL_RAM_BYTES)
        {
            if let Some(old) = list.pop_front() {
                *total_b = total_b.saturating_sub(entry_ram_bytes(&old));
                let ev = self.evicted_counts.entry(key.clone()).or_insert(0);
                *ev = ev.saturating_add(1);
            } else {
                break;
            }
        }
        *total_b = total_b.saturating_add(weight);
        list.push_back(entry);
    }

    pub(crate) fn push_system_entry(&mut self, channel: &str, text: &str) {
        let id = self.alloc_entry_id();
        self.push_timeline_entry(
            channel,
            TimelineEntry {
                id,
                author_label: "Safe Mode".to_string(),
                author_role: String::new(),
                author_color: SemanticColor::Warning,
                kind: TimelineKind::Message {
                    text: text.to_string(),
                    depth: 0,
                    round: None,
                },
            },
        );
    }

    fn push_tool_card(&mut self, channel: &str, agent_name: &str, card: ToolDiffCard) {
        let color = self
            .team
            .find_member(agent_name)
            .and_then(|m| parse_hex_color32(&m.color))
            .map_or(SemanticColor::Accent, SemanticColor::Member);
        let id = self.alloc_entry_id();
        self.push_timeline_entry(
            channel,
            TimelineEntry {
                id,
                author_label: agent_name.to_string(),
                author_role: "Tool".to_string(),
                author_color: color,
                kind: TimelineKind::ToolCard(card),
            },
        );
    }

    /// Resolves a pending permission or shell execution confirmation card with `Allow` or `Deny`.
    pub fn respond_permission(&mut self, card_id: u64, decision: PermissionDecision) {
        self.compliance.rate_guard().record_user_interaction();
        if let Some(idx) = self
            .pending_permissions
            .iter()
            .position(|c| c.id == card_id)
        {
            let card = self.pending_permissions.remove(idx);
            let label = match decision {
                PermissionDecision::Allow | PermissionDecision::AllowAlways => "Allowed",
                PermissionDecision::Deny | PermissionDecision::DenyAlways => "Denied",
            };
            let ch = self.active_channel.clone();
            let notice = if let Some(cmd) = &card.shell_command {
                format!(
                    "Shell command `{cmd}` in `{}` for '{}': {label}",
                    card.working_dir.display(),
                    card.agent_name
                )
            } else {
                format!(
                    "Permission '{}' for '{}': {label}",
                    card.tool_title, card.agent_name
                )
            };
            card.respond(decision);
            self.push_system_entry(&ch, &notice);
        }
    }

    /// Switches active team, shuts down any live agents from the previous team, restores
    /// persisted JSONL tail (<= 500 messages/channel) and session resume manifest, resets the
    /// persistent [`TeamRoom`], and updates member status.
    pub fn load_team(&mut self, team: TeamConfig) {
        if self.is_running {
            self.stop_controller.stop_all();
            self.is_running = false;
        }
        if let Some(task) = self.pipeline_task.take() {
            task.abort();
        }
        if let Some(tx) = self.pipeline_telemetry_tx.take() {
            let mut snap = tx.borrow().clone();
            snap.active = false;
            snap.active_tool = None;
            snap.cancelled = true;
            let _ = tx.send(snap);
        }
        self.shutdown_all_agents();
        for card in self.pending_permissions.drain(..) {
            card.respond(PermissionDecision::Deny);
        }
        self.plan_items.clear();
        self.active_worktrees.clear();
        self.composer_target = ComposerTarget::Auto;
        self.skills_ui.run_target_agent = None;

        self.active_channel = team
            .channels
            .first()
            .map(|c| c.normalized_name().to_string())
            .unwrap_or_else(|| "general".to_string());
        if let Some(hub) = &self.mcp_hub {
            hub.set_team(team.clone());
        }
        self.team = team;
        self.timelines.clear();
        self.timeline_bytes.clear();
        self.evicted_counts.clear();
        self.streaming_buffers.clear();
        self.member_status.clear();
        self.persistent_room = None;
        self.room_hydrated.store(false, Ordering::Release);
        self.session_manifest = TeamSessionManifest::new(&self.team.name, &self.active_channel);
        self.sync_member_statuses_from_policy();

        if self.pool_offload_io && self.worker_pool.is_some() {
            self.restore_persisted_channels_async();
        } else {
            self.session_manifest = self
                .session_store
                .load_manifest(&self.team.name)
                .ok()
                .flatten()
                .unwrap_or_else(|| {
                    TeamSessionManifest::new(&self.team.name, &self.active_channel)
                });
            if self
                .team
                .find_channel(&self.session_manifest.active_channel)
                .is_some()
            {
                self.active_channel = self.session_manifest.active_channel.clone();
            }
            self.restore_persisted_channels();
        }
    }

    pub(crate) fn load_team_from_path(&mut self, path: &Path) {
        match TeamConfig::load_from_path(path) {
            Ok(team) => {
                let name = team.name.clone();
                self.load_team(team);
                self.set_status_notice(format!("Loaded team '{name}'"));
            }
            Err(err) => {
                self.set_status_notice(format!("Failed to load team file: {err}"));
            }
        }
    }

    pub(crate) fn commit_add_teammate(&mut self) {
        let decision = self
            .compliance
            .evaluate_policy(self.add_member_draft.provider, self.add_member_draft.auth);
        if !decision.is_allowed() {
            self.set_status_notice("Cannot add teammate: blocked by Safe Mode policy.".to_string());
            return;
        }
        let member = self.add_member_draft.to_team_member();
        if member.name.is_empty() {
            self.set_status_notice("Teammate handle cannot be empty.".to_string());
            return;
        }
        if self.team.find_member(&member.name).is_some() {
            self.set_status_notice(format!("Teammate '@{}' already exists.", member.name));
            return;
        }
        let name = member.name.clone();
        self.team.members.push(member);
        if let Some(hub) = &self.mcp_hub {
            hub.set_team(self.team.clone());
        }
        self.persistent_room = None;
        self.sync_member_statuses_from_policy();
        self.set_status_notice(format!("Added teammate '@{name}'"));
    }

    fn restore_persisted_channels_async(&self) {
        let Some(pool) = &self.worker_pool else {
            return;
        };
        let cap = self
            .team
            .limits
            .max_messages_in_ram
            .clamp(1, MAX_MESSAGES_IN_RAM);
        let channel_names: Vec<String> = self
            .team
            .channels
            .iter()
            .map(|c| c.normalized_name().to_string())
            .collect();
        let store = self.session_store.clone();
        let team_name = self.team.name.clone();
        let tx = self.ui_tx.clone();
        pool.spawn_blocking_io(move || {
            let manifest = store.load_manifest(&team_name).ok().flatten();
            let mut restored_channels = Vec::with_capacity(channel_names.len());
            for ch_name in channel_names {
                if let Ok(loaded) = store.load_tail(&team_name, &ch_name, cap) {
                    restored_channels.push((ch_name, loaded.archived_on_disk, loaded.messages));
                }
            }
            let _ = tx.try_send(UiAsyncMessage::WorkspaceLoaded {
                team_name,
                manifest,
                restored_channels,
            });
        });
    }

    fn apply_restored_channels(
        &mut self,
        restored: Vec<(String, u64, VecDeque<PersistedMessage>)>,
    ) {
        for (ch_name, archived_on_disk, messages) in restored {
            if archived_on_disk > 0 {
                self.evicted_counts
                    .insert(ch_name.to_lowercase(), archived_on_disk);
            }
            for msg in messages {
                let color = match msg.author_kind {
                    PersistedAuthorKind::User => SemanticColor::Accent,
                    PersistedAuthorKind::System => SemanticColor::Warning,
                    PersistedAuthorKind::Agent => self
                        .team
                        .find_member(&msg.author_name)
                        .and_then(|m| parse_hex_color32(&m.color))
                        .map_or(SemanticColor::Success, SemanticColor::Member),
                };
                let entry_id = self.alloc_entry_id();
                self.push_timeline_entry(
                    &ch_name,
                    TimelineEntry {
                        id: entry_id,
                        author_label: msg.author_name,
                        author_role: msg.author_role,
                        author_color: color,
                        kind: TimelineKind::Message {
                            text: truncate_with_head_tail_summary(
                                &msg.content,
                                MAX_ACTIVE_TURN_BYTES,
                            )
                            .into_owned(),
                            depth: msg.depth,
                            round: msg.round,
                        },
                    },
                );
            }
        }
    }

    fn restore_persisted_channels(&mut self) {
        let cap = self
            .team
            .limits
            .max_messages_in_ram
            .clamp(1, MAX_MESSAGES_IN_RAM);
        let channel_names: Vec<String> = self
            .team
            .channels
            .iter()
            .map(|c| c.normalized_name().to_string())
            .collect();
        let mut restored = Vec::with_capacity(channel_names.len());
        for ch_name in channel_names {
            if let Ok(loaded) = self.session_store.load_tail(&self.team.name, &ch_name, cap) {
                restored.push((ch_name, loaded.archived_on_disk, loaded.messages));
            }
        }
        self.apply_restored_channels(restored);
    }

    fn sync_member_statuses_from_policy(&mut self) {
        let audit = self.team.audit_compliance(&self.compliance);
        for rep in audit {
            let key = rep.member_name.to_lowercase();
            if !rep.is_allowed_in_orchestration() {
                self.member_status
                    .insert(key, MemberRuntimeStatus::BlockedByPolicy);
            } else {
                self.member_status
                    .entry(key)
                    .or_insert(MemberRuntimeStatus::Disconnected);
            }
        }
    }

    pub(crate) fn refresh_discovered_teams(&mut self) {
        if self.pool_offload_io {
            if let Some(pool) = &self.worker_pool {
                let root = self.workspace_root.clone();
                let tx = self.ui_tx.clone();
                pool.spawn_blocking_io(move || {
                    let list = TeamConfig::list_in_workspace(&root).unwrap_or_default();
                    let _ = tx.try_send(UiAsyncMessage::TeamsDiscovered(list));
                });
                return;
            }
        }
        self.discovered_teams =
            TeamConfig::list_in_workspace(&self.workspace_root).unwrap_or_default();
    }

    pub(crate) fn default_rate_limits(&self) -> vimrs_agents::ProviderRateConfig {
        let rg = &self.compliance.policies().rate_guard;
        vimrs_agents::ProviderRateConfig {
            concurrency: rg.default_concurrency,
            min_interval: std::time::Duration::from_millis(rg.default_min_interval_ms),
            backoff_base: std::time::Duration::from_millis(rg.backoff_base_ms),
            backoff_max: std::time::Duration::from_millis(rg.backoff_max_ms),
            daily_round_budget: rg.daily_round_budget,
            human_checkpoint_every: rg.human_checkpoint_every,
            idle_auto_pause: std::time::Duration::from_secs(rg.idle_auto_pause_secs),
        }
    }

    /// Connects a single compliant team member via `AgentManager::spawn_agent_resuming`,
    /// injecting the embedded `rmcp` MCP server through ACP `session/new`.
    pub(crate) fn connect_member(&mut self, member_name: &str, egui_ctx: &egui::Context) {
        self.record_wake_context(egui_ctx);
        self.compliance.rate_guard().record_user_interaction();
        let Some(member) = self.team.find_member(member_name).cloned() else {
            return;
        };
        let spec = member.to_agent_spec();
        let worker = match self.ensure_worker_and_mcp() {
            Ok(w) => w,
            Err(err) => {
                self.status_notice = Some(err);
                return;
            }
        };
        self.member_status
            .insert(member.name.to_lowercase(), MemberRuntimeStatus::Connecting);

        let policies = self.compliance.policies().clone();
        let rate_guard = self.compliance.rate_guard();
        let use_worktree = self.team.should_use_worktree(&member);
        let resume_session_id = self
            .session_manifest
            .saved_session_id(&member.name)
            .map(ToString::to_string);
        let pool = Arc::clone(&self.agent_pool);
        let ctx_wake = egui_ctx.clone();
        let name = member.name.clone();
        let ui_tx = self.ui_tx.clone();
        let workspace_root = self.workspace_root.clone();
        let team_name = self.team.name.clone();
        let mcp_hub = self.mcp_hub.clone();
        let mcp_host = Arc::clone(&self.mcp_host);

        let req = SpawnMemberRequest {
            spec,
            name,
            workspace_root,
            team_name,
            use_worktree,
            mcp_hub,
            mcp_host,
            resume_session_id,
            policies,
            rate_guard,
            pool,
            ui_tx,
            ctx_wake,
        };
        worker.spawn_supervised("ai-team-connect", async move {
            spawn_and_register_member(req).await;
        });
    }

    fn resolve_or_schedule_tool_path(
        &self,
        channel: &str,
        card_id: &str,
        title: &str,
        lines: &[String],
    ) -> Option<PathBuf> {
        let candidates = extract_candidate_tool_paths(title, lines, &self.workspace_root);
        if candidates.is_empty() {
            return None;
        }
        let mut missing = Vec::new();
        if let Ok(mut cache) = self.tool_path_cache.lock() {
            for cand in &candidates {
                let key = cand.to_string_lossy().into_owned();
                if let Some(hit) = cache.get(&key) {
                    if let Some(path) = hit {
                        return Some(path.clone());
                    }
                } else {
                    missing.push((key, cand.clone()));
                }
            }
        }
        if missing.is_empty() {
            return None;
        }
        if self.pool_offload_io {
            if let Some(pool) = &self.worker_pool {
                let cache_arc = Arc::clone(&self.tool_path_cache);
                let tx = self.ui_tx.clone();
                let channel = channel.to_owned();
                let card_id = card_id.to_owned();
                pool.spawn_blocking_io(move || {
                    let mut found: Option<PathBuf> = None;
                    for (key, cand) in missing {
                        let exists = cand.is_file();
                        let val = if exists { Some(cand) } else { None };
                        if let Ok(mut guard) = cache_arc.lock() {
                            guard.put(key, val.clone());
                        }
                        if found.is_none() && exists {
                            found = val;
                        }
                    }
                    if let Some(path) = found {
                        let _ = tx.try_send(UiAsyncMessage::ToolCardPathResolved {
                            channel,
                            card_id,
                            path,
                        });
                    }
                });
                return None;
            }
        }
        // Standalone sync test fallback when no worker pool is attached.
        let mut found = None;
        if let Ok(mut guard) = self.tool_path_cache.lock() {
            for (key, cand) in missing {
                let val = if cand.is_file() { Some(cand) } else { None };
                if found.is_none() {
                    found.clone_from(&val);
                }
                guard.put(key, val);
            }
        }
        found
    }

    /// Executes a composer submission: handles built-in slash commands (`/mode`, `/stop`,
    /// `/clear`, `/connect`, `/skills`, `/help`), local `/skill-name [args]` and
    /// `@agent /skill-name [args]` invocations, pinned skill injection, attached `CodeContext`,
    /// auto-connect on send, and persistent [`TeamRoom`] streaming dispatch.
    pub(crate) fn submit_composer(&mut self, egui_ctx: &egui::Context) {
        self.record_wake_context(egui_ctx);
        let text = self.composer_text.trim().to_string();
        if text.is_empty() {
            return;
        }
        self.composer_text.clear();
        self.composer_autocomplete.dismissed_text = None;
        self.target_menu_open = false;
        self.compliance.rate_guard().record_user_interaction();

        // 1. Parse embedded `@agent /skill [args]` or plain `/skill [args]` via the backend
        //    parser first so mention prefixes are preserved cleanly without duplicating them inside
        //    `<skill>` prompt injection; then fall back to built-in `/mode`, `/stop`, `/help`, etc.
        let mut invoked_skill_name: Option<String> = None;
        let mut invoked_skill_args = String::new();
        let mut dispatch_text = text.clone();

        if let Some(inv) = parse_embedded_skill_invocation(&text, &self.skills) {
            invoked_skill_name = Some(inv.skill_name.clone());
            invoked_skill_args = inv.args.clone();
            let base = inv.dispatch_text();
            dispatch_text = if inv.has_leading_mentions() {
                base
            } else {
                let prefix = self.resolve_skill_target_prefix();
                format!("{prefix}{base}")
            };
        } else if let Some(cmd) = parse_slash_command(&text, &self.skills) {
            match cmd {
                SlashCommand::Mode(mode) => {
                    self.set_team_mode(mode);
                    let ch = self.active_channel.clone();
                    self.push_system_entry(
                        &ch,
                        &format!("Team mode switched to `{}`.", mode.as_str()),
                    );
                    return;
                }
                SlashCommand::Stop => {
                    self.stop_all();
                    return;
                }
                SlashCommand::Clear => {
                    self.clear_active_channel();
                    return;
                }
                SlashCommand::Connect(target) => {
                    match target {
                        Some(agent) => self.connect_member(&agent, egui_ctx),
                        None => self.connect_all_members(egui_ctx),
                    }
                    return;
                }
                SlashCommand::Skills => {
                    self.open_skills_tab();
                    return;
                }
                SlashCommand::Help => {
                    let ch = self.active_channel.clone();
                    let help_md = [
                        "**AI Team Commands & Mentions**",
                        "- `/mode <chat|lead|debate|parallel|pipeline>` — switch collaboration mode",
                        "- `/connect [agent]` — connect all ready agents or a specific member",
                        "- `/stop` — immediately stop all active agent turns",
                        "- `/clear` — clear messages in the current channel",
                        "- `/skills` — open and reload local `SKILL.md` skills",
                        "- `/<skill-name> [args]` or `@agent /<skill-name> [args]` — invoke a local skill",
                        "- `@all` / `@ทุกคน` / `@<name>` / `@<role>` — mention specific teammates",
                    ]
                    .join("\n");
                    let id = self.alloc_entry_id();
                    self.push_timeline_entry(
                        &ch,
                        TimelineEntry {
                            id,
                            author_label: "AI Team Help".to_string(),
                            author_role: "Guide".to_string(),
                            author_color: SemanticColor::Accent,
                            kind: TimelineKind::Message {
                                text: help_md,
                                depth: 0,
                                round: None,
                            },
                        },
                    );
                    return;
                }
                SlashCommand::Unknown { name, .. } => {
                    self.set_status_notice(format!(
                        "Unknown command '/{name}'. Type /help or /skills."
                    ));
                    return;
                }
                SlashCommand::InvokeSkill { name, args } => {
                    invoked_skill_name = Some(name.clone());
                    invoked_skill_args = args.clone();
                    let body = if args.is_empty() {
                        format!("Apply local skill /{name} to the current request.")
                    } else {
                        args
                    };
                    let prefix = self.resolve_skill_target_prefix();
                    dispatch_text = format!("{prefix}{body}");
                }
            }
        } else {
            let (mentions_prefix, remainder) = split_leading_mentions(&text);
            if !mentions_prefix.trim().is_empty() && remainder.starts_with('/') {
                if let Some(SlashCommand::Unknown { name, .. }) =
                    parse_slash_command(remainder, &self.skills)
                {
                    self.set_status_notice(format!(
                        "Unknown skill '/{name}'. Type /skills to browse local skills."
                    ));
                    return;
                }
            } else if mentions_prefix.trim().is_empty() {
                if let Some(prefix) = self.composer_target_prefix() {
                    dispatch_text = format!("{prefix}{text}");
                }
            }
        }

        // Guard double-submit while a routed turn is already executing (preserving user text).
        if self.is_running {
            self.composer_text = text;
            self.set_status_notice(
                "Agents are still running. Click Stop or type /stop first.".to_string(),
            );
            return;
        }

        // 2. Build PromptExtras from invoked skill + pinned active skills + attached CodeContext,
        //    enforcing SecurityPolicy on any attached editor file before sending.
        if let Some(ctx) = &self.attached_context {
            if let Err(err) =
                ctx.sanitized_for_policy(Some(&self.workspace_root), &self.security_policy)
            {
                let ch = self.active_channel.clone();
                let notice = format!("SecurityPolicy omitted attached editor context: {err}");
                self.push_system_entry(&ch, &notice);
                self.set_status_notice(notice);
            }
        }
        let extras = self.build_prompt_extras(invoked_skill_name.as_deref(), &invoked_skill_args);
        // Clear attached selection context once packaged for dispatch so stale context isn't reused.
        self.attached_context = None;

        // 2b. Structured AI Team Pipeline (Planner -> Coder -> Reviewer) backed by `[enterprise]`
        //     endpoints, shared WorkspaceRepoMap, StagedDiffStore, ShellExecutionGate, and Auto-LSP.
        if self.effective_channel_mode() == TeamMode::StructuredPipeline {
            self.run_structured_pipeline(dispatch_text, extras, egui_ctx);
            return;
        }

        // 3. Ensure shared bounded worker pool + persistent TeamRoom (no UI-thread blocking).
        let worker = match self.ensure_worker_and_mcp() {
            Ok(w) => w,
            Err(err) => {
                self.status_notice = Some(err);
                return;
            }
        };
        let room_arc = self.ensure_persistent_room();

        // 4. Identify any installed, policy-allowed members that need auto-connect before dispatch.
        let members_to_autoconnect = self.prepare_autoconnect_members();
        let mcp_hub = self.mcp_hub.clone();
        let mcp_host = Arc::clone(&self.mcp_host);
        let workspace_root = self.workspace_root.clone();
        let team_name = self.team.name.clone();
        let policies = self.compliance.policies().clone();
        let rate_guard = self.compliance.rate_guard();

        let channel = self.active_channel.clone();
        let agent_pool_arc = Arc::clone(&self.agent_pool);
        let ctx_wake = egui_ctx.clone();
        // Reset StopController before spawning the bridge so previous Stop All does not cancel new turns.
        self.stop_controller.reset();
        let stop_shared = self.stop_controller.clone();
        self.is_running = true;
        self.active_step = 1;
        self.active_tool_label = Some("Dispatching".to_owned());

        if !members_to_autoconnect.is_empty() {
            self.set_status_notice(format!(
                "Auto-connecting {} agent(s) before sending...",
                members_to_autoconnect.len()
            ));
        }

        let ui_tx = self.ui_tx.clone();
        let room_hydrated = Arc::clone(&self.room_hydrated);
        let hydrate_store = self.session_store.clone();
        let hydrate_channels: Vec<String> = self
            .team
            .channels
            .iter()
            .map(|c| c.normalized_name().to_string())
            .collect();
        let hydrate_cap = self
            .team
            .limits
            .max_messages_in_ram
            .clamp(1, MAX_MESSAGES_IN_RAM);

        let security_policy = self.security_policy.clone();
        let dispatcher = worker.dispatcher();
        let panic_channel = channel.clone();
        let panic_ui_tx = ui_tx.clone();
        let panic_wake = ctx_wake.clone();

        worker.spawn_supervised("ai-team-dispatch", async move {
            let inner = dispatcher.spawn(async move {
                // Expand any `@file:<path>` references off the UI thread with SecurityPolicy enforced.
                let final_dispatch_text = if dispatch_text.contains("@file:") {
                    let ws_for_at = workspace_root.clone();
                    let pol_for_at = security_policy.clone();
                    let raw_prompt = dispatch_text.clone();
                    let expansion = tokio::task::spawn_blocking(move || {
                        expand_at_file_references(&raw_prompt, &ws_for_at, &pol_for_at)
                    })
                    .await
                    .ok();
                    if let Some(exp) = expansion {
                        if !exp.blocked_files.is_empty() {
                            let blocked_list: Vec<String> = exp
                                .blocked_files
                                .iter()
                                .map(|(p, r)| format!("{p} ({r})"))
                                .collect();
                            let _ = ui_tx
                                .send(UiAsyncMessage::SecurityNotice {
                                    channel: channel.clone(),
                                    notice: format!(
                                        "SecurityPolicy blocked @file reference(s): {}",
                                        blocked_list.join(", ")
                                    ),
                                })
                                .await;
                            ctx_wake.request_repaint();
                        }
                        exp.expanded_prompt
                    } else {
                        dispatch_text
                    }
                } else {
                    dispatch_text
                };

                // Ensure embedded loopback MCP host is active cleanly off the UI thread.
                let _ = ensure_mcp_servers_async(mcp_hub.clone(), Arc::clone(&mcp_host)).await;

                // Auto-connect any disconnected compliant installed agents concurrently first!
                if !members_to_autoconnect.is_empty() {
                    let mut join_set = tokio::task::JoinSet::new();
                    for item in members_to_autoconnect {
                        let req = SpawnMemberRequest {
                            spec: item.spec,
                            name: item.name,
                            workspace_root: workspace_root.clone(),
                            team_name: team_name.clone(),
                            use_worktree: item.use_worktree,
                            mcp_hub: mcp_hub.clone(),
                            mcp_host: Arc::clone(&mcp_host),
                            resume_session_id: item.resume_id,
                            policies: policies.clone(),
                            rate_guard: Arc::clone(&rate_guard),
                            pool: Arc::clone(&agent_pool_arc),
                            ui_tx: ui_tx.clone(),
                            ctx_wake: ctx_wake.clone(),
                        };
                        join_set.spawn(async move {
                            spawn_and_register_member(req).await;
                        });
                    }
                    while join_set.join_next().await.is_some() {}
                }

                let pool_snapshot: Vec<Arc<ManagedAgent>> = agent_pool_arc
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .values()
                    .cloned()
                    .collect();

                if pool_snapshot.is_empty() {
                    let _ = ui_tx
                        .send(UiAsyncMessage::RunDone {
                            channel,
                            summary_text:
                                "No agents are connected. Check installed CLIs in the Team tab or Accounts & Safe Mode."
                                    .to_string(),
                        })
                        .await;
                    ctx_wake.request_repaint();
                    return;
                }

                let mut exec_pool = ManagedAgentPool::new();
                for agent in pool_snapshot {
                    exec_pool.insert(agent);
                }

                // Lazily hydrate JSONL history into PersistentRoom once off the UI thread.
                if !room_hydrated.swap(true, Ordering::AcqRel) {
                    let tname = team_name.clone();
                    let restored = tokio::task::spawn_blocking(move || {
                        let mut out = Vec::with_capacity(hydrate_channels.len());
                        for ch_name in hydrate_channels {
                            if let Ok((ctx, _)) =
                                hydrate_store.restore_channel_context(&tname, &ch_name, hydrate_cap)
                            {
                                out.push((ch_name, ctx));
                            }
                        }
                        out
                    })
                    .await
                    .unwrap_or_default();
                    let mut room = room_arc.lock().await;
                    for (ch_name, ctx) in restored {
                        room.hydrate_channel(&ch_name, ctx);
                    }
                }

                let mut room = room_arc.lock().await;
                let room_stop = room.stop_controller();
                let mut ext_stop_sig = stop_shared.signal();
                let stop_bridge = tokio::spawn(async move {
                    ext_stop_sig.cancelled().await;
                    room_stop.stop_all();
                });

                let (room_tx, mut room_rx) = mpsc::channel(128);
                let ui_tx_room = ui_tx.clone();
                let wake_room = ctx_wake.clone();
                let fwd = tokio::spawn(async move {
                    while let Some(evt) = room_rx.recv().await {
                        let _ = ui_tx_room.send(UiAsyncMessage::Room(evt)).await;
                        wake_room.request_repaint();
                    }
                });

                let user_req = UserMessageRequest {
                    channel: &channel,
                    sender_label: "You",
                    content: &final_dispatch_text,
                    mode_override: None,
                    extras: &extras,
                };
                let outcome_msg = match room
                    .send_user_message_with_extras(user_req, &exec_pool, Some(&room_tx))
                    .await
                {
                    Ok(summary) => match summary.outcome {
                        RunOutcome::Completed => String::new(),
                        RunOutcome::NoMentionTarget => {
                            "Chat mode requires an @mention (e.g. @all, @ทุกคน, or @agent). Switch to Lead mode for automatic routing."
                                .to_string()
                        }
                        RunOutcome::AllTargetsBlockedByCompliance => {
                            "All targeted members are blocked by Safe Mode policy. Review Accounts & Safe Mode."
                                .to_string()
                        }
                        RunOutcome::StoppedByLoopGuard(v) => {
                            format!("Loop Guard stopped execution: {v}")
                        }
                        RunOutcome::StoppedAll => "Stopped all active agents.".to_string(),
                    },
                    Err(err) => format!("Dispatch error: {err}"),
                };

                drop(room);
                drop(room_tx);
                let _ = fwd.await;
                stop_bridge.abort();
                let _ = ui_tx
                    .send(UiAsyncMessage::RunDone {
                        channel,
                        summary_text: outcome_msg,
                    })
                    .await;
                ctx_wake.request_repaint();
            });

            if let Err(err) = inner.await {
                if err.is_panic() {
                    let msg = "AI Team background task panicked safely (isolated)".to_owned();
                    dispatcher.report_failure("ai-team-dispatch", &msg);
                    let _ = panic_ui_tx
                        .send(UiAsyncMessage::RunDone {
                            channel: panic_channel,
                            summary_text: msg,
                        })
                        .await;
                    panic_wake.request_repaint();
                }
            }
        });
    }

    /// Executes a structured **Planner -> Coder -> Reviewer** [`AiTeamPipeline`] run completely off
    /// the UI thread on [`UiWorkerPool::spawn_supervised`].
    ///
    /// Resolves per-role endpoints (`planner`, `coder`, `reviewer`) from [`EnterpriseConfig`],
    /// builds [`EnterpriseEndpointClient`] + concrete role models, wires the shared
    /// [`StagedDiffStore`], [`WorkspaceRepoMap`], [`ShellExecutionGate`],
    /// [`CompositeDiagnosticChecker::with_treesitter_and_lsp`], shared [`StopController`], and
    /// live telemetry updates to [`Self::set_single_agent_telemetry`].
    ///
    /// When no `[enterprise]` endpoint is configured, posts a clear, actionable setup notice in
    /// the active channel timeline without panicking.
    #[allow(clippy::too_many_lines)]
    pub fn run_structured_pipeline(
        &mut self,
        task: String,
        extras: PromptExtras,
        egui_ctx: &egui::Context,
    ) {
        self.record_wake_context(egui_ctx);
        let channel = self.active_channel.clone();

        let planner_ep = self
            .enterprise_config
            .resolve_for_role("planner")
            .or_else(|| self.enterprise_config.resolve_for_role("architect"))
            .or_else(|| self.enterprise_config.resolve_for_role("lead"));
        let coder_ep = self.enterprise_config.resolve_for_role("coder");
        let reviewer_ep = self.enterprise_config.resolve_for_role("reviewer");

        let mut missing_roles = Vec::new();
        if planner_ep.is_none() {
            missing_roles.push("planner");
        }
        if coder_ep.is_none() {
            missing_roles.push("coder");
        }
        if reviewer_ep.is_none() {
            missing_roles.push("reviewer");
        }

        let (Some(planner_ep), Some(coder_ep), Some(reviewer_ep)) =
            (planner_ep, coder_ep, reviewer_ep)
        else {
            let notice = missing_enterprise_endpoint_notice(&missing_roles);
            self.push_system_entry(&channel, &notice);
            self.set_status_notice(
                "Configure [enterprise] endpoint in config.toml to run Pipeline mode.".to_owned(),
            );
            return;
        };

        let worker = match self.ensure_worker_and_mcp() {
            Ok(w) => w,
            Err(err) => {
                self.push_system_entry(&channel, &err);
                self.set_status_notice(err);
                return;
            }
        };

        if let Some(old_task) = self.pipeline_task.take() {
            old_task.abort();
        }

        // Post user's task into the channel timeline immediately.
        let user_entry_id = self.alloc_entry_id();
        self.push_timeline_entry(
            &channel,
            TimelineEntry {
                id: user_entry_id,
                author_label: "You".to_string(),
                author_role: "User".to_string(),
                author_color: SemanticColor::Accent,
                kind: TimelineKind::Message {
                    text: truncate_with_head_tail_summary(&task, MAX_ACTIVE_TURN_BYTES)
                        .into_owned(),
                    depth: 0,
                    round: None,
                },
            },
        );

        let composed_task = compose_pipeline_task_prompt(&task, &extras);

        // Reset shared StopController so a prior Stop All does not cancel this fresh pipeline run.
        self.stop_controller.reset();
        let stop_shared = Arc::clone(&self.stop_controller);

        let (staged_files, staged_hunks) = {
            let store = self
                .staged_diffs
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (store.staged_file_count(), store.total_pending_hunks())
        };
        let (telemetry_tx, telemetry_rx) = watch::channel(AgentTelemetrySnapshot {
            active: true,
            step: 1,
            max_steps: 1,
            active_tool: Some("Planner: initializing".to_owned()),
            prompt_tokens: 0,
            completion_tokens: 0,
            staged_files,
            staged_hunks,
            diagnostics_count: 0,
            cancelled: false,
        });
        self.pipeline_telemetry_tx = Some(telemetry_tx.clone());
        self.set_single_agent_telemetry(Some(telemetry_rx));

        self.is_running = true;
        self.active_step = 1;
        self.active_tool_label = Some("Planner: initializing".to_owned());

        let workspace_root = self.workspace_root.clone();
        let security_policy = self.security_policy.clone();
        let staged_diffs = Arc::clone(&self.staged_diffs);
        let repo_map = self.repo_map.clone();
        let lsp_diagnostics = Arc::clone(&self.lsp_diagnostics);
        let shell_gate = self.shell_gate.clone();
        let ui_tx = self.ui_tx.clone();
        let ctx_wake = egui_ctx.clone();

        let handle = worker.spawn_supervised("ai-team-pipeline", async move {
            let mut cleanup = PipelineCleanupGuard {
                completed: false,
                telemetry_tx: telemetry_tx.clone(),
                ui_tx: ui_tx.clone(),
                channel: channel.clone(),
                wake: ctx_wake.clone(),
            };

            // Expand `@file:<path>` references off the UI thread with SecurityPolicy enforced.
            let final_task = if composed_task.contains("@file:") {
                let ws_for_at = workspace_root.clone();
                let pol_for_at = security_policy.clone();
                let raw_prompt = composed_task.clone();
                let expansion = tokio::task::spawn_blocking(move || {
                    expand_at_file_references(&raw_prompt, &ws_for_at, &pol_for_at)
                })
                .await
                .ok();
                if let Some(exp) = expansion {
                    if !exp.blocked_files.is_empty() {
                        let blocked_list: Vec<String> = exp
                            .blocked_files
                            .iter()
                            .map(|(p, r)| format!("{p} ({r})"))
                            .collect();
                        let _ = ui_tx
                            .send(UiAsyncMessage::SecurityNotice {
                                channel: channel.clone(),
                                notice: format!(
                                    "SecurityPolicy blocked @file reference(s): {}",
                                    blocked_list.join(", ")
                                ),
                            })
                            .await;
                        ctx_wake.request_repaint();
                    }
                    exp.expanded_prompt
                } else {
                    composed_task
                }
            } else {
                composed_task
            };

            let policy_arc = Arc::new(RwLock::new(security_policy.clone()));

            // Construct enterprise HTTP clients off the UI thread (reads optional CA/mTLS PEM files).
            let policy_for_clients = Arc::clone(&policy_arc);
            let clients_res = tokio::task::spawn_blocking(move || {
                let planner =
                    EnterpriseEndpointClient::new(planner_ep, Arc::clone(&policy_for_clients))
                        .map_err(|e| format!("planner endpoint: {e}"))?;
                let coder =
                    EnterpriseEndpointClient::new(coder_ep, Arc::clone(&policy_for_clients))
                        .map_err(|e| format!("coder endpoint: {e}"))?;
                let reviewer =
                    EnterpriseEndpointClient::new(reviewer_ep, policy_for_clients)
                        .map_err(|e| format!("reviewer endpoint: {e}"))?;
                Ok::<_, String>((planner, coder, reviewer))
            })
            .await;

            let (planner_client, coder_client, reviewer_client) = match clients_res {
                Ok(Ok(clients)) => clients,
                Ok(Err(err)) => {
                    let safe_err = SecretRedactor::redact(&err);
                    let mut snap = telemetry_tx.borrow().clone();
                    snap.active = false;
                    snap.active_tool = None;
                    let _ = telemetry_tx.send(snap);
                    let _ = ui_tx
                        .send(UiAsyncMessage::PipelineDone {
                            channel: channel.clone(),
                            summary_markdown: format!(
                                "Structured Pipeline configuration error: {safe_err}"
                            ),
                            is_error: true,
                        })
                        .await;
                    cleanup.completed = true;
                    ctx_wake.request_repaint();
                    return;
                }
                Err(join_err) => {
                    let mut snap = telemetry_tx.borrow().clone();
                    snap.active = false;
                    snap.active_tool = None;
                    let _ = telemetry_tx.send(snap);
                    let _ = ui_tx
                        .send(UiAsyncMessage::PipelineDone {
                            channel: channel.clone(),
                            summary_markdown: format!(
                                "Structured Pipeline failed to initialize HTTP clients: {join_err}"
                            ),
                            is_error: true,
                        })
                        .await;
                    cleanup.completed = true;
                    ctx_wake.request_repaint();
                    return;
                }
            };

            let diag_checker = Arc::new(CompositeDiagnosticChecker::with_treesitter_and_lsp(
                lsp_diagnostics,
            ));
            let registry = Arc::new(
                ToolRegistry::new(
                    workspace_root.clone(),
                    Arc::clone(&policy_arc),
                    staged_diffs,
                    shell_gate,
                )
                .with_diagnostic_checker(diag_checker)
                .with_repo_map(repo_map.clone()),
            );

            let stop_val = (*stop_shared).clone();
            let planner_model =
                EnterprisePlannerModel::new(planner_client).with_stop_controller(stop_val.clone());
            let coder_model =
                EnterpriseCoderModel::new(coder_client).with_stop_controller(stop_val.clone());
            let reviewer_model = EnterpriseReviewerModel::new(reviewer_client)
                .with_stop_controller(stop_val.clone());

            let last_phase = Arc::new(Mutex::new(Option::<String>::None));
            let cb_ui_tx = ui_tx.clone();
            let cb_channel = channel.clone();
            let cb_wake = ctx_wake.clone();
            let telemetry_cb: vimrs_agents::TelemetryCallback = Arc::new(move |snap| {
                if let Some(tool_label) = snap.active_tool.as_ref() {
                    let mut prev = last_phase
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if prev.as_deref() != Some(tool_label.as_str()) {
                        *prev = Some(tool_label.clone());
                        drop(prev);
                        let role = classify_pipeline_role(tool_label).to_owned();
                        let total_tok = snap.prompt_tokens.saturating_add(snap.completion_tokens);
                        let detail = if total_tok > 0 || snap.diagnostics_count > 0 {
                            format!(
                                "[Step {}/{}] {} ({total_tok} tok, {} diag)",
                                snap.step, snap.max_steps, tool_label, snap.diagnostics_count
                            )
                        } else {
                            format!("[Step {}/{}] {}", snap.step, snap.max_steps, tool_label)
                        };
                        let _ = cb_ui_tx.try_send(UiAsyncMessage::PipelineProgress {
                            channel: cb_channel.clone(),
                            role,
                            detail,
                        });
                    }
                }
                cb_wake.request_repaint();
            });

            let (pipeline, _unused_rx) = AiTeamPipeline::new(
                workspace_root,
                policy_arc,
                registry,
                repo_map,
                stop_val,
            );
            let pipeline = pipeline
                .with_telemetry_sender(telemetry_tx.clone())
                .with_telemetry_callback(telemetry_cb);

            let (summary_markdown, is_error) = match pipeline
                .run(&final_task, &planner_model, &coder_model, &reviewer_model)
                .await
            {
                Ok(outcome) => (format_pipeline_outcome(&outcome), false),
                Err(AgentsError::StoppedAll) => {
                    let mut snap = telemetry_tx.borrow().clone();
                    snap.active = false;
                    snap.active_tool = None;
                    snap.cancelled = true;
                    let _ = telemetry_tx.send(snap);
                    ("Structured Pipeline cancelled (Stop All).".to_owned(), true)
                }
                Err(err) => {
                    let mut snap = telemetry_tx.borrow().clone();
                    snap.active = false;
                    snap.active_tool = None;
                    let _ = telemetry_tx.send(snap);
                    let safe_err = SecretRedactor::redact(&err.to_string());
                    (format!("Structured Pipeline error: {safe_err}"), true)
                }
            };

            let _ = ui_tx
                .send(UiAsyncMessage::PipelineDone {
                    channel: channel.clone(),
                    summary_markdown,
                    is_error,
                })
                .await;
            cleanup.completed = true;
            ctx_wake.request_repaint();
        });

        self.pipeline_task = Some(handle);
    }

    /// Clears the active channel timeline, streaming buffers, JSONL persistence log (via async
    /// ordered persistence queue), and persistent room channel context.
    pub fn clear_active_channel(&mut self) {
        let ch = self.active_channel.clone();
        let ch_key = ch.to_lowercase();
        self.timelines.remove(&ch_key);
        self.timeline_bytes.remove(&ch_key);
        self.evicted_counts.remove(&ch_key);
        self.streaming_buffers.retain(|(c, _), _| c != &ch_key);

        if let Some(ptx) = &self.persist_tx {
            let _ = ptx.try_send(PersistJob::ClearChannel {
                store: self.session_store.clone(),
                team_name: self.team.name.clone(),
                channel: ch.clone(),
            });
        } else {
            let _ = self
                .session_store
                .clear_channel_log(&self.team.name, &ch);
        }

        let cap = self
            .team
            .limits
            .max_messages_in_ram
            .clamp(1, MAX_MESSAGES_IN_RAM);
        if let Some(room_arc) = self.persistent_room.clone() {
            let fresh_ctx = ChannelContext::new(ch.clone(), cap);
            let pending_ctx = if let Ok(mut room) = room_arc.try_lock() {
                room.hydrate_channel(&ch, fresh_ctx);
                None
            } else {
                Some(fresh_ctx)
            };
            if let Some(ctx_for_task) = pending_ctx {
                if let Some(pool) = self.worker_pool.as_ref() {
                    pool.spawn(async move {
                        let mut room = room_arc.lock().await;
                        room.hydrate_channel(&ch, ctx_for_task);
                    });
                }
            }
        }
        self.set_status_notice("Cleared channel history.".to_string());
    }

    pub(crate) fn build_prompt_extras(
        &self,
        invoked_skill_name: Option<&str>,
        invoked_args: &str,
    ) -> PromptExtras {
        let mut active_skills = Vec::new();
        if let Some(name) = invoked_skill_name {
            if let Some(skill) = self.skills.get(name) {
                active_skills.push(skill);
            }
        }
        for pinned in &self.skills_ui.pinned_skills {
            if invoked_skill_name.is_some_and(|n| n.eq_ignore_ascii_case(pinned)) {
                continue;
            }
            if let Some(skill) = self.skills.get(pinned) {
                active_skills.push(skill);
            }
        }

        let mut skill_blocks = Vec::new();
        if !active_skills.is_empty() {
            let block = render_skill_injection(&active_skills, invoked_args);
            if !block.trim().is_empty() {
                skill_blocks.push(block);
            }
        }

        let editor_context = self.attached_context.as_ref().and_then(|ctx| {
            ctx.sanitized_for_policy(Some(&self.workspace_root), &self.security_policy)
                .ok()
        });

        PromptExtras {
            skill_blocks,
            editor_context,
        }
    }

    fn composer_target_prefix(&self) -> Option<String> {
        match &self.composer_target {
            ComposerTarget::Auto => None,
            ComposerTarget::All => Some("@all ".to_string()),
            ComposerTarget::Agent(name) => Some(format!("@{name} ")),
        }
    }

    fn effective_channel_mode(&self) -> TeamMode {
        self.team
            .find_channel(&self.active_channel)
            .and_then(|c| c.mode)
            .unwrap_or(self.team.mode)
    }

    fn resolve_skill_target_prefix(&self) -> String {
        if let Some(explicit) = self.composer_target_prefix() {
            return explicit;
        }
        if self.effective_channel_mode() != TeamMode::Chat {
            return String::new();
        }
        let channel_members = self.team.members_in_channel(&self.active_channel);
        if let Some(connected) = channel_members.iter().find(|m| {
            matches!(
                self.member_status.get(&m.name.to_lowercase()),
                Some(MemberRuntimeStatus::Connected | MemberRuntimeStatus::Thinking)
            )
        }) {
            return format!("@{} ", connected.name);
        }
        if let Some(lead) = channel_members.iter().find(|m| m.is_lead) {
            return format!("@{} ", lead.name);
        }
        if let Some(first) = channel_members.first() {
            return format!("@{} ", first.name);
        }
        "@all ".to_string()
    }

    fn prepare_autoconnect_members(&mut self) -> Vec<PendingAutoConnect> {
        if !self.auto_connect {
            return Vec::new();
        }
        let connected_keys: Vec<String> = self
            .agent_pool
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .cloned()
            .collect();

        // Only auto-connect when zero team members are connected yet (or disconnected members
        // are eligible in the active channel).
        let eligible: Vec<TeamMember> = self
            .team
            .members_in_channel(&self.active_channel)
            .into_iter()
            .filter(|m| {
                let key = m.name.to_lowercase();
                let st = self
                    .member_status
                    .get(&key)
                    .unwrap_or(&MemberRuntimeStatus::Disconnected);
                !connected_keys.contains(&key)
                    && self.is_member_cli_installed(m)
                    && matches!(
                        st,
                        MemberRuntimeStatus::Disconnected | MemberRuntimeStatus::Error(_)
                    )
            })
            .cloned()
            .collect();

        let mut out = Vec::new();
        for member in eligible {
            self.member_status
                .insert(member.name.to_lowercase(), MemberRuntimeStatus::Connecting);
            let spec = member.to_agent_spec();
            let use_worktree = self.team.should_use_worktree(&member);
            let resume_id = self
                .session_manifest
                .saved_session_id(&member.name)
                .map(ToString::to_string);
            out.push(PendingAutoConnect {
                spec,
                name: member.name,
                use_worktree,
                resume_id,
            });
        }
        out
    }

    /// Paints the AI Team panel (docked right drawer or expanded workspace), top dropdown menu,
    /// and any active modal sheet (`NewTeamWizard`, `OpenTeam`, `AddTeammate`, `AccountsSafety`,
    /// `SkillPreview`).
    ///
    /// Returns an optional [`AiTeamAction`] (`InsertCode`, `OpenFile`) for the host editor.
    pub fn show(
        &mut self,
        ctx: &egui::Context,
        workspace_rect: Rect,
        ai_menu_anchor: Rect,
        theme: &Theme,
    ) -> Option<AiTeamAction> {
        self.record_wake_context(ctx);
        self.poll_events();

        if !self.is_any_ui_open() {
            return None;
        }

        // Sync egui visuals to Vimrs theme once per theme change (dark & light support).
        if self.last_applied_theme.as_deref() != Some(&theme.name) {
            apply_egui_theme_visuals(ctx, theme);
            self.last_applied_theme = Some(theme.name.clone());
        }

        let palette = AiPalette::from_theme(theme);
        let mut action: Option<AiTeamAction> = None;

        if self.workspace_open {
            if let Some(act) = show_panel_shell(self, ctx, workspace_rect, &palette) {
                action = Some(act);
            }
        }
        if self.menu_open {
            let anchor = self.header_menu_anchor.unwrap_or(ai_menu_anchor);
            if let Some(act) = show_top_dropdown_menu(self, ctx, anchor, &palette) {
                action = Some(act);
            }
            if !self.menu_open {
                self.header_menu_anchor = None;
            }
        }
        match self.overlay {
            AiTeamOverlay::None => {}
            AiTeamOverlay::NewTeamWizard => show_new_team_wizard(self, ctx, &palette),
            AiTeamOverlay::OpenTeam => show_open_team_modal(self, ctx, &palette),
            AiTeamOverlay::AddTeammate => show_add_teammate_modal(self, ctx, &palette),
            AiTeamOverlay::AccountsSafety => show_accounts_safety_modal(self, ctx, &palette),
            AiTeamOverlay::SkillPreview => {
                if let Some(act) = show_skill_preview_modal(self, ctx, &palette) {
                    action = Some(act);
                }
            }
        }

        action
    }
}

struct PipelineCleanupGuard {
    completed: bool,
    telemetry_tx: watch::Sender<AgentTelemetrySnapshot>,
    ui_tx: mpsc::Sender<UiAsyncMessage>,
    channel: String,
    wake: egui::Context,
}

impl Drop for PipelineCleanupGuard {
    fn drop(&mut self) {
        if !self.completed {
            let mut snap = self.telemetry_tx.borrow().clone();
            snap.active = false;
            snap.active_tool = None;
            snap.cancelled = true;
            let _ = self.telemetry_tx.send(snap);
            let _ = self.ui_tx.try_send(UiAsyncMessage::PipelineDone {
                channel: self.channel.clone(),
                summary_markdown: "Structured Pipeline stopped.".to_owned(),
                is_error: true,
            });
            self.wake.request_repaint();
        }
    }
}

fn missing_enterprise_endpoint_notice(missing_roles: &[&str]) -> String {
    let roles_str = if missing_roles.is_empty() {
        "planner, coder, reviewer".to_owned()
    } else {
        missing_roles.join(", ")
    };
    format!(
        "Structured Pipeline mode requires an `[enterprise]` endpoint in `~/.config/vimrs/config.toml` or `.vimrs/config.toml`.\n\
         Missing role endpoint(s): {roles_str}.\n\n\
         Configure a provider (`OpenAiCompatible` / `AzureOpenAi` / `Ollama` / `AnthropicCompatible`), for example:\n\
         ```toml\n\
         [enterprise]\n\
         default_endpoint = \"local\"\n\n\
         [enterprise.endpoints.local]\n\
         provider = \"ollama\" # or \"openai_compatible\", \"azure_openai\", \"anthropic_compatible\"\n\
         base_url = \"http://127.0.0.1:11434\"\n\
         default_model = \"qwen2.5-coder:32b\"\n\
         # api_key_env = \"OPENAI_API_KEY\"\n\n\
         [enterprise.role_models.planner]\n\
         model = \"qwen2.5-coder:32b\"\n\
         [enterprise.role_models.coder]\n\
         model = \"qwen2.5-coder:32b\"\n\
         [enterprise.role_models.reviewer]\n\
         model = \"qwen2.5-coder:32b\"\n\
         ```"
    )
}

fn compose_pipeline_task_prompt(task: &str, extras: &PromptExtras) -> String {
    let mut parts = Vec::new();
    parts.push(task.to_owned());

    if let Some(ctx) = &extras.editor_context {
        let mut header = String::from("Attached editor context:");
        if let Some(path) = &ctx.file_path {
            use std::fmt::Write as _;
            let _ = write!(header, " {} (line {})", path.display(), ctx.cursor_line + 1);
        }
        if let Some(sel) = &ctx.selected_text {
            if !sel.trim().is_empty() {
                let bounded = truncate_with_head_tail_summary(sel, 4096);
                header.push_str("\n```\n");
                header.push_str(&bounded);
                header.push_str("\n```");
            }
        }
        parts.push(header);
    }

    for block in &extras.skill_blocks {
        if !block.trim().is_empty() {
            parts.push(block.clone());
        }
    }

    parts.join("\n\n")
}

fn classify_pipeline_role(label: &str) -> &'static str {
    let trimmed = label.trim_start();
    if trimmed.starts_with("Planner") {
        "Planner"
    } else if trimmed.starts_with("Coder") {
        "Coder"
    } else if trimmed.starts_with("Reviewer") {
        "Reviewer"
    } else {
        "Pipeline"
    }
}

fn format_pipeline_outcome(outcome: &PipelineOutcome) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    match outcome {
        PipelineOutcome::Completed {
            plan,
            subtask_reports,
            total_tokens,
            staged_files,
            staged_hunks,
        } => {
            let approved = subtask_reports
                .iter()
                .filter(|r| matches!(r.status, SubtaskStatus::Approved { .. }))
                .count();
            let _ = writeln!(
                out,
                "**Structured Pipeline Completed** ({approved}/{} subtask(s) approved, {total_tokens} tok)",
                subtask_reports.len()
            );
            if !plan.summary.trim().is_empty() {
                let _ = writeln!(out, "Plan: {}", plan.summary.trim());
            }
            for rep in subtask_reports {
                match &rep.status {
                    SubtaskStatus::Approved { notes } => {
                        let note_str = if notes.trim().is_empty() {
                            String::new()
                        } else {
                            format!(" — {}", notes.trim())
                        };
                        let _ = writeln!(
                            out,
                            "- [Approved] #{} {} ({} attempt(s)){}",
                            rep.subtask.id, rep.subtask.title, rep.attempts, note_str
                        );
                    }
                    SubtaskStatus::FailedAfterRetries { last_failure } => {
                        let _ = writeln!(
                            out,
                            "- [Failed after retries] #{} {} ({} attempt(s)) — {}",
                            rep.subtask.id,
                            rep.subtask.title,
                            rep.attempts,
                            last_failure.summary.trim()
                        );
                    }
                    SubtaskStatus::Cancelled => {
                        let _ = writeln!(out, "- [Cancelled] #{} {}", rep.subtask.id, rep.subtask.title);
                    }
                }
            }
            if *staged_hunks > 0 {
                let _ = write!(
                    out,
                    "\nStaged {staged_hunks} hunk(s) across {staged_files} file(s) in RAM (disk untouched). Review inline with Alt+Y / Alt+N or Ctrl+Shift+Y / Ctrl+Shift+N."
                );
            }
        }
        PipelineOutcome::Cancelled {
            plan,
            subtask_reports,
            total_tokens,
        } => {
            let planned = plan.as_ref().map_or(subtask_reports.len(), |p| p.subtasks.len());
            let _ = write!(
                out,
                "**Structured Pipeline Cancelled** ({}/{planned} subtask(s) finished before stop, {total_tokens} tok)",
                subtask_reports.len()
            );
        }
    }
    SecretRedactor::redact(out.trim_end())
}

struct SpawnMemberRequest {
    spec: vimrs_agents::AgentSpec,
    name: String,
    workspace_root: PathBuf,
    team_name: String,
    use_worktree: bool,
    mcp_hub: Option<Arc<RoomMcpHub>>,
    mcp_host: Arc<tokio::sync::Mutex<Option<EmbeddedMcpHost>>>,
    resume_session_id: Option<String>,
    policies: PolicyTable,
    rate_guard: Arc<vimrs_agents::RateGuard>,
    pool: Arc<Mutex<HashMap<String, Arc<ManagedAgent>>>>,
    ui_tx: mpsc::Sender<UiAsyncMessage>,
    ctx_wake: egui::Context,
}

async fn ensure_mcp_servers_async(
    hub: Option<Arc<RoomMcpHub>>,
    mcp_host: Arc<tokio::sync::Mutex<Option<EmbeddedMcpHost>>>,
) -> Vec<agent_client_protocol::v1::schema::McpServer> {
    let Ok(exe) = std::env::current_exe() else {
        return Vec::new();
    };
    let mut guard = mcp_host.lock().await;
    if guard.is_none() {
        if let Some(hub_arc) = hub {
            match EmbeddedMcpHost::start_loopback(hub_arc).await {
                Ok(host) => *guard = Some(host),
                Err(err) => {
                    tracing::warn!(error = %err, "failed to start embedded MCP loopback host");
                }
            }
        }
    }
    guard
        .as_ref()
        .map(|host| vec![host.acp_stdio_server(exe, vec!["--mcp-bridge".to_string()])])
        .unwrap_or_default()
}

async fn spawn_and_register_member(req: SpawnMemberRequest) {
    let SpawnMemberRequest {
        spec,
        name,
        workspace_root,
        team_name,
        use_worktree,
        mcp_hub,
        mcp_host,
        resume_session_id,
        policies,
        rate_guard,
        pool,
        ui_tx,
        ctx_wake,
    } = req;

    let mcp_servers = ensure_mcp_servers_async(mcp_hub, mcp_host).await;

    // Resolve optional per-agent git worktree off the UI thread.
    let (cwd, assigned_worktree) = if use_worktree {
        let root_clone = workspace_root.clone();
        let tname = team_name.clone();
        let mname = name.clone();
        tokio::task::spawn_blocking(move || {
            if WorktreeManager::is_git_repo(&root_clone) {
                if let Ok(wt) = WorktreeManager::ensure_worktree(&root_clone, &tname, &mname) {
                    return (wt.path.clone(), Some(wt));
                }
            }
            (root_clone, None)
        })
        .await
        .unwrap_or((workspace_root, None))
    } else {
        (workspace_root, None)
    };

    let (event_tx, mut event_rx) = mpsc::channel(DEFAULT_EVENT_CHANNEL_CAPACITY);
    let (perm_tx, mut perm_rx) = mpsc::channel(DEFAULT_PERMISSION_CHANNEL_CAPACITY);

    let ui_tx_evt = ui_tx.clone();
    let wake_evt = ctx_wake.clone();
    tokio::spawn(async move {
        while let Some(evt) = event_rx.recv().await {
            let _ = ui_tx_evt.send(UiAsyncMessage::Agent(evt)).await;
            wake_evt.request_repaint();
        }
    });

    let ui_tx_perm = ui_tx.clone();
    let wake_perm = ctx_wake.clone();
    tokio::spawn(async move {
        while let Some(perm) = perm_rx.recv().await {
            let _ = ui_tx_perm
                .send(UiAsyncMessage::Permission(Box::new(perm)))
                .await;
            wake_perm.request_repaint();
        }
    });

    let guard = ComplianceGuard::with_components(
        policies,
        Arc::new(vimrs_agents::OsBinaryVerifier),
        rate_guard,
    );
    let manager = AgentManager::new(guard);
    match manager
        .spawn_agent_resuming(
            &spec,
            cwd,
            mcp_servers,
            resume_session_id,
            event_tx,
            perm_tx,
        )
        .await
    {
        Ok(agent) => {
            let version = agent.approved_launch().binary.version_output.clone();
            let session_id = agent.session_id().to_string();
            let resumed = agent.was_resumed();
            pool.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(name.to_lowercase(), Arc::new(agent));
            let _ = ui_tx
                .send(UiAsyncMessage::MemberConnected {
                    name,
                    version,
                    session_id,
                    resumed,
                    worktree: assigned_worktree,
                })
                .await;
        }
        Err(err) => {
            let _ = ui_tx
                .send(UiAsyncMessage::MemberConnectFailed {
                    name,
                    error: err.to_string(),
                })
                .await;
        }
    }
    ctx_wake.request_repaint();
}

fn entry_ram_bytes(entry: &TimelineEntry) -> usize {
    let body = match &entry.kind {
        TimelineKind::Message { text, .. } => text.len(),
        TimelineKind::ToolCard(card) => {
            card.id.len()
                + card.title.len()
                + card.status.len()
                + card.lines.iter().map(String::len).sum::<usize>()
        }
    };
    entry.author_label.len() + entry.author_role.len() + body + 96
}

fn extract_candidate_tool_paths(
    title: &str,
    lines: &[String],
    workspace_root: &Path,
) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    for token in title.split_whitespace() {
        let cleaned =
            token.trim_matches(|c| matches!(c, '`' | '\'' | '"' | '(' | ')' | ',' | ':'));
        if cleaned.contains('/') || cleaned.contains('.') {
            let candidate = if Path::new(cleaned).is_absolute() {
                PathBuf::from(cleaned)
            } else {
                workspace_root.join(cleaned)
            };
            candidates.push(candidate);
        }
    }
    for line in lines {
        if let Some(raw) = line
            .strip_prefix("--- ")
            .or_else(|| line.strip_prefix("+++ "))
        {
            let cleaned = raw.trim();
            if !cleaned.is_empty() && cleaned != "/dev/null" {
                let candidate = if Path::new(cleaned).is_absolute() {
                    PathBuf::from(cleaned)
                } else {
                    workspace_root.join(cleaned)
                };
                candidates.push(candidate);
            }
        }
    }
    candidates
}

fn extract_tool_call_lines(contents: &[ToolCallContent]) -> Vec<String> {
    let mut lines = Vec::new();
    for item in contents {
        match item {
            ToolCallContent::Diff(diff) => {
                lines.push(format!("--- {}", diff.path.display()));
                if let Some(old) = &diff.old_text {
                    for l in old.lines().take(20) {
                        lines.push(format!("- {l}"));
                    }
                }
                for l in diff.new_text.lines().take(20) {
                    lines.push(format!("+ {l}"));
                }
            }
            ToolCallContent::Content(c) => {
                if let ContentBlock::Text(t) = &c.content {
                    let bounded =
                        truncate_with_head_tail_summary(&t.text, MAX_TOOL_OUTPUT_BYTES);
                    for l in bounded.lines().take(40) {
                        lines.push(l.to_string());
                    }
                }
            }
            _ => {}
        }
    }
    // Guarantee total payload stays within 8 KiB budget.
    let total_bytes: usize = lines.iter().map(String::len).sum();
    if total_bytes > MAX_TOOL_OUTPUT_BYTES {
        let joined = lines.join("\n");
        let capped = truncate_with_head_tail_summary(&joined, MAX_TOOL_OUTPUT_BYTES);
        return capped.lines().map(str::to_owned).collect();
    }
    lines
}

#[cfg(test)]
fn build_default_starter_team() -> TeamConfig {
    let tpl = WizardTemplate::WebDev;
    TeamConfig {
        name: tpl.default_slug().to_string(),
        description: tpl.title().to_string(),
        mode: tpl.default_mode(),
        safety: SafetyLevel::Standard,
        limits: SafetyLevel::Standard.recommended_limits(),
        worktree_per_agent: false,
        members: tpl
            .default_draft_members()
            .into_iter()
            .map(|d| d.to_team_member())
            .collect(),
        channels: tpl.default_channels(),
    }
}

/// Checks if a team file already exists under `workspace_root/.agents/teams/`.
#[must_use]
pub fn has_saved_teams(workspace_root: &Path) -> bool {
    TeamConfig::list_in_workspace(workspace_root)
        .map(|list| !list.is_empty())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use agent_client_protocol::v1::schema::{
        PermissionOption, PermissionOptionKind, RequestPermissionRequest, ToolCallId,
        ToolCallUpdate, ToolCallUpdateFields,
    };
    use egui::{Pos2, Vec2};
    use vimrs_agents::{SkillDiscoveryReport, SkillScope};

    use super::*;
    use crate::agents_panel::ai_team_chat::{
        apply_popup_selection, compute_composer_popup, ComposerPopupKind,
    };
    use crate::agents_panel::skills_ui::{filtered_skills, SkillSourceFilter};

    #[test]
    fn wizard_compliance_options_disable_unsafe_choices_with_tooltips() {
        let guard = ComplianceGuard::new(PolicyTable::bundled_default().expect("policies"));
        let opts = evaluate_provider_auth_options(&guard);

        let codex = opts
            .iter()
            .find(|o| o.provider == OfficialProvider::Codex && o.auth == AuthMode::ChatGpt)
            .expect("codex+chatgpt");
        assert!(codex.enabled);
        assert_eq!(codex.badge, SafetyBadge::Green);

        let agy = opts
            .iter()
            .find(|o| o.provider == OfficialProvider::Agy && o.auth == AuthMode::Google)
            .expect("agy+google");
        assert!(agy.enabled);
        assert_eq!(agy.badge, SafetyBadge::Yellow);

        let claude_sub = opts
            .iter()
            .find(|o| o.provider == OfficialProvider::Claude && o.auth == AuthMode::Subscription)
            .expect("claude+subscription");
        assert!(!claude_sub.enabled);
        assert_eq!(claude_sub.badge, SafetyBadge::Red);
        assert!(claude_sub.tooltip.contains("api_key"));
        assert!(claude_sub.tooltip.contains("terminal_only"));

        let oc_claude_sub = opts
            .iter()
            .find(|o| {
                o.provider == OfficialProvider::OpenCode && o.auth == AuthMode::ClaudeSubscription
            })
            .expect("opencode+claude_subscription");
        assert!(!oc_claude_sub.enabled);
        assert_eq!(oc_claude_sub.badge, SafetyBadge::Red);
    }

    #[test]
    fn mention_autocomplete_matches_all_thai_roles_and_agent_names() {
        let team = build_default_starter_team();
        let members = team.members_in_channel("general");

        let (idx, all_cands) =
            compute_mention_candidates("ช่วยด้วย @", &members).expect("autocomplete active");
        assert!(all_cands.iter().any(|c| c.insert_token == "all"));
        assert!(all_cands.iter().any(|c| c.insert_token == "ทุกคน"));
        assert!(all_cands.iter().any(|c| c.insert_token == "codex"));
        assert!(all_cands.iter().any(|c| c.insert_token == "หัวหน้าทีม"));
        assert_eq!(&"ช่วยด้วย @"[idx..], "@");

        // Thai role prefix filtering works.
        let (_, thai_cands) = compute_mention_candidates("@นักพัฒ", &members).expect("thai filter");
        assert!(thai_cands.iter().any(|c| c.insert_token == "นักพัฒนา"));

        // Email address does NOT trigger mention autocomplete.
        assert!(compute_mention_candidates("user@codex", &members).is_none());
    }

    #[test]
    fn timeline_memory_is_strictly_bounded_to_500_entries_in_ram() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut ctrl = AiTeamController::new(dir.path().to_path_buf());
        for i in 0..620 {
            ctrl.push_system_entry("general", &format!("entry-{i}"));
        }
        let entries = ctrl.timelines.get("general").expect("general timeline");
        assert_eq!(entries.len(), MAX_MESSAGES_IN_RAM);
        assert_eq!(ctrl.evicted_counts.get("general").copied(), Some(120));
    }

    #[test]
    fn permission_card_forwards_allow_and_deny_decisions() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut ctrl = AiTeamController::new(dir.path().to_path_buf());

        let (tx1, rx1) = tokio::sync::oneshot::channel();
        ctrl.handle_async_message(UiAsyncMessage::Permission(Box::new(
            PermissionRequestEvent {
                agent_name: "codex".to_string(),
                working_dir: dir.path().to_path_buf(),
                request: RequestPermissionRequest::new(
                    "s1",
                    ToolCallUpdate::new(
                        ToolCallId::new("t1"),
                        ToolCallUpdateFields::new().title("Run cargo test".to_string()),
                    ),
                    vec![PermissionOption::new(
                        "allow",
                        "Allow",
                        PermissionOptionKind::AllowOnce,
                    )],
                ),
                respond_tx: tx1,
            },
        )));
        assert_eq!(ctrl.pending_permission_count(), 1);
        assert!(ctrl.has_pending_permission());
        let id1 = ctrl.pending_permissions[0].id;
        ctrl.respond_permission(id1, PermissionDecision::Allow);
        assert_eq!(ctrl.pending_permission_count(), 0);
        assert!(!ctrl.has_pending_permission());
        assert_eq!(
            rx1.blocking_recv().expect("decision"),
            PermissionDecision::Allow
        );

        let (tx2, rx2) = tokio::sync::oneshot::channel();
        ctrl.handle_async_message(UiAsyncMessage::Permission(Box::new(
            PermissionRequestEvent {
                agent_name: "agy".to_string(),
                working_dir: dir.path().to_path_buf(),
                request: RequestPermissionRequest::new(
                    "s2",
                    ToolCallUpdate::new(ToolCallId::new("t2"), ToolCallUpdateFields::new()),
                    vec![],
                ),
                respond_tx: tx2,
            },
        )));
        let id2 = ctrl.pending_permissions[0].id;
        ctrl.respond_permission(id2, PermissionDecision::Deny);
        assert_eq!(
            rx2.blocking_recv().expect("decision"),
            PermissionDecision::Deny
        );
    }

    #[test]
    fn shell_gate_confirmation_card_displays_exact_cwd_and_command_and_enforces_approval() {
        let dir = tempfile::tempdir().expect("tempdir");
        let expected_cwd = dir.path().canonicalize().expect("canonicalize");
        let mut ctrl = AiTeamController::new(expected_cwd.clone());

        let (gate, mut gate_rx) = ShellExecutionGate::channel(4);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("rt");

        // Request shell execution in background and verify PendingPermissionCard exposes exact cwd + cmd.
        let cwd_for_cmd = expected_cwd.clone();
        let gate_clone = gate.clone();
        let exec_task = rt.spawn(async move {
            gate_clone
                .request_and_execute(
                    "coder",
                    cwd_for_cmd,
                    "echo denied-by-ui".to_owned(),
                    Vec::new(),
                    Some("run check".to_owned()),
                    None,
                )
                .await
        });

        let pending = rt.block_on(gate_rx.recv()).expect("pending shell approval");
        ctrl.handle_async_message(UiAsyncMessage::ShellApproval(Box::new(pending)));
        assert_eq!(ctrl.pending_permission_count(), 1);
        let card = &ctrl.pending_permissions[0];
        assert_eq!(card.working_dir, expected_cwd);
        assert_eq!(card.shell_command.as_deref(), Some("echo denied-by-ui"));
        let card_id = card.id;

        // Denying via UI blocks execution.
        ctrl.respond_permission(card_id, PermissionDecision::Deny);
        let err = rt
            .block_on(exec_task)
            .expect("join")
            .expect_err("UI deny must block shell command");
        assert!(matches!(err, vimrs_agents::AgentsError::PermissionDenied(_)));
    }

    #[test]
    fn wizard_builds_and_saves_compliant_team_and_rejects_blocked_member() {
        let dir = tempfile::tempdir().expect("tempdir");
        let guard = ComplianceGuard::new(PolicyTable::bundled_default().expect("policies"));
        let mut wiz = NewTeamWizard::default();
        wiz.select_template(WizardTemplate::BugfixReview);
        let team = wiz.build_team(&guard).expect("compliant default team");
        let path = team.save_to_workspace(dir.path()).expect("save team");
        assert!(path.exists());

        // Switching a member to blocked claude+subscription MUST be rejected.
        wiz.members[0].provider = OfficialProvider::Claude;
        wiz.members[0].auth = AuthMode::Subscription;
        assert!(wiz.build_team(&guard).is_err());
    }

    #[test]
    fn ai_team_ui_renders_menu_wizard_accounts_and_workspace_headlessly() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut ctrl = AiTeamController::new(dir.path().to_path_buf());
        ctrl.push_system_entry("general", "Welcome to AI Team");
        ctrl.push_tool_card(
            "general",
            "agy",
            ToolDiffCard {
                id: "tc-1".to_string(),
                title: "Edit src/main.rs".to_string(),
                status: "Completed".to_string(),
                lines: vec!["- old".to_string(), "+ new".to_string()],
                resolved_path: None,
                expanded: true,
            },
        );
        let ctx = egui::Context::default();
        let rect = Rect::from_min_size(Pos2::new(0.0, 38.0), Vec2::new(1200.0, 720.0));
        let anchor = Rect::from_min_size(Pos2::new(820.0, 6.0), Vec2::new(100.0, 26.0));

        for theme in [Theme::macos_dark(), Theme::macos_light()] {
            ctrl.workspace_open = true;
            ctrl.menu_open = true;
            for overlay in [
                AiTeamOverlay::None,
                AiTeamOverlay::NewTeamWizard,
                AiTeamOverlay::OpenTeam,
                AiTeamOverlay::AddTeammate,
                AiTeamOverlay::AccountsSafety,
            ] {
                ctrl.overlay = overlay;
                for step in 1..=3_u8 {
                    ctrl.wizard.step = step;
                    let _ = ctx.run(egui::RawInput::default(), |ctx| {
                        let _ = ctrl.show(ctx, rect, anchor, &theme);
                    });
                }
            }
        }
    }

    #[test]
    fn controller_persists_room_messages_to_jsonl_and_restores_on_reload() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut ctrl = AiTeamController::new(dir.path().to_path_buf());
        ctrl.handle_room_event(RoomEvent::MessagePosted {
            channel: "general".to_string(),
            message: vimrs_agents::RoomMessage {
                seq: 1,
                channel: "general".to_string(),
                author: MessageAuthor::User("tsuna".to_string()),
                content: "ช่วยออกแบบ API หน่อย".to_string(),
                depth: 0,
                round: None,
            },
        });
        ctrl.handle_room_event(RoomEvent::MessagePosted {
            channel: "general".to_string(),
            message: vimrs_agents::RoomMessage {
                seq: 2,
                channel: "general".to_string(),
                author: MessageAuthor::Agent {
                    name: "agy".to_string(),
                    role: "Lead".to_string(),
                },
                content: "Sure, starting with the schema.".to_string(),
                depth: 0,
                round: None,
            },
        });

        let reloaded = AiTeamController::new(dir.path().to_path_buf());
        let restored = reloaded
            .timelines
            .get("general")
            .expect("restored general timeline");
        assert_eq!(restored.len(), 2);
    }

    #[test]
    fn docked_drawer_and_expanded_workspace_render_dark_and_light() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut ctrl = AiTeamController::new(dir.path().to_path_buf());
        assert!(!ctrl.is_any_ui_open());
        assert_eq!(ctrl.drawer_width(), 0.0);

        ctrl.toggle();
        assert!(ctrl.workspace_open);
        assert!(ctrl.is_docked());
        assert!((ctrl.drawer_width() - DEFAULT_DRAWER_WIDTH).abs() < 0.01);
        assert!(ctrl.captures_keyboard());

        let ctx = egui::Context::default();
        let rect = Rect::from_min_size(Pos2::new(0.0, 38.0), Vec2::new(1280.0, 760.0));
        let anchor = Rect::from_min_size(Pos2::new(900.0, 6.0), Vec2::new(100.0, 26.0));

        // Render Quick-Start onboarding + all 4 tabs in docked AND expanded mode across dark & light.
        for theme in [Theme::macos_dark(), Theme::macos_light()] {
            for docked in [true, false] {
                ctrl.set_docked(docked);
                for tab in [
                    AiTeamTab::Chat,
                    AiTeamTab::Team,
                    AiTeamTab::Skills,
                    AiTeamTab::Tasks,
                ] {
                    ctrl.active_tab = tab;
                    let _ = ctx.run(egui::RawInput::default(), |ctx| {
                        let _ = ctrl.show(ctx, rect, anchor, &theme);
                    });
                }
            }
        }
    }

    #[test]
    fn composer_slash_and_mention_autocomplete_and_headless_render() {
        let dir = tempfile::tempdir().expect("tempdir");
        let skill_dir = dir.path().join(".agents/skills/rust-review");
        std::fs::create_dir_all(&skill_dir).expect("mkdir skill");
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: rust-review\ndescription: Review Rust code for safety\nargument-hint: \"[file]\"\n---\n# Rust Review\nCheck unsafe and unwrap usage.\n",
        )
        .expect("write skill");

        let mut ctrl = AiTeamController::new(dir.path().to_path_buf());
        ctrl.toggle();
        let members = ctrl.team.members_in_channel("general");

        // Slash autocomplete finds both built-in commands and workspace skill.
        let slash_popup =
            compute_composer_popup("/rust", &members, &ctrl.skills).expect("slash popup");
        match &slash_popup {
            ComposerPopupKind::Slash { items, .. } => {
                assert!(items.iter().any(|i| i.command == "rust-review"));
            }
            ComposerPopupKind::Mention { .. } => panic!("expected slash popup"),
        }

        let mut text = "/rust".to_string();
        assert!(apply_popup_selection(&mut text, &slash_popup, 0));
        assert_eq!(text, "/rust-review ");

        // Render composer with active slash popup in dark and light themes.
        ctrl.composer_text = "/".to_string();
        let ctx = egui::Context::default();
        let rect = Rect::from_min_size(Pos2::new(0.0, 38.0), Vec2::new(1100.0, 720.0));
        let anchor = Rect::from_min_size(Pos2::new(820.0, 6.0), Vec2::new(100.0, 26.0));
        for theme in [Theme::macos_dark(), Theme::macos_light()] {
            let _ = ctx.run(egui::RawInput::default(), |ctx| {
                let _ = ctrl.show(ctx, rect, anchor, &theme);
            });
        }

        // Also test `@` popup render.
        ctrl.composer_text = "help @".to_string();
        for theme in [Theme::macos_dark(), Theme::macos_light()] {
            let _ = ctx.run(egui::RawInput::default(), |ctx| {
                let _ = ctrl.show(ctx, rect, anchor, &theme);
            });
        }
    }

    #[test]
    fn skills_tab_filtering_pinning_preview_and_prompt_injection() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ws_skill = vimrs_agents::parse_skill_markdown(
            "---\nname: ws-lint\ndescription: Workspace lint helper\n---\nRun cargo clippy.",
            "ws-lint",
            SkillScope::Workspace,
            ".agents/skills".to_string(),
            dir.path().join(".agents/skills/ws-lint/SKILL.md"),
        )
        .expect("parse ws skill");
        let user_skill = vimrs_agents::parse_skill_markdown(
            "---\nname: claude-audit\ndescription: Security audit checklist\n---\nAudit auth paths.",
            "claude-audit",
            SkillScope::User,
            "~/.claude/skills".to_string(),
            dir.path().join("claude-audit/SKILL.md"),
        )
        .expect("parse user skill");

        let mut ctrl = AiTeamController::new(dir.path().to_path_buf());
        ctrl.skills = SkillRegistry::from_report(SkillDiscoveryReport {
            skills: vec![ws_skill, user_skill],
            scanned_roots: vec![dir.path().to_path_buf()],
            warnings: vec![],
        });

        assert_eq!(
            filtered_skills(&ctrl.skills, "", SkillSourceFilter::Workspace).len(),
            1
        );
        assert_eq!(
            filtered_skills(&ctrl.skills, "", SkillSourceFilter::Claude).len(),
            1
        );
        assert_eq!(
            filtered_skills(&ctrl.skills, "lint", SkillSourceFilter::All).len(),
            1
        );

        // Pinning injects into PromptExtras.skill_blocks via render_skill_injection.
        assert!(ctrl.skills_ui.toggle_pin("ws-lint"));
        let extras = ctrl.build_prompt_extras(None, "");
        assert_eq!(extras.skill_blocks.len(), 1);
        assert!(extras.skill_blocks[0].contains("<skill name=\"ws-lint\""));
        assert!(extras.skill_blocks[0].contains("Run cargo clippy."));

        // Render Skills tab + SkillPreview modal headlessly in dark & light.
        ctrl.toggle();
        ctrl.active_tab = AiTeamTab::Skills;
        ctrl.skills_ui.preview_skill_name = Some("ws-lint".to_string());
        ctrl.overlay = AiTeamOverlay::SkillPreview;
        let ctx = egui::Context::default();
        let rect = Rect::from_min_size(Pos2::new(0.0, 38.0), Vec2::new(1100.0, 720.0));
        let anchor = Rect::from_min_size(Pos2::new(820.0, 6.0), Vec2::new(100.0, 26.0));
        for theme in [Theme::macos_dark(), Theme::macos_light()] {
            let _ = ctx.run(egui::RawInput::default(), |ctx| {
                let _ = ctrl.show(ctx, rect, anchor, &theme);
            });
        }
    }

    #[test]
    fn streaming_turn_chunks_and_skill_invoked_and_open_with_context() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut ctrl = AiTeamController::new(dir.path().to_path_buf());

        // Ctrl+Shift+L context handoff opens drawer and attaches CodeContext.
        ctrl.open_with_context(CodeContext {
            file_path: Some(PathBuf::from("crates/ui/src/app.rs")),
            language: "rust".to_string(),
            cursor_line: 41,
            cursor_col: 4,
            selection_range: Some((41, 79)),
            selected_text: Some("fn main() {}".to_string()),
            prefix_context: String::new(),
            suffix_context: String::new(),
        });
        assert!(ctrl.workspace_open);
        assert_eq!(ctrl.active_tab, AiTeamTab::Chat);
        assert!(ctrl.attached_context.is_some());

        // TurnChunk streaming populates buffer, SkillInvoked adds skill pill, TurnCompleted clears stream.
        ctrl.handle_room_event(RoomEvent::SkillInvoked {
            channel: "general".to_string(),
            skill_name: "at-review".to_string(),
            targets: vec!["agy".to_string()],
        });
        ctrl.handle_room_event(RoomEvent::TurnStarted {
            channel: "general".to_string(),
            agent: "agy".to_string(),
            depth: 0,
            round: None,
        });
        ctrl.handle_room_event(RoomEvent::TurnChunk {
            channel: "general".to_string(),
            agent: "agy".to_string(),
            text_delta: "```rust\nfn demo() {}\n```".to_string(),
        });
        assert_eq!(
            ctrl.streaming_buffers
                .get(&("general".to_string(), "agy".to_string()))
                .map(String::as_str),
            Some("```rust\nfn demo() {}\n```")
        );

        // Render live streaming Markdown card headlessly in dark & light.
        let ctx = egui::Context::default();
        let rect = Rect::from_min_size(Pos2::new(0.0, 38.0), Vec2::new(1100.0, 720.0));
        let anchor = Rect::from_min_size(Pos2::new(820.0, 6.0), Vec2::new(100.0, 26.0));
        for theme in [Theme::macos_dark(), Theme::macos_light()] {
            let _ = ctx.run(egui::RawInput::default(), |ctx| {
                let _ = ctrl.show(ctx, rect, anchor, &theme);
            });
        }

        ctrl.handle_room_event(RoomEvent::TurnCompleted {
            channel: "general".to_string(),
            agent: "agy".to_string(),
            depth: 0,
            round: None,
            response: "done".to_string(),
        });
        assert!(ctrl.streaming_buffers.is_empty());

        // Slash commands `/mode`, `/clear`, `/help` work locally.
        ctrl.composer_text = "/mode debate".to_string();
        ctrl.submit_composer(&ctx);
        assert_eq!(ctrl.team.mode, TeamMode::Debate);

        ctrl.composer_text = "/clear".to_string();
        ctrl.submit_composer(&ctx);
        assert!(!ctrl.timelines.contains_key("general"));

        ctrl.composer_text = "/help".to_string();
        ctrl.submit_composer(&ctx);
        assert_eq!(ctrl.timelines.get("general").map(VecDeque::len), Some(1));
    }

    #[test]
    fn p0_fixes_stop_reset_tool_update_in_place_timeout_and_host_hooks() {
        use agent_client_protocol::v1::schema::{
            Plan, PlanEntry, PlanEntryPriority, ToolCall, ToolCallStatus,
        };

        let dir = tempfile::tempdir().expect("tempdir");
        let demo_file = dir.path().join("src").join("demo.rs");
        std::fs::create_dir_all(demo_file.parent().expect("parent")).expect("mkdir src");
        std::fs::write(&demo_file, "fn main() {}\n").expect("write demo.rs");

        let mut ctrl = AiTeamController::new(dir.path().to_path_buf());
        let ctx = egui::Context::default();

        // 1. Stop All sets stopped flag (while a turn signal is active); subsequent
        //    submit_composer resets stop_controller cleanly so future turns aren't cancelled.
        let active_signal = ctrl.stop_controller.signal();
        ctrl.stop_all();
        assert!(active_signal.is_stopped());
        assert!(ctrl.stop_controller.is_stopped());
        ctrl.set_auto_connect(false);
        assert!(!ctrl.auto_connect());
        assert!(ctrl.prepare_autoconnect_members().is_empty());

        ctrl.composer_text = "hello team".to_string();
        ctrl.submit_composer(&ctx);
        assert!(
            !ctrl.stop_controller.is_stopped(),
            "submit_composer must reset stop_controller after stop_all"
        );
        assert!(!active_signal.is_stopped());

        // 2. Double-submit guard while is_running preserves typed composer text.
        ctrl.is_running = true;
        ctrl.composer_text = "queued message".to_string();
        ctrl.submit_composer(&ctx);
        assert_eq!(ctrl.composer_text, "queued message");

        // `/stop` still works even while `is_running`.
        ctrl.composer_text = "/stop".to_string();
        ctrl.submit_composer(&ctx);
        assert!(!ctrl.is_running);

        // 3. ToolCall followed by ToolCallUpdate updates existing card in-place & caches path.
        ctrl.clear_active_channel();
        ctrl.handle_agent_event(AgentEvent::Update {
            agent_name: "codex".to_string(),
            session_id: "s1".to_string(),
            update: Box::new(SessionUpdate::ToolCall(
                ToolCall::new(ToolCallId::new("tc-42"), "Edit src/demo.rs")
                    .status(ToolCallStatus::InProgress),
            )),
        });
        assert_eq!(ctrl.timelines.get("general").map(VecDeque::len), Some(1));
        ctrl.handle_agent_event(AgentEvent::Update {
            agent_name: "codex".to_string(),
            session_id: "s1".to_string(),
            update: Box::new(SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                ToolCallId::new("tc-42"),
                ToolCallUpdateFields::new().status(ToolCallStatus::Completed),
            ))),
        });
        let entries = ctrl.timelines.get("general").expect("general timeline");
        assert_eq!(
            entries.len(),
            1,
            "ToolCallUpdate must update existing ToolDiffCard in-place"
        );
        match &entries[0].kind {
            TimelineKind::ToolCard(card) => {
                assert_eq!(card.id, "tc-42");
                assert_eq!(card.status, "Completed");
                assert_eq!(card.resolved_path.as_deref(), Some(demo_file.as_path()));
            }
            TimelineKind::Message { .. } => panic!("expected ToolCard"),
        }

        // 4. Plan uses structured PlanItemStatus (zero emojis).
        ctrl.handle_agent_event(AgentEvent::Update {
            agent_name: "codex".to_string(),
            session_id: "s1".to_string(),
            update: Box::new(SessionUpdate::Plan(Plan::new(vec![
                PlanEntry::new(
                    "Step A",
                    PlanEntryPriority::High,
                    PlanEntryStatus::Completed,
                ),
                PlanEntry::new(
                    "Step B",
                    PlanEntryPriority::Medium,
                    PlanEntryStatus::InProgress,
                ),
                PlanEntry::new("Step C", PlanEntryPriority::Low, PlanEntryStatus::Pending),
            ]))),
        });
        assert_eq!(ctrl.plan_items.len(), 3);
        assert_eq!(ctrl.plan_items[0].status, PlanItemStatus::Completed);
        assert_eq!(ctrl.plan_items[1].status, PlanItemStatus::InProgress);
        assert_eq!(ctrl.plan_items[2].status, PlanItemStatus::Pending);

        // 5. AgentTimedOut resets Thinking -> Connected and clears streaming buffer.
        ctrl.member_status
            .insert("codex".to_string(), MemberRuntimeStatus::Thinking);
        ctrl.streaming_buffers.insert(
            ("general".to_string(), "codex".to_string()),
            "partial".to_string(),
        );
        ctrl.handle_room_event(RoomEvent::AgentTimedOut {
            channel: "general".to_string(),
            agent: "codex".to_string(),
            timeout: std::time::Duration::from_secs(60),
        });
        assert_eq!(
            ctrl.member_status.get("codex"),
            Some(&MemberRuntimeStatus::Connected)
        );
        assert!(ctrl.streaming_buffers.is_empty());

        // 6. captures_keyboard includes menu_open; compliance_guard shares Arc; drawer width clamps.
        ctrl.workspace_open = false;
        ctrl.menu_open = true;
        assert!(ctrl.captures_keyboard());
        assert!(ctrl.dismiss_top_layer());
        assert!(!ctrl.menu_open);

        assert!(Arc::ptr_eq(&ctrl.compliance_guard(), &ctrl.compliance));
        ctrl.set_drawer_width(512.0);
        assert!((ctrl.preferred_drawer_width() - 512.0).abs() < 0.01);
        ctrl.set_drawer_width(50.0);
        assert!((ctrl.preferred_drawer_width() - MIN_DRAWER_WIDTH).abs() < 0.01);

        // Narrow window preserves MIN_EDITOR_WIDTH = 240.0.
        let narrow = ai_team_view::compute_docked_drawer_width(440.0, 500.0);
        assert!(
            500.0 - narrow >= ai_team_view::MIN_EDITOR_WIDTH,
            "narrow window starved editor: drawer={narrow}"
        );
    }

    #[test]
    fn targeted_skill_autocomplete_use_preserves_mention_and_member_actions_work() {
        let dir = tempfile::tempdir().expect("tempdir");
        let skill_dir = dir.path().join(".agents/skills/rust-review");
        std::fs::create_dir_all(&skill_dir).expect("mkdir skill");
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: rust-review\ndescription: Review Rust code\n---\nCheck safety.\n",
        )
        .expect("write skill");

        let mut ctrl = AiTeamController::new(dir.path().to_path_buf());
        ctrl.load_team(build_default_starter_team());
        let members = ctrl.team.members_in_channel("general");

        // `@codex /rust` triggers skill autocomplete preserving `@codex `.
        let popup =
            compute_composer_popup("@codex /rust", &members, &ctrl.skills).expect("targeted slash");
        match &popup {
            ComposerPopupKind::Slash {
                replace_start,
                items,
            } => {
                assert_eq!(*replace_start, "@codex ".len());
                assert!(items.iter().any(|i| i.command == "rust-review"));
            }
            ComposerPopupKind::Mention { .. } => panic!("expected slash popup"),
        }
        let mut text = "@codex /rust".to_string();
        assert!(apply_popup_selection(&mut text, &popup, 0));
        assert_eq!(text, "@codex /rust-review ");

        // `Use` preserves existing `@codex ` prefix instead of clobbering it.
        ctrl.composer_text = "@codex ".to_string();
        ctrl.insert_skill_into_composer("rust-review");
        assert_eq!(ctrl.composer_text, "@codex /rust-review ");

        ctrl.composer_text.clear();
        ctrl.insert_skill_into_composer("rust-review");
        assert_eq!(ctrl.composer_text, "/rust-review ");

        // Save team, mention, disconnect, and remove member work cleanly.
        ctrl.save_current_team();
        assert!(has_saved_teams(dir.path()));

        ctrl.composer_text.clear();
        ctrl.insert_mention_into_composer("agy");
        assert_eq!(ctrl.composer_text, "@agy ");

        let before = ctrl.team.members.len();
        assert!(before >= 2);
        assert!(ctrl.remove_member("opencode"));
        assert_eq!(ctrl.team.members.len(), before - 1);
        ctrl.disconnect_member("codex");
        assert_eq!(
            ctrl.member_status.get("codex"),
            Some(&MemberRuntimeStatus::Disconnected)
        );
    }

    #[test]
    fn esc_dismisses_composer_autocomplete_before_unfocusing_drawer() {
        let dir = tempfile::tempdir().expect("tempdir");
        let skill_dir = dir.path().join(".agents/skills/at-commit");
        std::fs::create_dir_all(&skill_dir).expect("mkdir skill");
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: at-commit\ndescription: Generate commit message\n---\nDraft commit.\n",
        )
        .expect("write skill");

        let mut ctrl = AiTeamController::new(dir.path().to_path_buf());
        ctrl.load_team(build_default_starter_team());
        ctrl.workspace_open = true;
        ctrl.docked = true;
        ctrl.active_tab = AiTeamTab::Chat;
        ctrl.drawer_focused = true;
        ctrl.composer_text = "/at-".to_string();

        assert!(ctrl.has_active_composer_autocomplete());

        // First Esc closes ONLY the slash autocomplete popover and keeps drawer/composer focused.
        assert!(ctrl.dismiss_top_layer());
        assert!(!ctrl.has_active_composer_autocomplete());
        assert!(ctrl.drawer_focused);
        assert!(ctrl.focus_composer_next_frame);
        assert!(ctrl.captures_keyboard());

        // Second Esc unfocuses the docked drawer cleanly.
        assert!(ctrl.dismiss_top_layer());
        assert!(!ctrl.drawer_focused);
        assert!(!ctrl.captures_keyboard());

        // Third Esc is a no-op.
        assert!(!ctrl.dismiss_top_layer());
    }

    #[test]
    fn workspace_repo_map_async_notification_updates_evicts_and_shares_with_mcp() {
        let dir = tempfile::tempdir().expect("tempdir");
        let src_dir = dir.path().join("src");
        std::fs::create_dir_all(&src_dir).expect("mkdir src");
        let file_a = src_dir.join("alpha.rs");
        let file_b = src_dir.join("beta.rs");
        std::fs::write(&file_a, "pub fn initial_alpha() -> usize { 1 }\n").expect("write alpha");
        std::fs::write(&file_b, "pub fn initial_beta() -> usize { 2 }\n").expect("write beta");

        let pool = Arc::new(UiWorkerPool::new().expect("worker pool"));
        let mut ctrl = AiTeamController::new_with_pool(dir.path().to_path_buf(), Arc::clone(&pool));
        let _ = ctrl.ensure_worker_and_mcp().expect("ensure mcp");
        let hub_map = ctrl.mcp_hub.as_ref().expect("mcp hub").repo_map();

        // Incremental async notification updates BOTH controller RepoMap and RoomMcpHub's shared RepoMap.
        ctrl.notify_file_modified(file_a.clone());
        ctrl.notify_file_modified(file_b.clone());

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            if ctrl.repo_map().get("src/alpha.rs").is_some()
                && ctrl.repo_map().get("src/beta.rs").is_some()
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        assert!(
            hub_map
                .render_for_planner(4096)
                .contains("initial_alpha"),
            "RoomMcpHub must share the live WorkspaceRepoMap instance"
        );

        // Overwrite alpha.rs and verify incremental refresh picks up the new symbol.
        std::fs::write(&file_a, "pub fn renamed_alpha() -> usize { 99 }\n")
            .expect("rewrite alpha");
        ctrl.notify_file_modified(file_a.clone());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            if ctrl.repo_map().render_for_planner(4096).contains("renamed_alpha") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        assert!(ctrl.repo_map().render_for_planner(4096).contains("renamed_alpha"));
        assert!(!ctrl.repo_map().render_for_planner(4096).contains("initial_alpha"));

        // Deleting alpha.rs and calling notify_file_modified evicts it cleanly inside the worker.
        std::fs::remove_file(&file_a).expect("remove alpha");
        ctrl.notify_file_modified(file_a);
        // Explicitly calling notify_file_removed evicts beta.rs cleanly as well.
        ctrl.notify_file_removed(file_b);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            if ctrl.repo_map().get("src/alpha.rs").is_none()
                && ctrl.repo_map().get("src/beta.rs").is_none()
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        assert!(ctrl.repo_map().get("src/alpha.rs").is_none());
        assert!(ctrl.repo_map().get("src/beta.rs").is_none());

        // Switching workspace root resets WorkspaceRepoMap and updates RoomMcpHub cleanly.
        let other = tempfile::tempdir().expect("other tempdir");
        ctrl.set_workspace_root(other.path().to_path_buf());
        let new_hub_map = ctrl.mcp_hub.as_ref().expect("mcp hub").repo_map();
        assert_eq!(ctrl.workspace_root, other.path());
        assert_eq!(new_hub_map.stats().tracked_files, 0);
    }

    #[test]
    fn cached_lsp_diagnostics_sync_bridges_into_composite_diagnostic_checker() {
        use vimrs_agents::{DiagnosticChecker, DiagnosticSeverity};

        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("lib.rs");
        std::fs::write(&file, "pub fn ok() {}\n").expect("write lib.rs");

        let ctrl = AiTeamController::new(dir.path().to_path_buf());
        ctrl.sync_lsp_diagnostics(
            file.clone(),
            vec![LspDiagnosticEntry {
                line: 4,
                col: 9,
                severity: DiagnosticSeverity::Error,
                message: "mismatched types: expected u32, found &str".to_owned(),
            }],
        );

        let checker = CompositeDiagnosticChecker::with_treesitter_and_lsp(ctrl.lsp_diagnostics());
        let combined = checker.check(dir.path(), &file, "pub fn broken( {\n");
        assert!(
            combined.iter().any(|d| d.message.contains("mismatched types")),
            "expected bridged LSP diagnostic in CompositeDiagnosticChecker: {combined:?}"
        );
        assert!(
            combined.len() >= 2,
            "expected both Tree-sitter syntax diagnostic and bridged LSP diagnostic: {combined:?}"
        );

        ctrl.clear_lsp_diagnostics(&file);
        let after_clear = checker.check(dir.path(), &file, "pub fn clean() {}\n");
        assert!(after_clear.is_empty(), "expected cleared diagnostics, got {after_clear:?}");
    }

    #[test]
    fn structured_pipeline_missing_enterprise_endpoint_posts_actionable_notice() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut ctrl = AiTeamController::new(dir.path().to_path_buf());
        let ctx = egui::Context::default();

        // Switch via `/mode pipeline` slash command.
        ctrl.composer_text = "/mode pipeline".to_owned();
        ctrl.submit_composer(&ctx);
        assert_eq!(ctrl.team.mode, TeamMode::StructuredPipeline);

        // Submitting a task with no `[enterprise]` endpoints configured must not panic or hang.
        ctrl.composer_text = "Implement structured logging".to_owned();
        ctrl.submit_composer(&ctx);
        assert!(!ctrl.is_running);

        let entries = ctrl.timelines.get("general").expect("general timeline");
        let notice = entries
            .iter()
            .rev()
            .find_map(|e| match &e.kind {
                TimelineKind::Message { text, .. } if text.contains("[enterprise]") => {
                    Some(text.as_str())
                }
                _ => None,
            })
            .expect("actionable [enterprise] guidance message in timeline");
        assert!(notice.contains("OpenAiCompatible"));
        assert!(notice.contains("AzureOpenAi"));
        assert!(notice.contains("Ollama"));
        assert!(notice.contains("AnthropicCompatible"));
    }

    #[test]
    fn structured_pipeline_live_dispatch_and_single_agent_stop_cancellation() {
        use std::collections::BTreeMap;
        use std::sync::atomic::AtomicUsize;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use vimrs::config::{EndpointProfile, EndpointProviderKind};

        let dir = tempfile::tempdir().expect("tempdir");
        let src_dir = dir.path().join("src");
        std::fs::create_dir_all(&src_dir).expect("mkdir src");
        let target_file = src_dir.join("calc.rs");
        std::fs::write(&target_file, "pub fn add(a: i32, b: i32) -> i32 {\n    a - b\n}\n")
            .expect("write calc.rs");

        let pool = Arc::new(UiWorkerPool::new().expect("worker pool"));

        // Local mock OpenAI-compatible HTTP server driving Planner -> Coder (patch_file) -> Reviewer.
        let (addr, server_handle) = pool.runtime().block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind loopback mock server");
            let addr = listener.local_addr().expect("local addr");
            let step = Arc::new(AtomicUsize::new(0));
            let step_clone = Arc::clone(&step);
            let task = tokio::spawn(async move {
                loop {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        break;
                    };
                    let call_idx = step_clone.fetch_add(1, Ordering::SeqCst);
                    tokio::spawn(async move {
                        let mut buf = vec![0u8; 32 * 1024];
                        let _ = stream.read(&mut buf).await;

                        let body = match call_idx {
                            // 0: Planner returns structured 1-subtask plan.
                            0 => serde_json::json!({
                                "choices": [{
                                    "message": {
                                        "role": "assistant",
                                        "content": "{\"summary\":\"Fix add implementation\",\"subtasks\":[{\"id\":1,\"title\":\"Fix subtraction bug in add\",\"target_files\":[\"src/calc.rs\"],\"acceptance_criteria\":\"add returns a + b\"}]}"
                                    }
                                }],
                                "usage": { "prompt_tokens": 100, "completion_tokens": 40 }
                            }),
                            // 1: Coder invokes `patch_file` to stage the fix in RAM.
                            1 => serde_json::json!({
                                "choices": [{
                                    "message": {
                                        "role": "assistant",
                                        "content": "",
                                        "tool_calls": [{
                                            "id": "call_patch_1",
                                            "type": "function",
                                            "function": {
                                                "name": "patch_file",
                                                "arguments": "{\"path\":\"src/calc.rs\",\"edits\":[{\"search\":\"a - b\",\"replace\":\"a + b\"}]}"
                                            }
                                        }]
                                    }
                                }],
                                "usage": { "prompt_tokens": 80, "completion_tokens": 30 }
                            }),
                            // 2: Coder finishes with concise JSON summary.
                            2 => serde_json::json!({
                                "choices": [{
                                    "message": {
                                        "role": "assistant",
                                        "content": "{\"summary\":\"Fixed add to return a + b\",\"modified_files\":[\"src/calc.rs\"]}"
                                    }
                                }],
                                "usage": { "prompt_tokens": 90, "completion_tokens": 25 }
                            }),
                            // 3: Reviewer approves the staged diff.
                            _ => serde_json::json!({
                                "choices": [{
                                    "message": {
                                        "role": "assistant",
                                        "content": "{\"verdict\":\"approved\",\"notes\":\"Staged diff fixes add cleanly\"}"
                                    }
                                }],
                                "usage": { "prompt_tokens": 70, "completion_tokens": 20 }
                            }),
                        };

                        let payload = body.to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            payload.len(),
                            payload
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                    });
                }
            });
            (addr, task)
        });

        let mut endpoints = BTreeMap::new();
        endpoints.insert(
            "mock".to_owned(),
            EndpointProfile {
                provider: EndpointProviderKind::OpenAiCompatible,
                base_url: format!("http://{addr}"),
                default_model: Some("mock-model".to_owned()),
                timeout_secs: 10,
                ..EndpointProfile::default()
            },
        );
        let enterprise = EnterpriseConfig {
            default_endpoint: Some("mock".to_owned()),
            endpoints,
            role_models: BTreeMap::new(),
        };

        let staged_diffs = Arc::new(RwLock::new(StagedDiffStore::new()));
        let single_agent_stop = Arc::new(StopController::new());
        let mut ctrl = AiTeamController::new_with_pool(dir.path().to_path_buf(), Arc::clone(&pool));
        ctrl.set_security_and_enterprise(SecurityPolicy::default(), enterprise);
        ctrl.set_staged_diffs(Arc::clone(&staged_diffs));
        ctrl.set_stop_controller(Arc::clone(&single_agent_stop));
        ctrl.set_team_mode(TeamMode::StructuredPipeline);

        let ctx = egui::Context::default();
        ctrl.composer_text = "Fix add in src/calc.rs".to_owned();
        ctrl.submit_composer(&ctx);
        assert!(ctrl.is_running);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while ctrl.is_running && std::time::Instant::now() < deadline {
            ctrl.poll_events();
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        ctrl.poll_events();
        assert!(!ctrl.is_running, "pipeline should finish cleanly");

        // Verify staged diff in RAM (disk remains untouched!), telemetry tokens, and timeline summary.
        let disk_text = std::fs::read_to_string(&target_file).expect("read disk calc.rs");
        assert!(disk_text.contains("a - b"), "pipeline must never mutate disk directly");
        {
            let store = staged_diffs.read().expect("read staged_diffs");
            assert_eq!(store.staged_file_count(), 1);
            assert!(store.total_pending_hunks() >= 1);
            let staged = store.get_arc(&target_file).expect("staged calc.rs");
            assert!(staged.staged_text.contains("a + b"));
        }
        let snap = ctrl.live_telemetry();
        assert!(snap.prompt_tokens > 0 && snap.completion_tokens > 0);
        assert_eq!(snap.staged_files, 1);

        let entries = ctrl.timelines.get("general").expect("general timeline");
        assert!(entries.iter().any(|e| e.author_label == "AI Pipeline"));
        assert!(entries.iter().any(|e| match &e.kind {
            TimelineKind::Message { text, .. } => text.contains("Structured Pipeline Completed"),
            _ => false,
        }));
        server_handle.abort();

        // Now verify `single_agent_stop` genuinely cancels an in-flight pipeline run.
        let (slow_addr, slow_handle) = pool.runtime().block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind slow server");
            let addr = listener.local_addr().expect("slow local addr");
            let task = tokio::spawn(async move {
                while let Ok((_stream, _)) = listener.accept().await {
                    // Hold socket open without replying until cancelled.
                    tokio::spawn(async move {
                        let _hold = _stream;
                        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                    });
                }
            });
            (addr, task)
        });

        let mut slow_endpoints = BTreeMap::new();
        slow_endpoints.insert(
            "slow".to_owned(),
            EndpointProfile {
                provider: EndpointProviderKind::OpenAiCompatible,
                base_url: format!("http://{slow_addr}"),
                default_model: Some("slow-model".to_owned()),
                timeout_secs: 30,
                ..EndpointProfile::default()
            },
        );
        ctrl.set_security_and_enterprise(
            SecurityPolicy::default(),
            EnterpriseConfig {
                default_endpoint: Some("slow".to_owned()),
                endpoints: slow_endpoints,
                role_models: BTreeMap::new(),
            },
        );
        ctrl.composer_text = "Task that will be cancelled".to_owned();
        ctrl.submit_composer(&ctx);
        assert!(ctrl.is_running);

        // Give the pipeline a moment to enter the HTTP request, then trigger shared single_agent_stop.
        std::thread::sleep(std::time::Duration::from_millis(60));
        single_agent_stop.stop_all();

        let cancel_deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while ctrl.is_running && std::time::Instant::now() < cancel_deadline {
            ctrl.poll_events();
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        ctrl.poll_events();
        assert!(
            !ctrl.is_running,
            "single_agent_stop.stop_all() must cancel the active AiTeamPipeline run promptly"
        );
        slow_handle.abort();
    }
}
