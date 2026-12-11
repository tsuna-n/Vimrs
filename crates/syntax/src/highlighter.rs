//! Highlight groups, spans, stateless visible-range highlighter, and incremental [`Highlighter`].

use vimrs_core::{Buffer, Range};

use crate::language::LanguageId;
use crate::SyntaxError;

/// Semantic syntax highlight token category mapped to theme colors by the UI.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum HighlightGroup {
    /// Default unstyled foreground text.
    #[default]
    Plain,
    /// Line or block comments.
    Comment,
    /// Language keywords (`fn`, `let`, `match`, `if`, etc.).
    Keyword,
    /// Function and method identifiers.
    Function,
    /// Types, structs, enums, traits.
    Type,
    /// String and character literals.
    String,
    /// Numeric literals.
    Number,
    /// Boolean literals (`true`, `false`).
    Boolean,
    /// Named constants and enum variants.
    Constant,
    /// Local variables and parameters.
    Variable,
    /// Operators (`+`, `->`, `::`, `&&`, etc.).
    Operator,
    /// Delimiters and punctuation (`(`, `)`, `{`, `}`, `,`, `;`).
    Punctuation,
    /// Attributes / decorators (`#[derive(...)]`).
    Attribute,
    /// Macro invocations (`println!`, `vec!`).
    Macro,
    /// Struct fields, JSON/TOML keys, properties.
    Property,
    /// Escape sequences inside strings (`\n`, `\u{...}`).
    Escape,
    /// Lifetimes and loop labels (`'a`, `'outer`).
    Label,
    /// Markdown headings (`# Title`).
    Heading,
    /// Markdown italic / emphasis.
    Emphasis,
    /// Markdown bold / strong emphasis.
    Strong,
    /// Markdown links / URLs.
    Link,
    /// Inline or fenced code spans in Markdown.
    Code,
}

/// A highlighted half-open grapheme [`Range`] with its [`HighlightGroup`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Span {
    /// Half-open grapheme range within the buffer.
    pub range: Range,
    /// Highlight token category.
    pub group: HighlightGroup,
}

impl Span {
    /// Creates a new [`Span`].
    #[must_use]
    pub const fn new(range: Range, group: HighlightGroup) -> Self {
        Self { range, group }
    }
}

/// Byte/row edit descriptor forwarded to [`Highlighter::apply_edit`] for incremental re-parsing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TreeEdit {
    /// Start UTF-8 byte offset of the edit.
    pub start_byte: usize,
    /// End UTF-8 byte offset before the edit.
    pub old_end_byte: usize,
    /// End UTF-8 byte offset after the edit.
    pub new_end_byte: usize,
    /// Start `(row, col_byte)` before the edit.
    pub start_point: (usize, usize),
    /// Old end `(row, col_byte)` before the edit.
    pub old_end_point: (usize, usize),
    /// New end `(row, col_byte)` after the edit.
    pub new_end_point: (usize, usize),
}

/// Stateful incremental tree-sitter highlighter attached to a buffer.
///
/// Caches the parsed syntax tree and only executes highlight queries across the visible
/// viewport range so large (>50 MB) files render smoothly at 60fps.
pub struct Highlighter {
    language: LanguageId,
    last_version: Option<u64>,
    tree: Option<tree_sitter::Tree>,
}

impl std::fmt::Debug for Highlighter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Highlighter")
            .field("language", &self.language)
            .field("last_version", &self.last_version)
            .field("has_tree", &self.tree.is_some())
            .finish()
    }
}

impl Highlighter {
    /// Creates a new [`Highlighter`] for `language`.
    ///
    /// # Errors
    ///
    /// Returns [`SyntaxError`] if the language grammar or highlight query fails to initialize.
    pub fn new(language: LanguageId) -> Result<Self, SyntaxError> {
        let _ = language;
        todo!("Phase 1 (SYNTAX+CONFIG): implement Highlighter::new")
    }

    /// Returns the currently configured [`LanguageId`].
    #[must_use]
    pub const fn language(&self) -> LanguageId {
        self.language
    }

    /// Switches the highlighter to a different language, discarding any cached tree.
    ///
    /// # Errors
    ///
    /// Returns [`SyntaxError`] if the new grammar or highlight query fails to initialize.
    pub fn set_language(&mut self, language: LanguageId) -> Result<(), SyntaxError> {
        let _ = (self, language);
        todo!("Phase 1 (SYNTAX+CONFIG): implement Highlighter::set_language")
    }

    /// Applies an incremental [`TreeEdit`] to the cached syntax tree before re-parsing `buffer`.
    ///
    /// # Errors
    ///
    /// Returns [`SyntaxError`] if incremental re-parsing fails.
    pub fn apply_edit(&mut self, buffer: &Buffer, edit: TreeEdit) -> Result<(), SyntaxError> {
        let _ = (self, buffer, edit);
        todo!("Phase 1 (SYNTAX+CONFIG): implement Highlighter::apply_edit")
    }

    /// Ensures the cached syntax tree is up to date with `buffer.version()` and returns
    /// highlight [`Span`]s restricted to `visible`.
    #[must_use]
    pub fn highlight_range(&mut self, buffer: &Buffer, visible: Range) -> Vec<Span> {
        let _ = (self, buffer, visible);
        todo!("Phase 1 (SYNTAX+CONFIG): implement Highlighter::highlight_range")
    }

    /// Returns whether a parsed tree is currently cached.
    #[must_use]
    pub fn has_tree(&self) -> bool {
        self.tree.is_some()
    }
}

/// Highlights the `visible` range of `buffer`, auto-detecting language from `buffer.path()`.
#[must_use]
pub fn highlight(buffer: &Buffer, visible: Range) -> Vec<Span> {
    let language = buffer
        .path()
        .map(LanguageId::from_path)
        .unwrap_or(LanguageId::PlainText);
    highlight_with_language(buffer, language, visible)
}

/// Highlights the `visible` range of `buffer` using an explicit [`LanguageId`].
#[must_use]
pub fn highlight_with_language(buffer: &Buffer, language: LanguageId, visible: Range) -> Vec<Span> {
    let _ = (buffer, language, visible);
    todo!("Phase 1 (SYNTAX+CONFIG): implement syntax::highlight_with_language")
}
