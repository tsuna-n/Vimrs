//! Configuration (`~/.config/vimrs/config.toml`) and color theme loading for Vimrs.
//!
//! Zero dependency on `egui`. Exposes toolkit-agnostic [`Color`] values and [`Theme`]
//! palettes that the UI converts to `egui::Color32`.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]
#![warn(missing_docs)]

pub mod theme;

pub use theme::{Color, SyntaxPalette, Theme, UiPalette};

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
    /// Monospace font family name.
    pub font_family: String,
    /// Monospace font size in logical points.
    pub font_size: f32,
    /// Active theme name (defaults to `"classic-dark"`).
    pub theme: String,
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
            font_family: String::from("Monospace"),
            font_size: 14.0,
            theme: String::from("classic-dark"),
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
        let _ = ();
        todo!("Phase 1 (SYNTAX+CONFIG): implement Config::default_path")
    }

    /// Loads configuration from [`Config::default_path`], falling back to [`Config::default`]
    /// if the file does not exist or cannot be parsed (logging a warning via `tracing`).
    #[must_use]
    pub fn load_default() -> Self {
        let _ = ();
        todo!("Phase 1 (SYNTAX+CONFIG): implement Config::load_default")
    }

    /// Loads configuration from an explicit TOML file `path`.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::Io`] or [`ConfigError::Toml`] if reading or parsing fails.
    pub fn load_from_path(path: &Path) -> Result<Self, ConfigError> {
        let _ = path;
        todo!("Phase 1 (SYNTAX+CONFIG): implement Config::load_from_path")
    }

    /// Parses a [`Config`] directly from a TOML string.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::Toml`] if the TOML is malformed.
    pub fn from_toml(toml_str: &str) -> Result<Self, ConfigError> {
        let _ = toml_str;
        todo!("Phase 1 (SYNTAX+CONFIG): implement Config::from_toml")
    }
}
