//! Shared headless test helpers for [`vimrs::Editor`] integration tests.

use std::sync::{Arc, Mutex};

use vimrs::core::Position;
use vimrs::modal::KeyEvent;
use vimrs::{Clipboard, Editor, MemoryClipboard, WindowId};

/// Creates a headless [`Editor`] preloaded with `text` and default viewport `(24, 80)`.
pub fn editor_with(text: &str) -> Editor {
    Editor::with_text(text)
}

/// Sends a Neovim-style key sequence to `editor` via [`Editor::handle_keys`] and asserts success.
pub fn keys(editor: &mut Editor, seq: &str) {
    editor
        .handle_keys(seq)
        .unwrap_or_else(|err| panic!("handle_keys({seq:?}) failed: {err}"));
}

/// Sends a single [`KeyEvent`] to `editor` via [`Editor::handle_key`] and asserts success.
pub fn key(editor: &mut Editor, event: KeyEvent) {
    editor
        .handle_key(event)
        .unwrap_or_else(|err| panic!("handle_key({event:?}) failed: {err}"));
}

/// Returns the full text of the active buffer.
pub fn text(editor: &Editor) -> String {
    editor.active_buffer().text()
}

/// Returns the current cursor [`Position`] in the active window.
pub fn cursor(editor: &Editor) -> Position {
    editor.active_window().cursor.pos
}

/// Returns the cursor [`Position`] for a specific `window_id`.
pub fn cursor_of(editor: &Editor, window_id: WindowId) -> Position {
    editor
        .windows()
        .iter()
        .find(|w| w.id == window_id)
        .unwrap_or_else(|| panic!("window {window_id:?} not found"))
        .cursor
        .pos
}

/// Thread-safe handle wrapping [`MemoryClipboard`] so tests can inspect and pre-populate
/// the system clipboard (`"+`) from outside [`Editor`].
#[derive(Clone, Debug, Default)]
pub struct SharedClipboard {
    inner: Arc<Mutex<MemoryClipboard>>,
}

impl SharedClipboard {
    /// Creates an empty [`SharedClipboard`].
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(MemoryClipboard::new())),
        }
    }

    /// Reads the current clipboard text.
    pub fn read(&self) -> String {
        self.inner
            .lock()
            .expect("clipboard mutex poisoned")
            .get_text()
            .expect("MemoryClipboard::get_text cannot fail")
    }

    /// Writes `value` into the clipboard (simulating an external OS copy).
    pub fn write(&self, value: &str) {
        self.inner
            .lock()
            .expect("clipboard mutex poisoned")
            .set_text(value)
            .expect("MemoryClipboard::set_text cannot fail");
    }
}

impl Clipboard for SharedClipboard {
    fn get_text(&mut self) -> Result<String, String> {
        self.inner.lock().map_err(|err| err.to_string())?.get_text()
    }

    fn set_text(&mut self, text: &str) -> Result<(), String> {
        self.inner
            .lock()
            .map_err(|err| err.to_string())?
            .set_text(text)
    }
}
