//! Extension hooks for plugins, Lua config, and bounded LSP diagnostics.

use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};

use lru::LruCache;
use vimrs_core::{BufferId, Position, Range};
use vimrs_modal::Mode;

/// Maximum number of open/recent files retained in [`LspDiagnosticCache`].
pub const MAX_DIAGNOSTIC_FILES: usize = 128;

/// Maximum diagnostics stored per file inside [`LspDiagnosticCache`].
pub const MAX_DIAGNOSTICS_PER_FILE: usize = 256;

/// Maximum byte length retained for a single diagnostic message.
pub const MAX_DIAGNOSTIC_MESSAGE_BYTES: usize = 1024;

/// Lifecycle and editing events broadcast to registered [`EditorHook`]s.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditorEvent {
    /// A buffer was opened or created.
    BufferOpened {
        /// Opened buffer identifier.
        buffer_id: BufferId,
        /// Optional path on disk.
        path: Option<PathBuf>,
    },
    /// A buffer's contents changed.
    BufferChanged {
        /// Modified buffer identifier.
        buffer_id: BufferId,
        /// New monotonic buffer version.
        version: u64,
    },
    /// A buffer was saved to disk.
    BufferSaved {
        /// Saved buffer identifier.
        buffer_id: BufferId,
        /// Destination file path.
        path: PathBuf,
    },
    /// Active editing mode transitioned.
    ModeChanged {
        /// Previous editing mode.
        from: Mode,
        /// New editing mode.
        to: Mode,
    },
    /// Cursor moved within a buffer.
    CursorMoved {
        /// Buffer containing the cursor.
        buffer_id: BufferId,
        /// New cursor position.
        pos: Position,
    },
}

/// Extension hook interface for future plugins or scripting engines (e.g. Lua).
pub trait EditorHook: Send {
    /// Human-readable hook/plugin name.
    fn name(&self) -> &str;

    /// Invoked whenever an [`EditorEvent`] is emitted.
    fn on_event(&mut self, event: &EditorEvent);
}

/// Diagnostic item pushed by an attached LSP server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LspDiagnostic {
    /// Buffer range of the diagnostic.
    pub range: Range,
    /// Diagnostic message text (bounded to `MAX_DIAGNOSTIC_MESSAGE_BYTES`).
    pub message: String,
}

/// Extension hook interface for LSP diagnostic consumption.
pub trait LspHook: Send {
    /// Returns cached diagnostics for `buffer_id`.
    fn diagnostics(&self, buffer_id: BufferId) -> &[LspDiagnostic];
}

/// Bounded LRU diagnostic store backed by `lru::LruCache` so RAM stays flat over long
/// multi-repository editing sessions.
#[derive(Debug)]
pub struct LspDiagnosticCache {
    by_buffer: LruCache<BufferId, Vec<LspDiagnostic>>,
    by_path: LruCache<PathBuf, Vec<LspDiagnostic>>,
}

impl Default for LspDiagnosticCache {
    fn default() -> Self {
        Self::new(MAX_DIAGNOSTIC_FILES)
    }
}

impl LspDiagnosticCache {
    /// Creates an empty [`LspDiagnosticCache`] holding at most `max_files` files.
    #[must_use]
    pub fn new(max_files: usize) -> Self {
        let cap = NonZeroUsize::new(max_files.max(1)).unwrap_or(NonZeroUsize::MIN);
        Self {
            by_buffer: LruCache::new(cap),
            by_path: LruCache::new(cap),
        }
    }

    /// Stores bounded diagnostics for a buffer ID (truncating count & message lengths safely).
    pub fn set_for_buffer(&mut self, buffer_id: BufferId, mut items: Vec<LspDiagnostic>) {
        bound_diagnostics(&mut items);
        if items.is_empty() {
            self.by_buffer.pop(&buffer_id);
        } else {
            self.by_buffer.put(buffer_id, items);
        }
    }

    /// Stores bounded diagnostics keyed by canonical/source file path.
    pub fn set_for_path(&mut self, path: PathBuf, mut items: Vec<LspDiagnostic>) {
        bound_diagnostics(&mut items);
        if items.is_empty() {
            self.by_path.pop(&path);
        } else {
            self.by_path.put(path, items);
        }
    }

    /// Evicts diagnostics when a buffer is closed.
    pub fn remove_buffer(&mut self, buffer_id: BufferId, path: Option<&Path>) {
        self.by_buffer.pop(&buffer_id);
        if let Some(p) = path {
            self.by_path.pop(p);
        }
    }

    /// Looks up cached diagnostics by `path`, updating LRU recency.
    pub fn get_for_path(&mut self, path: &Path) -> Option<&[LspDiagnostic]> {
        self.by_path.get(path).map(Vec::as_slice)
    }

    /// Number of buffer entries currently retained.
    #[must_use]
    pub fn buffer_count(&self) -> usize {
        self.by_buffer.len()
    }

    /// Number of file-path entries currently retained.
    #[must_use]
    pub fn path_count(&self) -> usize {
        self.by_path.len()
    }
}

impl LspHook for LspDiagnosticCache {
    fn diagnostics(&self, buffer_id: BufferId) -> &[LspDiagnostic] {
        self.by_buffer.peek(&buffer_id).map_or(&[], Vec::as_slice)
    }
}

fn bound_diagnostics(items: &mut Vec<LspDiagnostic>) {
    if items.len() > MAX_DIAGNOSTICS_PER_FILE {
        items.truncate(MAX_DIAGNOSTICS_PER_FILE);
    }
    for diag in items {
        if diag.message.len() > MAX_DIAGNOSTIC_MESSAGE_BYTES {
            let mut end = MAX_DIAGNOSTIC_MESSAGE_BYTES;
            while end > 0 && !diag.message.is_char_boundary(end) {
                end -= 1;
            }
            diag.message.truncate(end);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lsp_diagnostic_cache_evicts_lru_and_caps_per_file() {
        let mut cache = LspDiagnosticCache::new(2);
        let mut many = Vec::new();
        for i in 0..400 {
            many.push(LspDiagnostic {
                range: Range::new(Position::new(i, 0), Position::new(i, 1)),
                message: "e".repeat(2048),
            });
        }
        cache.set_for_buffer(BufferId(1), many);
        assert_eq!(
            cache.diagnostics(BufferId(1)).len(),
            MAX_DIAGNOSTICS_PER_FILE
        );
        assert!(cache.diagnostics(BufferId(1))[0].message.len() <= MAX_DIAGNOSTIC_MESSAGE_BYTES);

        cache.set_for_buffer(
            BufferId(2),
            vec![LspDiagnostic {
                range: Range::lines(0, 1),
                message: "warn".into(),
            }],
        );
        cache.set_for_buffer(
            BufferId(3),
            vec![LspDiagnostic {
                range: Range::lines(0, 1),
                message: "err".into(),
            }],
        );
        assert_eq!(cache.buffer_count(), 2);
        assert!(cache.diagnostics(BufferId(1)).is_empty());
        assert_eq!(cache.diagnostics(BufferId(3)).len(), 1);
    }
}
