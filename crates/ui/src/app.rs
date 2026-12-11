//! Top-level `eframe::App` driving [`vimrs::Editor`].

use std::path::PathBuf;

use anyhow::Result;
use vimrs::Editor;

/// Native desktop GUI application state wrapping the headless [`Editor`].
pub struct VimrsApp {
    editor: Editor,
}

impl VimrsApp {
    /// Creates a new [`VimrsApp`] wrapping an already-initialized [`Editor`].
    #[must_use]
    pub const fn new(editor: Editor) -> Self {
        Self { editor }
    }

    /// Launches the native `eframe` desktop window and optionally opens initial `files`.
    ///
    /// # Errors
    ///
    /// Returns an error if window creation or event-loop startup fails.
    pub fn run(files: Vec<PathBuf>) -> Result<()> {
        let _ = files;
        todo!("Phase 1 (UI): implement VimrsApp::run")
    }

    /// Returns a shared reference to the underlying headless [`Editor`].
    #[must_use]
    pub const fn editor(&self) -> &Editor {
        &self.editor
    }
}

impl eframe::App for VimrsApp {
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        let _ = (self, ctx, frame);
        todo!("Phase 1 (UI): implement eframe::App::update for VimrsApp")
    }
}
