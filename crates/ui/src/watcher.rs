//! Non-blocking filesystem watcher backed by `notify` for detecting external edits.

use std::path::{Path, PathBuf};

use anyhow::Result;

/// Watches open file paths and yields changed paths for the UI frame loop to poll.
pub struct FileWatcher {
    _marker: (),
}

impl std::fmt::Debug for FileWatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileWatcher").finish()
    }
}

impl FileWatcher {
    /// Creates a new background [`FileWatcher`].
    ///
    /// # Errors
    ///
    /// Returns an error if the OS filesystem watcher cannot be initialized.
    pub fn new() -> Result<Self> {
        todo!("Phase 1 (UI): implement FileWatcher::new")
    }

    /// Starts watching `path` for external modifications.
    ///
    /// # Errors
    ///
    /// Returns an error if the path cannot be watched.
    pub fn watch(&mut self, path: &Path) -> Result<()> {
        let _ = (self, path);
        todo!("Phase 1 (UI): implement FileWatcher::watch")
    }

    /// Drains all file paths modified externally since the previous poll.
    #[must_use]
    pub fn drain_changed_paths(&mut self) -> Vec<PathBuf> {
        let _ = self;
        todo!("Phase 1 (UI): implement FileWatcher::drain_changed_paths")
    }
}
