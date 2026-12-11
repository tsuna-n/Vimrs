//! Top-level headless [`Editor`] facade wiring core, modal, ex, syntax, config, and windows.

use std::collections::HashMap;
use std::path::Path;

use thiserror::Error;
use vimrs_config::{Color, Config, Theme};
use vimrs_core::{Buffer, BufferId, CoreError, Position, Selection};
use vimrs_ex::{ExError, History, SearchEngine, SearchMatch};
use vimrs_modal::{CursorShape, KeyEvent, ModalEngine, ModalError, Mode};
use vimrs_syntax::{HighlightGroup, Highlighter, Span};

use crate::clipboard::Clipboard;
use crate::hooks::EditorHook;
use crate::window::{SplitLayout, Window, WindowId};

/// Errors returned by high-level [`Editor`] operations.
#[derive(Debug, Error)]
pub enum EditorError {
    /// Core buffer error.
    #[error(transparent)]
    Core(#[from] CoreError),

    /// Modal engine error.
    #[error(transparent)]
    Modal(#[from] ModalError),

    /// Ex command or file I/O error.
    #[error(transparent)]
    Ex(#[from] ExError),
}

/// Snapshot of statusline metadata for the active window/buffer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusInfo {
    /// Active editing mode.
    pub mode: Mode,
    /// Cursor shape corresponding to `mode`.
    pub cursor_shape: CursorShape,
    /// Display file name (or `"[No Name]"` for unnamed buffers).
    pub file_name: String,
    /// Whether the active buffer has unsaved changes.
    pub is_dirty: bool,
    /// 1-based cursor line number for display.
    pub line: usize,
    /// 1-based cursor grapheme column for display.
    pub col: usize,
    /// Total number of lines in the active buffer.
    pub total_lines: usize,
    /// Detected filetype display name (e.g. `"rust"`, `"markdown"`, `"text"`).
    pub filetype: &'static str,
    /// Unconsumed modal prefix keys (e.g. `"d2"`, `"\"a"`).
    pub pending_keys: String,
    /// Last informational or error status message, if any.
    pub message: Option<String>,
    /// Whether `message` represents an error condition.
    pub is_error_message: bool,
}

/// Snapshot of the bottom command-line / search prompt state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommandLineState {
    /// Whether command-line or search input mode is currently active.
    pub active: bool,
    /// Leading prompt character (`':'`, `'/'`, or `'?'`).
    pub prefix: char,
    /// Current user-typed text excluding the leading prefix.
    pub text: String,
    /// 0-based grapheme cursor index within `text`.
    pub cursor_col: usize,
}

/// Complete headless Vimrs editor instance.
///
/// Data flow:
/// `KeyEvent` -> `vimrs_modal::ModalEngine` -> `Action` -> `Editor` applies edits to
/// `vimrs_core::Buffer` as `Transaction`s (or executes `vimrs_ex` commands) -> `ui` re-renders.
pub struct Editor {
    config: Config,
    buffers: Vec<Buffer>,
    windows: Vec<Window>,
    active_window: WindowId,
    split_layout: SplitLayout,
    next_buffer_id: u64,
    next_window_id: u64,
    modal: ModalEngine,
    search: SearchEngine,
    ex_history: History,
    search_history: History,
    highlighters: HashMap<BufferId, Highlighter>,
    cmdline: CommandLineState,
    message: Option<String>,
    is_error_message: bool,
    should_quit: bool,
    clipboard: Box<dyn Clipboard>,
    hooks: Vec<Box<dyn EditorHook>>,
}

impl std::fmt::Debug for Editor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Editor")
            .field("buffers", &self.buffers.len())
            .field("windows", &self.windows.len())
            .field("active_window", &self.active_window)
            .field("mode", &self.modal.mode())
            .field("should_quit", &self.should_quit)
            .finish()
    }
}

impl Editor {
    /// Creates a new headless [`Editor`] with one empty scratch buffer and one window.
    #[must_use]
    pub fn new(config: Config) -> Self {
        let _ = config;
        todo!("Phase 2 (Integration): implement Editor::new")
    }

    /// Creates a new headless [`Editor`] with default configuration and initial buffer `text`.
    #[must_use]
    pub fn with_text(text: &str) -> Self {
        let _ = text;
        todo!("Phase 2 (Integration): implement Editor::with_text")
    }

    /// Replaces the default in-memory clipboard with a custom [`Clipboard`] backend.
    #[must_use]
    pub fn with_clipboard(mut self, clipboard: Box<dyn Clipboard>) -> Self {
        self.clipboard = clipboard;
        self
    }

    /// Registers a future plugin/lifecycle [`EditorHook`].
    pub fn register_hook(&mut self, hook: Box<dyn EditorHook>) {
        self.hooks.push(hook);
    }

    /// Opens a file from disk into a buffer (or creates a new named buffer if it does not exist)
    /// and focuses it in the active window.
    ///
    /// # Errors
    ///
    /// Returns [`EditorError::Ex`] if reading an existing file fails.
    pub fn open_file(&mut self, path: &Path) -> Result<BufferId, EditorError> {
        let _ = (self, path);
        todo!("Phase 2 (Integration): implement Editor::open_file")
    }

    /// Processes a single [`KeyEvent`] through the modal parser and applies resulting actions.
    ///
    /// # Errors
    ///
    /// Returns [`EditorError`] if an unexpected internal error occurs (user-facing Ex errors
    /// such as dirty-buffer protection are captured into the status message).
    pub fn handle_key(&mut self, key: KeyEvent) -> Result<(), EditorError> {
        let _ = (self, key);
        todo!("Phase 2 (Integration): implement Editor::handle_key")
    }

    /// Convenience helper for headless tests: parses a Neovim key-sequence string and feeds
    /// every [`KeyEvent`] into [`Editor::handle_key`].
    ///
    /// # Errors
    ///
    /// Returns [`EditorError`] on malformed key notation or execution failure.
    pub fn handle_keys(&mut self, seq: &str) -> Result<(), EditorError> {
        for key in KeyEvent::parse_sequence(seq)? {
            self.handle_key(key)?;
        }
        Ok(())
    }

    /// Returns all currently open buffers.
    #[must_use]
    pub fn buffers(&self) -> &[Buffer] {
        &self.buffers
    }

    /// Looks up an open buffer by its [`BufferId`].
    #[must_use]
    pub fn buffer(&self, id: BufferId) -> Option<&Buffer> {
        self.buffers.iter().find(|b| b.id() == id)
    }

    /// Returns the buffer currently displayed in the active window.
    #[must_use]
    pub fn active_buffer(&self) -> &Buffer {
        let _ = self;
        todo!("Phase 2 (Integration): implement Editor::active_buffer")
    }

    /// Returns all currently open windows.
    #[must_use]
    pub fn windows(&self) -> &[Window] {
        &self.windows
    }

    /// Returns the currently focused [`Window`].
    #[must_use]
    pub fn active_window(&self) -> &Window {
        let _ = self;
        todo!("Phase 2 (Integration): implement Editor::active_window")
    }

    /// Returns the [`WindowId`] of the currently focused window.
    #[must_use]
    pub const fn active_window_id(&self) -> WindowId {
        self.active_window
    }

    /// Returns the binary [`SplitLayout`] tree of open windows.
    #[must_use]
    pub const fn split_layout(&self) -> &SplitLayout {
        &self.split_layout
    }

    /// Returns the current editing [`Mode`].
    #[must_use]
    pub fn mode(&self) -> Mode {
        self.modal.mode()
    }

    /// Computes a [`StatusInfo`] snapshot for the statusline.
    #[must_use]
    pub fn status(&self) -> StatusInfo {
        let _ = self;
        todo!("Phase 2 (Integration): implement Editor::status")
    }

    /// Returns the current command-line / search prompt state.
    #[must_use]
    pub const fn cmdline(&self) -> &CommandLineState {
        &self.cmdline
    }

    /// Returns the active [`Config`].
    #[must_use]
    pub const fn config(&self) -> &Config {
        &self.config
    }

    /// Returns the active [`Theme`].
    #[must_use]
    pub const fn theme(&self) -> &Theme {
        &self.config.theme
    }

    /// Maps a [`HighlightGroup`] to its theme [`Color`].
    #[must_use]
    pub fn color_for_highlight(&self, group: HighlightGroup) -> Color {
        let s = &self.config.theme.syntax;
        match group {
            HighlightGroup::Plain => s.plain,
            HighlightGroup::Comment => s.comment,
            HighlightGroup::Keyword => s.keyword,
            HighlightGroup::Function => s.function,
            HighlightGroup::Type => s.type_name,
            HighlightGroup::String => s.string,
            HighlightGroup::Number => s.number,
            HighlightGroup::Boolean => s.boolean,
            HighlightGroup::Constant => s.constant,
            HighlightGroup::Variable => s.variable,
            HighlightGroup::Operator => s.operator,
            HighlightGroup::Punctuation => s.punctuation,
            HighlightGroup::Attribute => s.attribute,
            HighlightGroup::Macro => s.macro_name,
            HighlightGroup::Property => s.property,
            HighlightGroup::Escape => s.escape,
            HighlightGroup::Label => s.label,
            HighlightGroup::Heading => s.heading,
            HighlightGroup::Emphasis => s.emphasis,
            HighlightGroup::Strong => s.strong,
            HighlightGroup::Link => s.link,
            HighlightGroup::Code => s.code,
        }
    }

    /// Returns the active visual [`Selection`] if the editor is in a Visual mode.
    #[must_use]
    pub fn visual_selection(&self) -> Option<Selection> {
        let _ = self;
        todo!("Phase 2 (Integration): implement Editor::visual_selection")
    }

    /// Returns tree-sitter highlight [`Span`]s restricted to the visible lines of `window_id`.
    #[must_use]
    pub fn highlights_for_window(&mut self, window_id: WindowId) -> Vec<Span> {
        let _ = (self, window_id);
        todo!("Phase 2 (Integration): implement Editor::highlights_for_window")
    }

    /// Returns active search matches restricted to the visible lines of `window_id`.
    #[must_use]
    pub fn search_matches_for_window(&self, window_id: WindowId) -> Vec<SearchMatch> {
        let _ = (self, window_id);
        todo!("Phase 2 (Integration): implement Editor::search_matches_for_window")
    }

    /// Updates the measured viewport dimensions (rows x cols) for `window_id`.
    pub fn set_window_viewport(&mut self, window_id: WindowId, lines: usize, cols: usize) {
        let _ = (self, window_id, lines, cols);
        todo!("Phase 2 (Integration): implement Editor::set_window_viewport")
    }

    /// Scrolls `window_id` vertically by `delta_lines` (positive scrolls down, negative up).
    pub fn scroll_window(&mut self, window_id: WindowId, delta_lines: isize) {
        let _ = (self, window_id, delta_lines);
        todo!("Phase 2 (Integration): implement Editor::scroll_window")
    }

    /// Focuses `window_id` if it exists (e.g. on mouse click).
    pub fn focus_window(&mut self, window_id: WindowId) {
        if self.windows.iter().any(|w| w.id == window_id) {
            self.active_window = window_id;
        }
    }

    /// Moves the cursor inside `window_id` to `pos` (clamped to valid buffer coordinates).
    pub fn set_cursor_in_window(&mut self, window_id: WindowId, pos: Position) {
        let _ = (self, window_id, pos);
        todo!("Phase 2 (Integration): implement Editor::set_cursor_in_window")
    }

    /// Returns `true` when the user has quit the last window (e.g. `:q`, `:wq`, `:q!`).
    #[must_use]
    pub const fn should_quit(&self) -> bool {
        self.should_quit
    }

    /// Reloads an open buffer from disk if it matches `path` and has no unsaved local edits.
    ///
    /// Called by the UI file watcher (`notify`) when an external change is detected.
    ///
    /// # Errors
    ///
    /// Returns [`EditorError::Ex`] if re-reading the file fails.
    pub fn reload_file_if_clean(&mut self, path: &Path) -> Result<bool, EditorError> {
        let _ = (self, path);
        todo!("Phase 2 (Integration): implement Editor::reload_file_if_clean")
    }

    /// Returns a placeholder reference to internal state fields needed to satisfy lints
    /// during Phase 0 scaffolding.
    #[doc(hidden)]
    pub fn _phase0_contract_anchor(&self) -> (u64, u64, usize, usize, bool, usize, usize) {
        (
            self.next_buffer_id,
            self.next_window_id,
            self.highlighters.len(),
            self.ex_history.entries().len() + self.search_history.entries().len(),
            self.is_error_message
                || self.message.is_some()
                || self.search.is_highlighted()
                || self.clipboard.get_text_hint_unused(),
            self.hooks.len(),
            self.buffers.len(),
        )
    }
}

trait ClipboardAnchor {
    fn get_text_hint_unused(&self) -> bool;
}

impl ClipboardAnchor for Box<dyn Clipboard> {
    fn get_text_hint_unused(&self) -> bool {
        false
    }
}
