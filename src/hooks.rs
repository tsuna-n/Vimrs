//! Future extension hooks for plugins, Lua config, and LSP integration.
//!
//! Out of scope for MVP implementation; traits and event types are defined here so
//! future plugin and language-server subsystems plug into [`crate::Editor`] without
//! breaking core crate boundaries.

use std::path::PathBuf;

use vimrs_core::{BufferId, Position, Range};
use vimrs_modal::Mode;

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

/// Placeholder diagnostic structure for future LSP integration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LspDiagnostic {
    /// Buffer range of the diagnostic.
    pub range: Range,
    /// Diagnostic message text.
    pub message: String,
}

/// Extension hook interface for future LSP client integration.
pub trait LspHook: Send {
    /// Returns cached diagnostics for `buffer_id` (empty in MVP).
    fn diagnostics(&self, buffer_id: BufferId) -> &[LspDiagnostic];
}
