//! OS clipboard backend backed by `arboard` for the `"+` system clipboard register.

use vimrs::Clipboard;

/// System clipboard implementation using `arboard::Clipboard`.
#[derive(Default)]
pub struct SystemClipboard {
    inner: Option<arboard::Clipboard>,
}

impl std::fmt::Debug for SystemClipboard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SystemClipboard")
            .field("initialized", &self.inner.is_some())
            .finish()
    }
}

impl SystemClipboard {
    /// Creates a new [`SystemClipboard`] (falling back gracefully if OS clipboard is unavailable).
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: arboard::Clipboard::new().ok(),
        }
    }
}

impl Clipboard for SystemClipboard {
    fn get_text(&mut self) -> Result<String, String> {
        let _ = self;
        todo!("Phase 1 (UI): implement SystemClipboard::get_text")
    }

    fn set_text(&mut self, text: &str) -> Result<(), String> {
        let _ = (self, text);
        todo!("Phase 1 (UI): implement SystemClipboard::set_text")
    }
}
