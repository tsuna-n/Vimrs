//! Error types for `vimrs-agents`.

use std::path::PathBuf;
use std::time::Duration;

use thiserror::Error;

use crate::compliance::{AuthMode, OfficialProvider};

/// Errors produced by the mandatory Compliance Guard and Rate Guard.
#[derive(Clone, Debug, Error)]
pub enum ComplianceError {
    /// Attempted to launch an executable outside the official binary allowlist.
    #[error(
        "unofficial binary '{command}' is blocked by Safe Mode (allowed official binaries: agy, codex, claude, opencode)"
    )]
    UnofficialBinary {
        /// The configured command string that was rejected.
        command: String,
    },

    /// Configured command contains shell metacharacters, whitespace, or path traversal.
    #[error("unsafe command path '{command}' rejected by Safe Mode: {reason}")]
    UnsafeCommandPath {
        /// The rejected command string.
        command: String,
        /// Human-readable reason for rejection.
        reason: String,
    },

    /// The binary name does not match the declared official provider.
    #[error(
        "provider mismatch: declared provider '{declared}' does not match binary '{binary}' ({detected})"
    )]
    ProviderBinaryMismatch {
        /// Declared provider in config.
        declared: OfficialProvider,
        /// Configured binary command.
        binary: String,
        /// Provider inferred from the binary name.
        detected: OfficialProvider,
    },

    /// The official binary could not be located on disk or in `PATH`.
    #[error("official binary '{command}' not found on disk or in PATH")]
    BinaryNotFound {
        /// The binary name or path searched for.
        command: String,
    },

    /// Running `<binary> --version` failed, timed out, or produced empty output.
    #[error("binary version verification failed for '{}': {reason}", path.display())]
    VersionCheckFailed {
        /// Resolved executable path.
        path: PathBuf,
        /// Failure reason (redacted of sensitive tokens).
        reason: String,
    },

    /// Configuration attempted to pass OAuth tokens, cookies, or credential file paths.
    #[error("credential/token handling forbidden by Safe Mode: {detail}")]
    ForbiddenCredentialAccess {
        /// Safe, redacted description of the violation.
        detail: String,
    },

    /// Configuration attempted direct HTTP API spoofing or User-Agent/header spoofing.
    #[error("HTTP header or User-Agent spoofing forbidden by Safe Mode: {detail}")]
    HeaderSpoofingForbidden {
        /// Safe description of the rejected flag or variable.
        detail: String,
    },

    /// Provider + auth combination is blocked in multi-agent orchestration.
    #[error("provider '{provider}' with auth '{auth}' is blocked in orchestration: {reason}")]
    BlockedInOrchestration {
        /// Official provider.
        provider: OfficialProvider,
        /// Requested auth mode.
        auth: AuthMode,
        /// Policy explanation.
        reason: String,
        /// Recommended compliant alternatives (e.g. `api_key`, `terminal_only`).
        alternatives: Vec<AuthMode>,
    },

    /// Provider + auth combination is strictly blocked by policy.
    #[error("provider '{provider}' with auth '{auth}' is blocked by policy: {reason}")]
    PolicyBlocked {
        /// Official provider.
        provider: OfficialProvider,
        /// Requested auth mode.
        auth: AuthMode,
        /// Policy explanation.
        reason: String,
        /// Safer alternatives if any.
        alternatives: Vec<AuthMode>,
    },

    /// `policies.toml` failed to parse or violated mandatory Safe Mode bounds.
    #[error("invalid compliance policy table: {0}")]
    InvalidPolicy(String),
}

/// Reasons why [`crate::compliance::RateGuard`] blocked a request before dispatch.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum RateGuardBlock {
    /// Safe Mode was explicitly paused by the user.
    #[error("Safe Mode is currently paused by user")]
    Paused,

    /// Safe Mode auto-paused after prolonged inactivity without user interaction.
    #[error(
        "Safe Mode auto-paused after {idle_for:?} without user interaction (limit: {timeout:?}); resume to continue"
    )]
    IdleAutoPaused {
        /// Elapsed idle time since last user interaction.
        idle_for: Duration,
        /// Configured idle auto-pause timeout.
        timeout: Duration,
    },

    /// Per-provider concurrency limit is currently saturated.
    #[error("concurrency limit reached for '{provider}' ({in_flight}/{limit} active requests)")]
    ConcurrencyLimitReached {
        /// Provider whose concurrency slot is full.
        provider: OfficialProvider,
        /// Current active requests.
        in_flight: usize,
        /// Maximum allowed concurrent requests.
        limit: usize,
    },

    /// Minimum interval between requests to this provider has not elapsed yet.
    #[error(
        "minimum interval not elapsed for '{provider}'; wait {wait_for:?} before next request"
    )]
    MinIntervalNotElapsed {
        /// Provider being throttled.
        provider: OfficialProvider,
        /// Remaining time before the next request is allowed.
        wait_for: Duration,
    },

    /// Exponential backoff after HTTP 429 / rate-limit error is still active.
    #[error(
        "exponential backoff active for '{provider}' after {consecutive_429s} rate-limit hit(s); retry after {retry_after:?}"
    )]
    BackoffActive {
        /// Provider currently backing off.
        provider: OfficialProvider,
        /// Remaining backoff wait duration.
        retry_after: Duration,
        /// Consecutive 429 / rate-limit errors recorded.
        consecutive_429s: u32,
    },

    /// Daily automated round budget for this provider has been exhausted.
    #[error("daily round budget exhausted for '{provider}' ({used}/{limit} rounds used today)")]
    DailyBudgetExhausted {
        /// Provider whose daily quota is spent.
        provider: OfficialProvider,
        /// Rounds used in the current UTC day.
        used: u32,
        /// Daily limit.
        limit: u32,
    },

    /// Human checkpoint is required after N automated rounds.
    #[error(
        "human checkpoint required for '{provider}' after {rounds_completed} round(s) (checkpoint every {checkpoint_every})"
    )]
    HumanCheckpointRequired {
        /// Provider awaiting human confirmation.
        provider: OfficialProvider,
        /// Rounds completed since the last human checkpoint approval.
        rounds_completed: u32,
        /// Configured checkpoint interval.
        checkpoint_every: u32,
    },
}

/// Top-level error type for `vimrs-agents`.
#[derive(Debug, Error)]
pub enum AgentsError {
    /// I/O error reading config, policies, or communicating with a subprocess.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// TOML deserialization error in `agents.toml` or `policies.toml`.
    #[error("TOML parse error: {0}")]
    Toml(#[from] toml::de::Error),

    /// Configuration validation error.
    #[error("invalid agent configuration: {0}")]
    Config(String),

    /// Compliance Guard rejected the launch or configuration.
    #[error("compliance guard blocked operation: {0}")]
    Compliance(#[from] ComplianceError),

    /// Rate Guard blocked the prompt request.
    #[error("rate guard blocked request: {0}")]
    RateLimited(#[from] RateGuardBlock),

    /// Agent Client Protocol (ACP) transport or protocol error.
    #[error("ACP protocol error: {0}")]
    Protocol(String),

    /// Agent session or background task closed unexpectedly.
    #[error("agent session closed: {0}")]
    SessionClosed(String),

    /// Operation exceeded its timeout.
    #[error("operation timed out after {0:?}")]
    Timeout(Duration),

    /// Team or channel configuration error.
    #[error("invalid team configuration: {0}")]
    TeamConfig(String),

    /// Loop guard stopped execution to prevent infinite loops or runaway delegation.
    #[error("loop guard blocked execution: {0}")]
    LoopGuard(String),

    /// Execution was halted by Stop All.
    #[error("execution cancelled by Stop All")]
    StoppedAll,

    /// Security policy blocked access to a sensitive file or protected resource.
    #[error("security policy blocked operation: {0}")]
    SecurityBlocked(String),

    /// Human-in-the-loop execution gate denied or had no responder for a command.
    #[error("permission denied: {0}")]
    PermissionDenied(String),
}

impl From<agent_client_protocol::Error> for AgentsError {
    fn from(err: agent_client_protocol::Error) -> Self {
        Self::Protocol(crate::compliance::redact_sensitive_text(&err.to_string()))
    }
}
