//! Highlight groups, spans, stateless visible-range highlighter, and incremental [`Highlighter`].

use std::cmp::Reverse;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use lru::LruCache;
use tree_sitter::{
    InputEdit, Language, Node, ParseOptions, Parser, Point, QueryCursor, StreamingIterator,
    TextProvider, Tree, TreeCursor,
};
use tree_sitter_highlight::HighlightConfiguration;
use vimrs_core::{Buffer, IncrementalEdit, Position, Range};

use crate::language::LanguageId;
use crate::SyntaxError;

/// Maximum buffer byte size (`4 MiB`) eligible for full Tree-sitter AST construction; larger
/// files automatically use viewport-bounded lexical highlighting for instant frames and flat RAM.
pub const MAX_TREESITTER_BYTES: usize = 4 * 1024 * 1024;
const MAX_MD_INLINE_CACHE: usize = 64;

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

impl From<&IncrementalEdit> for TreeEdit {
    fn from(value: &IncrementalEdit) -> Self {
        Self {
            start_byte: value.start_byte,
            old_end_byte: value.old_end_byte,
            new_end_byte: value.new_end_byte,
            start_point: value.start_point,
            old_end_point: value.old_end_point,
            new_end_point: value.new_end_point,
        }
    }
}

/// Canonical highlight capture names registered with [`HighlightConfiguration::configure`].
const RECOGNIZED_HIGHLIGHT_NAMES: &[&str] = &[
    "attribute",
    "boolean",
    "comment",
    "constant",
    "constant.builtin",
    "constructor",
    "escape",
    "function",
    "function.macro",
    "keyword",
    "label",
    "number",
    "operator",
    "property",
    "punctuation",
    "string",
    "string.escape",
    "string.special.key",
    "text.emphasis",
    "text.literal",
    "text.reference",
    "text.strong",
    "text.title",
    "text.uri",
    "type",
    "variable",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CaptureKind {
    Ignore,
    Group(HighlightGroup),
    /// `@constant.builtin` refined by AST node kind (`boolean_literal`/`true`/`false` -> `Boolean`,
    /// `integer_literal`/`float_literal` -> `Number`, otherwise `Constant`).
    ConstantBuiltin,
    /// `@property` skipping outer TOML `pair` wrapper nodes from `tree-sitter-toml-ng`.
    PropertySkipPair,
}

struct LanguageSpec {
    config: HighlightConfiguration,
    capture_kinds: Vec<CaptureKind>,
}

impl LanguageSpec {
    fn compile(
        language: Language,
        name: &'static str,
        highlights_query: &str,
    ) -> Result<Self, String> {
        let mut config = HighlightConfiguration::new(language, name, highlights_query, "", "")
            .map_err(|err| err.to_string())?;
        config.configure(RECOGNIZED_HIGHLIGHT_NAMES);
        let capture_kinds = config
            .names()
            .iter()
            .map(|capture| classify_capture_name(capture))
            .collect();
        Ok(Self {
            config,
            capture_kinds,
        })
    }

    fn group_for_capture(&self, capture_index: u32, node: Node<'_>) -> Option<HighlightGroup> {
        let kind = *self.capture_kinds.get(capture_index as usize)?;
        match kind {
            CaptureKind::Ignore => None,
            CaptureKind::Group(group) => Some(group),
            CaptureKind::ConstantBuiltin => Some(match node.kind() {
                "boolean_literal" | "true" | "false" => HighlightGroup::Boolean,
                "integer_literal" | "float_literal" => HighlightGroup::Number,
                _ => HighlightGroup::Constant,
            }),
            CaptureKind::PropertySkipPair => {
                if node.kind() == "pair" {
                    None
                } else {
                    Some(HighlightGroup::Property)
                }
            }
        }
    }
}

fn classify_capture_name(capture: &str) -> CaptureKind {
    if capture.starts_with('_') || capture == "none" {
        return CaptureKind::Ignore;
    }
    match capture {
        "constant.builtin" => CaptureKind::ConstantBuiltin,
        "property" | "property.builtin" | "string.special.key" | "variable.member" => {
            CaptureKind::PropertySkipPair
        }
        _ => map_capture_name(capture).map_or(CaptureKind::Ignore, CaptureKind::Group),
    }
}

fn map_capture_name(capture: &str) -> Option<HighlightGroup> {
    if capture.starts_with('_') || capture == "none" {
        return None;
    }
    match capture {
        "comment" | "comment.documentation" => Some(HighlightGroup::Comment),
        "keyword" => Some(HighlightGroup::Keyword),
        "function.macro" => Some(HighlightGroup::Macro),
        "function" | "function.method" | "function.builtin" => Some(HighlightGroup::Function),
        "type" | "type.builtin" => Some(HighlightGroup::Type),
        "string.escape" | "escape" => Some(HighlightGroup::Escape),
        "string.special.key" | "property" | "property.builtin" | "variable.member" => {
            Some(HighlightGroup::Property)
        }
        "string" | "string.special" | "string.regexp" => Some(HighlightGroup::String),
        "number" => Some(HighlightGroup::Number),
        "boolean" => Some(HighlightGroup::Boolean),
        "constant" | "constant.builtin" | "constructor" | "constructor.builtin" => {
            Some(HighlightGroup::Constant)
        }
        "variable" | "variable.parameter" | "variable.builtin" => Some(HighlightGroup::Variable),
        "operator" => Some(HighlightGroup::Operator),
        "punctuation" | "punctuation.bracket" | "punctuation.delimiter" | "punctuation.special" => {
            Some(HighlightGroup::Punctuation)
        }
        "attribute" => Some(HighlightGroup::Attribute),
        "label" => Some(HighlightGroup::Label),
        "text.title" | "markup.heading" => Some(HighlightGroup::Heading),
        "text.emphasis" | "markup.italic" => Some(HighlightGroup::Emphasis),
        "text.strong" | "markup.bold" => Some(HighlightGroup::Strong),
        "text.uri" | "text.reference" | "markup.link" | "markup.link.url" => {
            Some(HighlightGroup::Link)
        }
        "text.literal" | "markup.raw" | "markup.raw.block" | "markup.raw.inline" => {
            Some(HighlightGroup::Code)
        }
        _ => {
            let prefix = capture.split('.').next()?;
            if prefix == capture {
                None
            } else {
                map_capture_name(prefix)
            }
        }
    }
}

static RUST_SPEC: OnceLock<Result<LanguageSpec, String>> = OnceLock::new();
static MARKDOWN_BLOCK_SPEC: OnceLock<Result<LanguageSpec, String>> = OnceLock::new();
static MARKDOWN_INLINE_SPEC: OnceLock<Result<LanguageSpec, String>> = OnceLock::new();
static TOML_SPEC: OnceLock<Result<LanguageSpec, String>> = OnceLock::new();
static JSON_SPEC: OnceLock<Result<LanguageSpec, String>> = OnceLock::new();

fn language_spec(language: LanguageId) -> Result<Option<&'static LanguageSpec>, SyntaxError> {
    let slot = match language {
        LanguageId::Rust => RUST_SPEC.get_or_init(|| {
            let query = format!(
                "{}\n\
                 (use_list (self) @keyword)\n\
                 (scoped_use_list (self) @keyword)\n\
                 (scoped_identifier (self) @keyword)\n",
                tree_sitter_rust::HIGHLIGHTS_QUERY,
            );
            LanguageSpec::compile(tree_sitter_rust::LANGUAGE.into(), "rust", &query)
        }),
        LanguageId::Markdown => MARKDOWN_BLOCK_SPEC.get_or_init(|| {
            LanguageSpec::compile(
                tree_sitter_md::LANGUAGE.into(),
                "markdown",
                tree_sitter_md::HIGHLIGHT_QUERY_BLOCK,
            )
        }),
        LanguageId::Toml => TOML_SPEC.get_or_init(|| {
            let query = format!(
                "{}\n\
                 (pair (bare_key) @property)\n\
                 (pair (quoted_key) @property)\n",
                tree_sitter_toml_ng::HIGHLIGHTS_QUERY,
            );
            LanguageSpec::compile(tree_sitter_toml_ng::LANGUAGE.into(), "toml", &query)
        }),
        LanguageId::Json => JSON_SPEC.get_or_init(|| {
            let query = format!(
                "{}\n\
                 (pair key: (_) @property)\n\
                 [\"[\" \"]\" \"{{\" \"}}\"] @punctuation.bracket\n\
                 [\":\" \",\"] @punctuation.delimiter\n",
                tree_sitter_json::HIGHLIGHTS_QUERY,
            );
            LanguageSpec::compile(tree_sitter_json::LANGUAGE.into(), "json", &query)
        }),
        _ => return Ok(None),
    };

    match slot {
        Ok(spec) => Ok(Some(spec)),
        Err(reason) => Err(SyntaxError::QueryCompile {
            language: language.display_name(),
            reason: reason.clone(),
        }),
    }
}

fn markdown_inline_spec() -> Result<&'static LanguageSpec, SyntaxError> {
    let slot = MARKDOWN_INLINE_SPEC.get_or_init(|| {
        LanguageSpec::compile(
            tree_sitter_md::INLINE_LANGUAGE.into(),
            "markdown_inline",
            tree_sitter_md::HIGHLIGHT_QUERY_INLINE,
        )
    });

    match slot {
        Ok(spec) => Ok(spec),
        Err(reason) => Err(SyntaxError::QueryCompile {
            language: "markdown_inline",
            reason: reason.clone(),
        }),
    }
}

/// Zero-allocation [`TextProvider`] reading chunks directly from `buffer.rope()`.
struct BufferTextProvider<'a> {
    buffer: &'a Buffer,
}

struct BufferByteRangeChunks<'a> {
    buffer: &'a Buffer,
    byte_idx: usize,
    end_byte: usize,
}

impl<'a> Iterator for BufferByteRangeChunks<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<Self::Item> {
        if self.byte_idx >= self.end_byte {
            return None;
        }
        let (chunk, chunk_byte_idx, _, _) = self.buffer.rope().get_chunk_at_byte(self.byte_idx)?;
        let start_in_chunk = self.byte_idx.saturating_sub(chunk_byte_idx);
        let available_end = chunk_byte_idx.saturating_add(chunk.len());
        let end_in_chunk = self
            .end_byte
            .min(available_end)
            .saturating_sub(chunk_byte_idx);
        let slice = chunk.as_bytes().get(start_in_chunk..end_in_chunk)?;
        if slice.is_empty() {
            self.byte_idx = self.end_byte;
            return None;
        }
        self.byte_idx = self.byte_idx.saturating_add(slice.len());
        Some(slice)
    }
}

impl<'a> TextProvider<&'a [u8]> for BufferTextProvider<'a> {
    type I = BufferByteRangeChunks<'a>;

    fn text(&mut self, node: Node<'_>) -> Self::I {
        let len_bytes = self.buffer.rope().len_bytes();
        let start = node.start_byte().min(len_bytes);
        let end = node.end_byte().min(len_bytes);
        BufferByteRangeChunks {
            buffer: self.buffer,
            byte_idx: start,
            end_byte: end,
        }
    }
}

fn parse_buffer_rope(
    parser: &mut Parser,
    buffer: &Buffer,
    old_tree: Option<&Tree>,
) -> Result<Tree, SyntaxError> {
    parse_buffer_rope_with_options(parser, buffer, old_tree, None, None)
}

fn parse_buffer_rope_with_options(
    parser: &mut Parser,
    buffer: &Buffer,
    old_tree: Option<&Tree>,
    cancel_flag: Option<&AtomicBool>,
    timeout: Option<Duration>,
) -> Result<Tree, SyntaxError> {
    let rope = buffer.rope();
    let len_bytes = rope.len_bytes();
    if len_bytes > MAX_TREESITTER_BYTES
        || cancel_flag.is_some_and(|flag| flag.load(Ordering::Relaxed))
    {
        return Err(SyntaxError::ParseFailed);
    }
    let started = Instant::now();
    let mut callback = |byte_offset: usize, _point: Point| -> &[u8] {
        if byte_offset >= len_bytes {
            return &[];
        }
        let Some((chunk, chunk_byte_idx, _, _)) = rope.get_chunk_at_byte(byte_offset) else {
            return &[];
        };
        let rel = byte_offset.saturating_sub(chunk_byte_idx);
        chunk.as_bytes().get(rel..).unwrap_or(&[])
    };

    if cancel_flag.is_some() || timeout.is_some() {
        let mut progress = |_state: &tree_sitter::ParseState| -> bool {
            let cancelled = cancel_flag.is_some_and(|flag| flag.load(Ordering::Relaxed));
            let timed_out = timeout.is_some_and(|limit| started.elapsed() >= limit);
            cancelled || timed_out
        };
        let opts = ParseOptions::new().progress_callback(&mut progress);
        parser
            .parse_with_options(&mut callback, old_tree, Some(opts))
            .ok_or(SyntaxError::ParseFailed)
    } else {
        parser
            .parse_with_options(&mut callback, old_tree, None)
            .ok_or(SyntaxError::ParseFailed)
    }
}

#[derive(Clone, Copy, Debug)]
struct RawCapture {
    start: usize,
    end: usize,
    orig_len: usize,
    layer: u8,
    order: usize,
    group: HighlightGroup,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ByteSpan {
    start: usize,
    end: usize,
    group: HighlightGroup,
}

fn flatten_captures(mut captures: Vec<RawCapture>) -> Vec<ByteSpan> {
    if captures.is_empty() {
        return Vec::new();
    }

    let mut boundaries = Vec::with_capacity(captures.len().saturating_mul(2));
    for capture in &captures {
        boundaries.push(capture.start);
        boundaries.push(capture.end);
    }
    boundaries.sort_unstable();
    boundaries.dedup();

    captures.sort_unstable_by_key(|c| c.start);

    let mut active: Vec<RawCapture> = Vec::new();
    let mut next_idx = 0;
    let mut out: Vec<ByteSpan> = Vec::new();

    for window in boundaries.windows(2) {
        let [seg_start, seg_end] = *window else {
            continue;
        };
        if seg_start >= seg_end {
            continue;
        }

        while next_idx < captures.len() && captures[next_idx].start <= seg_start {
            if captures[next_idx].end > seg_start {
                active.push(captures[next_idx]);
            }
            next_idx += 1;
        }
        active.retain(|c| c.end > seg_start);

        let winner = active
            .iter()
            .max_by_key(|c| (Reverse(c.orig_len), c.layer, c.order));

        if let Some(best) = winner {
            if let Some(prev) = out.last_mut() {
                if prev.end == seg_start && prev.group == best.group {
                    prev.end = seg_end;
                    continue;
                }
            }
            out.push(ByteSpan {
                start: seg_start,
                end: seg_end,
                group: best.group,
            });
        }
    }

    out
}

struct CaptureCollector<'a> {
    buffer: &'a Buffer,
    vis_start: usize,
    vis_end: usize,
    next_order: usize,
    raw: Vec<RawCapture>,
}

impl<'a> CaptureCollector<'a> {
    fn new(buffer: &'a Buffer, vis_start: usize, vis_end: usize) -> Self {
        Self {
            buffer,
            vis_start,
            vis_end,
            next_order: 0,
            raw: Vec::new(),
        }
    }

    fn collect(&mut self, cursor: &mut QueryCursor, spec: &LanguageSpec, tree: &Tree, layer: u8) {
        cursor.set_byte_range(self.vis_start..self.vis_end);
        let provider = BufferTextProvider {
            buffer: self.buffer,
        };
        let mut captures = cursor.captures(&spec.config.query, tree.root_node(), provider);
        while let Some((mat, capture_idx)) = captures.next() {
            let Some(capture) = mat.captures.get(*capture_idx) else {
                continue;
            };
            let node = capture.node;
            let orig_start = node.start_byte();
            let orig_end = node.end_byte();
            if orig_end <= self.vis_start || orig_start >= self.vis_end || orig_start >= orig_end {
                continue;
            }
            let Some(group) = spec.group_for_capture(capture.index, node) else {
                continue;
            };
            let start = orig_start.max(self.vis_start);
            let end = orig_end.min(self.vis_end);
            if start >= end {
                continue;
            }
            let order = self.next_order;
            self.next_order = self.next_order.saturating_add(1);
            self.raw.push(RawCapture {
                start,
                end,
                orig_len: orig_end.saturating_sub(orig_start),
                layer,
                order,
                group,
            });
        }
    }
}

fn inline_included_ranges(cursor: &mut TreeCursor<'_>) -> Vec<tree_sitter::Range> {
    let mut range = cursor.node().range();
    let mut ranges = Vec::new();
    if cursor.goto_first_child() {
        loop {
            let child = cursor.node();
            if child.is_named() {
                let child_range = child.range();
                if range.start_byte < child_range.start_byte {
                    ranges.push(tree_sitter::Range {
                        start_byte: range.start_byte,
                        start_point: range.start_point,
                        end_byte: child_range.start_byte,
                        end_point: child_range.start_point,
                    });
                }
                if child_range.end_byte > range.start_byte {
                    range.start_byte = child_range.end_byte;
                    range.start_point = child_range.end_point;
                }
            }
            if !cursor.goto_next_sibling() {
                break;
            }
        }
        cursor.goto_parent();
    }
    if range.start_byte < range.end_byte {
        ranges.push(range);
    }
    ranges
}

fn collect_visible_markdown_inline_ranges(
    tree: &Tree,
    vis_start: usize,
    vis_end: usize,
) -> Vec<Vec<tree_sitter::Range>> {
    let mut out = Vec::new();
    let mut cursor = tree.walk();
    let mut ascending = false;

    loop {
        let node = cursor.node();
        if !ascending {
            if node.start_byte() >= vis_end {
                if !cursor.goto_parent() {
                    break;
                }
                ascending = true;
                continue;
            }
            if node.end_byte() > vis_start {
                let kind = node.kind();
                if kind == "inline" || kind == "pipe_table_cell" {
                    let ranges = inline_included_ranges(&mut cursor);
                    if !ranges.is_empty() {
                        out.push(ranges);
                    }
                    ascending = true;
                    continue;
                }
                let descended = if node.start_byte() < vis_start {
                    cursor.goto_first_child_for_byte(vis_start).is_some()
                } else {
                    cursor.goto_first_child()
                };
                if descended {
                    continue;
                }
            }
        }

        if node.end_byte() < vis_end && cursor.goto_next_sibling() {
            ascending = false;
        } else if cursor.goto_parent() {
            ascending = true;
        } else {
            break;
        }
    }

    out
}

fn push_split_spans(
    buffer: &Buffer,
    start: Position,
    end: Position,
    visible: Range,
    group: HighlightGroup,
    out: &mut Vec<Span>,
) {
    let start = start.max(visible.start);
    let end = end.min(visible.end);
    if start >= end {
        return;
    }

    if start.line == end.line {
        let line_len = buffer.line_grapheme_len(start.line);
        let col_start = start.col_grapheme.min(line_len);
        let col_end = end.col_grapheme.min(line_len);
        if col_start < col_end {
            out.push(Span::new(
                Range::new(
                    Position::new(start.line, col_start),
                    Position::new(start.line, col_end),
                ),
                group,
            ));
        }
        return;
    }

    let max_line = buffer.len_lines().saturating_sub(1);
    let last_line = end.line.min(max_line);
    for line in start.line..=last_line {
        let line_len = buffer.line_grapheme_len(line);
        let col_start = if line == start.line {
            start.col_grapheme.min(line_len)
        } else {
            0
        };
        let col_end = if line == end.line {
            end.col_grapheme.min(line_len)
        } else {
            line_len
        };
        if col_start < col_end {
            let span_start = Position::new(line, col_start).max(visible.start);
            let span_end = Position::new(line, col_end).min(visible.end);
            if span_start < span_end {
                out.push(Span::new(Range::new(span_start, span_end), group));
            }
        }
    }
}

/// Stateful incremental tree-sitter highlighter attached to a buffer.
///
/// Caches the parsed syntax tree and only executes highlight queries across the visible
/// viewport range so large (>50 MB) files render smoothly at 60fps.
pub struct Highlighter {
    language: LanguageId,
    parser: Parser,
    inline_parser: Option<Parser>,
    cursor: QueryCursor,
    last_version: Option<u64>,
    tree: Option<Tree>,
    inline_tree_cache: LruCache<(u64, usize, usize), Tree>,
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
        let cap = NonZeroUsize::new(MAX_MD_INLINE_CACHE).unwrap_or(NonZeroUsize::MIN);
        let mut highlighter = Self {
            language: LanguageId::PlainText,
            parser: Parser::new(),
            inline_parser: None,
            cursor: QueryCursor::new(),
            last_version: None,
            tree: None,
            inline_tree_cache: LruCache::new(cap),
        };
        highlighter.set_language(language)?;
        Ok(highlighter)
    }

    /// Returns the currently configured [`LanguageId`].
    #[must_use]
    pub const fn language(&self) -> LanguageId {
        self.language
    }

    /// Returns the buffer revision matched by the cached syntax tree, if any.
    #[must_use]
    pub const fn cached_version(&self) -> Option<u64> {
        self.last_version
    }

    /// Switches the highlighter to a different language, discarding any cached tree.
    ///
    /// # Errors
    ///
    /// Returns [`SyntaxError`] if the new grammar or highlight query fails to initialize.
    pub fn set_language(&mut self, language: LanguageId) -> Result<(), SyntaxError> {
        if language == LanguageId::PlainText {
            self.parser.reset();
            self.inline_parser = None;
            self.language = LanguageId::PlainText;
            self.tree = None;
            self.last_version = None;
            self.inline_tree_cache.clear();
            return Ok(());
        }

        let Some(spec) = language_spec(language)? else {
            self.parser.reset();
            self.inline_parser = None;
            self.language = language;
            self.tree = None;
            self.last_version = None;
            self.inline_tree_cache.clear();
            return Ok(());
        };
        let mut next_inline = None;
        if language == LanguageId::Markdown {
            let inline_spec = markdown_inline_spec()?;
            let mut inline = Parser::new();
            inline
                .set_language(&inline_spec.config.language)
                .map_err(|err| SyntaxError::GrammarInit {
                    language: "markdown_inline",
                    reason: err.to_string(),
                })?;
            next_inline = Some(inline);
        }

        self.parser.reset();
        self.parser
            .set_language(&spec.config.language)
            .map_err(|err| SyntaxError::GrammarInit {
                language: language.display_name(),
                reason: err.to_string(),
            })?;

        self.inline_parser = next_inline;
        self.language = language;
        self.tree = None;
        self.last_version = None;
        self.inline_tree_cache.clear();
        Ok(())
    }

    /// Applies an incremental [`TreeEdit`] to the cached syntax tree before re-parsing `buffer`.
    ///
    /// # Errors
    ///
    /// Returns [`SyntaxError`] if incremental re-parsing fails.
    pub fn apply_edit(&mut self, buffer: &Buffer, edit: TreeEdit) -> Result<(), SyntaxError> {
        self.apply_edits_with_cancel(buffer, &[edit], None, None)
    }

    /// Applies a sequence of [`TreeEdit`]s and re-parses `buffer`, honoring optional cancellation
    /// flag and parse timeout.
    ///
    /// # Errors
    ///
    /// Returns [`SyntaxError`] if incremental re-parsing fails, times out, or is cancelled.
    pub fn apply_edits_with_cancel(
        &mut self,
        buffer: &Buffer,
        edits: &[TreeEdit],
        cancel_flag: Option<&AtomicBool>,
        timeout: Option<Duration>,
    ) -> Result<(), SyntaxError> {
        if matches!(language_spec(self.language), Ok(None))
            || buffer.len_bytes() > MAX_TREESITTER_BYTES
        {
            self.tree = None;
            self.last_version = Some(buffer.version());
            self.inline_tree_cache.clear();
            return Ok(());
        }
        if cancel_flag.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            return Err(SyntaxError::ParseFailed);
        }

        if let Some(tree) = self.tree.as_mut() {
            for edit in edits {
                let input_edit = InputEdit {
                    start_byte: edit.start_byte,
                    old_end_byte: edit.old_end_byte,
                    new_end_byte: edit.new_end_byte,
                    start_position: Point::new(edit.start_point.0, edit.start_point.1),
                    old_end_position: Point::new(edit.old_end_point.0, edit.old_end_point.1),
                    new_end_position: Point::new(edit.new_end_point.0, edit.new_end_point.1),
                };
                tree.edit(&input_edit);
            }
        }
        self.inline_tree_cache.clear();

        match parse_buffer_rope_with_options(
            &mut self.parser,
            buffer,
            self.tree.as_ref(),
            cancel_flag,
            timeout,
        ) {
            Ok(new_tree) => {
                self.tree = Some(new_tree);
                self.last_version = Some(buffer.version());
                Ok(())
            }
            Err(err) => {
                if cancel_flag.is_some_and(|f| f.load(Ordering::Relaxed)) {
                    return Err(err);
                }
                self.tree = None;
                self.last_version = None;
                Err(err)
            }
        }
    }

    /// Synchronizes the syntax tree to `buffer.version()`, automatically using contiguous
    /// [`Buffer::edits_since`] deltas for fast incremental Tree-sitter updates when available.
    ///
    /// # Errors
    ///
    /// Returns [`SyntaxError`] if parsing fails, times out, or is cancelled.
    pub fn sync_tree_from_buffer(
        &mut self,
        buffer: &Buffer,
        cancel_flag: Option<&AtomicBool>,
        timeout: Option<Duration>,
    ) -> Result<(), SyntaxError> {
        if self.language == LanguageId::PlainText || buffer.is_empty() {
            return Ok(());
        }
        if matches!(language_spec(self.language), Ok(None))
            || buffer.len_bytes() > MAX_TREESITTER_BYTES
        {
            self.tree = None;
            self.last_version = Some(buffer.version());
            self.inline_tree_cache.clear();
            return Ok(());
        }
        if cancel_flag.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            return Err(SyntaxError::ParseFailed);
        }

        let target_ver = buffer.version();
        if self.tree.is_some() && self.last_version == Some(target_ver) {
            return Ok(());
        }

        if let (Some(prev_ver), true) = (self.last_version, self.tree.is_some()) {
            if let Some(batches) = buffer.edits_since(prev_ver) {
                let mut tree_edits = Vec::new();
                for batch in batches {
                    for edit in &batch.edits {
                        tree_edits.push(TreeEdit::from(edit));
                    }
                }
                return self.apply_edits_with_cancel(buffer, &tree_edits, cancel_flag, timeout);
            }
        }

        self.inline_tree_cache.clear();
        match parse_buffer_rope_with_options(
            &mut self.parser,
            buffer,
            None,
            cancel_flag,
            timeout,
        ) {
            Ok(new_tree) => {
                self.tree = Some(new_tree);
                self.last_version = Some(target_ver);
                Ok(())
            }
            Err(err) => {
                self.tree = None;
                self.last_version = None;
                Err(err)
            }
        }
    }

    /// Queries highlight [`Span`]s strictly from an already up-to-date syntax tree (or lexical
    /// fallback for non-Tree-sitter / oversized buffers) WITHOUT invoking a Tree-sitter parse.
    #[must_use]
    pub fn query_visible_cached(
        &mut self,
        buffer: &Buffer,
        visible: Range,
    ) -> Option<Vec<Span>> {
        if self.language == LanguageId::PlainText || buffer.is_empty() {
            return Some(Vec::new());
        }

        let visible = visible.normalized();
        if visible.is_empty() || visible.start.line >= buffer.len_lines() {
            return Some(Vec::new());
        }

        let spec = match language_spec(self.language) {
            Ok(Some(_)) if buffer.len_bytes() > MAX_TREESITTER_BYTES => {
                return Some(crate::lexical::highlight_lexical_lines(
                    buffer,
                    visible,
                    self.language,
                ));
            }
            Ok(Some(spec)) => spec,
            Ok(None) => {
                return Some(crate::lexical::highlight_lexical_lines(
                    buffer,
                    visible,
                    self.language,
                ));
            }
            Err(_) => return Some(Vec::new()),
        };

        if self.last_version != Some(buffer.version()) || self.tree.is_none() {
            return None;
        }

        let tree = self.tree.as_ref()?;
        Some(Self::collect_spans_from_tree(
            &mut self.cursor,
            self.inline_parser.as_mut(),
            &mut self.inline_tree_cache,
            self.language,
            spec,
            tree,
            buffer,
            visible,
        ))
    }

    /// Ensures the cached syntax tree is up to date with `buffer.version()` (incrementally via
    /// [`Buffer::edits_since`] when contiguous) and returns highlight [`Span`]s restricted to `visible`.
    #[must_use]
    pub fn highlight_range(&mut self, buffer: &Buffer, visible: Range) -> Vec<Span> {
        if self.language == LanguageId::PlainText || buffer.is_empty() {
            return Vec::new();
        }

        let visible = visible.normalized();
        if visible.is_empty() || visible.start.line >= buffer.len_lines() {
            return Vec::new();
        }

        let spec = match language_spec(self.language) {
            Ok(Some(_)) if buffer.len_bytes() > MAX_TREESITTER_BYTES => {
                return crate::lexical::highlight_lexical_lines(buffer, visible, self.language);
            }
            Ok(Some(spec)) => spec,
            Ok(None) => {
                return crate::lexical::highlight_lexical_lines(buffer, visible, self.language);
            }
            Err(err) => {
                tracing::warn!(
                    language = self.language.display_name(),
                    error = %err,
                    "failed to resolve language highlight spec"
                );
                return Vec::new();
            }
        };

        if let Err(err) = self.sync_tree_from_buffer(buffer, None, None) {
            tracing::warn!(
                language = self.language.display_name(),
                error = %err,
                "failed to parse buffer for syntax highlighting"
            );
            return Vec::new();
        }

        let Some(tree) = self.tree.as_ref() else {
            return Vec::new();
        };

        Self::collect_spans_from_tree(
            &mut self.cursor,
            self.inline_parser.as_mut(),
            &mut self.inline_tree_cache,
            self.language,
            spec,
            tree,
            buffer,
            visible,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn collect_spans_from_tree(
        cursor: &mut QueryCursor,
        inline_parser: Option<&mut Parser>,
        inline_cache: &mut LruCache<(u64, usize, usize), Tree>,
        language: LanguageId,
        spec: &LanguageSpec,
        tree: &Tree,
        buffer: &Buffer,
        visible: Range,
    ) -> Vec<Span> {
        let len_bytes = buffer.len_bytes();
        let vis_start = buffer.pos_to_byte(visible.start).min(len_bytes);
        let vis_end = if visible.end.line >= buffer.len_lines() {
            len_bytes
        } else {
            buffer.pos_to_byte(visible.end).min(len_bytes)
        };
        if vis_start >= vis_end {
            return Vec::new();
        }

        let mut collector = CaptureCollector::new(buffer, vis_start, vis_end);
        collector.collect(cursor, spec, tree, 0);

        if language == LanguageId::Markdown {
            if let (Ok(inline_spec), Some(inline_p)) = (markdown_inline_spec(), inline_parser) {
                let ver = buffer.version();
                let inline_range_sets =
                    collect_visible_markdown_inline_ranges(tree, vis_start, vis_end);
                for ranges in inline_range_sets {
                    let key_start = ranges.first().map_or(0, |r| r.start_byte);
                    let key_end = ranges.last().map_or(0, |r| r.end_byte);
                    let cache_key = (ver, key_start, key_end);
                    if let Some(cached_inline) = inline_cache.get(&cache_key) {
                        collector.collect(cursor, inline_spec, cached_inline, 1);
                        continue;
                    }
                    if inline_p.set_included_ranges(&ranges).is_ok() {
                        if let Ok(inline_tree) = parse_buffer_rope(inline_p, buffer, None) {
                            collector.collect(cursor, inline_spec, &inline_tree, 1);
                            inline_cache.put(cache_key, inline_tree);
                        }
                    }
                }
                let _ = inline_p.set_included_ranges(&[]);
            }
        }

        let byte_spans = flatten_captures(collector.raw);
        let mut spans = Vec::with_capacity(byte_spans.len());
        for seg in byte_spans {
            let start = buffer.byte_to_pos(seg.start);
            let end = buffer.byte_to_pos(seg.end);
            push_split_spans(buffer, start, end, visible, seg.group, &mut spans);
        }
        spans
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
    if language == LanguageId::PlainText || buffer.is_empty() {
        return Vec::new();
    }
    match Highlighter::new(language) {
        Ok(mut highlighter) => highlighter.highlight_range(buffer, visible),
        Err(err) => {
            tracing::warn!(
                language = language.display_name(),
                error = %err,
                "failed to create highlighter"
            );
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use vimrs_core::{BufferId, Edit, Transaction};

    use super::*;

    fn span_texts(buffer: &Buffer, spans: &[Span]) -> Vec<(String, HighlightGroup)> {
        spans
            .iter()
            .map(|span| (buffer.slice_range(span.range), span.group))
            .collect()
    }

    fn assert_spans_well_formed(spans: &[Span], visible: Range) {
        let vis = visible.normalized();
        for pair in spans.windows(2) {
            assert!(
                pair[0].range.end <= pair[1].range.start,
                "spans must be sorted and non-overlapping: {:?} vs {:?}",
                pair[0],
                pair[1]
            );
        }
        for span in spans {
            assert_eq!(
                span.range.start.line, span.range.end.line,
                "span must be single-line: {span:?}"
            );
            assert!(
                span.range.start < span.range.end,
                "span must be non-empty: {span:?}"
            );
            assert!(
                span.range.start >= vis.start && span.range.end <= vis.end,
                "span {span:?} escaped visible range {vis:?}"
            );
        }
    }

    #[test]
    fn init_all_supported_languages_and_switch_cleanly() {
        for lang in [
            LanguageId::Rust,
            LanguageId::Markdown,
            LanguageId::Toml,
            LanguageId::Json,
            LanguageId::PlainText,
        ] {
            let hl = Highlighter::new(lang).expect("language grammar & query must compile");
            assert_eq!(hl.language(), lang);
            assert!(!hl.has_tree());
        }

        let mut hl = Highlighter::new(LanguageId::Rust).unwrap();
        hl.set_language(LanguageId::Markdown).unwrap();
        assert_eq!(hl.language(), LanguageId::Markdown);
        assert!(!hl.has_tree());

        hl.set_language(LanguageId::PlainText).unwrap();
        assert_eq!(hl.language(), LanguageId::PlainText);
        assert!(!hl.has_tree());
    }

    #[test]
    fn capture_name_mapping_covers_core_groups() {
        assert_eq!(
            map_capture_name("comment.documentation"),
            Some(HighlightGroup::Comment)
        );
        assert_eq!(map_capture_name("keyword"), Some(HighlightGroup::Keyword));
        assert_eq!(
            map_capture_name("function.method"),
            Some(HighlightGroup::Function)
        );
        assert_eq!(
            map_capture_name("function.macro"),
            Some(HighlightGroup::Macro)
        );
        assert_eq!(map_capture_name("type.builtin"), Some(HighlightGroup::Type));
        assert_eq!(map_capture_name("string"), Some(HighlightGroup::String));
        assert_eq!(
            map_capture_name("string.escape"),
            Some(HighlightGroup::Escape)
        );
        assert_eq!(
            map_capture_name("string.special.key"),
            Some(HighlightGroup::Property)
        );
        assert_eq!(map_capture_name("number"), Some(HighlightGroup::Number));
        assert_eq!(map_capture_name("boolean"), Some(HighlightGroup::Boolean));
        assert_eq!(
            map_capture_name("attribute"),
            Some(HighlightGroup::Attribute)
        );
        assert_eq!(map_capture_name("label"), Some(HighlightGroup::Label));
        assert_eq!(
            map_capture_name("text.title"),
            Some(HighlightGroup::Heading)
        );
        assert_eq!(
            map_capture_name("text.emphasis"),
            Some(HighlightGroup::Emphasis)
        );
        assert_eq!(
            map_capture_name("text.strong"),
            Some(HighlightGroup::Strong)
        );
        assert_eq!(map_capture_name("text.uri"), Some(HighlightGroup::Link));
        assert_eq!(map_capture_name("text.literal"), Some(HighlightGroup::Code));
        assert_eq!(map_capture_name("none"), None);
        assert_eq!(map_capture_name("_internal"), None);
    }

    #[test]
    fn flatten_captures_prefers_innermost_then_layer_then_order() {
        let captures = vec![
            // Outer string 0..14 with inner escape 6..8
            RawCapture {
                start: 0,
                end: 14,
                orig_len: 14,
                layer: 0,
                order: 0,
                group: HighlightGroup::String,
            },
            RawCapture {
                start: 6,
                end: 8,
                orig_len: 2,
                layer: 0,
                order: 1,
                group: HighlightGroup::Escape,
            },
            // Identical range 20..25 overridden by later order
            RawCapture {
                start: 20,
                end: 25,
                orig_len: 5,
                layer: 0,
                order: 2,
                group: HighlightGroup::Property,
            },
            RawCapture {
                start: 20,
                end: 25,
                orig_len: 5,
                layer: 0,
                order: 3,
                group: HighlightGroup::Function,
            },
        ];

        let flat = flatten_captures(captures);
        assert_eq!(
            flat,
            vec![
                ByteSpan {
                    start: 0,
                    end: 6,
                    group: HighlightGroup::String,
                },
                ByteSpan {
                    start: 6,
                    end: 8,
                    group: HighlightGroup::Escape,
                },
                ByteSpan {
                    start: 8,
                    end: 14,
                    group: HighlightGroup::String,
                },
                ByteSpan {
                    start: 20,
                    end: 25,
                    group: HighlightGroup::Function,
                },
            ]
        );
    }

    #[test]
    fn highlights_rust_code() {
        let src = r#"// Greeting module
#[derive(Debug)]
pub struct User {
    name: String,
}

pub fn greet<'a>(user: &'a User) -> bool {
    let count: usize = 42;
    println!("hello\n{}", user.name);
    count > 0 && true
}"#;
        let mut buf = Buffer::from_text(BufferId(1), src);
        buf.set_path(Some(PathBuf::from("main.rs")));

        let visible = Range::lines(0, buf.len_lines());
        let spans = highlight(&buf, visible);
        assert_spans_well_formed(&spans, visible);

        let tokens = span_texts(&buf, &spans);
        assert!(tokens
            .iter()
            .any(|(t, g)| t == "// Greeting module" && *g == HighlightGroup::Comment));
        assert!(tokens.iter().any(|(_, g)| *g == HighlightGroup::Attribute));
        assert!(tokens
            .iter()
            .any(|(t, g)| t == "pub" && *g == HighlightGroup::Keyword));
        assert!(tokens
            .iter()
            .any(|(t, g)| t == "fn" && *g == HighlightGroup::Keyword));
        assert!(tokens
            .iter()
            .any(|(t, g)| t == "greet" && *g == HighlightGroup::Function));
        assert!(tokens
            .iter()
            .any(|(t, g)| t == "User" && *g == HighlightGroup::Type));
        assert!(tokens
            .iter()
            .any(|(t, g)| t == "usize" && *g == HighlightGroup::Type));
        assert!(tokens
            .iter()
            .any(|(t, g)| t == "42" && *g == HighlightGroup::Number));
        assert!(tokens
            .iter()
            .any(|(t, g)| t == "true" && *g == HighlightGroup::Boolean));
        assert!(tokens
            .iter()
            .any(|(t, g)| t == "println!" && *g == HighlightGroup::Macro));
        assert!(tokens
            .iter()
            .any(|(t, g)| t == "\\n" && *g == HighlightGroup::Escape));
        assert!(tokens
            .iter()
            .any(|(t, g)| t == "a" && *g == HighlightGroup::Label));
        assert!(tokens
            .iter()
            .any(|(t, g)| t == "name" && *g == HighlightGroup::Property));
    }

    #[test]
    fn highlights_markdown_block_and_inline() {
        let src = "# Vimrs Heading\n\nA *italic* and **bold** word with `code` and [link](https://example.com).\n\n```rust\nlet x = 1;\n```\n";
        let buf = Buffer::from_text(BufferId(2), src);
        let visible = Range::lines(0, buf.len_lines());

        let spans = highlight_with_language(&buf, LanguageId::Markdown, visible);
        assert_spans_well_formed(&spans, visible);

        let tokens = span_texts(&buf, &spans);
        assert!(tokens
            .iter()
            .any(|(t, g)| t.contains("Vimrs Heading") && *g == HighlightGroup::Heading));
        assert!(tokens
            .iter()
            .any(|(t, g)| t == "italic" && *g == HighlightGroup::Emphasis));
        assert!(tokens
            .iter()
            .any(|(t, g)| t == "bold" && *g == HighlightGroup::Strong));
        assert!(tokens
            .iter()
            .any(|(t, g)| t == "code" && *g == HighlightGroup::Code));
        assert!(tokens
            .iter()
            .any(|(t, g)| t == "https://example.com" && *g == HighlightGroup::Link));
        assert!(tokens
            .iter()
            .any(|(t, g)| t.contains("let x = 1;") && *g == HighlightGroup::Code));
    }

    #[test]
    fn highlights_toml() {
        let src = "# Config file\n[editor]\ntabstop = 4\nwrap = false\nfont = \"Monospace\"\n";
        let buf = Buffer::from_text(BufferId(3), src);
        let visible = Range::lines(0, buf.len_lines());

        let spans = highlight_with_language(&buf, LanguageId::Toml, visible);
        assert_spans_well_formed(&spans, visible);

        let tokens = span_texts(&buf, &spans);
        assert!(tokens
            .iter()
            .any(|(t, g)| t == "# Config file" && *g == HighlightGroup::Comment));
        assert!(tokens
            .iter()
            .any(|(t, g)| t == "editor" && *g == HighlightGroup::Type));
        assert!(tokens
            .iter()
            .any(|(t, g)| t == "tabstop" && *g == HighlightGroup::Property));
        assert!(tokens
            .iter()
            .any(|(t, g)| t == "4" && *g == HighlightGroup::Number));
        assert!(tokens
            .iter()
            .any(|(t, g)| t == "false" && *g == HighlightGroup::Boolean));
        assert!(tokens
            .iter()
            .any(|(t, g)| t == "\"Monospace\"" && *g == HighlightGroup::String));
    }

    #[test]
    fn highlights_json() {
        let src = "{\n  \"name\": \"vimrs\",\n  \"count\": 10,\n  \"enabled\": true,\n  \"extra\": null\n}\n";
        let buf = Buffer::from_text(BufferId(4), src);
        let visible = Range::lines(0, buf.len_lines());

        let spans = highlight_with_language(&buf, LanguageId::Json, visible);
        assert_spans_well_formed(&spans, visible);

        let tokens = span_texts(&buf, &spans);
        assert!(tokens
            .iter()
            .any(|(t, g)| t == "\"name\"" && *g == HighlightGroup::Property));
        assert!(tokens
            .iter()
            .any(|(t, g)| t == "\"vimrs\"" && *g == HighlightGroup::String));
        assert!(tokens
            .iter()
            .any(|(t, g)| t == "10" && *g == HighlightGroup::Number));
        assert!(tokens
            .iter()
            .any(|(t, g)| t == "true" && *g == HighlightGroup::Boolean));
        assert!(tokens
            .iter()
            .any(|(t, g)| t == "null" && *g == HighlightGroup::Constant));
    }

    #[test]
    fn plain_text_returns_empty_spans() {
        let buf = Buffer::from_text(BufferId(5), "fn main() { let x = 1; }");
        let spans = highlight_with_language(&buf, LanguageId::PlainText, Range::lines(0, 1));
        assert!(spans.is_empty());
    }

    #[test]
    fn visible_range_scoping_excludes_outside_lines_and_splits_multiline_comments() {
        let mut lines = Vec::new();
        lines.push(String::from("/* multiline comment start"));
        for i in 1..100 {
            lines.push(format!(" * comment line {i}"));
        }
        lines.push(String::from(" */"));
        for i in 0..200 {
            lines.push(format!("fn func_{i}() -> usize {{ {i} }}"));
        }
        let text = lines.join("\n");
        let buf = Buffer::from_text(BufferId(6), &text);

        let mut hl = Highlighter::new(LanguageId::Rust).unwrap();

        // Viewport strictly inside the multi-line block comment (lines 40..50).
        let comment_vis = Range::lines(40, 50);
        let comment_spans = hl.highlight_range(&buf, comment_vis);
        assert!(hl.has_tree());
        assert_spans_well_formed(&comment_spans, comment_vis);
        assert_eq!(comment_spans.len(), 10);
        for (offset, span) in comment_spans.iter().enumerate() {
            assert_eq!(span.range.start.line, 40 + offset);
            assert_eq!(span.group, HighlightGroup::Comment);
        }

        // Viewport strictly inside the functions block (lines 150..160).
        let code_vis = Range::lines(150, 160);
        let code_spans = hl.highlight_range(&buf, code_vis);
        assert_spans_well_formed(&code_spans, code_vis);
        assert!(!code_spans.is_empty());
        assert!(code_spans
            .iter()
            .all(|s| s.range.start.line >= 150 && s.range.end.line < 160));
        let tokens = span_texts(&buf, &code_spans);
        assert!(tokens
            .iter()
            .any(|(t, g)| t == "fn" && *g == HighlightGroup::Keyword));
        assert!(tokens
            .iter()
            .any(|(t, g)| t == "func_49" && *g == HighlightGroup::Function));
        assert!(!tokens.iter().any(|(t, _)| t == "func_0" || t == "func_199"));
    }

    #[test]
    fn incremental_apply_edit_updates_syntax_tree() {
        let mut buf = Buffer::from_text(BufferId(7), "let value = 123;\n");
        let mut hl = Highlighter::new(LanguageId::Rust).unwrap();

        let vis = Range::lines(0, 2);
        let initial = hl.highlight_range(&buf, vis);
        assert!(hl.has_tree());
        assert!(span_texts(&buf, &initial)
            .iter()
            .any(|(t, g)| t == "123" && *g == HighlightGroup::Number));

        // Replace `123` (bytes 12..15) with `"hello"` (bytes 12..19).
        let tx = Transaction::single(
            Edit::replace(
                Range::new(Position::new(0, 12), Position::new(0, 15)),
                "\"hello\"",
            ),
            Position::new(0, 12),
            Position::new(0, 19),
        );
        buf.apply(tx).unwrap();

        let edit = TreeEdit {
            start_byte: 12,
            old_end_byte: 15,
            new_end_byte: 19,
            start_point: (0, 12),
            old_end_point: (0, 15),
            new_end_point: (0, 19),
        };
        hl.apply_edit(&buf, edit).unwrap();

        let updated = hl.highlight_range(&buf, vis);
        assert_spans_well_formed(&updated, vis);
        let tokens = span_texts(&buf, &updated);
        assert!(tokens
            .iter()
            .any(|(t, g)| t == "\"hello\"" && *g == HighlightGroup::String));
        assert!(!tokens.iter().any(|(t, _)| t == "123"));
    }

    #[test]
    fn highlights_unicode_thai_and_emoji_with_grapheme_columns() {
        // Line 0: `let msg = "สวัสดีครับ 👨‍👩‍👧‍👦 👍🏽"; // น้ำแข็ง ก้`
        let src = "let msg = \"สวัสดีครับ 👨‍👩‍👧‍👦 👍🏽\"; // น้ำแข็ง ก้\n";
        let buf = Buffer::from_text(BufferId(8), src);
        let vis = Range::lines(0, 2);

        let spans = highlight_with_language(&buf, LanguageId::Rust, vis);
        assert_spans_well_formed(&spans, vis);

        let tokens = span_texts(&buf, &spans);
        let str_span = spans
            .iter()
            .find(|s| s.group == HighlightGroup::String)
            .expect("expected string span");
        assert_eq!(buf.slice_range(str_span.range), "\"สวัสดีครับ 👨‍👩‍👧‍👦 👍🏽\"");
        // Verify grapheme column math: `let msg = ` is 10 graphemes;
        // `"`, ส, วั, ส, ดี, ค, รั, บ, ' ', 👨‍👩‍👧‍👦, ' ', 👍🏽, `"` = 13 graphemes -> 10..23.
        assert_eq!(str_span.range.start, Position::new(0, 10));
        assert_eq!(str_span.range.end, Position::new(0, 23));

        assert!(tokens
            .iter()
            .any(|(t, g)| t == "// น้ำแข็ง ก้" && *g == HighlightGroup::Comment));
    }

    #[test]
    fn version_change_without_apply_edit_refreshes_tree_and_undo() {
        let mut buf = Buffer::from_text(BufferId(9), "let x = 1;\n");
        let mut hl = Highlighter::new(LanguageId::Rust).unwrap();
        let vis = Range::lines(0, 2);

        let before = hl.highlight_range(&buf, vis);
        assert!(span_texts(&buf, &before)
            .iter()
            .any(|(t, g)| t == "1" && *g == HighlightGroup::Number));

        // Mutate buffer without calling `apply_edit` — `highlight_range` must detect version change.
        let tx = Transaction::single(
            Edit::replace(Range::new(Position::new(0, 8), Position::new(0, 9)), "true"),
            Position::new(0, 8),
            Position::new(0, 12),
        );
        buf.apply(tx).unwrap();

        let after_edit = hl.highlight_range(&buf, vis);
        assert_spans_well_formed(&after_edit, vis);
        assert!(span_texts(&buf, &after_edit)
            .iter()
            .any(|(t, g)| t == "true" && *g == HighlightGroup::Boolean));

        // Undo and verify syntax updates back cleanly.
        assert!(buf.undo().is_some());
        let after_undo = hl.highlight_range(&buf, vis);
        assert_spans_well_formed(&after_undo, vis);
        assert!(span_texts(&buf, &after_undo)
            .iter()
            .any(|(t, g)| t == "1" && *g == HighlightGroup::Number));
    }

    #[test]
    fn markdown_large_document_scopes_inline_highlighting_to_visible_lines() {
        let mut lines = Vec::with_capacity(2000);
        for i in 0..2000 {
            if i % 20 == 0 {
                lines.push(format!("## Section {i}"));
            } else {
                lines.push(format!(
                    "Line {i} has **bold_{i}**, *em_{i}*, `code_{i}`, and [link](https://example.com/{i})."
                ));
            }
        }
        let text = lines.join("\n");
        let buf = Buffer::from_text(BufferId(10), &text);
        let mut hl = Highlighter::new(LanguageId::Markdown).unwrap();

        let vis = Range::lines(1000, 1060);
        let spans = hl.highlight_range(&buf, vis);
        assert_spans_well_formed(&spans, vis);
        assert!(spans
            .iter()
            .all(|s| s.range.start.line >= 1000 && s.range.end.line < 1060));

        let tokens = span_texts(&buf, &spans);
        assert!(tokens
            .iter()
            .any(|(t, g)| t.contains("Section 1000") && *g == HighlightGroup::Heading));
        assert!(tokens
            .iter()
            .any(|(t, g)| t == "bold_1001" && *g == HighlightGroup::Strong));
        assert!(tokens
            .iter()
            .any(|(t, g)| t == "em_1001" && *g == HighlightGroup::Emphasis));
        assert!(tokens
            .iter()
            .any(|(t, g)| t == "code_1001" && *g == HighlightGroup::Code));
        assert!(tokens
            .iter()
            .any(|(t, g)| t == "https://example.com/1001" && *g == HighlightGroup::Link));
        assert!(!tokens
            .iter()
            .any(|(t, _)| t == "bold_1" || t == "bold_1999"));
    }

    #[test]
    fn handles_empty_reversed_partial_and_out_of_bounds_visible_ranges() {
        let empty_buf = Buffer::new(BufferId(11));
        let mut hl = Highlighter::new(LanguageId::Rust).unwrap();
        assert!(hl
            .highlight_range(&empty_buf, Range::lines(0, 10))
            .is_empty());

        let buf = Buffer::from_text(BufferId(12), "pub fn alpha() -> i32 { 7 }\n");
        // Empty visible range
        assert!(hl
            .highlight_range(&buf, Range::new(Position::new(0, 4), Position::new(0, 4)))
            .is_empty());
        // Out-of-bounds visible range
        assert!(hl.highlight_range(&buf, Range::lines(50, 100)).is_empty());

        // Reversed visible range normalizes cleanly
        let rev = Range::new(Position::new(0, 12), Position::new(0, 0));
        let rev_spans = hl.highlight_range(&buf, rev);
        assert_spans_well_formed(&rev_spans, rev);
        let rev_tokens = span_texts(&buf, &rev_spans);
        assert!(rev_tokens
            .iter()
            .any(|(t, g)| t == "pub" && *g == HighlightGroup::Keyword));
        assert!(rev_tokens
            .iter()
            .any(|(t, g)| t == "fn" && *g == HighlightGroup::Keyword));
        assert!(rev_tokens
            .iter()
            .any(|(t, g)| t == "alpha" && *g == HighlightGroup::Function));

        // Partial line visible range clamps cleanly (`fn al` -> cols 4..9)
        let partial = Range::new(Position::new(0, 4), Position::new(0, 9));
        let partial_spans = hl.highlight_range(&buf, partial);
        assert_spans_well_formed(&partial_spans, partial);
        let partial_tokens = span_texts(&buf, &partial_spans);
        assert!(partial_tokens
            .iter()
            .any(|(t, g)| t == "fn" && *g == HighlightGroup::Keyword));
        assert!(partial_tokens
            .iter()
            .any(|(t, g)| t == "al" && *g == HighlightGroup::Function));
    }

    #[test]
    fn streams_multi_chunk_rope_with_predicates_and_unicode() {
        // Generate > 32 KB of Rust code so `ropey::Rope` spans dozens of internal chunks,
        // exercising both chunk streaming in `parse_buffer_rope` and `BufferTextProvider`
        // for `#match?` predicates on constants/constructors/types across chunk boundaries.
        let mut src = String::new();
        for i in 0..600 {
            src.push_str(&format!(
                "const LIMIT_{i}: usize = {i}; // ข้อความภาษาไทย {i} 🚀\n"
            ));
        }
        assert!(src.len() > 30_000);
        let buf = Buffer::from_text(BufferId(13), &src);
        let mut hl = Highlighter::new(LanguageId::Rust).unwrap();

        let vis = Range::lines(550, 560);
        let spans = hl.highlight_range(&buf, vis);
        assert_spans_well_formed(&spans, vis);
        let tokens = span_texts(&buf, &spans);
        assert!(tokens
            .iter()
            .any(|(t, g)| t == "LIMIT_555" && *g == HighlightGroup::Constant));
        assert!(tokens
            .iter()
            .any(|(t, g)| t == "usize" && *g == HighlightGroup::Type));
        assert!(tokens
            .iter()
            .any(|(t, g)| t == "555" && *g == HighlightGroup::Number));
        assert!(tokens
            .iter()
            .any(|(t, g)| t == "// ข้อความภาษาไทย 555 🚀" && *g == HighlightGroup::Comment));
    }

    #[test]
    fn incremental_sync_and_cancel_flag_work_cleanly() {
        let mut buf = Buffer::from_text(BufferId(21), "fn alpha() {\n    let x = 1;\n}\n");
        let mut hl = Highlighter::new(LanguageId::Rust).unwrap();

        // Not synced yet => query_visible_cached returns None without parsing.
        assert!(hl.query_visible_cached(&buf, Range::lines(0, 3)).is_none());

        // Sync first tree.
        hl.sync_tree_from_buffer(&buf, None, None).unwrap();
        assert_eq!(hl.cached_version(), Some(buf.version()));
        let spans = hl.query_visible_cached(&buf, Range::lines(0, 3)).unwrap();
        assert!(spans.iter().any(|s| s.group == HighlightGroup::Function));

        // Edit buffer without calling Highlighter directly; sync_tree_from_buffer uses Buffer::edits_since.
        let tx = vimrs_core::Transaction::single(
            vimrs_core::Edit::insert(Position::new(1, 14), " + 2"),
            Position::new(1, 14),
            Position::new(1, 18),
        );
        buf.apply(tx).unwrap();
        hl.sync_tree_from_buffer(&buf, None, None).unwrap();
        assert_eq!(hl.cached_version(), Some(buf.version()));

        // Cancelled parse aborts cleanly without replacing cached state with garbage.
        let tx2 = vimrs_core::Transaction::single(
            vimrs_core::Edit::insert(Position::new(1, 18), " + 3"),
            Position::new(1, 18),
            Position::new(1, 22),
        );
        buf.apply(tx2).unwrap();
        let cancel = AtomicBool::new(true);
        let res = hl.sync_tree_from_buffer(&buf, Some(&cancel), None);
        assert!(matches!(res, Err(SyntaxError::ParseFailed)));
    }
}
