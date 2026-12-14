//! `ropey`-backed text buffer with transaction-based branching undo/redo and marks.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};

use ropey::Rope;
use unicode_segmentation::UnicodeSegmentation;

use crate::grapheme::{
    byte_offset_to_grapheme, grapheme_count, grapheme_from_visual_col, grapheme_to_byte_offset,
    utf16_offset_of_grapheme, visual_col_of_grapheme,
};
use crate::marks::Marks;
use crate::position::{Position, Range};
use crate::transaction::{Edit, Transaction};
use crate::CoreError;

/// Unique identifier for an open [`Buffer`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BufferId(pub u64);

/// Line-ending convention detected for or configured on a buffer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum LineEnding {
    /// Unix line feed (`\n`).
    #[default]
    Lf,
    /// Windows carriage return + line feed (`\r\n`).
    CrLf,
}

impl LineEnding {
    /// Returns the string representation of this line ending.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Lf => "\n",
            Self::CrLf => "\r\n",
        }
    }
}

/// Character encoding detected for or configured on a buffer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum TextEncoding {
    /// Standard UTF-8 without BOM.
    #[default]
    Utf8,
    /// UTF-8 with leading Byte Order Mark (`EF BB BF`).
    Utf8Bom,
    /// UTF-16 Little Endian.
    Utf16Le,
    /// UTF-16 Big Endian.
    Utf16Be,
    /// ISO-8859-1 / Latin-1 single-byte fallback.
    Latin1,
}

/// Maximum undo tree nodes retained per buffer to bound long-session RAM usage.
pub const DEFAULT_MAX_UNDO_NODES: usize = 5_000;
/// Maximum heap bytes of stored undo/redo edit payloads per buffer (`64 MiB`).
pub const DEFAULT_MAX_UNDO_BYTES: usize = 64 * 1024 * 1024;
/// Maximum contiguous revision batches retained in [`Buffer::edits_since`].
pub const MAX_EDIT_LOG_VERSIONS: usize = 128;
/// Maximum inline replacement text retained inside a single [`IncrementalEdit`] (`64 KiB`).
pub const MAX_INCREMENTAL_TEXT_BYTES: usize = 64 * 1024;

/// Single contiguous byte + `(row, col_bytes)` edit step formatted for incremental Tree-sitter
/// `Tree::edit` and LSP `textDocument/didChange` synchronization.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IncrementalEdit {
    /// UTF-8 byte offset where the edit started (before applying this edit).
    pub start_byte: usize,
    /// UTF-8 byte offset where the replaced range ended (before applying this edit).
    pub old_end_byte: usize,
    /// UTF-8 byte offset where the inserted replacement ended (after applying this edit).
    pub new_end_byte: usize,
    /// Pre-edit `(row, col_bytes)` start point.
    pub start_point: (usize, usize),
    /// Pre-edit `(row, col_bytes)` old end point.
    pub old_end_point: (usize, usize),
    /// Post-edit `(row, col_bytes)` new end point.
    pub new_end_point: (usize, usize),
    /// Inserted UTF-8 replacement text (empty on pure delete or when `text_omitted` is true).
    pub inserted_text: String,
    /// `true` if `inserted_text` exceeded `MAX_INCREMENTAL_TEXT_BYTES` and was omitted.
    pub text_omitted: bool,
}

/// Contiguous edit batch transitioning a buffer from `from_version` to `to_version`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VersionedEdit {
    /// Buffer revision immediately before this edit batch.
    pub from_version: u64,
    /// Buffer revision immediately after this edit batch.
    pub to_version: u64,
    /// Ordered edits ready for sequential replay onto a Tree-sitter tree or LSP snapshot.
    pub edits: Vec<IncrementalEdit>,
}

/// Byte-level edit stored alongside grapheme transactions for exact, lossless undo/redo
/// even across edits that split or merge Unicode grapheme clusters.
#[derive(Clone, Debug)]
struct ByteEdit {
    start_byte: usize,
    end_byte: usize,
    replacement: String,
}

/// A single node in the branching undo tree.
#[derive(Clone, Debug)]
struct UndoNode {
    parent: Option<usize>,
    children: Vec<usize>,
    active_child: Option<usize>,
    forward: Transaction,
    inverse: Transaction,
    forward_bytes: Vec<ByteEdit>,
    inverse_bytes: Vec<ByteEdit>,
    approx_bytes: usize,
}

impl UndoNode {
    fn root() -> Self {
        Self {
            parent: None,
            children: Vec::new(),
            active_child: None,
            forward: Transaction::new(Vec::new(), Position::zero(), Position::zero()),
            inverse: Transaction::new(Vec::new(), Position::zero(), Position::zero()),
            forward_bytes: Vec::new(),
            inverse_bytes: Vec::new(),
            approx_bytes: 0,
        }
    }

    fn estimate_bytes(
        forward: &Transaction,
        inverse: &Transaction,
        forward_bytes: &[ByteEdit],
        inverse_bytes: &[ByteEdit],
    ) -> usize {
        let f_tx: usize = forward.edits.iter().map(|e| e.replacement.len()).sum();
        let i_tx: usize = inverse.edits.iter().map(|e| e.replacement.len()).sum();
        let f_b: usize = forward_bytes.iter().map(|e| e.replacement.len()).sum();
        let i_b: usize = inverse_bytes.iter().map(|e| e.replacement.len()).sum();
        f_tx + i_tx + f_b + i_b + 256
    }
}

fn byte_to_rope_point(rope: &Rope, byte_idx: usize) -> (usize, usize) {
    let clamped = byte_idx.min(rope.len_bytes());
    let line = rope.byte_to_line(clamped);
    let line_start = rope.line_to_byte(line);
    (line, clamped.saturating_sub(line_start))
}

fn advance_point(start: (usize, usize), text: &str) -> (usize, usize) {
    let newlines = text.bytes().filter(|&b| b == b'\n').count();
    if newlines == 0 {
        (start.0, start.1.saturating_add(text.len()))
    } else {
        let tail_len = text.rsplit('\n').next().map_or(0, str::len);
        (start.0.saturating_add(newlines), tail_len)
    }
}

fn build_incremental_edits(
    pre_rope: &Rope,
    edits_in_apply_order: &[ByteEdit],
) -> Vec<IncrementalEdit> {
    // `apply_byte_edits` applies `edits_in_apply_order` in reverse order (right-to-left).
    // Applying `Tree::edit` in the exact same reverse order keeps every earlier edit's byte and
    // point coordinates valid without needing post-edit coordinate shifting!
    edits_in_apply_order
        .iter()
        .rev()
        .map(|edit| {
            let start_point = byte_to_rope_point(pre_rope, edit.start_byte);
            let old_end_point = byte_to_rope_point(pre_rope, edit.end_byte);
            let new_end_byte = edit.start_byte.saturating_add(edit.replacement.len());
            let new_end_point = advance_point(start_point, &edit.replacement);
            let text_omitted = edit.replacement.len() > MAX_INCREMENTAL_TEXT_BYTES;
            let inserted_text = if text_omitted {
                String::new()
            } else {
                edit.replacement.clone()
            };
            IncrementalEdit {
                start_byte: edit.start_byte,
                old_end_byte: edit.end_byte,
                new_end_byte,
                start_point,
                old_end_point,
                new_end_point,
                inserted_text,
                text_omitted,
            }
        })
        .collect()
}

/// Strips a single trailing line terminator recognized by `ropey` (`\r\n`, `\n`, `\r`,
/// `\u{000B}`, `\u{000C}`, `\u{0085}`, `\u{2028}`, `\u{2029}`).
fn strip_line_ending(s: &str) -> &str {
    if let Some(stripped) = s.strip_suffix("\r\n") {
        return stripped;
    }
    if let Some(last) = s.chars().next_back() {
        if matches!(
            last,
            '\n' | '\r' | '\u{000B}' | '\u{000C}' | '\u{0085}' | '\u{2028}' | '\u{2029}'
        ) {
            return &s[..s.len() - last.len_utf8()];
        }
    }
    s
}

/// Builds a [`Rope`] with internal `\r\n` line endings normalized to `\n`.
fn rope_from_normalized(text: &str) -> Rope {
    if text.contains("\r\n") {
        Rope::from_str(&text.replace("\r\n", "\n"))
    } else {
        Rope::from_str(text)
    }
}

/// A `ropey`-backed text buffer with grapheme-aware indexing, undo/redo tree, and marks.
#[derive(Clone, Debug)]
pub struct Buffer {
    id: BufferId,
    rope: Rope,
    path: Option<PathBuf>,
    encoding: TextEncoding,
    line_ending: LineEnding,
    trailing_newline: bool,
    version: u64,
    saved_undo_node: usize,
    current_undo_node: usize,
    undo_nodes: Vec<UndoNode>,
    undo_bytes: usize,
    max_undo_nodes: usize,
    max_undo_bytes: usize,
    recent_edits: VecDeque<VersionedEdit>,
    marks: Marks,
}

impl Buffer {
    /// Creates an empty [`Buffer`] with the given [`BufferId`].
    #[must_use]
    pub fn new(id: BufferId) -> Self {
        Self::from_text(id, "")
    }

    /// Creates a [`Buffer`] initialized with the exact contents of `text`.
    #[must_use]
    pub fn from_text(id: BufferId, text: &str) -> Self {
        Self {
            id,
            rope: Rope::from_str(text),
            path: None,
            encoding: TextEncoding::Utf8,
            line_ending: LineEnding::Lf,
            trailing_newline: false,
            version: 0,
            saved_undo_node: 0,
            current_undo_node: 0,
            undo_nodes: vec![UndoNode::root()],
            undo_bytes: 0,
            max_undo_nodes: DEFAULT_MAX_UNDO_NODES,
            max_undo_bytes: DEFAULT_MAX_UNDO_BYTES,
            recent_edits: VecDeque::with_capacity(32),
            marks: Marks::new(),
        }
    }

    /// Creates a [`Buffer`] from loaded file contents and file metadata.
    #[must_use]
    pub fn from_file_contents(
        id: BufferId,
        path: PathBuf,
        text: &str,
        encoding: TextEncoding,
        line_ending: LineEnding,
        trailing_newline: bool,
    ) -> Self {
        Self::from_loaded_rope(
            id,
            path,
            rope_from_normalized(text),
            encoding,
            line_ending,
            trailing_newline,
        )
    }

    /// Creates a [`Buffer`] directly from an already-normalized streaming [`Rope`] without
    /// allocating an intermediate contiguous `String`.
    #[must_use]
    pub fn from_loaded_rope(
        id: BufferId,
        path: PathBuf,
        rope: Rope,
        encoding: TextEncoding,
        line_ending: LineEnding,
        trailing_newline: bool,
    ) -> Self {
        Self {
            id,
            rope,
            path: Some(path),
            encoding,
            line_ending,
            trailing_newline,
            version: 0,
            saved_undo_node: 0,
            current_undo_node: 0,
            undo_nodes: vec![UndoNode::root()],
            undo_bytes: 0,
            max_undo_nodes: DEFAULT_MAX_UNDO_NODES,
            max_undo_bytes: DEFAULT_MAX_UNDO_BYTES,
            recent_edits: VecDeque::with_capacity(32),
            marks: Marks::new(),
        }
    }

    /// Returns this buffer's unique identifier.
    #[must_use]
    pub fn id(&self) -> BufferId {
        self.id
    }

    /// Returns the underlying [`Rope`] for read-only inspection (e.g. rendering or parsing).
    #[must_use]
    pub fn rope(&self) -> &Rope {
        &self.rope
    }

    /// Returns the full buffer text as a [`String`].
    #[must_use]
    pub fn text(&self) -> String {
        self.rope.to_string()
    }

    /// Returns the associated file path, if any.
    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Updates the associated file path.
    pub fn set_path(&mut self, path: Option<PathBuf>) {
        self.path = path;
    }

    /// Returns `true` if the buffer has unsaved modifications relative to its saved state.
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.current_undo_node != self.saved_undo_node
    }

    /// Marks the current undo state as clean (saved to disk).
    pub fn mark_saved(&mut self) {
        self.saved_undo_node = self.current_undo_node;
    }

    /// Returns the buffer's detected/configured [`TextEncoding`].
    #[must_use]
    pub fn encoding(&self) -> TextEncoding {
        self.encoding
    }

    /// Sets the buffer's [`TextEncoding`].
    pub fn set_encoding(&mut self, encoding: TextEncoding) {
        self.encoding = encoding;
    }

    /// Returns the buffer's detected/configured [`LineEnding`].
    #[must_use]
    pub fn line_ending(&self) -> LineEnding {
        self.line_ending
    }

    /// Sets the buffer's [`LineEnding`].
    pub fn set_line_ending(&mut self, line_ending: LineEnding) {
        self.line_ending = line_ending;
    }

    /// Returns `true` if saving should append a trailing newline at EOF.
    #[must_use]
    pub fn trailing_newline(&self) -> bool {
        self.trailing_newline
    }

    /// Sets whether saving should append a trailing newline at EOF.
    pub fn set_trailing_newline(&mut self, trailing_newline: bool) {
        self.trailing_newline = trailing_newline;
    }

    /// Monotonically increasing revision counter incremented on every edit, undo, or redo.
    #[must_use]
    pub fn version(&self) -> u64 {
        self.version
    }

    /// Returns the total number of lines in the buffer (always `>= 1`).
    #[must_use]
    pub fn len_lines(&self) -> usize {
        self.rope.len_lines()
    }

    /// Returns the total number of UTF-8 bytes in the buffer.
    #[must_use]
    pub fn len_bytes(&self) -> usize {
        self.rope.len_bytes()
    }

    /// Returns the total number of Unicode scalar values (`char`s) in the buffer.
    #[must_use]
    pub fn len_chars(&self) -> usize {
        self.rope.len_chars()
    }

    /// Returns `true` if the buffer contains zero bytes.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rope.len_bytes() == 0
    }

    /// Returns the text of `line` without any trailing line terminator, borrowing when contiguous.
    fn line_str_without_newline(&self, line: usize) -> Option<Cow<'_, str>> {
        if line >= self.rope.len_lines() {
            return None;
        }
        let slice = self.rope.line(line);
        if let Some(borrowed) = slice.as_str() {
            Some(Cow::Borrowed(strip_line_ending(borrowed)))
        } else {
            let mut owned = slice.to_string();
            let trimmed_len = strip_line_ending(&owned).len();
            owned.truncate(trimmed_len);
            Some(Cow::Owned(owned))
        }
    }

    /// Returns the text of `line` without any trailing `\n` or `\r\n`, borrowing when contiguous.
    #[must_use]
    pub fn borrow_line_without_newline(&self, line: usize) -> Option<Cow<'_, str>> {
        self.line_str_without_newline(line)
    }

    /// Returns at most `max_bytes` UTF-8 bytes from `line` starting at `start_byte_in_line`
    /// without materializing the entire line (safe on multi-megabyte minified lines).
    #[must_use]
    pub fn line_byte_window(
        &self,
        line: usize,
        start_byte_in_line: usize,
        max_bytes: usize,
    ) -> Option<String> {
        if line >= self.rope.len_lines() || max_bytes == 0 {
            return None;
        }
        let line_slice = self.rope.line(line);
        let raw_len = line_slice.len_bytes();
        // Exclude trailing `\n` or `\r\n` if present cleanly at slice tail.
        let content_len = if raw_len >= 2
            && line_slice.byte(raw_len - 1) == b'\n'
            && line_slice.byte(raw_len - 2) == b'\r'
        {
            raw_len - 2
        } else if raw_len >= 1 && matches!(line_slice.byte(raw_len - 1), b'\n' | b'\r') {
            raw_len - 1
        } else {
            raw_len
        };
        let mut start = start_byte_in_line.min(content_len);
        while start < content_len && (line_slice.byte(start) & 0xC0) == 0x80 {
            start += 1;
        }
        let mut end = start.saturating_add(max_bytes).min(content_len);
        while end > start && end < content_len && (line_slice.byte(end) & 0xC0) == 0x80 {
            end -= 1;
        }
        Some(line_slice.byte_slice(start..end).to_string())
    }

    /// Converts `pos` into a `(line, utf16_character)` offset compliant with LSP positions.
    #[must_use]
    pub fn utf16_col(&self, pos: Position) -> usize {
        self.line_str_without_newline(pos.line)
            .map_or(0, |line| utf16_offset_of_grapheme(&line, pos.col_grapheme))
    }

    /// Returns the text of `line` without any trailing `\n` or `\r\n`, or `None` if out of bounds.
    #[must_use]
    pub fn line_text(&self, line: usize) -> Option<String> {
        self.line_str_without_newline(line).map(Cow::into_owned)
    }

    /// Returns the number of extended grapheme clusters on `line` (excluding trailing newline).
    ///
    /// Returns `0` if `line` is out of bounds.
    #[must_use]
    pub fn line_grapheme_len(&self, line: usize) -> usize {
        self.line_str_without_newline(line)
            .map_or(0, |text| grapheme_count(&text))
    }

    /// Returns the grapheme cluster at `pos`, or `None` if `pos` is at/past end-of-line or out of bounds.
    #[must_use]
    pub fn grapheme_at(&self, pos: Position) -> Option<String> {
        let line = self.line_str_without_newline(pos.line)?;
        UnicodeSegmentation::graphemes(line.as_ref(), true)
            .nth(pos.col_grapheme)
            .map(ToOwned::to_owned)
    }

    /// Returns the substring covered by `range` (normalized and clamped to buffer bounds).
    #[must_use]
    pub fn slice_range(&self, range: Range) -> String {
        let norm = range.normalized();
        let start_byte = self.pos_to_byte(norm.start);
        let end_byte = self.pos_to_byte(norm.end);
        if start_byte >= end_byte {
            return String::new();
        }
        self.rope.byte_slice(start_byte..end_byte).to_string()
    }

    /// Clamps `pos` to valid coordinates in the buffer.
    ///
    /// When `allow_eol` is `false` (Normal/Visual mode), `col_grapheme` is clamped to
    /// `line_grapheme_len(line).saturating_sub(1)`. When `allow_eol` is `true` (Insert mode),
    /// `col_grapheme` may reach `line_grapheme_len(line)`.
    #[must_use]
    pub fn clamp_position(&self, pos: Position, allow_eol: bool) -> Position {
        let max_line = self.len_lines().saturating_sub(1);
        let line = pos.line.min(max_line);
        let line_len = self.line_grapheme_len(line);
        let max_col = if allow_eol {
            line_len
        } else {
            line_len.saturating_sub(1)
        };
        Position::new(line, pos.col_grapheme.min(max_col))
    }

    /// Converts a grapheme [`Position`] to a UTF-8 byte offset within the rope.
    #[must_use]
    pub fn pos_to_byte(&self, pos: Position) -> usize {
        if pos.line >= self.rope.len_lines() {
            return self.rope.len_bytes();
        }
        let line_start_byte = self.rope.line_to_byte(pos.line);
        let col_byte = self
            .line_str_without_newline(pos.line)
            .map_or(0, |line| grapheme_to_byte_offset(&line, pos.col_grapheme));
        line_start_byte + col_byte
    }

    /// Converts a UTF-8 byte offset within the rope to a grapheme [`Position`].
    #[must_use]
    pub fn byte_to_pos(&self, byte_idx: usize) -> Position {
        let clamped = byte_idx.min(self.rope.len_bytes());
        let line = self.rope.byte_to_line(clamped);
        let line_start_byte = self.rope.line_to_byte(line);
        let col_byte = clamped.saturating_sub(line_start_byte);
        let col_grapheme = self
            .line_str_without_newline(line)
            .map_or(0, |text| byte_offset_to_grapheme(&text, col_byte));
        Position::new(line, col_grapheme)
    }

    /// Converts a grapheme [`Position`] to a `char` offset within the rope.
    #[must_use]
    pub fn pos_to_char(&self, pos: Position) -> usize {
        let byte_idx = self.pos_to_byte(pos);
        self.rope.byte_to_char(byte_idx)
    }

    /// Converts a `char` offset within the rope to a grapheme [`Position`].
    #[must_use]
    pub fn char_to_pos(&self, char_idx: usize) -> Position {
        let clamped = char_idx.min(self.rope.len_chars());
        let byte_idx = self.rope.char_to_byte(clamped);
        self.byte_to_pos(byte_idx)
    }

    /// Returns the visual display column of `pos`, expanding tabs to `tabstop`.
    #[must_use]
    pub fn visual_col(&self, pos: Position, tabstop: usize) -> usize {
        let Some(line) = self.line_str_without_newline(pos.line) else {
            return 0;
        };
        visual_col_of_grapheme(&line, pos.col_grapheme, tabstop)
    }

    /// Maps a visual display column on `line` back to a clamped grapheme [`Position`].
    #[must_use]
    pub fn pos_from_visual_col(
        &self,
        line: usize,
        visual_col: usize,
        tabstop: usize,
        allow_eol: bool,
    ) -> Position {
        let clamped_line = line.min(self.len_lines().saturating_sub(1));
        let col = self
            .line_str_without_newline(clamped_line)
            .map_or(0, |text| {
                grapheme_from_visual_col(&text, visual_col, tabstop)
            });
        self.clamp_position(Position::new(clamped_line, col), allow_eol)
    }

    /// Checks whether `pos` lies within valid `[0, len_lines)` and `[0, line_grapheme_len(line)]`.
    fn is_valid_position(&self, pos: Position) -> bool {
        pos.line < self.rope.len_lines() && pos.col_grapheme <= self.line_grapheme_len(pos.line)
    }

    /// Applies sorted non-overlapping byte edits to `rope` in reverse order.
    fn apply_byte_edits(rope: &mut Rope, edits: &[ByteEdit]) {
        for edit in edits.iter().rev() {
            let start_char = rope.byte_to_char(edit.start_byte);
            let end_char = rope.byte_to_char(edit.end_byte);
            if start_char < end_char {
                rope.remove(start_char..end_char);
            }
            if !edit.replacement.is_empty() {
                rope.insert(start_char, &edit.replacement);
            }
        }
    }

    /// Applies a [`Transaction`] atomically, records it in the undo tree, adjusts marks,
    /// increments `version`, and returns the resulting cursor position.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::OverlappingEdits`] or [`CoreError::InvalidRange`] if the
    /// transaction is invalid; the buffer remains unchanged on error.
    pub fn apply(&mut self, transaction: Transaction) -> Result<Position, CoreError> {
        if transaction.edits.is_empty() {
            return Ok(transaction.cursor_after);
        }

        struct PreparedEdit {
            range: Range,
            start_byte: usize,
            end_byte: usize,
            replacement: String,
        }

        let mut prepared = Vec::with_capacity(transaction.edits.len());
        for edit in transaction.edits {
            let norm = edit.range.normalized();
            if !self.is_valid_position(norm.start) || !self.is_valid_position(norm.end) {
                return Err(CoreError::InvalidRange {
                    start: norm.start,
                    end: norm.end,
                });
            }
            let start_byte = self.pos_to_byte(norm.start);
            let end_byte = self.pos_to_byte(norm.end);
            prepared.push(PreparedEdit {
                range: norm,
                start_byte,
                end_byte,
                replacement: edit.replacement,
            });
        }

        prepared.sort_by_key(|edit| (edit.start_byte, edit.end_byte));

        for pair in prepared.windows(2) {
            if pair[0].end_byte > pair[1].start_byte {
                return Err(CoreError::OverlappingEdits);
            }
        }

        // All validation passed; now capture original slices and build byte/grapheme edits.
        let mut old_texts = Vec::with_capacity(prepared.len());
        let mut forward_edits = Vec::with_capacity(prepared.len());
        let mut forward_bytes = Vec::with_capacity(prepared.len());

        for prep in &prepared {
            let old_text = if prep.start_byte < prep.end_byte {
                self.rope
                    .byte_slice(prep.start_byte..prep.end_byte)
                    .to_string()
            } else {
                String::new()
            };
            old_texts.push(old_text);
            forward_edits.push(Edit::replace(prep.range, prep.replacement.clone()));
            forward_bytes.push(ByteEdit {
                start_byte: prep.start_byte,
                end_byte: prep.end_byte,
                replacement: prep.replacement.clone(),
            });
        }

        let inc_edits = build_incremental_edits(&self.rope, &forward_bytes);
        // Apply edits to the rope in reverse order so earlier byte offsets remain valid.
        Self::apply_byte_edits(&mut self.rope, &forward_bytes);

        // Compute exact inverse edits in post-transaction coordinates.
        let mut inverse_edits = Vec::with_capacity(prepared.len());
        let mut inverse_bytes = Vec::with_capacity(prepared.len());
        let mut prev_old_end = 0usize;
        let mut prev_new_end = 0usize;

        for (idx, (prep, old_text)) in prepared.iter().zip(old_texts).enumerate() {
            let new_start_byte = if idx == 0 {
                prep.start_byte
            } else {
                prev_new_end + (prep.start_byte - prev_old_end)
            };
            let new_end_byte = new_start_byte + prep.replacement.len();
            prev_old_end = prep.end_byte;
            prev_new_end = new_end_byte;

            let inv_range = Range::new(
                self.byte_to_pos(new_start_byte),
                self.byte_to_pos(new_end_byte),
            );
            inverse_edits.push(Edit::replace(inv_range, old_text.clone()));
            inverse_bytes.push(ByteEdit {
                start_byte: new_start_byte,
                end_byte: new_end_byte,
                replacement: old_text,
            });
        }

        // Adjust local marks in reverse order matching the rope edit order.
        for edit in forward_edits.iter().rev() {
            self.marks.adjust_for_edit(edit);
        }

        let cursor_before = transaction.cursor_before;
        let cursor_after = transaction.cursor_after;
        let description = transaction.description;

        let forward_tx = Transaction {
            edits: forward_edits,
            cursor_before,
            cursor_after,
            description: description.clone(),
        };
        let inverse_tx = Transaction {
            edits: inverse_edits,
            cursor_before: cursor_after,
            cursor_after: cursor_before,
            description,
        };

        let approx_bytes =
            UndoNode::estimate_bytes(&forward_tx, &inverse_tx, &forward_bytes, &inverse_bytes);
        let new_idx = self.undo_nodes.len();
        let parent_idx = self.current_undo_node;
        self.undo_nodes.push(UndoNode {
            parent: Some(parent_idx),
            children: Vec::new(),
            active_child: None,
            forward: forward_tx,
            inverse: inverse_tx,
            forward_bytes,
            inverse_bytes,
            approx_bytes,
        });
        self.undo_bytes = self.undo_bytes.saturating_add(approx_bytes);
        if let Some(parent_node) = self.undo_nodes.get_mut(parent_idx) {
            parent_node.children.push(new_idx);
            parent_node.active_child = Some(new_idx);
        }
        self.current_undo_node = new_idx;
        let prev_ver = self.version;
        self.version = self.version.wrapping_add(1);
        self.record_versioned_edit(prev_ver, self.version, inc_edits);
        self.prune_undo_tree_if_needed();
        tracing::trace!(
            buffer_id = self.id.0,
            version = self.version,
            undo_node = self.current_undo_node,
            "applied buffer transaction"
        );

        Ok(cursor_after)
    }

    /// Undoes the most recent transaction along the current undo-tree branch.
    ///
    /// Returns the restored pre-transaction cursor position, or `None` if already at root.
    pub fn undo(&mut self) -> Option<Position> {
        let current_idx = self.current_undo_node;
        let (parent_idx, restored_cursor, inc_edits) = {
            let node = self.undo_nodes.get(current_idx)?;
            let parent_idx = node.parent?;
            let inc_edits = build_incremental_edits(&self.rope, &node.inverse_bytes);
            Self::apply_byte_edits(&mut self.rope, &node.inverse_bytes);
            for edit in node.inverse.edits.iter().rev() {
                self.marks.adjust_for_edit(edit);
            }
            (parent_idx, node.forward.cursor_before, inc_edits)
        };

        if let Some(parent_node) = self.undo_nodes.get_mut(parent_idx) {
            parent_node.active_child = Some(current_idx);
        }
        self.current_undo_node = parent_idx;
        let prev_ver = self.version;
        self.version = self.version.wrapping_add(1);
        self.record_versioned_edit(prev_ver, self.version, inc_edits);
        tracing::trace!(
            buffer_id = self.id.0,
            version = self.version,
            undo_node = self.current_undo_node,
            "undid buffer transaction"
        );
        Some(restored_cursor)
    }

    /// Redoes the active child transaction along the current undo-tree branch.
    ///
    /// Returns the restored post-transaction cursor position, or `None` if at a leaf.
    pub fn redo(&mut self) -> Option<Position> {
        let child_idx = self.undo_nodes.get(self.current_undo_node)?.active_child?;
        let (restored_cursor, inc_edits) = {
            let node = self.undo_nodes.get(child_idx)?;
            let inc_edits = build_incremental_edits(&self.rope, &node.forward_bytes);
            Self::apply_byte_edits(&mut self.rope, &node.forward_bytes);
            for edit in node.forward.edits.iter().rev() {
                self.marks.adjust_for_edit(edit);
            }
            (node.forward.cursor_after, inc_edits)
        };

        self.current_undo_node = child_idx;
        let prev_ver = self.version;
        self.version = self.version.wrapping_add(1);
        self.record_versioned_edit(prev_ver, self.version, inc_edits);
        tracing::trace!(
            buffer_id = self.id.0,
            version = self.version,
            undo_node = self.current_undo_node,
            "redid buffer transaction"
        );
        Some(restored_cursor)
    }

    /// Reclaims up to `steps` undone leaf nodes hanging off `current_undo_node`'s active
    /// redo chain so Insert-session coalescing leaves zero orphaned per-keystroke undo nodes.
    pub fn discard_undone_redo_tail(&mut self, steps: usize) {
        if steps == 0 {
            return;
        }
        let Some(first_child) = self
            .undo_nodes
            .get(self.current_undo_node)
            .and_then(|n| n.active_child)
        else {
            return;
        };

        // Verify the redo chain from `first_child` is linear, strictly contiguous at the tail of
        // `self.undo_nodes`, and does not pass through `self.saved_undo_node`.
        let mut chain = Vec::with_capacity(steps.min(256));
        let mut cur = Some(first_child);
        while let Some(idx) = cur {
            if chain.len() >= steps || idx == self.saved_undo_node {
                return;
            }
            let Some(node) = self.undo_nodes.get(idx) else {
                return;
            };
            if node.children.len() > 1 {
                return;
            }
            let next = node.children.first().copied();
            if node.children.len() == 1 && next != node.active_child {
                return;
            }
            chain.push(idx);
            cur = next;
        }

        if chain.is_empty() {
            return;
        }
        let expected_start = self.undo_nodes.len().saturating_sub(chain.len());
        if chain
            .iter()
            .enumerate()
            .all(|(i, &idx)| idx == expected_start + i)
        {
            if let Some(parent) = self.undo_nodes.get_mut(self.current_undo_node) {
                parent.children.retain(|&c| c != first_child);
                if parent.active_child == Some(first_child) {
                    parent.active_child = None;
                }
            }
            let truncated = self.undo_nodes.drain(expected_start..);
            for removed in truncated {
                self.undo_bytes = self.undo_bytes.saturating_sub(removed.approx_bytes);
            }
        }
    }

    /// Returns the total approximate heap bytes occupied by stored undo/redo nodes.
    #[must_use]
    pub const fn undo_bytes(&self) -> usize {
        self.undo_bytes
    }

    /// Configures maximum retained undo nodes and payload bytes (minimum 2 nodes, 1 KiB).
    pub fn set_undo_limits(&mut self, max_nodes: usize, max_bytes: usize) {
        self.max_undo_nodes = max_nodes.max(2);
        self.max_undo_bytes = max_bytes.max(1024);
        self.prune_undo_tree_if_needed();
    }

    /// Returns ordered [`IncrementalEdit`] batches needed to advance a syntax tree or LSP state
    /// cleanly from `since_version` up to `self.version()`, or `None` if history wrapped or
    /// was reset (requiring a full resync).
    #[must_use]
    pub fn edits_since(&self, since_version: u64) -> Option<Vec<&VersionedEdit>> {
        if since_version == self.version {
            return Some(Vec::new());
        }
        let first = self.recent_edits.front()?;
        if since_version < first.from_version {
            return None;
        }
        let mut out = Vec::new();
        let mut cursor_ver = since_version;
        for batch in &self.recent_edits {
            if batch.from_version == cursor_ver {
                cursor_ver = batch.to_version;
                out.push(batch);
            }
        }
        if cursor_ver == self.version {
            Some(out)
        } else {
            None
        }
    }

    fn record_versioned_edit(
        &mut self,
        from_version: u64,
        to_version: u64,
        edits: Vec<IncrementalEdit>,
    ) {
        if edits.is_empty() {
            return;
        }
        if self.recent_edits.len() >= MAX_EDIT_LOG_VERSIONS {
            self.recent_edits.pop_front();
        }
        self.recent_edits.push_back(VersionedEdit {
            from_version,
            to_version,
            edits,
        });
    }

    fn prune_undo_tree_if_needed(&mut self) {
        if self.undo_nodes.len() <= self.max_undo_nodes && self.undo_bytes <= self.max_undo_bytes {
            return;
        }

        // Trace the active ancestor chain from root (0) down to `current_undo_node`.
        let mut chain = Vec::new();
        let mut cur = Some(self.current_undo_node);
        while let Some(idx) = cur {
            chain.push(idx);
            cur = self.undo_nodes.get(idx).and_then(|n| n.parent);
        }
        chain.reverse();
        if chain.len() <= 1 {
            // Single oversized step on empty history: if even the single child exceeds max_bytes,
            // evict down to root only when it is strictly larger than max_bytes * 2 so normal
            // single large deletes remain undoable once.
            if self.undo_bytes > self.max_undo_bytes.saturating_mul(2) && self.undo_nodes.len() > 1
            {
                self.undo_nodes = vec![UndoNode::root()];
                self.undo_bytes = 0;
                self.current_undo_node = 0;
                if self.saved_undo_node != 0 {
                    self.saved_undo_node = usize::MAX;
                }
            }
            return;
        }

        // Target 75% hysteresis so compaction runs rarely.
        let target_nodes = (self.max_undo_nodes * 3 / 4).max(2);
        let target_bytes = (self.max_undo_bytes * 3 / 4).max(1024);

        // Find the shallowest ancestor along `chain` whose subtree fits within target budgets.
        let mut chosen_root = chain[chain.len() - 1];
        for &cand in &chain[1..] {
            let (count, bytes) = self.subtree_stats(cand);
            if count <= target_nodes && bytes <= target_bytes {
                chosen_root = cand;
                break;
            }
        }

        // Collect all reachable nodes in the retained subtree rooted at `chosen_root`.
        let mut remap: Vec<Option<usize>> = vec![None; self.undo_nodes.len()];
        let mut queue = VecDeque::new();
        queue.push_back(chosen_root);
        let mut order = Vec::new();
        while let Some(old_idx) = queue.pop_front() {
            if old_idx >= self.undo_nodes.len() || remap[old_idx].is_some() {
                continue;
            }
            let new_idx = order.len();
            remap[old_idx] = Some(new_idx);
            order.push(old_idx);
            for &child in &self.undo_nodes[old_idx].children {
                queue.push_back(child);
            }
        }

        let mut new_nodes = Vec::with_capacity(order.len());
        let mut new_bytes = 0usize;
        for (new_idx, &old_idx) in order.iter().enumerate() {
            let mut node = self.undo_nodes[old_idx].clone();
            if new_idx == 0 {
                node.parent = None;
                node.forward = Transaction::new(Vec::new(), Position::zero(), Position::zero());
                node.inverse = Transaction::new(Vec::new(), Position::zero(), Position::zero());
                node.forward_bytes.clear();
                node.inverse_bytes.clear();
                node.approx_bytes = 0;
            } else {
                node.parent = node.parent.and_then(|p| remap.get(p).copied().flatten());
            }
            node.children = node
                .children
                .into_iter()
                .filter_map(|c| remap.get(c).copied().flatten())
                .collect();
            node.active_child = node
                .active_child
                .and_then(|c| remap.get(c).copied().flatten());
            new_bytes = new_bytes.saturating_add(node.approx_bytes);
            new_nodes.push(node);
        }

        self.current_undo_node = remap
            .get(self.current_undo_node)
            .copied()
            .flatten()
            .unwrap_or(0);
        self.saved_undo_node = remap
            .get(self.saved_undo_node)
            .copied()
            .flatten()
            .unwrap_or(usize::MAX);
        self.undo_nodes = new_nodes;
        self.undo_bytes = new_bytes;
    }

    fn subtree_stats(&self, root_idx: usize) -> (usize, usize) {
        let mut visited = vec![false; self.undo_nodes.len()];
        let mut stack = vec![root_idx];
        let mut count = 0usize;
        let mut bytes = 0usize;
        while let Some(idx) = stack.pop() {
            if idx >= self.undo_nodes.len() || visited[idx] {
                continue;
            }
            visited[idx] = true;
            count += 1;
            if idx != root_idx {
                bytes = bytes.saturating_add(self.undo_nodes[idx].approx_bytes);
            }
            for &child in &self.undo_nodes[idx].children {
                stack.push(child);
            }
        }
        (count, bytes)
    }

    /// Returns `true` if at least one transaction can be undone.
    #[must_use]
    pub fn can_undo(&self) -> bool {
        self.undo_nodes
            .get(self.current_undo_node)
            .and_then(|node| node.parent)
            .is_some()
    }

    /// Returns `true` if at least one transaction can be redone.
    #[must_use]
    pub fn can_redo(&self) -> bool {
        self.undo_nodes
            .get(self.current_undo_node)
            .and_then(|node| node.active_child)
            .is_some()
    }

    /// Returns the number of undo steps available from the current undo-tree node.
    #[must_use]
    pub fn undo_depth(&self) -> usize {
        let mut depth = 0;
        let mut cur = self.current_undo_node;
        while let Some(parent) = self.undo_nodes.get(cur).and_then(|node| node.parent) {
            depth += 1;
            cur = parent;
        }
        depth
    }

    /// Returns the number of redo steps available along the active redo branch.
    #[must_use]
    pub fn redo_depth(&self) -> usize {
        let mut depth = 0;
        let mut cur = self.current_undo_node;
        while let Some(child) = self.undo_nodes.get(cur).and_then(|node| node.active_child) {
            depth += 1;
            cur = child;
        }
        depth
    }

    /// Returns the total number of nodes currently stored in the branching undo tree.
    #[must_use]
    pub fn undo_tree_len(&self) -> usize {
        self.undo_nodes.len()
    }

    /// Returns a shared reference to the buffer's local [`Marks`].
    #[must_use]
    pub fn marks(&self) -> &Marks {
        &self.marks
    }

    /// Returns a mutable reference to the buffer's local [`Marks`].
    #[must_use]
    pub fn marks_mut(&mut self) -> &mut Marks {
        &mut self.marks
    }

    /// Replaces the entire buffer text in-place (used for external file reloads) and
    /// clears undo history, marking the buffer clean.
    pub fn reset_contents(
        &mut self,
        text: &str,
        encoding: TextEncoding,
        line_ending: LineEnding,
        trailing_newline: bool,
    ) {
        self.reset_contents_from_rope(
            rope_from_normalized(text),
            encoding,
            line_ending,
            trailing_newline,
        );
    }

    /// Replaces the entire buffer with an already-normalized streaming [`Rope`] in-place and
    /// clears undo history, marking the buffer clean.
    pub fn reset_contents_from_rope(
        &mut self,
        rope: Rope,
        encoding: TextEncoding,
        line_ending: LineEnding,
        trailing_newline: bool,
    ) {
        self.rope = rope;
        self.encoding = encoding;
        self.line_ending = line_ending;
        self.trailing_newline = trailing_newline;
        self.undo_nodes = vec![UndoNode::root()];
        self.undo_bytes = 0;
        self.current_undo_node = 0;
        self.saved_undo_node = 0;
        self.recent_edits.clear();
        self.marks = Marks::new();
        self.version = self.version.wrapping_add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_buffer_invariants() {
        let buf = Buffer::new(BufferId(1));
        assert_eq!(buf.id(), BufferId(1));
        assert!(buf.is_empty());
        assert_eq!(buf.len_lines(), 1);
        assert_eq!(buf.len_bytes(), 0);
        assert_eq!(buf.len_chars(), 0);
        assert_eq!(buf.text(), "");
        assert_eq!(buf.line_text(0), Some(String::new()));
        assert_eq!(buf.line_text(1), None);
        assert_eq!(buf.line_grapheme_len(0), 0);
        assert_eq!(buf.line_grapheme_len(1), 0);
        assert_eq!(buf.grapheme_at(Position::zero()), None);
        assert_eq!(
            buf.slice_range(Range::new(Position::zero(), Position::new(5, 5))),
            ""
        );
        assert_eq!(
            buf.clamp_position(Position::new(5, 5), false),
            Position::zero()
        );
        assert_eq!(
            buf.clamp_position(Position::new(5, 5), true),
            Position::zero()
        );
        assert_eq!(buf.pos_to_byte(Position::zero()), 0);
        assert_eq!(buf.byte_to_pos(0), Position::zero());
        assert_eq!(buf.byte_to_pos(10), Position::zero());
        assert_eq!(buf.pos_to_char(Position::zero()), 0);
        assert_eq!(buf.char_to_pos(0), Position::zero());
        assert_eq!(buf.char_to_pos(10), Position::zero());
        assert_eq!(buf.visual_col(Position::zero(), 4), 0);
        assert_eq!(buf.pos_from_visual_col(0, 10, 4, false), Position::zero());
        assert_eq!(buf.pos_from_visual_col(0, 10, 4, true), Position::zero());
        assert!(!buf.is_dirty());
        assert!(!buf.can_undo());
        assert!(!buf.can_redo());
        assert_eq!(buf.undo_depth(), 0);
        assert_eq!(buf.redo_depth(), 0);
        assert_eq!(buf.undo_tree_len(), 1);
        assert_eq!(buf.version(), 0);
        assert_eq!(buf.path(), None);
        assert_eq!(buf.encoding(), TextEncoding::Utf8);
        assert_eq!(buf.line_ending(), LineEnding::Lf);
        assert!(!buf.trailing_newline());
    }

    #[test]
    fn from_text_preserves_exact_bytes_and_line_metadata() {
        let raw = "hello\r\nworld\n";
        let buf = Buffer::from_text(BufferId(2), raw);
        assert_eq!(buf.text(), raw);
        assert_eq!(buf.len_bytes(), raw.len());
        assert_eq!(buf.len_chars(), raw.chars().count());
        assert_eq!(buf.len_lines(), 3);
        assert_eq!(buf.line_text(0), Some(String::from("hello")));
        assert_eq!(buf.line_text(1), Some(String::from("world")));
        assert_eq!(buf.line_text(2), Some(String::new()));
        assert_eq!(buf.line_text(3), None);

        // Round-trip every valid position on CRLF + trailing LF text.
        for line in 0..buf.len_lines() {
            for col in 0..=buf.line_grapheme_len(line) {
                let pos = Position::new(line, col);
                let byte = buf.pos_to_byte(pos);
                assert_eq!(buf.byte_to_pos(byte), pos);
                let ch = buf.pos_to_char(pos);
                assert_eq!(buf.char_to_pos(ch), pos);
            }
        }
    }

    #[test]
    fn from_file_contents_and_reset_contents_metadata() {
        let path = PathBuf::from("/tmp/sample.rs");
        let mut buf = Buffer::from_file_contents(
            BufferId(7),
            path.clone(),
            "line1\r\nline2",
            TextEncoding::Utf8Bom,
            LineEnding::CrLf,
            true,
        );
        assert_eq!(buf.path(), Some(path.as_path()));
        assert_eq!(buf.encoding(), TextEncoding::Utf8Bom);
        assert_eq!(buf.line_ending(), LineEnding::CrLf);
        assert!(buf.trailing_newline());
        assert_eq!(buf.text(), "line1\nline2");
        assert!(!buf.is_dirty());

        // Edit and add a mark, then reload via reset_contents.
        buf.marks_mut().set('a', Position::new(1, 2)).unwrap();
        let tx = Transaction::single(
            Edit::insert(Position::zero(), "// "),
            Position::zero(),
            Position::new(0, 3),
        );
        buf.apply(tx).unwrap();
        assert!(buf.is_dirty());
        assert!(buf.can_undo());
        let version_before = buf.version();

        buf.reset_contents(
            "reloaded\r\nfile",
            TextEncoding::Latin1,
            LineEnding::Lf,
            false,
        );
        assert_eq!(buf.text(), "reloaded\nfile");
        assert_eq!(buf.encoding(), TextEncoding::Latin1);
        assert_eq!(buf.line_ending(), LineEnding::Lf);
        assert!(!buf.trailing_newline());
        assert_eq!(buf.path(), Some(path.as_path()));
        assert!(!buf.is_dirty());
        assert!(!buf.can_undo());
        assert!(!buf.can_redo());
        assert_eq!(buf.undo_tree_len(), 1);
        assert_eq!(buf.marks().get('a'), None);
        assert!(buf.version() > version_before);
    }

    #[test]
    fn grapheme_indexing_thai_emoji_and_clamping() {
        let mut buf = Buffer::from_text(BufferId(3), "สวัสดีครับ\nผู้หญิง น้ำ\n👨‍👩‍👧‍👦👍🏽🇹🇭❤️");
        assert_eq!(buf.len_lines(), 3);
        assert_eq!(buf.line_grapheme_len(0), 7);
        assert_eq!(buf.line_grapheme_len(1), 6); // ผู้, ห, ญิ, ง, ' ', น้ำ
        assert_eq!(buf.line_grapheme_len(2), 4);

        assert_eq!(
            buf.grapheme_at(Position::new(0, 1)),
            Some(String::from("วั"))
        );
        assert_eq!(
            buf.grapheme_at(Position::new(0, 3)),
            Some(String::from("ดี"))
        );
        assert_eq!(
            buf.grapheme_at(Position::new(1, 0)),
            Some(String::from("ผู้"))
        );
        assert_eq!(
            buf.grapheme_at(Position::new(1, 5)),
            Some(String::from("น้ำ"))
        );
        assert_eq!(
            buf.grapheme_at(Position::new(2, 0)),
            Some(String::from("👨‍👩‍👧‍👦"))
        );
        assert_eq!(
            buf.grapheme_at(Position::new(2, 1)),
            Some(String::from("👍🏽"))
        );
        assert_eq!(
            buf.grapheme_at(Position::new(2, 2)),
            Some(String::from("🇹🇭"))
        );
        assert_eq!(
            buf.grapheme_at(Position::new(2, 3)),
            Some(String::from("❤️"))
        );
        assert_eq!(buf.grapheme_at(Position::new(2, 4)), None);

        // Normal vs Insert mode clamping.
        assert_eq!(
            buf.clamp_position(Position::new(2, 4), false),
            Position::new(2, 3)
        );
        assert_eq!(
            buf.clamp_position(Position::new(2, 4), true),
            Position::new(2, 4)
        );
        assert_eq!(
            buf.clamp_position(Position::new(99, 99), false),
            Position::new(2, 3)
        );
        assert_eq!(
            buf.clamp_position(Position::new(99, 99), true),
            Position::new(2, 4)
        );

        // Visual columns for emoji line: each of the 4 emoji has width 2.
        assert_eq!(buf.visual_col(Position::new(2, 0), 4), 0);
        assert_eq!(buf.visual_col(Position::new(2, 1), 4), 2);
        assert_eq!(buf.visual_col(Position::new(2, 2), 4), 4);
        assert_eq!(buf.visual_col(Position::new(2, 3), 4), 6);
        assert_eq!(buf.visual_col(Position::new(2, 4), 4), 8);
        assert_eq!(buf.pos_from_visual_col(2, 3, 4, false), Position::new(2, 1));
        assert_eq!(buf.pos_from_visual_col(2, 8, 4, false), Position::new(2, 3));
        assert_eq!(buf.pos_from_visual_col(2, 8, 4, true), Position::new(2, 4));

        // Visual columns for Thai line: each grapheme has width 1.
        assert_eq!(buf.visual_col(Position::new(0, 7), 4), 7);
        assert_eq!(buf.pos_from_visual_col(0, 3, 4, false), Position::new(0, 3));

        // Round-trip pos <-> byte and pos <-> char across all Thai and emoji graphemes.
        for line in 0..buf.len_lines() {
            for col in 0..=buf.line_grapheme_len(line) {
                let pos = Position::new(line, col);
                assert_eq!(buf.byte_to_pos(buf.pos_to_byte(pos)), pos);
                assert_eq!(buf.char_to_pos(buf.pos_to_char(pos)), pos);
            }
        }

        // Delete a single Thai grapheme ("ผู้") and a single ZWJ emoji ("👨‍👩‍👧‍👦") atomically.
        let tx = Transaction::new(
            vec![
                Edit::delete(Range::new(Position::new(1, 0), Position::new(1, 1))),
                Edit::delete(Range::new(Position::new(2, 0), Position::new(2, 1))),
            ],
            Position::new(1, 0),
            Position::new(1, 0),
        );
        buf.apply(tx).unwrap();
        assert_eq!(buf.line_text(1), Some(String::from("หญิง น้ำ")));
        assert_eq!(buf.line_text(2), Some(String::from("👍🏽🇹🇭❤️")));
        assert_eq!(buf.undo(), Some(Position::new(1, 0)));
        assert_eq!(buf.text(), "สวัสดีครับ\nผู้หญิง น้ำ\n👨‍👩‍👧‍👦👍🏽🇹🇭❤️");
    }

    #[test]
    fn single_and_multi_edit_transactions_and_slice_range() {
        let mut buf = Buffer::from_text(BufferId(4), "foo bar foo\nbaz foo qux");
        assert_eq!(
            buf.slice_range(Range::new(Position::new(0, 4), Position::new(0, 7))),
            "bar"
        );
        // Reversed range and clamped bounds.
        assert_eq!(
            buf.slice_range(Range::new(Position::new(0, 7), Position::new(0, 4))),
            "bar"
        );
        assert_eq!(
            buf.slice_range(Range::lines(0, 2)),
            "foo bar foo\nbaz foo qux"
        );

        // Multi-edit transaction provided OUT OF ORDER, including adjacent replacements.
        let tx = Transaction::new(
            vec![
                Edit::replace(
                    Range::new(Position::new(1, 4), Position::new(1, 7)),
                    "FOO_LONG",
                ),
                Edit::replace(Range::new(Position::new(0, 8), Position::new(0, 11)), "X"),
                Edit::replace(
                    Range::new(Position::new(0, 0), Position::new(0, 3)),
                    "ONE\nTWO",
                ),
            ],
            Position::zero(),
            Position::new(2, 12),
        )
        .with_description("substitute foo");

        let after = buf.apply(tx).unwrap();
        assert_eq!(after, Position::new(2, 12));
        assert_eq!(buf.text(), "ONE\nTWO bar X\nbaz FOO_LONG qux");
        assert_eq!(buf.len_lines(), 3);
        assert_eq!(buf.version(), 1);

        // Single undo reverts all three edits atomically.
        assert_eq!(buf.undo(), Some(Position::zero()));
        assert_eq!(buf.text(), "foo bar foo\nbaz foo qux");
        assert_eq!(buf.version(), 2);

        // Redo reapplies all three edits atomically.
        assert_eq!(buf.redo(), Some(Position::new(2, 12)));
        assert_eq!(buf.text(), "ONE\nTWO bar X\nbaz FOO_LONG qux");
        assert_eq!(buf.version(), 3);
    }

    #[test]
    fn adjacent_edits_allowed_and_empty_transaction_is_noop() {
        let mut buf = Buffer::from_text(BufferId(5), "aaa");
        let empty = Transaction::new(Vec::new(), Position::zero(), Position::new(0, 2));
        assert_eq!(buf.apply(empty).unwrap(), Position::new(0, 2));
        assert!(!buf.is_dirty());
        assert!(!buf.can_undo());
        assert_eq!(buf.version(), 0);

        // Three adjacent edits `[0,1), [1,2), [2,3)` (like `:%s/a/bb/g`).
        let tx = Transaction::new(
            vec![
                Edit::replace(Range::new(Position::new(0, 0), Position::new(0, 1)), "bb"),
                Edit::replace(Range::new(Position::new(0, 1), Position::new(0, 2)), "cc"),
                Edit::replace(Range::new(Position::new(0, 2), Position::new(0, 3)), "dd"),
            ],
            Position::zero(),
            Position::new(0, 6),
        );
        buf.apply(tx).unwrap();
        assert_eq!(buf.text(), "bbccdd");
        buf.undo();
        assert_eq!(buf.text(), "aaa");
        buf.redo();
        assert_eq!(buf.text(), "bbccdd");
    }

    #[test]
    fn overlapping_and_invalid_ranges_leave_buffer_untouched() {
        let mut buf = Buffer::from_text(BufferId(6), "abcdef\nghijk");
        buf.marks_mut().set('a', Position::new(1, 2)).unwrap();

        // Overlapping ranges.
        let overlap_tx = Transaction::new(
            vec![
                Edit::replace(Range::new(Position::new(0, 0), Position::new(0, 4)), "XX"),
                Edit::replace(Range::new(Position::new(0, 3), Position::new(0, 5)), "YY"),
            ],
            Position::zero(),
            Position::zero(),
        );
        assert_eq!(buf.apply(overlap_tx), Err(CoreError::OverlappingEdits));
        assert_eq!(buf.text(), "abcdef\nghijk");
        assert_eq!(buf.version(), 0);
        assert!(!buf.is_dirty());
        assert_eq!(buf.undo_tree_len(), 1);
        assert_eq!(buf.marks().get('a'), Some(Position::new(1, 2)));

        // Insertion strictly inside a deleted range is also overlapping.
        let inner_insert_tx = Transaction::new(
            vec![
                Edit::delete(Range::new(Position::new(0, 1), Position::new(0, 5))),
                Edit::insert(Position::new(0, 3), "Z"),
            ],
            Position::zero(),
            Position::zero(),
        );
        assert_eq!(buf.apply(inner_insert_tx), Err(CoreError::OverlappingEdits));
        assert_eq!(buf.text(), "abcdef\nghijk");
        assert_eq!(buf.version(), 0);

        // Out-of-bounds line.
        let bad_line_tx = Transaction::new(
            vec![
                Edit::insert(Position::zero(), "valid"),
                Edit::delete(Range::new(Position::new(0, 0), Position::new(2, 0))),
            ],
            Position::zero(),
            Position::zero(),
        );
        assert_eq!(
            buf.apply(bad_line_tx),
            Err(CoreError::InvalidRange {
                start: Position::new(0, 0),
                end: Position::new(2, 0),
            })
        );
        assert_eq!(buf.text(), "abcdef\nghijk");
        assert_eq!(buf.version(), 0);

        // Out-of-bounds column.
        let bad_col_tx = Transaction::single(
            Edit::insert(Position::new(0, 7), "!"),
            Position::zero(),
            Position::zero(),
        );
        assert_eq!(
            buf.apply(bad_col_tx),
            Err(CoreError::InvalidRange {
                start: Position::new(0, 7),
                end: Position::new(0, 7),
            })
        );
        assert_eq!(buf.text(), "abcdef\nghijk");
        assert_eq!(buf.version(), 0);
    }

    #[test]
    fn branching_undo_tree_and_dirty_flag_restoration() {
        let mut buf = Buffer::from_text(BufferId(8), "base");
        assert!(!buf.is_dirty());
        assert_eq!(buf.undo(), None);
        assert_eq!(buf.redo(), None);

        // Node 1: "base" -> "base1"
        buf.apply(Transaction::single(
            Edit::insert(Position::new(0, 4), "1"),
            Position::new(0, 4),
            Position::new(0, 5),
        ))
        .unwrap();
        assert_eq!(buf.text(), "base1");
        assert!(buf.is_dirty());
        assert_eq!(buf.undo_depth(), 1);
        assert_eq!(buf.redo_depth(), 0);
        assert_eq!(buf.undo_tree_len(), 2);

        // Undo back to root clears dirty!
        assert_eq!(buf.undo(), Some(Position::new(0, 4)));
        assert_eq!(buf.text(), "base");
        assert!(!buf.is_dirty());
        assert_eq!(buf.undo_depth(), 0);
        assert_eq!(buf.redo_depth(), 1);

        // Redo to node 1 makes it dirty again.
        assert_eq!(buf.redo(), Some(Position::new(0, 5)));
        assert_eq!(buf.text(), "base1");
        assert!(buf.is_dirty());

        // Mark saved at node 1.
        buf.mark_saved();
        assert!(!buf.is_dirty());

        // Node 2 (child of 1): "base1" -> "base1A"
        buf.apply(Transaction::single(
            Edit::insert(Position::new(0, 5), "A"),
            Position::new(0, 5),
            Position::new(0, 6),
        ))
        .unwrap();
        assert_eq!(buf.text(), "base1A");
        assert!(buf.is_dirty());
        assert_eq!(buf.undo_depth(), 2);
        assert_eq!(buf.undo_tree_len(), 3);

        // Undo back to saved node 1 -> clean again!
        assert_eq!(buf.undo(), Some(Position::new(0, 5)));
        assert_eq!(buf.text(), "base1");
        assert!(!buf.is_dirty());
        assert_eq!(buf.undo_depth(), 1);
        assert_eq!(buf.redo_depth(), 1);

        // Create a sibling branch! Node 3 (second child of 1): "base1" -> "base1B"
        buf.apply(Transaction::single(
            Edit::insert(Position::new(0, 5), "B"),
            Position::new(0, 5),
            Position::new(0, 6),
        ))
        .unwrap();
        assert_eq!(buf.text(), "base1B");
        assert!(buf.is_dirty());
        // Node 2 is preserved in the tree alongside node 3!
        assert_eq!(buf.undo_tree_len(), 4);
        assert_eq!(buf.undo_depth(), 2);
        assert_eq!(buf.redo_depth(), 0);

        // Undo to root (node 0): passes through saved node 1 (clean), then root (dirty relative to node 1).
        assert_eq!(buf.undo(), Some(Position::new(0, 5)));
        assert_eq!(buf.text(), "base1");
        assert!(!buf.is_dirty());
        assert_eq!(buf.undo(), Some(Position::new(0, 4)));
        assert_eq!(buf.text(), "base");
        assert!(buf.is_dirty());
        assert_eq!(buf.undo(), None);
        assert_eq!(buf.redo_depth(), 2);

        // Redo follows active child branch (0 -> 1 -> 3: "base1B").
        assert_eq!(buf.redo(), Some(Position::new(0, 5)));
        assert_eq!(buf.text(), "base1");
        assert!(!buf.is_dirty());
        assert_eq!(buf.redo(), Some(Position::new(0, 6)));
        assert_eq!(buf.text(), "base1B");
        assert!(buf.is_dirty());
        assert_eq!(buf.redo(), None);
    }

    #[test]
    fn marks_adjust_across_apply_undo_redo() {
        let mut buf = Buffer::from_text(BufferId(9), "alpha\nbeta\ngamma");
        buf.marks_mut().set('a', Position::new(0, 2)).unwrap(); // 'p' in alpha
        buf.marks_mut().set('b', Position::new(1, 2)).unwrap(); // 't' in beta
        buf.marks_mut().set('c', Position::new(2, 3)).unwrap(); // 'm' in gamma

        // Multi-edit transaction: insert a line at top AND replace "be" with "BE_LONG".
        let tx = Transaction::new(
            vec![
                Edit::insert(Position::new(0, 0), "header\n"),
                Edit::replace(
                    Range::new(Position::new(1, 0), Position::new(1, 2)),
                    "BE_LONG",
                ),
            ],
            Position::zero(),
            Position::new(2, 7),
        );
        buf.apply(tx).unwrap();
        assert_eq!(buf.text(), "header\nalpha\nBE_LONGta\ngamma");
        assert_eq!(buf.marks().get('a'), Some(Position::new(1, 2)));
        assert_eq!(
            buf.grapheme_at(Position::new(1, 2)),
            Some(String::from("p"))
        );
        assert_eq!(buf.marks().get('b'), Some(Position::new(2, 7)));
        assert_eq!(
            buf.grapheme_at(Position::new(2, 7)),
            Some(String::from("t"))
        );
        assert_eq!(buf.marks().get('c'), Some(Position::new(3, 3)));
        assert_eq!(
            buf.grapheme_at(Position::new(3, 3)),
            Some(String::from("m"))
        );

        // Undo restores all mark positions.
        buf.undo();
        assert_eq!(buf.marks().get('a'), Some(Position::new(0, 2)));
        assert_eq!(buf.marks().get('b'), Some(Position::new(1, 2)));
        assert_eq!(buf.marks().get('c'), Some(Position::new(2, 3)));

        // Redo reapplies all mark shifts.
        buf.redo();
        assert_eq!(buf.marks().get('a'), Some(Position::new(1, 2)));
        assert_eq!(buf.marks().get('b'), Some(Position::new(2, 7)));
        assert_eq!(buf.marks().get('c'), Some(Position::new(3, 3)));
    }

    #[test]
    fn undo_redo_lossless_when_combining_mark_merges_grapheme() {
        let mut buf = Buffer::from_text(BufferId(10), "ก");
        assert_eq!(buf.line_grapheme_len(0), 1);

        // Append a Thai tone mark directly after base consonant: merges into single grapheme "ก้".
        let tx = Transaction::single(
            Edit::insert(Position::new(0, 1), "\u{0E49}"),
            Position::new(0, 0),
            Position::new(0, 1),
        );
        buf.apply(tx).unwrap();
        assert_eq!(buf.text(), "ก้");
        assert_eq!(buf.line_grapheme_len(0), 1);

        // Undo must restore exact "ก" without erasing the base consonant!
        buf.undo();
        assert_eq!(buf.text(), "ก");
        assert_eq!(buf.line_grapheme_len(0), 1);

        // Redo must restore exact "ก้"!
        buf.redo();
        assert_eq!(buf.text(), "ก้");
        assert_eq!(buf.line_grapheme_len(0), 1);
    }

    #[test]
    fn tabs_visual_columns_on_buffer() {
        let buf = Buffer::from_text(BufferId(11), "\tfoo\tbar");
        assert_eq!(buf.visual_col(Position::new(0, 0), 4), 0);
        assert_eq!(buf.visual_col(Position::new(0, 1), 4), 4);
        assert_eq!(buf.visual_col(Position::new(0, 4), 4), 7);
        assert_eq!(buf.visual_col(Position::new(0, 5), 4), 8);
        assert_eq!(buf.pos_from_visual_col(0, 2, 4, false), Position::new(0, 0));
        assert_eq!(buf.pos_from_visual_col(0, 4, 4, false), Position::new(0, 1));
        assert_eq!(buf.pos_from_visual_col(0, 7, 4, false), Position::new(0, 4));
        assert_eq!(buf.pos_from_visual_col(0, 8, 4, false), Position::new(0, 5));
        // Tabstop 0 guarded safely.
        assert_eq!(buf.visual_col(Position::new(0, 1), 0), 1);
        assert_eq!(buf.pos_from_visual_col(0, 1, 0, false), Position::new(0, 1));
        // Out-of-bounds line returns 0 for visual_col and clamps for pos_from_visual_col.
        assert_eq!(buf.visual_col(Position::new(99, 0), 4), 0);
        assert_eq!(
            buf.pos_from_visual_col(99, 100, 4, false),
            Position::new(0, 7)
        );
    }

    #[test]
    fn long_line_spanning_multiple_rope_chunks() {
        // ropey chunks are <= ~1KB, so 4096 bytes spans multiple chunks (`slice.as_str() == None`).
        let long_body = "ก้a".repeat(1000);
        let text = format!("{long_body}\r\nsecond");
        let buf = Buffer::from_text(BufferId(12), &text);
        assert_eq!(buf.len_lines(), 2);
        assert_eq!(buf.line_text(0), Some(long_body.clone()));
        assert_eq!(buf.line_text(1), Some(String::from("second")));
        assert_eq!(buf.line_grapheme_len(0), 2000);
        assert_eq!(
            buf.grapheme_at(Position::new(0, 1998)),
            Some(String::from("ก้"))
        );
        assert_eq!(
            buf.grapheme_at(Position::new(0, 1999)),
            Some(String::from("a"))
        );
        assert_eq!(buf.grapheme_at(Position::new(0, 2000)), None);

        let eol_byte = buf.pos_to_byte(Position::new(0, 2000));
        assert_eq!(eol_byte, long_body.len());
        assert_eq!(buf.byte_to_pos(eol_byte), Position::new(0, 2000));
        assert_eq!(buf.byte_to_pos(long_body.len() + 2), Position::new(1, 0));
    }

    #[test]
    fn getters_setters_and_metadata_accessors() {
        let mut buf = Buffer::new(BufferId(42));
        assert_eq!(buf.rope().len_bytes(), 0);
        buf.set_path(Some(PathBuf::from("foo.txt")));
        assert_eq!(buf.path(), Some(Path::new("foo.txt")));
        buf.set_encoding(TextEncoding::Utf16Be);
        assert_eq!(buf.encoding(), TextEncoding::Utf16Be);
        buf.set_line_ending(LineEnding::CrLf);
        assert_eq!(buf.line_ending(), LineEnding::CrLf);
        assert_eq!(LineEnding::Lf.as_str(), "\n");
        assert_eq!(LineEnding::CrLf.as_str(), "\r\n");
        buf.set_trailing_newline(true);
        assert!(buf.trailing_newline());
        buf.set_path(None);
        assert_eq!(buf.path(), None);
    }

    #[test]
    fn duplicate_insertions_and_reversed_edit_ranges_roundtrip() {
        let mut buf = Buffer::from_text(BufferId(13), "abcd");
        // Two pure insertions at the same position + reversed deletion range.
        let tx = Transaction::new(
            vec![
                Edit::insert(Position::new(0, 1), "X"),
                Edit::insert(Position::new(0, 1), "Y"),
                Edit::delete(Range::new(Position::new(0, 4), Position::new(0, 2))),
            ],
            Position::zero(),
            Position::new(0, 3),
        );
        buf.apply(tx).unwrap();
        assert_eq!(buf.text(), "aXYb");
        buf.undo();
        assert_eq!(buf.text(), "abcd");
        buf.redo();
        assert_eq!(buf.text(), "aXYb");
    }

    #[test]
    fn multi_thousand_line_edits_and_undo_redo() {
        let mut content = String::new();
        for i in 0..2_000 {
            content.push_str(&format!("line {i}: ก้👨‍👩‍👧‍👦\n"));
        }
        let mut buf = Buffer::from_text(BufferId(14), &content);
        assert_eq!(buf.len_lines(), 2_001);

        // Replace middle line and last non-empty line in one atomic transaction.
        let tx = Transaction::new(
            vec![
                Edit::replace(
                    Range::new(Position::new(1_000, 0), Position::new(1_000, 4)),
                    "LINE",
                ),
                Edit::insert(Position::new(1_999, 0), ">> "),
            ],
            Position::new(1_000, 0),
            Position::new(1_999, 3),
        );
        buf.apply(tx).unwrap();
        assert!(buf.line_text(1_000).unwrap().starts_with("LINE 1000:"));
        assert!(buf.line_text(1_999).unwrap().starts_with(">> line 1999:"));

        buf.undo();
        assert_eq!(buf.text(), content);
        buf.redo();
        assert!(buf.line_text(1_000).unwrap().starts_with("LINE 1000:"));
        assert!(buf.line_text(1_999).unwrap().starts_with(">> line 1999:"));
    }

    #[test]
    fn undo_tree_respects_node_and_byte_bounds() {
        let mut buf = Buffer::new(BufferId(99));
        buf.set_undo_limits(10, 4096);
        for i in 0..30 {
            let col = buf.line_grapheme_len(0);
            let tx = Transaction::single(
                Edit::insert(Position::new(0, col), format!("x{i:02}")),
                Position::new(0, col),
                Position::new(0, col + 3),
            );
            buf.apply(tx).unwrap();
        }
        assert!(buf.undo_tree_len() <= 10);
        assert!(buf.undo_bytes() <= 4096);
        assert!(buf.is_dirty());
        assert!(buf.can_undo());
    }

    #[test]
    fn discard_undone_redo_tail_removes_orphaned_steps() {
        let mut buf = Buffer::from_text(BufferId(100), "start");
        let base_ver = buf.version();
        for ch in ['1', '2', '3', '4'] {
            let col = buf.line_grapheme_len(0);
            let tx = Transaction::single(
                Edit::insert(Position::new(0, col), ch.to_string()),
                Position::new(0, col),
                Position::new(0, col + 1),
            );
            buf.apply(tx).unwrap();
        }
        assert_eq!(buf.undo_tree_len(), 5);
        for _ in 0..4 {
            buf.undo().unwrap();
        }
        buf.discard_undone_redo_tail(4);
        assert_eq!(buf.undo_tree_len(), 1);
        assert!(!buf.can_redo());

        // Incremental edits_since tracks edits cleanly from any retained version.
        let tx = Transaction::single(
            Edit::insert(Position::new(0, 5), "1234"),
            Position::new(0, 5),
            Position::new(0, 9),
        );
        buf.apply(tx).unwrap();
        let batches = buf.edits_since(base_ver).unwrap();
        assert!(!batches.is_empty());
        assert_eq!(buf.line_byte_window(0, 2, 4).as_deref(), Some("art1"));
    }
}
