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

#[path = "ai_team_chat.rs"]
pub mod ai_team_chat;
#[path = "ai_team_modals.rs"]
pub mod ai_team_modals;
#[path = "ai_team_view.rs"]
pub mod ai_team_view;
#[path = "skills_ui.rs"]
pub mod skills_ui;

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use agent_client_protocol::v1::schema::{
    ContentBlock, PlanEntryStatus, SessionUpdate, ToolCallContent,
};
use egui::{Color32, Rect};
use tokio::sync::mpsc;
use vimrs::config::Theme;
use vimrs_agents::{
    build_preset_team, parse_slash_command, probe_installed_providers_fast,
    render_skill_injection, AgentEvent, AgentManager, AgentWorktree, AuthMode, ChannelConfig,
    ChannelContext, CodeContext, ComplianceGuard, DetectedProvider, EmbeddedMcpHost, LoginCommand,
    ManagedAgent, ManagedAgentPool, MessageAuthor, OfficialProvider, PermissionDecision,
    PermissionRequestEvent, PersistedAuthorKind, PolicyDecision, PolicyTable, PromptExtras,
    RoomEvent, RoomMcpHub, RunOutcome, SafetyLevel, SessionStore, SkillRegistry, SlashCommand,
    StopController, TeamConfig, TeamMember, TeamMode, TeamPresetId, TeamRoom, TeamSessionManifest,
    WorktreeManager, DEFAULT_EVENT_CHANNEL_CAPACITY, DEFAULT_PERMISSION_CHANNEL_CAPACITY,
    MAX_MESSAGES_IN_RAM,
};

use crate::agents_panel::ai_team_chat::ComposerAutocompleteState;
use crate::agents_panel::ai_team_modals::{
    show_accounts_safety_modal, show_add_teammate_modal, show_new_team_wizard,
    show_open_team_modal, show_top_dropdown_menu,
};
use crate::agents_panel::ai_team_view::{show_panel_shell, DEFAULT_DRAWER_WIDTH};
use crate::agents_panel::skills_ui::{show_skill_preview_modal, SkillsUiState};
use crate::ui_theme::{apply_egui_theme_visuals, AiPalette};

/// Action emitted by [`AiTeamController::show`] for the host editor (`app.rs`) to execute.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AiTeamAction {
    /// Insert a code snippet (from a Markdown code block) into the active editor buffer.
    InsertCode(String),
    /// Open a local file (from a tool diff card or `SKILL.md` preview) in the editor.
    OpenFile(PathBuf),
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
    /// Legacy short glyph preserved for API compatibility (UI renders vector dots instead).
    #[must_use]
    pub const fn icon(self) -> &'static str {
        match self {
            Self::Green => "🟢",
            Self::Yellow => "🟡",
            Self::Red => "🔴",
        }
    }

    /// Accent color matching the badge severity.
    #[must_use]
    pub const fn color(self) -> Color32 {
        match self {
            Self::Green => Color32::from_rgb(0x22, 0xC5, 0x5E),
            Self::Yellow => Color32::from_rgb(0xF5, 0x9E, 0x0B),
            Self::Red => Color32::from_rgb(0xEF, 0x44, 0x44),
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
    /// Author badge color.
    pub author_color: Color32,
    /// Message or collapsible tool/diff card payload.
    pub kind: TimelineKind,
}

/// Item shown in the Plan / Tasks tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanTaskItem {
    /// Task description.
    pub content: String,
    /// Status marker (`"⏳"`, `"🔄"`, `"✅"`).
    pub status_icon: &'static str,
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

/// Pending ACP `session/request_permission` card waiting for user approval.
pub struct PendingPermissionCard {
    /// Monotonic card ID.
    pub id: u64,
    /// Requesting agent name.
    pub agent_name: String,
    /// Tool call title.
    pub tool_title: String,
    /// Optional preview of tool call input parameters.
    pub detail_preview: String,
    /// Underlying permission event carrying the `oneshot` responder.
    event: PermissionRequestEvent,
}

/// Autocomplete suggestion for the `@` mention composer popup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MentionCandidate {
    /// Text inserted after `@` (e.g. `"all"`, `"ทุกคน"`, `"agy"`, `"ผู้ตรวจโค้ด"`).
    pub insert_token: String,
    /// Secondary bilingual label displayed beside the token.
    pub description: String,
    /// Accent dot color.
    pub color: Color32,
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
    let accent = Color32::from_rgb(0x38, 0xBD, 0xF8);

    if "all".starts_with(&prefix_lower) {
        out.push(MentionCandidate {
            insert_token: "all".to_string(),
            description: "Mention everyone in this channel".to_string(),
            color: accent,
        });
    }
    if "ทุกคน".starts_with(prefix) || prefix.is_empty() {
        out.push(MentionCandidate {
            insert_token: "ทุกคน".to_string(),
            description: "Mention everyone (@all)".to_string(),
            color: accent,
        });
    }

    for member in members {
        let color = parse_hex_color32(&member.color);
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

/// Parses `#RRGGBB` into `egui::Color32` (falls back to sky blue on invalid hex).
#[must_use]
pub fn parse_hex_color32(hex: &str) -> Color32 {
    let Some(raw) = hex.strip_prefix('#') else {
        return Color32::from_rgb(0x38, 0xBD, 0xF8);
    };
    if raw.len() != 6 {
        return Color32::from_rgb(0x38, 0xBD, 0xF8);
    }
    let r = u8::from_str_radix(&raw[0..2], 16).unwrap_or(0x38);
    let g = u8::from_str_radix(&raw[2..4], 16).unwrap_or(0xBD);
    let b = u8::from_str_radix(&raw[4..6], 16).unwrap_or(0xF8);
    Color32::from_rgb(r, g, b)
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
    cwd: PathBuf,
    worktree: Option<AgentWorktree>,
    resume_id: Option<String>,
}

enum UiAsyncMessage {
    Agent(AgentEvent),
    Room(RoomEvent),
    Permission(Box<PermissionRequestEvent>),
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
    /// Whether keyboard focus is currently inside the docked drawer.
    pub(crate) drawer_focused: bool,
    /// Last rendered outer rect of the panel shell.
    pub(crate) last_panel_rect: Option<Rect>,
    /// Active sub-navigation tab (`Chat`, `Team`, `Skills`, `Tasks`).
    pub(crate) active_tab: AiTeamTab,
    /// Whether the header team-switcher popover is open.
    pub(crate) team_switcher_open: bool,
    /// Last theme name applied to `egui::Context` visuals (prevents redundant work).
    last_applied_theme: Option<String>,

    /// Non-optional mandatory Compliance Guard (`policies.toml` + `RateGuard`).
    pub(crate) compliance: Arc<ComplianceGuard>,
    /// Auto-detected locally installed official CLIs (`probe_installed_providers_fast`).
    pub(crate) detected_providers: Vec<DetectedProvider>,
    /// Active team configuration.
    pub(crate) team: TeamConfig,
    /// Active channel name (without `#`).
    pub(crate) active_channel: String,
    /// Isolated bounded timelines per channel (max 500 entries in RAM each).
    pub(crate) timelines: HashMap<String, VecDeque<TimelineEntry>>,
    /// Evicted entry counters per channel.
    pub(crate) evicted_counts: HashMap<String, u64>,
    /// Live streaming buffers keyed by `(channel_lower, agent_lower)`.
    pub(crate) streaming_buffers: HashMap<(String, String), String>,
    /// Next timeline entry ID.
    next_entry_id: u64,
    /// Pending ACP permission request cards.
    pub(crate) pending_permissions: Vec<PendingPermissionCard>,
    /// Next permission card ID.
    next_perm_id: u64,
    /// Plan / task entries reported via ACP `SessionUpdate::Plan`.
    pub(crate) plan_items: Vec<PlanTaskItem>,
    /// Member runtime connection status map.
    pub(crate) member_status: HashMap<String, MemberRuntimeStatus>,

    /// Multiline composer text input buffer.
    pub(crate) composer_text: String,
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

    /// Lazily initialized Tokio runtime (created ONLY when connecting/running agents).
    runtime: Option<tokio::runtime::Runtime>,
    /// Shared embedded `rmcp` room hub (created lazily on first runtime use).
    pub(crate) mcp_hub: Option<Arc<RoomMcpHub>>,
    /// Running loopback embedded `rmcp` server host.
    mcp_host: Option<EmbeddedMcpHost>,
    /// Persistent [`TeamRoom`] per active team preserving multi-turn channel memory.
    persistent_room: Option<Arc<tokio::sync::Mutex<TeamRoom>>>,
    /// Connected live `ManagedAgent` pool shared with the async orchestrator.
    agent_pool: Arc<Mutex<HashMap<String, Arc<ManagedAgent>>>>,
    /// Cooperative Stop All handle (`:AgentStop` and `/stop`).
    stop_controller: StopController,
    /// True while a routed prompt run is actively executing.
    pub(crate) is_running: bool,
    /// Inbound queue from background async tasks to the GUI frame loop.
    ui_rx: Option<std::sync::mpsc::Receiver<UiAsyncMessage>>,
    /// Sender cloned into background tasks.
    ui_tx: Option<std::sync::mpsc::Sender<UiAsyncMessage>>,
}

impl AiTeamController {
    /// Creates a new [`AiTeamController`] with **zero background threads** and **0% idle CPU**.
    ///
    /// Automatically detects locally installed official CLIs via [`probe_installed_providers_fast`]
    /// and builds a compliant starter team from installed providers (`SmartAuto`), while scanning
    /// local `SKILL.md` skills from workspace and user directories.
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
        let default_team =
            build_preset_team(TeamPresetId::SmartAuto, &detected_providers, SafetyLevel::Standard);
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

        let mut controller = Self {
            workspace_open: false,
            menu_open: false,
            overlay: AiTeamOverlay::None,
            wizard: NewTeamWizard::default(),
            docked: true,
            drawer_width_px: DEFAULT_DRAWER_WIDTH,
            drawer_focused: false,
            last_panel_rect: None,
            active_tab: AiTeamTab::Chat,
            team_switcher_open: false,
            last_applied_theme: None,
            compliance,
            detected_providers,
            team: default_team,
            active_channel,
            timelines: HashMap::new(),
            evicted_counts: HashMap::new(),
            streaming_buffers: HashMap::new(),
            next_entry_id: 1,
            pending_permissions: Vec::new(),
            next_perm_id: 1,
            plan_items: Vec::new(),
            member_status: HashMap::new(),
            composer_text: String::new(),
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
            runtime: None,
            mcp_hub: None,
            mcp_host: None,
            persistent_room: None,
            agent_pool: Arc::new(Mutex::new(HashMap::new())),
            stop_controller: StopController::new(),
            is_running: false,
            ui_rx: None,
            ui_tx: None,
        };
        controller.sync_member_statuses_from_policy();
        controller.restore_persisted_channels();
        controller
    }

    /// Updates the workspace root (e.g. when the user opens a file in another folder) and reloads
    /// workspace-scoped local skills and saved team discovery.
    pub fn set_workspace_root(&mut self, root: PathBuf) {
        self.session_store = SessionStore::new(root.clone());
        self.workspace_root = root;
        self.reload_skills();
        self.refresh_discovered_teams();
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
        }
    }

    /// Returns the active docked right-drawer width (in logical points) so `app.rs` can reflow
    /// `MacChromeLayout`'s `splits_rect` side-by-side. Returns `0.0` when closed or expanded.
    #[must_use]
    pub fn drawer_width(&self) -> f32 {
        if self.workspace_open && self.docked {
            self.drawer_width_px
        } else {
            0.0
        }
    }

    /// Returns `true` if the AI Team UI should capture keyboard input instead of forwarding
    /// keystrokes to the underlying code editor.
    ///
    /// - Always `true` when a modal overlay or expanded full workspace is open.
    /// - In docked right-drawer mode, `true` only while the drawer has keyboard focus (allowing
    ///   seamless side-by-side code editing when the user clicks back on the editor splits).
    #[must_use]
    pub const fn captures_keyboard(&self) -> bool {
        if !matches!(self.overlay, AiTeamOverlay::None) || self.team_switcher_open {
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
        self.team_switcher_open = false;
        if self.workspace_open {
            self.drawer_focused = true;
            self.focus_composer_next_frame = true;
            self.compliance.rate_guard().record_user_interaction();
            self.refresh_discovered_teams();
            self.refresh_detected_providers();
        } else {
            self.drawer_focused = false;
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

    /// Dismisses the topmost active AI Team UI layer on `Escape`.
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
        if self.menu_open {
            self.menu_open = false;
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

    /// Reloads all local `SKILL.md` skills from workspace and user directories.
    pub fn reload_skills(&mut self) -> usize {
        let count = self.skills.reload(Some(&self.workspace_root));
        self.skills_ui.prune_missing(&self.skills);
        count
    }

    /// Returns the discovered local [`SkillRegistry`].
    #[must_use]
    pub const fn skill_registry(&self) -> &SkillRegistry {
        &self.skills
    }

    /// Returns the auto-detected local CLI providers.
    #[must_use]
    pub fn detected_providers(&self) -> &[DetectedProvider] {
        &self.detected_providers
    }

    /// Re-scans `PATH` for official CLI binaries (fast synchronous scan, 0% idle CPU).
    pub fn refresh_detected_providers(&mut self) {
        self.detected_providers = probe_installed_providers_fast(&self.compliance);
    }

    /// Applies a Quick-Start [`TeamPresetId`] built strictly from installed, policy-allowed CLIs,
    /// optionally starting ACP connection immediately when `ctx` is provided.
    pub fn apply_quick_start_preset(
        &mut self,
        preset: TeamPresetId,
        ctx: Option<&egui::Context>,
    ) {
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
                if let Some(rt) = self.runtime.as_ref() {
                    rt.spawn(async move {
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
        let _ = self.session_store.save_manifest(&self.session_manifest);
    }

    pub(crate) fn insert_skill_into_composer(&mut self, skill_name: &str) {
        self.composer_text = format!("/{skill_name} ");
        self.composer_autocomplete.dismissed_text = None;
        self.focus_composer_next_frame = true;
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

    /// Lazily starts the lightweight Tokio runtime and embedded `rmcp` loopback host.
    fn ensure_runtime_and_mcp(&mut self) -> Result<&tokio::runtime::Runtime, String> {
        if self.ui_tx.is_none() {
            let (tx, rx) = std::sync::mpsc::channel();
            self.ui_tx = Some(tx);
            self.ui_rx = Some(rx);
        }
        if self.runtime.is_none() {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("vimrs-agents")
                .enable_all()
                .build()
                .map_err(|err| format!("Failed to initialize async runtime: {err}"))?;
            self.runtime = Some(rt);
        }
        if self.mcp_hub.is_none() {
            self.mcp_hub = Some(Arc::new(RoomMcpHub::new(
                self.team.clone(),
                Arc::clone(&self.compliance),
            )));
        }
        if self.mcp_host.is_none() {
            if let (Some(rt), Some(hub)) = (self.runtime.as_ref(), self.mcp_hub.as_ref()) {
                match rt.block_on(EmbeddedMcpHost::start_loopback(Arc::clone(hub))) {
                    Ok(host) => self.mcp_host = Some(host),
                    Err(err) => {
                        tracing::warn!(error = %err, "failed to start embedded MCP loopback host");
                    }
                }
            }
        }
        self.runtime
            .as_ref()
            .ok_or_else(|| "async runtime unavailable".to_string())
    }

    /// Returns (or lazily initializes & hydrates from JSONL) the persistent [`TeamRoom`]
    /// for the active team so multi-turn memory persists across prompts.
    fn ensure_persistent_room(&mut self) -> Arc<tokio::sync::Mutex<TeamRoom>> {
        if let Some(existing) = &self.persistent_room {
            return Arc::clone(existing);
        }
        let mut room = TeamRoom::new(self.team.clone(), Arc::clone(&self.compliance));
        let cap = self
            .team
            .limits
            .max_messages_in_ram
            .clamp(1, MAX_MESSAGES_IN_RAM);
        for ch in &self.team.channels {
            let ch_name = ch.normalized_name();
            if let Ok((ctx, _)) = self
                .session_store
                .restore_channel_context(&self.team.name, ch_name, cap)
            {
                room.hydrate_channel(ch_name, ctx);
            }
        }
        let arc = Arc::new(tokio::sync::Mutex::new(room));
        self.persistent_room = Some(Arc::clone(&arc));
        arc
    }

    /// Drains any pending background async messages into bounded UI state (non-blocking).
    pub fn poll_events(&mut self) {
        let mut pending = Vec::new();
        if let Some(rx) = &self.ui_rx {
            while let Ok(msg) = rx.try_recv() {
                pending.push(msg);
            }
        }
        for msg in pending {
            self.handle_async_message(msg);
        }
    }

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
                    .map(|v| v.to_string().chars().take(180).collect::<String>())
                    .unwrap_or_default();
                self.pending_permissions.push(PendingPermissionCard {
                    id,
                    agent_name: perm.agent_name.clone(),
                    tool_title,
                    detail_preview,
                    event: perm,
                });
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
                let _ = self.session_store.save_manifest(&self.session_manifest);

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
                self.streaming_buffers.clear();
                if !summary_text.is_empty() {
                    self.push_system_entry(&channel, &summary_text);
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
                    let card = ToolDiffCard {
                        id: tc.tool_call_id.to_string(),
                        title: tc.title,
                        status: format!("{:?}", tc.status),
                        lines: extract_tool_call_lines(&tc.content),
                        expanded: false,
                    };
                    self.push_tool_card(&ch, &agent_name, card);
                }
                SessionUpdate::ToolCallUpdate(upd) => {
                    let title = upd
                        .fields
                        .title
                        .unwrap_or_else(|| format!("Tool {}", upd.tool_call_id));
                    let status = upd
                        .fields
                        .status
                        .map_or_else(|| "Updated".to_string(), |s| format!("{s:?}"));
                    let lines = upd
                        .fields
                        .content
                        .as_deref()
                        .map(extract_tool_call_lines)
                        .unwrap_or_default();
                    let card = ToolDiffCard {
                        id: upd.tool_call_id.to_string(),
                        title,
                        status,
                        lines,
                        expanded: false,
                    };
                    self.push_tool_card(&ch, &agent_name, card);
                }
                SessionUpdate::Plan(plan) => {
                    self.plan_items.retain(|p| p.agent != agent_name);
                    for entry in plan.entries {
                        let status_icon = match entry.status {
                            PlanEntryStatus::Completed => "✅",
                            PlanEntryStatus::InProgress => "🔄",
                            _ => "⏳",
                        };
                        self.plan_items.push(PlanTaskItem {
                            content: entry.content,
                            status_icon,
                            agent: agent_name.clone(),
                        });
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
                self.member_status
                    .insert(agent_name.to_lowercase(), MemberRuntimeStatus::Disconnected);
                let note = reason.unwrap_or_else(|| "disconnected".to_string());
                self.push_system_entry(&ch, &format!("'{agent_name}' exited ({note})"));
            }
            _ => {}
        }
    }

    pub(crate) fn handle_room_event(&mut self, evt: RoomEvent) {
        match evt {
            RoomEvent::MessagePosted { channel, message } => {
                let _ = self
                    .session_store
                    .append_room_message(&self.team.name, &message);
                if let MessageAuthor::Agent { ref name, .. } = message.author {
                    self.streaming_buffers
                        .remove(&(channel.to_lowercase(), name.to_lowercase()));
                }
                let (label, role, color) = match message.author {
                    MessageAuthor::User(u) => {
                        (u, "User".to_string(), Color32::from_rgb(0x38, 0xBD, 0xF8))
                    }
                    MessageAuthor::Agent { name, role } => {
                        let c = self
                            .team
                            .find_member(&name)
                            .map(|m| parse_hex_color32(&m.color))
                            .unwrap_or_else(|| Color32::from_rgb(0x10, 0xB9, 0x81));
                        (name, role, c)
                    }
                    MessageAuthor::System => (
                        "Safe Mode".to_string(),
                        String::new(),
                        Color32::from_rgb(0xF5, 0x9E, 0x0B),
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
                            text: message.content,
                            depth: message.depth,
                            round: message.round,
                        },
                    },
                );
            }
            RoomEvent::TurnStarted { channel, agent, .. } => {
                self.member_status
                    .insert(agent.to_lowercase(), MemberRuntimeStatus::Thinking);
                self.streaming_buffers
                    .insert((channel.to_lowercase(), agent.to_lowercase()), String::new());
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
            }
            RoomEvent::TurnCompleted { channel, agent, .. } => {
                let key = agent.to_lowercase();
                self.streaming_buffers
                    .remove(&(channel.to_lowercase(), key.clone()));
                if matches!(self.member_status.get(&key), Some(MemberRuntimeStatus::Thinking)) {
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
                        author_color: Color32::from_rgb(0x63, 0x66, 0xF1),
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

    /// Appends a timeline entry to `channel`, strictly capping RAM at `MAX_MESSAGES_IN_RAM` (500).
    pub fn push_timeline_entry(&mut self, channel: &str, entry: TimelineEntry) {
        let key = channel.to_lowercase();
        let cap = self
            .team
            .limits
            .max_messages_in_ram
            .clamp(1, MAX_MESSAGES_IN_RAM);
        let list = self.timelines.entry(key.clone()).or_default();
        if list.len() >= cap {
            list.pop_front();
            let ev = self.evicted_counts.entry(key).or_insert(0);
            *ev = ev.saturating_add(1);
        }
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
                author_color: Color32::from_rgb(0xF5, 0x9E, 0x0B),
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
            .map(|m| parse_hex_color32(&m.color))
            .unwrap_or_else(|| Color32::from_rgb(0x38, 0xBD, 0xF8));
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

    /// Resolves a pending permission card with `Allow` or `Deny`.
    pub fn respond_permission(&mut self, card_id: u64, decision: PermissionDecision) {
        self.compliance.rate_guard().record_user_interaction();
        if let Some(idx) = self.pending_permissions.iter().position(|c| c.id == card_id) {
            let card = self.pending_permissions.remove(idx);
            let label = match decision {
                PermissionDecision::Allow | PermissionDecision::AllowAlways => "Allowed",
                PermissionDecision::Deny | PermissionDecision::DenyAlways => "Denied",
            };
            let ch = self.active_channel.clone();
            let notice = format!(
                "Permission '{}' for '{}': {label}",
                card.tool_title, card.agent_name
            );
            let _ = card.event.respond(decision);
            self.push_system_entry(&ch, &notice);
        }
    }

    /// Switches active team, restores persisted JSONL tail (<= 500 messages/channel)
    /// and session resume manifest, resets the persistent [`TeamRoom`], and updates member status.
    pub fn load_team(&mut self, team: TeamConfig) {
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
        self.evicted_counts.clear();
        self.streaming_buffers.clear();
        self.member_status.clear();
        self.persistent_room = None;
        self.session_manifest = self
            .session_store
            .load_manifest(&self.team.name)
            .ok()
            .flatten()
            .unwrap_or_else(|| TeamSessionManifest::new(&self.team.name, &self.active_channel));
        if self
            .team
            .find_channel(&self.session_manifest.active_channel)
            .is_some()
        {
            self.active_channel = self.session_manifest.active_channel.clone();
        }
        self.sync_member_statuses_from_policy();
        self.restore_persisted_channels();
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
            self.set_status_notice(
                "Cannot add teammate: blocked by Safe Mode policy.".to_string(),
            );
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
        for ch_name in channel_names {
            if let Ok(loaded) = self.session_store.load_tail(&self.team.name, &ch_name, cap) {
                if loaded.archived_on_disk > 0 {
                    self.evicted_counts
                        .insert(ch_name.to_lowercase(), loaded.archived_on_disk);
                }
                for msg in loaded.messages {
                    let color = match msg.author_kind {
                        PersistedAuthorKind::User => Color32::from_rgb(0x38, 0xBD, 0xF8),
                        PersistedAuthorKind::System => Color32::from_rgb(0xF5, 0x9E, 0x0B),
                        PersistedAuthorKind::Agent => self
                            .team
                            .find_member(&msg.author_name)
                            .map(|m| parse_hex_color32(&m.color))
                            .unwrap_or_else(|| Color32::from_rgb(0x10, 0xB9, 0x81)),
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
                                text: msg.content,
                                depth: msg.depth,
                                round: msg.round,
                            },
                        },
                    );
                }
            }
        }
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
        self.compliance.rate_guard().record_user_interaction();
        let Some(member) = self.team.find_member(member_name).cloned() else {
            return;
        };
        let spec = member.to_agent_spec();
        if let Err(err) = self.ensure_runtime_and_mcp() {
            self.status_notice = Some(err);
            return;
        }
        let mcp_servers = self.build_mcp_servers_arg();
        self.member_status.insert(
            member.name.to_lowercase(),
            MemberRuntimeStatus::Connecting,
        );

        let policies = self.compliance.policies().clone();
        let rate_guard = self.compliance.rate_guard();
        let (cwd, assigned_worktree) = self.resolve_member_cwd(&member);
        let resume_session_id = self
            .session_manifest
            .saved_session_id(&member.name)
            .map(ToString::to_string);
        let pool = Arc::clone(&self.agent_pool);
        let ctx_wake = egui_ctx.clone();
        let name = member.name.clone();
        let Some(rt) = self.runtime.as_ref() else {
            return;
        };
        let Some(ui_tx) = self.ui_tx.clone() else {
            return;
        };

        rt.spawn(async move {
            spawn_and_register_member(
                spec,
                name,
                cwd,
                assigned_worktree,
                mcp_servers,
                resume_session_id,
                policies,
                rate_guard,
                pool,
                ui_tx,
                ctx_wake,
            )
            .await;
        });
    }

    fn build_mcp_servers_arg(&self) -> Vec<agent_client_protocol::v1::schema::McpServer> {
        self.mcp_host
            .as_ref()
            .and_then(|host| {
                std::env::current_exe().ok().map(|exe| {
                    vec![host.acp_stdio_server(exe, vec!["--mcp-bridge".to_string()])]
                })
            })
            .unwrap_or_default()
    }

    fn resolve_member_cwd(&mut self, member: &TeamMember) -> (PathBuf, Option<AgentWorktree>) {
        let mut cwd = self.workspace_root.clone();
        let mut assigned_worktree: Option<AgentWorktree> = None;
        if self.team.should_use_worktree(member) && WorktreeManager::is_git_repo(&cwd) {
            match WorktreeManager::ensure_worktree(&cwd, &self.team.name, &member.name) {
                Ok(wt) => {
                    cwd = wt.path.clone();
                    assigned_worktree = Some(wt);
                }
                Err(err) => {
                    self.status_notice = Some(format!(
                        "Failed to create git worktree for '{}' (using main workspace): {err}",
                        member.name
                    ));
                }
            }
        }
        (cwd, assigned_worktree)
    }

    /// Executes a composer submission: handles built-in slash commands (`/mode`, `/stop`,
    /// `/clear`, `/connect`, `/skills`, `/help`), local `/skill-name [args]` invocations,
    /// pinned skill injection, attached `CodeContext`, auto-connect on send, and persistent
    /// [`TeamRoom`] streaming dispatch.
    pub(crate) fn submit_composer(&mut self, egui_ctx: &egui::Context) {
        let text = self.composer_text.trim().to_string();
        if text.is_empty() {
            return;
        }
        self.composer_text.clear();
        self.composer_autocomplete.dismissed_text = None;
        self.compliance.rate_guard().record_user_interaction();

        // 1. Check slash commands and `/skill-name [args]` via `parse_slash_command`.
        let mut invoked_skill_name: Option<String> = None;
        let mut invoked_skill_args = String::new();
        let mut dispatch_text = text.clone();

        if let Some(cmd) = parse_slash_command(&text, &self.skills) {
            match cmd {
                SlashCommand::Mode(mode) => {
                    self.set_team_mode(mode);
                    let ch = self.active_channel.clone();
                    self.push_system_entry(&ch, &format!("Team mode switched to `{}`.", mode.as_str()));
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
                        "- `/mode <chat|lead|debate|parallel>` — switch collaboration mode",
                        "- `/connect [agent]` — connect all ready agents or a specific member",
                        "- `/stop` — immediately stop all active agent turns",
                        "- `/clear` — clear messages in the current channel",
                        "- `/skills` — open and reload local `SKILL.md` skills",
                        "- `/<skill-name> [args]` — invoke a local skill with optional arguments",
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
                            author_color: Color32::from_rgb(0x38, 0xBD, 0xF8),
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
                    dispatch_text = if args.is_empty() {
                        format!("Apply local skill /{name} to the current request.")
                    } else {
                        args
                    };
                }
            }
        }

        // 2. Build PromptExtras from invoked skill + pinned active skills + attached CodeContext.
        let extras = self.build_prompt_extras(invoked_skill_name.as_deref(), &invoked_skill_args);
        // Clear attached selection context once packaged for dispatch so stale context isn't reused.
        self.attached_context = None;

        if let Some(ref skill_name) = invoked_skill_name {
            let ch = self.active_channel.clone();
            let targets: Vec<String> = self
                .team
                .members_in_channel(&ch)
                .into_iter()
                .map(|m| m.name.clone())
                .collect();
            self.handle_room_event(RoomEvent::SkillInvoked {
                channel: ch,
                skill_name: skill_name.clone(),
                targets,
            });
        }

        // 3. Ensure lazy runtime + persistent TeamRoom.
        if let Err(err) = self.ensure_runtime_and_mcp() {
            self.status_notice = Some(err);
            return;
        }
        let room_arc = self.ensure_persistent_room();

        // 4. Identify any installed, policy-allowed members that need auto-connect before dispatch.
        let members_to_autoconnect = self.prepare_autoconnect_members();
        let mcp_servers = self.build_mcp_servers_arg();
        let policies = self.compliance.policies().clone();
        let rate_guard = self.compliance.rate_guard();

        let channel = self.active_channel.clone();
        let agent_pool_arc = Arc::clone(&self.agent_pool);
        let ctx_wake = egui_ctx.clone();
        let stop_shared = self.stop_controller.clone();
        self.is_running = true;

        if !members_to_autoconnect.is_empty() {
            self.set_status_notice(format!(
                "Auto-connecting {} agent(s) before sending...",
                members_to_autoconnect.len()
            ));
        }

        let Some(rt) = self.runtime.as_ref() else {
            return;
        };
        let Some(ui_tx) = self.ui_tx.clone() else {
            return;
        };

        rt.spawn(async move {
            // Auto-connect any disconnected compliant installed agents concurrently first!
            if !members_to_autoconnect.is_empty() {
                let mut join_set = tokio::task::JoinSet::new();
                for item in members_to_autoconnect {
                    let mcp = mcp_servers.clone();
                    let pol = policies.clone();
                    let rg = Arc::clone(&rate_guard);
                    let pool = Arc::clone(&agent_pool_arc);
                    let tx = ui_tx.clone();
                    let wake = ctx_wake.clone();
                    join_set.spawn(async move {
                        spawn_and_register_member(
                            item.spec,
                            item.name,
                            item.cwd,
                            item.worktree,
                            mcp,
                            item.resume_id,
                            pol,
                            rg,
                            pool,
                            tx,
                            wake,
                        )
                        .await;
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
                let _ = ui_tx.send(UiAsyncMessage::RunDone {
                    channel,
                    summary_text:
                        "No agents are connected. Check installed CLIs in the Team tab or Accounts & Safe Mode."
                            .to_string(),
                });
                ctx_wake.request_repaint();
                return;
            }

            let mut exec_pool = ManagedAgentPool::new();
            for agent in pool_snapshot {
                exec_pool.insert(agent);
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
                    let _ = ui_tx_room.send(UiAsyncMessage::Room(evt));
                    wake_room.request_repaint();
                }
            });

            let outcome_msg = match room
                .send_user_message_with_extras(
                    &channel,
                    "You",
                    &dispatch_text,
                    None,
                    &extras,
                    &exec_pool,
                    Some(&room_tx),
                )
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
            let _ = ui_tx.send(UiAsyncMessage::RunDone {
                channel,
                summary_text: outcome_msg,
            });
            ctx_wake.request_repaint();
        });
    }

    /// Clears the active channel timeline, streaming buffers, and persistent room channel context.
    pub fn clear_active_channel(&mut self) {
        let ch = self.active_channel.clone();
        let ch_key = ch.to_lowercase();
        self.timelines.remove(&ch_key);
        self.evicted_counts.remove(&ch_key);
        self.streaming_buffers.retain(|(c, _), _| c != &ch_key);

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
                if let Some(rt) = self.runtime.as_ref() {
                    rt.spawn(async move {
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

        PromptExtras {
            skill_blocks,
            editor_context: self.attached_context.clone(),
        }
    }

    fn prepare_autoconnect_members(&mut self) -> Vec<PendingAutoConnect> {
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
            let (cwd, worktree) = self.resolve_member_cwd(&member);
            let resume_id = self
                .session_manifest
                .saved_session_id(&member.name)
                .map(ToString::to_string);
            out.push(PendingAutoConnect {
                spec,
                name: member.name,
                cwd,
                worktree,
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
            show_top_dropdown_menu(self, ctx, ai_menu_anchor, &palette);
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

#[allow(clippy::too_many_arguments)]
async fn spawn_and_register_member(
    spec: vimrs_agents::AgentSpec,
    name: String,
    cwd: PathBuf,
    assigned_worktree: Option<AgentWorktree>,
    mcp_servers: Vec<agent_client_protocol::v1::schema::McpServer>,
    resume_session_id: Option<String>,
    policies: PolicyTable,
    rate_guard: Arc<vimrs_agents::RateGuard>,
    pool: Arc<Mutex<HashMap<String, Arc<ManagedAgent>>>>,
    ui_tx: std::sync::mpsc::Sender<UiAsyncMessage>,
    ctx_wake: egui::Context,
) {
    let (event_tx, mut event_rx) = mpsc::channel(DEFAULT_EVENT_CHANNEL_CAPACITY);
    let (perm_tx, mut perm_rx) = mpsc::channel(DEFAULT_PERMISSION_CHANNEL_CAPACITY);

    let ui_tx_evt = ui_tx.clone();
    let wake_evt = ctx_wake.clone();
    tokio::spawn(async move {
        while let Some(evt) = event_rx.recv().await {
            let _ = ui_tx_evt.send(UiAsyncMessage::Agent(evt));
            wake_evt.request_repaint();
        }
    });

    let ui_tx_perm = ui_tx.clone();
    let wake_perm = ctx_wake.clone();
    tokio::spawn(async move {
        while let Some(perm) = perm_rx.recv().await {
            let _ = ui_tx_perm.send(UiAsyncMessage::Permission(Box::new(perm)));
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
            let _ = ui_tx.send(UiAsyncMessage::MemberConnected {
                name,
                version,
                session_id,
                resumed,
                worktree: assigned_worktree,
            });
        }
        Err(err) => {
            let _ = ui_tx.send(UiAsyncMessage::MemberConnectFailed {
                name,
                error: err.to_string(),
            });
        }
    }
    ctx_wake.request_repaint();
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
                    for l in t.text.lines().take(25) {
                        lines.push(l.to_string());
                    }
                }
            }
            _ => {}
        }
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
                o.provider == OfficialProvider::OpenCode
                    && o.auth == AuthMode::ClaudeSubscription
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
        let (_, thai_cands) =
            compute_mention_candidates("@นักพัฒ", &members).expect("thai filter");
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
}
