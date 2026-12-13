//! OpenBot-style AI Team & Channel configuration (`.agents/teams/<name>.toml`).
//!
//! Zero dependency on `egui`. Supports bilingual (Thai & English) role aliases,
//! per-channel member scoping and mode overrides, Safe Mode compliance auditing,
//! and strictly bounded RAM/loop limits.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::compliance::{
    is_sensitive_env_key, redacted_env_map, validate_no_credential_access_or_spoofing,
    verify_command_name, AuthMode, ComplianceGuard, OfficialProvider, PolicyDecision,
};
use crate::config::{is_valid_hex_color, AgentSpec, DEFAULT_AGENT_COLOR};
use crate::error::{AgentsError, ComplianceError};

/// Relative directory under a workspace root where team TOML files live.
pub const TEAMS_RELATIVE_DIR: &str = ".agents/teams";

/// Default and hard Safe Mode ceiling for maximum turns per routed user prompt.
pub const MAX_ALLOWED_TURNS: u32 = 10;

/// Default and hard Safe Mode ceiling for maximum Lead -> Worker delegation depth.
pub const MAX_ALLOWED_DELEGATION_DEPTH: u32 = 3;

/// Default and hard ceiling for in-RAM messages kept per channel (rest archived on disk in Phase 5).
pub const MAX_MESSAGES_IN_RAM: usize = 500;

/// Default number of rounds in [`TeamMode::Debate`].
pub const DEFAULT_DEBATE_ROUNDS: u32 = 3;

/// Default per-agent prompt timeout in seconds.
pub const DEFAULT_PER_AGENT_TIMEOUT_SECS: u64 = 60;

/// Maximum configurable per-agent timeout in seconds (10 minutes).
pub const MAX_PER_AGENT_TIMEOUT_SECS: u64 = 600;

/// Multi-agent collaboration mode for a team or individual channel.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TeamMode {
    /// Manual chat: only explicitly `@mention`ed members (or `@all` / `@ทุกคน`) respond.
    #[default]
    #[serde(alias = "manual")]
    Chat,
    /// Lead + Workers: Lead responds first and can `@mention` workers up to delegation depth 3.
    #[serde(alias = "lead_workers")]
    Lead,
    /// Structured multi-round debate (default 3 rounds) where participants critique each other.
    Debate,
    /// Parallel fan-out: all targeted members run concurrently within per-provider Rate Guard limits.
    Parallel,
    /// Structured Planner → Coder → Reviewer pipeline ([`crate::AiTeamPipeline`]) with
    /// role-scoped tool isolation, compressed handoffs, staged verification, and bounded retries.
    #[serde(alias = "pipeline")]
    StructuredPipeline,
}

impl TeamMode {
    /// Canonical lowercase mode identifier.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Lead => "lead",
            Self::Debate => "debate",
            Self::Parallel => "parallel",
            Self::StructuredPipeline => "structured_pipeline",
        }
    }

    /// Thai display label for UI menus and mode badges.
    #[must_use]
    pub const fn thai_label(self) -> &'static str {
        match self {
            Self::Chat => "แชทปกติ (ระบุ @ชื่อ)",
            Self::Lead => "หัวหน้าสั่งงานทีม (Lead+Workers)",
            Self::Debate => "ถกเถียง 3 รอบ (Debate)",
            Self::Parallel => "ทำพร้อมกัน (Parallel)",
            Self::StructuredPipeline => "ทีมโครงสร้าง (Planner→Coder→Reviewer)",
        }
    }
}

impl fmt::Display for TeamMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Safe Mode strictness preset stored in a team file.
///
/// NOTE: Every safety level unconditionally enforces the mandatory [`ComplianceGuard`].
/// Choosing a preset only tunes stricter loop/timeout/checkpoint defaults; Safe Mode
/// itself can NEVER be disabled.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SafetyLevel {
    /// Strictest guardrails: frequent human checkpoints, conservative turn cap.
    Strict,
    /// Balanced Safe Mode defaults (recommended).
    #[default]
    Standard,
    /// Cautious exploratory mode with full Safe Mode compliance still enforced.
    Cautious,
}

impl SafetyLevel {
    /// Recommended [`TeamLimits`] for this safety preset.
    #[must_use]
    pub const fn recommended_limits(self) -> TeamLimits {
        match self {
            Self::Strict => TeamLimits {
                max_turns: 6,
                max_delegation_depth: 2,
                per_agent_timeout_secs: 45,
                debate_rounds: 2,
                max_messages_in_ram: MAX_MESSAGES_IN_RAM,
            },
            Self::Standard => TeamLimits {
                max_turns: MAX_ALLOWED_TURNS,
                max_delegation_depth: MAX_ALLOWED_DELEGATION_DEPTH,
                per_agent_timeout_secs: DEFAULT_PER_AGENT_TIMEOUT_SECS,
                debate_rounds: DEFAULT_DEBATE_ROUNDS,
                max_messages_in_ram: MAX_MESSAGES_IN_RAM,
            },
            Self::Cautious => TeamLimits {
                max_turns: 8,
                max_delegation_depth: 2,
                per_agent_timeout_secs: 60,
                debate_rounds: DEFAULT_DEBATE_ROUNDS,
                max_messages_in_ram: MAX_MESSAGES_IN_RAM,
            },
        }
    }
}

/// Loop guard and bounded-memory limits configured in `[limits]` of a team TOML file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TeamLimits {
    /// Maximum agent turns per routed prompt (default & ceiling: `10`).
    pub max_turns: u32,
    /// Maximum delegation chain depth in Lead+Workers mode (default & ceiling: `3`).
    pub max_delegation_depth: u32,
    /// Per-agent timeout in seconds (default: `60`, max: `600`).
    pub per_agent_timeout_secs: u64,
    /// Number of rounds in Debate mode (default: `3`, max: `5`).
    pub debate_rounds: u32,
    /// Maximum messages retained in RAM per channel (default & ceiling: `500`).
    pub max_messages_in_ram: usize,
}

impl Default for TeamLimits {
    fn default() -> Self {
        Self {
            max_turns: MAX_ALLOWED_TURNS,
            max_delegation_depth: MAX_ALLOWED_DELEGATION_DEPTH,
            per_agent_timeout_secs: DEFAULT_PER_AGENT_TIMEOUT_SECS,
            debate_rounds: DEFAULT_DEBATE_ROUNDS,
            max_messages_in_ram: MAX_MESSAGES_IN_RAM,
        }
    }
}

impl TeamLimits {
    /// Returns [`Duration`] for [`Self::per_agent_timeout_secs`].
    #[must_use]
    pub const fn per_agent_timeout(self) -> Duration {
        Duration::from_secs(self.per_agent_timeout_secs)
    }

    /// Validates that all loop guard and memory limits stay within mandatory safe bounds.
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError::TeamConfig`] if any limit is zero or exceeds its safe ceiling.
    pub fn validate(&self) -> Result<(), AgentsError> {
        if self.max_turns == 0 || self.max_turns > MAX_ALLOWED_TURNS {
            return Err(AgentsError::TeamConfig(format!(
                "limits.max_turns must be within 1..={MAX_ALLOWED_TURNS}, got {}",
                self.max_turns
            )));
        }
        if self.max_delegation_depth == 0
            || self.max_delegation_depth > MAX_ALLOWED_DELEGATION_DEPTH
        {
            return Err(AgentsError::TeamConfig(format!(
                "limits.max_delegation_depth must be within 1..={MAX_ALLOWED_DELEGATION_DEPTH}, got {}",
                self.max_delegation_depth
            )));
        }
        if self.per_agent_timeout_secs == 0
            || self.per_agent_timeout_secs > MAX_PER_AGENT_TIMEOUT_SECS
        {
            return Err(AgentsError::TeamConfig(format!(
                "limits.per_agent_timeout_secs must be within 1..={MAX_PER_AGENT_TIMEOUT_SECS}, got {}",
                self.per_agent_timeout_secs
            )));
        }
        if self.debate_rounds == 0 || self.debate_rounds > 5 {
            return Err(AgentsError::TeamConfig(format!(
                "limits.debate_rounds must be within 1..=5, got {}",
                self.debate_rounds
            )));
        }
        if self.max_messages_in_ram == 0 || self.max_messages_in_ram > MAX_MESSAGES_IN_RAM {
            return Err(AgentsError::TeamConfig(format!(
                "limits.max_messages_in_ram must be within 1..={MAX_MESSAGES_IN_RAM}, got {}",
                self.max_messages_in_ram
            )));
        }
        Ok(())
    }
}

/// Built-in bilingual (English + Thai) role synonym groups for `@mention` routing.
const ROLE_SYNONYM_GROUPS: [&[&str]; 8] = [
    &["lead", "leader", "หัวหน้า", "หัวหน้าทีม", "ลีด"],
    &[
        "coder",
        "dev",
        "developer",
        "นักพัฒนา",
        "โปรแกรมเมอร์",
        "โค้ดเดอร์",
    ],
    &["reviewer", "review", "ผู้ตรวจโค้ด", "ผู้ตรวจ", "รีวิวเวอร์"],
    &["tester", "qa", "ผู้ทดสอบ", "เทสเตอร์"],
    &["architect", "design", "สถาปนิก", "ผู้ออกแบบ"],
    &["researcher", "research", "นักวิจัย", "ค้นคว้า"],
    &["planner", "plan", "นักวางแผน", "วางแผน"],
    &["debugger", "debug", "นักแก้บั๊ก", "ดีบัก"],
];

/// Returns all built-in Thai & English aliases associated with `role`.
#[must_use]
pub fn builtin_role_aliases(role: &str) -> &'static [&'static str] {
    let trimmed = role.trim();
    for group in ROLE_SYNONYM_GROUPS {
        if group.iter().any(|alias| eq_mention_token(alias, trimmed)) {
            return group;
        }
    }
    &[]
}

/// Returns `true` if `role` denotes a team Lead role (English or Thai).
#[must_use]
pub fn is_lead_role(role: &str) -> bool {
    let trimmed = role.trim();
    ROLE_SYNONYM_GROUPS[0]
        .iter()
        .any(|alias| eq_mention_token(alias, trimmed))
}

/// Compares two mention/role tokens using Unicode-safe case-insensitive matching.
#[must_use]
pub fn eq_mention_token(a: &str, b: &str) -> bool {
    if a.is_ascii() && b.is_ascii() {
        a.eq_ignore_ascii_case(b)
    } else {
        a.to_lowercase() == b.to_lowercase()
    }
}

/// Single AI team member defined under `[[members]]` in `.agents/teams/<name>.toml`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "RawTeamMember")]
pub struct TeamMember {
    /// Unique member/agent handle (used for `@name` mentions).
    pub name: String,
    /// Primary role name (English or Thai, e.g. `"lead"`, `"coder"`, `"ผู้ตรวจโค้ด"`).
    pub role: String,
    /// Additional custom Thai or English role aliases for `@mention` resolution.
    pub role_aliases: Vec<String>,
    /// Optional explicit official provider (`agy`, `codex`, `claude`, `opencode`).
    pub provider: Option<OfficialProvider>,
    /// Authentication mode evaluated against `policies.toml`.
    pub auth: AuthMode,
    /// Executable command (defaults to `provider.binary_name()` when omitted).
    pub command: String,
    /// CLI arguments passed when spawning the agent subprocess.
    pub args: Vec<String>,
    /// Non-secret environment variables passed to the agent (redacted in `Debug`).
    pub env: BTreeMap<String, String>,
    /// Badge color in `#RRGGBB` format.
    pub color: String,
    /// Optional role instruction prepended to prompts routed to this member.
    pub system_prompt: Option<String>,
    /// Marks this member as the team Lead for `lead` mode.
    pub is_lead: bool,
    /// Optional per-member Git worktree isolation override (defaults to `false`).
    pub use_worktree: bool,
}

impl fmt::Debug for TeamMember {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TeamMember")
            .field("name", &self.name)
            .field("role", &self.role)
            .field("role_aliases", &self.role_aliases)
            .field("provider", &self.provider)
            .field("auth", &self.auth)
            .field("command", &self.command)
            .field("args", &self.args)
            .field("env", &redacted_env_map(&self.env))
            .field("color", &self.color)
            .field("is_lead", &self.is_lead)
            .finish()
    }
}

#[derive(Deserialize)]
struct RawTeamMember {
    name: String,
    role: String,
    #[serde(default)]
    role_aliases: Vec<String>,
    #[serde(default)]
    provider: Option<OfficialProvider>,
    #[serde(default)]
    auth: Option<AuthMode>,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default = "default_member_color")]
    color: String,
    #[serde(default)]
    system_prompt: Option<String>,
    #[serde(default)]
    is_lead: Option<bool>,
    #[serde(default)]
    use_worktree: bool,
}

fn default_member_color() -> String {
    DEFAULT_AGENT_COLOR.to_string()
}

impl From<RawTeamMember> for TeamMember {
    fn from(raw: RawTeamMember) -> Self {
        let command = raw.command.unwrap_or_else(|| {
            raw.provider
                .map(|p| p.binary_name().to_string())
                .unwrap_or_default()
        });
        let inferred_provider = raw.provider.or_else(|| {
            Path::new(&command)
                .file_name()
                .and_then(|s| s.to_str())
                .and_then(OfficialProvider::from_binary_name)
        });
        let auth = raw.auth.unwrap_or(match inferred_provider {
            Some(OfficialProvider::Codex) => AuthMode::ChatGpt,
            Some(OfficialProvider::Agy) => AuthMode::Google,
            Some(OfficialProvider::Claude) => AuthMode::Subscription,
            Some(OfficialProvider::OpenCode) | None => AuthMode::Other,
        });
        let is_lead = raw.is_lead.unwrap_or_else(|| {
            is_lead_role(&raw.role) || raw.role_aliases.iter().any(|a| is_lead_role(a))
        });

        Self {
            name: raw.name,
            role: raw.role,
            role_aliases: raw.role_aliases,
            provider: raw.provider,
            auth,
            command,
            args: raw.args,
            env: raw.env,
            color: raw.color,
            system_prompt: raw.system_prompt,
            is_lead,
            use_worktree: raw.use_worktree,
        }
    }
}

impl TeamMember {
    /// Returns the explicit or command-inferred [`OfficialProvider`], if recognized.
    #[must_use]
    pub fn inferred_provider(&self) -> Option<OfficialProvider> {
        self.provider.or_else(|| {
            Path::new(&self.command)
                .file_name()
                .and_then(|s| s.to_str())
                .and_then(OfficialProvider::from_binary_name)
        })
    }

    /// Returns the effective CLI arguments passed when launching this member.
    ///
    /// If `self.args` is non-empty, returns it verbatim; otherwise falls back to
    /// [`OfficialProvider::default_acp_args`] so empty-args team TOMLs speak ACP automatically.
    #[must_use]
    pub fn effective_args(&self) -> Vec<String> {
        if !self.args.is_empty() {
            return self.args.clone();
        }
        self.inferred_provider()
            .map(|p| {
                p.default_acp_args()
                    .iter()
                    .map(|arg| (*arg).to_string())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Converts this team member into a Phase 1 [`AgentSpec`] for [`crate::AgentManager`].
    #[must_use]
    pub fn to_agent_spec(&self) -> AgentSpec {
        AgentSpec {
            name: self.name.clone(),
            provider: self.provider,
            auth: self.auth,
            command: self.command.clone(),
            args: self.effective_args(),
            env: self.env.clone(),
            color: self.color.clone(),
        }
    }

    /// Collects all `@mention` tokens that resolve to this member (agent name, primary role,
    /// explicit aliases, and built-in Thai/English role synonyms).
    #[must_use]
    pub fn mention_tokens(&self) -> Vec<String> {
        let mut tokens = Vec::new();
        let mut push_unique = |tok: &str| {
            let trimmed = tok.trim();
            if !trimmed.is_empty() && !tokens.iter().any(|t: &String| eq_mention_token(t, trimmed))
            {
                tokens.push(trimmed.to_string());
            }
        };

        push_unique(&self.name);
        push_unique(&self.role);
        for alias in builtin_role_aliases(&self.role) {
            push_unique(alias);
        }
        for alias in &self.role_aliases {
            push_unique(alias);
            for builtin in builtin_role_aliases(alias) {
                push_unique(builtin);
            }
        }
        if self.is_lead {
            for alias in ROLE_SYNONYM_GROUPS[0] {
                push_unique(alias);
            }
        }
        tokens
    }

    /// Returns `true` if `token` (without leading `@`) matches this member's name or any role alias.
    #[must_use]
    pub fn matches_mention(&self, token: &str) -> bool {
        self.mention_tokens()
            .iter()
            .any(|candidate| eq_mention_token(candidate, token))
    }
}

/// Channel definition under `[[channels]]` in `.agents/teams/<name>.toml`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelConfig {
    /// Channel name (stored normalized without a leading `#`, e.g. `"general"`).
    pub name: String,
    /// Short channel purpose description.
    #[serde(default)]
    pub description: String,
    /// Optional mode override for this channel (defaults to team `mode` when `None`).
    #[serde(default)]
    pub mode: Option<TeamMode>,
    /// Member names participating in this channel (empty = all team members).
    #[serde(default)]
    pub members: Vec<String>,
}

impl ChannelConfig {
    /// Creates the default `#general` channel containing all team members.
    #[must_use]
    pub fn general() -> Self {
        Self {
            name: "general".to_string(),
            description: "ห้องสนทนาหลักของทีม".to_string(),
            mode: None,
            members: Vec::new(),
        }
    }

    /// Returns the canonical channel name without any leading `#`.
    #[must_use]
    pub fn normalized_name(&self) -> &str {
        self.name.trim().trim_start_matches('#')
    }
}

/// Safe Mode compliance audit summary for a single [`TeamMember`].
#[derive(Clone, Debug)]
pub struct MemberComplianceReport {
    /// Member name.
    pub member_name: String,
    /// Member role label.
    pub role: String,
    /// Outcome of static compliance audit (`Ok(PolicyDecision)` or `Err(ComplianceError)`).
    pub outcome: Result<PolicyDecision, ComplianceError>,
}

impl MemberComplianceReport {
    /// Returns `true` if this member is permitted in automated multi-agent orchestration.
    #[must_use]
    pub fn is_allowed_in_orchestration(&self) -> bool {
        matches!(&self.outcome, Ok(decision) if decision.is_allowed())
    }
}

/// OpenBot-style AI Team configuration persisted at `.agents/teams/<name>.toml`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamConfig {
    /// Unique team identifier (used as filename `<name>.toml`).
    pub name: String,
    /// Human-readable team purpose.
    #[serde(default)]
    pub description: String,
    /// Default routing mode (`chat`, `lead`, `debate`, `parallel`).
    #[serde(default)]
    pub mode: TeamMode,
    /// Safe Mode strictness level (never disables mandatory Compliance Guard).
    #[serde(default)]
    pub safety: SafetyLevel,
    /// Loop guard and bounded-memory limits.
    #[serde(default)]
    pub limits: TeamLimits,
    /// Optional Git worktree isolation per agent (`false` by default).
    #[serde(default)]
    pub worktree_per_agent: bool,
    /// Team members with roles, providers, auth modes, and commands.
    #[serde(default)]
    pub members: Vec<TeamMember>,
    /// Team channels with isolated per-channel context (defaults to `#general` if empty).
    #[serde(default)]
    pub channels: Vec<ChannelConfig>,
}

impl TeamConfig {
    /// Resolves `.agents/teams/<name>.toml` under `workspace_root`, rejecting path traversal.
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError::TeamConfig`] if `team_name` is empty or contains unsafe path characters.
    pub fn team_file_path(workspace_root: &Path, team_name: &str) -> Result<PathBuf, AgentsError> {
        validate_team_slug(team_name)?;
        Ok(workspace_root
            .join(TEAMS_RELATIVE_DIR)
            .join(format!("{team_name}.toml")))
    }

    /// Parses and validates a [`TeamConfig`] from TOML text.
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError::Toml`] or [`AgentsError::TeamConfig`].
    pub fn from_toml(toml_str: &str) -> Result<Self, AgentsError> {
        let mut cfg: Self = toml::from_str(toml_str)?;
        if cfg.channels.is_empty() {
            cfg.channels.push(ChannelConfig::general());
        }
        for channel in &mut cfg.channels {
            channel.name = channel.normalized_name().to_string();
        }
        cfg.validate()?;
        Ok(cfg)
    }

    /// Loads and validates a team file from an explicit TOML path.
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError::Io`], [`AgentsError::Toml`], or [`AgentsError::TeamConfig`].
    pub fn load_from_path(path: &Path) -> Result<Self, AgentsError> {
        let content = std::fs::read_to_string(path)?;
        Self::from_toml(&content)
    }

    /// Loads `.agents/teams/<team_name>.toml` from `workspace_root`.
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError`] if the name is invalid or the file cannot be read/parsed.
    pub fn load_from_workspace(
        workspace_root: &Path,
        team_name: &str,
    ) -> Result<Self, AgentsError> {
        let path = Self::team_file_path(workspace_root, team_name)?;
        Self::load_from_path(&path)
    }

    /// Lists all `*.toml` team files found in `<workspace_root>/.agents/teams/`.
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError::Io`] if the directory exists but cannot be read.
    pub fn list_in_workspace(workspace_root: &Path) -> Result<Vec<PathBuf>, AgentsError> {
        let dir = workspace_root.join(TEAMS_RELATIVE_DIR);
        if !dir.exists() {
            return Ok(Vec::new());
        }
        let mut paths = Vec::new();
        for entry in std::fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.is_file() && path.extension().and_then(|e| e.to_str()) == Some("toml") {
                paths.push(path);
            }
        }
        paths.sort();
        Ok(paths)
    }

    /// Saves this [`TeamConfig`] to `<workspace_root>/.agents/teams/<name>.toml`.
    ///
    /// Refuses to persist any member containing sensitive environment variables
    /// (`KEY`, `TOKEN`, `SECRET`, `COOKIE`, `AUTH`, etc.) so secrets are never written to disk.
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError`] if validation fails, sensitive env vars are present, or I/O fails.
    pub fn save_to_workspace(&self, workspace_root: &Path) -> Result<PathBuf, AgentsError> {
        self.validate()?;
        for member in &self.members {
            for key in member.env.keys() {
                if is_sensitive_env_key(key) {
                    return Err(AgentsError::Compliance(
                        ComplianceError::ForbiddenCredentialAccess {
                            detail: format!(
                                "refusing to persist sensitive env key '{key}' in team file for member '{}'",
                                member.name
                            ),
                        },
                    ));
                }
            }
        }

        let path = Self::team_file_path(workspace_root, &self.name)?;
        let serialized = toml::to_string_pretty(self).map_err(|err| {
            AgentsError::TeamConfig(format!("failed to serialize team TOML: {err}"))
        })?;
        crate::file_tools::atomic_write_text_file(&path, &serialized)?;
        Ok(path)
    }

    /// Validates static team syntax, members, channel memberships, and loop guard bounds.
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError::TeamConfig`] on any invalid field.
    pub fn validate(&self) -> Result<(), AgentsError> {
        validate_team_slug(&self.name)?;
        self.limits.validate()?;

        if self.members.is_empty() {
            return Err(AgentsError::TeamConfig(
                "team must contain at least one member".to_string(),
            ));
        }

        let mut member_names = HashSet::new();
        for member in &self.members {
            if member.name.trim().is_empty() {
                return Err(AgentsError::TeamConfig(
                    "team member name must not be empty".to_string(),
                ));
            }
            if member.role.trim().is_empty() {
                return Err(AgentsError::TeamConfig(format!(
                    "team member '{}' role must not be empty",
                    member.name
                )));
            }
            if member.command.trim().is_empty() {
                return Err(AgentsError::TeamConfig(format!(
                    "team member '{}' must specify a command or official provider",
                    member.name
                )));
            }
            if !is_valid_hex_color(&member.color) {
                return Err(AgentsError::TeamConfig(format!(
                    "team member '{}' has invalid color '{}': expected '#RRGGBB'",
                    member.name, member.color
                )));
            }
            if !member_names.insert(member.name.to_lowercase()) {
                return Err(AgentsError::TeamConfig(format!(
                    "duplicate member name '{}' in team '{}'",
                    member.name, self.name
                )));
            }
        }

        let mut channel_names = HashSet::new();
        for channel in &self.channels {
            let norm = channel.normalized_name();
            if norm.is_empty() {
                return Err(AgentsError::TeamConfig(
                    "channel name must not be empty".to_string(),
                ));
            }
            if !channel_names.insert(norm.to_lowercase()) {
                return Err(AgentsError::TeamConfig(format!(
                    "duplicate channel '{}' in team '{}'",
                    norm, self.name
                )));
            }
            for member_ref in &channel.members {
                if !member_names.contains(&member_ref.to_lowercase()) {
                    return Err(AgentsError::TeamConfig(format!(
                        "channel '{}' references unknown member '{}'",
                        norm, member_ref
                    )));
                }
            }
        }

        Ok(())
    }

    /// Audits every team member against the mandatory [`ComplianceGuard`] (official binary
    /// allowlist, credential/spoofing checks, and `policies.toml` rule evaluation) without
    /// spawning any subprocess.
    #[must_use]
    pub fn audit_compliance(&self, guard: &ComplianceGuard) -> Vec<MemberComplianceReport> {
        self.members
            .iter()
            .map(|member| {
                let outcome = (|| -> Result<PolicyDecision, ComplianceError> {
                    let provider = verify_command_name(&member.command, member.provider)?;
                    validate_no_credential_access_or_spoofing(
                        member.auth,
                        &member.args,
                        &member.env,
                    )?;
                    Ok(guard.evaluate_policy(provider, member.auth))
                })();
                MemberComplianceReport {
                    member_name: member.name.clone(),
                    role: member.role.clone(),
                    outcome,
                }
            })
            .collect()
    }

    /// Finds a channel by name (ignoring optional leading `#` and ASCII case).
    #[must_use]
    pub fn find_channel(&self, name: &str) -> Option<&ChannelConfig> {
        let norm = name.trim().trim_start_matches('#');
        self.channels
            .iter()
            .find(|ch| eq_mention_token(ch.normalized_name(), norm))
    }

    /// Returns all members belonging to `channel_name`.
    #[must_use]
    pub fn members_in_channel(&self, channel_name: &str) -> Vec<&TeamMember> {
        let Some(channel) = self.find_channel(channel_name) else {
            return Vec::new();
        };
        if channel.members.is_empty() {
            return self.members.iter().collect();
        }
        self.members
            .iter()
            .filter(|m| {
                channel
                    .members
                    .iter()
                    .any(|allowed| eq_mention_token(&m.name, allowed))
            })
            .collect()
    }

    /// Returns the Lead member in `channel_name` (explicit `is_lead` first, otherwise the
    /// first member in the channel).
    #[must_use]
    pub fn lead_in_channel(&self, channel_name: &str) -> Option<&TeamMember> {
        let members = self.members_in_channel(channel_name);
        members
            .iter()
            .copied()
            .find(|m| m.is_lead)
            .or_else(|| members.first().copied())
    }

    /// Finds a member by handle name.
    #[must_use]
    pub fn find_member(&self, name: &str) -> Option<&TeamMember> {
        self.members
            .iter()
            .find(|m| eq_mention_token(&m.name, name))
    }

    /// Returns `true` if `member` should be isolated in its own optional Git worktree.
    #[must_use]
    pub const fn should_use_worktree(&self, member: &TeamMember) -> bool {
        self.worktree_per_agent || member.use_worktree
    }
}

fn validate_team_slug(name: &str) -> Result<(), AgentsError> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed != name {
        return Err(AgentsError::TeamConfig(
            "team name must be non-empty without surrounding whitespace".to_string(),
        ));
    }
    if trimmed.contains("..")
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
    {
        return Err(AgentsError::TeamConfig(format!(
            "unsafe team name '{name}': must not contain path separators or '..'"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compliance::PolicyTable;

    fn sample_team_toml() -> &'static str {
        r##"
name = "web-squad"
description = "ทีมช่วยพัฒนาเว็บ"
mode = "lead"
safety = "standard"

[limits]
max_turns = 10
max_delegation_depth = 3
per_agent_timeout_secs = 45
debate_rounds = 3
max_messages_in_ram = 500

[[members]]
name = "codex"
role = "lead"
provider = "codex"
auth = "chatgpt"
color = "#10B981"

[[members]]
name = "agy"
role = "นักพัฒนา"
role_aliases = ["frontend"]
provider = "agy"
auth = "google"
color = "#6366F1"

[[members]]
name = "opencode"
role = "ผู้ตรวจโค้ด"
provider = "opencode"
auth = "other"
color = "#EC4899"

[[members]]
name = "claude-sub"
role = "tester"
provider = "claude"
auth = "subscription"
color = "#F59E0B"

[[channels]]
name = "#general"
description = "ห้องหลัก"

[[channels]]
name = "review"
description = "ห้องตรวจโค้ด"
mode = "debate"
members = ["codex", "opencode"]
"##
    }

    #[test]
    fn parses_openbot_team_toml_with_channels_and_bilingual_roles() {
        let team = TeamConfig::from_toml(sample_team_toml()).expect("valid team toml");
        assert_eq!(team.name, "web-squad");
        assert_eq!(team.mode, TeamMode::Lead);
        assert_eq!(team.safety, SafetyLevel::Standard);
        assert_eq!(team.members.len(), 4);
        assert_eq!(team.channels.len(), 2);
        assert_eq!(team.channels[0].name, "general");

        let lead = team.lead_in_channel("general").expect("lead exists");
        assert_eq!(lead.name, "codex");
        assert!(lead.matches_mention("codex"));
        assert!(lead.matches_mention("lead"));
        assert!(lead.matches_mention("หัวหน้า"));

        let dev = team.find_member("agy").expect("agy exists");
        assert!(dev.matches_mention("นักพัฒนา"));
        assert!(dev.matches_mention("coder"));
        assert!(dev.matches_mention("developer"));
        assert!(dev.matches_mention("frontend"));

        let reviewer = team.find_member("opencode").expect("opencode exists");
        assert!(reviewer.matches_mention("reviewer"));
        assert!(reviewer.matches_mention("ผู้ตรวจโค้ด"));

        // Channel member scoping works cleanly.
        let review_members: Vec<&str> = team
            .members_in_channel("#review")
            .into_iter()
            .map(|m| m.name.as_str())
            .collect();
        assert_eq!(review_members, vec!["codex", "opencode"]);
    }

    #[test]
    fn audits_member_compliance_against_mandatory_guard() {
        let team = TeamConfig::from_toml(sample_team_toml()).expect("valid team");
        let guard = ComplianceGuard::new(PolicyTable::bundled_default().expect("policies"));
        let reports = team.audit_compliance(&guard);
        assert_eq!(reports.len(), 4);

        // codex+chatgpt -> allowed
        assert!(reports[0].is_allowed_in_orchestration());
        // agy+google -> allowed_with_rate_limit
        assert!(reports[1].is_allowed_in_orchestration());
        assert!(matches!(
            reports[1].outcome,
            Ok(PolicyDecision::AllowedWithRateLimit { .. })
        ));
        // opencode+other -> allowed
        assert!(reports[2].is_allowed_in_orchestration());
        // claude+subscription -> blocked_in_orchestration
        assert!(!reports[3].is_allowed_in_orchestration());
        assert!(matches!(
            reports[3].outcome,
            Ok(PolicyDecision::BlockedInOrchestration { .. })
        ));
    }

    #[test]
    fn saves_lists_and_loads_team_in_workspace_and_blocks_secrets_on_save() {
        let dir = tempfile::tempdir().expect("tempdir");
        let team = TeamConfig::from_toml(sample_team_toml()).expect("valid team");
        let saved = team
            .save_to_workspace(dir.path())
            .expect("save team to .agents/teams/web-squad.toml");
        assert_eq!(saved, dir.path().join(".agents/teams/web-squad.toml"));

        let listed = TeamConfig::list_in_workspace(dir.path()).expect("list teams");
        assert_eq!(listed, vec![saved]);

        let reloaded =
            TeamConfig::load_from_workspace(dir.path(), "web-squad").expect("reload team");
        assert_eq!(reloaded.name, team.name);
        assert_eq!(reloaded.members.len(), team.members.len());

        // Path traversal rejected.
        assert!(TeamConfig::team_file_path(dir.path(), "../evil").is_err());

        // Refuses to save sensitive env vars into workspace team TOML.
        let mut leaky = team;
        leaky.members[0]
            .env
            .insert("OPENAI_API_KEY".to_string(), "sk-live-secret".to_string());
        assert!(matches!(
            leaky.save_to_workspace(dir.path()),
            Err(AgentsError::Compliance(
                ComplianceError::ForbiddenCredentialAccess { .. }
            ))
        ));
    }

    #[test]
    fn rejects_unsafe_loop_guard_or_memory_bounds() {
        let too_many_turns = r##"
name = "bad-turns"
[limits]
max_turns = 999
[[members]]
name = "codex"
role = "lead"
provider = "codex"
"##;
        assert!(TeamConfig::from_toml(too_many_turns).is_err());

        let too_deep = r##"
name = "bad-depth"
[limits]
max_delegation_depth = 10
[[members]]
name = "codex"
role = "lead"
provider = "codex"
"##;
        assert!(TeamConfig::from_toml(too_deep).is_err());

        let unbounded_ram = r##"
name = "bad-ram"
[limits]
max_messages_in_ram = 5000
[[members]]
name = "codex"
role = "lead"
provider = "codex"
"##;
        assert!(TeamConfig::from_toml(unbounded_ram).is_err());
    }

    #[test]
    fn structured_pipeline_mode_round_trips_and_preserves_backwards_compatibility() {
        let canonical = r##"
name = "structured-squad"
mode = "structured_pipeline"
[[members]]
name = "codex"
role = "lead"
provider = "codex"
"##;
        let team = TeamConfig::from_toml(canonical).expect("parse structured_pipeline mode");
        assert_eq!(team.mode, TeamMode::StructuredPipeline);
        assert_eq!(team.mode.as_str(), "structured_pipeline");
        assert_eq!(team.mode.to_string(), "structured_pipeline");
        assert!(!team.mode.thai_label().is_empty());

        let aliased = canonical.replace("structured_pipeline", "pipeline");
        let aliased_team = TeamConfig::from_toml(&aliased).expect("parse pipeline alias");
        assert_eq!(aliased_team.mode, TeamMode::StructuredPipeline);

        // Existing modes & aliases remain 100% backwards-compatible.
        for (raw, expected) in [
            ("chat", TeamMode::Chat),
            ("manual", TeamMode::Chat),
            ("lead", TeamMode::Lead),
            ("lead_workers", TeamMode::Lead),
            ("debate", TeamMode::Debate),
            ("parallel", TeamMode::Parallel),
        ] {
            let src = canonical.replace("structured_pipeline", raw);
            let parsed = TeamConfig::from_toml(&src).expect("parse legacy mode");
            assert_eq!(parsed.mode, expected);
        }
    }
}
