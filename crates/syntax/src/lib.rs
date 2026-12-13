//! Tree-sitter syntax highlighting over visible line ranges.
//!
//! Zero dependency on `egui`. Supports Rust, Markdown, TOML, and JSON out of the box,
//! with both a stateless [`highlight`] entry point and a stateful incremental [`Highlighter`].

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]
#![warn(missing_docs)]

pub mod diagnostics;
pub mod highlighter;
pub mod language;
pub mod lexical;
pub mod repo_map;

pub use diagnostics::{
    check_path_syntax_diagnostics, check_syntax_diagnostics, SyntaxDiagnostic,
    SyntaxDiagnosticSeverity, MAX_SYNTAX_DIAGNOSTICS_PER_FILE,
};
pub use highlighter::{
    highlight, highlight_with_language, HighlightGroup, Highlighter, Span, TreeEdit,
    MAX_TREESITTER_BYTES,
};
pub use language::LanguageId;
pub use repo_map::{
    RepoFileSummary, RepoMap, RepoMapStats, SymbolKind, SymbolSignature,
    DEFAULT_REPO_MAP_MAX_BYTES, DEFAULT_REPO_MAP_MAX_FILES, MAX_SYMBOLS_PER_FILE,
};

use thiserror::Error;

/// Errors returned by `vimrs-syntax` parsing and query compilation.
#[derive(Debug, Error)]
pub enum SyntaxError {
    /// Failed to configure a tree-sitter parser for a language grammar.
    #[error("failed to initialize language grammar {language}: {reason}")]
    GrammarInit {
        /// Display name of the language.
        language: &'static str,
        /// Underlying tree-sitter error message.
        reason: String,
    },

    /// Failed to compile a tree-sitter highlight query.
    #[error("failed to compile highlight query for {language}: {reason}")]
    QueryCompile {
        /// Display name of the language.
        language: &'static str,
        /// Underlying query error description.
        reason: String,
    },

    /// Parsing timed out or returned no syntax tree.
    #[error("tree-sitter failed to produce a syntax tree")]
    ParseFailed,
}
