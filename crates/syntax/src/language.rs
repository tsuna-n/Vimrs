//! Supported syntax highlighting languages and file-extension detection.

use std::path::Path;

/// Built-in syntax highlighting language identifiers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum LanguageId {
    /// Rust (`*.rs`).
    Rust,
    /// Markdown (`*.md`, `*.markdown`).
    Markdown,
    /// TOML (`*.toml`).
    Toml,
    /// JSON (`*.json`).
    Json,
    /// Plain text (no syntax highlighting).
    #[default]
    PlainText,
}

impl LanguageId {
    /// Detects [`LanguageId`] from a file path's extension.
    #[must_use]
    pub fn from_path(path: &Path) -> Self {
        path.extension()
            .and_then(|ext| ext.to_str())
            .map(Self::from_extension)
            .unwrap_or(Self::PlainText)
    }

    /// Detects [`LanguageId`] from a file extension (case-insensitive, without leading dot).
    #[must_use]
    pub fn from_extension(ext: &str) -> Self {
        match ext.to_ascii_lowercase().as_str() {
            "rs" => Self::Rust,
            "md" | "markdown" | "mdown" => Self::Markdown,
            "toml" => Self::Toml,
            "json" | "jsonc" => Self::Json,
            _ => Self::PlainText,
        }
    }

    /// Returns the short statusline filetype label (e.g. `"rust"`, `"markdown"`, `"text"`).
    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::Markdown => "markdown",
            Self::Toml => "toml",
            Self::Json => "json",
            Self::PlainText => "text",
        }
    }
}
