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
    /// Python (`*.py`).
    Python,
    /// JavaScript (`*.js`, `*.jsx`, `*.mjs`, `*.cjs`).
    JavaScript,
    /// TypeScript (`*.ts`, `*.tsx`, `*.mts`).
    TypeScript,
    /// C (`*.c`, `*.h`).
    C,
    /// C++ (`*.cpp`, `*.cc`, `*.cxx`, `*.hpp`, `*.ino`).
    Cpp,
    /// Go (`*.go`).
    Go,
    /// Java (`*.java`).
    Java,
    /// Lua (`*.lua`).
    Lua,
    /// Shell scripts (`*.sh`, `*.bash`, `*.zsh`, `*.fish`).
    Shell,
    /// HTML / XML (`*.html`, `*.htm`, `*.xml`, `*.svg`).
    Html,
    /// CSS / SCSS (`*.css`, `*.scss`).
    Css,
    /// YAML (`*.yml`, `*.yaml`).
    Yaml,
    /// SQL (`*.sql`).
    Sql,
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
            "py" | "pyi" => Self::Python,
            "js" | "jsx" | "mjs" | "cjs" => Self::JavaScript,
            "ts" | "tsx" | "mts" | "cts" => Self::TypeScript,
            "c" | "h" => Self::C,
            "cpp" | "cc" | "cxx" | "hpp" | "hh" | "ino" => Self::Cpp,
            "go" => Self::Go,
            "java" => Self::Java,
            "lua" => Self::Lua,
            "sh" | "bash" | "zsh" | "fish" => Self::Shell,
            "html" | "htm" | "xml" | "svg" => Self::Html,
            "css" | "scss" => Self::Css,
            "yml" | "yaml" => Self::Yaml,
            "sql" => Self::Sql,
            _ => Self::PlainText,
        }
    }

    /// Returns the short statusline filetype label (e.g. `"rust"`, `"python"`, `"text"`).
    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::Markdown => "markdown",
            Self::Toml => "toml",
            Self::Json => "json",
            Self::Python => "python",
            Self::JavaScript => "javascript",
            Self::TypeScript => "typescript",
            Self::C => "c",
            Self::Cpp => "cpp",
            Self::Go => "go",
            Self::Java => "java",
            Self::Lua => "lua",
            Self::Shell => "shell",
            Self::Html => "html",
            Self::Css => "css",
            Self::Yaml => "yaml",
            Self::Sql => "sql",
            Self::PlainText => "text",
        }
    }

    /// Returns the single-line comment prefix used by `Ctrl+/` line-comment toggling.
    #[must_use]
    pub const fn line_comment_prefix(self) -> &'static str {
        match self {
            Self::Python | Self::Shell | Self::Toml | Self::Yaml => "#",
            Self::Lua | Self::Sql => "--",
            Self::Html => "<!--",
            Self::Rust
            | Self::JavaScript
            | Self::TypeScript
            | Self::C
            | Self::Cpp
            | Self::Go
            | Self::Java
            | Self::Css
            | Self::Json
            | Self::Markdown
            | Self::PlainText => "//",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_languages_from_extensions_case_insensitively() {
        assert_eq!(LanguageId::from_extension("rs"), LanguageId::Rust);
        assert_eq!(LanguageId::from_extension("RS"), LanguageId::Rust);
        assert_eq!(LanguageId::from_extension("md"), LanguageId::Markdown);
        assert_eq!(LanguageId::from_extension("Markdown"), LanguageId::Markdown);
        assert_eq!(LanguageId::from_extension("mdown"), LanguageId::Markdown);
        assert_eq!(LanguageId::from_extension("toml"), LanguageId::Toml);
        assert_eq!(LanguageId::from_extension("TOML"), LanguageId::Toml);
        assert_eq!(LanguageId::from_extension("json"), LanguageId::Json);
        assert_eq!(LanguageId::from_extension("jsonc"), LanguageId::Json);
        assert_eq!(LanguageId::from_extension("txt"), LanguageId::PlainText);
        assert_eq!(LanguageId::from_extension(""), LanguageId::PlainText);
    }

    #[test]
    fn detects_languages_from_paths() {
        assert_eq!(
            LanguageId::from_path(Path::new("src/main.rs")),
            LanguageId::Rust
        );
        assert_eq!(
            LanguageId::from_path(Path::new("README.MD")),
            LanguageId::Markdown
        );
        assert_eq!(
            LanguageId::from_path(Path::new("Cargo.toml")),
            LanguageId::Toml
        );
        assert_eq!(
            LanguageId::from_path(Path::new("settings.json")),
            LanguageId::Json
        );
        assert_eq!(
            LanguageId::from_path(Path::new("Makefile")),
            LanguageId::PlainText
        );
    }

    #[test]
    fn display_names_match_statusline_labels() {
        assert_eq!(LanguageId::Rust.display_name(), "rust");
        assert_eq!(LanguageId::Markdown.display_name(), "markdown");
        assert_eq!(LanguageId::Toml.display_name(), "toml");
        assert_eq!(LanguageId::Json.display_name(), "json");
        assert_eq!(LanguageId::PlainText.display_name(), "text");
    }
}
