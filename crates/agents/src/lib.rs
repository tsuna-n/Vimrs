//! ACP Code Assist runtime and mandatory Safe Mode Compliance Guard for Vimrs.
//!
//! # Architecture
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
pub mod bounds;
pub mod compliance;
pub mod config;
pub mod error;
pub mod presets;
pub mod skills;

pub use acp::{
    extract_shell_command_preview, resolve_permission_response, AcpSession, AcpSessionOptions,
    AgentEvent, AgentManager, ManagedAgent, PermissionDecision, PermissionRequestEvent,
    PromptTurnResult, DEFAULT_EVENT_CHANNEL_CAPACITY, DEFAULT_PERMISSION_CHANNEL_CAPACITY,
};
pub use assist::{
    build_code_action_prompt, build_inline_completion_prompt, compute_simple_diff,
    extract_primary_code_block, parse_assist_response, AcpAssistExecutor, AssistEvent,
    AssistExecutor, AssistRequest, AssistResponse, CodeActionKind, CodeAssistEngine, CodeContext,
    DiffLine, InlineCompletionRequest, InlineCompletionResult, StopController, StopSignal,
};
pub use bounds::{
    sanitize_session_update_bounds, truncate_with_head_tail_summary, BoundedToolLru,
    ToolOutputRecord, ToolOutputRing, MAX_ACTIVE_TURN_BYTES, MAX_CHANNEL_RAM_BYTES,
    MAX_PROMPT_TRANSCRIPT_BYTES, MAX_TOOL_LOG_ENTRIES, MAX_TOOL_LRU_ENTRIES, MAX_TOOL_OUTPUT_BYTES,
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
pub use presets::{
    preferred_assist_provider, probe_installed_providers_fast, probe_installed_providers_verified,
    required_env_var_for_auth, DetectedProvider, ProviderReadiness,
};
pub use skills::{
    parse_skill_markdown, render_skill_injection, Skill, SkillDiscoveryReport, SkillMeta,
    SkillRegistry, SkillScope, MAX_SKILL_BODY_BYTES, MAX_SKILL_FILE_BYTES,
};
