//! Headless-safe clipboard abstraction for the `"+` system clipboard register.

/// Platform-independent clipboard trait implemented by `arboard` in `ui` and
/// [`MemoryClipboard`] in headless tests.
pub trait Clipboard: Send + std::fmt::Debug {
    /// Reads plain UTF-8 text from the clipboard.
    ///
    /// # Errors
    ///
    /// Returns an error description if clipboard access fails.
    fn get_text(&mut self) -> Result<String, String>;

    /// Writes plain UTF-8 text to the clipboard.
    ///
    /// # Errors
    ///
    /// Returns an error description if clipboard access fails.
    fn set_text(&mut self, text: &str) -> Result<(), String>;
}

/// In-memory [`Clipboard`] implementation used by default in headless mode and tests.
#[derive(Clone, Debug, Default)]
pub struct MemoryClipboard {
    content: String,
}

impl MemoryClipboard {
    /// Creates an empty [`MemoryClipboard`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl Clipboard for MemoryClipboard {
    fn get_text(&mut self) -> Result<String, String> {
        Ok(self.content.clone())
    }

    fn set_text(&mut self, text: &str) -> Result<(), String> {
        self.content = text.to_owned();
        Ok(())
    }
}
