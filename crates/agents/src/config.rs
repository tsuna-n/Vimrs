//! Configuration loader for `~/.config/vimrs/agents.toml`.
//!
//! Zero dependency on `egui`. Colors are stored and validated as `#RRGGBB` hex strings.

use std::collections::{BTreeMap, HashSet};
use std::ffi::OsStr;
use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::compliance::{redacted_env_map, AuthMode, OfficialProvider};
use crate::error::AgentsError;

/// Default badge color used when an agent entry omits `color`.
pub const DEFAULT_AGENT_COLOR: &str = "#38BDF8";

/// Single agent definition loaded from `[[agents]]` in `~/.config/vimrs/agents.toml`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "RawAgentSpec")]
pub struct AgentSpec {
    /// Unique human-readable agent name used for routing and display (e.g. `"codex"`).
    pub name: String,
    /// Optional explicit official provider. When omitted, inferred from `command`.
    pub provider: Option<OfficialProvider>,
    /// Authentication mode evaluated against `policies.toml`.
    pub auth: AuthMode,
    /// Executable name or path (must pass Compliance Guard official allowlist).
    pub command: String,
    /// CLI arguments passed to the agent subprocess.
    pub args: Vec<String>,
    /// Environment variables passed to the agent subprocess (redacted in `Debug`).
    pub env: BTreeMap<String, String>,
    /// Display color in `#RRGGBB` hex format (toolkit-agnostic, no `egui` types).
    pub color: String,
}

/// Custom `Debug` implementation that ALWAYS redacts sensitive environment variables
/// so secrets/tokens are never accidentally written to logs or crash dumps.
impl fmt::Debug for AgentSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AgentSpec")
            .field("name", &self.name)
            .field("provider", &self.provider)
            .field("auth", &self.auth)
            .field("command", &self.command)
            .field("args", &self.args)
            .field("env", &redacted_env_map(&self.env))
            .field("color", &self.color)
            .finish()
    }
}

#[derive(Deserialize)]
struct RawAgentSpec {
    name: String,
    #[serde(default)]
    provider: Option<OfficialProvider>,
    #[serde(default)]
    auth: Option<AuthMode>,
    command: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default = "default_color")]
    color: String,
}

fn default_color() -> String {
    DEFAULT_AGENT_COLOR.to_string()
}

impl From<RawAgentSpec> for AgentSpec {
    fn from(raw: RawAgentSpec) -> Self {
        let inferred_provider = raw.provider.or_else(|| {
            Path::new(&raw.command)
                .file_name()
                .and_then(|s| s.to_str())
                .and_then(OfficialProvider::from_binary_name)
        });
        let auth = raw.auth.unwrap_or(match inferred_provider {
            Some(OfficialProvider::Codex) => AuthMode::ChatGpt,
            Some(OfficialProvider::Agy) => AuthMode::Google,
            // Safe-by-default: Claude defaults to `subscription` (which Safe Mode blocks in
            // orchestration until the user explicitly configures `api_key`).
            Some(OfficialProvider::Claude) => AuthMode::Subscription,
            Some(OfficialProvider::OpenCode) | None => AuthMode::Other,
        });

        Self {
            name: raw.name,
            provider: raw.provider,
            auth,
            command: raw.command,
            args: raw.args,
            env: raw.env,
            color: raw.color,
        }
    }
}

impl AgentSpec {
    /// Returns the explicit or binary-inferred [`OfficialProvider`], if recognized.
    #[must_use]
    pub fn inferred_provider(&self) -> Option<OfficialProvider> {
        self.provider.or_else(|| {
            Path::new(&self.command)
                .file_name()
                .and_then(|s| s.to_str())
                .and_then(OfficialProvider::from_binary_name)
        })
    }

    /// Returns the effective CLI arguments passed when launching this agent.
    ///
    /// If `self.args` is non-empty, returns it verbatim; otherwise falls back to
    /// [`OfficialProvider::default_acp_args`] so empty-args configs connect to ACP cleanly.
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

    /// Validates static configuration fields (non-empty name, valid `#RRGGBB` color).
    ///
    /// Note: Compliance checks (official binary allowlist, policy table, `--version`,
    /// credential/spoofing guards) are enforced separately by
    /// [`crate::compliance::ComplianceGuard::authorize_launch`].
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError::Config`] if `name`, `command`, or `color` is invalid.
    pub fn validate_syntax(&self) -> Result<(), AgentsError> {
        if self.name.trim().is_empty() {
            return Err(AgentsError::Config(
                "agent name must not be empty".to_string(),
            ));
        }
        if self.command.trim().is_empty() {
            return Err(AgentsError::Config(format!(
                "agent '{}' command must not be empty",
                self.name
            )));
        }
        if !is_valid_hex_color(&self.color) {
            return Err(AgentsError::Config(format!(
                "agent '{}' has invalid color '{}': expected '#RRGGBB'",
                self.name, self.color
            )));
        }
        Ok(())
    }
}

/// Top-level `~/.config/vimrs/agents.toml` configuration.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentsConfig {
    /// Configured ACP agents.
    pub agents: Vec<AgentSpec>,
}

impl AgentsConfig {
    /// Returns the default platform path for `agents.toml` (`~/.config/vimrs/agents.toml`).
    #[must_use]
    pub fn default_path() -> Option<PathBuf> {
        vimrs_config_dir().map(|dir| dir.join("agents.toml"))
    }

    /// Loads `~/.config/vimrs/agents.toml` if present, returning an empty [`AgentsConfig`]
    /// if the file does not exist yet.
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError`] if the file exists but cannot be read, parsed, or validated.
    pub fn load_default() -> Result<Self, AgentsError> {
        let Some(path) = Self::default_path() else {
            return Ok(Self::default());
        };
        if !path.exists() {
            return Ok(Self::default());
        }
        Self::load_from_path(&path)
    }

    /// Loads and validates [`AgentsConfig`] from an explicit TOML file path.
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError::Io`], [`AgentsError::Toml`], or [`AgentsError::Config`].
    pub fn load_from_path(path: &Path) -> Result<Self, AgentsError> {
        let contents = std::fs::read_to_string(path)?;
        Self::from_toml(&contents)
    }

    /// Parses and validates [`AgentsConfig`] directly from a TOML string.
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError::Toml`] or [`AgentsError::Config`].
    pub fn from_toml(toml_str: &str) -> Result<Self, AgentsError> {
        let cfg: Self = toml::from_str(toml_str)?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Validates all entries and checks for duplicate agent names.
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError::Config`] on invalid entries or duplicate names.
    pub fn validate(&self) -> Result<(), AgentsError> {
        let mut seen = HashSet::new();
        for agent in &self.agents {
            agent.validate_syntax()?;
            let key = agent.name.to_ascii_lowercase();
            if !seen.insert(key) {
                return Err(AgentsError::Config(format!(
                    "duplicate agent name '{}' in agents.toml",
                    agent.name
                )));
            }
        }
        Ok(())
    }

    /// Finds an agent specification by case-insensitive name.
    #[must_use]
    pub fn find_by_name(&self, name: &str) -> Option<&AgentSpec> {
        self.agents
            .iter()
            .find(|a| a.name.eq_ignore_ascii_case(name))
    }
}

/// Validates a 6-digit hex color string (`#RRGGBB`).
#[must_use]
pub fn is_valid_hex_color(value: &str) -> bool {
    let Some(hex) = value.strip_prefix('#') else {
        return false;
    };
    hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Resolves the platform Vimrs configuration directory (`~/.config/vimrs` on Unix,
/// `%APPDATA%\vimrs` on Windows), matching `crates/config`.
#[must_use]
pub fn vimrs_config_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let appdata = std::env::var_os("APPDATA");
        let userprofile = std::env::var_os("USERPROFILE");
        windows_config_dir(appdata.as_deref(), userprofile.as_deref())
    }
    #[cfg(not(windows))]
    {
        let xdg = std::env::var_os("XDG_CONFIG_HOME");
        let home = std::env::var_os("HOME");
        unix_config_dir(xdg.as_deref(), home.as_deref())
    }
}

#[cfg(not(windows))]
fn unix_config_dir(xdg: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
    if let Some(dir) = xdg.filter(|d| !d.is_empty()) {
        return Some(PathBuf::from(dir).join("vimrs"));
    }
    home.filter(|h| !h.is_empty())
        .map(|h| PathBuf::from(h).join(".config").join("vimrs"))
}

#[cfg(windows)]
fn windows_config_dir(appdata: Option<&OsStr>, userprofile: Option<&OsStr>) -> Option<PathBuf> {
    if let Some(dir) = appdata.filter(|d| !d.is_empty()) {
        return Some(PathBuf::from(dir).join("vimrs"));
    }
    userprofile.filter(|h| !h.is_empty()).map(|h| {
        PathBuf::from(h)
            .join("AppData")
            .join("Roaming")
            .join("vimrs")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_agents_toml_with_minimal_and_full_fields() {
        let toml = r##"
[[agents]]
name = "codex"
command = "codex"
args = ["--acp"]
color = "#10B981"

[agents.env]
RUST_LOG = "warn"

[[agents]]
name = "claude-api"
provider = "claude"
auth = "api_key"
command = "/usr/local/bin/claude"
args = ["acp"]
color = "#F59E0B"

[agents.env]
ANTHROPIC_API_KEY = "sk-ant-super-secret-value-123456"

[[agents]]
name = "agy"
command = "agy"
color = "#6366F1"
"##;

        let cfg = AgentsConfig::from_toml(toml).expect("valid agents.toml");
        assert_eq!(cfg.agents.len(), 3);

        let codex = cfg.find_by_name("codex").expect("codex present");
        assert_eq!(codex.auth, AuthMode::ChatGpt);
        assert_eq!(codex.args, vec!["--acp"]);
        assert_eq!(codex.color, "#10B981");

        let claude = cfg
            .find_by_name("CLAUDE-API")
            .expect("case-insensitive lookup");
        assert_eq!(claude.provider, Some(OfficialProvider::Claude));
        assert_eq!(claude.auth, AuthMode::ApiKey);

        // Debug representation MUST redact sensitive env keys.
        let debug_str = format!("{claude:?}");
        assert!(!debug_str.contains("sk-ant-super-secret-value-123456"));
        assert!(debug_str.contains("[REDACTED]"));

        let agy = cfg.find_by_name("agy").expect("agy present");
        assert_eq!(agy.auth, AuthMode::Google);
        assert!(agy.args.is_empty());
        assert_eq!(agy.effective_args(), vec!["acp"]);
        assert_eq!(codex.effective_args(), vec!["--acp"]);
    }

    #[test]
    fn rejects_invalid_color_and_duplicate_names() {
        let bad_color = r#"
[[agents]]
name = "codex"
command = "codex"
color = "blue"
"#;
        assert!(matches!(
            AgentsConfig::from_toml(bad_color),
            Err(AgentsError::Config(_))
        ));

        let duplicate = r##"
[[agents]]
name = "Codex"
command = "codex"
color = "#10B981"

[[agents]]
name = "codex"
command = "codex"
color = "#38BDF8"
"##;
        assert!(matches!(
            AgentsConfig::from_toml(duplicate),
            Err(AgentsError::Config(_))
        ));
    }

    #[test]
    fn loads_from_disk_via_tempdir() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("agents.toml");
        std::fs::write(
            &path,
            r##"
[[agents]]
name = "opencode"
command = "opencode"
args = ["acp"]
color = "#EC4899"
"##,
        )
        .expect("write agents.toml");

        let cfg = AgentsConfig::load_from_path(&path).expect("load from path");
        assert_eq!(cfg.agents.len(), 1);
        assert_eq!(cfg.agents[0].name, "opencode");
        assert_eq!(cfg.agents[0].auth, AuthMode::Other);
    }
}
