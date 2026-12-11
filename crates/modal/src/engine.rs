//! Modal input state machine, motion/text-object resolver, and action executor.

use vimrs_core::{Buffer, Cursor, Position, Range, Selection};

use crate::action::{
    Action, CommandLineEvent, Motion, MotionResult, ScrollAction, SearchRequest, TextObject,
    TextObjectScope, ViewportContext, WindowAction,
};
use crate::key::KeyEvent;
use crate::mode::Mode;
use crate::register::{Register, RegisterBank};
use crate::ModalError;

/// Side effect returned by [`ModalEngine::execute_action`] for the host `Editor` to handle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModalOutcome {
    /// Action completed purely inside the buffer/cursor/modal engine.
    Handled,
    /// Action produced no visible change.
    Noop,
    /// Host should scroll the active window viewport.
    Scroll(ScrollAction),
    /// Host should perform a window focus/split/close command.
    Window(WindowAction),
    /// Host should update command-line / incremental search state.
    CommandLine(CommandLineEvent),
    /// Host should execute a search navigation request.
    Search(SearchRequest),
    /// Host should write text to the OS system clipboard (for `"+` yank/delete).
    ClipboardWrite(String),
    /// Host should display an informational status message.
    StatusMessage(String),
}

/// Stateful modal parser and action executor.
///
/// Tracks the current [`Mode`], pending count/register/operator prefix keys, last inline
/// character search (`;` / `,`), visual anchor, [`RegisterBank`], and dot-repeat (`.`) buffer.
#[derive(Clone, Debug, Default)]
pub struct ModalEngine {
    mode: Mode,
    pending_keys: String,
    registers: RegisterBank,
    visual_anchor: Option<Position>,
}

impl ModalEngine {
    /// Creates a new [`ModalEngine`] initialized in [`Mode::Normal`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the active editing [`Mode`].
    #[must_use]
    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// Explicitly sets the active editing [`Mode`] (e.g. when returning from command-line submit).
    pub fn set_mode(&mut self, mode: Mode) {
        self.mode = mode;
        if !matches!(mode, Mode::Visual(_)) {
            self.visual_anchor = None;
        }
    }

    /// Returns pending unconsumed prefix keys (e.g. `"d2"`, `"\"a"`) for statusline display.
    #[must_use]
    pub fn pending_keys(&self) -> &str {
        &self.pending_keys
    }

    /// Returns a shared reference to the [`RegisterBank`].
    #[must_use]
    pub fn registers(&self) -> &RegisterBank {
        &self.registers
    }

    /// Returns a mutable reference to the [`RegisterBank`].
    #[must_use]
    pub fn registers_mut(&mut self) -> &mut RegisterBank {
        &mut self.registers
    }

    /// Returns the active visual anchor position if in a Visual mode.
    #[must_use]
    pub fn visual_anchor(&self) -> Option<Position> {
        self.visual_anchor
    }

    /// Builds a [`Selection`] from the current Visual mode and `cursor`, if in Visual mode.
    #[must_use]
    pub fn visual_selection(&self, cursor: Position) -> Option<Selection> {
        let _ = (self, cursor);
        todo!("Phase 1 (MODAL): implement ModalEngine::visual_selection")
    }

    /// Feeds a single [`KeyEvent`] into the modal state machine and returns zero or more [`Action`]s.
    pub fn feed_key(&mut self, key: KeyEvent) -> Vec<Action> {
        let _ = (self, key);
        todo!("Phase 1 (MODAL): implement ModalEngine::feed_key")
    }

    /// Resolves `motion` repeated `count` times from `cursor` within `buffer` and `viewport`.
    #[must_use]
    pub fn resolve_motion(
        &self,
        buffer: &Buffer,
        cursor: Cursor,
        motion: Motion,
        count: usize,
        viewport: ViewportContext,
    ) -> MotionResult {
        let _ = (self, buffer, cursor, motion, count, viewport);
        todo!("Phase 1 (MODAL): implement ModalEngine::resolve_motion")
    }

    /// Resolves a text object (`iw`, `aw`, `i"`, `a"`, `i(`, `a(`, `i{`, `a{`, `i[`, `a[`, `ip`, `ap`)
    /// around `pos`, returning a half-open grapheme [`Range`] if found.
    #[must_use]
    pub fn resolve_text_object(
        &self,
        buffer: &Buffer,
        pos: Position,
        scope: TextObjectScope,
        object: TextObject,
        count: usize,
    ) -> Option<Range> {
        let _ = (self, buffer, pos, scope, object, count);
        todo!("Phase 1 (MODAL): implement ModalEngine::resolve_text_object")
    }

    /// Executes a parsed [`Action`] against `buffer` and `cursor`, applying buffer edits as
    /// atomic [`vimrs_core::Transaction`]s and recording dot-repeat history.
    ///
    /// If an action reads from [`Register::SystemClipboard`], the caller should refresh
    /// [`RegisterBank::set_clipboard_cache`] prior to invoking `execute_action`.
    ///
    /// # Errors
    ///
    /// Returns [`ModalError`] if a mark is unset or a buffer transaction fails.
    pub fn execute_action(
        &mut self,
        buffer: &mut Buffer,
        cursor: &mut Cursor,
        action: &Action,
        viewport: ViewportContext,
    ) -> Result<ModalOutcome, ModalError> {
        let _ = (self, buffer, cursor, action, viewport);
        todo!("Phase 1 (MODAL): implement ModalEngine::execute_action")
    }

    /// Convenience helper for table-driven tests: feeds a Neovim key sequence string
    /// and executes every emitted buffer action on `buffer` and `cursor`.
    ///
    /// # Errors
    ///
    /// Returns [`ModalError`] if key sequence parsing or action execution fails.
    pub fn run_key_sequence(
        &mut self,
        buffer: &mut Buffer,
        cursor: &mut Cursor,
        keys: &str,
        viewport: ViewportContext,
    ) -> Result<Vec<ModalOutcome>, ModalError> {
        let _ = (self, buffer, cursor, keys, viewport);
        todo!("Phase 1 (MODAL): implement ModalEngine::run_key_sequence")
    }

    /// Returns `true` if the action will read from [`Register::SystemClipboard`].
    #[must_use]
    pub fn action_reads_clipboard(action: &Action) -> bool {
        matches!(
            action,
            Action::Put {
                register: Register::SystemClipboard,
                ..
            }
        )
    }
}
