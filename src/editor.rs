//! Top-level headless [`Editor`] facade wiring core, modal, ex, syntax, config, and windows.

use std::borrow::Cow;
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};

use ropey::Rope;
use thiserror::Error;
use vimrs_config::{find_installed_theme_by_name, Color, Config, Theme};
use vimrs_core::grapheme::{grapheme_count, prev_grapheme_boundary};
use vimrs_core::{
    Buffer, BufferId, CoreError, Cursor, Edit, LineEnding, Position, Range, Selection,
    SelectionKind, TextEncoding, Transaction,
};
use vimrs_ex::{
    check_dirty_guard, plan_substitute, read_file, substitute, write_file_atomic, ExCommand,
    ExError, History, LineRange, LoadedRopeFile, OptionToggle, SearchDirection, SearchEngine,
    SearchMatch, SetOption, SetOptionQuery, SubstituteFlags, SubstituteResult,
};
use vimrs_modal::{
    Action, CommandLineEvent, CommandLineKind, CursorShape, KeyCode, KeyEvent, ModalEngine,
    ModalError, ModalOutcome, Mode, Motion, ScrollAction, SearchRequest, ViewportContext,
    WindowAction,
};
use vimrs_syntax::{HighlightGroup, Highlighter, LanguageId, Span};

use crate::clipboard::{Clipboard, MemoryClipboard};
use crate::coding::{
    build_duplicate_lines_transaction, build_indent_transaction, build_toggle_comment_transaction,
    closing_pair_for, find_matching_bracket, is_closing_pair_char, smart_enter_plan,
    word_bounds_at,
};
use crate::hooks::{EditorEvent, EditorHook, LspDiagnosticCache};
use crate::keymap::{
    apply_hujk_remap, apply_thai_langmap, match_leader_sequence, LeaderCommand, LeaderStep,
};
use crate::symbol_assist::compute_symbol_completions;
use crate::web_assist::{
    compute_web_completions, detect_auto_close_tag, extract_opening_tag_at_cursor,
    find_matching_closing_tag, find_unclosed_outer_tag, smart_html_tag_enter, supports_html_tags,
    try_emmet_expand, CompletionItem,
};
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

/// One-shot UI panel/action request triggered by an Ex command (e.g. `:ext`, `:settings`, `:Runcode`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum UiPanelRequest {
    /// No panel requested.
    #[default]
    None,
    /// Open the VS Code / Open VSX Extensions panel.
    OpenExtensions,
    /// Open the interactive Neovim / macOS Settings panel.
    OpenSettings,
    /// Open the floating AI Code Assist palette (`:Assist`).
    OpenCodeAssist,
    /// Run the saved active source file in an external terminal (`:Runcode [args...]`).
    Runcode(Vec<String>),
}

/// Disposition for an offloaded regex buffer search.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SearchJumpMode {
    /// Incremental live search preview while `/` or `?` is still open.
    Preview {
        /// Original cursor and scroll offset to restore if preview finds no matches.
        origin: (Cursor, usize),
    },
    /// Committed `/` or `?` submission or `*`/`#` word search.
    Commit {
        /// Display pattern used for error reporting (`E486: Pattern not found`).
        display_pattern: String,
        /// Optional origin to restore on miss (when coming from prompt submission).
        origin: Option<(Cursor, usize)>,
    },
    /// Repeat last search (`n` / `N`).
    Repeat,
}

/// Non-blocking I/O, theme, or heavy-search request queued by [`Editor`] when
/// `async_io_deferred` is enabled (used by the GUI worker pool so UI never blocks).
#[derive(Clone, Debug)]
pub enum AsyncIoRequest {
    /// Streamingly write `rope` atomically to `path` on a background I/O worker.
    WriteBuffer {
        /// Source buffer identifier.
        buffer_id: BufferId,
        /// Destination file path.
        path: PathBuf,
        /// O(1) structural rope snapshot at the moment save was requested.
        rope: Rope,
        /// Target file encoding.
        encoding: TextEncoding,
        /// Target line ending.
        line_ending: LineEnding,
        /// Trailing EOF newline flag.
        trailing_newline: bool,
        /// Buffer version matching `rope`.
        saved_version: u64,
        /// Whether this save marks the buffer clean even when saving to a new copy path.
        mark_saved_on_copy: bool,
        /// Optional `:wq` / `:x` close force flag once write succeeds.
        close_window_after: Option<bool>,
        /// Optional `:Runcode` args to execute once save completes.
        runcode_args: Option<Vec<String>>,
    },
    /// Streamingly read `path` into a [`LoadedRopeFile`] off the UI thread.
    OpenFile {
        /// File path to load.
        path: PathBuf,
        /// Whether to force reload if already open.
        force_reload: bool,
    },
    /// Atomically write configuration to `~/.config/vimrs/config.toml` off the UI thread.
    SaveConfig {
        /// Snapshot configuration to serialize and persist.
        config: Box<Config>,
        /// If `true`, open the config file in a buffer once written.
        open_after: bool,
    },
    /// Reload configuration + theme from disk off the UI thread.
    ReloadConfig,
    /// Search installed VS Code theme directories off the UI thread (`:colorscheme <name>`).
    LoadColorscheme {
        /// Theme name requested by the user.
        name: String,
    },
    /// Execute a full-buffer regex search on a cloned `Rope` off the UI thread.
    SearchBuffer {
        /// Target buffer ID.
        buffer_id: BufferId,
        /// Buffer version matching `rope`.
        version: u64,
        /// O(1) structural rope snapshot.
        rope: Rope,
        /// Compiled effective regex pattern.
        pattern: String,
        /// Search travel direction.
        direction: SearchDirection,
        /// Starting cursor position.
        from: Position,
        /// Invert direction (`N`).
        reverse: bool,
        /// Repeat count.
        count: usize,
        /// Cursor/restore behavior once search completes.
        jump_mode: SearchJumpMode,
    },
    /// Compute regex substitutions (`:s` / `:%s`) off the UI thread and return a [`Transaction`].
    SubstituteBuffer {
        /// Target buffer ID.
        buffer_id: BufferId,
        /// Buffer version matching `rope`.
        version: u64,
        /// O(1) structural rope snapshot.
        rope: Rope,
        /// Active 0-based cursor line.
        current_line: usize,
        /// Ex line range.
        range: LineRange,
        /// Regex pattern.
        pattern: String,
        /// Replacement string.
        replacement: String,
        /// Substitution flags.
        flags: SubstituteFlags,
    },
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
    pending_ui_request: UiPanelRequest,
    pending_async_io: Vec<AsyncIoRequest>,
    async_io_deferred: bool,
    preview_search: SearchEngine,
    preview_search_key: Option<(String, SearchDirection)>,
    lsp_diagnostics: LspDiagnosticCache,
    leader_active: bool,
    leader_seq: String,
    standard_selection: Option<Selection>,
    clipboard: Box<dyn Clipboard>,
    pending_clipboard_sync: Option<String>,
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

        let mut modal = ModalEngine::new();
        if !config.editor.vim_mode {
            modal.set_mode(Mode::Insert);
        }

        Self {
            config,
            buffers: vec![buffer],
            windows: vec![Window::new(win_id, buf_id)],
            active_window: win_id,
            split_layout: SplitLayout::new(win_id),
            next_buffer_id: 2,
            next_window_id: 2,
            modal,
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
            pending_ui_request: UiPanelRequest::None,
            pending_async_io: Vec::new(),
            async_io_deferred: false,
            preview_search: SearchEngine::new(),
            preview_search_key: None,
            lsp_diagnostics: LspDiagnosticCache::default(),
            leader_active: false,
            leader_seq: String::new(),
            standard_selection: None,
            clipboard: Box::new(MemoryClipboard::new()),
            pending_clipboard_sync: None,
            hooks: Vec::new(),
        }
    }

    /// Replaces the default in-memory clipboard with a custom [`Clipboard`] backend.
    #[must_use]
    pub fn with_clipboard(mut self, clipboard: Box<dyn Clipboard>) -> Self {
        self.clipboard = clipboard;
        self
    }

    /// Drains the most recent text written to the clipboard so a GUI host (such as `egui-winit`
    /// on Wayland/X11/macOS/Windows) can mirror it directly into the windowing system clipboard.
    pub fn take_clipboard_sync(&mut self) -> Option<String> {
        self.pending_clipboard_sync.take()
    }

    /// Enables or disables deferred async I/O / regex offloading (used by `VimrsApp` so the UI
    /// thread never performs synchronous disk I/O or full-buffer regex searches).
    pub fn set_async_io_deferred(&mut self, deferred: bool) {
        self.async_io_deferred = deferred;
    }

    /// Drains all queued [`AsyncIoRequest`]s dispatched by non-blocking Ex/file/search actions.
    pub fn take_async_io_requests(&mut self) -> Vec<AsyncIoRequest> {
        std::mem::take(&mut self.pending_async_io)
    }

    /// Returns a shared reference to the bounded LRU LSP diagnostic store.
    #[must_use]
    pub const fn diagnostics(&self) -> &LspDiagnosticCache {
        &self.lsp_diagnostics
    }

    /// Returns a mutable reference to the bounded LRU LSP diagnostic store.
    #[must_use]
    pub fn diagnostics_mut(&mut self) -> &mut LspDiagnosticCache {
        &mut self.lsp_diagnostics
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
                if self.async_io_deferred {
                    self.pending_async_io.push(AsyncIoRequest::OpenFile {
                        path: path.to_path_buf(),
                        force_reload: true,
                    });
                    return Ok(buf_id);
                }
                self.reload_buffer_at(existing_idx, path)?;
            }
            self.focus_buffer_in_active_window(buf_id);
            self.ensure_highlighter(buf_id, LanguageId::from_path(path));
            return Ok(buf_id);
        }

        if self.async_io_deferred {
            self.pending_async_io.push(AsyncIoRequest::OpenFile {
                path: path.to_path_buf(),
                force_reload,
            });
            return Ok(self.active_buffer().id());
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
        let cur_mode = self.modal.mode();

        // Spotlight command/search prompt (`:` / `/`) supports Ctrl+C and Ctrl+V in every mode.
        if self.cmdline.active && key.modifiers.ctrl && !key.modifiers.alt {
            match key.code {
                KeyCode::Char('c') => {
                    self.copy_cmdline();
                    return Ok(());
                }
                KeyCode::Char('v') => {
                    self.paste_clipboard_into_cmdline();
                    return Ok(());
                }
                _ => {}
            }
        }

        // Standard (beginner-friendly, modeless) coding mode handles editing directly unless
        // the Spotlight command/search prompt (`:` / `/`) is currently open.
        if !self.config.editor.vim_mode {
            if self.cmdline.active {
                let res = self.handle_key_inner(key);
                if !self.cmdline.active && !self.config.editor.vim_mode {
                    self.modal.set_mode(Mode::Insert);
                }
                return res;
            }
            return self.handle_standard_key(key);
        }

        // Intuitive OS clipboard shortcuts in Vim mode (preserving Ctrl-V Visual Block in Normal):
        // - Ctrl+C copies selection (or current line)
        // - Ctrl+X cuts selection (or current line)
        // - Ctrl+V pastes atomically in Insert/Visual mode (or when a mouse selection is active)
        if !self.cmdline.active && key.modifiers.ctrl && !key.modifiers.alt {
            match key.code {
                KeyCode::Char('c') => {
                    self.copy_selection();
                    return Ok(());
                }
                KeyCode::Char('x') => {
                    self.cut_selection();
                    return Ok(());
                }
                KeyCode::Char('v')
                    if matches!(cur_mode, Mode::Insert | Mode::Visual(_))
                        || self.standard_selection.is_some() =>
                {
                    self.paste_clipboard();
                    return Ok(());
                }
                _ => {}
            }
        }

        // Vim Insert mode smart auto-pairs / auto-tag when enabled.
        if matches!(cur_mode, Mode::Insert)
            && (self.config.editor.auto_pairs || self.config.editor.auto_tag)
            && self.try_handle_smart_insert_key(key)
        {
            return Ok(());
        }

        let pending_snapshot = self.modal.pending_keys().to_owned();

        // 1. Optional Thai Kedmanee `langmap` (Normal/Visual/Operator-pending only; Insert stays Thai).
        let key = if self.config.editor.thai_langmap {
            apply_thai_langmap(key, cur_mode, &pending_snapshot)
        } else {
            key
        };

        // 2. Optional user Neovim profile (`h/u/j/k` + `<Space>` leader + `<C-h/u/j/k>` + `<C-a>` + `<C-z>`).
        if self.config.editor.hujk_navigation {
            // `<C-a>` in Normal / Insert / Visual -> Select all (`<Esc>ggVG`).
            if key.modifiers.ctrl
                && !key.modifiers.alt
                && key.code == KeyCode::Char('a')
                && !matches!(cur_mode, Mode::CommandLine(_))
            {
                self.leader_active = false;
                self.leader_seq.clear();
                for raw in [
                    KeyEvent::esc(),
                    KeyEvent::char('g'),
                    KeyEvent::char('g'),
                    KeyEvent::char('V'),
                    KeyEvent::char('G'),
                ] {
                    self.handle_key_inner(raw)?;
                }
                return Ok(());
            }

            // `<C-z>` in Insert mode -> Undo while remaining in Insert mode (`<C-o>u`).
            if matches!(cur_mode, Mode::Insert)
                && key.modifiers.ctrl
                && !key.modifiers.alt
                && key.code == KeyCode::Char('z')
            {
                let buf_idx = self.active_buffer_index();
                let win_idx = self.active_window_index();
                if let Some(pos) = self.buffers[buf_idx].undo() {
                    let tabstop = self.config.editor.tabstop.max(1);
                    let clamped = self.buffers[buf_idx].clamp_position(pos, true);
                    self.windows[win_idx].cursor.pos = clamped;
                    self.windows[win_idx].cursor.desired_col =
                        self.buffers[buf_idx].visual_col(clamped, tabstop);
                    let buf_id = self.buffers[buf_idx].id();
                    let active_id = self.active_window;
                    self.clamp_windows_for_buffer(buf_id, Some(active_id));
                    self.ensure_active_cursor_visible();
                }
                return Ok(());
            }

            // `<C-h/u/j/k>` in Normal mode -> move focus between split windows.
            if matches!(cur_mode, Mode::Normal)
                && pending_snapshot.is_empty()
                && !self.leader_active
                && key.modifiers.ctrl
                && !key.modifiers.alt
            {
                let win_act = match key.code {
                    KeyCode::Char('h') => Some(WindowAction::FocusLeft),
                    KeyCode::Char('u') => Some(WindowAction::FocusUp),
                    KeyCode::Char('j') => Some(WindowAction::FocusDown),
                    KeyCode::Char('k') => Some(WindowAction::FocusRight),
                    _ => None,
                };
                if let Some(act) = win_act {
                    self.handle_window_action(act);
                    return Ok(());
                }
            }

            // `<Space>` Leader key sequences in Normal mode.
            if matches!(cur_mode, Mode::Normal) && pending_snapshot.is_empty() {
                if self.leader_active {
                    self.clear_message();
                    if key.code == KeyCode::Escape {
                        self.leader_active = false;
                        self.leader_seq.clear();
                        return Ok(());
                    }
                    if let KeyCode::Char(ch) = key.code {
                        if !key.modifiers.ctrl && !key.modifiers.alt {
                            self.leader_seq.push(ch);
                            match match_leader_sequence(&self.leader_seq) {
                                LeaderStep::Pending => return Ok(()),
                                LeaderStep::Matched(cmd) => {
                                    self.leader_active = false;
                                    self.leader_seq.clear();
                                    self.execute_leader_command(cmd);
                                    return Ok(());
                                }
                                LeaderStep::Cancelled => {
                                    self.leader_active = false;
                                    self.leader_seq.clear();
                                    return Ok(());
                                }
                            }
                        }
                    }
                    self.leader_active = false;
                    self.leader_seq.clear();
                    return Ok(());
                } else if key == KeyEvent::char(' ') {
                    self.clear_message();
                    self.leader_active = true;
                    self.leader_seq.clear();
                    return Ok(());
                }
            } else {
                self.leader_active = false;
                self.leader_seq.clear();
            }

            let remapped = apply_hujk_remap(key, cur_mode, &pending_snapshot);
            return self.handle_key_inner(remapped);
        }

        self.handle_key_inner(key)
    }

    fn execute_leader_command(&mut self, cmd: LeaderCommand) {
        match cmd {
            LeaderCommand::Save => {
                let _ = self.save_active_buffer();
            }
            LeaderCommand::Quit => {
                self.close_active_window(false);
            }
            LeaderCommand::Search => {
                self.open_search_prompt();
            }
            LeaderCommand::NoHighlight => {
                self.search.clear_highlight();
            }
            LeaderCommand::BufferNext => {
                self.cycle_buffer(true);
            }
            LeaderCommand::BufferPrev => {
                self.cycle_buffer(false);
            }
            LeaderCommand::BufferDelete => {
                let active_buf = self.active_window().buffer_id;
                let _ = self.close_buffer(active_buf, false);
            }
            LeaderCommand::SplitVertical => {
                self.split_vertical();
            }
            LeaderCommand::SplitHorizontal => {
                self.split_horizontal();
            }
        }
    }

    fn handle_key_inner(&mut self, key: KeyEvent) -> Result<(), EditorError> {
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
                    self.pending_clipboard_sync = Some(text.clone());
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

        let pending_keys = if self.leader_active {
            format!("<Space>{}", self.leader_seq)
        } else {
            self.modal.pending_keys().to_owned()
        };

        StatusInfo {
            mode,
            cursor_shape: mode.cursor_shape(),
            file_name,
            is_dirty: buf.is_dirty(),
            line: win.cursor.pos.line.saturating_add(1),
            col: win.cursor.pos.col_grapheme.saturating_add(1),
            total_lines: buf.len_lines(),
            filetype,
            pending_keys,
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

    /// Returns a mutable reference to the active [`vimrs_config::EditorConfig`] for UI
    /// preference synchronization prior to saving `config.toml`.
    pub fn editor_config_mut(&mut self) -> &mut vimrs_config::EditorConfig {
        &mut self.config.editor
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

    /// Returns the active visual [`Selection`] if the editor is in a Visual mode or has an
    /// active mouse / Standard-mode selection.
    #[must_use]
    pub fn visual_selection(&self) -> Option<Selection> {
        self.standard_selection
            .or_else(|| self.modal.visual_selection(self.active_window().cursor.pos))
    }

    /// Finds the matching bracket pair `(origin, partner)` for the cursor in `window_id`.
    #[must_use]
    pub fn matching_bracket_for_window(&self, window_id: WindowId) -> Option<(Position, Position)> {
        let win = self.windows.iter().find(|w| w.id == window_id)?;
        let buf = self.buffer(win.buffer_id)?;
        find_matching_bracket(buf, win.cursor.pos)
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

    /// Queries already-cached Tree-sitter highlight spans (or bounded lexical fallback) without
    /// invoking synchronous full-buffer Tree-sitter parsing on the UI thread.
    #[must_use]
    pub fn highlights_for_window_cached_only(&mut self, window_id: WindowId) -> Option<Vec<Span>> {
        let win = self.windows.iter().find(|w| w.id == window_id)?;
        let buf_id = win.buffer_id;
        let scroll_line = win.scroll_line;
        let viewport_lines = win.viewport_lines.max(1);
        let buf_idx = self.buffers.iter().position(|b| b.id() == buf_id)?;

        let len_lines = self.buffers[buf_idx].len_lines();
        let start_line = scroll_line.min(len_lines);
        let end_line = scroll_line.saturating_add(viewport_lines).min(len_lines);
        if start_line >= end_line {
            return Some(Vec::new());
        }

        let detected_lang = self.buffers[buf_idx]
            .path()
            .map_or(LanguageId::PlainText, LanguageId::from_path);
        self.ensure_highlighter(buf_id, detected_lang);
        let hl = self.highlighters.get_mut(&buf_id)?;
        hl.query_visible_cached(&self.buffers[buf_idx], Range::lines(start_line, end_line))
    }

    /// Computes lightweight viewport-only lexical spans for `window_id` while background
    /// Tree-sitter parsing is debouncing or in flight.
    #[must_use]
    pub fn visible_lexical_fallback(&self, window_id: WindowId) -> Vec<Span> {
        let Some(win) = self.windows.iter().find(|w| w.id == window_id) else {
            return Vec::new();
        };
        let Some(buf) = self.buffer(win.buffer_id) else {
            return Vec::new();
        };
        let len_lines = buf.len_lines();
        let start_line = win.scroll_line.min(len_lines);
        let end_line = win
            .scroll_line
            .saturating_add(win.viewport_lines.max(1))
            .min(len_lines);
        if start_line >= end_line {
            return Vec::new();
        }
        let lang = buf
            .path()
            .map_or(LanguageId::PlainText, LanguageId::from_path);
        if lang == LanguageId::PlainText {
            return Vec::new();
        }
        vimrs_syntax::lexical::highlight_lexical_lines(
            buf,
            Range::lines(start_line, end_line),
            lang,
        )
    }

    /// Returns active search matches restricted to the visible lines of `window_id` (bounded
    /// per line and cached across idle frames so `/` previews never recompile regex per frame).
    #[must_use]
    pub fn search_matches_for_window(&mut self, window_id: WindowId) -> Vec<SearchMatch> {
        const MAX_RENDER_LINE_BYTES: usize = 16 * 1024;
        const MAX_RENDER_MATCHES: usize = 2_000;

        let Some(win) = self.windows.iter().find(|w| w.id == window_id) else {
            return Vec::new();
        };
        let buf_id = win.buffer_id;
        let visible = win.scroll_line..win.scroll_line.saturating_add(win.viewport_lines.max(1));

        if self.cmdline.active && window_id == self.active_window {
            if let Some(dir) = self.active_search_prompt_direction() {
                if self.cmdline.text.is_empty() {
                    return Vec::new();
                }
                let pat = self.effective_search_pattern(&self.cmdline.text);
                if self.preview_search_key.as_ref() != Some(&(pat.clone(), dir)) {
                    let ok = self.preview_search.set_pattern(&pat, dir).is_ok();
                    if ok {
                        self.preview_search_key = Some((pat, dir));
                    } else {
                        self.preview_search_key = None;
                        return Vec::new();
                    }
                }
                let Some(buf) = self.buffer(buf_id) else {
                    return Vec::new();
                };
                return self.preview_search.matches_in_lines_bounded(
                    buf,
                    visible,
                    MAX_RENDER_LINE_BYTES,
                    MAX_RENDER_MATCHES,
                );
            }
        }

        let Some(buf) = self.buffer(buf_id) else {
            return Vec::new();
        };
        self.search.matches_in_lines_bounded(
            buf,
            visible,
            MAX_RENDER_LINE_BYTES,
            MAX_RENDER_MATCHES,
        )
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

    /// Sets the top visible 0-based `scroll_line` of `window_id`, clamped to valid buffer lines.
    pub fn set_window_scroll_line(&mut self, window_id: WindowId, scroll_line: usize) {
        let Some(win_idx) = self.windows.iter().position(|w| w.id == window_id) else {
            return;
        };
        let buf_id = self.windows[win_idx].buffer_id;
        let max_scroll = self
            .buffer(buf_id)
            .map_or(0, |b| b.len_lines().saturating_sub(1));
        self.windows[win_idx].scroll_line = scroll_line.min(max_scroll);
    }

    /// Scrolls `window_id` horizontally by `delta_cols` (positive scrolls right, negative left)
    /// when soft-wrap is disabled (matches `<S-ScrollWheelUp/Down>` horizontal scrolling).
    pub fn scroll_window_horizontal(&mut self, window_id: WindowId, delta_cols: isize) {
        if self.config.editor.wrap {
            return;
        }
        let Some(win_idx) = self.windows.iter().position(|w| w.id == window_id) else {
            return;
        };
        let cur = self.windows[win_idx].scroll_col;
        let next = if delta_cols >= 0 {
            cur.saturating_add(delta_cols.unsigned_abs())
        } else {
            cur.saturating_sub(delta_cols.unsigned_abs())
        };
        self.windows[win_idx].scroll_col = next;
    }

    /// Replaces the active color [`Theme`] and updates `config.editor.theme`.
    pub fn set_theme(&mut self, theme: Theme) {
        self.config.editor.theme.clone_from(&theme.name);
        self.config.theme = theme;
    }

    /// Sets the monospace editor font size in logical points, clamped to `8.0..=36.0`.
    pub fn set_font_size(&mut self, font_size: f32) {
        if font_size.is_finite() {
            self.config.editor.font_size = font_size.clamp(8.0, 36.0);
        }
    }

    /// Toggles soft line wrapping (`:set wrap!`).
    pub fn toggle_wrap(&mut self) {
        self.config.editor.wrap = !self.config.editor.wrap;
    }

    /// Toggles absolute line numbers in the gutter (`:set number!`).
    pub fn toggle_line_numbers(&mut self) {
        self.config.editor.number = !self.config.editor.number;
    }

    /// Toggles relative line numbers in the gutter (`:set relativenumber!`).
    pub fn toggle_relative_numbers(&mut self) {
        self.config.editor.relativenumber = !self.config.editor.relativenumber;
    }

    /// Toggles expanding tabs into spaces (`:set expandtab!`).
    pub fn toggle_expandtab(&mut self) {
        self.config.editor.expandtab = !self.config.editor.expandtab;
    }

    /// Toggles active cursor-line highlight (`:set cursorline!`).
    pub fn toggle_cursorline(&mut self) {
        self.config.editor.cursorline = !self.config.editor.cursorline;
    }

    /// Toggles case-insensitive search (`:set ignorecase!`).
    pub fn toggle_ignorecase(&mut self) {
        self.config.editor.ignorecase = !self.config.editor.ignorecase;
    }

    /// Toggles smart-case search (`:set smartcase!`).
    pub fn toggle_smartcase(&mut self) {
        self.config.editor.smartcase = !self.config.editor.smartcase;
    }

    /// Toggles Thai Kedmanee Normal/Visual key mapping (`:set thailangmap!`).
    pub fn toggle_thai_langmap(&mut self) {
        self.config.editor.thai_langmap = !self.config.editor.thai_langmap;
    }

    /// Toggles custom `h/u/j/k` (`l` = Undo) + `<Space>` leader keymaps (`:set hujk!`).
    pub fn toggle_hujk_navigation(&mut self) {
        self.config.editor.hujk_navigation = !self.config.editor.hujk_navigation;
        self.leader_active = false;
        self.leader_seq.clear();
    }

    /// Returns `true` when Neovim modal editing is active (`false` = Standard coding mode).
    #[must_use]
    pub const fn is_vim_mode(&self) -> bool {
        self.config.editor.vim_mode
    }

    /// Switches between Neovim modal mode (`true`) and beginner-friendly Standard mode (`false`).
    pub fn set_vim_mode(&mut self, enabled: bool) {
        self.config.editor.vim_mode = enabled;
        self.leader_active = false;
        self.leader_seq.clear();
        self.standard_selection = None;
        if enabled {
            if !self.cmdline.active {
                self.modal.set_mode(Mode::Normal);
            }
            self.set_info("Mode: Vim (Modal)".to_owned());
        } else {
            if !self.cmdline.active {
                self.modal.set_mode(Mode::Insert);
            }
            self.set_info("Mode: Standard Coding (Beginner-friendly)".to_owned());
        }
    }

    /// Toggles between Standard coding mode and Vim modal mode (`:set vim!`).
    pub fn toggle_vim_mode(&mut self) {
        self.set_vim_mode(!self.config.editor.vim_mode);
    }

    /// Toggles auto-closing brackets/quotes and smart auto-indent (`:set autopairs!`).
    pub fn toggle_auto_pairs(&mut self) {
        self.config.editor.auto_pairs = !self.config.editor.auto_pairs;
    }

    /// Toggles HTML/JSX auto-close/rename tag & Web/Tailwind autocomplete (`:set autotag!`).
    pub fn toggle_auto_tag(&mut self) {
        self.config.editor.auto_tag = !self.config.editor.auto_tag;
    }

    /// Toggles GitHub Copilot AI inline suggestions (`:set copilot!`).
    pub fn toggle_copilot(&mut self) {
        self.config.editor.copilot_enabled = !self.config.editor.copilot_enabled;
    }

    /// Toggles the symbol/keyword/snippet completion popup (`:set autocomplete!`).
    pub fn toggle_autocomplete(&mut self) {
        self.config.editor.autocomplete = !self.config.editor.autocomplete;
    }

    /// Returns the detected [`LanguageId`] of the active buffer.
    #[must_use]
    pub fn active_language(&self) -> LanguageId {
        let buf = self.active_buffer();
        self.highlighters
            .get(&buf.id())
            .map(Highlighter::language)
            .unwrap_or_else(|| {
                buf.path()
                    .map_or(LanguageId::PlainText, LanguageId::from_path)
            })
    }

    /// Computes live HTML / CSS / Tailwind CSS completion suggestions at the active cursor.
    #[must_use]
    pub fn web_completions(&self) -> Vec<CompletionItem> {
        if !self.config.editor.auto_tag || self.cmdline.active {
            return Vec::new();
        }
        if self.config.editor.vim_mode && !matches!(self.modal.mode(), Mode::Insert) {
            return Vec::new();
        }
        let lang = self.active_language();
        compute_web_completions(self.active_buffer(), self.active_window().cursor.pos, lang)
    }

    /// Returns all completion candidates for the active cursor: Web (HTML/CSS/Tailwind) items
    /// when a Web context applies, otherwise local symbol, keyword, and snippet suggestions.
    ///
    /// This is the popup source used by the GUI and is independent of the HTML `autotag`
    /// setting, so plain Rust/Python/Go/etc. editing gets IntelliSense-style suggestions.
    #[must_use]
    pub fn code_completions(&self) -> Vec<CompletionItem> {
        if !self.config.editor.autocomplete || self.cmdline.active {
            return Vec::new();
        }
        if self.config.editor.vim_mode && !matches!(self.modal.mode(), Mode::Insert) {
            return Vec::new();
        }
        let lang = self.active_language();
        let buffer = self.active_buffer();
        let cursor = self.active_window().cursor.pos;
        if self.config.editor.auto_tag {
            let web = compute_web_completions(buffer, cursor, lang);
            if !web.is_empty() {
                return web;
            }
        }
        compute_symbol_completions(buffer, cursor, lang)
    }

    /// Applies an accepted [`CompletionItem`] atomically at the active cursor.
    pub fn apply_completion(&mut self, item: &CompletionItem) {
        let cursor = self.active_window().cursor.pos;
        let start = Position::new(cursor.line, item.replace_start_col.min(cursor.col_grapheme));
        let range = Range::new(start, cursor);
        let after_raw = position_after_insert(start, &item.insert_text);
        let after = Position::new(
            after_raw.line,
            after_raw
                .col_grapheme
                .saturating_sub(item.cursor_back_chars),
        );
        self.standard_selection = None;
        let tx = Transaction::single(
            Edit::replace(range, item.insert_text.clone()),
            cursor,
            after,
        );
        self.apply_coding_transaction(tx);
    }

    /// Inserts arbitrary text (e.g. an accepted GitHub Copilot inline completion) atomically at
    /// the active cursor.
    pub fn insert_text_at_cursor(&mut self, text: &str) {
        self.paste_text(text);
    }

    /// Returns the active selected half-open buffer [`Range`] without copying any selected text.
    #[must_use]
    pub fn selected_range(&self) -> Option<Range> {
        let sel = self.visual_selection()?;
        Some(selection_to_half_open_range(self.active_buffer(), sel))
    }

    /// Returns the active selected text and its half-open buffer [`Range`], supporting both
    /// Vim Visual selections and Standard/mouse selections.
    #[must_use]
    pub fn selected_text_and_range(&self) -> Option<(String, Range)> {
        let sel = self.visual_selection()?;
        let buf = self.active_buffer();
        let range = selection_to_half_open_range(buf, sel);
        let start_byte = buf.pos_to_byte(range.start);
        let end_byte = buf.pos_to_byte(range.end);
        let text = buf.rope().byte_slice(start_byte..end_byte).to_string();
        Some((text, range))
    }

    /// Replaces `range` in the active buffer with `text` as a single atomic [`Transaction`],
    /// so a single `u` / `Ctrl+Z` cleanly undoes the entire AI code replacement.
    ///
    /// # Errors
    ///
    /// Returns [`EditorError::Core`] if `range` is out of bounds for the active buffer.
    pub fn replace_range(&mut self, range: Range, text: &str) -> Result<Position, EditorError> {
        let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
        let buf_idx = self.active_buffer_index();
        let win_idx = self.active_window_index();
        let cursor_before = self.windows[win_idx].cursor.pos;
        let cursor_after = position_after_insert(range.start, &normalized);

        self.standard_selection = None;
        if matches!(self.modal.mode(), Mode::Visual(_)) {
            self.modal.set_mode(if self.config.editor.vim_mode {
                Mode::Normal
            } else {
                Mode::Insert
            });
        }

        let tx = Transaction::single(
            Edit::replace(range, normalized),
            cursor_before,
            cursor_after,
        );
        let applied_pos = self.buffers[buf_idx].apply(tx)?;
        let allow_eol = !self.config.editor.vim_mode || matches!(self.modal.mode(), Mode::Insert);
        let ts = self.config.editor.tabstop.max(1);
        let clamped = self.buffers[buf_idx].clamp_position(applied_pos, allow_eol);
        self.windows[win_idx].cursor.pos = clamped;
        self.windows[win_idx].cursor.desired_col = self.buffers[buf_idx].visual_col(clamped, ts);
        let buf_id = self.buffers[buf_idx].id();
        let active_id = self.active_window;
        let version = self.buffers[buf_idx].version();
        self.clamp_windows_for_buffer(buf_id, Some(active_id));
        self.ensure_active_cursor_visible();
        self.emit_event(&EditorEvent::BufferChanged {
            buffer_id: buf_id,
            version,
        });
        Ok(clamped)
    }

    /// Inserts `text` on a new line directly below 0-based `line` as a single atomic
    /// [`Transaction`], so a single `u` / `Ctrl+Z` cleanly undoes it.
    ///
    /// # Errors
    ///
    /// Returns [`EditorError::Core`] if the underlying buffer edit fails.
    pub fn insert_below_line(&mut self, line: usize, text: &str) -> Result<Position, EditorError> {
        let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
        let buf_idx = self.active_buffer_index();
        let target_line = line.min(self.buffers[buf_idx].len_lines().saturating_sub(1));
        let end_col = self.buffers[buf_idx].line_grapheme_len(target_line);
        let insert_pos = Position::new(target_line, end_col);
        let payload = format!("\n{normalized}");
        self.replace_range(Range::new(insert_pos, insert_pos), &payload)
    }

    /// Replaces the entire contents of any open buffer matching `path` in a single undoable
    /// [`Transaction`] (used when accepting staged inline AI diffs).
    ///
    /// Returns `true` if a matching open buffer was found and updated.
    pub fn replace_buffer_text_by_path(&mut self, path: &Path, text: &str) -> bool {
        let Some(buf_idx) = self
            .buffers
            .iter()
            .position(|b| b.path().is_some_and(|p| paths_match(p, path)))
        else {
            return false;
        };

        let mut normalized = text.replace("\r\n", "\n").replace('\r', "\n");
        let trailing_nl = normalized.ends_with('\n');
        if trailing_nl {
            normalized.pop();
        }

        let last_line = self.buffers[buf_idx].len_lines().saturating_sub(1);
        let last_col = self.buffers[buf_idx].line_grapheme_len(last_line);
        let full_range = Range::new(Position::new(0, 0), Position::new(last_line, last_col));

        let buf_id = self.buffers[buf_idx].id();
        let cursor_before = self
            .windows
            .iter()
            .find(|w| w.buffer_id == buf_id)
            .map_or(Position::new(0, 0), |w| w.cursor.pos);

        let tx = Transaction::single(
            Edit::replace(full_range, normalized),
            cursor_before,
            cursor_before,
        );
        if self.buffers[buf_idx].apply(tx).is_err() {
            return false;
        }
        self.buffers[buf_idx].set_trailing_newline(trailing_nl);
        let version = self.buffers[buf_idx].version();
        self.clamp_windows_for_buffer(buf_id, None);
        self.emit_event(&EditorEvent::BufferChanged {
            buffer_id: buf_id,
            version,
        });
        true
    }

    /// Clears any active mouse / Standard-mode selection.
    pub fn clear_selection(&mut self) {
        self.standard_selection = None;
    }

    /// Starts a mouse selection at `pos` inside `window_id` (single press).
    pub fn begin_mouse_selection(&mut self, window_id: WindowId, pos: Position) {
        self.focus_window(window_id);
        self.standard_selection = None;
        self.set_cursor_in_window(window_id, pos);
    }

    /// Extends a mouse drag selection from `anchor` to `head` inside `window_id`.
    pub fn extend_mouse_selection(
        &mut self,
        window_id: WindowId,
        anchor: Position,
        head: Position,
    ) {
        self.focus_window(window_id);
        self.set_cursor_in_window(window_id, head);
        let cur = self.active_window().cursor.pos;
        if anchor != cur {
            self.standard_selection = Some(Selection::new(anchor, cur, SelectionKind::Char));
        } else {
            self.standard_selection = None;
        }
    }

    /// Selects the word under `pos` inside `window_id` (double-click).
    pub fn select_word_at(&mut self, window_id: WindowId, pos: Position) {
        self.focus_window(window_id);
        let line_text = self
            .windows
            .iter()
            .find(|w| w.id == window_id)
            .and_then(|w| self.buffer(w.buffer_id))
            .and_then(|b| b.line_text(pos.line));
        let Some(line) = line_text else {
            return;
        };
        if let Some((start_col, end_col)) = word_bounds_at(&line, pos.col_grapheme) {
            let anchor = Position::new(pos.line, start_col);
            let head = Position::new(pos.line, end_col);
            self.set_cursor_in_window(window_id, head);
            self.standard_selection = Some(Selection::new(anchor, head, SelectionKind::Char));
        }
    }

    /// Toggles line comments (`// `, `# `, `-- `) on the active line or selected lines (`Ctrl+/`).
    pub fn toggle_line_comment(&mut self) {
        let (start_line, end_line) = self.selected_line_bounds();
        let buf_idx = self.active_buffer_index();
        let buf_id = self.buffers[buf_idx].id();
        let lang = self
            .highlighters
            .get(&buf_id)
            .map(Highlighter::language)
            .unwrap_or_else(|| {
                self.buffers[buf_idx]
                    .path()
                    .map_or(LanguageId::PlainText, LanguageId::from_path)
            });
        let prefix = lang.line_comment_prefix();
        let cursor_before = self.active_window().cursor.pos;
        if let Some(tx) = build_toggle_comment_transaction(
            &self.buffers[buf_idx],
            start_line,
            end_line,
            prefix,
            cursor_before,
        ) {
            self.apply_coding_transaction(tx);
        }
    }

    /// Duplicates the active line or selected lines directly below (`Ctrl+D` in Standard mode).
    pub fn duplicate_line(&mut self) {
        let (start_line, end_line) = self.selected_line_bounds();
        let buf_idx = self.active_buffer_index();
        let cursor_before = self.active_window().cursor.pos;
        if let Some(tx) = build_duplicate_lines_transaction(
            &self.buffers[buf_idx],
            start_line,
            end_line,
            cursor_before,
        ) {
            self.standard_selection = None;
            self.apply_coding_transaction(tx);
        }
    }

    /// Indents or dedents the active line or selected lines (`Tab` / `Shift+Tab`).
    pub fn indent_lines(&mut self, dedent: bool) {
        let (start_line, end_line) = self.selected_line_bounds();
        let buf_idx = self.active_buffer_index();
        let cursor_before = self.active_window().cursor.pos;
        let ts = self.config.editor.tabstop.max(1);
        let et = self.config.editor.expandtab;
        if let Some(tx) = build_indent_transaction(
            &self.buffers[buf_idx],
            start_line,
            end_line,
            ts,
            et,
            dedent,
            cursor_before,
        ) {
            self.apply_coding_transaction(tx);
        }
    }

    /// Opens the command bar prefilled with `:w ` so beginners can save an untitled buffer easily.
    pub fn open_save_as_prompt(&mut self) {
        self.clear_message();
        self.modal.set_mode(Mode::CommandLine(CommandLineKind::Ex));
        self.handle_cmdline_event(CommandLineEvent::Open(CommandLineKind::Ex));
        self.cmdline.text = String::from("w ");
        self.cmdline.cursor_col = 2;
    }

    /// Copies arbitrary `text` to the configured clipboard backend and updates the status notice.
    pub fn copy_text_to_clipboard(&mut self, text: &str) {
        self.write_clipboard_text(text.to_owned(), "Copied to clipboard");
    }

    /// Copies the active command/search bar text (`:` / `/`) to the system clipboard.
    pub fn copy_cmdline(&mut self) {
        if !self.cmdline.active || self.cmdline.text.is_empty() {
            return;
        }
        let text = self.cmdline.text.clone();
        self.write_clipboard_text(text, "Copied to clipboard");
    }

    /// Pastes single-line `text` into the active command/search bar (`:` / `/`) in one batch,
    /// triggering incremental search preview at most once.
    pub fn paste_into_cmdline(&mut self, text: &str) {
        const MAX_CMDLINE_PASTE_CHARS: usize = 4096;
        if !self.cmdline.active || text.is_empty() {
            return;
        }
        let mut added = false;
        for ch in text.chars().take(MAX_CMDLINE_PASTE_CHARS) {
            if ch == '\r' || ch == '\n' {
                if !self.cmdline.text.is_empty() {
                    break;
                }
                continue;
            }
            if !ch.is_control() {
                self.cmdline.text.push(ch);
                added = true;
            }
        }
        if added {
            self.cmdline.cursor_col = grapheme_count(&self.cmdline.text);
            self.update_incremental_search_preview();
        }
    }

    /// Reads plain text from the system clipboard and pastes it into the active command/search bar.
    pub fn paste_clipboard_into_cmdline(&mut self) {
        if !self.cmdline.active {
            return;
        }
        match self.clipboard.get_text() {
            Ok(text) => self.paste_into_cmdline(&text),
            Err(err) => self.set_error(format!("Paste failed: {err}")),
        }
    }

    fn write_clipboard_text(&mut self, text: String, notice: &str) {
        self.modal.registers_mut().set_clipboard_cache(text.clone());
        self.pending_clipboard_sync = Some(text.clone());
        if let Err(err) = self.clipboard.set_text(&text) {
            self.set_error(format!("Copy failed: {err}"));
        } else {
            self.set_info(notice.to_owned());
        }
    }

    fn selected_or_line_text(&self, sel: Option<Selection>) -> String {
        let buf_idx = self.active_buffer_index();
        if let Some(sel) = sel {
            let range = selection_to_half_open_range(&self.buffers[buf_idx], sel);
            let s = self.buffers[buf_idx].pos_to_byte(range.start);
            let e = self.buffers[buf_idx].pos_to_byte(range.end);
            self.buffers[buf_idx].rope().byte_slice(s..e).to_string()
        } else {
            let line = self.active_window().cursor.pos.line;
            let mut s = self.buffers[buf_idx].line_text(line).unwrap_or_default();
            s.push('\n');
            s
        }
    }

    /// Copies the active selection (or current line if nothing is selected) to the system clipboard.
    pub fn copy_selection(&mut self) {
        let sel = self.visual_selection();
        let text = self.selected_or_line_text(sel);
        if matches!(self.modal.mode(), Mode::Visual(_)) {
            let prev = self.modal.mode();
            let next = if self.config.editor.vim_mode {
                Mode::Normal
            } else {
                Mode::Insert
            };
            self.modal.set_mode(next);
            self.emit_event(&EditorEvent::ModeChanged {
                from: prev,
                to: next,
            });
        }
        self.write_clipboard_text(text, "Copied to clipboard");
    }

    /// Cuts the active selection (or current line) to the system clipboard.
    pub fn cut_selection(&mut self) {
        let sel = self.visual_selection();
        let text = self.selected_or_line_text(sel);
        let buf_idx = self.active_buffer_index();
        let cursor_before = self.active_window().cursor.pos;
        if let Some(sel) = sel {
            let range = selection_to_half_open_range(&self.buffers[buf_idx], sel);
            self.standard_selection = None;
            if matches!(self.modal.mode(), Mode::Visual(_)) {
                let prev = self.modal.mode();
                let next = if self.config.editor.vim_mode {
                    Mode::Normal
                } else {
                    Mode::Insert
                };
                self.modal.set_mode(next);
                self.emit_event(&EditorEvent::ModeChanged {
                    from: prev,
                    to: next,
                });
            }
            let tx = Transaction::single(Edit::delete(range), cursor_before, range.start);
            self.apply_coding_transaction(tx);
        } else {
            let line = cursor_before.line;
            let total = self.buffers[buf_idx].len_lines();
            let range = if line + 1 < total {
                Range::new(Position::new(line, 0), Position::new(line + 1, 0))
            } else if line > 0 {
                let prev_len = self.buffers[buf_idx].line_grapheme_len(line - 1);
                let cur_len = self.buffers[buf_idx].line_grapheme_len(line);
                Range::new(
                    Position::new(line - 1, prev_len),
                    Position::new(line, cur_len),
                )
            } else {
                let cur_len = self.buffers[buf_idx].line_grapheme_len(0);
                Range::new(Position::new(0, 0), Position::new(0, cur_len))
            };
            let tx = Transaction::single(Edit::delete(range), cursor_before, range.start);
            self.apply_coding_transaction(tx);
        }
        self.write_clipboard_text(text, "Cut to clipboard");
    }

    /// Pastes `text` atomically at the cursor (replacing any active Standard or Visual selection)
    /// as a single undoable [`Transaction`].
    pub fn paste_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let normalized = normalize_line_endings(text);
        self.replace_selection_or_insert(&normalized);
    }

    /// Pastes text from the system clipboard at the cursor (replacing any active selection).
    pub fn paste_clipboard(&mut self) {
        let text = match self.clipboard.get_text() {
            Ok(t) => t,
            Err(err) => {
                self.set_error(format!("Paste failed: {err}"));
                return;
            }
        };
        self.paste_text(&text);
    }

    /// Undoes the last transaction in the active buffer.
    pub fn undo_active(&mut self) {
        let buf_idx = self.active_buffer_index();
        let win_idx = self.active_window_index();
        let allow_eol = !self.config.editor.vim_mode || matches!(self.modal.mode(), Mode::Insert);
        self.standard_selection = None;
        if let Some(pos) = self.buffers[buf_idx].undo() {
            let ts = self.config.editor.tabstop.max(1);
            let clamped = self.buffers[buf_idx].clamp_position(pos, allow_eol);
            self.windows[win_idx].cursor.pos = clamped;
            self.windows[win_idx].cursor.desired_col =
                self.buffers[buf_idx].visual_col(clamped, ts);
            let buf_id = self.buffers[buf_idx].id();
            let version = self.buffers[buf_idx].version();
            let active_id = self.active_window;
            self.clamp_windows_for_buffer(buf_id, Some(active_id));
            self.ensure_active_cursor_visible();
            self.emit_event(&EditorEvent::BufferChanged {
                buffer_id: buf_id,
                version,
            });
        }
    }

    /// Redoes the last undone transaction in the active buffer.
    pub fn redo_active(&mut self) {
        let buf_idx = self.active_buffer_index();
        let win_idx = self.active_window_index();
        let allow_eol = !self.config.editor.vim_mode || matches!(self.modal.mode(), Mode::Insert);
        self.standard_selection = None;
        if let Some(pos) = self.buffers[buf_idx].redo() {
            let ts = self.config.editor.tabstop.max(1);
            let clamped = self.buffers[buf_idx].clamp_position(pos, allow_eol);
            self.windows[win_idx].cursor.pos = clamped;
            self.windows[win_idx].cursor.desired_col =
                self.buffers[buf_idx].visual_col(clamped, ts);
            let buf_id = self.buffers[buf_idx].id();
            let version = self.buffers[buf_idx].version();
            let active_id = self.active_window;
            self.clamp_windows_for_buffer(buf_id, Some(active_id));
            self.ensure_active_cursor_visible();
            self.emit_event(&EditorEvent::BufferChanged {
                buffer_id: buf_id,
                version,
            });
        }
    }

    /// Selects the entire active buffer.
    pub fn select_all(&mut self) {
        let buf_idx = self.active_buffer_index();
        let last_line = self.buffers[buf_idx].len_lines().saturating_sub(1);
        let last_col = self.buffers[buf_idx]
            .line_grapheme_len(last_line)
            .saturating_sub(1);
        let head = Position::new(last_line, last_col);
        self.standard_selection = Some(Selection::new(
            Position::new(0, 0),
            head,
            SelectionKind::Line,
        ));
        let win_idx = self.active_window_index();
        self.windows[win_idx].cursor.pos = head;
    }

    /// Saves the active named buffer if dirty and emits [`UiPanelRequest::Runcode`].
    pub fn trigger_runcode(&mut self, args: Vec<String>) {
        if self.active_buffer().path().is_none() {
            self.set_error("Runcode: open or save a named source file first".to_owned());
            return;
        }
        if self.active_buffer().is_dirty() {
            if self.async_io_deferred {
                self.queue_async_write(None, false, None, Some(args));
                return;
            }
            if !self.save_active_buffer() {
                return;
            }
        }
        self.pending_ui_request = UiPanelRequest::Runcode(args);
    }

    /// Sets tab width in cells (`:set tabstop=N`), clamped to `1..=16`.
    pub fn set_tabstop(&mut self, tabstop: usize) {
        self.config.editor.tabstop = tabstop.clamp(1, 16);
    }

    /// Sets vertical scroll margin (`:set scrolloff=N`), clamped to `0..=50`.
    pub fn set_scrolloff(&mut self, scrolloff: usize) {
        self.config.editor.scrolloff = scrolloff.min(50);
    }

    /// Takes and resets any one-shot UI panel request triggered by Ex commands (`:ext`, `:settings`).
    pub fn take_ui_request(&mut self) -> UiPanelRequest {
        std::mem::take(&mut self.pending_ui_request)
    }

    /// Saves the active configuration and theme to `~/.config/vimrs/config.toml`.
    pub fn save_config(&mut self) -> bool {
        if self.async_io_deferred {
            self.pending_async_io.push(AsyncIoRequest::SaveConfig {
                config: Box::new(self.config.clone()),
                open_after: false,
            });
            return true;
        }
        match self.config.save_default() {
            Ok(path) => {
                self.set_info(format!("Config saved to {}", path.display()));
                true
            }
            Err(err) => {
                self.set_error(format!("Failed to save config: {err}"));
                false
            }
        }
    }

    /// Reloads layered configuration and theme from `~/.config/vimrs/config.toml` and any
    /// project `.vimrs/config.toml`.
    pub fn reload_config(&mut self) -> bool {
        if self.async_io_deferred {
            self.pending_async_io.push(AsyncIoRequest::ReloadConfig);
            return true;
        }
        let workspace_hint = self
            .active_buffer()
            .path()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .or_else(|| std::env::current_dir().ok());
        let user_path = Config::default_path();
        let project_path = workspace_hint
            .as_deref()
            .and_then(Config::discover_project_config);

        let user_existing = user_path.as_deref().filter(|p| p.exists());
        if user_existing.is_none() && project_path.is_none() {
            self.set_info("No config.toml found yet (use :saveconfig to create)".to_owned());
            return false;
        }
        match Config::load_layered_from_paths(user_existing, project_path.as_deref()) {
            Ok(mut loaded) => {
                loaded.theme = loaded.resolved_theme();
                self.config = loaded;
                let source_label = project_path
                    .or(user_path)
                    .map_or_else(|| "config.toml".to_owned(), |p| p.display().to_string());
                self.set_info(format!("Reloaded {source_label}"));
                true
            }
            Err(err) => {
                self.set_error(format!("Config reload failed: {err}"));
                false
            }
        }
    }

    /// Opens `~/.config/vimrs/config.toml` directly in a buffer (creating it from current settings
    /// if it does not yet exist), just like Neovim's `:e $MYVIMRC`.
    pub fn open_config_file(&mut self) {
        if self.async_io_deferred {
            self.pending_async_io.push(AsyncIoRequest::SaveConfig {
                config: Box::new(self.config.clone()),
                open_after: true,
            });
            return;
        }
        let Some(path) = Config::default_path() else {
            self.set_error("Config path unavailable".to_owned());
            return;
        };
        if !path.exists() {
            if let Err(err) = self.config.save_to_path(&path) {
                self.set_error(format!("Failed to initialize config.toml: {err}"));
                return;
            }
        }
        if let Err(err) = self.open_file(&path) {
            self.set_error(err.to_string());
        } else {
            self.set_info(format!("Editing {} (:w auto-reloads)", path.display()));
        }
    }

    /// Sets an informational status toast message on the editor.
    pub fn notify_info(&mut self, msg: impl Into<String>) {
        self.set_info(msg.into());
    }

    /// Sets an error status toast message on the editor.
    pub fn notify_error(&mut self, msg: impl Into<String>) {
        self.set_error(msg.into());
    }

    /// Focuses an already-open buffer in the active window (e.g. clicking a tab).
    pub fn focus_buffer(&mut self, buffer_id: BufferId) {
        if self.buffers.iter().any(|b| b.id() == buffer_id) {
            self.focus_buffer_in_active_window(buffer_id);
        }
    }

    /// Creates a new untitled scratch buffer and focuses it in the active window.
    pub fn new_scratch_buffer(&mut self) -> BufferId {
        let id = BufferId(self.next_buffer_id);
        self.next_buffer_id = self.next_buffer_id.saturating_add(1);
        self.buffers.push(Buffer::new(id));
        self.ensure_highlighter(id, LanguageId::PlainText);
        self.focus_buffer_in_active_window(id);
        self.emit_event(&EditorEvent::BufferOpened {
            buffer_id: id,
            path: None,
        });
        id
    }

    /// Closes `buffer_id` (respecting the dirty-buffer guard unless `force` is `true`).
    ///
    /// Any windows displaying the closed buffer switch to an adjacent open buffer; if it was the
    /// last open buffer, a fresh empty scratch buffer is created in its place.
    pub fn close_buffer(&mut self, buffer_id: BufferId, force: bool) -> bool {
        let Some(idx) = self.buffers.iter().position(|b| b.id() == buffer_id) else {
            return false;
        };
        if let Err(err) = check_dirty_guard(self.buffers[idx].is_dirty(), force) {
            self.set_error(err.to_string());
            return false;
        }

        let closed_path = self.buffers[idx].path().map(Path::to_path_buf);
        self.buffers.remove(idx);
        self.highlighters.remove(&buffer_id);
        self.lsp_diagnostics
            .remove_buffer(buffer_id, closed_path.as_deref());

        let fallback_id = if self.buffers.is_empty() {
            let fresh_id = BufferId(self.next_buffer_id);
            self.next_buffer_id = self.next_buffer_id.saturating_add(1);
            self.buffers.push(Buffer::new(fresh_id));
            self.ensure_highlighter(fresh_id, LanguageId::PlainText);
            fresh_id
        } else {
            let next_idx = idx.min(self.buffers.len() - 1);
            self.buffers[next_idx].id()
        };

        for win in &mut self.windows {
            if win.buffer_id == buffer_id {
                win.buffer_id = fallback_id;
                win.cursor = Cursor::at(0, 0);
                win.scroll_line = 0;
                win.scroll_col = 0;
            }
        }
        true
    }

    /// Saves the active buffer to disk (equivalent to `:w`). Returns `true` on success.
    pub fn save_active_buffer(&mut self) -> bool {
        self.write_active_buffer(None, false)
    }

    /// Splits the active window vertically (side-by-side panes).
    pub fn split_vertical(&mut self) {
        self.split_active_window(SplitDirection::Vertical, None);
    }

    /// Splits the active window horizontally (stacked panes).
    pub fn split_horizontal(&mut self) {
        self.split_active_window(SplitDirection::Horizontal, None);
    }

    /// Closes the specified split pane (`window_id`) when more than one pane is open.
    ///
    /// Never quits the application when only a single pane remains (returns `false` in that case
    /// or if `window_id` does not exist). When closing the active pane, focus transfers cleanly
    /// to its adjacent sibling pane; closing an inactive pane preserves the current focus.
    pub fn close_window(&mut self, window_id: WindowId) -> bool {
        if self.windows.len() <= 1 || !self.windows.iter().any(|w| w.id == window_id) {
            return false;
        }
        let Some(fallback_id) = self.split_layout.close(window_id) else {
            return false;
        };
        self.windows.retain(|w| w.id != window_id);
        if self.active_window == window_id
            || !self.windows.iter().any(|w| w.id == self.active_window)
        {
            self.standard_selection = None;
            if matches!(self.modal.mode(), Mode::Visual(_)) {
                self.modal.set_mode(if self.config.editor.vim_mode {
                    Mode::Normal
                } else {
                    Mode::Insert
                });
            }
            self.active_window = fallback_id;
        }
        true
    }

    /// Closes the currently focused split pane when more than one pane is open.
    ///
    /// Returns `true` if a split pane was closed, or `false` if only a single pane remains.
    pub fn close_active_pane(&mut self) -> bool {
        self.close_window(self.active_window)
    }

    /// Closes all split panes except the currently focused pane, returning the number closed.
    pub fn close_other_windows(&mut self) -> usize {
        if self.windows.len() <= 1 {
            return 0;
        }
        let keep = self.active_window;
        let removed = self.windows.len().saturating_sub(1);
        self.windows.retain(|w| w.id == keep);
        self.split_layout = SplitLayout::new(keep);
        removed
    }

    /// Opens the Ex command prompt (`:`) directly from a GUI control.
    pub fn open_command_prompt(&mut self) {
        self.clear_message();
        self.modal.set_mode(Mode::CommandLine(CommandLineKind::Ex));
        self.handle_cmdline_event(CommandLineEvent::Open(CommandLineKind::Ex));
    }

    /// Opens the incremental forward search prompt (`/`) directly from a GUI control.
    pub fn open_search_prompt(&mut self) {
        self.clear_message();
        self.modal
            .set_mode(Mode::CommandLine(CommandLineKind::SearchForward));
        self.handle_cmdline_event(CommandLineEvent::Open(CommandLineKind::SearchForward));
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

        let pat = self.effective_search_pattern(&self.cmdline.text);
        if self.async_io_deferred {
            let buf = self.active_buffer();
            self.pending_async_io.push(AsyncIoRequest::SearchBuffer {
                buffer_id: buf.id(),
                version: buf.version(),
                rope: buf.rope().clone(),
                pattern: pat,
                direction: dir,
                from: orig_cursor.pos,
                reverse: false,
                count: 1,
                jump_mode: SearchJumpMode::Preview {
                    origin: (orig_cursor, orig_scroll),
                },
            });
            return;
        }
        let preview_match =
            SearchEngine::incremental_preview(self.active_buffer(), &pat, dir, orig_cursor.pos);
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
                        if self.async_io_deferred {
                            let buf = self.active_buffer();
                            self.pending_async_io.push(AsyncIoRequest::SearchBuffer {
                                buffer_id: buf.id(),
                                version: buf.version(),
                                rope: buf.rope().clone(),
                                pattern: prev_pat.clone(),
                                direction: dir,
                                from: start_pos,
                                reverse: false,
                                count: 1,
                                jump_mode: SearchJumpMode::Commit {
                                    display_pattern: prev_pat,
                                    origin,
                                },
                            });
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
                let pat = self.effective_search_pattern(&input);
                if let Err(err) = self.search.set_pattern(&pat, dir) {
                    if let Some((orig_cursor, orig_scroll)) = origin {
                        let win_idx = self.active_window_index();
                        self.windows[win_idx].cursor = orig_cursor;
                        self.windows[win_idx].scroll_line = orig_scroll;
                    }
                    self.set_error(err.to_string());
                    return;
                }

                if self.async_io_deferred {
                    let buf = self.active_buffer();
                    self.pending_async_io.push(AsyncIoRequest::SearchBuffer {
                        buffer_id: buf.id(),
                        version: buf.version(),
                        rope: buf.rope().clone(),
                        pattern: pat,
                        direction: dir,
                        from: start_pos,
                        reverse: false,
                        count: 1,
                        jump_mode: SearchJumpMode::Commit {
                            display_pattern: input,
                            origin,
                        },
                    });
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
                if self.async_io_deferred {
                    let buf = self.active_buffer();
                    self.pending_async_io.push(AsyncIoRequest::SearchBuffer {
                        buffer_id: buf.id(),
                        version: buf.version(),
                        rope: buf.rope().clone(),
                        pattern,
                        direction: self.search.direction(),
                        from,
                        reverse,
                        count,
                        jump_mode: SearchJumpMode::Repeat,
                    });
                    return;
                }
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
                if self.async_io_deferred {
                    let buf = self.active_buffer();
                    self.pending_async_io.push(AsyncIoRequest::SearchBuffer {
                        buffer_id: buf.id(),
                        version: buf.version(),
                        rope: buf.rope().clone(),
                        pattern: pattern.clone(),
                        direction: dir,
                        from,
                        reverse: false,
                        count: 1,
                        jump_mode: SearchJumpMode::Commit {
                            display_pattern: pattern,
                            origin: None,
                        },
                    });
                    return;
                }
                if let Some(m) = self.search.find_next(self.active_buffer(), from, false, 1) {
                    self.move_active_cursor(m.range.start);
                    self.ensure_active_cursor_visible();
                } else {
                    self.set_error(ExError::PatternNotFound(pattern).to_string());
                }
            }
        }
    }

    fn queue_async_write(
        &mut self,
        path: Option<PathBuf>,
        mark_saved_on_copy: bool,
        close_window_after: Option<bool>,
        runcode_args: Option<Vec<String>>,
    ) -> bool {
        let buf_idx = self.active_buffer_index();
        let existing_path = self.buffers[buf_idx].path().map(Path::to_path_buf);
        let Some(dest) = path.or(existing_path) else {
            self.set_error(ExError::NoFileName.to_string());
            return false;
        };
        let buf = &self.buffers[buf_idx];
        self.pending_async_io.push(AsyncIoRequest::WriteBuffer {
            buffer_id: buf.id(),
            path: dest,
            rope: buf.rope().clone(),
            encoding: buf.encoding(),
            line_ending: buf.line_ending(),
            trailing_newline: buf.trailing_newline(),
            saved_version: buf.version(),
            mark_saved_on_copy,
            close_window_after,
            runcode_args,
        });
        true
    }

    fn write_active_buffer(&mut self, path: Option<PathBuf>, mark_saved_on_copy: bool) -> bool {
        if self.async_io_deferred {
            return self.queue_async_write(path, mark_saved_on_copy, None, None);
        }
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
        let is_user_cfg =
            Config::default_path().is_some_and(|cfg_path| paths_match(&cfg_path, &dest));
        let is_project_cfg = is_project_config_file(&dest);
        if is_user_cfg || is_project_cfg {
            let user_path = Config::default_path();
            let user_existing = user_path.as_deref().filter(|p| p.exists());
            let project_path = if is_project_cfg {
                Some(dest.clone())
            } else {
                dest.parent().and_then(Config::discover_project_config)
            };
            if let Ok(mut reloaded) =
                Config::load_layered_from_paths(user_existing, project_path.as_deref())
            {
                reloaded.theme = reloaded.resolved_theme();
                self.config = reloaded;
                self.set_info(format!(
                    "\"{}\" {lines}L written & reloaded",
                    dest.display()
                ));
                return true;
            }
        }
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
                if self.async_io_deferred {
                    let _ = self.queue_async_write(path, true, Some(force), None);
                } else if self.write_active_buffer(path, true) {
                    self.close_active_window(force);
                }
            }
            ExCommand::Exit { force } => {
                if self.active_buffer().is_dirty() {
                    if self.async_io_deferred {
                        let _ = self.queue_async_write(None, true, Some(force), None);
                        return;
                    }
                    if !self.write_active_buffer(None, true) {
                        return;
                    }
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
                if self.async_io_deferred {
                    let buf = &self.buffers[buf_idx];
                    self.pending_async_io
                        .push(AsyncIoRequest::SubstituteBuffer {
                            buffer_id: buf.id(),
                            version: buf.version(),
                            rope: buf.rope().clone(),
                            current_line: cur_line,
                            range,
                            pattern,
                            replacement,
                            flags,
                        });
                    return;
                }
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
                        let version = self.buffers[buf_idx].version();
                        let active_id = self.active_window;
                        self.move_active_cursor(res.cursor_after);
                        self.clamp_windows_for_buffer(buf_id, Some(active_id));
                        self.ensure_active_cursor_visible();
                        self.emit_event(&EditorEvent::BufferChanged {
                            buffer_id: buf_id,
                            version,
                        });
                        self.set_info(format!(
                            "{} substitution(s) on {} line(s)",
                            res.replacements, res.lines_changed
                        ));
                    }
                    Err(err) => self.set_error(err.to_string()),
                }
            }
            ExCommand::Set(options) => {
                let mut query_msgs = Vec::new();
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
                        SetOption::ExpandTab(toggle) => {
                            apply_option_toggle(&mut self.config.editor.expandtab, toggle);
                        }
                        SetOption::CursorLine(toggle) => {
                            apply_option_toggle(&mut self.config.editor.cursorline, toggle);
                        }
                        SetOption::IgnoreCase(toggle) => {
                            apply_option_toggle(&mut self.config.editor.ignorecase, toggle);
                        }
                        SetOption::SmartCase(toggle) => {
                            apply_option_toggle(&mut self.config.editor.smartcase, toggle);
                        }
                        SetOption::ThaiLangmap(toggle) => {
                            apply_option_toggle(&mut self.config.editor.thai_langmap, toggle);
                        }
                        SetOption::HujkNav(toggle) => {
                            apply_option_toggle(&mut self.config.editor.hujk_navigation, toggle);
                            self.leader_active = false;
                            self.leader_seq.clear();
                        }
                        SetOption::VimMode(toggle) => {
                            let mut next = self.config.editor.vim_mode;
                            apply_option_toggle(&mut next, toggle);
                            self.set_vim_mode(next);
                        }
                        SetOption::AutoPairs(toggle) => {
                            apply_option_toggle(&mut self.config.editor.auto_pairs, toggle);
                        }
                        SetOption::AutoTag(toggle) => {
                            apply_option_toggle(&mut self.config.editor.auto_tag, toggle);
                        }
                        SetOption::Copilot(toggle) => {
                            apply_option_toggle(&mut self.config.editor.copilot_enabled, toggle);
                        }
                        SetOption::Autocomplete(toggle) => {
                            apply_option_toggle(&mut self.config.editor.autocomplete, toggle);
                        }
                        SetOption::TabStop(ts) => {
                            self.set_tabstop(ts);
                        }
                        SetOption::ScrollOff(so) => {
                            self.set_scrolloff(so);
                        }
                        SetOption::FontSize(fs) => {
                            self.set_font_size(f32::from(fs));
                        }
                        SetOption::Query(q) => {
                            query_msgs.push(self.format_set_query(q));
                        }
                    }
                }
                if !query_msgs.is_empty() {
                    self.set_info(query_msgs.join("  "));
                }
            }
            ExCommand::Colorscheme(name_opt) => {
                self.execute_colorscheme(name_opt.as_deref());
            }
            ExCommand::SaveConfig => {
                let _ = self.save_config();
            }
            ExCommand::EditConfig => {
                self.open_config_file();
            }
            ExCommand::ReloadConfig => {
                let _ = self.reload_config();
            }
            ExCommand::OpenExtensions => {
                self.pending_ui_request = UiPanelRequest::OpenExtensions;
            }
            ExCommand::OpenSettings => {
                self.pending_ui_request = UiPanelRequest::OpenSettings;
            }
            ExCommand::OpenCodeAssist => {
                self.pending_ui_request = UiPanelRequest::OpenCodeAssist;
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
            ExCommand::BufferDelete { force } => {
                let active_buf = self.active_window().buffer_id;
                let _ = self.close_buffer(active_buf, force);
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
            ExCommand::Runcode(args) => {
                self.trigger_runcode(args);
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

    fn effective_search_pattern(&self, raw: &str) -> String {
        let case_insensitive = self.config.editor.ignorecase
            && (!self.config.editor.smartcase || !raw.chars().any(char::is_uppercase));
        if case_insensitive && !raw.is_empty() && !raw.starts_with("(?") {
            format!("(?i){raw}")
        } else {
            raw.to_owned()
        }
    }

    fn format_set_query(&self, query: SetOptionQuery) -> String {
        let e = &self.config.editor;
        let fmt_bool = |flag: bool, name: &str| {
            if flag {
                name.to_owned()
            } else {
                format!("no{name}")
            }
        };
        match query {
            SetOptionQuery::All => format!(
                "{} {} {} {} {} {} {} {} {} {} ts={} so={} fs={} theme={}",
                fmt_bool(e.number, "nu"),
                fmt_bool(e.relativenumber, "rnu"),
                fmt_bool(e.wrap, "wrap"),
                fmt_bool(e.expandtab, "et"),
                fmt_bool(e.cursorline, "cul"),
                fmt_bool(e.ignorecase, "ic"),
                fmt_bool(e.smartcase, "scs"),
                fmt_bool(e.thai_langmap, "thai"),
                fmt_bool(e.hujk_navigation, "hujk"),
                fmt_bool(e.autocomplete, "ac"),
                e.tabstop,
                e.scrolloff,
                e.font_size.round(),
                self.config.theme.name,
            ),
            SetOptionQuery::Number => fmt_bool(e.number, "number"),
            SetOptionQuery::RelativeNumber => fmt_bool(e.relativenumber, "relativenumber"),
            SetOptionQuery::Wrap => fmt_bool(e.wrap, "wrap"),
            SetOptionQuery::ExpandTab => fmt_bool(e.expandtab, "expandtab"),
            SetOptionQuery::CursorLine => fmt_bool(e.cursorline, "cursorline"),
            SetOptionQuery::IgnoreCase => fmt_bool(e.ignorecase, "ignorecase"),
            SetOptionQuery::SmartCase => fmt_bool(e.smartcase, "smartcase"),
            SetOptionQuery::ThaiLangmap => fmt_bool(e.thai_langmap, "thailangmap"),
            SetOptionQuery::HujkNav => fmt_bool(e.hujk_navigation, "hujk"),
            SetOptionQuery::VimMode => fmt_bool(e.vim_mode, "vim"),
            SetOptionQuery::AutoPairs => fmt_bool(e.auto_pairs, "autopairs"),
            SetOptionQuery::AutoTag => fmt_bool(e.auto_tag, "autotag"),
            SetOptionQuery::Copilot => fmt_bool(e.copilot_enabled, "copilot"),
            SetOptionQuery::Autocomplete => fmt_bool(e.autocomplete, "autocomplete"),
            SetOptionQuery::TabStop => format!("tabstop={}", e.tabstop),
            SetOptionQuery::ScrollOff => format!("scrolloff={}", e.scrolloff),
            SetOptionQuery::FontSize => format!("fontsize={}", e.font_size.round()),
            SetOptionQuery::Theme => format!("theme={}", self.config.theme.name),
        }
    }

    fn execute_colorscheme(&mut self, name: Option<&str>) {
        let Some(raw_name) = name.map(str::trim).filter(|s| !s.is_empty()) else {
            self.set_info(format!(
                "colorscheme: {}  (built-in: macos-dark, macos-light, classic-dark; :ext for VS Code themes)",
                self.config.theme.name
            ));
            return;
        };

        if let Some(preset) = Theme::by_name(raw_name) {
            let label = preset.name.clone();
            self.set_theme(preset);
            self.set_info(format!("colorscheme: {label}"));
            return;
        }

        if self.async_io_deferred {
            self.pending_async_io.push(AsyncIoRequest::LoadColorscheme {
                name: raw_name.to_owned(),
            });
            return;
        }

        let mut dirs = Vec::new();
        if let Some(d) = Config::extensions_dir() {
            dirs.push(d);
        }
        if let Some(d) = Config::vscode_extensions_dir() {
            dirs.push(d);
        }
        if let Some(installed) = find_installed_theme_by_name(&dirs, raw_name) {
            let label = installed.name.clone();
            self.set_theme(installed);
            self.set_info(format!("colorscheme: {label} (VS Code)"));
            return;
        }

        self.set_error(format!("E185: Cannot find color scheme '{raw_name}'"));
    }

    /// Completes an offloaded [`AsyncIoRequest::WriteBuffer`] on the UI thread.
    #[allow(clippy::too_many_arguments)]
    pub fn complete_async_write(
        &mut self,
        buffer_id: BufferId,
        saved_version: u64,
        dest: PathBuf,
        mark_saved_on_copy: bool,
        close_window_after: Option<bool>,
        runcode_args: Option<Vec<String>>,
        result: Result<(usize, Option<Config>), String>,
    ) {
        let (lines, reloaded_cfg) = match result {
            Ok(v) => v,
            Err(err) => {
                self.set_error(err);
                return;
            }
        };
        let Some(buf_idx) = self.buffers.iter().position(|b| b.id() == buffer_id) else {
            return;
        };
        let existing_path = self.buffers[buf_idx].path().map(Path::to_path_buf);
        let is_same_or_unnamed = existing_path
            .as_deref()
            .is_none_or(|orig| paths_match(orig, &dest));

        if existing_path.is_none() || (mark_saved_on_copy && !is_same_or_unnamed) {
            self.buffers[buf_idx].set_path(Some(dest.clone()));
            self.ensure_highlighter(buffer_id, LanguageId::from_path(&dest));
        }
        // Only clear dirty flag if the buffer was not further edited while writing in background.
        if (is_same_or_unnamed || mark_saved_on_copy)
            && self.buffers[buf_idx].version() == saved_version
        {
            self.buffers[buf_idx].mark_saved();
        }
        self.emit_event(&EditorEvent::BufferSaved {
            buffer_id,
            path: dest.clone(),
        });
        if let Some(cfg) = reloaded_cfg {
            self.config = cfg;
            self.set_info(format!(
                "\"{}\" {lines}L written & reloaded",
                dest.display()
            ));
        } else {
            self.set_info(format!("\"{}\" {lines}L written", dest.display()));
        }
        if let Some(force) = close_window_after {
            self.close_active_window(force);
        } else if let Some(args) = runcode_args {
            self.pending_ui_request = UiPanelRequest::Runcode(args);
        }
    }

    /// Completes an offloaded [`AsyncIoRequest::OpenFile`] on the UI thread using a pre-streamed [`Rope`].
    pub fn complete_async_open(
        &mut self,
        path: &Path,
        force_reload: bool,
        result: Result<Option<LoadedRopeFile>, ExError>,
    ) {
        let loaded = match result {
            Ok(v) => v,
            Err(err) => {
                self.set_error(err.to_string());
                return;
            }
        };
        if let Some(existing_idx) = self
            .buffers
            .iter()
            .position(|b| b.path().is_some_and(|p| paths_match(p, path)))
        {
            let buf_id = self.buffers[existing_idx].id();
            if force_reload {
                if let Some(l) = loaded {
                    self.buffers[existing_idx].reset_contents_from_rope(
                        l.rope,
                        l.encoding,
                        l.line_ending,
                        l.trailing_newline,
                    );
                } else {
                    self.buffers[existing_idx].reset_contents(
                        "",
                        TextEncoding::Utf8,
                        LineEnding::Lf,
                        true,
                    );
                }
                let ver = self.buffers[existing_idx].version();
                self.clamp_windows_for_buffer(buf_id, None);
                self.emit_event(&EditorEvent::BufferChanged {
                    buffer_id: buf_id,
                    version: ver,
                });
            }
            self.focus_buffer_in_active_window(buf_id);
            self.ensure_highlighter(buf_id, LanguageId::from_path(path));
            return;
        }

        let reuse_initial_scratch = self.buffers.len() == 1
            && self.windows.len() == 1
            && self.buffers[0].path().is_none()
            && self.buffers[0].is_empty()
            && !self.buffers[0].is_dirty();

        let build_buf = |id: BufferId| -> Buffer {
            if let Some(l) = loaded {
                Buffer::from_loaded_rope(
                    id,
                    path.to_path_buf(),
                    l.rope,
                    l.encoding,
                    l.line_ending,
                    l.trailing_newline,
                )
            } else {
                let mut buf = Buffer::new(id);
                buf.set_path(Some(path.to_path_buf()));
                buf.set_trailing_newline(true);
                buf
            }
        };

        let buf_id = if reuse_initial_scratch {
            let id = self.buffers[0].id();
            self.buffers[0] = build_buf(id);
            id
        } else {
            let id = BufferId(self.next_buffer_id);
            self.next_buffer_id = self.next_buffer_id.saturating_add(1);
            self.buffers.push(build_buf(id));
            id
        };
        self.ensure_highlighter(buf_id, LanguageId::from_path(path));
        self.focus_buffer_in_active_window(buf_id);
        self.emit_event(&EditorEvent::BufferOpened {
            buffer_id: buf_id,
            path: Some(path.to_path_buf()),
        });
    }

    /// Completes an offloaded external file-watcher reload if the target buffer is still clean.
    pub fn complete_async_reload_if_clean(&mut self, path: &Path, loaded: LoadedRopeFile) -> bool {
        let Some(buf_idx) = self
            .buffers
            .iter()
            .position(|b| b.path().is_some_and(|p| paths_match(p, path)))
        else {
            return false;
        };
        if self.buffers[buf_idx].is_dirty() {
            return false;
        }
        self.buffers[buf_idx].reset_contents_from_rope(
            loaded.rope,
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
        true
    }

    /// Completes an offloaded [`AsyncIoRequest::SearchBuffer`].
    pub fn complete_async_search(
        &mut self,
        buffer_id: BufferId,
        version: u64,
        jump_mode: SearchJumpMode,
        matched: Option<SearchMatch>,
        error: Option<String>,
    ) {
        if let Some(err_msg) = error {
            if let SearchJumpMode::Commit {
                origin: Some((orig_c, orig_s)),
                ..
            } = jump_mode
            {
                let win_idx = self.active_window_index();
                self.windows[win_idx].cursor = orig_c;
                self.windows[win_idx].scroll_line = orig_s;
            }
            self.set_error(err_msg);
            return;
        }
        if self.active_buffer().id() != buffer_id || self.active_buffer().version() != version {
            return;
        }
        match (matched, jump_mode) {
            (Some(m), _) => {
                self.move_active_cursor(m.range.start);
                self.ensure_active_cursor_visible();
            }
            (None, SearchJumpMode::Preview { origin: (c, s) }) => {
                let win_idx = self.active_window_index();
                self.windows[win_idx].cursor = c;
                self.windows[win_idx].scroll_line = s;
            }
            (
                None,
                SearchJumpMode::Commit {
                    display_pattern,
                    origin,
                },
            ) => {
                if let Some((c, s)) = origin {
                    let win_idx = self.active_window_index();
                    self.windows[win_idx].cursor = c;
                    self.windows[win_idx].scroll_line = s;
                }
                self.set_error(ExError::PatternNotFound(display_pattern).to_string());
            }
            (None, SearchJumpMode::Repeat) => {
                if let Some(pat) = self.search.pattern().map(str::to_owned) {
                    self.set_error(ExError::PatternNotFound(pat).to_string());
                }
            }
        }
    }

    /// Completes an offloaded [`AsyncIoRequest::SubstituteBuffer`] transaction safely if buffer
    /// revision has not diverged while executing in the background.
    pub fn complete_async_substitute(
        &mut self,
        buffer_id: BufferId,
        version: u64,
        planned: Result<(Transaction, SubstituteResult), ExError>,
    ) {
        let Some(buf_idx) = self.buffers.iter().position(|b| b.id() == buffer_id) else {
            return;
        };
        if self.buffers[buf_idx].version() != version {
            self.set_error("Buffer changed while substitution was running".to_owned());
            return;
        }
        match planned {
            Ok((tx, res)) => match self.buffers[buf_idx].apply(tx) {
                Ok(_) => {
                    let new_ver = self.buffers[buf_idx].version();
                    let active_id = self.active_window;
                    self.move_active_cursor(res.cursor_after);
                    self.clamp_windows_for_buffer(buffer_id, Some(active_id));
                    self.ensure_active_cursor_visible();
                    self.emit_event(&EditorEvent::BufferChanged {
                        buffer_id,
                        version: new_ver,
                    });
                    self.set_info(format!(
                        "{} substitution(s) on {} line(s)",
                        res.replacements, res.lines_changed
                    ));
                }
                Err(err) => self.set_error(err.to_string()),
            },
            Err(err) => self.set_error(err.to_string()),
        }
    }

    /// Completes an offloaded [`AsyncIoRequest::LoadColorscheme`].
    pub fn complete_async_theme(&mut self, name: &str, theme: Option<Theme>) {
        if let Some(installed) = theme {
            let label = installed.name.clone();
            self.set_theme(installed);
            self.set_info(format!("colorscheme: {label} (VS Code)"));
        } else {
            self.set_error(format!("E185: Cannot find color scheme '{name}'"));
        }
    }

    /// Completes an offloaded [`AsyncIoRequest::ReloadConfig`].
    pub fn complete_async_config_reload(
        &mut self,
        result: Result<Option<(PathBuf, Config)>, String>,
    ) {
        match result {
            Ok(Some((path, loaded))) => {
                self.config = loaded;
                self.set_info(format!("Reloaded {}", path.display()));
            }
            Ok(None) => {
                self.set_info("No config.toml found yet (use :saveconfig to create)".to_owned());
            }
            Err(err) => self.set_error(err),
        }
    }

    /// Computes a [`plan_substitute`] result cleanly against a cloned `Rope` on a worker thread.
    #[allow(clippy::too_many_arguments)]
    pub fn compute_substitute_on_rope(
        buffer_id: BufferId,
        rope: Rope,
        current_line: usize,
        range: LineRange,
        pattern: &str,
        replacement: &str,
        flags: SubstituteFlags,
    ) -> Result<(Transaction, SubstituteResult), ExError> {
        let tmp = Buffer::from_loaded_rope(
            buffer_id,
            PathBuf::new(),
            rope,
            TextEncoding::Utf8,
            LineEnding::Lf,
            false,
        );
        plan_substitute(&tmp, current_line, range, pattern, replacement, flags)
    }

    /// Runs a [`SearchEngine`] search cleanly against a cloned `Rope` on a worker thread.
    pub fn compute_search_on_rope(
        buffer_id: BufferId,
        rope: Rope,
        pattern: &str,
        direction: SearchDirection,
        from: Position,
        reverse: bool,
        count: usize,
    ) -> Result<Option<SearchMatch>, ExError> {
        let tmp = Buffer::from_loaded_rope(
            buffer_id,
            PathBuf::new(),
            rope,
            TextEncoding::Utf8,
            LineEnding::Lf,
            false,
        );
        let mut eng = SearchEngine::new();
        eng.set_pattern(pattern, direction)?;
        Ok(eng.find_next(&tmp, from, reverse, count))
    }

    fn selected_line_bounds(&self) -> (usize, usize) {
        if let Some(sel) = self.visual_selection() {
            let norm = sel.normalized_range();
            (norm.start.line, norm.end.line)
        } else {
            let line = self.active_window().cursor.pos.line;
            (line, line)
        }
    }

    fn apply_coding_transaction(&mut self, tx: Transaction) {
        let buf_idx = self.active_buffer_index();
        let win_idx = self.active_window_index();
        let allow_eol = !self.config.editor.vim_mode || matches!(self.modal.mode(), Mode::Insert);
        if let Ok(pos) = self.buffers[buf_idx].apply(tx) {
            let ts = self.config.editor.tabstop.max(1);
            let clamped = self.buffers[buf_idx].clamp_position(pos, allow_eol);
            self.windows[win_idx].cursor.pos = clamped;
            self.windows[win_idx].cursor.desired_col =
                self.buffers[buf_idx].visual_col(clamped, ts);
            let buf_id = self.buffers[buf_idx].id();
            let active_id = self.active_window;
            let version = self.buffers[buf_idx].version();
            self.clamp_windows_for_buffer(buf_id, Some(active_id));
            self.ensure_active_cursor_visible();
            self.emit_event(&EditorEvent::BufferChanged {
                buffer_id: buf_id,
                version,
            });
        }
    }

    fn replace_selection_or_insert(&mut self, replacement: &str) {
        let buf_idx = self.active_buffer_index();
        let cursor_before = self.active_window().cursor.pos;
        let active_sel = self
            .standard_selection
            .take()
            .or_else(|| self.modal.visual_selection(cursor_before));
        let range = if let Some(sel) = active_sel {
            selection_to_half_open_range(&self.buffers[buf_idx], sel)
        } else {
            Range::new(cursor_before, cursor_before)
        };
        if matches!(self.modal.mode(), Mode::Visual(_)) {
            let prev = self.modal.mode();
            let next = if self.config.editor.vim_mode {
                Mode::Normal
            } else {
                Mode::Insert
            };
            self.modal.set_mode(next);
            self.emit_event(&EditorEvent::ModeChanged {
                from: prev,
                to: next,
            });
        }
        let cursor_after = position_after_insert(range.start, replacement);
        let tx = Transaction::single(
            Edit::replace(range, replacement.to_owned()),
            cursor_before,
            cursor_after,
        );
        self.apply_coding_transaction(tx);
    }

    fn try_handle_smart_insert_key(&mut self, key: KeyEvent) -> bool {
        if key.modifiers.ctrl || key.modifiers.alt {
            return false;
        }
        let buf_idx = self.active_buffer_index();
        let cursor = self.active_window().cursor.pos;
        let line_text = self.buffers[buf_idx]
            .line_text(cursor.line)
            .unwrap_or_default();
        let lang = self.active_language();
        let html_tag_enabled = self.config.editor.auto_tag && supports_html_tags(lang);

        match key.code {
            KeyCode::Tab if html_tag_enabled && !key.modifiers.shift => {
                if let Some((replace_start, expanded, delta_line, new_col)) =
                    try_emmet_expand(&line_text, cursor.col_grapheme, lang)
                {
                    let range = Range::new(Position::new(cursor.line, replace_start), cursor);
                    let after = Position::new(cursor.line + delta_line, new_col);
                    let tx = Transaction::single(Edit::replace(range, expanded), cursor, after);
                    self.apply_coding_transaction(tx);
                    return true;
                }
                false
            }
            KeyCode::Enter => {
                if html_tag_enabled {
                    if let Some((rep, delta_line, new_col)) = smart_html_tag_enter(
                        &line_text,
                        cursor.col_grapheme,
                        self.config.editor.tabstop,
                        self.config.editor.expandtab,
                    ) {
                        let after = Position::new(cursor.line + delta_line, new_col);
                        let tx = Transaction::single(Edit::insert(cursor, rep), cursor, after);
                        self.apply_coding_transaction(tx);
                        return true;
                    }
                }
                if !self.config.editor.auto_pairs {
                    return false;
                }
                let (rep, delta_line, new_col) = smart_enter_plan(
                    &line_text,
                    cursor.col_grapheme,
                    self.config.editor.tabstop,
                    self.config.editor.expandtab,
                );
                let after = Position::new(cursor.line + delta_line, new_col);
                let tx = Transaction::single(Edit::insert(cursor, rep), cursor, after);
                self.apply_coding_transaction(tx);
                true
            }
            KeyCode::Backspace => {
                // Auto-Rename Tag on Backspace inside opening tag name `<div| ...>`.
                if html_tag_enabled && cursor.col_grapheme > 0 {
                    if let Some((old_tag, name_start, name_end)) =
                        extract_opening_tag_at_cursor(&line_text, cursor.col_grapheme)
                    {
                        let byte_idx = vimrs_core::grapheme::grapheme_to_byte_offset(
                            &line_text,
                            cursor.col_grapheme,
                        )
                        .min(line_text.len());
                        if byte_idx > name_start && old_tag.len() > 1 {
                            if let Some((close_line, close_s, close_e)) = find_matching_closing_tag(
                                &self.buffers[buf_idx],
                                cursor.line,
                                name_end,
                                &old_tag,
                            ) {
                                let del_open = Edit::delete(Range::new(
                                    Position::new(cursor.line, cursor.col_grapheme - 1),
                                    cursor,
                                ));
                                let rel_del = byte_idx - name_start - 1;
                                let mut new_tag = old_tag.clone();
                                if rel_del < new_tag.len() {
                                    new_tag.remove(rel_del);
                                }
                                let rep_close = Edit::replace(
                                    Range::new(
                                        Position::new(close_line, close_s),
                                        Position::new(close_line, close_e),
                                    ),
                                    new_tag,
                                );
                                let after = Position::new(cursor.line, cursor.col_grapheme - 1);
                                let tx = Transaction::new(vec![del_open, rep_close], cursor, after);
                                self.apply_coding_transaction(tx);
                                return true;
                            }
                        }
                    }
                }
                if !self.config.editor.auto_pairs {
                    return false;
                }
                if cursor.col_grapheme > 0 {
                    let chars: Vec<char> = line_text.chars().collect();
                    let prev = chars.get(cursor.col_grapheme - 1).copied();
                    let next = chars.get(cursor.col_grapheme).copied();
                    if let (Some(p), Some(n)) = (prev, next) {
                        if closing_pair_for(p) == Some(n) {
                            let del = Range::new(
                                Position::new(cursor.line, cursor.col_grapheme - 1),
                                Position::new(cursor.line, cursor.col_grapheme + 1),
                            );
                            let after = Position::new(cursor.line, cursor.col_grapheme - 1);
                            let tx = Transaction::single(Edit::delete(del), cursor, after);
                            self.apply_coding_transaction(tx);
                            return true;
                        }
                    }
                }
                false
            }
            KeyCode::Char(ch) => {
                // 1. HTML Auto-Close Tag on `>` (`<div>` -> `<div>|</div>`).
                if html_tag_enabled && ch == '>' {
                    if let Some(tag) = detect_auto_close_tag(&line_text, cursor.col_grapheme) {
                        let insert = format!("></{tag}>");
                        let after = Position::new(cursor.line, cursor.col_grapheme + 1);
                        let tx = Transaction::single(Edit::insert(cursor, insert), cursor, after);
                        self.apply_coding_transaction(tx);
                        return true;
                    }
                }
                // 2. HTML Close-on-Slash (`</` -> `</matchingTag>`).
                if html_tag_enabled && ch == '/' {
                    if let Some(tag) = find_unclosed_outer_tag(&self.buffers[buf_idx], cursor) {
                        let insert = format!("/{tag}>");
                        let after = Position::new(
                            cursor.line,
                            cursor.col_grapheme + grapheme_count(&insert),
                        );
                        let tx = Transaction::single(Edit::insert(cursor, insert), cursor, after);
                        self.apply_coding_transaction(tx);
                        return true;
                    }
                }
                // 3. HTML Auto-Rename Tag when typing tag characters inside `<tagName ...>`.
                if html_tag_enabled && (ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_')) {
                    if let Some((old_tag, name_start, name_end)) =
                        extract_opening_tag_at_cursor(&line_text, cursor.col_grapheme)
                    {
                        if let Some((close_line, close_s, close_e)) = find_matching_closing_tag(
                            &self.buffers[buf_idx],
                            cursor.line,
                            name_end,
                            &old_tag,
                        ) {
                            let byte_idx = vimrs_core::grapheme::grapheme_to_byte_offset(
                                &line_text,
                                cursor.col_grapheme,
                            )
                            .min(line_text.len());
                            let rel_ins = byte_idx.saturating_sub(name_start).min(old_tag.len());
                            let mut new_tag = old_tag.clone();
                            new_tag.insert(rel_ins, ch);
                            let ins_open = Edit::insert(cursor, ch.to_string());
                            let rep_close = Edit::replace(
                                Range::new(
                                    Position::new(close_line, close_s),
                                    Position::new(close_line, close_e),
                                ),
                                new_tag,
                            );
                            let after = Position::new(cursor.line, cursor.col_grapheme + 1);
                            let tx = Transaction::new(vec![ins_open, rep_close], cursor, after);
                            self.apply_coding_transaction(tx);
                            return true;
                        }
                    }
                }

                if !self.config.editor.auto_pairs {
                    return false;
                }
                let chars: Vec<char> = line_text.chars().collect();
                let next_ch = chars.get(cursor.col_grapheme).copied();
                // Skip over matching closing delimiter instead of duplicating it.
                if is_closing_pair_char(ch) && next_ch == Some(ch) {
                    let next_pos = Position::new(cursor.line, cursor.col_grapheme + 1);
                    self.move_active_cursor(next_pos);
                    self.ensure_active_cursor_visible();
                    return true;
                }
                // Auto-insert matching closing delimiter when next char isn't alphanumeric.
                if let Some(close) = closing_pair_for(ch) {
                    let prev_is_ident = cursor
                        .col_grapheme
                        .checked_sub(1)
                        .and_then(|i| chars.get(i).copied())
                        .is_some_and(char::is_alphanumeric);
                    let next_is_ident = next_ch.is_some_and(char::is_alphanumeric);
                    let is_quote = matches!(ch, '"' | '\'' | '`');
                    if !next_is_ident && !(is_quote && prev_is_ident) {
                        let mut pair = String::with_capacity(2);
                        pair.push(ch);
                        pair.push(close);
                        let after = Position::new(cursor.line, cursor.col_grapheme + 1);
                        let tx = Transaction::single(Edit::insert(cursor, pair), cursor, after);
                        self.apply_coding_transaction(tx);
                        return true;
                    }
                }
                false
            }
            _ => false,
        }
    }

    fn handle_standard_key(&mut self, key: KeyEvent) -> Result<(), EditorError> {
        self.clear_message();

        // 1. Standard CUA Ctrl shortcuts (Copy, Cut, Paste, Undo, Redo, Select All, Duplicate, Comment).
        if key.modifiers.ctrl && !key.modifiers.alt {
            match key.code {
                KeyCode::Char('c') => {
                    self.copy_selection();
                    return Ok(());
                }
                KeyCode::Char('x') => {
                    self.cut_selection();
                    return Ok(());
                }
                KeyCode::Char('v') => {
                    self.paste_clipboard();
                    return Ok(());
                }
                KeyCode::Char('z') if key.modifiers.shift => {
                    self.redo_active();
                    return Ok(());
                }
                KeyCode::Char('z') => {
                    self.undo_active();
                    return Ok(());
                }
                KeyCode::Char('y') => {
                    self.redo_active();
                    return Ok(());
                }
                KeyCode::Char('a') => {
                    self.select_all();
                    return Ok(());
                }
                KeyCode::Char('d') => {
                    self.duplicate_line();
                    return Ok(());
                }
                KeyCode::Char('/') => {
                    self.toggle_line_comment();
                    return Ok(());
                }
                _ => return Ok(()),
            }
        }

        // 2. Navigation keys (with optional Shift selection!).
        if matches!(
            key.code,
            KeyCode::Left
                | KeyCode::Right
                | KeyCode::Up
                | KeyCode::Down
                | KeyCode::Home
                | KeyCode::End
                | KeyCode::PageUp
                | KeyCode::PageDown
        ) {
            self.handle_standard_navigation(key);
            return Ok(());
        }

        match key.code {
            KeyCode::Escape => {
                self.standard_selection = None;
                self.search.clear_highlight();
            }
            KeyCode::Tab => {
                if key.modifiers.shift {
                    self.indent_lines(true);
                } else if self.standard_selection.is_some() {
                    self.indent_lines(false);
                } else if self.config.editor.auto_tag && self.try_handle_smart_insert_key(key) {
                    return Ok(());
                } else {
                    let rep = if self.config.editor.expandtab {
                        " ".repeat(self.config.editor.tabstop.max(1))
                    } else {
                        String::from("\t")
                    };
                    self.replace_selection_or_insert(&rep);
                }
            }
            KeyCode::Enter => {
                if self.standard_selection.is_some() {
                    self.replace_selection_or_insert("\n");
                } else if (self.config.editor.auto_pairs || self.config.editor.auto_tag)
                    && self.try_handle_smart_insert_key(key)
                {
                    return Ok(());
                } else {
                    self.replace_selection_or_insert("\n");
                }
            }
            KeyCode::Backspace => {
                if let Some(sel) = self.standard_selection.take() {
                    let buf_idx = self.active_buffer_index();
                    let range = selection_to_half_open_range(&self.buffers[buf_idx], sel);
                    let cur = self.active_window().cursor.pos;
                    let tx = Transaction::single(Edit::delete(range), cur, range.start);
                    self.apply_coding_transaction(tx);
                } else if (self.config.editor.auto_pairs || self.config.editor.auto_tag)
                    && self.try_handle_smart_insert_key(key)
                {
                    return Ok(());
                } else {
                    let buf_idx = self.active_buffer_index();
                    let cur = self.active_window().cursor.pos;
                    if cur.col_grapheme > 0 {
                        let start = Position::new(cur.line, cur.col_grapheme - 1);
                        let tx =
                            Transaction::single(Edit::delete(Range::new(start, cur)), cur, start);
                        self.apply_coding_transaction(tx);
                    } else if cur.line > 0 {
                        let prev_len = self.buffers[buf_idx].line_grapheme_len(cur.line - 1);
                        let start = Position::new(cur.line - 1, prev_len);
                        let tx =
                            Transaction::single(Edit::delete(Range::new(start, cur)), cur, start);
                        self.apply_coding_transaction(tx);
                    }
                }
            }
            KeyCode::Delete => {
                if let Some(sel) = self.standard_selection.take() {
                    let buf_idx = self.active_buffer_index();
                    let range = selection_to_half_open_range(&self.buffers[buf_idx], sel);
                    let cur = self.active_window().cursor.pos;
                    let tx = Transaction::single(Edit::delete(range), cur, range.start);
                    self.apply_coding_transaction(tx);
                } else {
                    let buf_idx = self.active_buffer_index();
                    let cur = self.active_window().cursor.pos;
                    let line_len = self.buffers[buf_idx].line_grapheme_len(cur.line);
                    if cur.col_grapheme < line_len {
                        let end = Position::new(cur.line, cur.col_grapheme + 1);
                        let tx = Transaction::single(Edit::delete(Range::new(cur, end)), cur, cur);
                        self.apply_coding_transaction(tx);
                    } else if cur.line + 1 < self.buffers[buf_idx].len_lines() {
                        let end = Position::new(cur.line + 1, 0);
                        let tx = Transaction::single(Edit::delete(Range::new(cur, end)), cur, cur);
                        self.apply_coding_transaction(tx);
                    }
                }
            }
            KeyCode::Char(ch) if !key.modifiers.alt => {
                if self.standard_selection.is_some() {
                    let mut s = String::with_capacity(4);
                    s.push(ch);
                    self.replace_selection_or_insert(&s);
                } else if (self.config.editor.auto_pairs || self.config.editor.auto_tag)
                    && self.try_handle_smart_insert_key(key)
                {
                    return Ok(());
                } else {
                    let mut s = String::with_capacity(4);
                    s.push(ch);
                    self.replace_selection_or_insert(&s);
                }
            }
            _ => {}
        }

        Ok(())
    }

    fn handle_standard_navigation(&mut self, key: KeyEvent) {
        let buf_idx = self.active_buffer_index();
        let win_idx = self.active_window_index();
        let cur = self.windows[win_idx].cursor.pos;
        let total_lines = self.buffers[buf_idx].len_lines().max(1);
        let page = self.windows[win_idx]
            .viewport_lines
            .saturating_sub(2)
            .max(1);
        let ts = self.config.editor.tabstop.max(1);

        let anchor = if key.modifiers.shift {
            Some(self.standard_selection.map_or(cur, |s| s.anchor))
        } else {
            self.standard_selection = None;
            None
        };

        let next = match key.code {
            KeyCode::Left => {
                if cur.col_grapheme > 0 {
                    Position::new(cur.line, cur.col_grapheme - 1)
                } else if cur.line > 0 {
                    let prev_len = self.buffers[buf_idx].line_grapheme_len(cur.line - 1);
                    Position::new(cur.line - 1, prev_len)
                } else {
                    cur
                }
            }
            KeyCode::Right => {
                let len = self.buffers[buf_idx].line_grapheme_len(cur.line);
                if cur.col_grapheme < len {
                    Position::new(cur.line, cur.col_grapheme + 1)
                } else if cur.line + 1 < total_lines {
                    Position::new(cur.line + 1, 0)
                } else {
                    cur
                }
            }
            KeyCode::Up => {
                let target_line = cur.line.saturating_sub(1);
                let vcol = self.windows[win_idx].cursor.desired_col;
                self.buffers[buf_idx].pos_from_visual_col(target_line, vcol, ts, true)
            }
            KeyCode::Down => {
                let target_line = (cur.line + 1).min(total_lines - 1);
                let vcol = self.windows[win_idx].cursor.desired_col;
                self.buffers[buf_idx].pos_from_visual_col(target_line, vcol, ts, true)
            }
            KeyCode::Home => Position::new(cur.line, 0),
            KeyCode::End => {
                let len = self.buffers[buf_idx].line_grapheme_len(cur.line);
                Position::new(cur.line, len)
            }
            KeyCode::PageUp => {
                let target_line = cur.line.saturating_sub(page);
                let vcol = self.windows[win_idx].cursor.desired_col;
                self.buffers[buf_idx].pos_from_visual_col(target_line, vcol, ts, true)
            }
            KeyCode::PageDown => {
                let target_line = (cur.line + page).min(total_lines - 1);
                let vcol = self.windows[win_idx].cursor.desired_col;
                self.buffers[buf_idx].pos_from_visual_col(target_line, vcol, ts, true)
            }
            _ => cur,
        };

        self.windows[win_idx].cursor.pos = next;
        if !matches!(
            key.code,
            KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown
        ) {
            self.windows[win_idx].cursor.desired_col = self.buffers[buf_idx].visual_col(next, ts);
        }

        if let Some(a) = anchor {
            if a != next {
                self.standard_selection = Some(Selection::new(a, next, SelectionKind::Char));
            } else {
                self.standard_selection = None;
            }
        }
        self.ensure_active_cursor_visible();
    }
}

fn normalize_line_endings(text: &str) -> Cow<'_, str> {
    if !text.contains('\r') {
        return Cow::Borrowed(text);
    }
    Cow::Owned(text.replace("\r\n", "\n").replace('\r', "\n"))
}

fn selection_to_half_open_range(buffer: &Buffer, sel: Selection) -> Range {
    let norm = sel.normalized_range();
    match sel.kind {
        SelectionKind::Line => {
            let last_line = norm.end.line.min(buffer.len_lines().saturating_sub(1));
            let end_col = buffer.line_grapheme_len(last_line);
            Range::new(
                Position::new(norm.start.line, 0),
                Position::new(last_line, end_col),
            )
        }
        SelectionKind::Char | SelectionKind::Block => {
            let end_line = norm.end.line.min(buffer.len_lines().saturating_sub(1));
            let line_len = buffer.line_grapheme_len(end_line);
            let end_col = (norm.end.col_grapheme + 1).min(line_len);
            Range::new(norm.start, Position::new(end_line, end_col))
        }
    }
}

fn position_after_insert(start: Position, text: &str) -> Position {
    let mut line = start.line;
    let mut col = start.col_grapheme;
    for (idx, part) in text.split('\n').enumerate() {
        if idx == 0 {
            col += grapheme_count(part);
        } else {
            line += 1;
            col = grapheme_count(part);
        }
    }
    Position::new(line, col)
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

fn is_project_config_file(path: &Path) -> bool {
    let is_config_toml = path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("config.toml"));
    let parent_is_vimrs = path
        .parent()
        .and_then(Path::file_name)
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case(".vimrs"));
    is_config_toml && parent_is_vimrs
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

    #[test]
    fn gui_helper_apis_manage_buffers_theme_zoom_and_prompts() {
        let mut ed = Editor::new(Config::default());
        let first_id = ed.active_buffer().id();

        let second_id = ed.new_scratch_buffer();
        assert_ne!(second_id, first_id);
        assert_eq!(ed.buffers().len(), 2);
        assert_eq!(ed.active_buffer().id(), second_id);

        ed.focus_buffer(first_id);
        assert_eq!(ed.active_buffer().id(), first_id);

        assert!(ed.close_buffer(second_id, false));
        assert_eq!(ed.buffers().len(), 1);

        ed.set_theme(Theme::macos_light());
        assert_eq!(ed.theme().name, "macos-light");
        assert!(ed.theme().is_light());

        ed.set_font_size(18.0);
        assert!((ed.config().editor.font_size - 18.0).abs() < f32::EPSILON);
        ed.set_font_size(200.0);
        assert!((ed.config().editor.font_size - 36.0).abs() < f32::EPSILON);

        let before_wrap = ed.config().editor.wrap;
        ed.toggle_wrap();
        assert_ne!(ed.config().editor.wrap, before_wrap);

        ed.open_search_prompt();
        assert!(ed.cmdline().active);
        assert_eq!(ed.cmdline().prefix, '/');

        ed.open_command_prompt();
        assert!(ed.cmdline().active);
        assert_eq!(ed.cmdline().prefix, ':');
    }

    #[test]
    fn user_nvim_profile_supports_thai_langmap_hujk_leader_and_smartcase() {
        let mut cfg = Config::default();
        cfg.editor.ignorecase = true;
        cfg.editor.smartcase = true;
        cfg.editor.thai_langmap = true;
        cfg.editor.hujk_navigation = true;

        let mut ed = Editor::new(cfg);
        // Enter Insert via Thai Kedmanee `ร` (= 'i'), type real Thai + English lines.
        ed.handle_key(KeyEvent::char('ร')).expect("thai i");
        assert_eq!(ed.mode(), Mode::Insert);
        for ch in "alpha\nbeta\nAlpha".chars() {
            if ch == '\n' {
                ed.handle_key(KeyEvent::enter()).expect("enter");
            } else {
                ed.handle_key(KeyEvent::char(ch)).expect("char");
            }
        }
        ed.handle_key(KeyEvent::esc()).expect("esc");
        assert_eq!(ed.mode(), Mode::Normal);

        // `u` moves UP (from line 2 -> line 1), `0` goes to col 0, `k` moves RIGHT (col 0 -> col 1).
        assert_eq!(ed.active_window().cursor.pos.line, 2);
        ed.handle_key(KeyEvent::char('u')).expect("u=up");
        assert_eq!(ed.active_window().cursor.pos.line, 1);
        ed.handle_key(KeyEvent::char('0')).expect("col 0");
        ed.handle_key(KeyEvent::char('k')).expect("k=right");
        assert_eq!(ed.active_window().cursor.pos.col_grapheme, 1);

        // `<Space>sv` splits vertically and `<C-h>` moves focus left.
        ed.handle_key(KeyEvent::char(' ')).expect("leader");
        assert_eq!(ed.status().pending_keys, "<Space>");
        ed.handle_key(KeyEvent::char('s')).expect("leader s");
        ed.handle_key(KeyEvent::char('v')).expect("leader sv");
        assert_eq!(ed.windows().len(), 2);
        let right_win = ed.active_window_id();
        ed.handle_key(KeyEvent::ctrl('h'))
            .expect("ctrl-h focus left");
        assert_ne!(ed.active_window_id(), right_win);

        // Smartcase: lowercase `/alpha` matches both `alpha` and `Alpha`; `<CR>` jumps to next match!
        ed.handle_keys("gg/alpha<CR>").expect("search alpha");
        assert_eq!(ed.active_window().cursor.pos.line, 2);
        ed.handle_key(KeyEvent::enter())
            .expect("enter = next match");
        assert_eq!(ed.active_window().cursor.pos.line, 0);

        // `<C-a>` selects all lines in Visual Line mode.
        ed.handle_key(KeyEvent::ctrl('a'))
            .expect("ctrl-a select all");
        assert!(ed.visual_selection().is_some());
    }

    #[test]
    fn standard_coding_mode_handles_direct_typing_autopairs_comment_duplicate_and_undo() {
        let mut cfg = Config::default();
        cfg.editor.vim_mode = false;
        cfg.editor.auto_pairs = true;

        let mut ed = Editor::new(cfg);
        assert!(!ed.is_vim_mode());

        // Type directly without pressing `i`: `fn f(` -> `fn f()` with cursor inside.
        for ch in "fn f(".chars() {
            ed.handle_key(KeyEvent::char(ch)).expect("type");
        }
        assert_eq!(ed.active_buffer().text(), "fn f()");
        assert_eq!(ed.active_window().cursor.pos, Position::new(0, 5));

        // Typing closing `)` skips over existing `)` instead of duplicating.
        ed.handle_key(KeyEvent::char(')')).expect("skip )");
        assert_eq!(ed.active_buffer().text(), "fn f()");
        assert_eq!(ed.active_window().cursor.pos, Position::new(0, 6));

        // ` {` + Enter expands into a 3-line indented block.
        ed.handle_key(KeyEvent::char(' ')).expect("space");
        ed.handle_key(KeyEvent::char('{')).expect("open brace");
        ed.handle_key(KeyEvent::enter()).expect("smart enter");
        assert_eq!(ed.active_buffer().text(), "fn f() {\n    \n}");
        assert_eq!(ed.active_window().cursor.pos, Position::new(1, 4));

        // `Ctrl+/` comments line, `Ctrl+/` again uncomments it.
        ed.handle_key(KeyEvent::char('x')).expect("type x");
        ed.toggle_line_comment();
        assert_eq!(ed.active_buffer().line_text(1).unwrap(), "    // x");
        ed.toggle_line_comment();
        assert_eq!(ed.active_buffer().line_text(1).unwrap(), "    x");

        // `Ctrl+D` duplicates the line cleanly, `Ctrl+Z` undoes it.
        ed.handle_key(KeyEvent::ctrl('d')).expect("duplicate");
        assert_eq!(ed.active_buffer().len_lines(), 4);
        ed.handle_key(KeyEvent::ctrl('z')).expect("undo");
        assert_eq!(ed.active_buffer().len_lines(), 3);
    }

    #[test]
    fn html_auto_close_rename_and_emmet_work_end_to_end() {
        let dir = TempDir::new().expect("tempdir");
        let html_file = dir.path().join("index.html");
        std::fs::write(&html_file, "").expect("write empty html");

        let mut cfg = Config::default();
        cfg.editor.vim_mode = false;
        cfg.editor.auto_pairs = true;
        cfg.editor.auto_tag = true;

        let mut ed = Editor::new(cfg);
        ed.open_file(&html_file).expect("open html");
        assert_eq!(ed.active_language(), LanguageId::Html);

        // Auto-close `<div>` -> `<div></div>` with cursor between tags.
        for ch in "<div>".chars() {
            ed.handle_key(KeyEvent::char(ch)).expect("type div");
        }
        assert_eq!(ed.active_buffer().text(), "<div></div>");
        assert_eq!(ed.active_window().cursor.pos, Position::new(0, 5));

        // Smart Enter inside `<div>|</div>` expands to 3-line indented block.
        ed.handle_key(KeyEvent::enter()).expect("tag enter");
        assert_eq!(ed.active_buffer().text(), "<div>\n    \n</div>");

        // Auto-rename opening tag `<div` -> `<divx` updates closing `</div>` -> `</divx>`.
        ed.set_cursor_in_window(ed.active_window_id(), Position::new(0, 4));
        ed.handle_key(KeyEvent::char('x')).expect("rename tag");
        assert_eq!(ed.active_buffer().line_text(0).unwrap(), "<divx>");
        assert_eq!(ed.active_buffer().line_text(2).unwrap(), "</divx>");
    }

    #[test]
    fn selected_text_replace_range_and_insert_below_line_are_atomic_and_undoable() {
        let mut ed = Editor::with_text("fn add(a: i32, b: i32) -> i32 {\n    a - b\n}");
        assert!(ed.selected_text_and_range().is_none());

        // Select line 1 (`    a - b`) in Vim Visual Line mode (`jV`).
        ed.handle_keys("jV").expect("visual line select");
        let (selected, range) = ed
            .selected_text_and_range()
            .expect("visual selection returned");
        assert_eq!(selected, "    a - b");

        // Replace selected range atomically and verify single `undo_active` restores original.
        ed.replace_range(range, "    a + b").expect("replace range");
        assert_eq!(
            ed.active_buffer().text(),
            "fn add(a: i32, b: i32) -> i32 {\n    a + b\n}"
        );
        assert_eq!(ed.mode(), Mode::Normal);

        ed.undo_active();
        assert_eq!(
            ed.active_buffer().text(),
            "fn add(a: i32, b: i32) -> i32 {\n    a - b\n}"
        );

        // Insert a test block below the final line and undo cleanly in one step.
        ed.insert_below_line(2, "// inserted by AI\nfn test_add() {}")
            .expect("insert below line");
        assert_eq!(
            ed.active_buffer().text(),
            "fn add(a: i32, b: i32) -> i32 {\n    a - b\n}\n// inserted by AI\nfn test_add() {}"
        );
        ed.undo_active();
        assert_eq!(
            ed.active_buffer().text(),
            "fn add(a: i32, b: i32) -> i32 {\n    a - b\n}"
        );
    }

    #[test]
    fn ex_assist_emits_ui_panel_request() {
        let mut ed = Editor::with_text("let x = 1;\n");
        ed.handle_keys(":Assist<CR>").expect("run :Assist");
        assert_eq!(ed.take_ui_request(), UiPanelRequest::OpenCodeAssist);
        assert_eq!(ed.take_ui_request(), UiPanelRequest::None);
    }

    #[test]
    fn code_completions_offer_symbols_in_insert_mode_and_apply_cleanly() {
        let mut ed = Editor::with_text("fn alphabet() {}\nfn beta() {}\n");
        ed.handle_keys("Goalp")
            .expect("enter insert and type prefix");
        assert!(matches!(ed.mode(), Mode::Insert));
        let items = ed.code_completions();
        let alphabet = items
            .iter()
            .find(|i| i.label == "alphabet")
            .expect("alphabet function suggestion");
        assert_eq!(alphabet.insert_text, "alphabet()");
        ed.apply_completion(alphabet);
        assert!(ed.active_buffer().text().ends_with("alphabet()"));
    }

    #[test]
    fn code_completions_respect_autocomplete_and_mode_toggles() {
        let mut ed = Editor::with_text("fn alphabet() {}\n");
        let normal = ed.code_completions();
        assert!(normal.is_empty(), "no popup outside insert mode");

        ed.handle_keys("Goalp").expect("type prefix");
        assert!(!ed.code_completions().is_empty());

        ed.handle_keys("<Esc>:set noac<CR>")
            .expect("disable autocomplete");
        ed.handle_keys("iop").expect("re-enter insert");
        assert!(ed.code_completions().is_empty());
        assert!(ed.handle_keys(":set ac?<CR>").is_ok());
    }

    #[test]
    fn copy_text_to_clipboard_round_trips_through_clipboard() {
        let mut ed = Editor::with_text("");
        ed.copy_text_to_clipboard("fn hello() {}");
        assert_eq!(
            ed.take_clipboard_sync().as_deref(),
            Some("fn hello() {}")
        );
        assert_eq!(ed.take_clipboard_sync(), None);
        ed.paste_clipboard();
        assert_eq!(ed.active_buffer().text(), "fn hello() {}");
    }

    #[test]
    fn vim_mode_ctrl_c_ctrl_x_ctrl_v_and_cmdline_paste_work_atomically() {
        let mut ed = Editor::with_text("alpha beta gamma\n");
        // Visual select "alpha" and press Ctrl+C -> copies and exits Visual mode.
        ed.handle_keys("vllll").expect("visual select");
        ed.handle_key(KeyEvent::ctrl('c')).expect("ctrl+c");
        assert_eq!(ed.mode(), Mode::Normal);
        assert_eq!(ed.take_clipboard_sync().as_deref(), Some("alpha"));

        // Visual select "alpha" and paste directly -> replaces atomically in 1 transaction.
        ed.handle_keys("0vllll").expect("visual select alpha");
        ed.paste_text("สวัสดี\r\nโลก");
        assert_eq!(ed.mode(), Mode::Normal);
        assert_eq!(ed.active_buffer().text(), "สวัสดี\nโลก beta gamma\n");

        // Single undo restores the entire buffer prior to paste.
        ed.undo_active();
        assert_eq!(ed.active_buffer().text(), "alpha beta gamma\n");

        // Visual cut with Ctrl+X deletes selection and syncs clipboard.
        ed.handle_keys("0vllll").expect("visual select alpha");
        ed.handle_key(KeyEvent::ctrl('x')).expect("ctrl+x");
        assert_eq!(ed.mode(), Mode::Normal);
        assert_eq!(ed.take_clipboard_sync().as_deref(), Some("alpha"));
        assert_eq!(ed.active_buffer().text(), " beta gamma\n");

        // Command line paste & copy (`/` search).
        ed.open_search_prompt();
        ed.paste_into_cmdline("beta\nignored_second_line");
        assert_eq!(ed.cmdline().text, "beta");
        ed.handle_key(KeyEvent::ctrl('c')).expect("copy cmdline");
        assert_eq!(ed.take_clipboard_sync().as_deref(), Some("beta"));
    }

    #[test]
    fn standard_mode_ctrl_c_v_x_round_trip_and_single_undo() {
        let mut cfg = Config::default();
        cfg.editor.vim_mode = false;
        cfg.editor.auto_pairs = true;
        let mut ed = Editor::from_config_and_buffer(cfg, Buffer::from_text(BufferId(1), "hello world\n"));

        // Select all -> Ctrl+C -> syncs clipboard.
        ed.handle_key(KeyEvent::ctrl('a')).expect("ctrl+a");
        ed.handle_key(KeyEvent::ctrl('c')).expect("ctrl+c");
        assert_eq!(ed.take_clipboard_sync().as_deref(), Some("hello world\n"));

        // Paste text containing brackets/quotes directly -> NOT mangled by auto_pairs.
        ed.paste_text("if (x) { \"ok\" }");
        assert_eq!(ed.active_buffer().text(), "if (x) { \"ok\" }");

        // Single Ctrl+Z restores original buffer.
        ed.handle_key(KeyEvent::ctrl('z')).expect("ctrl+z");
        assert_eq!(ed.active_buffer().text(), "hello world\n");
    }

    #[test]
    fn close_window_and_close_other_windows_manage_vertical_splits_without_quitting() {
        let mut ed = Editor::with_text("pane test\n");
        let w1 = ed.active_window_id();

        // Refuses to close the last remaining window and never sets should_quit.
        assert!(!ed.close_window(w1));
        assert!(!ed.close_active_pane());
        assert!(!ed.should_quit());
        assert_eq!(ed.windows().len(), 1);

        // Split vertically twice -> 3 panes (w1, w2, w3; active = w3).
        ed.split_vertical();
        let w2 = ed.active_window_id();
        ed.split_vertical();
        let w3 = ed.active_window_id();
        assert_eq!(ed.windows().len(), 3);
        assert_ne!(w1, w2);
        assert_ne!(w2, w3);

        // Closing an inactive pane (w1) removes w1 while keeping active window w3 focused.
        assert!(ed.close_window(w1));
        assert_eq!(ed.windows().len(), 2);
        assert_eq!(ed.active_window_id(), w3);
        assert!(!ed.should_quit());

        // Closing the active pane (w3) transfers focus cleanly to remaining pane (w2).
        assert!(ed.close_active_pane());
        assert_eq!(ed.windows().len(), 1);
        assert_eq!(ed.active_window_id(), w2);
        assert!(!ed.should_quit());

        // Splitting again and calling close_other_windows collapses back to the active pane.
        ed.split_vertical();
        ed.split_vertical();
        let keep = ed.active_window_id();
        assert_eq!(ed.close_other_windows(), 2);
        assert_eq!(ed.windows().len(), 1);
        assert_eq!(ed.active_window_id(), keep);
        assert!(!ed.should_quit());
    }
}
