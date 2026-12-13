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
pub mod bounds;
pub mod compliance;
pub mod config;
pub mod endpoint_client;
pub mod error;
pub mod exec_gate;
pub mod file_tools;
pub mod mcp;
pub mod persistence;
pub mod pipeline;
pub mod presets;
pub mod router;
pub mod skills;
pub mod staged_diff;
pub mod team;
pub mod tool_loop;
pub mod worktree;

pub use acp::{
    extract_shell_command_preview, resolve_permission_response, AcpSession, AcpSessionOptions,
    AgentEvent, AgentManager, ManagedAgent, PermissionDecision, PermissionRequestEvent,
    PromptTurnResult, DEFAULT_EVENT_CHANNEL_CAPACITY, DEFAULT_PERMISSION_CHANNEL_CAPACITY,
};
pub use assist::{
    build_code_action_prompt, build_inline_completion_prompt, compute_simple_diff,
    extract_primary_code_block, parse_assist_response, AcpAssistExecutor, AssistEvent,
    AssistExecutor, AssistRequest, AssistResponse, CodeActionKind, CodeAssistEngine, CodeContext,
    DiffLine, InlineCompletionRequest, InlineCompletionResult,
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
pub use endpoint_client::{
    build_enterprise_chat_payload, build_enterprise_http_client,
    build_enterprise_http_client_with_env, build_enterprise_messages_payload,
    parse_enterprise_chat_response, ChatMessage, ChatRole, ChatTurnResponse, EndpointToolCall,
    EndpointToolSpec, EnterpriseEndpointClient, DEFAULT_ENDPOINT_MAX_RETRIES,
    MAX_HTTP_RESPONSE_BYTES,
};
pub use error::{AgentsError, ComplianceError, RateGuardBlock};
pub use exec_gate::{
    PendingShellApproval, ShellApprovalDecision, ShellCommandOutput, ShellCommandRequest,
    ShellExecutionGate, DEFAULT_SHELL_COMMAND_TIMEOUT, DEFAULT_SHELL_GATE_CHANNEL_CAPACITY,
};
pub use file_tools::{
    atomic_write_text_file, atomic_write_text_file_in_workspace, expand_at_file_references,
    resolve_workspace_path, safe_grep_search, safe_list_directory, safe_read_file_lines,
    safe_read_file_lines_with_staged, AtFileExpansion, DirEntryInfo, GrepMatch, GrepSearchResult,
    ListDirectoryResult, ReadFileResult, DEFAULT_LIST_DIR_DEPTH, DEFAULT_LIST_DIR_ENTRIES,
    MAX_AT_FILES_PER_PROMPT, MAX_AT_FILE_ATTACH_BYTES, MAX_GREP_FILES_SCANNED, MAX_GREP_FILE_BYTES,
    MAX_GREP_MATCHES_DEFAULT, MAX_GREP_MATCHES_HARD_CAP, MAX_LIST_DIR_DEPTH, MAX_LIST_DIR_ENTRIES,
    MAX_READ_LINES_PER_CALL,
};
pub use mcp::{
    connect_authenticated_stream, serve_stdio_bridge, serve_stdio_bridge_with_token,
    AskAgentHandler, AskAgentParams, ClaimFilesParams, EmbeddedMcpHost, FileClaimConflict,
    FileClaimOutcome, FileClaimRegistry, GrepSearchParams, ListDirectoryParams, PatchFileParams,
    PostToRoomParams, ReadFileParams, ReadRoomParams, ReleaseFilesParams, RepoMapParams,
    RoomMcpHub, RoomMcpServer, RunCommandParams, EMBEDDED_MCP_SERVER_NAME, MAX_MCP_CHANNELS,
    MCP_AUTH_TOKEN_ENV,
};
pub use persistence::{
    LoadedChannelLog, PersistedAuthorKind, PersistedMessage, SavedAgentSession, SessionStore,
    TeamSessionManifest, SESSIONS_RELATIVE_DIR,
};
pub use pipeline::{
    AiTeamPipeline, CoderModel, CoderOutput, CoderSubtaskInput, CoderSubtaskSummary,
    EnterpriseCoderModel, EnterprisePlannerModel, EnterpriseReviewerModel, ExecutionPlan,
    PipelineOutcome, PipelineRole, PlannerInput, PlannerModel, PlannerOutput, ReviewFailureBrief,
    ReviewerInput, ReviewerModel, ReviewerOutput, ReviewerVerdict, ScopedToolExecutor,
    StagedVerificationOverlay, SubtaskReport, SubtaskSpec, SubtaskStatus, TelemetryCallback,
    WorkspaceRepoMap, DEFAULT_PIPELINE_STEP_TIMEOUT, DEFAULT_PLANNER_MAP_BYTES,
    MAX_CODER_SUMMARY_BYTES, MAX_MODIFIED_FILES_PER_SUMMARY, MAX_PIPELINE_SUBTASKS,
    MAX_PLAN_SUMMARY_BYTES, MAX_PRIOR_SUMMARIES_BYTES, MAX_REVIEWER_DIAGNOSTICS_BYTES,
    MAX_REVIEW_FAILURE_BRIEF_BYTES, MAX_REVIEW_RETRIES, MAX_SUBTASK_TEXT_BYTES,
    MAX_TARGET_FILES_PER_SUBTASK, MAX_TARGET_SIGNATURES_BYTES,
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
pub use staged_diff::{
    compute_line_hunks, ApprovedFileEdit, DiffHunk, HunkDecisionOutcome, HunkStatus, PatchBlock,
    PatchStageResult, StagedDiffSnapshot, StagedDiffStore, StagedFileDiff, MAX_PATCH_FILE_BYTES,
    MAX_STAGED_FILES, MAX_STAGED_STORE_BYTES,
};
pub use team::{
    builtin_role_aliases, eq_mention_token, is_lead_role, ChannelConfig, MemberComplianceReport,
    SafetyLevel, TeamConfig, TeamLimits, TeamMember, TeamMode, DEFAULT_DEBATE_ROUNDS,
    DEFAULT_PER_AGENT_TIMEOUT_SECS, MAX_ALLOWED_DELEGATION_DEPTH, MAX_ALLOWED_TURNS,
    MAX_MESSAGES_IN_RAM, MAX_PER_AGENT_TIMEOUT_SECS, TEAMS_RELATIVE_DIR,
};
pub use tool_loop::{
    AgentLoopOutcome, AgentTelemetrySnapshot, CachedLspDiagnosticChecker,
    CompositeDiagnosticChecker, DiagnosticChecker, DiagnosticSeverity, FileDiagnostic, LoopMessage,
    LoopMessageRole, LspDiagnosticEntry, ModelStepOutput, SingleAgentModel, SingleAgentToolLoop,
    TokenUsage, ToolCall, ToolDefinition, ToolObservation, ToolRegistry,
    TreeSitterDiagnosticChecker, DEFAULT_AGENT_LOOP_MAX_STEPS, DEFAULT_MODEL_STEP_TIMEOUT,
    MAX_AGENT_LOOP_HISTORY_BYTES, MAX_AGENT_LOOP_HISTORY_MESSAGES, MAX_CACHED_LSP_FILES,
    MAX_DIAGNOSTICS_IN_OBSERVATION,
};
pub use worktree::{AgentWorktree, WorktreeManager, WORKTREES_RELATIVE_DIR};
