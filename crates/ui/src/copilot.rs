//! Lightweight native GitHub Copilot LSP client (`copilot-language-server --stdio`).
//!
//! Automatically discovers the user's installed `copilot-language-server` binary (including
//! Neovim's `~/.local/share/nvim/copilot.lua/lsp/...` store), reuses the existing
//! `~/.config/github-copilot/` authentication automatically, debounces inline completion
//! requests off the UI thread, and cleanly terminates the child process on disable or exit.

use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lru::LruCache;
use serde_json::{json, Value};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{mpsc, Notify};
use vimrs::config::{SecretRedactor, SecurityPolicy};
use vimrs::core::{Buffer, BufferId, IncrementalEdit, Position, Range};
use vimrs::syntax::LanguageId;
use vimrs::LspDiagnostic;

use crate::worker_pool::{UiWorkerPool, WorkerDispatcher};

/// Debounce delay after the last edit/cursor movement before syncing LSP changes and querying
/// Copilot inline completions (keeps CPU flat during fast typing).
const DEBOUNCE_DELAY: Duration = Duration::from_millis(100);
/// Hard document byte limit eligible for Copilot inline completions (checked before copying).
const MAX_COPILOT_BYTES: usize = 256 * 1024;
/// Bounded LRU capacity for documents synchronized with `copilot-language-server`.
const OPENED_DOCS_CAP: usize = 64;
/// Bounded LRU capacity for resolved canonical document paths on the worker thread.
const CANONICAL_PATH_CAP: usize = 128;
/// Bounded command channel capacity from UI thread to Copilot worker.
const WORKER_CMD_CAP: usize = 16;
/// Bounded event channel capacity from Copilot worker to UI thread.
const WORKER_EVT_CAP: usize = 64;
/// Maximum JSON-RPC LSP message frame size accepted from stdout (8 MiB).
const MAX_LSP_FRAME_BYTES: usize = 8 * 1024 * 1024;

/// High-level runtime status of the Copilot assistant shown in the status bar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CopilotStatus {
    /// Disabled by user (`copilot_enabled = false`).
    Off,
    /// Binary not installed on disk.
    Unavailable,
    /// Launching and handshaking with `copilot-language-server`.
    Starting,
    /// Authenticated and ready (`Some(username)` if reported).
    Ready(Option<String>),
    /// Currently fetching a suggestion for the active cursor.
    Thinking,
    /// Server reported not authorized (`:Copilot auth` needed in nvim/gh).
    NeedsAuth,
    /// Runtime error message.
    Error(String),
}

impl CopilotStatus {
    /// Short status bar pill text.
    #[must_use]
    pub fn badge_label(&self) -> &'static str {
        match self {
            Self::Off => "Copilot: Off",
            Self::Unavailable => "Copilot: N/A",
            Self::Starting => "Copilot...",
            Self::Ready(_) => "Copilot",
            Self::Thinking => "Thinking...",
            Self::NeedsAuth => "Copilot: Auth",
            Self::Error(_) => "Copilot: Err",
        }
    }
}

/// Active inline AI ghost-text suggestion anchored to a specific buffer version & cursor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopilotSuggestion {
    /// Target buffer identifier.
    pub buffer_id: BufferId,
    /// Buffer revision when this suggestion was requested.
    pub version: u64,
    /// Cursor position where the ghost text should be rendered and inserted.
    pub cursor: Position,
    /// Exact text to insert at `cursor` if accepted (`Tab` / `Alt+L`).
    pub insert_text: String,
    /// First-line inline preview rendered directly after the cursor.
    pub first_line_preview: String,
    /// Optional additional lines previewed gently below/after.
    pub extra_lines: usize,
}

impl CopilotSuggestion {
    /// Constructs a [`CopilotSuggestion`] from raw `insert_text`, computing line preview metadata.
    ///
    /// Returns `None` if `insert_text` is empty.
    #[must_use]
    pub fn from_insert_text(
        buffer_id: BufferId,
        version: u64,
        cursor: Position,
        insert_text: String,
    ) -> Option<Self> {
        if insert_text.is_empty() {
            return None;
        }
        let (first_line_preview, extra_lines) = compute_preview_metadata(&insert_text);
        Some(Self {
            buffer_id,
            version,
            cursor,
            insert_text,
            first_line_preview,
            extra_lines,
        })
    }

    /// Returns all lines of this suggestion for single-line or multi-line ghost-text rendering.
    #[must_use]
    pub fn ghost_preview_lines(&self) -> Vec<&str> {
        if self.insert_text.is_empty() {
            Vec::new()
        } else {
            self.insert_text.split('\n').collect()
        }
    }

    /// Consumes and returns the next word/token chunk from this suggestion, updating the
    /// remaining preview text, cursor anchor, and expected buffer version.
    ///
    /// Returns `None` when no text remains.
    pub fn take_next_word(&mut self) -> Option<String> {
        let (chunk, remainder) = next_word_chunk(&self.insert_text)?;
        let accepted = chunk.to_owned();
        let remaining = remainder.to_owned();

        // Advance anchor cursor across any accepted graphemes / newlines.
        let normalized = accepted.replace("\r\n", "\n").replace('\r', "\n");
        let mut line = self.cursor.line;
        let mut col = self.cursor.col_grapheme;
        for part in normalized.split_inclusive('\n') {
            if let Some(before_nl) = part.strip_suffix('\n') {
                let _ = before_nl;
                line = line.saturating_add(1);
                col = 0;
            } else {
                col = col.saturating_add(part.chars().count());
            }
        }
        self.cursor = Position::new(line, col);
        self.version = self.version.saturating_add(1);
        self.insert_text = remaining;
        let (first, extra) = compute_preview_metadata(&self.insert_text);
        self.first_line_preview = first;
        self.extra_lines = extra;

        Some(accepted)
    }
}

/// Splits `text` into `(accepted_next_word_chunk, remaining_text)` for partial inline accept
/// (`Alt+→`).
///
/// Consumes leading horizontal spaces (or a single leading newline plus indentation) together with
/// the next contiguous identifier or punctuation token so every partial accept visibly advances.
#[must_use]
pub fn next_word_chunk(text: &str) -> Option<(&str, &str)> {
    if text.is_empty() {
        return None;
    }

    let mut idx = 0usize;
    let bytes = text.as_bytes();

    // Handle a single leading newline (CRLF or LF) plus following horizontal indentation.
    if text.starts_with("\r\n") {
        idx = 2;
        while idx < bytes.len() && matches!(bytes[idx], b' ' | b'\t') {
            idx += 1;
        }
        if idx >= bytes.len() || matches!(bytes[idx], b'\n' | b'\r') {
            return Some(text.split_at(idx));
        }
    } else if text.starts_with('\n') {
        idx = 1;
        while idx < bytes.len() && matches!(bytes[idx], b' ' | b'\t') {
            idx += 1;
        }
        if idx >= bytes.len() || matches!(bytes[idx], b'\n' | b'\r') {
            return Some(text.split_at(idx));
        }
    } else {
        // Consume leading horizontal whitespace on the current line.
        while idx < bytes.len() && matches!(bytes[idx], b' ' | b'\t') {
            idx += 1;
        }
        if idx >= bytes.len() || matches!(bytes[idx], b'\n' | b'\r') {
            return Some(text.split_at(idx));
        }
    }

    let rest = &text[idx..];
    let first = rest.chars().next()?;
    let is_word_char = |c: char| c.is_alphanumeric() || c == '_';

    if is_word_char(first) {
        for ch in rest.chars() {
            if is_word_char(ch) {
                idx += ch.len_utf8();
            } else {
                break;
            }
        }
    } else {
        for ch in rest.chars() {
            if !is_word_char(ch) && !ch.is_whitespace() {
                idx += ch.len_utf8();
            } else {
                break;
            }
        }
    }

    Some(text.split_at(idx))
}

fn compute_preview_metadata(insert_text: &str) -> (String, usize) {
    if insert_text.is_empty() {
        return (String::new(), 0);
    }
    let mut parts = insert_text.split('\n');
    let first_line_preview = parts.next().unwrap_or("").to_owned();
    let extra_lines = parts.count();
    (first_line_preview, extra_lines)
}

#[derive(Debug)]
struct PendingDebounce {
    buffer_id: BufferId,
    version: u64,
    cursor: Position,
    path: Option<PathBuf>,
    lang_id: &'static str,
    tab_size: usize,
    insert_spaces: bool,
    ready_at: Instant,
}

#[derive(Debug)]
enum DocContentUpdate {
    Unchanged,
    Incremental { edits: Vec<IncrementalEdit> },
    Full { text: String },
}

#[derive(Debug)]
struct CompletionRequest {
    buffer_id: BufferId,
    version: u64,
    cursor: Position,
    cursor_utf16: usize,
    line_prefix: String,
    path: Option<PathBuf>,
    lang_id: &'static str,
    tab_size: usize,
    insert_spaces: bool,
    content: DocContentUpdate,
}

#[derive(Debug)]
enum ServerMsg {
    RequestCompletion(CompletionRequest),
    CloseBuffer {
        buffer_id: BufferId,
        path: Option<PathBuf>,
    },
    CancelActive,
    Shutdown,
}

#[derive(Debug)]
enum ClientEvent {
    Status(CopilotStatus),
    Suggestion(Option<CopilotSuggestion>),
    Diagnostics {
        path: PathBuf,
        items: Vec<LspDiagnostic>,
    },
    ResyncNeeded(BufferId),
}

/// Stateful Copilot manager owned by [`crate::VimrsApp`].
pub struct CopilotClient {
    status: CopilotStatus,
    ready_user: Option<String>,
    suggestion: Option<CopilotSuggestion>,
    pending: Option<PendingDebounce>,
    last_requested_key: Option<(BufferId, u64, Position)>,
    synced_versions: LruCache<BufferId, u64>,
    diagnostics_queue: Vec<(PathBuf, Vec<LspDiagnostic>)>,
    workspace_root: Option<PathBuf>,
    security_policy: SecurityPolicy,
    worker_pool: Option<Arc<UiWorkerPool>>,
    cmd_tx: Option<mpsc::Sender<ServerMsg>>,
    evt_rx: Option<mpsc::Receiver<ClientEvent>>,
    shutdown_flag: Option<Arc<AtomicBool>>,
    shutdown_notify: Option<Arc<Notify>>,
}

impl Default for CopilotClient {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for CopilotClient {
    fn drop(&mut self) {
        self.stop();
    }
}

impl CopilotClient {
    /// Creates an idle [`CopilotClient`] without spawning any background process yet.
    #[must_use]
    pub fn new() -> Self {
        let cap = NonZeroUsize::new(OPENED_DOCS_CAP).unwrap_or(NonZeroUsize::MIN);
        Self {
            status: CopilotStatus::Off,
            ready_user: None,
            suggestion: None,
            pending: None,
            last_requested_key: None,
            synced_versions: LruCache::new(cap),
            diagnostics_queue: Vec::new(),
            workspace_root: None,
            security_policy: SecurityPolicy::default(),
            worker_pool: None,
            cmd_tx: None,
            evt_rx: None,
            shutdown_flag: None,
            shutdown_notify: None,
        }
    }

    /// Attaches the shared [`UiWorkerPool`] used to run the asynchronous LSP stdio task.
    pub fn set_worker_pool(&mut self, pool: Arc<UiWorkerPool>) {
        self.worker_pool = Some(pool);
    }

    /// Returns the current [`CopilotStatus`].
    #[must_use]
    pub const fn status(&self) -> &CopilotStatus {
        &self.status
    }

    /// Returns the currently valid inline suggestion for `(buffer_id, version, cursor)`.
    #[must_use]
    pub fn active_suggestion(
        &self,
        buffer_id: BufferId,
        version: u64,
        cursor: Position,
    ) -> Option<&CopilotSuggestion> {
        let s = self.suggestion.as_ref()?;
        if s.buffer_id == buffer_id && s.version == version && s.cursor == cursor {
            Some(s)
        } else {
            None
        }
    }

    /// Clears the current ghost-text suggestion (e.g. on `Esc` or accept).
    pub fn dismiss(&mut self) {
        self.suggestion = None;
    }

    /// Returns all preview lines of the current suggestion (empty if no suggestion is cached).
    #[must_use]
    pub fn ghost_preview_lines(&self) -> Vec<&str> {
        self.suggestion
            .as_ref()
            .map_or_else(Vec::new, CopilotSuggestion::ghost_preview_lines)
    }

    /// Partially accepts the next word/token from the current ghost suggestion (`Alt+→`),
    /// advancing the remaining ghost text cleanly or clearing it when exhausted.
    pub fn accept_next_word(&mut self) -> Option<String> {
        let accepted = self.suggestion.as_mut()?.take_next_word()?;
        if self
            .suggestion
            .as_ref()
            .is_some_and(|s| s.insert_text.is_empty())
        {
            self.suggestion = None;
        }
        Some(accepted)
    }

    /// Re-anchors the remaining ghost suggestion to the exact `(buffer_id, version, cursor)`
    /// reported by the editor after inserting a partial word chunk.
    pub fn reanchor_suggestion(&mut self, buffer_id: BufferId, version: u64, cursor: Position) {
        if let Some(s) = self.suggestion.as_mut() {
            if s.buffer_id == buffer_id {
                s.version = version;
                s.cursor = cursor;
                self.last_requested_key = Some((buffer_id, version, cursor));
            }
        }
    }

    /// Ensures the background `copilot-language-server` matches `enabled` without blocking the
    /// UI thread on binary discovery or stdio I/O.
    pub fn sync_enabled(&mut self, enabled: bool, ctx: &egui::Context) {
        if !enabled {
            if self.cmd_tx.is_some() || !matches!(self.status, CopilotStatus::Off) {
                self.stop();
            }
            return;
        }
        if self.cmd_tx.is_some() || matches!(self.status, CopilotStatus::Unavailable) {
            return;
        }
        let Some(pool) = self.worker_pool.as_ref() else {
            self.status = CopilotStatus::Unavailable;
            return;
        };

        let (cmd_tx, cmd_rx) = mpsc::channel(WORKER_CMD_CAP);
        let (evt_tx, evt_rx) = mpsc::channel(WORKER_EVT_CAP);
        let shutdown_flag = Arc::new(AtomicBool::new(false));
        let shutdown_notify = Arc::new(Notify::new());
        let wake = ctx.clone();

        self.status = CopilotStatus::Starting;
        self.cmd_tx = Some(cmd_tx);
        self.evt_rx = Some(evt_rx);
        self.shutdown_flag = Some(Arc::clone(&shutdown_flag));
        self.shutdown_notify = Some(Arc::clone(&shutdown_notify));

        let dispatcher = pool.dispatcher();
        pool.spawn_supervised("copilot-lsp", async move {
            run_copilot_worker(
                dispatcher,
                cmd_rx,
                evt_tx,
                shutdown_flag,
                shutdown_notify,
                wake,
            )
            .await;
        });
    }

    /// Updates the [`SecurityPolicy`] and workspace root enforced before sending buffer text to
    /// Copilot LSP (blocking `.env`, `*.pem`, `*.key`, credentials, SSH keys unless whitelisted).
    pub fn set_security_policy(&mut self, workspace_root: Option<PathBuf>, policy: SecurityPolicy) {
        self.workspace_root = workspace_root;
        self.security_policy = policy;
    }

    /// Returns `true` when `buffer` points to a sensitive path blocked by [`SecurityPolicy`].
    #[must_use]
    pub fn is_buffer_blocked(&self, buffer: &Buffer) -> bool {
        buffer.path().is_some_and(|p| {
            self.security_policy
                .is_blocked(self.workspace_root.as_deref(), p)
        })
    }

    /// Shuts down the child Copilot server cleanly and clears suggestions.
    pub fn stop(&mut self) {
        if let Some(flag) = self.shutdown_flag.take() {
            flag.store(true, Ordering::Release);
        }
        if let Some(notify) = self.shutdown_notify.take() {
            notify.notify_waiters();
        }
        if let Some(tx) = self.cmd_tx.take() {
            let _ = tx.try_send(ServerMsg::Shutdown);
        }
        self.evt_rx = None;
        self.pending = None;
        self.suggestion = None;
        self.last_requested_key = None;
        self.synced_versions.clear();
        self.ready_user = None;
        self.status = CopilotStatus::Off;
    }

    /// Notifies the language server (`textDocument/didClose`) that a buffer was closed so server
    /// document state stays bounded.
    pub fn close_buffer(&mut self, buffer_id: BufferId, path: Option<&Path>) {
        self.synced_versions.pop(&buffer_id);
        if self
            .pending
            .as_ref()
            .is_some_and(|p| p.buffer_id == buffer_id)
        {
            self.pending = None;
        }
        if self
            .suggestion
            .as_ref()
            .is_some_and(|s| s.buffer_id == buffer_id)
        {
            self.suggestion = None;
        }
        if let Some(tx) = &self.cmd_tx {
            let _ = tx.try_send(ServerMsg::CloseBuffer {
                buffer_id,
                path: path.map(Path::to_path_buf),
            });
        }
    }

    /// Drains any published LSP diagnostics received since the previous UI frame.
    pub fn drain_diagnostics(&mut self) -> Vec<(PathBuf, Vec<LspDiagnostic>)> {
        std::mem::take(&mut self.diagnostics_queue)
    }

    /// Schedules a debounced inline completion + `didChange` sync for `buffer` without copying
    /// full buffer text on every keystroke or performing synchronous disk canonicalization.
    pub fn schedule_if_needed(
        &mut self,
        buffer: &Buffer,
        cursor: Position,
        lang: LanguageId,
        tab_size: usize,
        insert_spaces: bool,
        ctx: &egui::Context,
    ) {
        if self.cmd_tx.is_none()
            || matches!(
                self.status,
                CopilotStatus::Off | CopilotStatus::Unavailable | CopilotStatus::NeedsAuth
            )
        {
            return;
        }

        let buffer_id = buffer.id();
        let version = buffer.version();
        let key = (buffer_id, version, cursor);
        if self.last_requested_key == Some(key) {
            return;
        }

        // Invalidate stale suggestion when buffer/cursor moved.
        if self
            .suggestion
            .as_ref()
            .is_some_and(|s| (s.buffer_id, s.version, s.cursor) != key)
        {
            self.suggestion = None;
        }

        // Bound and SecurityPolicy checks BEFORE copying any bytes from the rope.
        if self.is_buffer_blocked(buffer)
            || buffer.len_bytes() > MAX_COPILOT_BYTES
            || !buffer.rope().chars().any(|ch| !ch.is_whitespace())
        {
            self.last_requested_key = Some(key);
            self.pending = None;
            self.suggestion = None;
            if matches!(self.status, CopilotStatus::Thinking) {
                if let Some(tx) = &self.cmd_tx {
                    let _ = tx.try_send(ServerMsg::CancelActive);
                }
                self.status = CopilotStatus::Ready(self.ready_user.clone());
            }
            return;
        }

        if matches!(self.status, CopilotStatus::Thinking) {
            if let Some(tx) = &self.cmd_tx {
                let _ = tx.try_send(ServerMsg::CancelActive);
            }
            self.status = CopilotStatus::Ready(self.ready_user.clone());
        }

        self.last_requested_key = Some(key);
        self.pending = Some(PendingDebounce {
            buffer_id,
            version,
            cursor,
            path: buffer.path().map(Path::to_path_buf),
            lang_id: lsp_language_id(lang),
            tab_size: tab_size.max(1),
            insert_spaces,
            ready_at: Instant::now() + DEBOUNCE_DELAY,
        });
        ctx.request_repaint_after(DEBOUNCE_DELAY + Duration::from_millis(20));
    }

    /// Polls incoming worker events and dispatches any ready debounced request using incremental
    /// buffer diffs when `active_buffer` matches.
    pub fn poll_with_buffer(&mut self, active_buffer: Option<&Buffer>) {
        if let Some(rx) = &mut self.evt_rx {
            while let Ok(evt) = rx.try_recv() {
                match evt {
                    ClientEvent::Status(st) => {
                        if let CopilotStatus::Ready(user) = &st {
                            self.ready_user.clone_from(user);
                        }
                        self.status = st;
                    }
                    ClientEvent::Suggestion(sug) => {
                        self.suggestion = sug;
                        if matches!(self.status, CopilotStatus::Thinking) {
                            self.status = CopilotStatus::Ready(self.ready_user.clone());
                        }
                    }
                    ClientEvent::Diagnostics { path, items } => {
                        if self.diagnostics_queue.len() < WORKER_EVT_CAP {
                            self.diagnostics_queue.push((path, items));
                        }
                    }
                    ClientEvent::ResyncNeeded(bid) => {
                        self.synced_versions.pop(&bid);
                    }
                }
            }
        }

        let ready = self
            .pending
            .as_ref()
            .is_some_and(|p| Instant::now() >= p.ready_at);
        if !ready {
            return;
        }
        let Some(debounced) = self.pending.take() else {
            return;
        };
        let Some(tx) = self.cmd_tx.as_ref() else {
            return;
        };
        if !matches!(
            self.status,
            CopilotStatus::Ready(_) | CopilotStatus::Thinking
        ) {
            return;
        }
        let Some(buf) = active_buffer else {
            return;
        };
        if buf.id() != debounced.buffer_id
            || buf.version() != debounced.version
            || buf.len_bytes() > MAX_COPILOT_BYTES
            || self.is_buffer_blocked(buf)
        {
            return;
        }

        let redact_outgoing = self.security_policy.redact_outgoing_secrets();
        let make_full_text = || {
            let raw = buf.text();
            if redact_outgoing {
                SecretRedactor::redact(&raw)
            } else {
                raw
            }
        };

        let content = match self.synced_versions.get(&debounced.buffer_id).copied() {
            Some(prev_ver) if prev_ver == debounced.version => DocContentUpdate::Unchanged,
            Some(prev_ver) => {
                if let Some(batches) = buf.edits_since(prev_ver) {
                    let mut edits = Vec::new();
                    let mut needs_full_resync = false;
                    for batch in batches {
                        for e in &batch.edits {
                            if e.text_omitted {
                                needs_full_resync = true;
                                break;
                            }
                            if redact_outgoing
                                && SecretRedactor::redact_with_report(&e.inserted_text)
                                    .redactions_count
                                    > 0
                            {
                                // Fall back to a redacted full snapshot so LSP byte/UTF-16 offsets stay exact.
                                needs_full_resync = true;
                                break;
                            }
                            edits.push(e.clone());
                        }
                        if needs_full_resync {
                            break;
                        }
                    }
                    if needs_full_resync || edits.is_empty() {
                        DocContentUpdate::Full {
                            text: make_full_text(),
                        }
                    } else {
                        DocContentUpdate::Incremental { edits }
                    }
                } else {
                    DocContentUpdate::Full {
                        text: make_full_text(),
                    }
                }
            }
            None => DocContentUpdate::Full {
                text: make_full_text(),
            },
        };

        let cursor_utf16 = buf.utf16_col(debounced.cursor);
        let raw_line_prefix = buf
            .borrow_line_without_newline(debounced.cursor.line)
            .map(|line| {
                line.chars()
                    .take(debounced.cursor.col_grapheme)
                    .collect::<String>()
            })
            .unwrap_or_default();
        let line_prefix = if redact_outgoing {
            SecretRedactor::redact(&raw_line_prefix)
        } else {
            raw_line_prefix
        };

        let req = CompletionRequest {
            buffer_id: debounced.buffer_id,
            version: debounced.version,
            cursor: debounced.cursor,
            cursor_utf16,
            line_prefix,
            path: debounced.path,
            lang_id: debounced.lang_id,
            tab_size: debounced.tab_size,
            insert_spaces: debounced.insert_spaces,
            content,
        };

        match tx.try_send(ServerMsg::RequestCompletion(req)) {
            Ok(()) => {
                self.synced_versions
                    .put(debounced.buffer_id, debounced.version);
                self.status = CopilotStatus::Thinking;
            }
            Err(mpsc::error::TrySendError::Full(_)) => {
                // Worker busy with latest burst; keep state consistent without blocking UI.
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.status = CopilotStatus::Error("Copilot worker disconnected".to_owned());
            }
        }
    }

    /// Polls incoming worker events without dispatching a new active-buffer diff.
    pub fn poll(&mut self) {
        self.poll_with_buffer(None);
    }
}

/// Discovers an installed `copilot-language-server` native binary on disk.
#[must_use]
pub fn find_copilot_server_binary() -> Option<PathBuf> {
    // 1. Check `copilot-language-server` on PATH.
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join("copilot-language-server");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    // 2. Check Neovim's `copilot.lua` downloaded LSP binary store (`~/.local/share/nvim/copilot.lua/lsp`).
    let home = std::env::var_os("HOME")?;
    let lsp_root = PathBuf::from(home)
        .join(".local")
        .join("share")
        .join("nvim")
        .join("copilot.lua")
        .join("lsp");
    if !lsp_root.is_dir() {
        return None;
    }

    let mut versions: Vec<PathBuf> = std::fs::read_dir(&lsp_root)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    versions.sort();
    versions.reverse();

    for ver_dir in versions {
        if let Some(found) = find_copilot_binary_in(&ver_dir) {
            return Some(found);
        }
    }
    None
}

/// Recursively locates the `copilot-language-server` executable beneath `root`.
///
/// `copilot.lua` stores the native binary at a versioned, hash-nested path such as
/// `<root>/1.550.0/linux-x64/<sha>/copilot-language-server`, so a single-level scan is not
/// enough. Only the exact executable filename is accepted, preventing `package.json` or other
/// unrelated files from being mistaken for the server binary.
fn find_copilot_binary_in(root: &Path) -> Option<PathBuf> {
    const BINARY_NAME: &str = "copilot-language-server";
    let mut stack = vec![root.to_path_buf()];
    let mut matches = Vec::new();

    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.is_file()
                && path.file_name().and_then(|name| name.to_str()) == Some(BINARY_NAME)
            {
                matches.push(path);
            }
        }
    }

    matches.sort();
    matches.pop()
}

const fn lsp_language_id(lang: LanguageId) -> &'static str {
    match lang {
        LanguageId::Rust => "rust",
        LanguageId::Markdown => "markdown",
        LanguageId::Toml => "toml",
        LanguageId::Json => "json",
        LanguageId::Python => "python",
        LanguageId::JavaScript => "javascript",
        LanguageId::TypeScript => "typescript",
        LanguageId::C => "c",
        LanguageId::Cpp => "cpp",
        LanguageId::Go => "go",
        LanguageId::Java => "java",
        LanguageId::Lua => "lua",
        LanguageId::Shell => "shellscript",
        LanguageId::Html => "html",
        LanguageId::Css => "css",
        LanguageId::Yaml => "yaml",
        LanguageId::Sql => "sql",
        LanguageId::PlainText => "plaintext",
    }
}

struct OpenedDoc {
    buffer_id: BufferId,
    lsp_version: i64,
    text: String,
}

type CanonicalEntry = (String, String, String);

#[allow(clippy::too_many_lines)]
async fn run_copilot_worker(
    dispatcher: WorkerDispatcher,
    mut cmd_rx: mpsc::Receiver<ServerMsg>,
    evt_tx: mpsc::Sender<ClientEvent>,
    shutdown_flag: Arc<AtomicBool>,
    shutdown_notify: Arc<Notify>,
    wake: egui::Context,
) {
    let binary = tokio::task::spawn_blocking(find_copilot_server_binary)
        .await
        .ok()
        .flatten();
    let Some(binary) = binary else {
        let _ = evt_tx.try_send(ClientEvent::Status(CopilotStatus::Unavailable));
        wake.request_repaint();
        return;
    };

    if shutdown_flag.load(Ordering::Acquire) {
        return;
    }

    let mut child = match Command::new(&binary)
        .arg("--stdio")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(c) => c,
        Err(err) => {
            let _ = evt_tx.try_send(ClientEvent::Status(CopilotStatus::Error(err.to_string())));
            wake.request_repaint();
            return;
        }
    };

    let Some(mut stdin) = child.stdin.take() else {
        let _ = child.kill().await;
        return;
    };
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill().await;
        return;
    };

    // Bounded stdout JSON-RPC reader running asynchronously on the shared Tokio worker pool.
    let (resp_tx, mut resp_rx) = mpsc::channel::<Value>(WORKER_EVT_CAP);
    dispatcher.spawn_supervised("copilot-lsp-stdout", async move {
        let mut reader = BufReader::new(stdout);
        while let Some(msg) = read_lsp_message_async(&mut reader).await {
            if resp_tx.send(msg).await.is_err() {
                break;
            }
        }
    });

    let mut next_id: i64 = 1;
    let init_id = next_id;
    next_id += 1;

    let init_req = json!({
        "jsonrpc": "2.0",
        "id": init_id,
        "method": "initialize",
        "params": {
            "processId": std::process::id(),
            "rootUri": Value::Null,
            "capabilities": {
                "textDocument": {
                    "synchronization": { "didSave": true },
                    "inlineCompletion": { "dynamicRegistration": false },
                    "publishDiagnostics": {}
                }
            },
            "initializationOptions": {
                "editorInfo": { "name": "Vimrs", "version": "0.1.0" },
                "editorPluginInfo": { "name": "vimrs-copilot", "version": "0.1.0" }
            }
        }
    });
    if let Err(err) = write_lsp_message_async(&mut stdin, &init_req).await {
        let _ = evt_tx.try_send(ClientEvent::Status(CopilotStatus::Error(err.to_string())));
        wake.request_repaint();
        kill_child_async(&mut child).await;
        return;
    }

    if wait_for_response_async(
        &mut resp_rx,
        &mut cmd_rx,
        &shutdown_flag,
        &shutdown_notify,
        &evt_tx,
        &wake,
        init_id,
        Duration::from_secs(6),
    )
    .await
    .is_none()
    {
        if !shutdown_flag.load(Ordering::Acquire) {
            let _ = evt_tx.try_send(ClientEvent::Status(CopilotStatus::Error(
                "Copilot init timeout".to_owned(),
            )));
            wake.request_repaint();
        }
        graceful_shutdown_lsp(&mut stdin, &mut child, &mut resp_rx, next_id).await;
        return;
    }

    let initialized_note = json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} });
    let config_note = json!({
        "jsonrpc": "2.0",
        "method": "workspace/didChangeConfiguration",
        "params": {
            "settings": {
                "enableAutoCompletions": true,
                "telemetry": { "telemetryLevel": "off" }
            }
        }
    });
    if write_lsp_message_async(&mut stdin, &initialized_note)
        .await
        .is_err()
        || write_lsp_message_async(&mut stdin, &config_note)
            .await
            .is_err()
    {
        let _ = evt_tx.try_send(ClientEvent::Status(CopilotStatus::Error(
            "Copilot LSP pipe closed".to_owned(),
        )));
        wake.request_repaint();
        kill_child_async(&mut child).await;
        return;
    }

    let status_id = next_id;
    next_id += 1;
    let check_req = json!({
        "jsonrpc": "2.0",
        "id": status_id,
        "method": "checkStatus",
        "params": {}
    });
    if write_lsp_message_async(&mut stdin, &check_req)
        .await
        .is_err()
    {
        let _ = evt_tx.try_send(ClientEvent::Status(CopilotStatus::Error(
            "Copilot LSP pipe closed".to_owned(),
        )));
        wake.request_repaint();
        kill_child_async(&mut child).await;
        return;
    }

    if let Some(resp) = wait_for_response_async(
        &mut resp_rx,
        &mut cmd_rx,
        &shutdown_flag,
        &shutdown_notify,
        &evt_tx,
        &wake,
        status_id,
        Duration::from_secs(6),
    )
    .await
    {
        let st = resp
            .get("result")
            .and_then(|r| r.get("status"))
            .and_then(Value::as_str)
            .unwrap_or("OK");
        let user = resp
            .get("result")
            .and_then(|r| r.get("user"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        if st.eq_ignore_ascii_case("NotAuthorized") || st.eq_ignore_ascii_case("NotSignedIn") {
            let _ = evt_tx.try_send(ClientEvent::Status(CopilotStatus::NeedsAuth));
        } else {
            let _ = evt_tx.try_send(ClientEvent::Status(CopilotStatus::Ready(user)));
        }
    } else if !shutdown_flag.load(Ordering::Acquire) {
        let _ = evt_tx.try_send(ClientEvent::Status(CopilotStatus::Ready(None)));
    }
    wake.request_repaint();

    let docs_cap = NonZeroUsize::new(OPENED_DOCS_CAP).unwrap_or(NonZeroUsize::MIN);
    let path_cap = NonZeroUsize::new(CANONICAL_PATH_CAP).unwrap_or(NonZeroUsize::MIN);
    let mut opened_docs: LruCache<String, OpenedDoc> = LruCache::new(docs_cap);
    let mut canonical_cache: LruCache<PathBuf, CanonicalEntry> = LruCache::new(path_cap);
    let mut active_req: Option<(i64, CompletionRequest, tokio::time::Instant)> = None;

    while !shutdown_flag.load(Ordering::Acquire) {
        let timeout_fut = async {
            if let Some((_, _, deadline)) = active_req {
                tokio::time::sleep_until(deadline).await;
            } else {
                std::future::pending::<()>().await;
            }
        };

        tokio::select! {
            biased;
            () = shutdown_notify.notified() => break,
            () = timeout_fut, if active_req.is_some() => {
                if let Some((old_id, _, _)) = active_req.take() {
                    if let Err(err) = send_cancel_request(&mut stdin, old_id).await {
                        let _ = evt_tx.try_send(ClientEvent::Status(CopilotStatus::Error(err.to_string())));
                        wake.request_repaint();
                        break;
                    }
                    let _ = evt_tx.try_send(ClientEvent::Suggestion(None));
                    wake.request_repaint();
                }
            }
            maybe_cmd = cmd_rx.recv() => {
                let Some(cmd) = maybe_cmd else {
                    break;
                };
                match cmd {
                    ServerMsg::Shutdown => break,
                    ServerMsg::CancelActive => {
                        if let Some((old_id, _, _)) = active_req.take() {
                            if let Err(err) = send_cancel_request(&mut stdin, old_id).await {
                                let _ = evt_tx.try_send(ClientEvent::Status(CopilotStatus::Error(err.to_string())));
                                wake.request_repaint();
                                break;
                            }
                        }
                    }
                    ServerMsg::CloseBuffer { buffer_id, path } => {
                        let keys: Vec<String> = opened_docs
                            .iter()
                            .filter(|(_, d)| d.buffer_id == buffer_id)
                            .map(|(k, _)| k.clone())
                            .collect();
                        for uri in keys {
                            opened_docs.pop(&uri);
                            if send_did_close(&mut stdin, &uri).await.is_err() {
                                let _ = evt_tx.try_send(ClientEvent::Status(CopilotStatus::Error(
                                    "Copilot LSP pipe closed".to_owned(),
                                )));
                                wake.request_repaint();
                                graceful_shutdown_lsp(&mut stdin, &mut child, &mut resp_rx, next_id).await;
                                return;
                            }
                        }
                        if let Some(p) = path {
                            if let Some((uri, _, _)) = canonical_cache.get(&p).cloned() {
                                if opened_docs.pop(&uri).is_some() && send_did_close(&mut stdin, &uri).await.is_err() {
                                    let _ = evt_tx.try_send(ClientEvent::Status(CopilotStatus::Error(
                                        "Copilot LSP pipe closed".to_owned(),
                                    )));
                                    wake.request_repaint();
                                    graceful_shutdown_lsp(&mut stdin, &mut child, &mut resp_rx, next_id).await;
                                    return;
                                }
                            }
                        }
                    }
                    ServerMsg::RequestCompletion(first_req) => {
                        let mut latest = Some(first_req);
                        let mut cancelled_by_cmd = false;
                        while let Ok(newer) = cmd_rx.try_recv() {
                            match newer {
                                ServerMsg::Shutdown => {
                                    graceful_shutdown_lsp(&mut stdin, &mut child, &mut resp_rx, next_id).await;
                                    return;
                                }
                                ServerMsg::CancelActive => {
                                    cancelled_by_cmd = true;
                                    latest = None;
                                }
                                ServerMsg::CloseBuffer { buffer_id, .. } => {
                                    let keys: Vec<String> = opened_docs
                                        .iter()
                                        .filter(|(_, d)| d.buffer_id == buffer_id)
                                        .map(|(k, _)| k.clone())
                                        .collect();
                                    for uri in keys {
                                        opened_docs.pop(&uri);
                                        let _ = send_did_close(&mut stdin, &uri).await;
                                    }
                                }
                                ServerMsg::RequestCompletion(q) => {
                                    // Preserve earlier `Full` text if coalesced with `Incremental`/`Unchanged`.
                                    latest = Some(q);
                                }
                            }
                        }

                        if cancelled_by_cmd && active_req.is_some() {
                            if let Some((old_id, _, _)) = active_req.take() {
                                if send_cancel_request(&mut stdin, old_id).await.is_err() {
                                    let _ = evt_tx.try_send(ClientEvent::Status(CopilotStatus::Error(
                                        "Copilot LSP pipe closed".to_owned(),
                                    )));
                                    wake.request_repaint();
                                    break;
                                }
                            }
                        }

                        let Some(req) = latest else {
                            continue;
                        };

                        if let Some((old_id, _, _)) = active_req.take() {
                            if let Err(err) = send_cancel_request(&mut stdin, old_id).await {
                                let _ = evt_tx.try_send(ClientEvent::Status(CopilotStatus::Error(err.to_string())));
                                wake.request_repaint();
                                break;
                            }
                        }

                        let (uri, path_str, rel_path) = resolve_doc_identity(
                            req.buffer_id,
                            req.path.as_deref(),
                            &mut canonical_cache,
                        )
                        .await;

                        let doc_ver = match sync_opened_doc(
                            &mut stdin,
                            &mut opened_docs,
                            &uri,
                            &req,
                            &evt_tx,
                        )
                        .await
                        {
                            Ok(Some(v)) => v,
                            Ok(None) => continue,
                            Err(err) => {
                                let _ = evt_tx.try_send(ClientEvent::Status(CopilotStatus::Error(err.to_string())));
                                wake.request_repaint();
                                break;
                            }
                        };

                        let doc_source = opened_docs
                            .get(&uri)
                            .map(|d| d.text.clone())
                            .unwrap_or_default();

                        let req_id = next_id;
                        next_id += 1;
                        let comp_req = json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "method": "getCompletions",
                            "params": {
                                "doc": {
                                    "source": doc_source,
                                    "tabSize": req.tab_size,
                                    "indentSize": req.tab_size,
                                    "insertSpaces": req.insert_spaces,
                                    "path": path_str,
                                    "uri": uri,
                                    "relativePath": rel_path,
                                    "languageId": req.lang_id,
                                    "position": {
                                        "line": req.cursor.line,
                                        "character": req.cursor_utf16
                                    },
                                    "version": doc_ver
                                }
                            }
                        });

                        if let Err(err) = write_lsp_message_async(&mut stdin, &comp_req).await {
                            let _ = evt_tx.try_send(ClientEvent::Status(CopilotStatus::Error(err.to_string())));
                            wake.request_repaint();
                            break;
                        }

                        active_req = Some((
                            req_id,
                            req,
                            tokio::time::Instant::now() + Duration::from_secs(5),
                        ));
                    }
                }
            }
            maybe_resp = resp_rx.recv() => {
                let Some(msg) = maybe_resp else {
                    if !shutdown_flag.load(Ordering::Acquire) {
                        let _ = evt_tx.try_send(ClientEvent::Status(CopilotStatus::Error(
                            "Copilot LSP process exited".to_owned(),
                        )));
                        wake.request_repaint();
                    }
                    break;
                };

                if maybe_forward_diagnostics(&msg, &evt_tx) {
                    wake.request_repaint();
                    continue;
                }

                if let Some(msg_id) = msg.get("id").and_then(Value::as_i64) {
                    if active_req.as_ref().is_some_and(|(id, _, _)| *id == msg_id) {
                        if let Some((_, req, _)) = active_req.take() {
                            let suggestion = parse_copilot_completion(&msg, &req);
                            let _ = evt_tx.try_send(ClientEvent::Suggestion(suggestion));
                            wake.request_repaint();
                        }
                    }
                }
            }
        }
    }

    graceful_shutdown_lsp(&mut stdin, &mut child, &mut resp_rx, next_id).await;
}

async fn resolve_doc_identity(
    buffer_id: BufferId,
    path: Option<&Path>,
    cache: &mut LruCache<PathBuf, CanonicalEntry>,
) -> CanonicalEntry {
    match path {
        Some(p) => {
            if let Some(hit) = cache.get(p) {
                return hit.clone();
            }
            let owned = p.to_path_buf();
            let abs = tokio::fs::canonicalize(&owned)
                .await
                .unwrap_or_else(|_| owned.clone());
            let abs_str = abs.to_string_lossy().into_owned();
            let rel = abs
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("file")
                .to_owned();
            let uri = path_to_file_uri(&abs);
            let entry = (uri, abs_str, rel);
            cache.put(owned, entry.clone());
            entry
        }
        None => {
            let name = format!("untitled-{}.txt", buffer_id.0);
            (
                format!("file:///tmp/vimrs-{name}"),
                format!("/tmp/vimrs-{name}"),
                name,
            )
        }
    }
}

async fn sync_opened_doc(
    stdin: &mut ChildStdin,
    opened_docs: &mut LruCache<String, OpenedDoc>,
    uri: &str,
    req: &CompletionRequest,
    evt_tx: &mpsc::Sender<ClientEvent>,
) -> std::io::Result<Option<i64>> {
    match &req.content {
        DocContentUpdate::Unchanged => {
            if let Some(doc) = opened_docs.get(uri) {
                return Ok(Some(doc.lsp_version));
            }
            let _ = evt_tx.try_send(ClientEvent::ResyncNeeded(req.buffer_id));
            Ok(None)
        }
        DocContentUpdate::Incremental { edits } => {
            let Some(doc) = opened_docs.get_mut(uri) else {
                let _ = evt_tx.try_send(ClientEvent::ResyncNeeded(req.buffer_id));
                return Ok(None);
            };
            let Some(changes) = apply_incremental_edits_to_lsp(doc, edits) else {
                opened_docs.pop(uri);
                send_did_close(stdin, uri).await?;
                let _ = evt_tx.try_send(ClientEvent::ResyncNeeded(req.buffer_id));
                return Ok(None);
            };
            doc.lsp_version = doc.lsp_version.saturating_add(1);
            let ver = doc.lsp_version;
            write_lsp_message_async(
                stdin,
                &json!({
                    "jsonrpc": "2.0",
                    "method": "textDocument/didChange",
                    "params": {
                        "textDocument": { "uri": uri, "version": ver },
                        "contentChanges": changes
                    }
                }),
            )
            .await?;
            Ok(Some(ver))
        }
        DocContentUpdate::Full { text } => {
            if let Some(doc) = opened_docs.get_mut(uri) {
                doc.lsp_version = doc.lsp_version.saturating_add(1);
                doc.text.clone_from(text);
                let ver = doc.lsp_version;
                write_lsp_message_async(
                    stdin,
                    &json!({
                        "jsonrpc": "2.0",
                        "method": "textDocument/didChange",
                        "params": {
                            "textDocument": { "uri": uri, "version": ver },
                            "contentChanges": [{ "text": doc.text }]
                        }
                    }),
                )
                .await?;
                return Ok(Some(ver));
            }

            if opened_docs.len() >= OPENED_DOCS_CAP {
                if let Some((evicted_uri, evicted_doc)) = opened_docs.pop_lru() {
                    send_did_close(stdin, &evicted_uri).await?;
                    let _ = evt_tx.try_send(ClientEvent::ResyncNeeded(evicted_doc.buffer_id));
                }
            }

            opened_docs.put(
                uri.to_owned(),
                OpenedDoc {
                    buffer_id: req.buffer_id,
                    lsp_version: 1,
                    text: text.clone(),
                },
            );
            write_lsp_message_async(
                stdin,
                &json!({
                    "jsonrpc": "2.0",
                    "method": "textDocument/didOpen",
                    "params": {
                        "textDocument": {
                            "uri": uri,
                            "languageId": req.lang_id,
                            "version": 1,
                            "text": text
                        }
                    }
                }),
            )
            .await?;
            Ok(Some(1))
        }
    }
}

fn apply_incremental_edits_to_lsp(
    doc: &mut OpenedDoc,
    edits: &[IncrementalEdit],
) -> Option<Vec<Value>> {
    let mut changes = Vec::with_capacity(edits.len());
    for edit in edits {
        if edit.text_omitted
            || edit.start_byte > edit.old_end_byte
            || edit.old_end_byte > doc.text.len()
            || !doc.text.is_char_boundary(edit.start_byte)
            || !doc.text.is_char_boundary(edit.old_end_byte)
        {
            return None;
        }
        let start_line_byte = edit.start_byte.checked_sub(edit.start_point.1)?;
        let end_line_byte = edit.old_end_byte.checked_sub(edit.old_end_point.1)?;
        if !doc.text.is_char_boundary(start_line_byte) || !doc.text.is_char_boundary(end_line_byte)
        {
            return None;
        }
        let start_utf16 = byte_col_to_utf16(&doc.text, start_line_byte, edit.start_byte)?;
        let end_utf16 = byte_col_to_utf16(&doc.text, end_line_byte, edit.old_end_byte)?;
        doc.text
            .replace_range(edit.start_byte..edit.old_end_byte, &edit.inserted_text);
        changes.push(json!({
            "range": {
                "start": { "line": edit.start_point.0, "character": start_utf16 },
                "end": { "line": edit.old_end_point.0, "character": end_utf16 }
            },
            "text": edit.inserted_text
        }));
    }
    Some(changes)
}

fn byte_col_to_utf16(text: &str, line_start_byte: usize, byte_end: usize) -> Option<usize> {
    let slice = text.get(line_start_byte..byte_end)?;
    if slice.is_ascii() {
        Some(slice.len())
    } else {
        Some(slice.chars().map(char::len_utf16).sum())
    }
}

async fn send_did_close(stdin: &mut ChildStdin, uri: &str) -> std::io::Result<()> {
    write_lsp_message_async(
        stdin,
        &json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didClose",
            "params": { "textDocument": { "uri": uri } }
        }),
    )
    .await
}

async fn send_cancel_request(stdin: &mut ChildStdin, id: i64) -> std::io::Result<()> {
    write_lsp_message_async(
        stdin,
        &json!({
            "jsonrpc": "2.0",
            "method": "$/cancelRequest",
            "params": { "id": id }
        }),
    )
    .await
}

async fn graceful_shutdown_lsp(
    stdin: &mut ChildStdin,
    child: &mut Child,
    resp_rx: &mut mpsc::Receiver<Value>,
    shutdown_id: i64,
) {
    let shutdown_req = json!({
        "jsonrpc": "2.0",
        "id": shutdown_id,
        "method": "shutdown",
        "params": Value::Null
    });
    if write_lsp_message_async(stdin, &shutdown_req).await.is_ok() {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(800);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout_at(deadline, resp_rx.recv()).await {
                Ok(Some(msg)) if msg.get("id").and_then(Value::as_i64) == Some(shutdown_id) => {
                    break;
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
        }
        let _ = write_lsp_message_async(
            stdin,
            &json!({ "jsonrpc": "2.0", "method": "exit", "params": Value::Null }),
        )
        .await;
        let _ = tokio::time::timeout(Duration::from_millis(400), child.wait()).await;
    }
    kill_child_async(child).await;
}

#[allow(clippy::too_many_arguments)]
async fn wait_for_response_async(
    resp_rx: &mut mpsc::Receiver<Value>,
    cmd_rx: &mut mpsc::Receiver<ServerMsg>,
    shutdown_flag: &AtomicBool,
    shutdown_notify: &Notify,
    evt_tx: &mpsc::Sender<ClientEvent>,
    wake: &egui::Context,
    target_id: i64,
    timeout: Duration,
) -> Option<Value> {
    let deadline = tokio::time::Instant::now() + timeout;
    while !shutdown_flag.load(Ordering::Acquire) {
        tokio::select! {
            biased;
            () = shutdown_notify.notified() => return None,
            () = tokio::time::sleep_until(deadline) => return None,
            maybe_cmd = cmd_rx.recv() => {
                match maybe_cmd {
                    Some(ServerMsg::Shutdown) | None => return None,
                    Some(_) => {}
                }
            }
            maybe_msg = resp_rx.recv() => {
                let msg = maybe_msg?;
                if maybe_forward_diagnostics(&msg, evt_tx) {
                    wake.request_repaint();
                    continue;
                }
                if msg.get("id").and_then(Value::as_i64) == Some(target_id) {
                    return Some(msg);
                }
            }
        }
    }
    None
}

fn maybe_forward_diagnostics(msg: &Value, evt_tx: &mpsc::Sender<ClientEvent>) -> bool {
    if msg.get("method").and_then(Value::as_str) != Some("textDocument/publishDiagnostics") {
        return false;
    }
    if let Some((path, items)) = parse_publish_diagnostics(msg) {
        let _ = evt_tx.try_send(ClientEvent::Diagnostics { path, items });
    }
    true
}

fn parse_publish_diagnostics(msg: &Value) -> Option<(PathBuf, Vec<LspDiagnostic>)> {
    let params = msg.get("params")?;
    let uri = params.get("uri")?.as_str()?;
    let path = decode_file_uri(uri)?;
    let raw_items = params.get("diagnostics")?.as_array()?;
    let mut items = Vec::with_capacity(raw_items.len().min(256));
    for item in raw_items.iter().take(256) {
        let Some(range_val) = item.get("range") else {
            continue;
        };
        let Some(start_val) = range_val.get("start") else {
            continue;
        };
        let Some(end_val) = range_val.get("end") else {
            continue;
        };
        let start_line = start_val
            .get("line")
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or(0);
        let start_col = start_val
            .get("character")
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or(0);
        let end_line = end_val
            .get("line")
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or(start_line);
        let end_col = end_val
            .get("character")
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or(start_col);
        let message = item
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if !message.is_empty() {
            items.push(LspDiagnostic {
                range: Range::new(
                    Position::new(start_line, start_col),
                    Position::new(end_line, end_col),
                ),
                message,
            });
        }
    }
    Some((path, items))
}

fn path_to_file_uri(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let mut encoded = String::with_capacity(raw.len() + 8);
    encoded.push_str("file://");
    for byte in raw.as_bytes() {
        match *byte {
            b' ' | b'%' | b'#' | b'?' => {
                use std::fmt::Write as _;
                let _ = write!(encoded, "%{byte:02X}");
            }
            _ => encoded.push(char::from(*byte)),
        }
    }
    encoded
}

fn decode_file_uri(uri: &str) -> Option<PathBuf> {
    let rest = uri
        .strip_prefix("file://localhost")
        .or_else(|| uri.strip_prefix("file://"))?;
    let mut out = Vec::with_capacity(rest.len());
    let bytes = rest.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex_str, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    Some(PathBuf::from(String::from_utf8_lossy(&out).into_owned()))
}

fn parse_copilot_completion(resp: &Value, req: &CompletionRequest) -> Option<CopilotSuggestion> {
    let first = resp
        .get("result")
        .and_then(|r| r.get("completions"))
        .and_then(Value::as_array)?
        .first()?;

    let display_text = first
        .get("displayText")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());

    let insert_text = if let Some(dt) = display_text {
        dt.to_owned()
    } else {
        let full_text = first.get("text").and_then(Value::as_str)?;
        full_text
            .strip_prefix(&req.line_prefix)
            .unwrap_or(full_text)
            .to_owned()
    };

    if insert_text.is_empty() {
        return None;
    }

    let mut lines = insert_text.lines();
    let first_line_preview = lines.next().unwrap_or("").to_owned();
    let extra_lines = lines.count();

    Some(CopilotSuggestion {
        buffer_id: req.buffer_id,
        version: req.version,
        cursor: req.cursor,
        insert_text,
        first_line_preview,
        extra_lines,
    })
}

async fn write_lsp_message_async<W: AsyncWrite + Unpin>(
    writer: &mut W,
    payload: &Value,
) -> std::io::Result<()> {
    let body = serde_json::to_vec(payload)?;
    let header = format!("Content-Length: {}\r\n\r\n", body.len());
    writer.write_all(header.as_bytes()).await?;
    writer.write_all(&body).await?;
    writer.flush().await
}

async fn read_lsp_message_async<R: AsyncBufRead + Unpin>(reader: &mut R) -> Option<Value> {
    let mut content_length: Option<usize> = None;
    let mut header = String::new();
    loop {
        header.clear();
        let bytes = reader.read_line(&mut header).await.ok()?;
        if bytes == 0 {
            return None;
        }
        let trimmed = header.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            if k.eq_ignore_ascii_case("Content-Length") {
                content_length = v.trim().parse::<usize>().ok();
            }
        }
    }
    let len = content_length?;
    if len == 0 || len > MAX_LSP_FRAME_BYTES {
        return None;
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).await.ok()?;
    serde_json::from_slice(&buf).ok()
}

async fn kill_child_async(child: &mut Child) {
    let _ = child.kill().await;
    let _ = child.wait().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lsp_framing_round_trips_json_cleanly() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let payload = json!({ "jsonrpc": "2.0", "id": 1, "method": "checkStatus" });
        let mut wire = Vec::new();
        rt.block_on(write_lsp_message_async(&mut wire, &payload))
            .unwrap();
        let mut cursor = tokio::io::BufReader::new(wire.as_slice());
        let decoded = rt.block_on(read_lsp_message_async(&mut cursor)).unwrap();
        assert_eq!(decoded, payload);
    }

    #[test]
    fn incremental_edits_convert_to_utf16_lsp_content_changes() {
        let mut buf = Buffer::from_text(BufferId(1), "let ชื่อ = 1;\n");
        let base_ver = buf.version();
        // Replace after "let ชื่อ = 1" (grapheme 10, UTF-16 col 12: Thai ช+ื+่ is 1 grapheme / 3 code units).
        buf.apply(vimrs::core::Transaction::single(
            vimrs::core::Edit::insert(Position::new(0, 10), " + 2"),
            Position::new(0, 10),
            Position::new(0, 14),
        ))
        .unwrap();
        let edits: Vec<IncrementalEdit> = buf
            .edits_since(base_ver)
            .unwrap()
            .into_iter()
            .flat_map(|v| v.edits.clone())
            .collect();

        let mut doc = OpenedDoc {
            buffer_id: buf.id(),
            lsp_version: 1,
            text: String::from("let ชื่อ = 1;\n"),
        };
        let changes = apply_incremental_edits_to_lsp(&mut doc, &edits).unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0]["range"]["start"]["line"], 0);
        // "let " (4) + "ชื่อ" (4 UTF-16 units) + " = 1" (4) = 12
        assert_eq!(changes[0]["range"]["start"]["character"], 12);
        assert_eq!(changes[0]["text"], " + 2");
        assert_eq!(doc.text, buf.text());
    }

    #[test]
    fn publish_diagnostics_parses_file_uri_and_ranges() {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": {
                "uri": "file:///tmp/my%20repo/src/main.rs",
                "diagnostics": [{
                    "range": {
                        "start": { "line": 3, "character": 4 },
                        "end": { "line": 3, "character": 12 }
                    },
                    "message": "unused variable"
                }]
            }
        });
        let (path, diags) = parse_publish_diagnostics(&msg).unwrap();
        assert_eq!(path, PathBuf::from("/tmp/my repo/src/main.rs"));
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].range.start, Position::new(3, 4));
        assert_eq!(diags[0].message, "unused variable");
    }

    #[test]
    fn schedule_skips_oversized_buffer_without_copy() {
        let big = "a".repeat(MAX_COPILOT_BYTES + 128);
        let buf = Buffer::from_text(BufferId(1), &big);
        let mut client = CopilotClient::new();
        let (tx, _rx) = mpsc::channel(4);
        client.cmd_tx = Some(tx);
        client.status = CopilotStatus::Ready(None);
        let ctx = egui::Context::default();
        client.schedule_if_needed(&buf, Position::new(0, 0), LanguageId::Rust, 4, true, &ctx);
        assert!(client.pending.is_none());
    }

    #[test]
    fn discovery_finds_hash_nested_copilot_server_binary() {
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let root = std::env::temp_dir().join(format!("vimrs-copilot-{}-{ts}", std::process::id()));
        let nested = root
            .join("1.550.0")
            .join("linux-x64")
            .join("74b7f0ddde639027")
            .join("copilot-language-server");
        std::fs::create_dir_all(nested.parent().unwrap()).unwrap();
        std::fs::write(&nested, b"stub").unwrap();
        std::fs::write(nested.parent().unwrap().join("package.json"), b"{}").unwrap();

        assert_eq!(find_copilot_binary_in(&root), Some(nested));

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn ghost_preview_lines_and_partial_word_accept_preserve_full_text() {
        let full = "fn sum(a: i32, b: i32) -> i32 {\n    a + b\n}";
        let sug = CopilotSuggestion::from_insert_text(
            BufferId(1),
            10,
            Position::new(4, 0),
            full.to_owned(),
        )
        .expect("non-empty suggestion");

        assert_eq!(
            sug.ghost_preview_lines(),
            vec!["fn sum(a: i32, b: i32) -> i32 {", "    a + b", "}"]
        );
        assert_eq!(sug.first_line_preview, "fn sum(a: i32, b: i32) -> i32 {");
        assert_eq!(sug.extra_lines, 2);

        let mut client = CopilotClient::new();
        client.suggestion = Some(sug);
        assert_eq!(client.ghost_preview_lines().len(), 3);

        let first = client.accept_next_word().expect("first word");
        assert_eq!(first, "fn");
        let second = client.accept_next_word().expect("second word");
        assert_eq!(second, " sum");

        let mut reconstructed = format!("{first}{second}");
        while let Some(chunk) = client.accept_next_word() {
            reconstructed.push_str(&chunk);
        }
        assert_eq!(reconstructed, full);
        assert!(client.ghost_preview_lines().is_empty());
    }

    #[test]
    fn partial_word_accept_handles_newlines_unicode_and_reanchor() {
        let full = "let ชื่อ = \"hi\";\n\nreturn ชื่อ;";
        let mut client = CopilotClient::new();
        client.suggestion = CopilotSuggestion::from_insert_text(
            BufferId(2),
            1,
            Position::new(0, 0),
            full.to_owned(),
        );

        let first = client.accept_next_word().expect("first chunk");
        assert_eq!(first, "let");
        client.reanchor_suggestion(BufferId(2), 5, Position::new(0, 3));
        assert!(client
            .active_suggestion(BufferId(2), 5, Position::new(0, 3))
            .is_some());

        let mut reconstructed = first;
        while let Some(chunk) = client.accept_next_word() {
            reconstructed.push_str(&chunk);
        }
        assert_eq!(reconstructed, full);
    }

    #[test]
    fn badge_label_has_no_sparkle_glyph_prefix() {
        for status in [
            CopilotStatus::Off,
            CopilotStatus::Unavailable,
            CopilotStatus::Starting,
            CopilotStatus::Ready(Some("dev".to_owned())),
            CopilotStatus::Thinking,
            CopilotStatus::NeedsAuth,
            CopilotStatus::Error("err".to_owned()),
        ] {
            let label = status.badge_label();
            assert!(!label.contains('✦'), "unexpected sparkle glyph in {label}");
        }
    }

    #[test]
    fn security_policy_blocks_sensitive_buffers_from_copilot() {
        use vimrs::config::SecurityConfig;
        use vimrs::core::{LineEnding, TextEncoding};

        let mut client = CopilotClient::new();
        let env_buf = Buffer::from_file_contents(
            BufferId(1),
            PathBuf::from("/repo/.env"),
            "SECRET=123",
            TextEncoding::Utf8,
            LineEnding::Lf,
            true,
        );
        let key_buf = Buffer::from_file_contents(
            BufferId(2),
            PathBuf::from("/repo/tls.key"),
            "PRIVATE KEY",
            TextEncoding::Utf8,
            LineEnding::Lf,
            true,
        );
        let code_buf = Buffer::from_file_contents(
            BufferId(3),
            PathBuf::from("/repo/src/main.rs"),
            "fn main() {}",
            TextEncoding::Utf8,
            LineEnding::Lf,
            true,
        );

        client.set_security_policy(Some(PathBuf::from("/repo")), SecurityPolicy::default());
        assert!(client.is_buffer_blocked(&env_buf));
        assert!(client.is_buffer_blocked(&key_buf));
        assert!(!client.is_buffer_blocked(&code_buf));

        // Explicit whitelist overrides default blocking.
        let cfg = SecurityConfig {
            whitelist: vec![".env".to_owned()],
            ..SecurityConfig::default()
        };
        client.set_security_policy(
            Some(PathBuf::from("/repo")),
            SecurityPolicy::from_config(cfg),
        );
        assert!(!client.is_buffer_blocked(&env_buf));
        assert!(client.is_buffer_blocked(&key_buf));
    }
}
