//! Configuration (`~/.config/vimrs/config.toml`) and color theme loading for Vimrs.
//!
//! Zero dependency on `egui`. Exposes toolkit-agnostic [`Color`] values and [`Theme`]
//! palettes that the UI converts to `egui::Color32`.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]
#![warn(missing_docs)]

pub mod theme;
pub mod vscode_theme;

pub use theme::{Color, SyntaxPalette, Theme, UiPalette};
pub use vscode_theme::{
    find_installed_theme_by_name, load_vscode_theme_file, scan_extensions_dir, InstalledExtension,
    InstalledThemeEntry,
};

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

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

/// Top-level Vimrs configuration combining editor behavior options and active [`Theme`].
#[derive(Clone, Debug, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Editor behavior, gutter, and font settings.
    pub editor: EditorConfig,
    /// Active UI and syntax color theme.
    pub theme: Theme,
}

impl Config {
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
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let body = toml::to_string_pretty(self)?;
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, body)?;
        std::fs::rename(&tmp, path)?;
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
}
