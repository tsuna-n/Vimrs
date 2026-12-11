//! Non-blocking filesystem watcher backed by `notify` for detecting external edits.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};

use anyhow::{Context, Result};
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};

/// Watches open file paths and yields changed paths for the UI frame loop to poll.
///
/// Internally watches the parent directory of each registered file non-recursively so atomic
/// save-via-rename workflows (e.g. Vim/Neovim/Vimrs writing a temp file and renaming over the
/// target) continue firing across inode replacements.
pub struct FileWatcher {
    watcher: RecommendedWatcher,
    rx: Receiver<PathBuf>,
    watched_dirs: HashSet<PathBuf>,
    /// Maps canonicalized (or normalized) file path -> registered original file path.
    watched_files: HashMap<PathBuf, PathBuf>,
    /// Directories explicitly watched via `watch(dir)` where any modified child should be reported.
    direct_dirs: HashSet<PathBuf>,
}

impl std::fmt::Debug for FileWatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileWatcher")
            .field("watched_dirs", &self.watched_dirs.len())
            .field("watched_files", &self.watched_files.len())
            .finish()
    }
}

impl FileWatcher {
    /// Creates a new background [`FileWatcher`].
    ///
    /// # Errors
    ///
    /// Returns an error if the OS filesystem watcher cannot be initialized.
    pub fn new() -> Result<Self> {
        Self::create_inner(None)
    }

    /// Creates a new event-driven [`FileWatcher`] that invokes `on_event` whenever a relevant
    /// filesystem notification arrives (allowing the UI to wake only on actual changes instead of
    /// polling on a timer).
    ///
    /// # Errors
    ///
    /// Returns an error if the OS filesystem watcher cannot be initialized.
    pub fn with_wake<F>(on_event: F) -> Result<Self>
    where
        F: Fn() + Send + Sync + 'static,
    {
        Self::create_inner(Some(Box::new(on_event)))
    }

    fn create_inner(on_event: Option<Box<dyn Fn() + Send + Sync>>) -> Result<Self> {
        let (tx, rx) = mpsc::channel();
        let watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            let Ok(event) = res else {
                return;
            };
            if !is_relevant_event_kind(event.kind) {
                return;
            }
            let mut sent_any = false;
            for path in event.paths {
                if tx.send(path).is_ok() {
                    sent_any = true;
                }
            }
            if sent_any {
                if let Some(wake) = on_event.as_ref() {
                    wake();
                }
            }
        })
        .context("failed to initialize filesystem watcher")?;

        Ok(Self {
            watcher,
            rx,
            watched_dirs: HashSet::new(),
            watched_files: HashMap::new(),
            direct_dirs: HashSet::new(),
        })
    }

    /// Starts watching `path` for external modifications.
    ///
    /// Calling `watch` repeatedly with the same path is idempotent.
    ///
    /// # Errors
    ///
    /// Returns an error if the target directory cannot be watched.
    pub fn watch(&mut self, path: &Path) -> Result<()> {
        if path.is_dir() {
            let canonical_dir = canonical_or_normalized(path);
            if self.watched_dirs.insert(canonical_dir.clone()) {
                self.watcher
                    .watch(&canonical_dir, RecursiveMode::NonRecursive)
                    .with_context(|| {
                        format!("failed to watch directory {}", canonical_dir.display())
                    })?;
            }
            self.direct_dirs.insert(canonical_dir);
            return Ok(());
        }

        let canonical_file = canonical_or_normalized(path);
        self.watched_files
            .insert(canonical_file.clone(), path.to_path_buf());

        let parent = parent_dir_for_file(path);
        let canonical_parent = canonical_or_normalized(&parent);
        if self.watched_dirs.insert(canonical_parent.clone()) {
            self.watcher
                .watch(&canonical_parent, RecursiveMode::NonRecursive)
                .with_context(|| {
                    format!(
                        "failed to watch parent directory {}",
                        canonical_parent.display()
                    )
                })?;
        }

        Ok(())
    }

    /// Drains all file paths modified externally since the previous poll, deduplicated in
    /// arrival order without blocking.
    #[must_use]
    pub fn drain_changed_paths(&mut self) -> Vec<PathBuf> {
        let mut seen = HashSet::new();
        let mut changed = Vec::new();

        while let Ok(raw_path) = self.rx.try_recv() {
            if let Some(resolved) = self.match_watched_path(&raw_path) {
                if seen.insert(resolved.clone()) {
                    changed.push(resolved);
                }
            }
        }

        changed
    }

    fn match_watched_path(&self, raw_path: &Path) -> Option<PathBuf> {
        // Direct match against registered file key.
        if let Some(original) = self.watched_files.get(raw_path) {
            return Some(original.clone());
        }
        // Canonicalized match (handles symlinks / relative vs absolute paths).
        let canonical = canonical_or_normalized(raw_path);
        if let Some(original) = self.watched_files.get(&canonical) {
            return Some(original.clone());
        }
        // Check if parent directory was explicitly watched as a directory.
        let parent = canonical.parent().map(canonical_or_normalized);
        if let Some(parent_dir) = parent {
            if self.direct_dirs.contains(&parent_dir) {
                return Some(raw_path.to_path_buf());
            }
        }
        None
    }
}

fn is_relevant_event_kind(kind: EventKind) -> bool {
    matches!(
        kind,
        EventKind::Modify(_) | EventKind::Create(_) | EventKind::Any | EventKind::Other
    )
}

fn parent_dir_for_file(path: &Path) -> PathBuf {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

fn canonical_or_normalized(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    // If file does not exist yet, canonicalize its parent and join the filename.
    if let (Some(parent), Some(file_name)) = (path.parent(), path.file_name()) {
        let parent_dir = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        if let Ok(canon_parent) = std::fs::canonicalize(parent_dir) {
            return canon_parent.join(file_name);
        }
    }
    path.to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    struct TestTempDir {
        path: PathBuf,
    }

    impl TestTempDir {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "vimrs_ui_watcher_{label}_{}_{n}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("create temp test dir");
            Self { path: dir }
        }
    }

    impl Drop for TestTempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn wait_for_change(watcher: &mut FileWatcher, target: &Path) -> Vec<PathBuf> {
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            let paths = watcher.drain_changed_paths();
            if paths.iter().any(|p| p == target) {
                return paths;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        watcher.drain_changed_paths()
    }

    #[test]
    fn watches_external_writes_and_deduplicates_events() {
        let dir = TestTempDir::new("modify");
        let file = dir.path.join("sample.txt");
        let unrelated = dir.path.join("other.txt");
        std::fs::write(&file, "initial").expect("write initial");
        std::fs::write(&unrelated, "ignore").expect("write unrelated");

        let mut watcher = FileWatcher::new().expect("create watcher");
        watcher.watch(&file).expect("watch file");
        // Calling watch again is idempotent.
        watcher.watch(&file).expect("re-watch file");
        // Clear any initial noise.
        let _ = watcher.drain_changed_paths();

        // Trigger multiple rapid writes to watched file and one to unrelated file.
        std::fs::write(&unrelated, "still ignored").expect("write unrelated");
        std::fs::write(&file, "change 1").expect("write 1");
        std::fs::write(&file, "change 2").expect("write 2");

        let changed = wait_for_change(&mut watcher, &file);
        assert!(
            changed.iter().any(|p| p == &file),
            "expected {file:?} in changed paths, got {changed:?}"
        );
        assert!(
            !changed.iter().any(|p| p == &unrelated),
            "unrelated file should not be reported: {changed:?}"
        );
        // Deduplicated: `file` appears at most once in a single drain call.
        assert_eq!(changed.iter().filter(|p| *p == &file).count(), 1);

        // Subsequent non-blocking drain after quiet period returns empty.
        std::thread::sleep(Duration::from_millis(50));
        let _ = watcher.drain_changed_paths();
        assert!(watcher.drain_changed_paths().is_empty());
    }

    #[test]
    fn watches_atomic_rename_replacements() {
        let dir = TestTempDir::new("atomic");
        let file = dir.path.join("atomic.rs");
        let tmp = dir.path.join(".atomic.rs.tmp");
        std::fs::write(&file, "fn v1() {}").expect("write v1");

        let mut watcher = FileWatcher::new().expect("create watcher");
        watcher.watch(&file).expect("watch file");
        let _ = watcher.drain_changed_paths();

        // Atomic save simulation: write temp sibling and rename over target.
        std::fs::write(&tmp, "fn v2() {}").expect("write tmp");
        std::fs::rename(&tmp, &file).expect("atomic rename");

        let changed = wait_for_change(&mut watcher, &file);
        assert!(
            changed.iter().any(|p| p == &file),
            "expected atomic-renamed file {file:?}, got {changed:?}"
        );
    }
}
