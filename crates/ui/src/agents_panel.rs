//! Thai-labeled OpenBot-style "🤖 ทีม AI" UI workspace, top dropdown menu, 3-step New Team
//! wizard, Accounts & Safe Mode panel, collapsible tool/diff cards, virtualized timeline
//! (bounded to 500 messages in RAM), `@` mention autocomplete, and `[อนุญาต]` / `[ไม่อนุญาต]`
//! permission cards.
//!
//! # Low-RAM & 0% Idle CPU Design
//! - The Tokio runtime and embedded `rmcp` MCP host are initialized **lazily** on first agent
//!   connect or prompt send (zero extra threads or RAM when simply editing files).
//! - Background event receivers wake `egui` purely on-demand via `ctx.request_repaint()` when
//!   an `AgentEvent`, `RoomEvent`, or `PermissionRequestEvent` arrives (0% idle CPU).
//! - Per-channel timeline history is capped strictly at `MAX_MESSAGES_IN_RAM` (500 messages).

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use agent_client_protocol::v1::schema::{
    ContentBlock, PlanEntryStatus, SessionUpdate, ToolCallContent,
};
use egui::{Color32, CornerRadius, Pos2, Rect, RichText, Stroke, Vec2};
use tokio::sync::mpsc;
use vimrs::config::Theme;
use vimrs_agents::{
    AgentEvent, AgentManager, AgentWorktree, AuthMode, ChannelConfig, ComplianceGuard,
    EmbeddedMcpHost, LoginCommand, ManagedAgent, ManagedAgentPool, MessageAuthor, OfficialProvider,
    PauseReason, PermissionDecision, PermissionRequestEvent, PersistedAuthorKind, PolicyDecision,
    PolicyTable, RoomEvent, RoomMcpHub, RunOutcome, SafetyLevel, SessionStore, StopController,
    TeamConfig, TeamMember, TeamMode, TeamRoom, TeamSessionManifest, WorktreeManager,
    DEFAULT_EVENT_CHANNEL_CAPACITY, DEFAULT_PERMISSION_CHANNEL_CAPACITY, MAX_MESSAGES_IN_RAM,
};

use crate::grid::to_color32;

/// Compliance visual badge rendered alongside every provider/auth and safety choice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SafetyBadge {
    /// 🟢 Safe & allowed without special caveats.
    Green,
    /// 🟡 Allowed with rate limiting or caution notice.
    Yellow,
    /// 🔴 Blocked / unsafe in orchestration.
    Red,
}

impl SafetyBadge {
    /// Emoji glyph shown in Thai labels.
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
    /// Short Thai option title.
    pub title: &'static str,
    /// One-line Thai explanation shown directly underneath the option.
    pub one_line_desc: &'static str,
    /// Visual 🟢/🟡/🔴 badge derived from `policies.toml`.
    pub badge: SafetyBadge,
    /// Whether this choice is enabled for multi-agent orchestration.
    pub enabled: bool,
    /// Hover tooltip explaining WHY when disabled (or policy note when enabled).
    pub tooltip: String,
}

/// Evaluates all official `(provider, auth)` choices against `guard` for the Wizard and
/// Add Teammate dialogs. Unsafe choices are always disabled with a Thai tooltip explaining why.
#[must_use]
pub fn evaluate_provider_auth_options(guard: &ComplianceGuard) -> Vec<ProviderAuthOption> {
    let specs: [(OfficialProvider, AuthMode, &'static str, &'static str); 7] = [
        (
            OfficialProvider::Codex,
            AuthMode::ChatGpt,
            "Codex + บัญชี ChatGPT",
            "เรียก Codex CLI ทางการผ่าน ACP โดยใช้บัญชี ChatGPT ที่ล็อกอินไว้ในเครื่อง",
        ),
        (
            OfficialProvider::Agy,
            AuthMode::Google,
            "Antigravity (agy) + บัญชี Google",
            "เรียก agy CLI ทางการผ่าน ACP พร้อม Rate Limit อัตโนมัติเพื่อถนอมโควตา",
        ),
        (
            OfficialProvider::Claude,
            AuthMode::ApiKey,
            "Claude Code + API Key",
            "เรียก Claude Code ทางการด้วย API Key แบบคิดตามใช้งาน ปลอดภัยสำหรับการทำงานแบบทีม",
        ),
        (
            OfficialProvider::OpenCode,
            AuthMode::Other,
            "OpenCode + Provider อื่น (Other)",
            "เรียก OpenCode CLI ทางการที่ตั้งค่า Provider อื่นที่ไม่ใช่ Claude Subscription",
        ),
        (
            OfficialProvider::Claude,
            AuthMode::TerminalOnly,
            "Claude Code + Terminal Only",
            "เปิดใช้งานโต้ตอบในหน้าต่าง Terminal เท่านั้น ไม่เข้าร่วมการทำงานอัตโนมัติแบบทีม",
        ),
        (
            OfficialProvider::Claude,
            AuthMode::Subscription,
            "Claude Code + Subscription (Pro/Max)",
            "ถูกบล็อกในการรันแบบทีมอัตโนมัติ กรุณาเปลี่ยนเป็น API Key หรือ Terminal Only",
        ),
        (
            OfficialProvider::OpenCode,
            AuthMode::ClaudeSubscription,
            "OpenCode + Claude Subscription",
            "ถูกบล็อกตามนโยบาย Safe Mode ห้ามนำ Claude Subscription มาเชื่อมต่อผ่าน OpenCode",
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
                    "ปลอดภัยและผ่านเงื่อนไข Safe Mode พร้อมใช้งานแบบทีมผ่าน ACP".to_string(),
                ),
                PolicyDecision::AllowedWithRateLimit { .. } => (
                    SafetyBadge::Yellow,
                    true,
                    "อนุญาตใช้งานแบบทีมได้ แต่ Safe Mode จะจำกัดความถี่ (Rate Limit) เพื่อความปลอดภัยของบัญชี"
                        .to_string(),
                ),
                PolicyDecision::BlockedInOrchestration { alternatives, .. } => {
                    let alt_text = if alternatives.is_empty() {
                        String::new()
                    } else {
                        let list: Vec<&str> = alternatives.iter().map(|a| a.as_str()).collect();
                        format!(" (ทางเลือกที่ปลอดภัย: {})", list.join(", "))
                    };
                    let badge = if auth == AuthMode::TerminalOnly {
                        SafetyBadge::Yellow
                    } else {
                        SafetyBadge::Red
                    };
                    (
                        badge,
                        false,
                        format!(
                            "ไม่สามารถเลือกตัวเลือกนี้ในการทำงานแบบทีมได้ตามนโยบาย Safe Mode{alt_text}"
                        ),
                    )
                }
                PolicyDecision::Blocked { .. } => (
                    SafetyBadge::Red,
                    false,
                    "ถูกบล็อกถาวรตามนโยบาย Safe Mode เพื่อป้องกันการละเมิดเงื่อนไขผู้ให้บริการ"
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
    /// 🌐 พัฒนาเว็บ & UI (`lead` mode).
    WebDev,
    /// 🛠️ แก้บั๊ก & รีวิวโค้ด (`debate` 3 rounds).
    BugfixReview,
    /// ⚡ ระดมสมองพร้อมกัน (`parallel` mode).
    ParallelBrainstorm,
    /// 💬 ห้องแชททีมแบบกำหนดเอง (`chat` mode).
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

    /// Thai display title.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::WebDev => "พัฒนาเว็บ & ฟีเจอร์ใหม่ (หัวหน้าสั่งงานทีม)",
            Self::BugfixReview => "แก้บั๊ก & รีวิวโค้ด (ถกเถียง 3 รอบ)",
            Self::ParallelBrainstorm => "ระดมสมองเทียบหลายแนวทาง (ทำพร้อมกัน)",
            Self::ManualChat => "ห้องแชททีมแบบควบคุมเอง (เรียกด้วย @ชื่อ)",
        }
    }

    /// One-line Thai explanation rendered directly underneath the template option.
    #[must_use]
    pub const fn one_line_desc(self) -> &'static str {
        match self {
            Self::WebDev => {
                "หัวหน้าทีมวางแผนแล้วแตกงานให้ นักพัฒนา และ ผู้ตรวจโค้ด โดยอัตโนมัติ (ลึกสุด 3 ชั้น)"
            }
            Self::BugfixReview => {
                "สมาชิกผลัดกันตรวจสอบและถกเถียง 3 รอบ เพื่อหาสาเหตุบั๊กและแนวทางแก้ที่รัดกุมที่สุด"
            }
            Self::ParallelBrainstorm => {
                "ส่งโจทย์ให้ AI ทุกตัวคิดพร้อมกันในรอบเดียว เพื่อเปรียบเทียบข้อดีข้อเสียอย่างรวดเร็ว"
            }
            Self::ManualChat => {
                "AI จะตอบเฉพาะตัวที่คุณพิมพ์ @ชื่อ หรือ @บทบาท เท่านั้น ควบคุมจังหวะได้ 100%"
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

    /// Default starter member drafts (all compliant by default).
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
                    description: "งาน UI, HTML, CSS และ Tailwind".to_string(),
                    mode: None,
                    members: Vec::new(),
                },
                ChannelConfig {
                    name: "review".to_string(),
                    description: "ห้องตรวจโค้ด (ถกเถียง 3 รอบ)".to_string(),
                    mode: Some(TeamMode::Debate),
                    members: Vec::new(),
                },
            ],
            Self::BugfixReview => vec![
                ChannelConfig::general(),
                ChannelConfig {
                    name: "bugs".to_string(),
                    description: "วิเคราะห์สาเหตุและแก้ไขบั๊ก".to_string(),
                    mode: Some(TeamMode::Debate),
                    members: Vec::new(),
                },
            ],
            Self::ParallelBrainstorm => vec![
                ChannelConfig::general(),
                ChannelConfig {
                    name: "ideas".to_string(),
                    description: "เปรียบเทียบแนวคิดพร้อมกัน".to_string(),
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
    /// Thai or English role label.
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
        TeamMember {
            name: self.name.trim().to_string(),
            role: self.role.trim().to_string(),
            role_aliases: Vec::new(),
            provider: Some(self.provider),
            auth: self.auth,
            command: self.provider.binary_name().to_string(),
            args: Vec::new(),
            env: BTreeMap::new(),
            color: self.color.clone(),
            system_prompt: None,
            is_lead: self.is_lead,
            use_worktree: false,
        }
    }
}

/// State of the 3-step New Team Wizard (`สร้างทีมใหม่`).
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
    /// Optional validation error message shown in Thai.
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
    /// Returns a Thai error message if validation fails or any member violates `guard`.
    pub fn build_team(&self, guard: &ComplianceGuard) -> Result<TeamConfig, String> {
        let mut members = Vec::with_capacity(self.members.len());
        for draft in &self.members {
            let decision = guard.evaluate_policy(draft.provider, draft.auth);
            if !decision.is_allowed() {
                return Err(format!(
                    "สมาชิก '{}' ({} + {}) ไม่อนุญาตตามนโยบาย Safe Mode กรุณาเปลี่ยนตัวเลือกบัญชี",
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

/// Active modal/sheet opened from the `"🤖 ทีม AI"` menu.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AiTeamOverlay {
    /// No sub-sheet open.
    #[default]
    None,
    /// 3-step New Team Wizard (`สร้างทีมใหม่`).
    NewTeamWizard,
    /// Open existing `.agents/teams/*.toml` picker (`เปิดทีม`).
    OpenTeam,
    /// Add a teammate to the current team (`เพิ่มเพื่อนร่วมทีม`).
    AddTeammate,
    /// Accounts & Safe Mode panel (`บัญชี & ความปลอดภัย`).
    AccountsSafety,
}

/// Collapsible tool call or diff card embedded inside the timeline.
#[derive(Clone, Debug)]
pub struct ToolDiffCard {
    /// Stable card ID (e.g. ACP `tool_call_id`).
    pub id: String,
    /// Human-readable tool title.
    pub title: String,
    /// Status badge text (e.g. `"กำลังทำงาน"`, `"เสร็จสิ้น"`, `"ล้มเหลว"`).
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
        /// Plain text body.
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
    /// Role subtitle (empty for user/system).
    pub author_role: String,
    /// Author badge color.
    pub author_color: Color32,
    /// Message or collapsible tool/diff card payload.
    pub kind: TimelineKind,
}

/// Item shown in the right-hand Plan / Tasks panel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanTaskItem {
    /// Task description.
    pub content: String,
    /// Status icon (`⏳`, `🔄`, `✅`).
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

/// Pending ACP `session/request_permission` card waiting for user `[อนุญาต]` / `[ไม่อนุญาต]`.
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
    /// Text inserted after `@` (e.g. `"all"`, `"ทุกคน"`, `"codex"`, `"ผู้ตรวจโค้ด"`).
    pub insert_token: String,
    /// Secondary Thai/English label displayed beside the token.
    pub description: String,
    /// Accent dot color.
    pub color: Color32,
}

/// Computes `@` mention autocomplete candidates when the composer text ends with `@<prefix>`.
#[must_use]
pub fn compute_mention_candidates(
    composer_text: &str,
    members: &[&TeamMember],
) -> Option<(usize, Vec<MentionCandidate>)> {
    let at_idx = composer_text.rfind('@')?;
    // Ensure `@` is at start or preceded by whitespace (not part of an email address).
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
            description: "เรียกสมาชิกทุกคนในช่องนี้".to_string(),
            color: accent,
        });
    }
    if "ทุกคน".starts_with(prefix) || prefix.is_empty() {
        out.push(MentionCandidate {
            insert_token: "ทุกคน".to_string(),
            description: "เรียกสมาชิกทุกคนในช่องนี้ (@all)".to_string(),
            color: accent,
        });
    }

    for member in members {
        let color = parse_hex_color32(&member.color);
        if member.name.to_lowercase().starts_with(&prefix_lower) {
            out.push(MentionCandidate {
                insert_token: member.name.clone(),
                description: format!("บทบาท: {}", member.role),
                color,
            });
        }
        if !member.role.eq_ignore_ascii_case(&member.name)
            && (member.role.to_lowercase().starts_with(&prefix_lower) || prefix.is_empty())
        {
            out.push(MentionCandidate {
                insert_token: member.role.clone(),
                description: format!("สมาชิก: @{}", member.name),
                color,
            });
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
/// Returns a Thai user-facing message if no supported terminal emulator is found in `PATH`.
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
                .map_err(|err| format!("เปิดเทอร์มินัล '{term}' ไม่สำเร็จ: {err}"))?;
            return Ok(format!(
                "เปิดคำสั่ง `{}` ในหน้าต่าง {term} แล้ว (Vimrs ไม่เก็บหรืออ่าน Token ของคุณ)",
                login.command_line()
            ));
        }
    }

    Err(format!(
        "ไม่พบเทอร์มินัล (kitty/alacritty/wezterm/gnome-terminal/xterm) — กรุณารันคำสั่ง `{}` ในเทอร์มินัลด้วยตนเอง",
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

/// Complete state & lazy async bridge for the `"🤖 ทีม AI"` menu, wizard, and workspace.
pub struct AiTeamController {
    /// Whether the 3-column AI Team workspace is currently occupying the main canvas.
    pub workspace_open: bool,
    /// Whether the `"🤖 ทีม AI"` dropdown menu is currently visible.
    pub menu_open: bool,
    /// Active overlay sheet (`NewTeamWizard`, `OpenTeam`, `AddTeammate`, `AccountsSafety`).
    pub overlay: AiTeamOverlay,
    /// Non-optional mandatory Compliance Guard (`policies.toml` + `RateGuard`).
    compliance: Arc<ComplianceGuard>,
    /// Active team configuration (defaults to a compliant starter team until user loads/creates one).
    team: TeamConfig,
    /// Active channel name (without `#`).
    active_channel: String,
    /// Isolated bounded timelines per channel (max 500 entries in RAM each).
    timelines: HashMap<String, VecDeque<TimelineEntry>>,
    /// Evicted entry counters per channel.
    evicted_counts: HashMap<String, u64>,
    /// Next timeline entry ID.
    next_entry_id: u64,
    /// Pending ACP permission request cards (`[อนุญาต]` / `[ไม่อนุญาต]`).
    pending_permissions: Vec<PendingPermissionCard>,
    /// Next permission card ID.
    next_perm_id: u64,
    /// Plan / task entries reported via ACP `SessionUpdate::Plan`.
    plan_items: Vec<PlanTaskItem>,
    /// Member runtime connection status map.
    member_status: HashMap<String, MemberRuntimeStatus>,
    /// Composer text input buffer.
    composer_text: String,
    /// Workspace root path used to load/save `.agents/teams/*.toml`.
    workspace_root: PathBuf,
    /// JSONL chat log & session manifest store under `.agents/sessions/`.
    session_store: SessionStore,
    /// Active team session manifest tracking ACP `session_id`s for session resume.
    session_manifest: TeamSessionManifest,
    /// Active optional per-agent Git worktrees keyed by lowercase agent name.
    active_worktrees: HashMap<String, AgentWorktree>,
    /// Discovered `.agents/teams/*.toml` paths for the `เปิดทีม` dialog.
    discovered_teams: Vec<PathBuf>,
    /// 3-step New Team Wizard state.
    pub wizard: NewTeamWizard,
    /// Draft state for the `เพิ่มเพื่อนร่วมทีม` sheet.
    add_member_draft: WizardMemberDraft,
    /// Short Thai banner/toast message shown inside the AI Team UI.
    status_notice: Option<String>,
    /// Lazily initialized Tokio runtime (created ONLY when connecting/running agents).
    runtime: Option<tokio::runtime::Runtime>,
    /// Shared embedded `rmcp` room hub (created lazily on first runtime use).
    mcp_hub: Option<Arc<RoomMcpHub>>,
    /// Running loopback embedded `rmcp` server host.
    mcp_host: Option<EmbeddedMcpHost>,
    /// Connected live `ManagedAgent` pool shared with the async orchestrator.
    agent_pool: Arc<Mutex<HashMap<String, Arc<ManagedAgent>>>>,
    /// Cooperative Stop All handle (`:AgentStop` and `หยุดทั้งหมด`).
    stop_controller: StopController,
    /// True while a routed prompt run is actively executing.
    is_running: bool,
    /// Inbound queue from background async tasks to the GUI frame loop.
    ui_rx: Option<std::sync::mpsc::Receiver<UiAsyncMessage>>,
    /// Sender cloned into background tasks.
    ui_tx: Option<std::sync::mpsc::Sender<UiAsyncMessage>>,
}

impl AiTeamController {
    /// Creates a new [`AiTeamController`] with **zero background threads** and **0% idle CPU**.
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
        let default_team = build_default_starter_team();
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

        let mut controller = Self {
            workspace_open: false,
            menu_open: false,
            overlay: AiTeamOverlay::None,
            compliance,
            team: default_team,
            active_channel,
            timelines: HashMap::new(),
            evicted_counts: HashMap::new(),
            next_entry_id: 1,
            pending_permissions: Vec::new(),
            next_perm_id: 1,
            plan_items: Vec::new(),
            member_status: HashMap::new(),
            composer_text: String::new(),
            workspace_root,
            session_store,
            session_manifest,
            active_worktrees: HashMap::new(),
            discovered_teams: Vec::new(),
            wizard: NewTeamWizard::default(),
            add_member_draft: WizardMemberDraft::new(
                "opencode",
                "ผู้ตรวจโค้ด",
                OfficialProvider::OpenCode,
                AuthMode::Other,
                "#EC4899",
                false,
            ),
            status_notice: None,
            runtime: None,
            mcp_hub: None,
            mcp_host: None,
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

    /// Updates the workspace root (e.g. when the user opens a file in another folder).
    pub fn set_workspace_root(&mut self, root: PathBuf) {
        self.session_store = SessionStore::new(root.clone());
        self.workspace_root = root;
    }

    /// Returns the number of pending ACP permission requests awaiting user approval.
    #[must_use]
    pub fn pending_permission_count(&self) -> usize {
        self.pending_permissions.len()
    }

    /// Returns `true` if any AI Team overlay, dropdown, or workspace view is currently active.
    #[must_use]
    pub const fn is_any_ui_open(&self) -> bool {
        self.workspace_open || self.menu_open || !matches!(self.overlay, AiTeamOverlay::None)
    }

    /// Returns `true` if a full-screen sheet or workspace should capture keyboard input instead
    /// of forwarding keystrokes to the underlying code editor.
    #[must_use]
    pub const fn captures_keyboard(&self) -> bool {
        self.workspace_open || !matches!(self.overlay, AiTeamOverlay::None)
    }

    /// Toggles the AI Team workspace view (`:Agents`).
    pub fn toggle_workspace(&mut self) {
        self.workspace_open = !self.workspace_open;
        self.menu_open = false;
        if self.workspace_open {
            self.compliance.rate_guard().record_user_interaction();
            self.refresh_discovered_teams();
        }
    }

    /// Immediately triggers **Stop All** across all active agents and runs (`:AgentStop`).
    pub fn stop_all(&mut self) {
        self.stop_controller.stop_all();
        self.is_running = false;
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
        self.push_system_entry(&ch, "🛑 หยุดการทำงานของทีม AI ทั้งหมดแล้ว (Stop All)");
        self.status_notice = Some("หยุดการทำงานของทีม AI ทั้งหมดแล้ว".to_string());
    }

    /// Toggles Safe Mode pause / resume (`พัก` / `ทำต่อ`).
    pub fn toggle_pause(&mut self) {
        let rg = self.compliance.rate_guard();
        let limits = self.default_rate_limits();
        let snap = rg.snapshot(OfficialProvider::Codex, &limits);
        if snap.paused {
            rg.resume();
            self.status_notice = Some("▶ กลับมาทำงานต่อแล้ว (Safe Mode ปกติ)".to_string());
        } else {
            rg.pause();
            self.status_notice = Some("⏸ พักการทำงานของทีม AI ชั่วคราวแล้ว".to_string());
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
                .map_err(|err| format!("สร้าง async runtime ไม่สำเร็จ: {err}"))?;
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
                    .unwrap_or_else(|| "ขอสิทธิ์เรียกใช้เครื่องมือ (Tool Call)".to_string());
                let detail_preview = perm
                    .request
                    .tool_call
                    .fields
                    .raw_input
                    .as_ref()
                    .map(|v| {
                        let s = v.to_string();
                        s.chars().take(180).collect::<String>()
                    })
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
                    format!("กู้คืนเซสชันเดิม `{session_id}`")
                } else {
                    format!("เซสชันใหม่ `{session_id}`")
                };
                let wt_note = wt_branch
                    .map(|b| format!(" | 🌿 worktree `{b}`"))
                    .unwrap_or_default();
                let ch = self.active_channel.clone();
                self.push_system_entry(
                    &ch,
                    &format!("✅ เชื่อมต่อ '{name}' สำเร็จ ({version}) — {resume_note}{wt_note}"),
                );
            }
            UiAsyncMessage::MemberConnectFailed { name, error } => {
                self.member_status.insert(
                    name.to_lowercase(),
                    MemberRuntimeStatus::Error(error.clone()),
                );
                let ch = self.active_channel.clone();
                self.push_system_entry(&ch, &format!("⚠ เชื่อมต่อ '{name}' ไม่สำเร็จ: {error}"));
            }
            UiAsyncMessage::RunDone {
                channel,
                summary_text,
            } => {
                self.is_running = false;
                self.push_system_entry(&channel, &summary_text);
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
                        "🟡 Safe Mode Rate Guard: '{agent_name}' ติด 429 — ชะลอคำขอ {backoff:?} (ไม่ retry-storm)"
                    ),
                );
            }
            AgentEvent::Exited { agent_name, reason } => {
                self.member_status
                    .insert(agent_name.to_lowercase(), MemberRuntimeStatus::Disconnected);
                let note = reason.unwrap_or_else(|| "ปิดการเชื่อมต่อแล้ว".to_string());
                self.push_system_entry(&ch, &format!("🔌 '{agent_name}' ออกจากห้อง ({note})"));
            }
            _ => {}
        }
    }

    fn handle_room_event(&mut self, evt: RoomEvent) {
        match evt {
            RoomEvent::MessagePosted { channel, message } => {
                // Persist every channel message to `.agents/sessions/<team>/<channel>.jsonl`
                // (redacted automatically inside SessionStore) so RAM stays capped at 500.
                let _ = self.session_store.append_room_message(&self.team.name, &message);
                let (label, role, color) = match message.author {
                    MessageAuthor::User(u) => (u, "ผู้ใช้".to_string(), Color32::from_rgb(0x38, 0xBD, 0xF8)),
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
            RoomEvent::TurnStarted { agent, .. } => {
                self.member_status
                    .insert(agent.to_lowercase(), MemberRuntimeStatus::Thinking);
            }
            RoomEvent::TurnCompleted { agent, .. } => {
                let key = agent.to_lowercase();
                if matches!(self.member_status.get(&key), Some(MemberRuntimeStatus::Thinking)) {
                    self.member_status.insert(key, MemberRuntimeStatus::Connected);
                }
            }
            RoomEvent::GuardBlocked {
                channel,
                agent,
                reason,
            } => {
                self.push_system_entry(&channel, &format!("🛡 บล็อก '{agent}': {reason}"));
            }
            RoomEvent::AgentTimedOut {
                channel,
                agent,
                timeout,
            } => {
                self.push_system_entry(
                    &channel,
                    &format!("⏱ '{agent}' หมดเวลาหลังจาก {timeout:?} (Loop Guard)"),
                );
            }
            RoomEvent::StoppedAll { channel } => {
                self.is_running = false;
                self.push_system_entry(&channel, "🛑 หยุดการทำงานทั้งหมดแล้ว (Stop All)");
            }
            RoomEvent::Delegated {
                channel,
                from,
                to,
                depth,
            } => {
                self.push_system_entry(
                    &channel,
                    &format!("↪ '{from}' ส่งต่อให้ '{to}' (ชั้นที่ {depth})"),
                );
            }
            RoomEvent::TurnChunk { .. } => {}
            RoomEvent::SkillInvoked {
                channel,
                skill_name,
                targets,
            } => {
                let target_list = targets.join(", ");
                self.push_system_entry(
                    &channel,
                    &format!("Invoked skill /{skill_name} -> {target_list}"),
                );
            }
            RoomEvent::RunFinished { .. } => {
                self.is_running = false;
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
        let cap = self.team.limits.max_messages_in_ram.clamp(1, MAX_MESSAGES_IN_RAM);
        let list = self.timelines.entry(key.clone()).or_default();
        if list.len() >= cap {
            list.pop_front();
            let ev = self.evicted_counts.entry(key).or_insert(0);
            *ev = ev.saturating_add(1);
        }
        list.push_back(entry);
    }

    fn push_system_entry(&mut self, channel: &str, text: &str) {
        let id = self.alloc_entry_id();
        self.push_timeline_entry(
            channel,
            TimelineEntry {
                id,
                author_label: "ระบบ Safe Mode".to_string(),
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

    /// Resolves a pending permission card with `[อนุญาต]` (`Allow`) or `[ไม่อนุญาต]` (`Deny`).
    pub fn respond_permission(&mut self, card_id: u64, decision: PermissionDecision) {
        self.compliance.rate_guard().record_user_interaction();
        if let Some(idx) = self.pending_permissions.iter().position(|c| c.id == card_id) {
            let card = self.pending_permissions.remove(idx);
            let label = match decision {
                PermissionDecision::Allow | PermissionDecision::AllowAlways => "อนุญาตแล้ว ✅",
                PermissionDecision::Deny | PermissionDecision::DenyAlways => "ไม่อนุญาต ❌",
            };
            let ch = self.active_channel.clone();
            let notice = format!(
                "🔐 สิทธิ์ '{}' ของ '{}': {label}",
                card.tool_title, card.agent_name
            );
            let _ = card.event.respond(decision);
            self.push_system_entry(&ch, &notice);
        }
    }

    /// Switches active team, restores persisted JSONL tail (<= 500 messages/channel)
    /// and session resume manifest, and updates member compliance status and MCP hub.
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
        self.session_manifest = self
            .session_store
            .load_manifest(&self.team.name)
            .ok()
            .flatten()
            .unwrap_or_else(|| TeamSessionManifest::new(&self.team.name, &self.active_channel));
        if self.team.find_channel(&self.session_manifest.active_channel).is_some() {
            self.active_channel = self.session_manifest.active_channel.clone();
        }
        self.sync_member_statuses_from_policy();
        self.restore_persisted_channels();
    }

    fn restore_persisted_channels(&mut self) {
        let cap = self.team.limits.max_messages_in_ram.clamp(1, MAX_MESSAGES_IN_RAM);
        let channel_names: Vec<String> = self
            .team
            .channels
            .iter()
            .map(|c| c.normalized_name().to_string())
            .collect();
        for ch_name in channel_names {
            if let Ok(loaded) = self
                .session_store
                .load_tail(&self.team.name, &ch_name, cap)
            {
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

    fn refresh_discovered_teams(&mut self) {
        self.discovered_teams = TeamConfig::list_in_workspace(&self.workspace_root).unwrap_or_default();
    }

    fn default_rate_limits(&self) -> vimrs_agents::ProviderRateConfig {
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

    /// Connects a single compliant team member via `AgentManager::spawn_agent_with_mcp`,
    /// injecting the embedded `rmcp` MCP server through ACP `session/new` `mcpServers`.
    fn connect_member(&mut self, member_name: &str, egui_ctx: &egui::Context) {
        self.compliance.rate_guard().record_user_interaction();
        let Some(member) = self.team.find_member(member_name).cloned() else {
            return;
        };
        let spec = member.to_agent_spec();
        if let Err(err) = self.ensure_runtime_and_mcp() {
            self.status_notice = Some(err);
            return;
        }
        let Some(rt) = self.runtime.as_ref() else {
            return;
        };
        let Some(ui_tx) = self.ui_tx.clone() else {
            return;
        };

        let mcp_servers = self
            .mcp_host
            .as_ref()
            .and_then(|host| {
                std::env::current_exe().ok().map(|exe| {
                    vec![host.acp_stdio_server(exe, vec!["--mcp-bridge".to_string()])]
                })
            })
            .unwrap_or_default();

        self.member_status.insert(
            member.name.to_lowercase(),
            MemberRuntimeStatus::Connecting,
        );

        let policies = self.compliance.policies().clone();
        let rate_guard = self.compliance.rate_guard();
        let mut cwd = self.workspace_root.clone();
        let mut assigned_worktree: Option<AgentWorktree> = None;
        if self.team.should_use_worktree(&member) && WorktreeManager::is_git_repo(&cwd) {
            match WorktreeManager::ensure_worktree(&cwd, &self.team.name, &member.name) {
                Ok(wt) => {
                    cwd = wt.path.clone();
                    assigned_worktree = Some(wt);
                }
                Err(err) => {
                    self.status_notice = Some(format!(
                        "⚠ สร้าง git worktree ให้ '{}' ไม่สำเร็จ (ใช้โฟลเดอร์หลักแทน): {err}",
                        member.name
                    ));
                }
            }
        }
        let resume_session_id = self
            .session_manifest
            .saved_session_id(&member.name)
            .map(ToString::to_string);
        let pool = Arc::clone(&self.agent_pool);
        let ctx_wake = egui_ctx.clone();
        let name = member.name.clone();

        rt.spawn(async move {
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
                .spawn_agent_resuming(&spec, cwd, mcp_servers, resume_session_id, event_tx, perm_tx)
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
        });
    }

    /// Sends the user's composed message through [`TeamRoom`] asynchronously on the lazy runtime.
    fn submit_composer(&mut self, egui_ctx: &egui::Context) {
        let text = self.composer_text.trim().to_string();
        if text.is_empty() {
            return;
        }
        self.composer_text.clear();
        self.compliance.rate_guard().record_user_interaction();

        if let Err(err) = self.ensure_runtime_and_mcp() {
            self.status_notice = Some(err);
            return;
        }
        let Some(rt) = self.runtime.as_ref() else {
            return;
        };
        let Some(ui_tx) = self.ui_tx.clone() else {
            return;
        };

        let channel = self.active_channel.clone();
        let team = self.team.clone();
        let compliance = Arc::clone(&self.compliance);
        let pool_snapshot: Vec<Arc<ManagedAgent>> = self
            .agent_pool
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .cloned()
            .collect();
        let ctx_wake = egui_ctx.clone();
        let stop_shared = self.stop_controller.clone();
        self.is_running = true;

        rt.spawn(async move {
            let mut exec_pool = ManagedAgentPool::new();
            for agent in pool_snapshot {
                exec_pool.insert(agent);
            }

            let mut room = TeamRoom::new(team, compliance);
            let room_stop = room.stop_controller();
            let mut ext_stop_sig = stop_shared.signal();
            let stop_bridge = tokio::spawn(async move {
                ext_stop_sig.cancelled().await;
                room_stop.stop_all();
            });

            let (room_tx, mut room_rx) = mpsc::channel(64);
            let ui_tx_room = ui_tx.clone();
            let wake_room = ctx_wake.clone();
            let fwd = tokio::spawn(async move {
                while let Some(evt) = room_rx.recv().await {
                    let _ = ui_tx_room.send(UiAsyncMessage::Room(evt));
                    wake_room.request_repaint();
                }
            });

            let outcome_msg = match room
                .send_user_message(&channel, "คุณ", &text, None, &exec_pool, Some(&room_tx))
                .await
            {
                Ok(summary) => match summary.outcome {
                    RunOutcome::Completed => format!(
                        "✅ เสร็จสิ้น ({} รอบ, โหมด {})",
                        summary.turns_used,
                        summary.mode.thai_label()
                    ),
                    RunOutcome::NoMentionTarget => {
                        "💡 โหมดแชทปกติ: พิมพ์ @ชื่อสมาชิก, @บทบาท หรือ @ทุกคน เพื่อเลือกผู้ตอบ"
                            .to_string()
                    }
                    RunOutcome::AllTargetsBlockedByCompliance => {
                        "🔴 สมาชิกที่เลือกถูกบล็อกตามนโยบาย Safe Mode — ตรวจสอบที่ บัญชี & ความปลอดภัย"
                            .to_string()
                    }
                    RunOutcome::StoppedByLoopGuard(v) => {
                        format!("🛡 Loop Guard หยุดการทำงานอัตโนมัติ: {v}")
                    }
                    RunOutcome::StoppedAll => "🛑 หยุดการทำงานทั้งหมดแล้ว".to_string(),
                },
                Err(err) => format!("⚠ เกิดข้อผิดพลาดในการส่งข้อความ: {err}"),
            };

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

    /// Paints the `"🤖 ทีม AI"` dropdown menu, the 3-column AI Team Workspace (when open),
    /// and any active modal sheet (3-step Wizard, Open Team, Add Teammate, Accounts & Safe Mode).
    pub fn show(
        &mut self,
        ctx: &egui::Context,
        workspace_rect: Rect,
        ai_menu_anchor: Rect,
        theme: &Theme,
    ) {
        self.poll_events();

        if self.workspace_open {
            self.show_workspace(ctx, workspace_rect, theme);
        }
        if self.menu_open {
            self.show_top_dropdown_menu(ctx, ai_menu_anchor, theme);
        }
        match self.overlay {
            AiTeamOverlay::None => {}
            AiTeamOverlay::NewTeamWizard => self.show_new_team_wizard(ctx, theme),
            AiTeamOverlay::OpenTeam => self.show_open_team_modal(ctx, theme),
            AiTeamOverlay::AddTeammate => self.show_add_teammate_modal(ctx, theme),
            AiTeamOverlay::AccountsSafety => self.show_accounts_safety_modal(ctx, theme),
        }
    }

    fn show_top_dropdown_menu(&mut self, ctx: &egui::Context, anchor: Rect, theme: &Theme) {
        let bg = to_color32(theme.ui.statusline_bg);
        let border = to_color32(theme.ui.split_border);
        let fg = to_color32(theme.ui.foreground);

        let menu_pos = Pos2::new((anchor.min.x - 40.0).max(8.0), anchor.max.y + 4.0);
        let is_paused = self
            .compliance
            .rate_guard()
            .snapshot(OfficialProvider::Codex, &self.default_rate_limits())
            .paused;

        egui::Area::new(egui::Id::new("ai_team_top_menu"))
            .order(egui::Order::Foreground)
            .fixed_pos(menu_pos)
            .show(ctx, |ui| {
                egui::Frame::NONE
                    .fill(bg)
                    .stroke(Stroke::new(1.0_f32, border))
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(egui::Margin::same(8))
                    .show(ui, |ui| {
                        ui.set_min_width(210.0_f32);
                        ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);

                        if menu_item_btn(ui, "✨ สร้างทีมใหม่", fg) {
                            self.wizard = NewTeamWizard::default();
                            self.overlay = AiTeamOverlay::NewTeamWizard;
                            self.menu_open = false;
                        }
                        if menu_item_btn(ui, "📂 เปิดทีม", fg) {
                            self.refresh_discovered_teams();
                            self.overlay = AiTeamOverlay::OpenTeam;
                            self.menu_open = false;
                        }
                        if menu_item_btn(ui, "➕ เพิ่มเพื่อนร่วมทีม", fg) {
                            self.overlay = AiTeamOverlay::AddTeammate;
                            self.menu_open = false;
                        }
                        if menu_item_btn(ui, "🔐 บัญชี & ความปลอดภัย", fg) {
                            self.overlay = AiTeamOverlay::AccountsSafety;
                            self.menu_open = false;
                        }
                        ui.separator();
                        let pause_label = if is_paused { "▶ ทำต่อ" } else { "⏸ พัก" };
                        if menu_item_btn(ui, pause_label, fg) {
                            self.toggle_pause();
                            self.menu_open = false;
                        }
                        if menu_item_btn(ui, "🛑 หยุดทั้งหมด", Color32::from_rgb(0xEF, 0x44, 0x44))
                        {
                            self.stop_all();
                            self.menu_open = false;
                        }
                        ui.separator();
                        let ws_label = if self.workspace_open {
                            "📝 กลับไปหน้าแก้ไขโค้ด"
                        } else {
                            "💬 เปิดหน้าต่างห้องทีม AI"
                        };
                        if menu_item_btn(ui, ws_label, to_color32(theme.ui.split_border_active)) {
                            self.toggle_workspace();
                        }
                    });
            });
    }

    fn show_workspace(&mut self, ctx: &egui::Context, rect: Rect, theme: &Theme) {
        let bg = to_color32(theme.ui.background);
        let panel_bg = to_color32(theme.ui.statusline_bg);
        let border = to_color32(theme.ui.split_border);
        let fg = to_color32(theme.ui.foreground);
        let muted = to_color32(theme.ui.gutter_fg);
        let accent = to_color32(theme.ui.split_border_active);

        egui::Area::new(egui::Id::new("ai_team_workspace"))
            .order(egui::Order::Middle)
            .fixed_pos(rect.min)
            .default_size(rect.size())
            .show(ctx, |ui| {
                egui::Frame::NONE.fill(bg).show(ui, |ui| {
                    ui.set_min_size(rect.size());
                    ui.set_max_size(rect.size());

                    let total_w = rect.width();
                    let left_w = 220.0_f32.min(total_w * 0.24);
                    let right_w = 250.0_f32.min(total_w * 0.27);
                    let center_w = (total_w - left_w - right_w - 2.0).max(220.0);

                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::ZERO;

                        // LEFT COLUMN: Channels + Roster
                        egui::Frame::NONE
                            .fill(panel_bg)
                            .stroke(Stroke::new(1.0_f32, border))
                            .inner_margin(egui::Margin::same(10))
                            .show(ui, |ui| {
                                ui.set_width(left_w);
                                ui.set_min_height(rect.height());
                                self.paint_left_column(ui, ctx, fg, muted, accent);
                            });

                        // CENTER COLUMN: Timeline + Permission Cards + Composer with `@` autocomplete
                        egui::Frame::NONE
                            .fill(bg)
                            .inner_margin(egui::Margin::same(10))
                            .show(ui, |ui| {
                                ui.set_width(center_w);
                                ui.set_min_height(rect.height());
                                self.paint_center_column(ui, ctx, rect.height() - 20.0, fg, muted, accent, panel_bg, border);
                            });

                        // RIGHT COLUMN: Plan/Tasks + Claimed Files + Safe Mode Status & Quota
                        egui::Frame::NONE
                            .fill(panel_bg)
                            .stroke(Stroke::new(1.0_f32, border))
                            .inner_margin(egui::Margin::same(10))
                            .show(ui, |ui| {
                                ui.set_width(right_w);
                                ui.set_min_height(rect.height());
                                self.paint_right_column(ui, fg, muted, accent);
                            });
                    });
                });
            });
    }

    fn paint_left_column(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        fg: Color32,
        muted: Color32,
        accent: Color32,
    ) {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(format!("🤖 {}", self.team.name))
                    .strong()
                    .size(14.5_f32)
                    .color(fg),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("ปิด").on_hover_text("กลับหน้าแก้ไขโค้ด (:Agents)").clicked() {
                    self.workspace_open = false;
                }
            });
        });
        if !self.team.description.is_empty() {
            ui.label(RichText::new(&self.team.description).size(11.5_f32).color(muted));
        }

        ui.add_space(6.0_f32);
        ui.horizontal(|ui| {
            if ui.small_button("✨ ทีมใหม่").clicked() {
                self.wizard = NewTeamWizard::default();
                self.overlay = AiTeamOverlay::NewTeamWizard;
            }
            if ui.small_button("📂 เปิดทีม").clicked() {
                self.refresh_discovered_teams();
                self.overlay = AiTeamOverlay::OpenTeam;
            }
        });

        ui.separator();
        ui.label(RichText::new("ช่องสนทนา (Channels)").strong().size(12.0_f32).color(muted));
        ui.add_space(4.0_f32);

        let channels: Vec<(String, String, Option<TeamMode>)> = self
            .team
            .channels
            .iter()
            .map(|c| (c.normalized_name().to_string(), c.description.clone(), c.mode))
            .collect();

        for (name, desc, ch_mode) in channels {
            let selected = self.active_channel.eq_ignore_ascii_case(&name);
            let count = self
                .timelines
                .get(&name.to_lowercase())
                .map_or(0, VecDeque::len);
            let label = if count > 0 {
                format!("#{name} ({count})")
            } else {
                format!("#{name}")
            };
            let btn = ui
                .selectable_label(selected, RichText::new(label).color(if selected { accent } else { fg }))
                .on_hover_text(format!(
                    "{desc}{}",
                    ch_mode.map_or(String::new(), |m| format!(" — โหมด: {}", m.thai_label()))
                ));
            if btn.clicked() {
                self.active_channel = name;
            }
        }

        ui.add_space(10.0_f32);
        ui.separator();
        ui.horizontal(|ui| {
            ui.label(RichText::new("สมาชิกในทีม (Roster)").strong().size(12.0_f32).color(muted));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("+ เพิ่ม").clicked() {
                    self.overlay = AiTeamOverlay::AddTeammate;
                }
            });
        });
        ui.add_space(4.0_f32);

        let audit = self.team.audit_compliance(&self.compliance);
        let mut connect_request: Option<String> = None;

        egui::ScrollArea::vertical()
            .id_salt("ai_team_roster_scroll")
            .show(ui, |ui| {
                for (member, rep) in self.team.members.iter().zip(audit.iter()) {
                    let badge = match &rep.outcome {
                        Ok(PolicyDecision::Allowed { .. }) => SafetyBadge::Green,
                        Ok(PolicyDecision::AllowedWithRateLimit { .. }) => SafetyBadge::Yellow,
                        _ => SafetyBadge::Red,
                    };
                    let status = self
                        .member_status
                        .get(&member.name.to_lowercase())
                        .cloned()
                        .unwrap_or(MemberRuntimeStatus::Disconnected);
                    let status_text = match &status {
                        MemberRuntimeStatus::Disconnected => "ยังไม่เชื่อมต่อ",
                        MemberRuntimeStatus::Connecting => "กำลังตรวจสอบ --version...",
                        MemberRuntimeStatus::Connected => "พร้อมใช้งาน (ACP)",
                        MemberRuntimeStatus::Thinking => "กำลังประมวลผล...",
                        MemberRuntimeStatus::BlockedByPolicy => "ถูกบล็อกตาม Safe Mode",
                        MemberRuntimeStatus::Error(_) => "เชื่อมต่อไม่สำเร็จ",
                    };

                    ui.group(|ui| {
                        ui.horizontal(|ui| {
                            let dot = parse_hex_color32(&member.color);
                            ui.label(RichText::new("●").color(dot));
                            ui.label(RichText::new(&member.name).strong().color(fg));
                            ui.label(badge.icon());
                        });
                        ui.label(
                            RichText::new(format!("บทบาท: {} | {}", member.role, status_text))
                                .size(11.0_f32)
                                .color(muted),
                        );
                        if rep.is_allowed_in_orchestration() {
                            if matches!(
                                status,
                                MemberRuntimeStatus::Disconnected | MemberRuntimeStatus::Error(_)
                            ) && ui.small_button("เชื่อมต่อ ACP").clicked()
                            {
                                connect_request = Some(member.name.clone());
                            }
                        } else {
                            ui.add_enabled(false, egui::Button::new("บล็อกตาม Safe Mode").small())
                                .on_disabled_hover_text(
                                    "ไม่อนุญาตให้รันในทีมอัตโนมัติ — เปิด บัญชี & ความปลอดภัย เพื่อดูทางเลือก",
                                );
                        }
                    });
                    ui.add_space(4.0_f32);
                }
            });

        if let Some(name) = connect_request {
            self.connect_member(&name, ctx);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_center_column(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        avail_h: f32,
        fg: Color32,
        muted: Color32,
        accent: Color32,
        panel_bg: Color32,
        border: Color32,
    ) {
        // 1. Channel header + Mode switcher + Pause + Stop All
        ui.horizontal_wrapped(|ui| {
            ui.label(
                RichText::new(format!("#{}", self.active_channel))
                    .strong()
                    .size(15.0_f32)
                    .color(fg),
            );
            ui.separator();
            for mode in [
                TeamMode::Chat,
                TeamMode::Lead,
                TeamMode::Debate,
                TeamMode::Parallel,
            ] {
                let selected = self.team.mode == mode;
                if ui
                    .selectable_label(selected, RichText::new(mode.thai_label()).size(11.5_f32))
                    .clicked()
                {
                    self.team.mode = mode;
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let stop_btn = egui::Button::new(
                    RichText::new("🛑 หยุดทั้งหมด").color(Color32::WHITE).strong(),
                )
                .fill(Color32::from_rgb(0xDC, 0x26, 0x26));
                if ui
                    .add(stop_btn)
                    .on_hover_text("หยุดทุก agent ทันที (:AgentStop)")
                    .clicked()
                {
                    self.stop_all();
                }

                let is_paused = self
                    .compliance
                    .rate_guard()
                    .snapshot(OfficialProvider::Codex, &self.default_rate_limits())
                    .paused;
                let pause_lbl = if is_paused { "▶ ทำต่อ" } else { "⏸ พัก" };
                if ui.button(pause_lbl).clicked() {
                    self.toggle_pause();
                }
            });
        });

        if let Some(notice) = &self.status_notice {
            ui.label(RichText::new(notice).size(11.5_f32).color(accent));
        }
        ui.separator();

        // 2. Pending Permission Request Cards (`[อนุญาต]` `[ไม่อนุญาต]`)
        let mut perm_action: Option<(u64, PermissionDecision)> = None;
        for card in &self.pending_permissions {
            egui::Frame::NONE
                .fill(Color32::from_rgba_unmultiplied(0xF5, 0x9E, 0x0B, 0x18))
                .stroke(Stroke::new(1.0_f32, Color32::from_rgb(0xF5, 0x9E, 0x0B)))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(egui::Margin::same(8))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new(format!(
                            "🔐 คำขออนุญาตจาก @{}: {}",
                            card.agent_name, card.tool_title
                        ))
                        .strong()
                        .color(fg),
                    );
                    if !card.detail_preview.is_empty() {
                        ui.label(
                            RichText::new(&card.detail_preview)
                                .monospace()
                                .size(11.0_f32)
                                .color(muted),
                        );
                    }
                    ui.add_space(4.0_f32);
                    ui.horizontal(|ui| {
                        let allow_btn = egui::Button::new(
                            RichText::new("อนุญาต").color(Color32::WHITE).strong(),
                        )
                        .fill(Color32::from_rgb(0x16, 0xA3, 0x4A));
                        if ui.add(allow_btn).clicked() {
                            perm_action = Some((card.id, PermissionDecision::Allow));
                        }
                        let deny_btn = egui::Button::new(
                            RichText::new("ไม่อนุญาต").color(Color32::WHITE).strong(),
                        )
                        .fill(Color32::from_rgb(0xDC, 0x26, 0x26));
                        if ui.add(deny_btn).clicked() {
                            perm_action = Some((card.id, PermissionDecision::Deny));
                        }
                    });
                });
            ui.add_space(4.0_f32);
        }
        if let Some((id, decision)) = perm_action {
            self.respond_permission(id, decision);
        }

        // 3. Virtualized / Bounded Timeline (max 500 messages in RAM per channel)
        let ch_key = self.active_channel.to_lowercase();
        let evicted = self.evicted_counts.get(&ch_key).copied().unwrap_or(0);
        let composer_reserve = 108.0_f32;
        let timeline_h = (avail_h - composer_reserve - 60.0).max(120.0);

        egui::ScrollArea::vertical()
            .id_salt(("ai_team_timeline", &ch_key))
            .max_height(timeline_h)
            .stick_to_bottom(true)
            .show(ui, |ui| {
                if evicted > 0 {
                    ui.label(
                        RichText::new(format!(
                            "📦 ซ่อนข้อความเก่า {evicted} รายการเพื่อประหยัด RAM (เก็บสูงสุด {MAX_MESSAGES_IN_RAM} ข้อความในหน่วยความจำ)"
                        ))
                        .size(11.0_f32)
                        .color(muted),
                    );
                    ui.add_space(4.0_f32);
                }

                let Some(entries) = self.timelines.get_mut(&ch_key) else {
                    ui.add_space(16.0_f32);
                    ui.label(
                        RichText::new(
                            "ยังไม่มีข้อความในช่องนี้ — พิมพ์ @ชื่อสมาชิก, @บทบาท หรือ @ทุกคน ด้านล่างเพื่อเริ่มสนทนา",
                        )
                        .color(muted),
                    );
                    return;
                };

                for entry in entries.iter_mut() {
                    match &mut entry.kind {
                        TimelineKind::Message { text, depth, round } => {
                            egui::Frame::NONE
                                .fill(panel_bg)
                                .stroke(Stroke::new(1.0_f32, border))
                                .corner_radius(CornerRadius::same(8))
                                .inner_margin(egui::Margin::same(8))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new(&entry.author_label)
                                                .strong()
                                                .color(entry.author_color),
                                        );
                                        if !entry.author_role.is_empty() {
                                            ui.label(
                                                RichText::new(format!("[{}]", entry.author_role))
                                                    .size(11.0_f32)
                                                    .color(muted),
                                            );
                                        }
                                        if *depth > 0 {
                                            ui.label(
                                                RichText::new(format!("ชั้น {depth}"))
                                                    .size(10.5_f32)
                                                    .color(accent),
                                            );
                                        }
                                        if let Some(r) = round {
                                            ui.label(
                                                RichText::new(format!("รอบที่ {r}"))
                                                    .size(10.5_f32)
                                                    .color(accent),
                                            );
                                        }
                                    });
                                    ui.label(RichText::new(text.as_str()).color(fg));
                                });
                        }
                        TimelineKind::ToolCard(card) => {
                            egui::Frame::NONE
                                .fill(panel_bg)
                                .stroke(Stroke::new(1.0_f32, accent))
                                .corner_radius(CornerRadius::same(8))
                                .inner_margin(egui::Margin::same(8))
                                .show(ui, |ui| {
                                    let arrow = if card.expanded { "▾" } else { "▸" };
                                    if ui
                                        .button(
                                            RichText::new(format!(
                                                "{arrow} 🔧 [{}] {} — {}",
                                                entry.author_label, card.title, card.status
                                            ))
                                            .size(12.0_f32),
                                        )
                                        .clicked()
                                    {
                                        card.expanded = !card.expanded;
                                    }
                                    if card.expanded {
                                        for line in &card.lines {
                                            let col = if line.starts_with('+') {
                                                Color32::from_rgb(0x22, 0xC5, 0x5E)
                                            } else if line.starts_with('-') {
                                                Color32::from_rgb(0xEF, 0x44, 0x44)
                                            } else {
                                                muted
                                            };
                                            ui.label(
                                                RichText::new(line)
                                                    .monospace()
                                                    .size(11.5_f32)
                                                    .color(col),
                                            );
                                        }
                                    }
                                });
                        }
                    }
                    ui.add_space(4.0_f32);
                }
            });

        ui.separator();

        // 4. `@` Mention Autocomplete popup above Composer
        let channel_members = self.team.members_in_channel(&self.active_channel);
        if let Some((at_idx, candidates)) =
            compute_mention_candidates(&self.composer_text, &channel_members)
        {
            let mut chosen: Option<String> = None;
            egui::Frame::NONE
                .fill(panel_bg)
                .stroke(Stroke::new(1.0_f32, accent))
                .corner_radius(CornerRadius::same(6))
                .inner_margin(egui::Margin::same(6))
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new("@ แนะนำ:").size(11.0_f32).color(muted));
                        for cand in candidates.iter().take(6) {
                            if ui
                                .small_button(
                                    RichText::new(format!("@{}", cand.insert_token))
                                        .color(cand.color),
                                )
                                .on_hover_text(&cand.description)
                                .clicked()
                            {
                                chosen = Some(cand.insert_token.clone());
                            }
                        }
                    });
                });
            if let Some(tok) = chosen {
                self.composer_text.truncate(at_idx);
                self.composer_text.push('@');
                self.composer_text.push_str(&tok);
                self.composer_text.push(' ');
            }
        }

        // 5. Composer Input + Send button
        ui.horizontal(|ui| {
            let edit = egui::TextEdit::singleline(&mut self.composer_text)
                .desired_width((ui.available_width() - 88.0).max(120.0))
                .hint_text("พิมพ์ข้อความ หรือ @ชื่อ / @หัวหน้า / @ทุกคน...");
            let resp = ui.add(edit);
            let enter_pressed =
                resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let send_clicked = ui
                .add_enabled(
                    !self.is_running && !self.composer_text.trim().is_empty(),
                    egui::Button::new(if self.is_running { "กำลังรัน..." } else { "ส่ง ➤" }),
                )
                .clicked();
            if (enter_pressed || send_clicked) && !self.is_running {
                self.submit_composer(ctx);
            }
        });
    }

    fn paint_right_column(
        &mut self,
        ui: &mut egui::Ui,
        fg: Color32,
        muted: Color32,
        accent: Color32,
    ) {
        // 1. Plan & Tasks Panel + Claimed Files (MCP)
        ui.label(RichText::new("📋 แผนงาน & ไฟล์ที่จอง").strong().size(13.0_f32).color(fg));
        ui.add_space(4.0_f32);
        if self.plan_items.is_empty() {
            ui.label(
                RichText::new("ยังไม่มีรายการแผนงานจาก Agent")
                    .size(11.5_f32)
                    .color(muted),
            );
        } else {
            for item in self.plan_items.iter().take(8) {
                ui.label(
                    RichText::new(format!("{} [{}] {}", item.status_icon, item.agent, item.content))
                        .size(11.5_f32)
                        .color(fg),
                );
            }
        }

        let claims = self
            .mcp_hub
            .as_ref()
            .map(|h| h.all_file_claims())
            .unwrap_or_default();
        if !claims.is_empty() {
            ui.add_space(6.0_f32);
            ui.label(RichText::new("🔒 ไฟล์ที่กำลังแก้ไข (MCP)").size(11.5_f32).color(accent));
            for (path, owner) in claims.iter().take(8) {
                ui.label(
                    RichText::new(format!("• {path} (@{owner})"))
                        .monospace()
                        .size(11.0_f32)
                        .color(muted),
                );
            }
        }

        if !self.active_worktrees.is_empty() || self.team.worktree_per_agent {
            ui.add_space(6.0_f32);
            ui.label(
                RichText::new("🌿 Git Worktree แยกต่อ Agent")
                    .size(11.5_f32)
                    .color(accent),
            );
            for wt in self.active_worktrees.values() {
                ui.label(
                    RichText::new(format!("• @{} → {}", wt.agent_name, wt.branch))
                        .monospace()
                        .size(10.5_f32)
                        .color(muted),
                );
            }
        }
        ui.checkbox(
            &mut self.team.worktree_per_agent,
            RichText::new("🌿 แยก Git Worktree ต่อ Agent").size(11.5_f32),
        )
        .on_hover_text("สร้าง git worktree แยกให้แต่ละ agent ใต้ .agents/worktrees/ เพื่อไม่ให้แก้ไฟล์ชนกัน");

        ui.add_space(10.0_f32);
        ui.separator();

        // 2. Safe Mode Status & Quota Panel
        ui.label(
            RichText::new("🛡 สถานะ Safe Mode & โควตา")
                .strong()
                .size(13.0_f32)
                .color(fg),
        );
        ui.label(
            RichText::new("🟢 บังคับใช้ Compliance Guard & Rate Guard เสมอ (ปิดไม่ได้)")
                .size(11.0_f32)
                .color(SafetyBadge::Green.color()),
        );
        ui.add_space(6.0_f32);

        let limits = self.default_rate_limits();
        let rg = self.compliance.rate_guard();
        let mut checkpoint_to_approve: Option<OfficialProvider> = None;

        for provider in OfficialProvider::ALL {
            let snap = rg.snapshot(provider, &limits);
            ui.group(|ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(provider.display_name()).strong().size(12.0_f32).color(fg));
                    if snap.paused {
                        let reason_lbl = match snap.pause_reason {
                            Some(PauseReason::IdleAutoPause) => "⏸ พักอัตโนมัติ (30น.)",
                            _ => "⏸ พักอยู่",
                        };
                        ui.label(
                            RichText::new(reason_lbl)
                                .size(10.5_f32)
                                .color(SafetyBadge::Yellow.color()),
                        );
                    }
                });
                ui.label(
                    RichText::new(format!(
                        "พร้อมกัน: {}/{} | วันนี้: {}/{} รอบ",
                        snap.in_flight,
                        snap.concurrency_limit,
                        snap.daily_rounds_used,
                        snap.daily_round_budget
                    ))
                    .size(11.0_f32)
                    .color(muted),
                );
                ui.label(
                    RichText::new(format!(
                        "จุดตรวจคน: {}/{} รอบ",
                        snap.rounds_since_checkpoint, snap.human_checkpoint_every
                    ))
                    .size(11.0_f32)
                    .color(muted),
                );
                if let Some(backoff) = snap.backoff_remaining {
                    ui.label(
                        RichText::new(format!("🟡 429 Backoff: {} วิ", backoff.as_secs()))
                            .size(11.0_f32)
                            .color(SafetyBadge::Yellow.color()),
                    );
                }
                if snap.rounds_since_checkpoint >= snap.human_checkpoint_every
                    && ui.small_button("✅ ยืนยันดำเนินการต่อ").clicked()
                {
                    checkpoint_to_approve = Some(provider);
                }
            });
            ui.add_space(3.0_f32);
        }

        if let Some(p) = checkpoint_to_approve {
            rg.approve_checkpoint(p);
            self.status_notice = Some(format!("✅ อนุมัติรอบถัดไปให้ {} แล้ว", p.display_name()));
        }

        ui.add_space(6.0_f32);
        if ui.button("🔐 บัญชี & ความปลอดภัย").clicked() {
            self.overlay = AiTeamOverlay::AccountsSafety;
        }
    }

    fn show_new_team_wizard(&mut self, ctx: &egui::Context, theme: &Theme) {
        let fg = to_color32(theme.ui.foreground);
        let muted = to_color32(theme.ui.gutter_fg);
        let accent = to_color32(theme.ui.split_border_active);

        let mut open = true;
        let mut finish_clicked = false;
        let options = evaluate_provider_auth_options(&self.compliance);

        egui::Window::new("✨ สร้างทีม AI ใหม่ (3 ขั้นตอน)")
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_width(640.0_f32)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                // Step indicator header
                ui.horizontal(|ui| {
                    for (idx, label) in [
                        (1_u8, "1. เลือกเทมเพลตงาน"),
                        (2_u8, "2. กำหนดบทบาท & บัญชี"),
                        (3_u8, "3. ระดับความปลอดภัย"),
                    ] {
                        let active = self.wizard.step == idx;
                        ui.label(
                            RichText::new(label)
                                .strong()
                                .color(if active { accent } else { muted }),
                        );
                        if idx < 3 {
                            ui.label(RichText::new("→").color(muted));
                        }
                    }
                });
                ui.separator();

                match self.wizard.step {
                    1 => {
                        ui.label(RichText::new("เลือกเทมเพลตงานที่ต้องการให้ทีมช่วย:").strong().color(fg));
                        ui.add_space(4.0_f32);
                        for tpl in WizardTemplate::ALL {
                            let selected = self.wizard.template == tpl;
                            ui.group(|ui| {
                                if ui
                                    .radio(selected, format!("🟢 {}", tpl.title()))
                                    .clicked()
                                {
                                    self.wizard.select_template(tpl);
                                }
                                ui.label(
                                    RichText::new(tpl.one_line_desc())
                                        .size(11.5_f32)
                                        .color(muted),
                                );
                            });
                            ui.add_space(4.0_f32);
                        }
                        ui.add_space(6.0_f32);
                        ui.horizontal(|ui| {
                            ui.label("ชื่อไฟล์ทีม (.agents/teams/<ชื่อ>.toml):");
                            ui.text_edit_singleline(&mut self.wizard.team_name);
                        });
                    }
                    2 => {
                        ui.label(
                            RichText::new(
                                "กำหนดสมาชิกและเลือกบัญชี CLI ทางการ (ตัวเลือกไม่ปลอดภัยจะถูกปิดการใช้งานอัตโนมัติ):",
                            )
                            .strong()
                            .color(fg),
                        );
                        ui.add_space(4.0_f32);
                        ui.horizontal_wrapped(|ui| {
                            for (i, m) in self.wizard.members.iter().enumerate() {
                                let sel = self.wizard.selected_member_idx == i;
                                if ui
                                    .selectable_label(sel, format!("@{} ({})", m.name, m.role))
                                    .clicked()
                                {
                                    self.wizard.selected_member_idx = i;
                                }
                            }
                            if ui.small_button("+ เพิ่มตำแหน่ง").clicked() {
                                let idx = self.wizard.members.len();
                                self.wizard.members.push(WizardMemberDraft::new(
                                    &format!("agent{}", idx + 1),
                                    "ผู้ช่วย",
                                    OfficialProvider::OpenCode,
                                    AuthMode::Other,
                                    "#38BDF8",
                                    false,
                                ));
                                self.wizard.selected_member_idx = idx;
                            }
                        });
                        ui.separator();

                        if let Some(member) =
                            self.wizard.members.get_mut(self.wizard.selected_member_idx)
                        {
                            ui.horizontal(|ui| {
                                ui.label("ชื่อเรียก (@):");
                                ui.text_edit_singleline(&mut member.name);
                                ui.label("บทบาท (ไทย/EN):");
                                ui.text_edit_singleline(&mut member.role);
                                ui.checkbox(&mut member.is_lead, "หัวหน้าทีม");
                            });
                            ui.add_space(6.0_f32);

                            egui::ScrollArea::vertical()
                                .max_height(260.0_f32)
                                .show(ui, |ui| {
                                    for opt in &options {
                                        let is_cur = member.provider == opt.provider
                                            && member.auth == opt.auth;
                                        ui.group(|ui| {
                                            let radio = ui
                                                .add_enabled(
                                                    opt.enabled,
                                                    egui::RadioButton::new(
                                                        is_cur,
                                                        format!("{} {}", opt.badge.icon(), opt.title),
                                                    ),
                                                )
                                                .on_hover_text(&opt.tooltip)
                                                .on_disabled_hover_text(&opt.tooltip);
                                            if opt.enabled && radio.clicked() {
                                                member.provider = opt.provider;
                                                member.auth = opt.auth;
                                            }
                                            ui.label(
                                                RichText::new(opt.one_line_desc)
                                                    .size(11.5_f32)
                                                    .color(if opt.enabled {
                                                        muted
                                                    } else {
                                                        SafetyBadge::Red.color()
                                                    }),
                                            );
                                        });
                                        ui.add_space(3.0_f32);
                                    }
                                });
                        }
                    }
                    _ => {
                        ui.label(
                            RichText::new("เลือกระดับความเข้มงวดของ Safe Mode:")
                                .strong()
                                .color(fg),
                        );
                        ui.add_space(4.0_f32);
                        let levels: [(SafetyLevel, SafetyBadge, &'static str, &'static str); 3] = [
                            (
                                SafetyLevel::Strict,
                                SafetyBadge::Green,
                                "เข้มงวด (Strict)",
                                "พักถามผู้ใช้ถี่, สูงสุด 6 รอบ/คำสั่ง, ลึกสุด 2 ชั้น, timeout 45 วิ — เหมาะสำหรับมือใหม่",
                            ),
                            (
                                SafetyLevel::Standard,
                                SafetyBadge::Green,
                                "มาตรฐาน (Standard — แนะนำ)",
                                "สมดุลสำหรับงานประจำวัน: สูงสุด 10 รอบ, ลึกสุด 3 ชั้น, timeout 60 วิ, พักอัตโนมัติใน 30 นาที",
                            ),
                            (
                                SafetyLevel::Cautious,
                                SafetyBadge::Yellow,
                                "ระมัดระวัง (Cautious)",
                                "ยืดหยุ่นสำหรับการทดลอง (สูงสุด 8 รอบ, ลึกสุด 2 ชั้น) โดยยังคงเปิด Compliance Guard เสมอ",
                            ),
                        ];
                        for (lvl, badge, title, desc) in levels {
                            ui.group(|ui| {
                                if ui
                                    .radio(
                                        self.wizard.safety == lvl,
                                        format!("{} {title}", badge.icon()),
                                    )
                                    .clicked()
                                {
                                    self.wizard.safety = lvl;
                                }
                                ui.label(RichText::new(desc).size(11.5_f32).color(muted));
                            });
                            ui.add_space(4.0_f32);
                        }

                        ui.add_space(6.0_f32);
                        ui.checkbox(
                            &mut self.wizard.worktree_per_agent,
                            "🌿 แยก Git Worktree ต่อ Agent (ตัวเลือกเสริม)",
                        );
                        ui.label(
                            RichText::new(
                                "สร้างโฟลเดอร์ git worktree แยกให้แต่ละ agent ใต้ .agents/worktrees/ เพื่อไม่ให้แก้ไฟล์ทับกัน",
                            )
                            .size(11.0_f32)
                            .color(muted),
                        );

                        // Disabled unsafe option with clear Thai tooltip explaining why Safe Mode is mandatory!
                        ui.group(|ui| {
                            ui.add_enabled(
                                false,
                                egui::RadioButton::new(
                                    false,
                                    "🔴 ปิด Safe Mode (ไม่อนุญาต)",
                                ),
                            )
                            .on_disabled_hover_text(
                                "ไม่สามารถปิด Safe Mode ได้ — Compliance Guard และ Rate Guard บังคับใช้เสมอเพื่อป้องกันบัญชีถูกแบนและจำกัดค่าใช้จ่าย",
                            );
                            ui.label(
                                RichText::new(
                                    "ระบบบังคับใช้ Compliance Guard และ Rate Guard ตลอดเวลาเพื่อความปลอดภัย",
                                )
                                .size(11.5_f32)
                                .color(SafetyBadge::Red.color()),
                            );
                        });
                    }
                }

                if let Some(err) = &self.wizard.error_banner {
                    ui.add_space(4.0_f32);
                    ui.label(RichText::new(err).color(SafetyBadge::Red.color()));
                }

                ui.separator();
                ui.horizontal(|ui| {
                    if self.wizard.step > 1 && ui.button("← ย้อนกลับ").clicked() {
                        self.wizard.step -= 1;
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if self.wizard.step < 3 {
                            if ui.button("ถัดไป →").clicked() {
                                self.wizard.step += 1;
                            }
                        } else if ui.button("✅ สร้างและบันทึกทีม").clicked() {
                            finish_clicked = true;
                        }
                    });
                });
            });

        if finish_clicked {
            match self.wizard.build_team(&self.compliance) {
                Ok(team) => match team.save_to_workspace(&self.workspace_root) {
                    Ok(path) => {
                        self.load_team(team);
                        self.workspace_open = true;
                        self.overlay = AiTeamOverlay::None;
                        self.status_notice = Some(format!(
                            "✅ สร้างและบันทึกทีมที่ {} เรียบร้อยแล้ว",
                            path.display()
                        ));
                    }
                    Err(err) => {
                        self.wizard.error_banner = Some(format!("บันทึกไฟล์ทีมไม่สำเร็จ: {err}"));
                    }
                },
                Err(msg) => {
                    self.wizard.error_banner = Some(msg);
                }
            }
        }
        if !open {
            self.overlay = AiTeamOverlay::None;
        }
    }

    fn show_open_team_modal(&mut self, ctx: &egui::Context, theme: &Theme) {
        let muted = to_color32(theme.ui.gutter_fg);
        let mut open = true;
        let mut load_path: Option<PathBuf> = None;

        egui::Window::new("📂 เปิดทีม AI (.agents/teams/*.toml)")
            .open(&mut open)
            .collapsible(false)
            .default_width(440.0_f32)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                if self.discovered_teams.is_empty() {
                    ui.label(
                        RichText::new("ยังไม่มีไฟล์ทีมใน .agents/teams/ ของโปรเจกต์นี้")
                            .color(muted),
                    );
                    ui.add_space(6.0_f32);
                    if ui.button("✨ สร้างทีมใหม่ตอนนี้").clicked() {
                        self.wizard = NewTeamWizard::default();
                        self.overlay = AiTeamOverlay::NewTeamWizard;
                    }
                } else {
                    for path in &self.discovered_teams {
                        let name = path
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .unwrap_or("team");
                        if ui
                            .button(format!("🤖 {name}  ({})", path.display()))
                            .clicked()
                        {
                            load_path = Some(path.clone());
                        }
                    }
                }
            });

        if let Some(path) = load_path {
            match TeamConfig::load_from_path(&path) {
                Ok(team) => {
                    let team_name = team.name.clone();
                    self.load_team(team);
                    self.workspace_open = true;
                    self.overlay = AiTeamOverlay::None;
                    self.status_notice = Some(format!("📂 เปิดทีม '{team_name}' แล้ว"));
                }
                Err(err) => {
                    self.status_notice = Some(format!("⚠ โหลดไฟล์ทีมไม่สำเร็จ: {err}"));
                }
            }
        }
        if !open {
            self.overlay = AiTeamOverlay::None;
        }
    }

    fn show_add_teammate_modal(&mut self, ctx: &egui::Context, theme: &Theme) {
        let muted = to_color32(theme.ui.gutter_fg);
        let options = evaluate_provider_auth_options(&self.compliance);
        let mut open = true;
        let mut add_clicked = false;

        egui::Window::new("➕ เพิ่มเพื่อนร่วมทีม")
            .open(&mut open)
            .collapsible(false)
            .default_width(520.0_f32)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label("ชื่อเรียก (@):");
                    ui.text_edit_singleline(&mut self.add_member_draft.name);
                    ui.label("บทบาท:");
                    ui.text_edit_singleline(&mut self.add_member_draft.role);
                });
                ui.add_space(6.0_f32);
                for opt in &options {
                    let is_cur = self.add_member_draft.provider == opt.provider
                        && self.add_member_draft.auth == opt.auth;
                    ui.group(|ui| {
                        let radio = ui
                            .add_enabled(
                                opt.enabled,
                                egui::RadioButton::new(
                                    is_cur,
                                    format!("{} {}", opt.badge.icon(), opt.title),
                                ),
                            )
                            .on_hover_text(&opt.tooltip)
                            .on_disabled_hover_text(&opt.tooltip);
                        if opt.enabled && radio.clicked() {
                            self.add_member_draft.provider = opt.provider;
                            self.add_member_draft.auth = opt.auth;
                        }
                        ui.label(RichText::new(opt.one_line_desc).size(11.0_f32).color(muted));
                    });
                }
                ui.separator();
                if ui.button("✅ เพิ่มเข้าทีม").clicked() {
                    add_clicked = true;
                }
            });

        if add_clicked {
            let member = self.add_member_draft.to_team_member();
            let mut next_team = self.team.clone();
            next_team.members.push(member);
            match next_team.validate() {
                Ok(()) => {
                    let _ = next_team.save_to_workspace(&self.workspace_root);
                    self.load_team(next_team);
                    self.workspace_open = true;
                    self.overlay = AiTeamOverlay::None;
                    self.status_notice = Some("✅ เพิ่มเพื่อนร่วมทีมเรียบร้อยแล้ว".to_string());
                }
                Err(err) => {
                    self.status_notice = Some(format!("⚠ เพิ่มสมาชิกไม่สำเร็จ: {err}"));
                }
            }
        }
        if !open {
            self.overlay = AiTeamOverlay::None;
        }
    }

    fn show_accounts_safety_modal(&mut self, ctx: &egui::Context, theme: &Theme) {
        let fg = to_color32(theme.ui.foreground);
        let muted = to_color32(theme.ui.gutter_fg);
        let mut open = true;
        let mut login_to_launch: Option<LoginCommand> = None;

        egui::Window::new("🔐 บัญชี & ความปลอดภัย (Safe Mode)")
            .open(&mut open)
            .collapsible(false)
            .default_width(560.0_f32)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.label(
                    RichText::new(
                        "🛡 Safe Mode เปิดใช้งานตลอดเวลา: Vimrs ไม่อ่าน ไม่คัดลอก ไม่เก็บ และไม่ log OAuth Token หรือ Cookie ใดๆ การเชื่อมต่อบัญชีจะเปิดคำสั่ง login ของ CLI ทางการใน Terminal โดยตรง",
                    )
                    .size(12.0_f32)
                    .color(SafetyBadge::Green.color()),
                );
                ui.add_space(8.0_f32);

                for provider in OfficialProvider::ALL {
                    let login = self.compliance.connect_account_command(provider);
                    ui.group(|ui| {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(provider.display_name()).strong().color(fg));
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui
                                        .button("🔗 เชื่อมต่อบัญชี (Terminal)")
                                        .on_hover_text(format!(
                                            "เปิดคำสั่ง `{}` ในหน้าต่างเทอร์มินัล",
                                            login.command_line()
                                        ))
                                        .clicked()
                                    {
                                        login_to_launch = Some(login);
                                    }
                                },
                            );
                        });
                        ui.label(
                            RichText::new(format!("คำสั่งล็อกอินทางการ: {}", login.command_line()))
                                .monospace()
                                .size(11.0_f32)
                                .color(muted),
                        );
                    });
                    ui.add_space(4.0_f32);
                }

                ui.separator();
                ui.label(
                    RichText::new("ตารางนโยบายปัจจุบัน (policies.toml):").strong().color(fg),
                );
                for opt in evaluate_provider_auth_options(&self.compliance) {
                    ui.label(
                        RichText::new(format!(
                            "{} {} — {}",
                            opt.badge.icon(),
                            opt.title,
                            opt.one_line_desc
                        ))
                        .size(11.5_f32)
                        .color(if opt.enabled { fg } else { SafetyBadge::Red.color() }),
                    );
                }
            });

        if let Some(cmd) = login_to_launch {
            match launch_login_in_terminal(cmd) {
                Ok(msg) => self.status_notice = Some(msg),
                Err(err) => self.status_notice = Some(err),
            }
        }
        if !open {
            self.overlay = AiTeamOverlay::None;
        }
    }
}

fn menu_item_btn(ui: &mut egui::Ui, label: &str, color: Color32) -> bool {
    let btn = egui::Button::new(RichText::new(label).size(13.0_f32).color(color))
        .frame(false)
        .min_size(Vec2::new(194.0_f32, 26.0_f32));
    ui.add(btn).clicked()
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

    use super::*;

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
        ctrl.handle_async_message(UiAsyncMessage::Permission(Box::new(PermissionRequestEvent {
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
        })));
        assert_eq!(ctrl.pending_permission_count(), 1);
        let id1 = ctrl.pending_permissions[0].id;
        ctrl.respond_permission(id1, PermissionDecision::Allow);
        assert_eq!(ctrl.pending_permission_count(), 0);
        assert_eq!(rx1.blocking_recv().expect("decision"), PermissionDecision::Allow);

        let (tx2, rx2) = tokio::sync::oneshot::channel();
        ctrl.handle_async_message(UiAsyncMessage::Permission(Box::new(PermissionRequestEvent {
            agent_name: "agy".to_string(),
            request: RequestPermissionRequest::new(
                "s2",
                ToolCallUpdate::new(ToolCallId::new("t2"), ToolCallUpdateFields::new()),
                vec![],
            ),
            respond_tx: tx2,
        })));
        let id2 = ctrl.pending_permissions[0].id;
        ctrl.respond_permission(id2, PermissionDecision::Deny);
        assert_eq!(rx2.blocking_recv().expect("decision"), PermissionDecision::Deny);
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
        ctrl.push_system_entry("general", "สวัสดีทีม AI");
        ctrl.push_tool_card(
            "general",
            "codex",
            ToolDiffCard {
                id: "tc-1".to_string(),
                title: "Edit src/main.rs".to_string(),
                status: "Completed".to_string(),
                lines: vec!["- old".to_string(), "+ new".to_string()],
                expanded: true,
            },
        );
        let ctx = egui::Context::default();
        let theme = Theme::macos_dark();
        let rect = Rect::from_min_size(Pos2::new(0.0, 38.0), Vec2::new(1200.0, 720.0));
        let anchor = Rect::from_min_size(Pos2::new(820.0, 6.0), Vec2::new(100.0, 26.0));

        // Render dropdown menu + 3-column workspace + all 3 wizard steps + accounts modal.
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
                    ctrl.show(ctx, rect, anchor, &theme);
                });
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
                    name: "codex".to_string(),
                    role: "หัวหน้าทีม".to_string(),
                },
                content: "ได้เลยครับ เริ่มจาก schema ก่อน".to_string(),
                depth: 0,
                round: None,
            },
        });

        // Fresh controller pointed at the same workspace automatically restores persisted JSONL!
        let reloaded = AiTeamController::new(dir.path().to_path_buf());
        let restored = reloaded
            .timelines
            .get("general")
            .expect("restored general timeline");
        assert_eq!(restored.len(), 2);
    }
}
