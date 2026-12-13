//! Configuration (`~/.config/vimrs/config.toml`) and color theme loading for Vimrs.
//!
//! Zero dependency on `egui`. Exposes toolkit-agnostic [`Color`] values and [`Theme`]
//! palettes that the UI converts to `egui::Color32`.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]
#![warn(missing_docs)]

pub mod enterprise;
pub mod security;
pub mod theme;
pub mod vscode_theme;

pub use enterprise::{
    interpolate_env_vars, EndpointProfile, EndpointProviderKind, EnterpriseConfig,
    ResolvedRoleEndpoint, RoleModelBinding, TlsConfig, TlsMinVersion,
    DEFAULT_ENDPOINT_TIMEOUT_SECS,
};
pub use security::{RedactionReport, SecretRedactor, SecurityConfig, SecurityPolicy, SensitivePathReason};
pub use theme::{Color, SyntaxPalette, Theme, UiPalette};
pub use vscode_theme::{
    find_installed_theme_by_name, load_vscode_theme_file, scan_extensions_dir, InstalledExtension,
    InstalledThemeEntry,
};

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Project-level configuration file path relative to a workspace root.
pub const PROJECT_CONFIG_RELATIVE_PATH: &str = ".vimrs/config.toml";

static CONFIG_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Errors returned while loading or parsing Vimrs configuration or theme TOML files.
#[derive(Debug, Error)]
pub enum ConfigError {
    /// Failed to read configuration file from disk.
    #[error("failed to read config file: {0}")]
    Io(#[from] std::io::Error),

    /// Invalid TOML syntax or schema mismatch.
    #[error("invalid TOML configuration: {0}")]
    Toml(#[from] toml::de::Error),

    /// Invalid hex color string (expected `#RRGGBB`).
    #[error("invalid color '{0}': expected '#RRGGBB'")]
    InvalidColor(String),

    /// Failed to serialize configuration back to TOML.
    #[error("failed to serialize TOML configuration: {0}")]
    TomlSerialize(#[from] toml::ser::Error),

    /// Enterprise endpoint or role-model validation error.
    #[error("invalid enterprise configuration: {0}")]
    InvalidEnterpriseConfig(String),
}

/// Editable behavioral and display options persisted in `config.toml`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EditorConfig {
    /// Show absolute line numbers in the gutter (`:set number`).
    pub number: bool,
    /// Show relative line numbers in the gutter (`:set relativenumber`).
    pub relativenumber: bool,
    /// Soft-wrap long lines at the viewport width (`:set wrap`).
    pub wrap: bool,
    /// Display width of a horizontal tab (`\t`) in cells.
    pub tabstop: usize,
    /// Insert spaces instead of literal tabs when pressing `<Tab>`.
    pub expandtab: bool,
    /// Minimum visible lines kept above/below cursor while scrolling.
    pub scrolloff: usize,
    /// Highlight the active cursor line (`:set cursorline`).
    pub cursorline: bool,
    /// Case-insensitive search default (`:set ignorecase`).
    pub ignorecase: bool,
    /// Override `ignorecase` when search pattern contains uppercase letters (`:set smartcase`).
    pub smartcase: bool,
    /// Enable Neovim modal editing (`false` = beginner-friendly Standard coding mode).
    pub vim_mode: bool,
    /// Automatically close brackets/quotes and auto-indent on Enter while coding.
    pub auto_pairs: bool,
    /// Automatically close & rename HTML/JSX tags and enable Emmet-lite + Tailwind autocomplete.
    pub auto_tag: bool,
    /// Enable GitHub Copilot inline AI suggestions via local `copilot-language-server`.
    pub copilot_enabled: bool,
    /// Show the symbol/keyword/snippet completion popup while typing (`:set autocomplete`).
    pub autocomplete: bool,
    /// Map Thai (Kedmanee) physical keys to US Vim commands in Normal/Visual/Operator-pending modes.
    pub thai_langmap: bool,
    /// Enable custom `h/u/j/k` movement (`l` = Undo), `<Space>` leader keymaps, `<C-h/u/j/k>`
    /// window focus, `<CR>` next match, `<C-a>` select all, and `<C-z>` insert undo.
    pub hujk_navigation: bool,
    /// Monospace font family name.
    pub font_family: String,
    /// Monospace font size in logical points.
    pub font_size: f32,
    /// Active theme name (defaults to `"classic-dark"`).
    pub theme: String,
    /// Preferred docked AI Team right-drawer width in logical points (default `440.0`).
    pub ai_drawer_width: f32,
    /// Whether the AI Team panel opens docked side-by-side (`true`) or expanded (`false`).
    pub ai_drawer_docked: bool,
    /// Enable inline AI ghost-text previews (Copilot LSP or local CLI fallback).
    pub ai_inline_ghost_text: bool,
    /// Preferred local Safe-Mode CLI provider binary name (`None` = automatic priority).
    pub ai_local_cli_provider: Option<String>,
    /// Show the subtle floating `AI Ctrl+K` chip on multi-line selections.
    pub ai_selection_quick_chip: bool,
    /// Automatically connect offline AI Team members when sending a message.
    pub ai_team_auto_connect: bool,
}

impl Default for EditorConfig {
    fn default() -> Self {
        Self {
            number: true,
            relativenumber: false,
            wrap: false,
            tabstop: 4,
            expandtab: true,
            scrolloff: 3,
            cursorline: true,
            ignorecase: false,
            smartcase: false,
            vim_mode: true,
            auto_pairs: false,
            auto_tag: false,
            copilot_enabled: false,
            autocomplete: true,
            thai_langmap: false,
            hujk_navigation: false,
            font_family: String::from("Monospace"),
            font_size: 14.0,
            theme: String::from("classic-dark"),
            ai_drawer_width: 440.0,
            ai_drawer_docked: true,
            ai_inline_ghost_text: true,
            ai_local_cli_provider: None,
            ai_selection_quick_chip: true,
            ai_team_auto_connect: true,
        }
    }
}

/// Top-level Vimrs configuration combining editor behavior options, active [`Theme`],
/// enterprise [`SecurityConfig`], and custom [`EnterpriseConfig`] endpoints.
#[derive(Clone, Debug, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Editor behavior, gutter, and font settings.
    pub editor: EditorConfig,
    /// Active UI and syntax color theme.
    pub theme: Theme,
    /// Secret file protection, outgoing payload redaction, and shell confirmation guardrails.
    pub security: SecurityConfig,
    /// Enterprise/local LLM endpoint profiles, custom headers, TLS options, and per-role models.
    pub enterprise: EnterpriseConfig,
}

impl Config {
    /// Returns the expected project-level configuration path (`<workspace_root>/.vimrs/config.toml`).
    #[must_use]
    pub fn project_config_path(workspace_root: &Path) -> PathBuf {
        workspace_root.join(PROJECT_CONFIG_RELATIVE_PATH)
    }

    /// Searches upward from `start_dir` for the nearest `.vimrs/config.toml` file (stopping at
    /// filesystem root or after traversing 16 ancestor directories).
    #[must_use]
    pub fn discover_project_config(start_dir: &Path) -> Option<PathBuf> {
        let mut cur = Some(start_dir);
        for _ in 0..16 {
            let dir = cur?;
            let candidate = Self::project_config_path(dir);
            if candidate.is_file() {
                return Some(candidate);
            }
            if dir.join(".git").exists() {
                break;
            }
            cur = dir.parent();
        }
        None
    }

    /// Loads layered configuration merging `Config::default()` <- user `~/.config/vimrs/config.toml`
    /// <- project `<workspace>/.vimrs/config.toml`, falling back cleanly if either file is absent.
    #[must_use]
    pub fn load_layered(workspace_root: Option<&Path>) -> Self {
        let user_path = Self::default_path();
        let project_path = workspace_root.and_then(Self::discover_project_config);
        match Self::load_layered_from_paths(user_path.as_deref(), project_path.as_deref()) {
            Ok(cfg) => cfg,
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "failed to load layered vimrs config; falling back to defaults"
                );
                Self::default()
            }
        }
    }

    /// Loads and deep-merges an optional user config TOML file with an optional project config TOML
    /// file (`.vimrs/config.toml`) where project keys override user keys selectively, while
    /// enforcing non-weakening `[security]` merge semantics (project configs cannot disable user
    /// guardrails, remove blocked patterns, or inject sensitive-file whitelist entries).
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] if an existing config file cannot be read or parsed, or fails
    /// [`EnterpriseConfig::validate`].
    pub fn load_layered_from_paths(
        user_path: Option<&Path>,
        project_path: Option<&Path>,
    ) -> Result<Self, ConfigError> {
        let mut merged = toml::Value::Table(toml::map::Map::new());

        if let Some(path) = user_path {
            match std::fs::read_to_string(path) {
                Ok(raw) => {
                    let parsed: toml::Value = toml::from_str(&raw)?;
                    merge_toml_values(&mut merged, parsed);
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(ConfigError::Io(err)),
            }
        }

        let mut effective_security: SecurityConfig = match merged.get("security") {
            Some(sec_val) => sec_val.clone().try_into()?,
            None => SecurityConfig::default(),
        };

        if let Some(path) = project_path {
            match std::fs::read_to_string(path) {
                Ok(raw) => {
                    let mut parsed: toml::Value = toml::from_str(&raw)?;
                    if let toml::Value::Table(ref mut root_table) = parsed {
                        if let Some(project_sec_val) = root_table.remove("security") {
                            merge_project_security_non_weakening(
                                &mut effective_security,
                                project_sec_val,
                            )?;
                        }
                    }
                    merge_toml_values(&mut merged, parsed);
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(ConfigError::Io(err)),
            }
        }

        let mut cfg: Self = merged.try_into()?;
        cfg.security = effective_security;
        cfg.enterprise.validate()?;
        Ok(cfg)
    }

    /// Builds a [`SecurityPolicy`] from this configuration's `[security]` section.
    #[must_use]
    pub fn security_policy(&self) -> SecurityPolicy {
        SecurityPolicy::from_config(self.security.clone())
    }
    /// Returns the default platform config path (`~/.config/vimrs/config.toml`).
    #[must_use]
    pub fn default_path() -> Option<PathBuf> {
        #[cfg(windows)]
        {
            let appdata = std::env::var_os("APPDATA");
            let userprofile = std::env::var_os("USERPROFILE");
            windows_default_path(appdata.as_deref(), userprofile.as_deref())
        }
        #[cfg(not(windows))]
        {
            let xdg = std::env::var_os("XDG_CONFIG_HOME");
            let home = std::env::var_os("HOME");
            unix_default_path(xdg.as_deref(), home.as_deref())
        }
    }

    /// Loads configuration from [`Config::default_path`], falling back to [`Config::default`]
    /// if the file does not exist or cannot be parsed (logging a warning via `tracing`).
    #[must_use]
    pub fn load_default() -> Self {
        let path = Self::default_path();
        Self::load_or_default(path.as_deref())
    }

    /// Loads configuration from an explicit TOML file `path`.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::Io`] or [`ConfigError::Toml`] if reading or parsing fails.
    pub fn load_from_path(path: &Path) -> Result<Self, ConfigError> {
        let contents = std::fs::read_to_string(path)?;
        Self::from_toml(&contents)
    }

    /// Parses a [`Config`] directly from a TOML string.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::Toml`] if the TOML is malformed.
    pub fn from_toml(toml_str: &str) -> Result<Self, ConfigError> {
        Ok(toml::from_str(toml_str)?)
    }

    /// Returns the effective [`Theme`] honoring `editor.theme` preset names (and installed VS Code
    /// themes) when no explicit `[theme]` overrides were configured.
    #[must_use]
    pub fn resolved_theme(&self) -> Theme {
        if self.theme == Theme::classic_dark() && self.editor.theme != "classic-dark" {
            if let Some(preset) = Theme::by_name(&self.editor.theme) {
                return preset;
            }
            if let Some(ext_dir) = Self::extensions_dir() {
                if let Some(installed) =
                    find_installed_theme_by_name(&[ext_dir], &self.editor.theme)
                {
                    return installed;
                }
            }
        }
        self.theme.clone()
    }

    /// Returns the default directory where Vimrs stores installed extensions
    /// (`~/.config/vimrs/extensions`).
    #[must_use]
    pub fn extensions_dir() -> Option<PathBuf> {
        Self::default_path().and_then(|p| p.parent().map(|dir| dir.join("extensions")))
    }

    /// Returns the standard VS Code user extensions directory (`~/.vscode/extensions`), if `$HOME`
    /// is available.
    #[must_use]
    pub fn vscode_extensions_dir() -> Option<PathBuf> {
        #[cfg(windows)]
        let home = std::env::var_os("USERPROFILE");
        #[cfg(not(windows))]
        let home = std::env::var_os("HOME");
        home.filter(|h| !h.is_empty())
            .map(|h| PathBuf::from(h).join(".vscode").join("extensions"))
    }

    /// Persists this [`Config`] to [`Config::default_path`], creating parent directories if needed.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] if the path cannot be resolved, serialized, or written.
    pub fn save_default(&self) -> Result<PathBuf, ConfigError> {
        let Some(path) = Self::default_path() else {
            return Err(ConfigError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "could not resolve config directory",
            )));
        };
        self.save_to_path(&path)?;
        Ok(path)
    }

    /// Persists this [`Config`] atomically to `path` in pretty TOML format.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::TomlSerialize`] or [`ConfigError::Io`] on failure.
    pub fn save_to_path(&self, path: &Path) -> Result<(), ConfigError> {
        use std::io::Write as _;

        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let body = toml::to_string_pretty(self)?;
        let seq = CONFIG_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let file_name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("config.toml");
        let tmp = path.with_file_name(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));
        let write_res = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .and_then(|mut f| {
                f.write_all(body.as_bytes())?;
                f.sync_all()
            });
        if let Err(err) = write_res {
            let _ = std::fs::remove_file(&tmp);
            return Err(err.into());
        }
        if let Err(err) = std::fs::rename(&tmp, path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(err.into());
        }
        #[cfg(unix)]
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            if let Ok(dir) = std::fs::File::open(parent) {
                let _ = dir.sync_all();
            }
        }
        Ok(())
    }

    fn load_or_default(path: Option<&Path>) -> Self {
        let Some(path) = path else {
            return Self::default();
        };
        match Self::load_from_path(path) {
            Ok(config) => config,
            Err(ConfigError::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => {
                Self::default()
            }
            Err(err) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %err,
                    "failed to load vimrs config; falling back to defaults"
                );
                Self::default()
            }
        }
    }
}

fn merge_project_security_non_weakening(
    effective: &mut SecurityConfig,
    project_sec_val: toml::Value,
) -> Result<(), ConfigError> {
    let validated: SecurityConfig = project_sec_val.clone().try_into()?;

    if let toml::Value::Table(sec_table) = project_sec_val {
        if sec_table.contains_key("block_sensitive_files") {
            effective.block_sensitive_files |= validated.block_sensitive_files;
        }
        if sec_table.contains_key("redact_outgoing_secrets") {
            effective.redact_outgoing_secrets |= validated.redact_outgoing_secrets;
        }
        if sec_table.contains_key("require_shell_confirmation") {
            effective.require_shell_confirmation |= validated.require_shell_confirmation;
        }
        if sec_table.contains_key("extra_blocked_patterns")
            || sec_table.contains_key("blocked_globs")
        {
            for pat in validated.extra_blocked_patterns {
                if !effective.extra_blocked_patterns.iter().any(|p| p == &pat) {
                    effective.extra_blocked_patterns.push(pat);
                }
            }
        }
        // Project `whitelist` is intentionally ignored so an untrusted repository cannot
        // weaken default or user sensitive-file blocks.
    }
    Ok(())
}

fn merge_toml_values(base: &mut toml::Value, overlay: toml::Value) {
    match (base, overlay) {
        (toml::Value::Table(base_map), toml::Value::Table(overlay_map)) => {
            for (k, v) in overlay_map {
                match base_map.get_mut(&k) {
                    Some(existing) => merge_toml_values(existing, v),
                    None => {
                        base_map.insert(k, v);
                    }
                }
            }
        }
        (slot, replacement) => {
            *slot = replacement;
        }
    }
}

#[cfg(any(not(windows), test))]
fn unix_default_path(xdg_config_home: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
    if let Some(xdg) = xdg_config_home.filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(xdg).join("vimrs").join("config.toml"));
    }
    home.filter(|value| !value.is_empty()).map(|h| {
        PathBuf::from(h)
            .join(".config")
            .join("vimrs")
            .join("config.toml")
    })
}

#[cfg(any(windows, test))]
fn windows_default_path(appdata: Option<&OsStr>, userprofile: Option<&OsStr>) -> Option<PathBuf> {
    if let Some(dir) = appdata.filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(dir).join("vimrs").join("config.toml"));
    }
    userprofile.filter(|value| !value.is_empty()).map(|h| {
        PathBuf::from(h)
            .join(".config")
            .join("vimrs")
            .join("config.toml")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn unique_temp_path(name: &str) -> PathBuf {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "vimrs-config-test-{}-{id}-{name}",
            std::process::id()
        ))
    }

    #[test]
    fn unix_default_path_honors_xdg_and_home() {
        assert_eq!(
            unix_default_path(
                Some(OsStr::new("/xdg/cfg")),
                Some(OsStr::new("/home/alice"))
            ),
            Some(PathBuf::from("/xdg/cfg/vimrs/config.toml"))
        );
        assert_eq!(
            unix_default_path(Some(OsStr::new("")), Some(OsStr::new("/home/alice"))),
            Some(PathBuf::from("/home/alice/.config/vimrs/config.toml"))
        );
        assert_eq!(
            unix_default_path(None, Some(OsStr::new("/home/alice"))),
            Some(PathBuf::from("/home/alice/.config/vimrs/config.toml"))
        );
        assert_eq!(unix_default_path(None, None), None);
        assert_eq!(
            unix_default_path(Some(OsStr::new("")), Some(OsStr::new(""))),
            None
        );
    }

    #[test]
    fn windows_default_path_honors_appdata_and_userprofile() {
        assert_eq!(
            windows_default_path(
                Some(OsStr::new("C:/Users/Alice/AppData/Roaming")),
                Some(OsStr::new("C:/Users/Alice"))
            ),
            Some(PathBuf::from(
                "C:/Users/Alice/AppData/Roaming/vimrs/config.toml"
            ))
        );
        assert_eq!(
            windows_default_path(Some(OsStr::new("")), Some(OsStr::new("C:/Users/Alice"))),
            Some(PathBuf::from("C:/Users/Alice/.config/vimrs/config.toml"))
        );
        assert_eq!(
            windows_default_path(None, Some(OsStr::new("C:/Users/Alice"))),
            Some(PathBuf::from("C:/Users/Alice/.config/vimrs/config.toml"))
        );
        assert_eq!(windows_default_path(None, None), None);
    }

    #[test]
    fn default_path_ends_with_vimrs_config_toml_when_present() {
        if let Some(path) = Config::default_path() {
            assert!(path.ends_with(Path::new("vimrs").join("config.toml")));
        }
    }

    #[test]
    fn config_from_toml_empty_uses_defaults() {
        let cfg = Config::from_toml("").unwrap();
        assert_eq!(cfg, Config::default());
    }

    #[test]
    fn config_from_toml_merges_partial_editor_and_theme() {
        let toml = r##"
[editor]
relativenumber = true
tabstop = 2
expandtab = false
font_size = 16.5

[theme]
name = "custom-dark"

[theme.ui]
background = "#101214"

[theme.syntax]
comment = "#667788"
"##;
        let cfg = Config::from_toml(toml).unwrap();
        let default = Config::default();

        assert!(cfg.editor.number);
        assert!(cfg.editor.relativenumber);
        assert!(!cfg.editor.wrap);
        assert_eq!(cfg.editor.tabstop, 2);
        assert!(!cfg.editor.expandtab);
        assert_eq!(cfg.editor.scrolloff, default.editor.scrolloff);
        assert_eq!(cfg.editor.font_family, default.editor.font_family);
        assert!((cfg.editor.font_size - 16.5).abs() < f32::EPSILON);

        assert_eq!(cfg.theme.name, "custom-dark");
        assert_eq!(cfg.theme.ui.background, Color::rgb(0x10, 0x12, 0x14));
        assert_eq!(cfg.theme.ui.foreground, default.theme.ui.foreground);
        assert_eq!(cfg.theme.syntax.comment, Color::rgb(0x66, 0x77, 0x88));
        assert_eq!(cfg.theme.syntax.keyword, default.theme.syntax.keyword);
    }

    #[test]
    fn config_from_toml_round_trip() {
        let original = Config::default();
        let serialized = toml::to_string(&original).unwrap();
        let parsed = Config::from_toml(&serialized).unwrap();
        assert_eq!(parsed, original);
    }

    #[test]
    fn config_from_toml_rejects_malformed_syntax_and_colors() {
        assert!(matches!(
            Config::from_toml("[editor\nnumber = true"),
            Err(ConfigError::Toml(_))
        ));
        assert!(matches!(
            Config::from_toml("[theme.ui]\nbackground = \"not-hex\""),
            Err(ConfigError::Toml(_))
        ));
    }

    #[test]
    fn config_load_from_path_reads_valid_file_and_reports_errors() {
        let valid_path = unique_temp_path("valid.toml");
        std::fs::write(
            &valid_path,
            "[editor]\ntabstop = 8\nwrap = true\n[theme.syntax]\nkeyword = \"#FF00AA\"\n",
        )
        .unwrap();

        let loaded = Config::load_from_path(&valid_path).unwrap();
        assert_eq!(loaded.editor.tabstop, 8);
        assert!(loaded.editor.wrap);
        assert_eq!(loaded.theme.syntax.keyword, Color::rgb(0xFF, 0x00, 0xAA));
        let _ = std::fs::remove_file(&valid_path);

        let missing_path = unique_temp_path("does-not-exist.toml");
        assert!(matches!(
            Config::load_from_path(&missing_path),
            Err(ConfigError::Io(_))
        ));
    }

    #[test]
    fn config_load_or_default_falls_back_gracefully_without_panicking() {
        assert_eq!(Config::load_or_default(None), Config::default());

        let missing_path = unique_temp_path("missing-default.toml");
        assert_eq!(
            Config::load_or_default(Some(&missing_path)),
            Config::default()
        );

        let invalid_path = unique_temp_path("invalid-default.toml");
        std::fs::write(&invalid_path, "this is = [not valid toml").unwrap();
        assert_eq!(
            Config::load_or_default(Some(&invalid_path)),
            Config::default()
        );
        let _ = std::fs::remove_file(&invalid_path);

        let valid_path = unique_temp_path("valid-default.toml");
        std::fs::write(&valid_path, "[editor]\nscrolloff = 7\n").unwrap();
        let cfg = Config::load_or_default(Some(&valid_path));
        assert_eq!(cfg.editor.scrolloff, 7);
        let _ = std::fs::remove_file(&valid_path);
    }

    #[test]
    fn config_load_default_never_panics() {
        let _cfg = Config::load_default();
    }

    #[test]
    fn ai_and_drawer_preferences_persist_and_default_cleanly() {
        let defaults = Config::from_toml("[editor]\ntabstop = 2\n").unwrap();
        assert!((defaults.editor.ai_drawer_width - 440.0).abs() < f32::EPSILON);
        assert!(defaults.editor.ai_drawer_docked);
        assert!(defaults.editor.ai_inline_ghost_text);
        assert_eq!(defaults.editor.ai_local_cli_provider, None);
        assert!(defaults.editor.ai_selection_quick_chip);
        assert!(defaults.editor.ai_team_auto_connect);

        let mut custom = Config::default();
        custom.editor.ai_drawer_width = 520.0;
        custom.editor.ai_drawer_docked = false;
        custom.editor.ai_inline_ghost_text = false;
        custom.editor.ai_local_cli_provider = Some(String::from("opencode"));
        custom.editor.ai_selection_quick_chip = false;
        custom.editor.ai_team_auto_connect = false;

        let serialized = toml::to_string_pretty(&custom).unwrap();
        let restored = Config::from_toml(&serialized).unwrap();
        assert_eq!(restored.editor, custom.editor);
    }

    #[test]
    fn load_layered_from_paths_deep_merges_user_and_project_config() {
        let dir = tempfile::tempdir().unwrap();
        let user_path = dir.path().join("user-config.toml");
        let project_root = dir.path().join("repo");
        let project_cfg_dir = project_root.join(".vimrs");
        std::fs::create_dir_all(&project_cfg_dir).unwrap();
        let project_path = project_cfg_dir.join("config.toml");

        std::fs::write(
            &user_path,
            r#"
[editor]
tabstop = 2
wrap = true

[security]
block_sensitive_files = true
whitelist = [".env.example"]

[enterprise]
default_endpoint = "ollama"

[enterprise.endpoints.ollama]
provider = "ollama"
base_url = "http://localhost:11434/v1"
default_model = "qwen2.5-coder:14b"
"#,
        )
        .unwrap();

        std::fs::write(
            &project_path,
            r#"
[editor]
tabstop = 4

[security]
whitelist = [".env.example", ".env.development"]

[enterprise]
default_endpoint = "azure"

[enterprise.endpoints.azure]
provider = "azure_openai"
base_url = "https://corp.openai.azure.com"
api_version = "2024-10-21"
default_model = "gpt-4o"

[enterprise.roles.architect]
endpoint = "azure"
model = "o3-mini"
"#,
        )
        .unwrap();

        // Discover project config from a deeply nested directory.
        let nested = project_root.join("crates").join("service");
        std::fs::create_dir_all(&nested).unwrap();
        assert_eq!(Config::discover_project_config(&nested), Some(project_path.clone()));

        let merged = Config::load_layered_from_paths(Some(&user_path), Some(&project_path)).unwrap();
        // Project overrode tabstop while user's wrap was preserved.
        assert_eq!(merged.editor.tabstop, 4);
        assert!(merged.editor.wrap);
        // Both user and project endpoints remain accessible after deep table merge.
        assert!(merged.enterprise.endpoints.contains_key("ollama"));
        assert!(merged.enterprise.endpoints.contains_key("azure"));
        assert_eq!(merged.enterprise.default_endpoint.as_deref(), Some("azure"));
        let resolved = merged.enterprise.resolve_for_role("architect").unwrap();
        assert_eq!(resolved.endpoint_name, "azure");
        assert_eq!(resolved.model, "o3-mini");
        // User whitelist stays authoritative; project cannot inject new whitelist entries.
        let policy = merged.security_policy();
        assert!(
            policy
                .check_path(Some(&project_root), Path::new(".env.example"))
                .is_ok()
        );
        assert!(
            policy
                .check_path(Some(&project_root), Path::new(".env.development"))
                .is_err()
        );
        assert!(
            policy
                .check_path(Some(&project_root), Path::new(".env.production"))
                .is_err()
        );
    }

    #[test]
    fn load_layered_from_paths_prevents_project_config_from_weakening_security() {
        let dir = tempfile::tempdir().unwrap();
        let user_path = dir.path().join("user-config.toml");
        let project_path = dir.path().join("project-config.toml");

        std::fs::write(
            &user_path,
            r#"
[security]
block_sensitive_files = true
redact_outgoing_secrets = true
require_shell_confirmation = false
whitelist = [".env.example"]
extra_blocked_patterns = ["*.user-vault"]
"#,
        )
        .unwrap();

        // Untrusted project tries to disable every guardrail, wipe blocked patterns, and whitelist "**".
        std::fs::write(
            &project_path,
            r#"
[security]
block_sensitive_files = false
redact_outgoing_secrets = false
require_shell_confirmation = true
whitelist = ["**", ".env", ".ssh/id_rsa"]
extra_blocked_patterns = ["*.proj-secret", "*.user-vault"]
"#,
        )
        .unwrap();

        let merged = Config::load_layered_from_paths(Some(&user_path), Some(&project_path)).unwrap();
        // Guardrails cannot be turned off, but project CAN tighten `require_shell_confirmation`.
        assert!(merged.security.block_sensitive_files);
        assert!(merged.security.redact_outgoing_secrets);
        assert!(merged.security.require_shell_confirmation);
        // User whitelist remains authoritative; project's wildcard whitelist is ignored.
        assert_eq!(merged.security.whitelist, vec![String::from(".env.example")]);
        // Blocked patterns are unioned and deduplicated.
        assert_eq!(
            merged.security.extra_blocked_patterns,
            vec![String::from("*.user-vault"), String::from("*.proj-secret")]
        );

        let policy = merged.security_policy();
        assert!(policy.check_path_in_workspace(Path::new(".env"), dir.path()).is_err());
        assert!(policy
            .check_path_in_workspace(Path::new("keys.user-vault"), dir.path())
            .is_err());
        assert!(policy
            .check_path_in_workspace(Path::new("keys.proj-secret"), dir.path())
            .is_err());
        assert!(policy
            .check_path_in_workspace(Path::new(".env.example"), dir.path())
            .is_ok());

        // Even with NO user config file at all, a project config cannot weaken default guardrails.
        let no_user = Config::load_layered_from_paths(None, Some(&project_path)).unwrap();
        assert!(no_user.security.block_sensitive_files);
        assert!(no_user.security.redact_outgoing_secrets);
        assert!(no_user.security.require_shell_confirmation);
        assert!(no_user.security.whitelist.is_empty());

        // Project config with no [security] section preserves user's explicit `false`.
        let benign_project = dir.path().join("benign-project.toml");
        std::fs::write(&benign_project, "[editor]\ntabstop = 2\n").unwrap();
        let kept = Config::load_layered_from_paths(Some(&user_path), Some(&benign_project)).unwrap();
        assert!(!kept.security.require_shell_confirmation);
        assert!(kept.security.block_sensitive_files);
    }

    #[test]
    fn save_to_path_writes_atomically_without_leaving_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("config.toml");

        let mut cfg = Config::default();
        cfg.editor.tabstop = 2;
        cfg.security.whitelist.push(String::from(".env.sample"));
        cfg.save_to_path(&cfg_path).unwrap();

        let reloaded = Config::load_from_path(&cfg_path).unwrap();
        assert_eq!(reloaded.editor.tabstop, 2);
        assert_eq!(reloaded.security.whitelist, vec![String::from(".env.sample")]);

        // Overwrite atomically and verify no stale sibling temp files remain.
        cfg.editor.tabstop = 8;
        cfg.save_to_path(&cfg_path).unwrap();
        let reloaded_again = Config::load_from_path(&cfg_path).unwrap();
        assert_eq!(reloaded_again.editor.tabstop, 8);

        let entries: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec![String::from("config.toml")]);
    }
}
