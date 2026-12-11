//! OS clipboard backend backed by `arboard` for the `"+` system clipboard register.

use vimrs::Clipboard;

/// System clipboard implementation using `arboard::Clipboard`.
///
/// Initialization and access are completely fallible so headless environments or platforms
/// without an active clipboard service never panic.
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

    /// Creates an explicitly disconnected [`SystemClipboard`] (never initializes `arboard`).
    #[cfg(test)]
    #[must_use]
    const fn unavailable() -> Self {
        Self { inner: None }
    }

    fn ensure_inner(&mut self) -> Option<&mut arboard::Clipboard> {
        if self.inner.is_none() {
            self.inner = arboard::Clipboard::new().ok();
        }
        self.inner.as_mut()
    }
}

impl Clipboard for SystemClipboard {
    fn get_text(&mut self) -> Result<String, String> {
        let Some(clipboard) = self.ensure_inner() else {
            return Err(String::from("system clipboard unavailable"));
        };
        clipboard.get_text().map_err(|err| err.to_string())
    }

    fn set_text(&mut self, text: &str) -> Result<(), String> {
        let Some(clipboard) = self.ensure_inner() else {
            return Err(String::from("system clipboard unavailable"));
        };
        clipboard
            .set_text(text.to_owned())
            .map_err(|err| err.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_and_debug_never_panic() {
        let cb = SystemClipboard::new();
        let dbg = format!("{cb:?}");
        assert!(dbg.contains("SystemClipboard"));
    }

    #[test]
    fn default_and_unavailable_do_not_panic_on_access() {
        let mut cb = SystemClipboard::unavailable();
        // Either succeeds (if a desktop display server exists) or returns clean Err without panicking.
        let _ = cb.get_text();
        let _ = cb.set_text("vimrs-test");
    }
}
