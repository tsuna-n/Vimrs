//! Mandatory Safe Mode Compliance Guard and Rate Guard.
//!
//! This module is **non-optional and cannot be disabled**. Every agent launched
//! through [`crate::AgentManager`] passes through [`ComplianceGuard`] before any
//! subprocess is spawned, and every prompt passes through [`RateGuard`] before
//! dispatch.
//!
//! # Guarantees
//! - **Official binaries only**: only `agy`, `codex`, `claude`, and `opencode`
//!   may be spawned, verified by resolved executable path and `--version`.
//! - **No token/cookie theft or logging**: never reads, copies, stores, or logs
//!   OAuth tokens, cookies, or credential files. Account connection simply
//!   returns the official CLI's own interactive login command for a terminal pane.
//! - **No direct provider HTTP API calls or header/User-Agent spoofing**: zero
//!   HTTP clients exist in this crate; header/UA spoofing flags and env vars are
//!   rejected.
//! - **Declarative provider policy table**: loaded from `policies.toml` with
//!   strict default-deny for unknown `(provider, auth)` pairs.
//! - **Rate Guard**: per-provider concurrency (default 1), minimum interval,
//!   exponential backoff on 429 (never retry-storms), daily round budget,
//!   human checkpoint every `N` rounds, and automatic idle pause after 30 minutes
//!   without user interaction — with **0% idle CPU** (lazy clock evaluation).

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use tokio::process::Command;

use crate::config::AgentSpec;
use crate::error::{AgentsError, ComplianceError, RateGuardBlock};

/// Default provider compliance policy table bundled into the crate.
pub const DEFAULT_POLICIES_TOML: &str = include_str!("../policies.toml");

/// Hard upper bound for idle auto-pause timeout (30 minutes = 1800 seconds).
///
/// Even custom `policies.toml` overrides cannot disable the 30-minute idle
/// auto-pause safeguard by setting a value above this ceiling.
pub const MAX_IDLE_AUTO_PAUSE_SECS: u64 = 1800;

/// Timeout used when running `<binary> --version` during official binary verification.
const VERSION_CHECK_TIMEOUT: Duration = Duration::from_secs(5);

/// Official CLI providers permitted by Safe Mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OfficialProvider {
    /// Antigravity CLI (`agy`).
    Agy,
    /// OpenAI Codex CLI (`codex`).
    Codex,
    /// Anthropic Claude Code CLI (`claude`).
    Claude,
    /// OpenCode CLI (`opencode`).
    OpenCode,
}

impl OfficialProvider {
    /// All official providers allowed by Safe Mode.
    pub const ALL: [Self; 4] = [Self::Agy, Self::Codex, Self::Claude, Self::OpenCode];

    /// Exact official binary filename (without `.exe` extension).
    #[must_use]
    pub const fn binary_name(self) -> &'static str {
        match self {
            Self::Agy => "agy",
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::OpenCode => "opencode",
        }
    }

    /// Human-readable display label for UI and diagnostics.
    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Agy => "Antigravity (agy)",
            Self::Codex => "Codex",
            Self::Claude => "Claude Code",
            Self::OpenCode => "OpenCode",
        }
    }

    /// Default CLI subcommand/flags needed to start this official binary as an ACP stdio server.
    ///
    /// Used automatically when an [`AgentSpec`] or [`crate::TeamMember`] leaves `args` empty.
    #[must_use]
    pub const fn default_acp_args(self) -> &'static [&'static str] {
        match self {
            Self::Agy => &["acp"],
            Self::OpenCode => &["acp"],
            Self::Codex => &["--acp"],
            Self::Claude => &["acp"],
        }
    }

    /// Default Safe Mode compliant authentication mode for automated ACP orchestration.
    #[must_use]
    pub const fn default_safe_auth(self) -> AuthMode {
        match self {
            Self::Codex => AuthMode::ChatGpt,
            Self::Agy => AuthMode::Google,
            Self::Claude => AuthMode::ApiKey,
            Self::OpenCode => AuthMode::Other,
        }
    }

    /// Matches an executable filename against the strict official binary allowlist.
    ///
    /// On Windows, an optional `.exe` suffix is accepted; on all platforms, any
    /// other prefix, suffix, wrapper, or shell binary returns `None`.
    #[must_use]
    pub fn from_binary_name(file_name: &str) -> Option<Self> {
        let normalized = file_name
            .strip_suffix(".exe")
            .or_else(|| file_name.strip_suffix(".EXE"))
            .unwrap_or(file_name);

        match normalized {
            "agy" => Some(Self::Agy),
            "codex" => Some(Self::Codex),
            "claude" => Some(Self::Claude),
            "opencode" => Some(Self::OpenCode),
            _ => None,
        }
    }

    /// Returns the official interactive CLI login command to run in a terminal pane.
    ///
    /// Safe Mode NEVER reads, copies, stores, or logs OAuth tokens, cookies, or
    /// credential files; connecting an account exclusively delegates to the
    /// official CLI's own login command.
    #[must_use]
    pub const fn login_command(self) -> LoginCommand {
        match self {
            Self::Agy => LoginCommand {
                provider: self,
                program: "agy",
                args: &["login"],
                description: "Open Antigravity CLI login in a terminal pane",
            },
            Self::Codex => LoginCommand {
                provider: self,
                program: "codex",
                args: &["login"],
                description: "Open Codex CLI ChatGPT/OpenAI login in a terminal pane",
            },
            Self::Claude => LoginCommand {
                provider: self,
                program: "claude",
                args: &["login"],
                description: "Open Claude Code CLI login in a terminal pane",
            },
            Self::OpenCode => LoginCommand {
                provider: self,
                program: "opencode",
                args: &["auth", "login"],
                description: "Open OpenCode CLI provider login in a terminal pane",
            },
        }
    }
}

impl fmt::Display for OfficialProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.binary_name())
    }
}

/// Interactive terminal login command returned by "Connect account".
///
/// Always executed directly by the user inside an interactive terminal pane;
/// Vimrs never intercepts, reads, or stores the resulting credentials.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LoginCommand {
    /// Target official provider.
    pub provider: OfficialProvider,
    /// Official CLI binary name to invoke.
    pub program: &'static str,
    /// Arguments passed to the official CLI to initiate interactive login.
    pub args: &'static [&'static str],
    /// Short explanation of the login action.
    pub description: &'static str,
}

impl LoginCommand {
    /// Formats the command string suitable for display or launching in a terminal pane.
    #[must_use]
    pub fn command_line(&self) -> String {
        if self.args.is_empty() {
            self.program.to_string()
        } else {
            format!("{} {}", self.program, self.args.join(" "))
        }
    }
}

/// Authentication method declared for an agent entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthMode {
    /// ChatGPT consumer/team login via official Codex CLI.
    #[serde(rename = "chatgpt")]
    ChatGpt,
    /// Google account login via official Antigravity CLI.
    Google,
    /// Consumer subscription login (e.g., Claude Pro/Max).
    Subscription,
    /// Pay-as-you-go API key configured in the official CLI environment.
    ApiKey,
    /// Interactive terminal-only mode (never used in automated multi-agent orchestration).
    TerminalOnly,
    /// Claude subscription routed via OpenCode (blocked by Safe Mode policy).
    ClaudeSubscription,
    /// Other compliant provider configured in OpenCode.
    Other,
}

impl AuthMode {
    /// Canonical string identifier matching `policies.toml`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ChatGpt => "chatgpt",
            Self::Google => "google",
            Self::Subscription => "subscription",
            Self::ApiKey => "api_key",
            Self::TerminalOnly => "terminal_only",
            Self::ClaudeSubscription => "claude_subscription",
            Self::Other => "other",
        }
    }
}

impl fmt::Display for AuthMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Compliance status of a `(provider, auth)` pair in `policies.toml`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyStatus {
    /// Allowed for ACP orchestration under standard Rate Guard limits.
    Allowed,
    /// Allowed for ACP orchestration with stricter Rate Guard spacing.
    AllowedWithRateLimit,
    /// Blocked in multi-agent orchestration; offer compliant alternatives (e.g. `api_key`, `terminal_only`).
    BlockedInOrchestration,
    /// Strictly blocked by compliance policy.
    Blocked,
}

/// Default Rate Guard configuration parsed from `[rate_guard]` in `policies.toml`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RateGuardDefaults {
    /// Maximum concurrent active requests per provider (default: `1`).
    pub default_concurrency: usize,
    /// Minimum delay between requests to a provider in milliseconds.
    pub default_min_interval_ms: u64,
    /// Stricter minimum delay for `allowed_with_rate_limit` policies in milliseconds.
    pub rate_limited_min_interval_ms: u64,
    /// Initial exponential backoff delay on HTTP 429 / rate-limit errors (ms).
    pub backoff_base_ms: u64,
    /// Maximum capped exponential backoff delay (ms).
    pub backoff_max_ms: u64,
    /// Maximum automated rounds allowed per UTC day per provider.
    pub daily_round_budget: u32,
    /// Require explicit human approval every N rounds.
    pub human_checkpoint_every: u32,
    /// Auto-pause after N seconds without user interaction (default & ceiling: 1800s = 30m).
    pub idle_auto_pause_secs: u64,
}

impl Default for RateGuardDefaults {
    fn default() -> Self {
        Self {
            default_concurrency: 1,
            default_min_interval_ms: 1000,
            rate_limited_min_interval_ms: 3000,
            backoff_base_ms: 2000,
            backoff_max_ms: 60_000,
            daily_round_budget: 100,
            human_checkpoint_every: 10,
            idle_auto_pause_secs: MAX_IDLE_AUTO_PAUSE_SECS,
        }
    }
}

/// Effective Rate Guard limits computed for a specific approved provider.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderRateConfig {
    /// Maximum concurrent active requests for this provider.
    pub concurrency: usize,
    /// Minimum interval between consecutive requests.
    pub min_interval: Duration,
    /// Initial exponential backoff delay on 429.
    pub backoff_base: Duration,
    /// Maximum capped exponential backoff delay.
    pub backoff_max: Duration,
    /// Maximum rounds per UTC day.
    pub daily_round_budget: u32,
    /// Number of rounds before requiring a human checkpoint.
    pub human_checkpoint_every: u32,
    /// Inactivity timeout before auto-pausing.
    pub idle_auto_pause: Duration,
}

/// Declarative compliance rule entry in `policies.toml`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyRule {
    /// Target official provider.
    pub provider: OfficialProvider,
    /// Authentication mode covered by this rule.
    pub auth: AuthMode,
    /// Compliance status.
    pub status: PolicyStatus,
    /// Human-readable explanation shown in tooltips and errors.
    pub reason: String,
    /// Compliant alternatives to present when blocked.
    #[serde(default)]
    pub alternatives: Vec<AuthMode>,
    /// Optional per-rule concurrency override (must be >= 1).
    #[serde(default)]
    pub concurrency: Option<usize>,
    /// Optional per-rule minimum interval override (ms).
    #[serde(default)]
    pub min_interval_ms: Option<u64>,
    /// Optional per-rule daily round budget override.
    #[serde(default)]
    pub daily_round_budget: Option<u32>,
    /// Optional per-rule human checkpoint interval override.
    #[serde(default)]
    pub human_checkpoint_every: Option<u32>,
}

/// Result of evaluating a `(provider, auth)` pair against [`PolicyTable`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PolicyDecision {
    /// Permitted under standard Rate Guard parameters.
    Allowed {
        /// Policy rationale.
        reason: String,
        /// Effective Rate Guard parameters for this provider.
        rate_limits: ProviderRateConfig,
    },
    /// Permitted with stricter Rate Guard throttling.
    AllowedWithRateLimit {
        /// Policy rationale.
        reason: String,
        /// Effective stricter Rate Guard parameters for this provider.
        rate_limits: ProviderRateConfig,
    },
    /// Blocked in automated orchestration; present compliant alternatives.
    BlockedInOrchestration {
        /// Provider being evaluated.
        provider: OfficialProvider,
        /// Auth mode being evaluated.
        auth: AuthMode,
        /// Policy rationale.
        reason: String,
        /// Suggested safe alternatives (e.g. `api_key`, `terminal_only`).
        alternatives: Vec<AuthMode>,
    },
    /// Strictly blocked by Safe Mode compliance policy.
    Blocked {
        /// Provider being evaluated.
        provider: OfficialProvider,
        /// Auth mode being evaluated.
        auth: AuthMode,
        /// Policy rationale.
        reason: String,
        /// Suggested safe alternatives, if any.
        alternatives: Vec<AuthMode>,
    },
}

impl PolicyDecision {
    /// Returns `true` if orchestration via ACP is allowed.
    #[must_use]
    pub const fn is_allowed(&self) -> bool {
        matches!(
            self,
            Self::Allowed { .. } | Self::AllowedWithRateLimit { .. }
        )
    }

    /// Returns the effective [`ProviderRateConfig`] if orchestration is allowed.
    #[must_use]
    pub const fn rate_limits(&self) -> Option<&ProviderRateConfig> {
        match self {
            Self::Allowed { rate_limits, .. } | Self::AllowedWithRateLimit { rate_limits, .. } => {
                Some(rate_limits)
            }
            Self::BlockedInOrchestration { .. } | Self::Blocked { .. } => None,
        }
    }
}

/// Declarative provider compliance policy table loaded from `policies.toml`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyTable {
    /// Policy schema version (currently `1`).
    pub schema_version: u32,
    /// Global Rate Guard defaults and ceilings.
    #[serde(default)]
    pub rate_guard: RateGuardDefaults,
    /// Provider + auth rules. Unlisted combinations default to [`PolicyDecision::Blocked`].
    #[serde(default)]
    pub rules: Vec<PolicyRule>,
}

impl PolicyTable {
    /// Parses and validates the bundled default `policies.toml`.
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError::Toml`] or [`AgentsError::Compliance`] if the bundled
    /// policy file is malformed (covered by unit tests).
    pub fn bundled_default() -> Result<Self, AgentsError> {
        Self::from_toml(DEFAULT_POLICIES_TOML)
    }

    /// Returns the optional user policy override path (`~/.config/vimrs/policies.toml`).
    #[must_use]
    pub fn default_override_path() -> Option<PathBuf> {
        crate::config::vimrs_config_dir().map(|dir| dir.join("policies.toml"))
    }

    /// Loads `~/.config/vimrs/policies.toml` if present, otherwise returns the bundled
    /// default [`PolicyTable`].
    ///
    /// # Errors
    ///
    /// Returns an error if an existing override file cannot be read, parsed, or fails
    /// Safe Mode validation bounds.
    pub fn load_default() -> Result<Self, AgentsError> {
        if let Some(path) = Self::default_override_path() {
            if path.exists() {
                return Self::load_from_path(&path);
            }
        }
        Self::bundled_default()
    }

    /// Loads and validates a [`PolicyTable`] from an explicit TOML path.
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError::Io`], [`AgentsError::Toml`], or [`AgentsError::Compliance`].
    pub fn load_from_path(path: &Path) -> Result<Self, AgentsError> {
        let content = std::fs::read_to_string(path)?;
        Self::from_toml(&content)
    }

    /// Parses and validates a [`PolicyTable`] from a TOML string.
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError::Toml`] or [`AgentsError::Compliance`] if any mandatory
    /// Safe Mode constraint is violated.
    pub fn from_toml(toml_str: &str) -> Result<Self, AgentsError> {
        let table: Self = toml::from_str(toml_str)?;
        table.validate()?;
        Ok(table)
    }

    /// Validates that mandatory Safe Mode guardrails have not been weakened or disabled.
    fn validate(&self) -> Result<(), ComplianceError> {
        if self.schema_version != 1 {
            return Err(ComplianceError::InvalidPolicy(format!(
                "unsupported policies.toml schema_version {}",
                self.schema_version
            )));
        }
        let rg = &self.rate_guard;
        if rg.default_concurrency == 0 {
            return Err(ComplianceError::InvalidPolicy(
                "rate_guard.default_concurrency must be >= 1".to_string(),
            ));
        }
        if rg.backoff_base_ms == 0 || rg.backoff_max_ms < rg.backoff_base_ms {
            return Err(ComplianceError::InvalidPolicy(
                "rate_guard backoff_base_ms must be > 0 and <= backoff_max_ms".to_string(),
            ));
        }
        if rg.daily_round_budget == 0 {
            return Err(ComplianceError::InvalidPolicy(
                "rate_guard.daily_round_budget must be >= 1".to_string(),
            ));
        }
        if rg.human_checkpoint_every == 0 {
            return Err(ComplianceError::InvalidPolicy(
                "rate_guard.human_checkpoint_every must be >= 1".to_string(),
            ));
        }
        if rg.idle_auto_pause_secs == 0 || rg.idle_auto_pause_secs > MAX_IDLE_AUTO_PAUSE_SECS {
            return Err(ComplianceError::InvalidPolicy(format!(
                "rate_guard.idle_auto_pause_secs must be within 1..={MAX_IDLE_AUTO_PAUSE_SECS} (30 minutes max)"
            )));
        }

        for rule in &self.rules {
            if rule.concurrency == Some(0) {
                return Err(ComplianceError::InvalidPolicy(format!(
                    "rule ({}, {}) concurrency must be >= 1",
                    rule.provider, rule.auth
                )));
            }
            if rule.daily_round_budget == Some(0) {
                return Err(ComplianceError::InvalidPolicy(format!(
                    "rule ({}, {}) daily_round_budget must be >= 1",
                    rule.provider, rule.auth
                )));
            }
            if rule.human_checkpoint_every == Some(0) {
                return Err(ComplianceError::InvalidPolicy(format!(
                    "rule ({}, {}) human_checkpoint_every must be >= 1",
                    rule.provider, rule.auth
                )));
            }
        }
        Ok(())
    }

    /// Evaluates whether `(provider, auth)` is permitted for ACP orchestration.
    ///
    /// Any unlisted `(provider, auth)` pair is denied by default.
    #[must_use]
    pub fn evaluate(&self, provider: OfficialProvider, auth: AuthMode) -> PolicyDecision {
        let Some(rule) = self
            .rules
            .iter()
            .find(|r| r.provider == provider && r.auth == auth)
        else {
            return PolicyDecision::Blocked {
                provider,
                auth,
                reason: "No compliance policy rule allows this provider/auth combination (default deny)."
                    .to_string(),
                alternatives: Vec::new(),
            };
        };

        let make_limits = |strict_rate_limit: bool| -> ProviderRateConfig {
            let default_interval = if strict_rate_limit {
                self.rate_guard
                    .rate_limited_min_interval_ms
                    .max(self.rate_guard.default_min_interval_ms)
            } else {
                self.rate_guard.default_min_interval_ms
            };
            let min_interval_ms = rule.min_interval_ms.unwrap_or(default_interval);
            ProviderRateConfig {
                concurrency: rule
                    .concurrency
                    .unwrap_or(self.rate_guard.default_concurrency),
                min_interval: Duration::from_millis(min_interval_ms),
                backoff_base: Duration::from_millis(self.rate_guard.backoff_base_ms),
                backoff_max: Duration::from_millis(self.rate_guard.backoff_max_ms),
                daily_round_budget: rule
                    .daily_round_budget
                    .unwrap_or(self.rate_guard.daily_round_budget),
                human_checkpoint_every: rule
                    .human_checkpoint_every
                    .unwrap_or(self.rate_guard.human_checkpoint_every),
                idle_auto_pause: Duration::from_secs(self.rate_guard.idle_auto_pause_secs),
            }
        };

        match rule.status {
            PolicyStatus::Allowed => PolicyDecision::Allowed {
                reason: rule.reason.clone(),
                rate_limits: make_limits(false),
            },
            PolicyStatus::AllowedWithRateLimit => PolicyDecision::AllowedWithRateLimit {
                reason: rule.reason.clone(),
                rate_limits: make_limits(true),
            },
            PolicyStatus::BlockedInOrchestration => PolicyDecision::BlockedInOrchestration {
                provider,
                auth,
                reason: rule.reason.clone(),
                alternatives: rule.alternatives.clone(),
            },
            PolicyStatus::Blocked => PolicyDecision::Blocked {
                provider,
                auth,
                reason: rule.reason.clone(),
                alternatives: rule.alternatives.clone(),
            },
        }
    }
}

/// Verified official executable path and `--version` output produced by [`BinaryVerifier`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedBinary {
    /// Verified official provider.
    pub provider: OfficialProvider,
    /// Resolved executable path on disk.
    pub resolved_path: PathBuf,
    /// Sanitized single-line output from `<binary> --version`.
    pub version_output: String,
}

/// Abstraction for resolving an official binary path and checking `<binary> --version`.
///
/// Production code always uses [`OsBinaryVerifier`]; unit tests may inject a fake
/// verifier to test policy and launch flow deterministically without requiring
/// third-party CLIs installed on CI machines.
pub trait BinaryVerifier: Send + Sync + fmt::Debug {
    /// Verifies that `command` resolves to an existing executable for `provider` and
    /// passes `<binary> --version`.
    fn verify<'a>(
        &'a self,
        command: &'a str,
        provider: OfficialProvider,
    ) -> BoxFuture<'a, Result<VerifiedBinary, ComplianceError>>;
}

/// Production [`BinaryVerifier`] that resolves executable paths via the OS / `PATH`
/// and runs `<resolved_path> --version` directly without invoking a shell.
#[derive(Clone, Copy, Debug, Default)]
pub struct OsBinaryVerifier;

impl BinaryVerifier for OsBinaryVerifier {
    fn verify<'a>(
        &'a self,
        command: &'a str,
        provider: OfficialProvider,
    ) -> BoxFuture<'a, Result<VerifiedBinary, ComplianceError>> {
        Box::pin(async move {
            let resolved_path = resolve_executable_path(command)?;
            let version_output = run_version_check(&resolved_path).await?;
            Ok(VerifiedBinary {
                provider,
                resolved_path,
                version_output,
            })
        })
    }
}

/// Validates a configured command string against the strict official binary allowlist
/// and checks for shell metacharacters, path traversal, and provider consistency.
///
/// # Errors
///
/// Returns [`ComplianceError::UnsafeCommandPath`], [`ComplianceError::UnofficialBinary`],
/// or [`ComplianceError::ProviderBinaryMismatch`].
pub fn verify_command_name(
    command: &str,
    expected_provider: Option<OfficialProvider>,
) -> Result<OfficialProvider, ComplianceError> {
    let trimmed = command.trim();
    if trimmed.is_empty() || trimmed != command {
        return Err(ComplianceError::UnsafeCommandPath {
            command: command.to_string(),
            reason: "command must be non-empty without leading or trailing whitespace".to_string(),
        });
    }

    const FORBIDDEN_CHARS: [char; 13] = [
        ' ', '\t', '\n', '\r', ';', '|', '&', '`', '$', '(', ')', '<', '>',
    ];
    if command.chars().any(|c| FORBIDDEN_CHARS.contains(&c)) {
        return Err(ComplianceError::UnsafeCommandPath {
            command: command.to_string(),
            reason: "command contains whitespace or shell metacharacters".to_string(),
        });
    }

    let path = Path::new(command);
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(ComplianceError::UnsafeCommandPath {
            command: command.to_string(),
            reason: "command path must not contain '..' traversal segments".to_string(),
        });
    }

    let Some(file_name) = path.file_name().and_then(|s| s.to_str()) else {
        return Err(ComplianceError::UnsafeCommandPath {
            command: command.to_string(),
            reason: "command has no valid UTF-8 executable filename".to_string(),
        });
    };

    let Some(detected) = OfficialProvider::from_binary_name(file_name) else {
        return Err(ComplianceError::UnofficialBinary {
            command: command.to_string(),
        });
    };

    if let Some(declared) = expected_provider {
        if declared != detected {
            return Err(ComplianceError::ProviderBinaryMismatch {
                declared,
                binary: command.to_string(),
                detected,
            });
        }
    }

    Ok(detected)
}

/// Fast, synchronous `PATH` probe checking whether `provider`'s official binary exists and
/// is executable on disk (does not spawn any subprocess).
#[must_use]
pub fn probe_binary_on_path(provider: OfficialProvider) -> Option<PathBuf> {
    resolve_executable_path(provider.binary_name()).ok()
}

/// Resolves an already allowlist-checked command to an executable path on disk.
fn resolve_executable_path(command: &str) -> Result<PathBuf, ComplianceError> {
    let path = Path::new(command);
    if path.components().count() > 1 || path.is_absolute() {
        if is_executable_file(path) {
            return Ok(path.to_path_buf());
        }
        return Err(ComplianceError::BinaryNotFound {
            command: command.to_string(),
        });
    }

    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(command);
            if is_executable_file(&candidate) {
                return Ok(candidate);
            }
            #[cfg(windows)]
            {
                if !command.ends_with(".exe") && !command.ends_with(".EXE") {
                    let exe_candidate = dir.join(format!("{command}.exe"));
                    if is_executable_file(&exe_candidate) {
                        return Ok(exe_candidate);
                    }
                }
            }
        }
    }

    Err(ComplianceError::BinaryNotFound {
        command: command.to_string(),
    })
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Runs `<resolved_path> --version` directly with a timeout and validates non-empty output.
async fn run_version_check(resolved_path: &Path) -> Result<String, ComplianceError> {
    let mut cmd = Command::new(resolved_path);
    cmd.arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let output = tokio::time::timeout(VERSION_CHECK_TIMEOUT, cmd.output())
        .await
        .map_err(|_| ComplianceError::VersionCheckFailed {
            path: resolved_path.to_path_buf(),
            reason: format!("timed out after {VERSION_CHECK_TIMEOUT:?}"),
        })?
        .map_err(|err| ComplianceError::VersionCheckFailed {
            path: resolved_path.to_path_buf(),
            reason: redact_sensitive_text(&err.to_string()),
        })?;

    if !output.status.success() {
        return Err(ComplianceError::VersionCheckFailed {
            path: resolved_path.to_path_buf(),
            reason: format!("exited with status {}", output.status),
        });
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let first_line = stdout
        .lines()
        .chain(stderr.lines())
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");

    if first_line.is_empty() {
        return Err(ComplianceError::VersionCheckFailed {
            path: resolved_path.to_path_buf(),
            reason: "--version produced empty output".to_string(),
        });
    }

    let sanitized = redact_sensitive_text(first_line);
    let truncated: String = sanitized.chars().take(256).collect();
    Ok(truncated)
}

/// Returns `true` if an environment variable name may contain secrets and MUST be redacted.
#[must_use]
pub fn is_sensitive_env_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    const SENSITIVE_FRAGMENTS: [&str; 9] = [
        "KEY",
        "TOKEN",
        "SECRET",
        "COOKIE",
        "PASS",
        "AUTH",
        "CREDENTIAL",
        "BEARER",
        "SESSION",
    ];
    SENSITIVE_FRAGMENTS.iter().any(|frag| upper.contains(frag))
}

/// Redacts potentially sensitive values in a `BTreeMap` of environment variables for safe logging.
#[must_use]
pub fn redacted_env_map(env: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    env.iter()
        .map(|(k, v)| {
            if is_sensitive_env_key(k) {
                (k.clone(), "[REDACTED]".to_string())
            } else {
                (k.clone(), redact_sensitive_text(v))
            }
        })
        .collect()
}

/// Scrubs obvious bearer tokens, OAuth tokens, PEM/PGP private keys, and API key prefixes from
/// free-form text before logging, persistence, or surfacing diagnostics while preserving
/// newlines, indentation, blank lines, and code-block structure.
#[must_use]
pub fn redact_sensitive_text(input: &str) -> String {
    if input.is_empty() {
        return String::new();
    }

    let regex_scrubbed = vimrs_config::SecretRedactor::redact(input);
    let mut out = String::with_capacity(regex_scrubbed.len());
    let mut redact_next = false;

    let mut idx = 0usize;
    let total = regex_scrubbed.len();
    while idx < total {
        let rest = &regex_scrubbed[idx..];
        if rest.chars().next().is_some_and(char::is_whitespace) {
            let ws_len = rest
                .find(|c: char| !c.is_whitespace())
                .unwrap_or(rest.len());
            let ws = &rest[..ws_len];
            if ws.contains('\n') || ws.contains('\r') {
                redact_next = false;
            }
            out.push_str(ws);
            idx += ws_len;
            continue;
        }

        let tok_len = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let word = &rest[..tok_len];
        idx += tok_len;

        if redact_next {
            out.push_str("[REDACTED]");
            redact_next = false;
            continue;
        }

        let lower = word.to_ascii_lowercase();
        if lower == "bearer" || lower == "authorization:" {
            out.push_str(word);
            redact_next = true;
            continue;
        }

        if looks_like_secret_token(word) {
            out.push_str("[REDACTED]");
        } else {
            out.push_str(word);
        }
    }

    out
}

fn looks_like_secret_token(token: &str) -> bool {
    if token.contains("[REDACTED") {
        return false;
    }

    let cleaned = token.trim_matches(|c: char| matches!(c, '"' | '\'' | ',' | ';' | '=' | ':'));
    let lower = cleaned.to_ascii_lowercase();

    // Known API key / OAuth token / JWT prefixes.
    const SECRET_PREFIXES: [&str; 10] = [
        "sk-ant-",
        "sk-proj-",
        "sk-live-",
        "sk-or-",
        "sk_live_",
        "sk_test_",
        "gho_",
        "ghp_",
        "ya29.",
        "eyj",
    ];
    if SECRET_PREFIXES
        .iter()
        .any(|prefix| lower.starts_with(prefix))
        && cleaned.len() >= 16
    {
        return true;
    }

    // Inline key=value secret assignments like token=abc... or cookie=xyz...
    if let Some((lhs, rhs)) = cleaned.split_once('=') {
        if !rhs.is_empty() && is_sensitive_env_key(lhs) {
            return true;
        }
    }

    false
}

/// Rejects any configuration attempting to read/inject OAuth tokens, cookies, credential
/// files, or spoof HTTP headers / User-Agent strings.
///
/// # Errors
///
/// Returns [`ComplianceError::ForbiddenCredentialAccess`] or
/// [`ComplianceError::HeaderSpoofingForbidden`].
pub fn validate_no_credential_access_or_spoofing(
    auth: AuthMode,
    args: &[String],
    env: &BTreeMap<String, String>,
) -> Result<(), ComplianceError> {
    // 1. Validate environment variables.
    for (key, value) in env {
        let upper_key = key.to_ascii_uppercase();

        // Reject HTTP header / User-Agent spoofing env vars.
        const SPOOFING_ENV_FRAGMENTS: [&str; 6] = [
            "USER_AGENT",
            "CUSTOM_HEADER",
            "EXTRA_HEADER",
            "SPOOF",
            "IMPERSONATE",
            "X_FORWARDED",
        ];
        if SPOOFING_ENV_FRAGMENTS
            .iter()
            .any(|frag| upper_key.contains(frag))
        {
            return Err(ComplianceError::HeaderSpoofingForbidden {
                detail: format!("environment variable '{key}' is not permitted"),
            });
        }

        // Reject OAuth, cookie, session, bearer, and credential-file env vars unconditionally.
        const FORBIDDEN_CRED_ENV_FRAGMENTS: [&str; 12] = [
            "OAUTH",
            "COOKIE",
            "SESSION_TOKEN",
            "ACCESS_TOKEN",
            "REFRESH_TOKEN",
            "ID_TOKEN",
            "AUTH_TOKEN",
            "BEARER",
            "CREDENTIAL",
            "KEYCHAIN",
            "NETRC",
            "STORAGE_STATE",
        ];
        if FORBIDDEN_CRED_ENV_FRAGMENTS
            .iter()
            .any(|frag| upper_key.contains(frag))
        {
            return Err(ComplianceError::ForbiddenCredentialAccess {
                detail: format!(
                    "environment variable '{key}' cannot be configured by Vimrs; use the official CLI login command"
                ),
            });
        }

        // Standard *_API_KEY env vars are only permitted under explicit api_key / other modes.
        if upper_key.ends_with("_API_KEY") && !matches!(auth, AuthMode::ApiKey | AuthMode::Other) {
            return Err(ComplianceError::ForbiddenCredentialAccess {
                detail: format!(
                    "API key variable '{key}' is not permitted with auth mode '{auth}'"
                ),
            });
        }

        // Reject env values pointing to credential/cookie files or raw OAuth tokens.
        if contains_credential_file_reference(value) || looks_like_oauth_or_cookie_value(value) {
            return Err(ComplianceError::ForbiddenCredentialAccess {
                detail: format!(
                    "value of environment variable '{key}' references a credential/cookie file or OAuth token"
                ),
            });
        }
    }

    // 2. Validate CLI arguments.
    for arg in args {
        let lower = arg.to_ascii_lowercase();
        let flag_name = lower.split('=').next().unwrap_or(&lower);

        const SPOOFING_FLAGS: [&str; 8] = [
            "--user-agent",
            "-a",
            "--header",
            "-h",
            "--extra-header",
            "--custom-header",
            "--spoof",
            "--impersonate",
        ];
        if SPOOFING_FLAGS.contains(&flag_name)
            || lower.contains("user-agent:")
            || lower.contains("x-forwarded-for:")
        {
            return Err(ComplianceError::HeaderSpoofingForbidden {
                detail: format!("CLI argument '{flag_name}' is blocked by Safe Mode"),
            });
        }

        const FORBIDDEN_CRED_FLAGS: [&str; 13] = [
            "--cookie",
            "-b",
            "--cookie-jar",
            "-c",
            "--oauth-token",
            "--access-token",
            "--refresh-token",
            "--session-token",
            "--id-token",
            "--token-file",
            "--credentials-file",
            "--auth-file",
            "--cookies-file",
        ];
        if FORBIDDEN_CRED_FLAGS.contains(&flag_name) {
            return Err(ComplianceError::ForbiddenCredentialAccess {
                detail: format!("CLI flag '{flag_name}' is forbidden by Safe Mode"),
            });
        }

        if contains_credential_file_reference(arg) || looks_like_oauth_or_cookie_value(arg) {
            return Err(ComplianceError::ForbiddenCredentialAccess {
                detail: "CLI argument references a credential/cookie file or OAuth token"
                    .to_string(),
            });
        }
    }

    Ok(())
}

fn contains_credential_file_reference(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    const CRED_PATH_PATTERNS: [&str; 12] = [
        "cookies.sqlite",
        "login data",
        "credentials.json",
        ".credentials.json",
        ".claude/.credentials",
        ".codex/auth.json",
        "auth.json",
        ".netrc",
        "oauth_token",
        "refresh_token",
        "storage_state.json",
        "keychain",
    ];
    CRED_PATH_PATTERNS.iter().any(|pat| lower.contains(pat))
}

fn looks_like_oauth_or_cookie_value(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    lower.contains("bearer ")
        || lower.contains("sk-ant-oat")
        || lower.contains("ya29.")
        || lower.contains("set-cookie:")
        || lower.contains("cookie:")
}

/// Time source abstraction enabling deterministic 0%-idle-CPU tests for [`RateGuard`].
pub trait Clock: Send + Sync + fmt::Debug {
    /// Monotonic milliseconds elapsed since an arbitrary reference instant.
    fn monotonic_ms(&self) -> u64;

    /// Current UTC day number (`unix_timestamp_secs / 86_400`) for daily budget rollover.
    fn utc_day(&self) -> u64;
}

/// Production [`Clock`] backed by [`Instant`] and [`SystemTime`] (zero background threads).
#[derive(Debug)]
pub struct SystemClock {
    origin: Instant,
}

impl SystemClock {
    /// Creates a new [`SystemClock`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for SystemClock {
    fn monotonic_ms(&self) -> u64 {
        let elapsed = self.origin.elapsed().as_millis();
        u64::try_from(elapsed).unwrap_or(u64::MAX)
    }

    fn utc_day(&self) -> u64 {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        secs / 86_400
    }
}

/// Reason Safe Mode is paused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PauseReason {
    /// Paused manually by the user.
    Manual,
    /// Automatically paused after exceeding the 30-minute idle threshold.
    IdleAutoPause,
}

#[derive(Debug, Default)]
struct ProviderRateState {
    in_flight: usize,
    last_request_ms: Option<u64>,
    consecutive_429s: u32,
    backoff_until_ms: Option<u64>,
    daily_day: u64,
    daily_rounds_used: u32,
    rounds_since_checkpoint: u32,
}

#[derive(Debug)]
struct RateGuardInner {
    providers: HashMap<OfficialProvider, ProviderRateState>,
    last_user_interaction_ms: u64,
    paused: bool,
    pause_reason: Option<PauseReason>,
}

/// Snapshot of a provider's current Rate Guard quota and Safe Mode status.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RateGuardSnapshot {
    /// Provider this snapshot describes.
    pub provider: OfficialProvider,
    /// Whether Safe Mode is currently paused.
    pub paused: bool,
    /// Why Safe Mode is paused, if paused.
    pub pause_reason: Option<PauseReason>,
    /// Current concurrent requests in flight.
    pub in_flight: usize,
    /// Maximum concurrent requests allowed.
    pub concurrency_limit: usize,
    /// Rounds used during the current UTC day.
    pub daily_rounds_used: u32,
    /// Daily round limit.
    pub daily_round_budget: u32,
    /// Rounds completed since the last human checkpoint approval.
    pub rounds_since_checkpoint: u32,
    /// Checkpoint frequency.
    pub human_checkpoint_every: u32,
    /// Consecutive 429 rate-limit hits currently tracked.
    pub consecutive_429s: u32,
    /// Remaining backoff wait time if currently backing off.
    pub backoff_remaining: Option<Duration>,
    /// Elapsed time since the last recorded user interaction.
    pub idle_for: Duration,
}

/// RAII concurrency permit returned by [`RateGuard::try_acquire`].
///
/// Dropping the permit automatically releases the provider's concurrency slot even
/// if the prompt errors or is cancelled.
#[derive(Debug)]
pub struct RatePermit {
    provider: OfficialProvider,
    inner: Arc<Mutex<RateGuardInner>>,
}

impl Drop for RatePermit {
    fn drop(&mut self) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(state) = guard.providers.get_mut(&self.provider) {
            state.in_flight = state.in_flight.saturating_sub(1);
        }
    }
}

/// Mandatory per-provider Rate Guard enforcing concurrency, min interval, exponential
/// backoff on 429, daily round budget, human checkpoints, and 30-minute idle auto-pause.
///
/// Uses lazy clock checks rather than polling threads so idle CPU usage is **0%**.
#[derive(Debug)]
pub struct RateGuard {
    clock: Arc<dyn Clock>,
    inner: Arc<Mutex<RateGuardInner>>,
}

impl RateGuard {
    /// Creates a new [`RateGuard`] backed by [`SystemClock`].
    #[must_use]
    pub fn new() -> Self {
        Self::with_clock(Arc::new(SystemClock::new()))
    }

    /// Creates a new [`RateGuard`] with a custom [`Clock`].
    #[must_use]
    pub fn with_clock(clock: Arc<dyn Clock>) -> Self {
        let now = clock.monotonic_ms();
        Self {
            clock,
            inner: Arc::new(Mutex::new(RateGuardInner {
                providers: HashMap::new(),
                last_user_interaction_ms: now,
                paused: false,
                pause_reason: None,
            })),
        }
    }

    /// Attempts to acquire a dispatch permit for `provider` under `limits`.
    ///
    /// Never sleeps or loops in a retry storm: if any limit is active, immediately
    /// returns `Err(RateGuardBlock)` describing the exact reason and wait duration.
    ///
    /// # Errors
    ///
    /// Returns [`RateGuardBlock`] if paused, idle-auto-paused, over daily budget,
    /// awaiting human checkpoint, in 429 exponential backoff, at concurrency limit,
    /// or within the minimum request interval.
    pub fn try_acquire(
        &self,
        provider: OfficialProvider,
        limits: &ProviderRateConfig,
    ) -> Result<RatePermit, RateGuardBlock> {
        let now_ms = self.clock.monotonic_ms();
        let today = self.clock.utc_day();
        let idle_limit_ms = u64::try_from(limits.idle_auto_pause.as_millis()).unwrap_or(u64::MAX);
        let min_interval_ms = u64::try_from(limits.min_interval.as_millis()).unwrap_or(u64::MAX);

        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        // 1. Manual or previously triggered pause.
        if guard.paused {
            return match guard.pause_reason {
                Some(PauseReason::IdleAutoPause) => {
                    let idle_ms = now_ms.saturating_sub(guard.last_user_interaction_ms);
                    Err(RateGuardBlock::IdleAutoPaused {
                        idle_for: Duration::from_millis(idle_ms),
                        timeout: limits.idle_auto_pause,
                    })
                }
                _ => Err(RateGuardBlock::Paused),
            };
        }

        // 2. Auto-pause after 30 minutes (or configured <= 30m timeout) without user interaction.
        let idle_ms = now_ms.saturating_sub(guard.last_user_interaction_ms);
        if idle_ms >= idle_limit_ms {
            guard.paused = true;
            guard.pause_reason = Some(PauseReason::IdleAutoPause);
            return Err(RateGuardBlock::IdleAutoPaused {
                idle_for: Duration::from_millis(idle_ms),
                timeout: limits.idle_auto_pause,
            });
        }

        let state = guard
            .providers
            .entry(provider)
            .or_insert_with(|| ProviderRateState {
                daily_day: today,
                ..ProviderRateState::default()
            });

        // 3. Roll over daily round counter on UTC day change.
        if state.daily_day != today {
            state.daily_day = today;
            state.daily_rounds_used = 0;
        }

        // 4. Daily round budget.
        if state.daily_rounds_used >= limits.daily_round_budget {
            return Err(RateGuardBlock::DailyBudgetExhausted {
                provider,
                used: state.daily_rounds_used,
                limit: limits.daily_round_budget,
            });
        }

        // 5. Human checkpoint every N rounds.
        if state.rounds_since_checkpoint >= limits.human_checkpoint_every {
            return Err(RateGuardBlock::HumanCheckpointRequired {
                provider,
                rounds_completed: state.rounds_since_checkpoint,
                checkpoint_every: limits.human_checkpoint_every,
            });
        }

        // 6. Exponential backoff window after HTTP 429 / rate-limit errors.
        if let Some(backoff_until) = state.backoff_until_ms {
            if now_ms < backoff_until {
                return Err(RateGuardBlock::BackoffActive {
                    provider,
                    retry_after: Duration::from_millis(backoff_until - now_ms),
                    consecutive_429s: state.consecutive_429s,
                });
            }
        }

        // 7. Per-provider concurrency limit (default: 1).
        if state.in_flight >= limits.concurrency {
            return Err(RateGuardBlock::ConcurrencyLimitReached {
                provider,
                in_flight: state.in_flight,
                limit: limits.concurrency,
            });
        }

        // 8. Minimum interval between requests to this provider.
        if let Some(last_ms) = state.last_request_ms {
            let elapsed = now_ms.saturating_sub(last_ms);
            if elapsed < min_interval_ms {
                return Err(RateGuardBlock::MinIntervalNotElapsed {
                    provider,
                    wait_for: Duration::from_millis(min_interval_ms - elapsed),
                });
            }
        }

        // Admit the request and issue an RAII concurrency permit.
        state.in_flight += 1;
        state.daily_rounds_used = state.daily_rounds_used.saturating_add(1);
        state.rounds_since_checkpoint = state.rounds_since_checkpoint.saturating_add(1);
        state.last_request_ms = Some(now_ms);

        Ok(RatePermit {
            provider,
            inner: Arc::clone(&self.inner),
        })
    }

    /// Records a 429 / rate-limit error for `provider`, applying capped exponential backoff
    /// so callers never retry-storm.
    pub fn record_rate_limited(
        &self,
        provider: OfficialProvider,
        limits: &ProviderRateConfig,
    ) -> Duration {
        let now_ms = self.clock.monotonic_ms();
        let today = self.clock.utc_day();
        let base_ms = u64::try_from(limits.backoff_base.as_millis()).unwrap_or(2000);
        let max_ms = u64::try_from(limits.backoff_max.as_millis()).unwrap_or(60_000);

        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let state = guard
            .providers
            .entry(provider)
            .or_insert_with(|| ProviderRateState {
                daily_day: today,
                ..ProviderRateState::default()
            });

        state.consecutive_429s = state.consecutive_429s.saturating_add(1);
        let exponent = state.consecutive_429s.saturating_sub(1).min(20);
        let multiplier = 1_u64 << exponent;
        let delay_ms = base_ms.saturating_mul(multiplier).min(max_ms);
        state.backoff_until_ms = Some(now_ms.saturating_add(delay_ms));
        Duration::from_millis(delay_ms)
    }

    /// Records a successful response, resetting the provider's exponential backoff streak.
    pub fn record_success(&self, provider: OfficialProvider) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(state) = guard.providers.get_mut(&provider) {
            state.consecutive_429s = 0;
            state.backoff_until_ms = None;
        }
    }

    /// Approves the human checkpoint for `provider` and refreshes the user activity timestamp.
    pub fn approve_checkpoint(&self, provider: OfficialProvider) {
        let now_ms = self.clock.monotonic_ms();
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.last_user_interaction_ms = now_ms;
        if let Some(state) = guard.providers.get_mut(&provider) {
            state.rounds_since_checkpoint = 0;
        }
    }

    /// Records direct user interaction (typing, approving permission, clicking UI) to keep
    /// the 30-minute idle auto-pause timer fresh.
    pub fn record_user_interaction(&self) {
        let now_ms = self.clock.monotonic_ms();
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.last_user_interaction_ms = now_ms;
    }

    /// Manually pauses orchestration until [`Self::resume`] is called.
    pub fn pause(&self) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.paused = true;
        guard.pause_reason = Some(PauseReason::Manual);
    }

    /// Resumes orchestration from manual pause or idle auto-pause and refreshes user activity.
    pub fn resume(&self) {
        let now_ms = self.clock.monotonic_ms();
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.paused = false;
        guard.pause_reason = None;
        guard.last_user_interaction_ms = now_ms;
    }

    /// Returns a point-in-time status snapshot for `provider` without mutating quotas.
    #[must_use]
    pub fn snapshot(
        &self,
        provider: OfficialProvider,
        limits: &ProviderRateConfig,
    ) -> RateGuardSnapshot {
        let now_ms = self.clock.monotonic_ms();
        let today = self.clock.utc_day();
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let idle_ms = now_ms.saturating_sub(guard.last_user_interaction_ms);
        let idle_limit_ms = u64::try_from(limits.idle_auto_pause.as_millis()).unwrap_or(u64::MAX);
        let effective_paused = guard.paused || idle_ms >= idle_limit_ms;
        let effective_reason = if guard.paused {
            guard.pause_reason
        } else if idle_ms >= idle_limit_ms {
            Some(PauseReason::IdleAutoPause)
        } else {
            None
        };

        let (
            in_flight,
            daily_rounds_used,
            rounds_since_checkpoint,
            consecutive_429s,
            backoff_remaining,
        ) = guard
            .providers
            .get(&provider)
            .map_or((0, 0, 0, 0, None), |state| {
                let daily_used = if state.daily_day == today {
                    state.daily_rounds_used
                } else {
                    0
                };
                let backoff_remaining = state
                    .backoff_until_ms
                    .filter(|until| now_ms < *until)
                    .map(|until| Duration::from_millis(until - now_ms));
                (
                    state.in_flight,
                    daily_used,
                    state.rounds_since_checkpoint,
                    state.consecutive_429s,
                    backoff_remaining,
                )
            });

        RateGuardSnapshot {
            provider,
            paused: effective_paused,
            pause_reason: effective_reason,
            in_flight,
            concurrency_limit: limits.concurrency,
            daily_rounds_used,
            daily_round_budget: limits.daily_round_budget,
            rounds_since_checkpoint,
            human_checkpoint_every: limits.human_checkpoint_every,
            consecutive_429s,
            backoff_remaining,
            idle_for: Duration::from_millis(idle_ms),
        }
    }
}

impl Default for RateGuard {
    fn default() -> Self {
        Self::new()
    }
}

/// Approved launch authorization produced exclusively by [`ComplianceGuard::authorize_launch`].
///
/// Marked `#[non_exhaustive]` so external crates cannot fabricate an [`ApprovedLaunch`]
/// without passing through [`ComplianceGuard`].
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct ApprovedLaunch {
    /// Verified official binary and version metadata.
    pub binary: VerifiedBinary,
    /// Policy decision (`Allowed` or `AllowedWithRateLimit`).
    pub decision: PolicyDecision,
    /// Effective per-provider Rate Guard limits.
    pub rate_limits: ProviderRateConfig,
}

/// Non-optional Safe Mode Compliance Guard.
///
/// Cannot be disabled or bypassed. Owns the [`PolicyTable`], [`BinaryVerifier`],
/// and [`RateGuard`].
#[derive(Debug)]
pub struct ComplianceGuard {
    policies: PolicyTable,
    verifier: Arc<dyn BinaryVerifier>,
    rate_guard: Arc<RateGuard>,
}

impl ComplianceGuard {
    /// Builds a [`ComplianceGuard`] loading `~/.config/vimrs/policies.toml` if present,
    /// or falling back to the bundled default policy table.
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError`] if the policy table cannot be parsed or fails validation.
    pub fn load_default() -> Result<Self, AgentsError> {
        let policies = PolicyTable::load_default()?;
        Ok(Self::with_components(
            policies,
            Arc::new(OsBinaryVerifier),
            Arc::new(RateGuard::new()),
        ))
    }

    /// Builds a [`ComplianceGuard`] from an explicit [`PolicyTable`] using the production
    /// [`OsBinaryVerifier`] and [`SystemClock`].
    #[must_use]
    pub fn new(policies: PolicyTable) -> Self {
        Self::with_components(
            policies,
            Arc::new(OsBinaryVerifier),
            Arc::new(RateGuard::new()),
        )
    }

    /// Builds a [`ComplianceGuard`] with injectable [`BinaryVerifier`] and [`RateGuard`]
    /// (useful for deterministic testing while still enforcing every guard rule).
    #[must_use]
    pub fn with_components(
        policies: PolicyTable,
        verifier: Arc<dyn BinaryVerifier>,
        rate_guard: Arc<RateGuard>,
    ) -> Self {
        Self {
            policies,
            verifier,
            rate_guard,
        }
    }

    /// Returns the active [`PolicyTable`].
    #[must_use]
    pub const fn policies(&self) -> &PolicyTable {
        &self.policies
    }

    /// Returns a shared handle to the mandatory [`RateGuard`].
    #[must_use]
    pub fn rate_guard(&self) -> Arc<RateGuard> {
        Arc::clone(&self.rate_guard)
    }

    /// Evaluates the compliance policy for `(provider, auth)` without spawning anything
    /// (suitable for UI badges and disabled-option tooltips).
    #[must_use]
    pub fn evaluate_policy(&self, provider: OfficialProvider, auth: AuthMode) -> PolicyDecision {
        self.policies.evaluate(provider, auth)
    }

    /// Returns the official interactive terminal login command for `provider` ("Connect account").
    #[must_use]
    pub const fn connect_account_command(&self, provider: OfficialProvider) -> LoginCommand {
        provider.login_command()
    }

    /// Performs the complete mandatory Safe Mode pre-launch audit on `spec`:
    /// 1. Official binary allowlist & path safety check.
    /// 2. Credential/cookie/OAuth & HTTP header/User-Agent spoofing rejection.
    /// 3. Provider + auth policy table evaluation (`policies.toml`).
    /// 4. Executable path resolution + `<binary> --version` verification.
    ///
    /// # Errors
    ///
    /// Returns [`ComplianceError`] if ANY guard rule rejects `spec`.
    pub async fn authorize_launch(
        &self,
        spec: &AgentSpec,
    ) -> Result<ApprovedLaunch, ComplianceError> {
        // 1. Official binary allowlist & provider consistency.
        let provider = verify_command_name(&spec.command, spec.provider)?;

        // 2. Reject OAuth/cookie/credential handling and header/User-Agent spoofing.
        validate_no_credential_access_or_spoofing(spec.auth, &spec.args, &spec.env)?;

        // 3. Evaluate declarative provider compliance policy.
        let decision = self.policies.evaluate(provider, spec.auth);
        let rate_limits = match &decision {
            PolicyDecision::Allowed { rate_limits, .. }
            | PolicyDecision::AllowedWithRateLimit { rate_limits, .. } => rate_limits.clone(),
            PolicyDecision::BlockedInOrchestration {
                provider,
                auth,
                reason,
                alternatives,
            } => {
                return Err(ComplianceError::BlockedInOrchestration {
                    provider: *provider,
                    auth: *auth,
                    reason: reason.clone(),
                    alternatives: alternatives.clone(),
                });
            }
            PolicyDecision::Blocked {
                provider,
                auth,
                reason,
                alternatives,
            } => {
                return Err(ComplianceError::PolicyBlocked {
                    provider: *provider,
                    auth: *auth,
                    reason: reason.clone(),
                    alternatives: alternatives.clone(),
                });
            }
        };

        // 4. Verify executable path + `<binary> --version`.
        let binary = self.verifier.verify(&spec.command, provider).await?;

        Ok(ApprovedLaunch {
            binary,
            decision,
            rate_limits,
        })
    }
}

/// Checks whether a protocol error message indicates an upstream HTTP 429 / rate-limit hit.
#[must_use]
pub fn looks_like_rate_limit_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("429")
        || lower.contains("rate limit")
        || lower.contains("rate_limit")
        || lower.contains("too many requests")
        || lower.contains("quota exceeded")
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    #[derive(Debug)]
    struct ManualClock {
        ms: AtomicU64,
        day: AtomicU64,
    }

    impl ManualClock {
        fn new(start_ms: u64, start_day: u64) -> Self {
            Self {
                ms: AtomicU64::new(start_ms),
                day: AtomicU64::new(start_day),
            }
        }

        fn advance_ms(&self, delta: u64) {
            self.ms.fetch_add(delta, Ordering::SeqCst);
        }

        fn advance_days(&self, days: u64) {
            self.day.fetch_add(days, Ordering::SeqCst);
        }
    }

    impl Clock for ManualClock {
        fn monotonic_ms(&self) -> u64 {
            self.ms.load(Ordering::SeqCst)
        }

        fn utc_day(&self) -> u64 {
            self.day.load(Ordering::SeqCst)
        }
    }

    #[derive(Debug)]
    struct StubVerifier {
        should_succeed: bool,
    }

    impl BinaryVerifier for StubVerifier {
        fn verify<'a>(
            &'a self,
            command: &'a str,
            provider: OfficialProvider,
        ) -> BoxFuture<'a, Result<VerifiedBinary, ComplianceError>> {
            Box::pin(async move {
                if self.should_succeed {
                    Ok(VerifiedBinary {
                        provider,
                        resolved_path: PathBuf::from(format!(
                            "/usr/local/bin/{}",
                            provider.binary_name()
                        )),
                        version_output: format!("{} 1.0.0", provider.binary_name()),
                    })
                } else {
                    Err(ComplianceError::VersionCheckFailed {
                        path: PathBuf::from(command),
                        reason: "stub --version failed".to_string(),
                    })
                }
            })
        }
    }

    fn sample_spec(command: &str, provider: Option<OfficialProvider>, auth: AuthMode) -> AgentSpec {
        AgentSpec {
            name: "agent".to_string(),
            provider,
            auth,
            command: command.to_string(),
            args: Vec::new(),
            env: BTreeMap::new(),
            color: "#38BDF8".to_string(),
        }
    }

    #[test]
    fn bundled_policies_toml_parses_and_enforces_all_provider_rules() {
        let table = PolicyTable::bundled_default().expect("bundled policies.toml must be valid");

        // codex + chatgpt = allowed
        assert!(matches!(
            table.evaluate(OfficialProvider::Codex, AuthMode::ChatGpt),
            PolicyDecision::Allowed { .. }
        ));

        // agy + google = allowed_with_rate_limit
        match table.evaluate(OfficialProvider::Agy, AuthMode::Google) {
            PolicyDecision::AllowedWithRateLimit { rate_limits, .. } => {
                assert!(rate_limits.min_interval >= Duration::from_secs(3));
                assert_eq!(rate_limits.concurrency, 1);
            }
            other => panic!("expected AllowedWithRateLimit for agy+google, got {other:?}"),
        }

        // claude + subscription = blocked_in_orchestration (offers api_key, terminal_only)
        match table.evaluate(OfficialProvider::Claude, AuthMode::Subscription) {
            PolicyDecision::BlockedInOrchestration { alternatives, .. } => {
                assert!(alternatives.contains(&AuthMode::ApiKey));
                assert!(alternatives.contains(&AuthMode::TerminalOnly));
            }
            other => {
                panic!("expected BlockedInOrchestration for claude+subscription, got {other:?}")
            }
        }

        // claude + api_key = allowed
        assert!(matches!(
            table.evaluate(OfficialProvider::Claude, AuthMode::ApiKey),
            PolicyDecision::Allowed { .. }
        ));

        // opencode + claude_subscription = blocked
        assert!(matches!(
            table.evaluate(OfficialProvider::OpenCode, AuthMode::ClaudeSubscription),
            PolicyDecision::Blocked { .. }
        ));

        // opencode + other = allowed
        assert!(matches!(
            table.evaluate(OfficialProvider::OpenCode, AuthMode::Other),
            PolicyDecision::Allowed { .. }
        ));

        // Unlisted combination defaults to Blocked (default-deny).
        assert!(matches!(
            table.evaluate(OfficialProvider::Agy, AuthMode::Subscription),
            PolicyDecision::Blocked { .. }
        ));
    }

    #[test]
    fn policies_toml_rejects_attempts_to_disable_guard_bounds() {
        let bad_idle = r#"
schema_version = 1
[rate_guard]
idle_auto_pause_secs = 999999
"#;
        assert!(PolicyTable::from_toml(bad_idle).is_err());

        let zero_concurrency = r#"
schema_version = 1
[rate_guard]
default_concurrency = 0
"#;
        assert!(PolicyTable::from_toml(zero_concurrency).is_err());

        let zero_checkpoint = r#"
schema_version = 1
[rate_guard]
human_checkpoint_every = 0
"#;
        assert!(PolicyTable::from_toml(zero_checkpoint).is_err());
    }

    #[test]
    fn official_binary_allowlist_accepts_only_official_names() {
        assert_eq!(
            verify_command_name("agy", None).ok(),
            Some(OfficialProvider::Agy)
        );
        assert_eq!(
            verify_command_name("/usr/local/bin/codex", Some(OfficialProvider::Codex)).ok(),
            Some(OfficialProvider::Codex)
        );
        assert_eq!(
            verify_command_name("claude.exe", Some(OfficialProvider::Claude)).ok(),
            Some(OfficialProvider::Claude)
        );
        assert_eq!(
            verify_command_name("opencode", None).ok(),
            Some(OfficialProvider::OpenCode)
        );

        // Unofficial binaries, wrappers, shells, mock binaries must be rejected.
        for bad in [
            "bash",
            "sh",
            "python3",
            "curl",
            "mock_acp_agent",
            "/tmp/fake-claude",
            "claude-wrapper",
        ] {
            assert!(
                matches!(
                    verify_command_name(bad, None),
                    Err(ComplianceError::UnofficialBinary { .. })
                ),
                "expected UnofficialBinary for '{bad}'"
            );
        }

        // Shell injection & path traversal must be rejected.
        for unsafe_cmd in ["codex; rm -rf /", "codex --flag", "../codex", " ", ""] {
            assert!(
                matches!(
                    verify_command_name(unsafe_cmd, None),
                    Err(ComplianceError::UnsafeCommandPath { .. })
                ),
                "expected UnsafeCommandPath for '{unsafe_cmd}'"
            );
        }

        // Provider mismatch must be rejected.
        assert!(matches!(
            verify_command_name("opencode", Some(OfficialProvider::Codex)),
            Err(ComplianceError::ProviderBinaryMismatch { .. })
        ));
    }

    #[tokio::test]
    async fn os_binary_verifier_runs_real_version_check_and_rejects_failing_binary() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let dir = tempfile::tempdir().expect("tempdir");

            // Good official-named script that answers --version cleanly.
            let good_path = dir.path().join("codex");
            std::fs::write(&good_path, "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'codex 0.42.0'; exit 0; fi\nexit 1\n")
                .expect("write script");
            std::fs::set_permissions(&good_path, std::fs::Permissions::from_mode(0o755))
                .expect("chmod");

            let verifier = OsBinaryVerifier;
            let verified = verifier
                .verify(
                    good_path.to_str().expect("utf8 path"),
                    OfficialProvider::Codex,
                )
                .await
                .expect("valid --version binary should pass");
            assert_eq!(verified.provider, OfficialProvider::Codex);
            assert_eq!(verified.version_output, "codex 0.42.0");

            // Bad script that fails --version.
            let bad_path = dir.path().join("agy");
            std::fs::write(&bad_path, "#!/bin/sh\nexit 1\n").expect("write failing script");
            std::fs::set_permissions(&bad_path, std::fs::Permissions::from_mode(0o755))
                .expect("chmod");

            let err = verifier
                .verify(bad_path.to_str().expect("utf8 path"), OfficialProvider::Agy)
                .await
                .expect_err("failing --version must be rejected");
            assert!(matches!(err, ComplianceError::VersionCheckFailed { .. }));
        }
    }

    #[test]
    fn credential_exfiltration_and_header_spoofing_are_rejected() {
        // OAuth / cookie / session token env vars rejected.
        for key in [
            "CLAUDE_CODE_OAUTH_TOKEN",
            "CHATGPT_COOKIE",
            "AUTH_SESSION_TOKEN",
            "GOOGLE_REFRESH_TOKEN",
            "MY_CREDENTIALS_FILE",
        ] {
            let mut env = BTreeMap::new();
            env.insert(key.to_string(), "value".to_string());
            let err = validate_no_credential_access_or_spoofing(AuthMode::ApiKey, &[], &env)
                .expect_err("forbidden credential env must be rejected");
            assert!(
                matches!(err, ComplianceError::ForbiddenCredentialAccess { .. }),
                "expected ForbiddenCredentialAccess for {key}, got {err:?}"
            );
        }

        // Credential file path reference in env or args rejected.
        let mut env = BTreeMap::new();
        env.insert(
            "CONFIG_PATH".to_string(),
            "/home/user/.codex/auth.json".to_string(),
        );
        assert!(matches!(
            validate_no_credential_access_or_spoofing(AuthMode::ChatGpt, &[], &env),
            Err(ComplianceError::ForbiddenCredentialAccess { .. })
        ));

        let bad_args = vec!["--cookie".to_string(), "session=abc".to_string()];
        assert!(matches!(
            validate_no_credential_access_or_spoofing(
                AuthMode::ChatGpt,
                &bad_args,
                &BTreeMap::new()
            ),
            Err(ComplianceError::ForbiddenCredentialAccess { .. })
        ));

        // User-Agent / HTTP header spoofing env vars and flags rejected.
        let mut spoof_env = BTreeMap::new();
        spoof_env.insert("HTTP_USER_AGENT".to_string(), "FakeBrowser/1.0".to_string());
        assert!(matches!(
            validate_no_credential_access_or_spoofing(AuthMode::Other, &[], &spoof_env),
            Err(ComplianceError::HeaderSpoofingForbidden { .. })
        ));

        for flag in ["--user-agent=Fake", "--header=X-Spoof:1", "-H", "-A"] {
            let args = vec![flag.to_string()];
            assert!(
                matches!(
                    validate_no_credential_access_or_spoofing(
                        AuthMode::Other,
                        &args,
                        &BTreeMap::new()
                    ),
                    Err(ComplianceError::HeaderSpoofingForbidden { .. })
                ),
                "expected HeaderSpoofingForbidden for {flag}"
            );
        }

        // API key env allowed ONLY under api_key / other, rejected under subscription/chatgpt.
        let mut api_env = BTreeMap::new();
        api_env.insert(
            "ANTHROPIC_API_KEY".to_string(),
            "sk-placeholder".to_string(),
        );
        assert!(validate_no_credential_access_or_spoofing(AuthMode::ApiKey, &[], &api_env).is_ok());
        assert!(matches!(
            validate_no_credential_access_or_spoofing(AuthMode::ChatGpt, &[], &api_env),
            Err(ComplianceError::ForbiddenCredentialAccess { .. })
        ));
    }

    #[test]
    fn connect_account_returns_official_cli_login_commands_only() {
        let guard = ComplianceGuard::new(PolicyTable::bundled_default().expect("policies"));
        assert_eq!(
            guard
                .connect_account_command(OfficialProvider::Codex)
                .command_line(),
            "codex login"
        );
        assert_eq!(
            guard
                .connect_account_command(OfficialProvider::Agy)
                .command_line(),
            "agy login"
        );
        assert_eq!(
            guard
                .connect_account_command(OfficialProvider::Claude)
                .command_line(),
            "claude login"
        );
        assert_eq!(
            guard
                .connect_account_command(OfficialProvider::OpenCode)
                .command_line(),
            "opencode auth login"
        );
    }

    #[test]
    fn redaction_never_leaks_tokens_or_api_keys() {
        let mut env = BTreeMap::new();
        env.insert(
            "ANTHROPIC_API_KEY".to_string(),
            "sk-ant-secret1234567890".to_string(),
        );
        env.insert("RUST_LOG".to_string(), "info".to_string());
        let redacted = redacted_env_map(&env);
        assert_eq!(
            redacted.get("ANTHROPIC_API_KEY").map(String::as_str),
            Some("[REDACTED]")
        );
        assert_eq!(redacted.get("RUST_LOG").map(String::as_str), Some("info"));

        let text = "error: Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.secret.sig failed with sk-ant-api03-abcdefghijklmnop";
        let scrubbed = redact_sensitive_text(text);
        assert!(!scrubbed.contains("eyJhbGci"));
        assert!(!scrubbed.contains("sk-ant-api03"));
        assert!(scrubbed.contains("[REDACTED]"));

        // Multi-line markdown / code-block formatting and indentation must be preserved verbatim.
        let multiline = concat!(
            "Here is the snippet:\n",
            "\n",
            "```rust\n",
            "fn connect() {\n",
            "    let key = \"sk_live_51H7xYz1234567890abcdef\";\n",
            "    let tok = \"token=super_secret_token_99\";\n",
            "}\n",
            "```\n",
        );
        let scrubbed_multi = redact_sensitive_text(multiline);
        assert_eq!(scrubbed_multi.lines().count(), multiline.lines().count());
        assert!(scrubbed_multi.starts_with("Here is the snippet:\n\n```rust\n"));
        assert!(scrubbed_multi.contains("    let key = \"[REDACTED:API_KEY]\";\n"));
        assert!(scrubbed_multi.contains("    let tok = \"token=[REDACTED:TOKEN]\";\n"));
        assert!(!scrubbed_multi.contains("sk_live_51H7xYz1234567890abcdef"));
        assert!(!scrubbed_multi.contains("super_secret_token_99"));
        assert!(scrubbed_multi.ends_with("}\n```\n"));
    }

    #[tokio::test]
    async fn authorize_launch_enforces_policy_and_version_check() {
        let policies = PolicyTable::bundled_default().expect("policies");
        let guard = ComplianceGuard::with_components(
            policies.clone(),
            Arc::new(StubVerifier {
                should_succeed: true,
            }),
            Arc::new(RateGuard::new()),
        );

        // Allowed: codex + chatgpt
        let ok = guard
            .authorize_launch(&sample_spec(
                "codex",
                Some(OfficialProvider::Codex),
                AuthMode::ChatGpt,
            ))
            .await
            .expect("codex+chatgpt should be authorized");
        assert_eq!(ok.binary.provider, OfficialProvider::Codex);

        // Blocked in orchestration: claude + subscription
        let blocked = guard
            .authorize_launch(&sample_spec(
                "claude",
                Some(OfficialProvider::Claude),
                AuthMode::Subscription,
            ))
            .await
            .expect_err("claude+subscription must be blocked");
        assert!(matches!(
            blocked,
            ComplianceError::BlockedInOrchestration { ref alternatives, .. }
                if alternatives.contains(&AuthMode::ApiKey)
                    && alternatives.contains(&AuthMode::TerminalOnly)
        ));

        // Blocked: opencode + claude_subscription
        let blocked_oc = guard
            .authorize_launch(&sample_spec(
                "opencode",
                Some(OfficialProvider::OpenCode),
                AuthMode::ClaudeSubscription,
            ))
            .await
            .expect_err("opencode+claude_subscription must be blocked");
        assert!(matches!(blocked_oc, ComplianceError::PolicyBlocked { .. }));

        // Version check failure blocks even allowed provider+auth.
        let failing_guard = ComplianceGuard::with_components(
            policies,
            Arc::new(StubVerifier {
                should_succeed: false,
            }),
            Arc::new(RateGuard::new()),
        );
        let version_err = failing_guard
            .authorize_launch(&sample_spec(
                "codex",
                Some(OfficialProvider::Codex),
                AuthMode::ChatGpt,
            ))
            .await
            .expect_err("version check failure must block launch");
        assert!(matches!(
            version_err,
            ComplianceError::VersionCheckFailed { .. }
        ));
    }

    #[test]
    fn rate_guard_enforces_concurrency_min_interval_and_raii_release() {
        let clock = Arc::new(ManualClock::new(10_000, 100));
        let rg = RateGuard::with_clock(Arc::clone(&clock) as Arc<dyn Clock>);
        let limits = ProviderRateConfig {
            concurrency: 1,
            min_interval: Duration::from_millis(2000),
            backoff_base: Duration::from_millis(1000),
            backoff_max: Duration::from_millis(16_000),
            daily_round_budget: 50,
            human_checkpoint_every: 10,
            idle_auto_pause: Duration::from_secs(1800),
        };

        // First request succeeds and holds the sole concurrency slot.
        let permit = rg
            .try_acquire(OfficialProvider::Codex, &limits)
            .expect("first permit");

        // Second concurrent request is blocked by concurrency cap (default 1).
        assert!(matches!(
            rg.try_acquire(OfficialProvider::Codex, &limits),
            Err(RateGuardBlock::ConcurrencyLimitReached {
                in_flight: 1,
                limit: 1,
                ..
            })
        ));

        // Another provider has an independent concurrency slot.
        let _other_permit = rg
            .try_acquire(OfficialProvider::Agy, &limits)
            .expect("different provider should have independent concurrency");

        // Releasing permit frees concurrency, but min_interval still applies.
        drop(permit);
        clock.advance_ms(500);
        assert!(matches!(
            rg.try_acquire(OfficialProvider::Codex, &limits),
            Err(RateGuardBlock::MinIntervalNotElapsed { wait_for, .. })
                if wait_for == Duration::from_millis(1500)
        ));

        // Advancing past min_interval permits the next request.
        clock.advance_ms(1500);
        let _permit2 = rg
            .try_acquire(OfficialProvider::Codex, &limits)
            .expect("second request allowed after min_interval");
    }

    #[test]
    fn rate_guard_exponential_backoff_on_429_never_retry_storms() {
        let clock = Arc::new(ManualClock::new(0, 100));
        let rg = RateGuard::with_clock(Arc::clone(&clock) as Arc<dyn Clock>);
        let limits = ProviderRateConfig {
            concurrency: 1,
            min_interval: Duration::from_millis(0),
            backoff_base: Duration::from_millis(2000),
            backoff_max: Duration::from_millis(10_000),
            daily_round_budget: 50,
            human_checkpoint_every: 20,
            idle_auto_pause: Duration::from_secs(1800),
        };

        // 1st 429 -> 2s, 2nd -> 4s, 3rd -> 8s, 4th -> capped at 10s.
        assert_eq!(
            rg.record_rate_limited(OfficialProvider::Agy, &limits),
            Duration::from_millis(2000)
        );
        assert!(matches!(
            rg.try_acquire(OfficialProvider::Agy, &limits),
            Err(RateGuardBlock::BackoffActive {
                consecutive_429s: 1,
                ..
            })
        ));

        assert_eq!(
            rg.record_rate_limited(OfficialProvider::Agy, &limits),
            Duration::from_millis(4000)
        );
        assert_eq!(
            rg.record_rate_limited(OfficialProvider::Agy, &limits),
            Duration::from_millis(8000)
        );
        assert_eq!(
            rg.record_rate_limited(OfficialProvider::Agy, &limits),
            Duration::from_millis(10_000)
        );

        // Still blocked before 10s elapses.
        clock.advance_ms(9_999);
        assert!(matches!(
            rg.try_acquire(OfficialProvider::Agy, &limits),
            Err(RateGuardBlock::BackoffActive {
                consecutive_429s: 4,
                ..
            })
        ));

        // Allowed once backoff window expires, and success resets streak to 0.
        clock.advance_ms(1);
        let _permit = rg
            .try_acquire(OfficialProvider::Agy, &limits)
            .expect("allowed after backoff window");
        rg.record_success(OfficialProvider::Agy);
        assert_eq!(
            rg.record_rate_limited(OfficialProvider::Agy, &limits),
            Duration::from_millis(2000)
        );
    }

    #[test]
    fn rate_guard_enforces_daily_budget_with_utc_rollover_and_human_checkpoint() {
        let clock = Arc::new(ManualClock::new(0, 20_000));
        let rg = RateGuard::with_clock(Arc::clone(&clock) as Arc<dyn Clock>);
        let limits = ProviderRateConfig {
            concurrency: 1,
            min_interval: Duration::from_millis(0),
            backoff_base: Duration::from_millis(1000),
            backoff_max: Duration::from_millis(10_000),
            daily_round_budget: 3,
            human_checkpoint_every: 2,
            idle_auto_pause: Duration::from_secs(1800),
        };

        // Rounds 1 and 2 succeed.
        drop(
            rg.try_acquire(OfficialProvider::OpenCode, &limits)
                .expect("round 1"),
        );
        drop(
            rg.try_acquire(OfficialProvider::OpenCode, &limits)
                .expect("round 2"),
        );

        // Round 3 blocked by human checkpoint (every 2 rounds).
        assert!(matches!(
            rg.try_acquire(OfficialProvider::OpenCode, &limits),
            Err(RateGuardBlock::HumanCheckpointRequired {
                rounds_completed: 2,
                checkpoint_every: 2,
                ..
            })
        ));

        // Human approves checkpoint -> round 3 succeeds.
        rg.approve_checkpoint(OfficialProvider::OpenCode);
        drop(
            rg.try_acquire(OfficialProvider::OpenCode, &limits)
                .expect("round 3"),
        );

        // Round 4 blocked by daily round budget (3/3).
        assert!(matches!(
            rg.try_acquire(OfficialProvider::OpenCode, &limits),
            Err(RateGuardBlock::DailyBudgetExhausted {
                used: 3,
                limit: 3,
                ..
            })
        ));

        // Next UTC day resets daily round budget!
        clock.advance_days(1);
        rg.approve_checkpoint(OfficialProvider::OpenCode);
        drop(
            rg.try_acquire(OfficialProvider::OpenCode, &limits)
                .expect("daily budget resets on next UTC day"),
        );
    }

    #[test]
    fn rate_guard_auto_pauses_after_30_minutes_without_user_interaction() {
        let clock = Arc::new(ManualClock::new(0, 20_000));
        let rg = RateGuard::with_clock(Arc::clone(&clock) as Arc<dyn Clock>);
        let limits = ProviderRateConfig {
            concurrency: 1,
            min_interval: Duration::from_millis(0),
            backoff_base: Duration::from_millis(1000),
            backoff_max: Duration::from_millis(10_000),
            daily_round_budget: 100,
            human_checkpoint_every: 50,
            idle_auto_pause: Duration::from_secs(1800), // 30 minutes
        };

        // 29m59s idle is still active.
        clock.advance_ms(1_799_000);
        drop(
            rg.try_acquire(OfficialProvider::Codex, &limits)
                .expect("still under 30m"),
        );

        // User interaction resets the idle clock.
        rg.record_user_interaction();
        clock.advance_ms(1_799_000);
        drop(
            rg.try_acquire(OfficialProvider::Codex, &limits)
                .expect("still under 30m after interaction"),
        );

        // Crossing 30 minutes without user interaction triggers IdleAutoPaused.
        clock.advance_ms(1_000);
        assert!(matches!(
            rg.try_acquire(OfficialProvider::Codex, &limits),
            Err(RateGuardBlock::IdleAutoPaused { timeout, .. })
                if timeout == Duration::from_secs(1800)
        ));

        // Snapshot reports auto-paused state.
        let snap = rg.snapshot(OfficialProvider::Codex, &limits);
        assert!(snap.paused);
        assert_eq!(snap.pause_reason, Some(PauseReason::IdleAutoPause));

        // Manual resume clears pause and refreshes user activity.
        rg.resume();
        drop(
            rg.try_acquire(OfficialProvider::Codex, &limits)
                .expect("resumed cleanly"),
        );

        // Manual pause blocks until resumed.
        rg.pause();
        assert!(matches!(
            rg.try_acquire(OfficialProvider::Codex, &limits),
            Err(RateGuardBlock::Paused)
        ));
    }
}
