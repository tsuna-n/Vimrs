//! Non-blocking filesystem watcher backed by `notify` for detecting external edits.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use tokio::sync::mpsc::{self, Receiver};

const WATCHER_EVENT_CAP: usize = 64;
const SELF_WRITE_FENCE_TTL: Duration = Duration::from_secs(2);

#[derive(Clone, Debug)]
struct WatchedFileEntry {
    /// Original registered path returned to callers.
    original: PathBuf,
    /// Canonicalized parent directory watched on behalf of this file.
    parent_dir: PathBuf,
}

/// Watches open file paths and yields changed paths for the UI frame loop to poll over a
/// strictly bounded `tokio::sync::mpsc` channel, with a self-write fence to avoid wiping undo
/// history on internal atomic saves.
///
/// Internally watches the parent directory of each registered file non-recursively so atomic
/// save-via-rename workflows (e.g. Vim/Neovim/Vimrs writing a temp file and renaming over the
/// target) continue firing across inode replacements.
pub struct FileWatcher {
    watcher: RecommendedWatcher,
    rx: Receiver<PathBuf>,
    watched_dirs: HashSet<PathBuf>,
    /// Maps canonicalized (or normalized) file path -> registered original file path + parent dir.
    watched_files: HashMap<PathBuf, WatchedFileEntry>,
    /// Directories explicitly watched via `watch(dir)` where any modified child should be reported.
    direct_dirs: HashSet<PathBuf>,
    /// Paths written internally by Vimrs recently; external events inside `SELF_WRITE_FENCE_TTL`
    /// are suppressed so saving does not trigger self-reload.
    self_write_fence: HashMap<PathBuf, Instant>,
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
        let (tx, rx) = mpsc::channel(WATCHER_EVENT_CAP);
        let watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            let Ok(event) = res else {
                return;
            };
            if !is_relevant_event_kind(event.kind) {
                return;
            }
            let mut sent_any = false;
            for path in event.paths {
                if tx.try_send(path).is_ok() {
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
            self_write_fence: HashMap::new(),
        })
    }

    /// Suppresses watcher reload notifications for `path` caused by Vimrs's own atomic saves
    /// for a short grace window (`SELF_WRITE_FENCE_TTL`), preserving undo history and marks.
    pub fn mark_internal_write(&mut self, path: &Path) {
        let now = Instant::now();
        self.self_write_fence
            .retain(|_, ts| now.saturating_duration_since(*ts) <= SELF_WRITE_FENCE_TTL);
        self.self_write_fence.insert(path.to_path_buf(), now);
        let canon = canonical_or_normalized(path);
        self.self_write_fence.insert(canon, now);
    }

    /// Prunes watched file registrations that are no longer open in any editor buffer, and
    /// unwatches any orphaned parent directories that no longer host any watched files or
    /// explicitly watched directories.
    pub fn prune_to_open_paths(&mut self, open_paths: &[PathBuf]) {
        self.watched_files
            .retain(|_canon, entry| open_paths.iter().any(|p| p == &entry.original));

        if self.watched_dirs.is_empty() {
            return;
        }

        let mut active_dirs: HashSet<PathBuf> = self.direct_dirs.iter().cloned().collect();
        for entry in self.watched_files.values() {
            active_dirs.insert(entry.parent_dir.clone());
        }

        let orphaned: Vec<PathBuf> = self
            .watched_dirs
            .iter()
            .filter(|dir| !active_dirs.contains(*dir))
            .cloned()
            .collect();

        for dir in orphaned {
            if let Err(err) = self.watcher.unwatch(&dir) {
                tracing::debug!(
                    dir = %dir.display(),
                    error = %err,
                    "failed to unwatch orphaned parent directory"
                );
            }
            self.watched_dirs.remove(&dir);
        }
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
            if !self.watched_dirs.contains(&canonical_dir) {
                self.watcher
                    .watch(&canonical_dir, RecursiveMode::NonRecursive)
                    .with_context(|| {
                        format!("failed to watch directory {}", canonical_dir.display())
                    })?;
                self.watched_dirs.insert(canonical_dir.clone());
            }
            self.direct_dirs.insert(canonical_dir);
            return Ok(());
        }

        let parent = parent_dir_for_file(path);
        let canonical_parent = canonical_or_normalized(&parent);
        if !self.watched_dirs.contains(&canonical_parent) {
            self.watcher
                .watch(&canonical_parent, RecursiveMode::NonRecursive)
                .with_context(|| {
                    format!(
                        "failed to watch parent directory {}",
                        canonical_parent.display()
                    )
                })?;
            self.watched_dirs.insert(canonical_parent.clone());
        }

        let canonical_file = canonical_or_normalized(path);
        self.watched_files.insert(
            canonical_file,
            WatchedFileEntry {
                original: path.to_path_buf(),
                parent_dir: canonical_parent,
            },
        );

        Ok(())
    }

    /// Drains all file paths modified externally since the previous poll, deduplicated in
    /// arrival order without blocking and skipping internal self-writes.
    #[must_use]
    pub fn drain_changed_paths(&mut self) -> Vec<PathBuf> {
        let now = Instant::now();
        self.self_write_fence
            .retain(|_, ts| now.saturating_duration_since(*ts) <= SELF_WRITE_FENCE_TTL);

        let mut seen = HashSet::new();
        let mut changed = Vec::new();

        while let Ok(raw_path) = self.rx.try_recv() {
            if let Some(resolved) = self.match_watched_path(&raw_path) {
                if self.is_self_write_suppressed(&resolved, &raw_path, now) {
                    continue;
                }
                if seen.insert(resolved.clone()) {
                    changed.push(resolved);
                }
            }
        }

        changed
    }

    fn is_self_write_suppressed(&self, resolved: &Path, raw: &Path, now: Instant) -> bool {
        self.self_write_fence
            .get(resolved)
            .or_else(|| self.self_write_fence.get(raw))
            .is_some_and(|ts| now.saturating_duration_since(*ts) <= SELF_WRITE_FENCE_TTL)
    }

    fn match_watched_path(&self, raw_path: &Path) -> Option<PathBuf> {
        // Direct match against registered file key.
        if let Some(entry) = self.watched_files.get(raw_path) {
            return Some(entry.original.clone());
        }
        // Canonicalized match (handles symlinks / relative vs absolute paths / removed files).
        let canonical = canonical_or_normalized(raw_path);
        if let Some(entry) = self.watched_files.get(&canonical) {
            return Some(entry.original.clone());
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
        EventKind::Modify(_)
            | EventKind::Create(_)
            | EventKind::Remove(_)
            | EventKind::Any
            | EventKind::Other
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

    #[test]
    fn emits_deletion_events_without_crashing_on_removed_paths() {
        let dir = TestTempDir::new("remove");
        let file = dir.path.join("deleted.rs");
        std::fs::write(&file, "pub fn doomed() {}").expect("write file");

        let mut watcher = FileWatcher::new().expect("create watcher");
        watcher.watch(&file).expect("watch file");
        let _ = watcher.drain_changed_paths();

        std::fs::remove_file(&file).expect("remove file");

        let changed = wait_for_change(&mut watcher, &file);
        assert!(
            changed.iter().any(|p| p == &file),
            "expected deleted file {file:?} in changed paths, got {changed:?}"
        );
        assert!(!file.exists());
        assert!(is_relevant_event_kind(EventKind::Remove(
            notify::event::RemoveKind::File
        )));
    }

    #[test]
    fn prune_to_open_paths_unwatches_orphaned_parent_directories() {
        let dir_a = TestTempDir::new("prune_a");
        let dir_b = TestTempDir::new("prune_b");
        let file_a1 = dir_a.path.join("one.rs");
        let file_a2 = dir_a.path.join("two.rs");
        let file_b1 = dir_b.path.join("three.rs");
        std::fs::write(&file_a1, "fn one() {}").expect("write a1");
        std::fs::write(&file_a2, "fn two() {}").expect("write a2");
        std::fs::write(&file_b1, "fn three() {}").expect("write b1");

        let mut watcher = FileWatcher::new().expect("create watcher");
        watcher.watch(&file_a1).expect("watch a1");
        watcher.watch(&file_a2).expect("watch a2");
        watcher.watch(&file_b1).expect("watch b1");
        assert_eq!(watcher.watched_files.len(), 3);
        assert_eq!(watcher.watched_dirs.len(), 2);

        // Closing one file in dir_a keeps dir_a watched because file_a2 is still open.
        watcher.prune_to_open_paths(&[file_a2.clone(), file_b1.clone()]);
        assert_eq!(watcher.watched_files.len(), 2);
        assert_eq!(watcher.watched_dirs.len(), 2);

        // Closing file_a2 orphans dir_a -> dir_a must be unwatched while dir_b remains.
        watcher.prune_to_open_paths(std::slice::from_ref(&file_b1));
        assert_eq!(watcher.watched_files.len(), 1);
        assert_eq!(watcher.watched_dirs.len(), 1);

        // Closing all files unwatches dir_b as well.
        watcher.prune_to_open_paths(&[]);
        assert!(watcher.watched_files.is_empty());
        assert!(watcher.watched_dirs.is_empty());

        // Explicitly watched direct_dirs stay watched even when no individual files are open.
        watcher.watch(&dir_a.path).expect("watch dir_a directly");
        assert_eq!(watcher.watched_dirs.len(), 1);
        watcher.prune_to_open_paths(&[]);
        assert_eq!(watcher.watched_dirs.len(), 1);
    }
}
