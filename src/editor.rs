//! Top-level headless [`Editor`] facade wiring core, modal, ex, syntax, config, and windows.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};

use thiserror::Error;
use vimrs_config::{Color, Config, Theme};
use vimrs_core::grapheme::{grapheme_count, prev_grapheme_boundary};
use vimrs_core::{Buffer, BufferId, CoreError, Cursor, Position, Range, Selection};
use vimrs_ex::{
    check_dirty_guard, read_file, substitute, write_file_atomic, ExCommand, ExError, History,
    OptionToggle, SearchDirection, SearchEngine, SearchMatch, SetOption,
};
use vimrs_modal::{
    Action, CommandLineEvent, CommandLineKind, CursorShape, KeyEvent, ModalEngine, ModalError,
    ModalOutcome, Mode, Motion, ScrollAction, SearchRequest, ViewportContext, WindowAction,
};
use vimrs_syntax::{HighlightGroup, Highlighter, LanguageId, Span};

use crate::clipboard::{Clipboard, MemoryClipboard};
use crate::hooks::{EditorEvent, EditorHook};
use crate::window::{NavDirection, SplitDirection, SplitLayout, Window, WindowId};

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
    cmdline_kind: Option<CommandLineKind>,
    search_origin: Option<(Cursor, usize)>,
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
        Self::from_config_and_buffer(config, Buffer::new(BufferId(1)))
    }

    /// Creates a new headless [`Editor`] with default configuration and initial buffer `text`.
    #[must_use]
    pub fn with_text(text: &str) -> Self {
        Self::from_config_and_buffer(Config::default(), Buffer::from_text(BufferId(1), text))
    }

    fn from_config_and_buffer(config: Config, buffer: Buffer) -> Self {
        let buf_id = buffer.id();
        let win_id = WindowId(1);
        let mut highlighters = HashMap::new();
        let lang = buffer
            .path()
            .map_or(LanguageId::PlainText, LanguageId::from_path);
        if let Ok(hl) = Highlighter::new(lang) {
            highlighters.insert(buf_id, hl);
        }

        Self {
            config,
            buffers: vec![buffer],
            windows: vec![Window::new(win_id, buf_id)],
            active_window: win_id,
            split_layout: SplitLayout::new(win_id),
            next_buffer_id: 2,
            next_window_id: 2,
            modal: ModalEngine::new(),
            search: SearchEngine::new(),
            ex_history: History::new(),
            search_history: History::new(),
            highlighters,
            cmdline: CommandLineState::default(),
            cmdline_kind: None,
            search_origin: None,
            message: None,
            is_error_message: false,
            should_quit: false,
            clipboard: Box::new(MemoryClipboard::new()),
            hooks: Vec::new(),
        }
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
        self.open_file_inner(path, false)
    }

    fn open_file_inner(
        &mut self,
        path: &Path,
        force_reload: bool,
    ) -> Result<BufferId, EditorError> {
        if let Some(existing_idx) = self
            .buffers
            .iter()
            .position(|b| b.path().is_some_and(|p| paths_match(p, path)))
        {
            let buf_id = self.buffers[existing_idx].id();
            if force_reload {
                self.reload_buffer_at(existing_idx, path)?;
            }
            self.focus_buffer_in_active_window(buf_id);
            self.ensure_highlighter(buf_id, LanguageId::from_path(path));
            return Ok(buf_id);
        }

        let loaded = match read_file(path) {
            Ok(loaded) => Some(loaded),
            Err(ExError::Io(ref err)) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => return Err(EditorError::Ex(err)),
        };

        let reuse_initial_scratch = self.buffers.len() == 1
            && self.windows.len() == 1
            && self.buffers[0].path().is_none()
            && self.buffers[0].is_empty()
            && !self.buffers[0].is_dirty();

        let buf_id = if reuse_initial_scratch {
            let id = self.buffers[0].id();
            let buf = build_buffer_for_path(id, path, loaded);
            self.buffers[0] = buf;
            id
        } else {
            let id = BufferId(self.next_buffer_id);
            self.next_buffer_id = self.next_buffer_id.saturating_add(1);
            let buf = build_buffer_for_path(id, path, loaded);
            self.buffers.push(buf);
            id
        };

        self.ensure_highlighter(buf_id, LanguageId::from_path(path));
        self.focus_buffer_in_active_window(buf_id);
        self.emit_event(&EditorEvent::BufferOpened {
            buffer_id: buf_id,
            path: Some(path.to_path_buf()),
        });
        Ok(buf_id)
    }

    fn reload_buffer_at(&mut self, buf_idx: usize, path: &Path) -> Result<(), EditorError> {
        let loaded = match read_file(path) {
            Ok(loaded) => Some(loaded),
            Err(ExError::Io(ref err)) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => return Err(EditorError::Ex(err)),
        };
        if let Some(loaded) = loaded {
            self.buffers[buf_idx].reset_contents(
                &loaded.text,
                loaded.encoding,
                loaded.line_ending,
                loaded.trailing_newline,
            );
        } else {
            self.buffers[buf_idx].reset_contents(
                "",
                vimrs_core::TextEncoding::Utf8,
                vimrs_core::LineEnding::Lf,
                true,
            );
        }
        let buf_id = self.buffers[buf_idx].id();
        let version = self.buffers[buf_idx].version();
        self.clamp_windows_for_buffer(buf_id, None);
        self.emit_event(&EditorEvent::BufferChanged {
            buffer_id: buf_id,
            version,
        });
        Ok(())
    }

    /// Processes a single [`KeyEvent`] through the modal parser and applies resulting actions.
    ///
    /// # Errors
    ///
    /// Returns [`EditorError`] if an unexpected internal error occurs (user-facing Ex errors
    /// such as dirty-buffer protection are captured into the status message).
    pub fn handle_key(&mut self, key: KeyEvent) -> Result<(), EditorError> {
        let prev_mode = self.modal.mode();
        let prev_win_idx = self.active_window_index();
        let prev_buf_id = self.windows[prev_win_idx].buffer_id;
        let prev_version = self.active_buffer().version();
        let prev_cursor = self.windows[prev_win_idx].cursor.pos;

        // Clear any stale status/error banner at the start of a new user keypress.
        self.clear_message();

        let actions = self.modal.feed_key(key);
        let mut explicit_scroll = false;

        for action in actions {
            if ModalEngine::action_reads_clipboard(&action) {
                match self.clipboard.get_text() {
                    Ok(text) => self.modal.registers_mut().set_clipboard_cache(text),
                    Err(err) => self.set_error(format!("clipboard read failed: {err}")),
                }
            }

            let win_idx = self.active_window_index();
            let buf_idx = self.active_buffer_index();
            let before_version = self.buffers[buf_idx].version();
            let viewport = ViewportContext {
                top_line: self.windows[win_idx].scroll_line,
                height: self.windows[win_idx].viewport_lines.max(1),
                tabstop: self.config.editor.tabstop.max(1),
            };

            let outcome = match self.modal.execute_action(
                &mut self.buffers[buf_idx],
                &mut self.windows[win_idx].cursor,
                &action,
                viewport,
            ) {
                Ok(outcome) => outcome,
                Err(ModalError::MarkNotSet(name)) => {
                    self.set_error(format!("E20: Mark '{name}' not set"));
                    continue;
                }
                Err(err) => return Err(EditorError::Modal(err)),
            };

            if self.buffers[buf_idx].version() != before_version {
                let mutated_buf = self.buffers[buf_idx].id();
                let active_id = self.active_window;
                self.clamp_windows_for_buffer(mutated_buf, Some(active_id));
            }

            if matches!(
                action,
                Action::Move {
                    motion: Motion::ScreenTop | Motion::ScreenMiddle | Motion::ScreenBottom,
                    ..
                }
            ) {
                explicit_scroll = true;
            }

            match outcome {
                ModalOutcome::Handled | ModalOutcome::Noop => {}
                ModalOutcome::ClipboardWrite(text) => {
                    if let Err(err) = self.clipboard.set_text(&text) {
                        self.set_error(format!("clipboard write failed: {err}"));
                    }
                }
                ModalOutcome::StatusMessage(msg) => self.set_info(msg),
                ModalOutcome::Scroll(scroll_action) => {
                    self.handle_scroll_action(scroll_action);
                    explicit_scroll = true;
                }
                ModalOutcome::Window(window_action) => {
                    self.handle_window_action(window_action);
                }
                ModalOutcome::CommandLine(event) => {
                    self.handle_cmdline_event(event);
                    explicit_scroll = true;
                }
                ModalOutcome::Search(request) => {
                    self.handle_search_request(request);
                }
            }
        }

        if !explicit_scroll {
            self.ensure_active_cursor_visible();
        }

        let new_mode = self.modal.mode();
        if new_mode != prev_mode {
            self.emit_event(&EditorEvent::ModeChanged {
                from: prev_mode,
                to: new_mode,
            });
        }

        let cur_win_idx = self.active_window_index();
        let cur_buf_id = self.windows[cur_win_idx].buffer_id;
        let cur_version = self.active_buffer().version();
        let cur_cursor = self.windows[cur_win_idx].cursor.pos;

        if cur_buf_id == prev_buf_id && cur_version != prev_version {
            self.emit_event(&EditorEvent::BufferChanged {
                buffer_id: cur_buf_id,
                version: cur_version,
            });
        }
        if cur_cursor != prev_cursor || cur_buf_id != prev_buf_id {
            self.emit_event(&EditorEvent::CursorMoved {
                buffer_id: cur_buf_id,
                pos: cur_cursor,
            });
        }

        Ok(())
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
        &self.buffers[self.active_buffer_index()]
    }

    /// Returns all currently open windows.
    #[must_use]
    pub fn windows(&self) -> &[Window] {
        &self.windows
    }

    /// Returns the currently focused [`Window`].
    #[must_use]
    pub fn active_window(&self) -> &Window {
        &self.windows[self.active_window_index()]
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
        let win = self.active_window();
        let buf = self.active_buffer();
        let mode = self.modal.mode();
        let file_name = display_buffer_name(buf);
        let filetype = self
            .highlighters
            .get(&buf.id())
            .map(|h| h.language().display_name())
            .unwrap_or_else(|| {
                buf.path()
                    .map_or(LanguageId::PlainText, LanguageId::from_path)
                    .display_name()
            });

        StatusInfo {
            mode,
            cursor_shape: mode.cursor_shape(),
            file_name,
            is_dirty: buf.is_dirty(),
            line: win.cursor.pos.line.saturating_add(1),
            col: win.cursor.pos.col_grapheme.saturating_add(1),
            total_lines: buf.len_lines(),
            filetype,
            pending_keys: self.modal.pending_keys().to_owned(),
            message: self.message.clone(),
            is_error_message: self.is_error_message,
        }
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
        self.modal.visual_selection(self.active_window().cursor.pos)
    }

    /// Returns tree-sitter highlight [`Span`]s restricted to the visible lines of `window_id`.
    #[must_use]
    pub fn highlights_for_window(&mut self, window_id: WindowId) -> Vec<Span> {
        let Some(win) = self.windows.iter().find(|w| w.id == window_id) else {
            return Vec::new();
        };
        let buf_id = win.buffer_id;
        let scroll_line = win.scroll_line;
        let viewport_lines = win.viewport_lines.max(1);

        let Some(buf_idx) = self.buffers.iter().position(|b| b.id() == buf_id) else {
            return Vec::new();
        };

        let len_lines = self.buffers[buf_idx].len_lines();
        let start_line = scroll_line.min(len_lines);
        let end_line = scroll_line.saturating_add(viewport_lines).min(len_lines);
        if start_line >= end_line {
            return Vec::new();
        }

        let detected_lang = self.buffers[buf_idx]
            .path()
            .map_or(LanguageId::PlainText, LanguageId::from_path);
        self.ensure_highlighter(buf_id, detected_lang);

        let Some(highlighter) = self.highlighters.get_mut(&buf_id) else {
            return Vec::new();
        };
        highlighter.highlight_range(&self.buffers[buf_idx], Range::lines(start_line, end_line))
    }

    /// Returns active search matches restricted to the visible lines of `window_id`.
    #[must_use]
    pub fn search_matches_for_window(&self, window_id: WindowId) -> Vec<SearchMatch> {
        let Some(win) = self.windows.iter().find(|w| w.id == window_id) else {
            return Vec::new();
        };
        let Some(buf) = self.buffer(win.buffer_id) else {
            return Vec::new();
        };

        let visible = win.scroll_line..win.scroll_line.saturating_add(win.viewport_lines.max(1));

        if self.cmdline.active && window_id == self.active_window {
            if let Some(dir) = self.active_search_prompt_direction() {
                if self.cmdline.text.is_empty() {
                    return Vec::new();
                }
                let mut preview = SearchEngine::new();
                if preview.set_pattern(&self.cmdline.text, dir).is_ok() {
                    return preview.matches_in_lines(buf, visible);
                }
                return Vec::new();
            }
        }

        self.search.matches_in_lines(buf, visible)
    }

    /// Updates the measured viewport dimensions (rows x cols) for `window_id`.
    pub fn set_window_viewport(&mut self, window_id: WindowId, lines: usize, cols: usize) {
        if let Some(win) = self.windows.iter_mut().find(|w| w.id == window_id) {
            win.viewport_lines = lines.max(1);
            win.viewport_cols = cols.max(1);
        }
    }

    /// Scrolls `window_id` vertically by `delta_lines` (positive scrolls down, negative up).
    pub fn scroll_window(&mut self, window_id: WindowId, delta_lines: isize) {
        let Some(win_idx) = self.windows.iter().position(|w| w.id == window_id) else {
            return;
        };
        let buf_id = self.windows[win_idx].buffer_id;
        let max_scroll = self
            .buffer(buf_id)
            .map_or(0, |b| b.len_lines().saturating_sub(1));
        let cur = self.windows[win_idx].scroll_line;
        let next = if delta_lines >= 0 {
            cur.saturating_add(delta_lines.unsigned_abs())
                .min(max_scroll)
        } else {
            cur.saturating_sub(delta_lines.unsigned_abs())
        };
        self.windows[win_idx].scroll_line = next;
    }

    /// Focuses `window_id` if it exists (e.g. on mouse click).
    pub fn focus_window(&mut self, window_id: WindowId) {
        if self.windows.iter().any(|w| w.id == window_id) {
            if self.active_window != window_id && matches!(self.modal.mode(), Mode::Visual(_)) {
                self.modal.set_mode(Mode::Normal);
            }
            self.active_window = window_id;
        }
    }

    /// Moves the cursor inside `window_id` to `pos` (clamped to valid buffer coordinates).
    pub fn set_cursor_in_window(&mut self, window_id: WindowId, pos: Position) {
        let Some(win_idx) = self.windows.iter().position(|w| w.id == window_id) else {
            return;
        };
        let buf_id = self.windows[win_idx].buffer_id;
        let Some(buf_idx) = self.buffers.iter().position(|b| b.id() == buf_id) else {
            return;
        };

        let allow_eol =
            window_id == self.active_window && matches!(self.modal.mode(), Mode::Insert);
        let tabstop = self.config.editor.tabstop.max(1);
        let clamped = self.buffers[buf_idx].clamp_position(pos, allow_eol);
        let prev = self.windows[win_idx].cursor.pos;
        self.windows[win_idx].cursor.pos = clamped;
        self.windows[win_idx].cursor.desired_col =
            self.buffers[buf_idx].visual_col(clamped, tabstop);

        if clamped != prev {
            self.emit_event(&EditorEvent::CursorMoved {
                buffer_id: buf_id,
                pos: clamped,
            });
        }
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
        let Some(buf_idx) = self
            .buffers
            .iter()
            .position(|b| b.path().is_some_and(|p| paths_match(p, path)))
        else {
            return Ok(false);
        };

        if self.buffers[buf_idx].is_dirty() {
            return Ok(false);
        }

        let loaded = read_file(path)?;
        self.buffers[buf_idx].reset_contents(
            &loaded.text,
            loaded.encoding,
            loaded.line_ending,
            loaded.trailing_newline,
        );

        let buf_id = self.buffers[buf_idx].id();
        let version = self.buffers[buf_idx].version();
        self.clamp_windows_for_buffer(buf_id, None);
        self.emit_event(&EditorEvent::BufferChanged {
            buffer_id: buf_id,
            version,
        });
        Ok(true)
    }

    // -------------------------------------------------------------------------
    // Internal helpers
    // -------------------------------------------------------------------------

    fn active_window_index(&self) -> usize {
        self.windows
            .iter()
            .position(|w| w.id == self.active_window)
            .unwrap_or(0)
    }

    fn active_buffer_index(&self) -> usize {
        let buf_id = self.windows[self.active_window_index()].buffer_id;
        self.buffers
            .iter()
            .position(|b| b.id() == buf_id)
            .unwrap_or(0)
    }

    fn clear_message(&mut self) {
        self.message = None;
        self.is_error_message = false;
    }

    fn set_info(&mut self, msg: String) {
        self.message = Some(msg);
        self.is_error_message = false;
    }

    fn set_error(&mut self, msg: String) {
        self.message = Some(msg);
        self.is_error_message = true;
    }

    fn emit_event(&mut self, event: &EditorEvent) {
        for hook in &mut self.hooks {
            hook.on_event(event);
        }
    }

    fn ensure_highlighter(&mut self, buf_id: BufferId, lang: LanguageId) {
        if let Some(hl) = self.highlighters.get_mut(&buf_id) {
            if hl.language() != lang {
                if let Err(err) = hl.set_language(lang) {
                    tracing::warn!(error = %err, "failed to switch syntax highlighter language");
                }
            }
            return;
        }
        match Highlighter::new(lang) {
            Ok(hl) => {
                self.highlighters.insert(buf_id, hl);
            }
            Err(err) => {
                tracing::warn!(error = %err, "failed to initialize syntax highlighter");
            }
        }
    }

    fn focus_buffer_in_active_window(&mut self, buf_id: BufferId) {
        let win_idx = self.active_window_index();
        let switching = self.windows[win_idx].buffer_id != buf_id;
        self.windows[win_idx].buffer_id = buf_id;
        if switching {
            self.windows[win_idx].cursor = Cursor::at(0, 0);
            self.windows[win_idx].scroll_line = 0;
            self.windows[win_idx].scroll_col = 0;
        } else {
            self.clamp_windows_for_buffer(buf_id, None);
        }
    }

    fn clamp_windows_for_buffer(&mut self, buf_id: BufferId, skip_window: Option<WindowId>) {
        let Some(buf_idx) = self.buffers.iter().position(|b| b.id() == buf_id) else {
            return;
        };
        let last_line = self.buffers[buf_idx].len_lines().saturating_sub(1);
        let tabstop = self.config.editor.tabstop.max(1);
        for win in &mut self.windows {
            if win.buffer_id != buf_id || skip_window == Some(win.id) {
                continue;
            }
            let allow_eol =
                win.id == self.active_window && matches!(self.modal.mode(), Mode::Insert);
            let clamped = self.buffers[buf_idx].clamp_position(win.cursor.pos, allow_eol);
            win.cursor.pos = clamped;
            win.cursor.desired_col = self.buffers[buf_idx].visual_col(clamped, tabstop);
            win.scroll_line = win.scroll_line.min(last_line);
        }
    }

    fn move_active_cursor(&mut self, pos: Position) {
        let win_idx = self.active_window_index();
        let buf_idx = self.active_buffer_index();
        let allow_eol = matches!(self.modal.mode(), Mode::Insert);
        let tabstop = self.config.editor.tabstop.max(1);
        let clamped = self.buffers[buf_idx].clamp_position(pos, allow_eol);
        self.windows[win_idx].cursor.pos = clamped;
        self.windows[win_idx].cursor.desired_col =
            self.buffers[buf_idx].visual_col(clamped, tabstop);
    }

    fn ensure_active_cursor_visible(&mut self) {
        let win_idx = self.active_window_index();
        let buf_idx = self.active_buffer_index();
        let height = self.windows[win_idx].viewport_lines.max(1);
        let total_lines = self.buffers[buf_idx].len_lines().max(1);
        let max_scroll = total_lines.saturating_sub(1);
        let cursor_line = self.windows[win_idx].cursor.pos.line.min(max_scroll);
        let scrolloff = self.config.editor.scrolloff.min(height / 2);

        let mut scroll = self.windows[win_idx].scroll_line.min(max_scroll);
        let top_margin = scroll.saturating_add(scrolloff);
        if cursor_line < top_margin {
            scroll = cursor_line.saturating_sub(scrolloff);
        } else {
            let bottom_edge = scroll.saturating_add(height.saturating_sub(1));
            let bottom_margin = bottom_edge.saturating_sub(scrolloff);
            if cursor_line > bottom_margin {
                let desired_bottom = cursor_line.saturating_add(scrolloff);
                scroll = desired_bottom
                    .saturating_add(1)
                    .saturating_sub(height)
                    .min(max_scroll);
            }
        }
        self.windows[win_idx].scroll_line = scroll;

        if self.config.editor.wrap {
            self.windows[win_idx].scroll_col = 0;
        } else {
            let width = self.windows[win_idx].viewport_cols.max(1);
            let tabstop = self.config.editor.tabstop.max(1);
            let visual_col =
                self.buffers[buf_idx].visual_col(self.windows[win_idx].cursor.pos, tabstop);
            let mut scroll_col = self.windows[win_idx].scroll_col;
            if visual_col < scroll_col {
                scroll_col = visual_col;
            } else if visual_col >= scroll_col.saturating_add(width) {
                scroll_col = visual_col.saturating_add(1).saturating_sub(width);
            }
            self.windows[win_idx].scroll_col = scroll_col;
        }
    }

    fn handle_scroll_action(&mut self, action: ScrollAction) {
        let win_idx = self.active_window_index();
        let buf_idx = self.active_buffer_index();
        let height = self.windows[win_idx].viewport_lines.max(1);
        let total_lines = self.buffers[buf_idx].len_lines().max(1);
        let last_line = total_lines.saturating_sub(1);
        let page_max_scroll = total_lines.saturating_sub(height);
        let tabstop = self.config.editor.tabstop.max(1);

        let half = (height / 2).max(1);
        let full = height.saturating_sub(2).max(1);

        let cur_line = self.windows[win_idx].cursor.pos.line.min(last_line);
        let cur_scroll = self.windows[win_idx].scroll_line.min(last_line);

        match action {
            ScrollAction::HalfPageDown => {
                let new_line = cur_line.saturating_add(half).min(last_line);
                let new_scroll = cur_scroll.saturating_add(half).min(page_max_scroll);
                self.windows[win_idx].scroll_line = new_scroll;
                let col = first_non_blank_col(&self.buffers[buf_idx], new_line);
                let pos = Position::new(new_line, col);
                self.windows[win_idx].cursor.pos = pos;
                self.windows[win_idx].cursor.desired_col =
                    self.buffers[buf_idx].visual_col(pos, tabstop);
            }
            ScrollAction::HalfPageUp => {
                let new_line = cur_line.saturating_sub(half);
                let new_scroll = cur_scroll.saturating_sub(half);
                self.windows[win_idx].scroll_line = new_scroll;
                let col = first_non_blank_col(&self.buffers[buf_idx], new_line);
                let pos = Position::new(new_line, col);
                self.windows[win_idx].cursor.pos = pos;
                self.windows[win_idx].cursor.desired_col =
                    self.buffers[buf_idx].visual_col(pos, tabstop);
            }
            ScrollAction::PageDown => {
                let new_scroll = cur_scroll.saturating_add(full).min(page_max_scroll);
                let new_line = cur_line.saturating_add(full).max(new_scroll).min(last_line);
                self.windows[win_idx].scroll_line = new_scroll;
                let col = first_non_blank_col(&self.buffers[buf_idx], new_line);
                let pos = Position::new(new_line, col);
                self.windows[win_idx].cursor.pos = pos;
                self.windows[win_idx].cursor.desired_col =
                    self.buffers[buf_idx].visual_col(pos, tabstop);
            }
            ScrollAction::PageUp => {
                let new_scroll = cur_scroll.saturating_sub(full);
                let bottom_visible = new_scroll
                    .saturating_add(height.saturating_sub(1))
                    .min(last_line);
                let new_line = cur_line.saturating_sub(full).min(bottom_visible);
                self.windows[win_idx].scroll_line = new_scroll;
                let col = first_non_blank_col(&self.buffers[buf_idx], new_line);
                let pos = Position::new(new_line, col);
                self.windows[win_idx].cursor.pos = pos;
                self.windows[win_idx].cursor.desired_col =
                    self.buffers[buf_idx].visual_col(pos, tabstop);
            }
            ScrollAction::CenterCursor => {
                self.windows[win_idx].scroll_line = cur_line.saturating_sub(height / 2);
            }
            ScrollAction::CursorTop => {
                self.windows[win_idx].scroll_line = cur_line;
            }
            ScrollAction::CursorBottom => {
                self.windows[win_idx].scroll_line =
                    cur_line.saturating_sub(height.saturating_sub(1));
            }
        }
    }

    fn handle_window_action(&mut self, action: WindowAction) {
        match action {
            WindowAction::FocusLeft => {
                if let Some(target) = self
                    .split_layout
                    .navigate(self.active_window, NavDirection::Left)
                {
                    self.focus_window(target);
                }
            }
            WindowAction::FocusDown => {
                if let Some(target) = self
                    .split_layout
                    .navigate(self.active_window, NavDirection::Down)
                {
                    self.focus_window(target);
                }
            }
            WindowAction::FocusUp => {
                if let Some(target) = self
                    .split_layout
                    .navigate(self.active_window, NavDirection::Up)
                {
                    self.focus_window(target);
                }
            }
            WindowAction::FocusRight => {
                if let Some(target) = self
                    .split_layout
                    .navigate(self.active_window, NavDirection::Right)
                {
                    self.focus_window(target);
                }
            }
            WindowAction::FocusNext => {
                if let Some(target) = self.split_layout.next_window(self.active_window) {
                    self.focus_window(target);
                }
            }
            WindowAction::SplitHorizontal => {
                self.split_active_window(SplitDirection::Horizontal, None);
            }
            WindowAction::SplitVertical => {
                self.split_active_window(SplitDirection::Vertical, None);
            }
            WindowAction::Close => {
                self.close_active_window(false);
            }
        }
    }

    fn split_active_window(&mut self, direction: SplitDirection, path: Option<&Path>) {
        let active_id = self.active_window;
        let current = self.active_window().clone();
        let new_id = WindowId(self.next_window_id);
        self.next_window_id = self.next_window_id.saturating_add(1);

        let mut new_win = Window::new(new_id, current.buffer_id);
        new_win.cursor = current.cursor;
        new_win.scroll_line = current.scroll_line;
        new_win.scroll_col = current.scroll_col;
        new_win.viewport_lines = current.viewport_lines;
        new_win.viewport_cols = current.viewport_cols;

        self.split_layout.split(active_id, new_id, direction);
        self.windows.push(new_win);
        self.focus_window(new_id);

        if let Some(target_path) = path {
            if let Err(err) = self.open_file(target_path) {
                self.set_error(err.to_string());
            }
        }
    }

    fn close_active_window(&mut self, force: bool) {
        if self.windows.len() <= 1 {
            let any_dirty = self.buffers.iter().any(Buffer::is_dirty);
            if let Err(err) = check_dirty_guard(any_dirty, force) {
                self.set_error(err.to_string());
                return;
            }
            self.should_quit = true;
            return;
        }

        let closing_id = self.active_window;
        if let Some(fallback_id) = self.split_layout.close(closing_id) {
            self.windows.retain(|w| w.id != closing_id);
            self.focus_window(fallback_id);
        }
    }

    fn active_search_prompt_direction(&self) -> Option<SearchDirection> {
        match self.cmdline_kind {
            Some(CommandLineKind::SearchForward) => Some(SearchDirection::Forward),
            Some(CommandLineKind::SearchBackward) => Some(SearchDirection::Backward),
            Some(CommandLineKind::Ex) | None => None,
        }
    }

    fn update_incremental_search_preview(&mut self) {
        let Some(dir) = self.active_search_prompt_direction() else {
            return;
        };
        let Some((orig_cursor, orig_scroll)) = self.search_origin else {
            return;
        };

        let preview_match = SearchEngine::incremental_preview(
            self.active_buffer(),
            &self.cmdline.text,
            dir,
            orig_cursor.pos,
        );
        if let Some(matched) = preview_match {
            self.move_active_cursor(matched.range.start);
            self.ensure_active_cursor_visible();
        } else {
            let win_idx = self.active_window_index();
            self.windows[win_idx].cursor = orig_cursor;
            self.windows[win_idx].scroll_line = orig_scroll;
        }
    }

    fn handle_cmdline_event(&mut self, event: CommandLineEvent) {
        match event {
            CommandLineEvent::Open(kind) => {
                self.cmdline_kind = Some(kind);
                self.cmdline = CommandLineState {
                    active: true,
                    prefix: kind.prefix(),
                    text: String::new(),
                    cursor_col: 0,
                };
                match kind {
                    CommandLineKind::Ex => {
                        self.ex_history.reset_navigation();
                        self.search_origin = None;
                    }
                    CommandLineKind::SearchForward | CommandLineKind::SearchBackward => {
                        self.search_history.reset_navigation();
                        let win = self.active_window();
                        self.search_origin = Some((win.cursor, win.scroll_line));
                    }
                }
            }
            CommandLineEvent::PushChar(ch) => {
                self.cmdline.text.push(ch);
                self.cmdline.cursor_col = grapheme_count(&self.cmdline.text);
                self.update_incremental_search_preview();
            }
            CommandLineEvent::Backspace => {
                if self.cmdline.text.is_empty() {
                    self.cancel_cmdline();
                    self.modal.set_mode(Mode::Normal);
                } else {
                    let prev = prev_grapheme_boundary(&self.cmdline.text, self.cmdline.text.len());
                    self.cmdline.text.truncate(prev);
                    self.cmdline.cursor_col = grapheme_count(&self.cmdline.text);
                    self.update_incremental_search_preview();
                }
            }
            CommandLineEvent::HistoryPrev => {
                let entry = match self.cmdline_kind {
                    Some(CommandLineKind::Ex) => self
                        .ex_history
                        .prev_entry(&self.cmdline.text)
                        .map(str::to_owned),
                    Some(CommandLineKind::SearchForward | CommandLineKind::SearchBackward) => self
                        .search_history
                        .prev_entry(&self.cmdline.text)
                        .map(str::to_owned),
                    None => None,
                };
                if let Some(text) = entry {
                    self.cmdline.cursor_col = grapheme_count(&text);
                    self.cmdline.text = text;
                    self.update_incremental_search_preview();
                }
            }
            CommandLineEvent::HistoryNext => {
                let entry = match self.cmdline_kind {
                    Some(CommandLineKind::Ex) => self.ex_history.next_entry().map(str::to_owned),
                    Some(CommandLineKind::SearchForward | CommandLineKind::SearchBackward) => {
                        self.search_history.next_entry().map(str::to_owned)
                    }
                    None => None,
                };
                if let Some(text) = entry {
                    self.cmdline.cursor_col = grapheme_count(&text);
                    self.cmdline.text = text;
                    self.update_incremental_search_preview();
                }
            }
            CommandLineEvent::Cancel => {
                self.cancel_cmdline();
            }
            CommandLineEvent::Submit => {
                self.submit_cmdline();
            }
        }
    }

    fn cancel_cmdline(&mut self) {
        if let Some((orig_cursor, orig_scroll)) = self.search_origin.take() {
            let win_idx = self.active_window_index();
            self.windows[win_idx].cursor = orig_cursor;
            self.windows[win_idx].scroll_line = orig_scroll;
        }
        match self.cmdline_kind.take() {
            Some(CommandLineKind::Ex) => self.ex_history.reset_navigation(),
            Some(CommandLineKind::SearchForward | CommandLineKind::SearchBackward) => {
                self.search_history.reset_navigation();
            }
            None => {}
        }
        self.cmdline = CommandLineState::default();
    }

    fn submit_cmdline(&mut self) {
        let kind = self.cmdline_kind.take();
        let input = std::mem::take(&mut self.cmdline.text);
        self.cmdline = CommandLineState::default();
        let origin = self.search_origin.take();

        match kind {
            Some(CommandLineKind::Ex) => {
                self.ex_history.reset_navigation();
                let trimmed = input.trim();
                if trimmed.is_empty() {
                    return;
                }
                self.ex_history.push(trimmed.to_owned());
                match vimrs_ex::parse(trimmed) {
                    Ok(cmd) => self.execute_ex_command(cmd),
                    Err(err) => self.set_error(err.to_string()),
                }
            }
            Some(CommandLineKind::SearchForward | CommandLineKind::SearchBackward) => {
                self.search_history.reset_navigation();
                let dir = if kind == Some(CommandLineKind::SearchForward) {
                    SearchDirection::Forward
                } else {
                    SearchDirection::Backward
                };
                let start_pos =
                    origin.map_or_else(|| self.active_window().cursor.pos, |(c, _)| c.pos);

                if input.is_empty() {
                    if let Some(prev_pat) = self.search.pattern().map(str::to_owned) {
                        if let Err(err) = self.search.set_pattern(&prev_pat, dir) {
                            self.set_error(err.to_string());
                            return;
                        }
                        if let Some(m) =
                            self.search
                                .find_next(self.active_buffer(), start_pos, false, 1)
                        {
                            self.move_active_cursor(m.range.start);
                            self.ensure_active_cursor_visible();
                        } else {
                            self.set_error(ExError::PatternNotFound(prev_pat).to_string());
                        }
                    }
                    return;
                }

                self.search_history.push(input.clone());
                if let Err(err) = self.search.set_pattern(&input, dir) {
                    if let Some((orig_cursor, orig_scroll)) = origin {
                        let win_idx = self.active_window_index();
                        self.windows[win_idx].cursor = orig_cursor;
                        self.windows[win_idx].scroll_line = orig_scroll;
                    }
                    self.set_error(err.to_string());
                    return;
                }

                if let Some(m) = self
                    .search
                    .find_next(self.active_buffer(), start_pos, false, 1)
                {
                    self.move_active_cursor(m.range.start);
                    self.ensure_active_cursor_visible();
                } else {
                    if let Some((orig_cursor, orig_scroll)) = origin {
                        let win_idx = self.active_window_index();
                        self.windows[win_idx].cursor = orig_cursor;
                        self.windows[win_idx].scroll_line = orig_scroll;
                    }
                    self.set_error(ExError::PatternNotFound(input).to_string());
                }
            }
            None => {}
        }
    }

    fn handle_search_request(&mut self, request: SearchRequest) {
        match request {
            SearchRequest::Repeat { reverse, count } => {
                let Some(pattern) = self.search.pattern().map(str::to_owned) else {
                    self.set_error("E35: No previous regular expression".to_owned());
                    return;
                };
                let from = self.active_window().cursor.pos;
                if let Some(m) = self
                    .search
                    .find_next(self.active_buffer(), from, reverse, count)
                {
                    self.move_active_cursor(m.range.start);
                    self.ensure_active_cursor_visible();
                } else {
                    self.set_error(ExError::PatternNotFound(pattern).to_string());
                }
            }
            SearchRequest::WordUnderCursor { forward } => {
                let from = self.active_window().cursor.pos;
                let Some(pattern) =
                    SearchEngine::word_pattern_under_cursor(self.active_buffer(), from)
                else {
                    self.set_error("E348: No string under cursor".to_owned());
                    return;
                };
                let dir = if forward {
                    SearchDirection::Forward
                } else {
                    SearchDirection::Backward
                };
                if let Err(err) = self.search.set_pattern(&pattern, dir) {
                    self.set_error(err.to_string());
                    return;
                }
                self.search_history.push(pattern.clone());
                if let Some(m) = self.search.find_next(self.active_buffer(), from, false, 1) {
                    self.move_active_cursor(m.range.start);
                    self.ensure_active_cursor_visible();
                } else {
                    self.set_error(ExError::PatternNotFound(pattern).to_string());
                }
            }
        }
    }

    fn write_active_buffer(&mut self, path: Option<PathBuf>, mark_saved_on_copy: bool) -> bool {
        let buf_idx = self.active_buffer_index();
        let existing_path = self.buffers[buf_idx].path().map(Path::to_path_buf);
        let Some(dest) = path.clone().or_else(|| existing_path.clone()) else {
            self.set_error(ExError::NoFileName.to_string());
            return false;
        };

        if let Err(err) = write_file_atomic(&dest, &self.buffers[buf_idx]) {
            self.set_error(err.to_string());
            return false;
        }

        let buf_id = self.buffers[buf_idx].id();
        let lines = self.buffers[buf_idx].len_lines();
        let is_same_or_unnamed = existing_path
            .as_deref()
            .is_none_or(|orig| paths_match(orig, &dest));

        if existing_path.is_none() || (mark_saved_on_copy && path.is_some()) {
            self.buffers[buf_idx].set_path(Some(dest.clone()));
            self.ensure_highlighter(buf_id, LanguageId::from_path(&dest));
        }
        if is_same_or_unnamed || mark_saved_on_copy {
            self.buffers[buf_idx].mark_saved();
        }

        self.emit_event(&EditorEvent::BufferSaved {
            buffer_id: buf_id,
            path: dest.clone(),
        });
        self.set_info(format!("\"{}\" {lines}L written", dest.display()));
        true
    }

    fn execute_ex_command(&mut self, cmd: ExCommand) {
        match cmd {
            ExCommand::Write { path, force: _ } => {
                let _ = self.write_active_buffer(path, false);
            }
            ExCommand::Quit { force } => {
                self.close_active_window(force);
            }
            ExCommand::WriteQuit { path, force } => {
                if self.write_active_buffer(path, true) {
                    self.close_active_window(force);
                }
            }
            ExCommand::Exit { force } => {
                if self.active_buffer().is_dirty() && !self.write_active_buffer(None, true) {
                    return;
                }
                self.close_active_window(force);
            }
            ExCommand::Edit { path, force } => {
                let cur_buf_id = self.active_window().buffer_id;
                let shared_by_other_window = self
                    .windows
                    .iter()
                    .filter(|w| w.buffer_id == cur_buf_id)
                    .count()
                    > 1;
                if !shared_by_other_window {
                    if let Err(err) = check_dirty_guard(self.active_buffer().is_dirty(), force) {
                        self.set_error(err.to_string());
                        return;
                    }
                }
                if let Err(err) = self.open_file_inner(&path, force) {
                    self.set_error(err.to_string());
                }
            }
            ExCommand::GotoLine(line_1based) => {
                let last_line = self.active_buffer().len_lines().saturating_sub(1);
                let target_line = line_1based.saturating_sub(1).min(last_line);
                self.move_active_cursor(Position::new(target_line, 0));
                self.ensure_active_cursor_visible();
            }
            ExCommand::Substitute {
                range,
                pattern,
                replacement,
                flags,
            } => {
                let buf_idx = self.active_buffer_index();
                let cur_line = self.active_window().cursor.pos.line;
                match substitute(
                    &mut self.buffers[buf_idx],
                    cur_line,
                    range,
                    &pattern,
                    &replacement,
                    flags,
                ) {
                    Ok(res) => {
                        let buf_id = self.buffers[buf_idx].id();
                        let active_id = self.active_window;
                        self.move_active_cursor(res.cursor_after);
                        self.clamp_windows_for_buffer(buf_id, Some(active_id));
                        self.ensure_active_cursor_visible();
                        self.set_info(format!(
                            "{} substitution(s) on {} line(s)",
                            res.replacements, res.lines_changed
                        ));
                    }
                    Err(err) => self.set_error(err.to_string()),
                }
            }
            ExCommand::Set(options) => {
                for opt in options {
                    match opt {
                        SetOption::Number(toggle) => {
                            apply_option_toggle(&mut self.config.editor.number, toggle);
                        }
                        SetOption::RelativeNumber(toggle) => {
                            apply_option_toggle(&mut self.config.editor.relativenumber, toggle);
                        }
                        SetOption::Wrap(toggle) => {
                            apply_option_toggle(&mut self.config.editor.wrap, toggle);
                        }
                    }
                }
            }
            ExCommand::Split { vertical, path } => {
                let dir = if vertical {
                    SplitDirection::Vertical
                } else {
                    SplitDirection::Horizontal
                };
                self.split_active_window(dir, path.as_deref());
            }
            ExCommand::BufferNext => {
                self.cycle_buffer(true);
            }
            ExCommand::BufferPrev => {
                self.cycle_buffer(false);
            }
            ExCommand::BufferList => {
                let active_buf_id = self.active_window().buffer_id;
                let listing = self
                    .buffers
                    .iter()
                    .map(|buf| {
                        let marker = if buf.id() == active_buf_id { "%a" } else { " " };
                        let dirty = if buf.is_dirty() { " [+]" } else { "" };
                        let name = display_buffer_name(buf);
                        format!("{} {marker} \"{name}\"{dirty}", buf.id().0)
                    })
                    .collect::<Vec<_>>()
                    .join("  ");
                self.set_info(listing);
            }
            ExCommand::NoHighlight => {
                self.search.clear_highlight();
            }
        }
    }

    fn cycle_buffer(&mut self, forward: bool) {
        if self.buffers.len() <= 1 {
            return;
        }
        let idx = self.active_buffer_index();
        let next_idx = if forward {
            (idx + 1) % self.buffers.len()
        } else if idx == 0 {
            self.buffers.len() - 1
        } else {
            idx - 1
        };
        let next_id = self.buffers[next_idx].id();
        self.focus_buffer_in_active_window(next_id);
    }
}

fn build_buffer_for_path(
    id: BufferId,
    path: &Path,
    loaded: Option<vimrs_ex::LoadedFile>,
) -> Buffer {
    if let Some(loaded) = loaded {
        Buffer::from_file_contents(
            id,
            path.to_path_buf(),
            &loaded.text,
            loaded.encoding,
            loaded.line_ending,
            loaded.trailing_newline,
        )
    } else {
        let mut buf = Buffer::new(id);
        buf.set_path(Some(path.to_path_buf()));
        buf.set_trailing_newline(true);
        buf
    }
}

fn display_buffer_name(buf: &Buffer) -> String {
    buf.path().and_then(|p| p.file_name()).map_or_else(
        || "[No Name]".to_owned(),
        |n| n.to_string_lossy().into_owned(),
    )
}

fn paths_match(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

fn apply_option_toggle(field: &mut bool, toggle: OptionToggle) {
    match toggle {
        OptionToggle::Enable => *field = true,
        OptionToggle::Disable => *field = false,
        OptionToggle::Toggle => *field = !*field,
    }
}

fn first_non_blank_col(buffer: &Buffer, line: usize) -> usize {
    let Some(text) = buffer.line_text(line) else {
        return 0;
    };
    let mut col = 0usize;
    for ch in text.chars() {
        if ch != ' ' && ch != '\t' {
            return col;
        }
        col += 1;
    }
    col.saturating_sub(1)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use tempfile::TempDir;

    use super::*;

    #[derive(Clone, Debug, Default)]
    struct TestClipboard {
        data: Arc<Mutex<String>>,
    }

    impl Clipboard for TestClipboard {
        fn get_text(&mut self) -> Result<String, String> {
            self.data
                .lock()
                .map(|g| g.clone())
                .map_err(|e| e.to_string())
        }

        fn set_text(&mut self, text: &str) -> Result<(), String> {
            self.data
                .lock()
                .map(|mut g| *g = text.to_owned())
                .map_err(|e| e.to_string())
        }
    }

    struct RecordingHook {
        events: Arc<Mutex<Vec<EditorEvent>>>,
    }

    impl EditorHook for RecordingHook {
        fn name(&self) -> &str {
            "recording"
        }

        fn on_event(&mut self, event: &EditorEvent) {
            if let Ok(mut list) = self.events.lock() {
                list.push(event.clone());
            }
        }
    }

    #[test]
    fn editing_clipboard_and_hooks_work_end_to_end() {
        let clip = TestClipboard::default();
        let events = Arc::new(Mutex::new(Vec::new()));
        let mut ed = Editor::with_text("hello world").with_clipboard(Box::new(clip.clone()));
        ed.register_hook(Box::new(RecordingHook {
            events: Arc::clone(&events),
        }));

        ed.handle_keys("\"+yiw").expect("yank to clipboard");
        assert_eq!(*clip.data.lock().expect("lock"), "hello");

        *clip.data.lock().expect("lock") = "VIMRS".to_owned();
        ed.handle_keys("$a <Esc>\"+p")
            .expect("paste from clipboard");
        assert_eq!(ed.active_buffer().text(), "hello world VIMRS");

        let recorded = events.lock().expect("events");
        assert!(recorded
            .iter()
            .any(|e| matches!(e, EditorEvent::ModeChanged { .. })));
        assert!(recorded
            .iter()
            .any(|e| matches!(e, EditorEvent::BufferChanged { .. })));
        assert!(recorded
            .iter()
            .any(|e| matches!(e, EditorEvent::CursorMoved { .. })));
    }

    #[test]
    fn incremental_search_preview_cancel_submit_and_word_search() {
        let mut ed = Editor::with_text("alpha foo beta\ngamma foo delta\nfoo end");
        let win = ed.active_window_id();

        // Incremental preview jumps to match while typing and restores on <Esc>.
        ed.handle_keys("/foo").expect("type search");
        assert!(ed.cmdline().active);
        assert_eq!(ed.active_window().cursor.pos, Position::new(0, 6));
        assert_eq!(ed.search_matches_for_window(win).len(), 3);

        ed.handle_keys("<Esc>").expect("cancel search");
        assert!(!ed.cmdline().active);
        assert_eq!(ed.active_window().cursor.pos, Position::new(0, 0));

        // Submit commits search and enables n/N/:noh.
        ed.handle_keys("/foo<CR>").expect("submit search");
        assert_eq!(ed.active_window().cursor.pos, Position::new(0, 6));
        ed.handle_keys("n").expect("next match");
        assert_eq!(ed.active_window().cursor.pos, Position::new(1, 6));
        ed.handle_keys(":noh<CR>").expect("clear highlight");
        assert!(ed.search_matches_for_window(win).is_empty());

        // Word under cursor `*` and `#`.
        ed.handle_keys("gg*").expect("star search");
        assert_eq!(ed.active_window().cursor.pos, Position::new(0, 0));
    }

    #[test]
    fn splits_buffers_files_and_dirty_guard() {
        let dir = TempDir::new().expect("tempdir");
        let rs_file = dir.path().join("demo.rs");
        std::fs::write(&rs_file, "pub fn main() {}\n").expect("write rs");

        let mut ed = Editor::new(Config::default());
        ed.open_file(&rs_file).expect("open rs");
        assert_eq!(ed.status().filetype, "rust");
        assert!(!ed.highlights_for_window(ed.active_window_id()).is_empty());

        // Split and navigate.
        ed.handle_keys(":vsp<CR>").expect("vsp");
        assert_eq!(ed.windows().len(), 2);
        let second = ed.active_window_id();
        ed.handle_keys("<C-w>h").expect("focus left");
        assert_ne!(ed.active_window_id(), second);
        ed.handle_keys("<C-w>q").expect("close split");
        assert_eq!(ed.windows().len(), 1);
        assert!(!ed.should_quit());

        // Dirty guard on :q and override with :q!.
        ed.handle_keys("A // edit<Esc>:q<CR>").expect("dirty quit");
        assert!(!ed.should_quit());
        assert!(ed.status().is_error_message);
        ed.handle_keys(":q!<CR>").expect("force quit");
        assert!(ed.should_quit());
    }

    #[test]
    fn scroll_viewport_and_reload_if_clean() {
        let dir = TempDir::new().expect("tempdir");
        let file = dir.path().join("lines.txt");
        let body = (0..100)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&file, format!("{body}\n")).expect("write");

        let mut ed = Editor::new(Config::default());
        ed.open_file(&file).expect("open");
        let win = ed.active_window_id();
        ed.set_window_viewport(win, 20, 80);

        ed.handle_keys(":50<CR>zz").expect("goto 50 and center");
        assert_eq!(ed.active_window().cursor.pos.line, 49);
        assert_eq!(ed.active_window().scroll_line, 39);

        ed.scroll_window(win, -5);
        assert_eq!(ed.active_window().scroll_line, 34);

        ed.set_cursor_in_window(win, Position::new(10, 2));
        assert_eq!(ed.active_window().cursor.pos, Position::new(10, 2));

        std::fs::write(&file, "reloaded\n").expect("external write");
        assert!(ed.reload_file_if_clean(&file).expect("reload"));
        assert_eq!(ed.active_buffer().text(), "reloaded");
    }
}
