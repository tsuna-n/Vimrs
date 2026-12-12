//! ACP multi-agent runtime and mandatory Safe Mode Compliance Guard for Vimrs.
//!
//! # Phase 1 + Phase A Architecture
//! - Zero `egui` / GUI types (`vimrs-agents` is completely headless and toolkit-agnostic).
//! - Zero `unwrap()` / `expect()` in library code.
//! - **0% idle CPU** (pure async I/O & lazy clock checks; no background polling timers).
//! - **Mandatory Safe Mode Compliance Guard** ([`compliance::ComplianceGuard`]) cannot be
//!   disabled: only official CLI binaries (`agy`, `codex`, `claude`, `opencode`) verified via
//!   executable path and `--version` may be spawned, provider policies are enforced from
//!   `policies.toml`, OAuth tokens/cookies/credential files are never read/copied/stored/logged,
//!   direct provider HTTP APIs and header spoofing are forbidden, and per-provider
//!   [`compliance::RateGuard`] limits apply to every prompt.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]
#![warn(missing_docs)]

pub mod acp;
pub mod assist;
pub mod compliance;
pub mod config;
pub mod error;
pub mod mcp;
pub mod persistence;
pub mod presets;
pub mod router;
pub mod skills;
pub mod team;
pub mod worktree;

pub use acp::{
    resolve_permission_response, AcpSession, AcpSessionOptions, AgentEvent, AgentManager,
    ManagedAgent, PermissionDecision, PermissionRequestEvent, PromptTurnResult,
    DEFAULT_EVENT_CHANNEL_CAPACITY, DEFAULT_PERMISSION_CHANNEL_CAPACITY,
};
pub use assist::{
    build_code_action_prompt, build_inline_completion_prompt, compute_simple_diff,
    extract_primary_code_block, parse_assist_response, AcpAssistExecutor, AssistEvent,
    AssistExecutor, AssistRequest, AssistResponse, CodeActionKind, CodeAssistEngine, CodeContext,
    DiffLine, InlineCompletionRequest, InlineCompletionResult,
};
pub use compliance::{
    is_sensitive_env_key, probe_binary_on_path, redact_sensitive_text, redacted_env_map,
    verify_command_name, ApprovedLaunch, AuthMode, BinaryVerifier, Clock, ComplianceGuard,
    LoginCommand, OfficialProvider, OsBinaryVerifier, PauseReason, PolicyDecision, PolicyRule,
    PolicyStatus, PolicyTable, ProviderRateConfig, RateGuard, RateGuardDefaults, RateGuardSnapshot,
    RatePermit, SystemClock, VerifiedBinary, DEFAULT_POLICIES_TOML, MAX_IDLE_AUTO_PAUSE_SECS,
};
pub use config::{vimrs_config_dir, AgentSpec, AgentsConfig, DEFAULT_AGENT_COLOR};
pub use error::{AgentsError, ComplianceError, RateGuardBlock};
pub use mcp::{
    serve_stdio_bridge, AskAgentHandler, AskAgentParams, ClaimFilesParams, EmbeddedMcpHost,
    FileClaimConflict, FileClaimOutcome, FileClaimRegistry, PostToRoomParams, ReadRoomParams,
    ReleaseFilesParams, RoomMcpHub, RoomMcpServer, EMBEDDED_MCP_SERVER_NAME,
};
pub use persistence::{
    LoadedChannelLog, PersistedAuthorKind, PersistedMessage, SavedAgentSession, SessionStore,
    TeamSessionManifest, SESSIONS_RELATIVE_DIR,
};
pub use presets::{
    build_preset_team, default_member_for_provider, preferred_assist_provider,
    probe_installed_providers_fast, probe_installed_providers_verified, required_env_var_for_auth,
    DetectedProvider, ProviderReadiness, TeamPresetId,
};
pub use router::{
    agent_event_to_turn_chunk, resolve_mentions, AcpSessionPool, ChannelContext, LoopGuard,
    LoopGuardViolation, ManagedAgentPool, MentionResolution, MessageAuthor, PromptExtras,
    RoomEvent, RoomMessage, RunOutcome, RunSummary, StopController, StopSignal, TeamRoom,
    TurnExecutor, UserMessageRequest, THAI_ALL_MENTION,
};
pub use skills::{
    active_slash_token, autocomplete_slash, parse_embedded_skill_invocation, parse_skill_markdown,
    parse_slash_command, render_skill_injection, ParsedSkillInvocation, Skill,
    SkillDiscoveryReport, SkillMeta, SkillRegistry, SkillScope, SlashCommand, SlashCompletion,
    SlashCompletionKind, MAX_SKILL_BODY_BYTES, MAX_SKILL_FILE_BYTES,
};
pub use team::{
    builtin_role_aliases, eq_mention_token, is_lead_role, ChannelConfig, MemberComplianceReport,
    SafetyLevel, TeamConfig, TeamLimits, TeamMember, TeamMode, DEFAULT_DEBATE_ROUNDS,
    DEFAULT_PER_AGENT_TIMEOUT_SECS, MAX_ALLOWED_DELEGATION_DEPTH, MAX_ALLOWED_TURNS,
    MAX_MESSAGES_IN_RAM, MAX_PER_AGENT_TIMEOUT_SECS, TEAMS_RELATIVE_DIR,
};
pub use worktree::{AgentWorktree, WorktreeManager, WORKTREES_RELATIVE_DIR};
