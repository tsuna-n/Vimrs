//! Lightweight native GitHub Copilot LSP client (`copilot-language-server --stdio`).
//!
//! Automatically discovers the user's installed `copilot-language-server` binary (including
//! Neovim's `~/.local/share/nvim/copilot.lua/lsp/...` store), reuses the existing
//! `~/.config/github-copilot/` authentication automatically, debounces inline completion
//! requests off the UI thread, and cleanly terminates the child process on disable or exit.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use vimrs::core::{BufferId, Position};
use vimrs::syntax::LanguageId;

/// Debounce delay after the last edit before querying Copilot for an inline suggestion.
const DEBOUNCE_DELAY: Duration = Duration::from_millis(280);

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
struct PendingQuery {
    buffer_id: BufferId,
    version: u64,
    cursor: Position,
    uri: String,
    path: String,
    rel_path: String,
    lang_id: &'static str,
    source: String,
    tab_size: usize,
    insert_spaces: bool,
    ready_at: Instant,
}

#[derive(Debug)]
enum ServerMsg {
    RequestCompletion(PendingQuery),
    Shutdown,
}

#[derive(Debug)]
enum ClientEvent {
    Status(CopilotStatus),
    Suggestion(Option<CopilotSuggestion>),
}

/// Stateful Copilot manager owned by [`crate::VimrsApp`].
pub struct CopilotClient {
    status: CopilotStatus,
    suggestion: Option<CopilotSuggestion>,
    pending: Option<PendingQuery>,
    last_requested_key: Option<(BufferId, u64, Position)>,
    cmd_tx: Option<Sender<ServerMsg>>,
    evt_rx: Option<Receiver<ClientEvent>>,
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
    pub const fn new() -> Self {
        Self {
            status: CopilotStatus::Off,
            suggestion: None,
            pending: None,
            last_requested_key: None,
            cmd_tx: None,
            evt_rx: None,
        }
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

    /// Ensures the background `copilot-language-server` matches `enabled`.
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
        let Some(binary_path) = find_copilot_server_binary() else {
            self.status = CopilotStatus::Unavailable;
            return;
        };

        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (evt_tx, evt_rx) = mpsc::channel();
        let wake = ctx.clone();

        self.status = CopilotStatus::Starting;
        self.cmd_tx = Some(cmd_tx);
        self.evt_rx = Some(evt_rx);

        std::thread::spawn(move || {
            run_copilot_worker(binary_path, cmd_rx, evt_tx, wake);
        });
    }

    /// Shuts down the child Copilot server cleanly and clears suggestions.
    pub fn stop(&mut self) {
        if let Some(tx) = self.cmd_tx.take() {
            let _ = tx.send(ServerMsg::Shutdown);
        }
        self.evt_rx = None;
        self.pending = None;
        self.suggestion = None;
        self.last_requested_key = None;
        self.status = CopilotStatus::Off;
    }

    /// Schedules a debounced inline completion request for the active buffer/cursor.
    #[allow(clippy::too_many_arguments)]
    pub fn schedule_if_needed(
        &mut self,
        buffer_id: BufferId,
        version: u64,
        cursor: Position,
        path: Option<&Path>,
        lang: LanguageId,
        source_fn: impl FnOnce() -> String,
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

        let source = source_fn();
        if source.trim().is_empty() || source.len() > 256 * 1024 {
            self.last_requested_key = Some(key);
            self.pending = None;
            return;
        }

        let (uri, path_str, rel_path) = match path {
            Some(p) => {
                let abs = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
                let abs_str = abs.to_string_lossy().into_owned();
                let rel = abs
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("file")
                    .to_owned();
                (format!("file://{abs_str}"), abs_str, rel)
            }
            None => {
                let name = format!("untitled-{}.txt", buffer_id.0);
                (
                    format!("file:///tmp/vimrs-{name}"),
                    format!("/tmp/vimrs-{name}"),
                    name,
                )
            }
        };

        self.last_requested_key = Some(key);
        self.pending = Some(PendingQuery {
            buffer_id,
            version,
            cursor,
            uri,
            path: path_str,
            rel_path,
            lang_id: lsp_language_id(lang),
            source,
            tab_size: tab_size.max(1),
            insert_spaces,
            ready_at: Instant::now() + DEBOUNCE_DELAY,
        });
        ctx.request_repaint_after(DEBOUNCE_DELAY + Duration::from_millis(20));
    }

    /// Polls incoming worker events and dispatches any ready debounced request.
    pub fn poll(&mut self) {
        if let Some(rx) = &self.evt_rx {
            while let Ok(evt) = rx.try_recv() {
                match evt {
                    ClientEvent::Status(st) => self.status = st,
                    ClientEvent::Suggestion(sug) => {
                        self.suggestion = sug;
                        if matches!(self.status, CopilotStatus::Thinking) {
                            self.status = CopilotStatus::Ready(None);
                        }
                    }
                }
            }
        }

        let ready = self
            .pending
            .as_ref()
            .is_some_and(|p| Instant::now() >= p.ready_at);
        if ready {
            if let (Some(req), Some(tx)) = (self.pending.take(), self.cmd_tx.as_ref()) {
                if matches!(
                    self.status,
                    CopilotStatus::Ready(_) | CopilotStatus::Thinking
                ) {
                    self.status = CopilotStatus::Thinking;
                    let _ = tx.send(ServerMsg::RequestCompletion(req));
                }
            }
        }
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

fn run_copilot_worker(
    binary: PathBuf,
    cmd_rx: Receiver<ServerMsg>,
    evt_tx: Sender<ClientEvent>,
    wake: egui::Context,
) {
    let mut child = match Command::new(&binary)
        .arg("--stdio")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(err) => {
            let _ = evt_tx.send(ClientEvent::Status(CopilotStatus::Error(err.to_string())));
            wake.request_repaint();
            return;
        }
    };

    let Some(mut stdin) = child.stdin.take() else {
        let _ = child.kill();
        return;
    };
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        return;
    };

    // Reader thread parses LSP JSON-RPC messages from stdout and forwards them to this loop.
    let (resp_tx, resp_rx) = mpsc::channel::<Value>();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        while let Some(msg) = read_lsp_message(&mut reader) {
            if resp_tx.send(msg).is_err() {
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
                    "inlineCompletion": { "dynamicRegistration": false }
                }
            },
            "initializationOptions": {
                "editorInfo": { "name": "Vimrs", "version": "0.1.0" },
                "editorPluginInfo": { "name": "vimrs-copilot", "version": "0.1.0" }
            }
        }
    });
    if write_lsp_message(&mut stdin, &init_req).is_err() {
        kill_child(&mut child);
        return;
    }

    // Wait up to 6s for initialize response.
    if wait_for_response(&resp_rx, init_id, Duration::from_secs(6)).is_none() {
        let _ = evt_tx.send(ClientEvent::Status(CopilotStatus::Error(
            "Copilot init timeout".to_owned(),
        )));
        wake.request_repaint();
        kill_child(&mut child);
        return;
    }

    let _ = write_lsp_message(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} }),
    );
    let _ = write_lsp_message(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "method": "workspace/didChangeConfiguration",
            "params": {
                "settings": {
                    "enableAutoCompletions": true,
                    "telemetry": { "telemetryLevel": "off" }
                }
            }
        }),
    );

    // Check authentication status (`~/.config/github-copilot/`).
    let status_id = next_id;
    next_id += 1;
    let _ = write_lsp_message(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": status_id,
            "method": "checkStatus",
            "params": {}
        }),
    );

    if let Some(resp) = wait_for_response(&resp_rx, status_id, Duration::from_secs(6)) {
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
            let _ = evt_tx.send(ClientEvent::Status(CopilotStatus::NeedsAuth));
        } else {
            let _ = evt_tx.send(ClientEvent::Status(CopilotStatus::Ready(user)));
        }
    } else {
        let _ = evt_tx.send(ClientEvent::Status(CopilotStatus::Ready(None)));
    }
    wake.request_repaint();

    // Main worker loop: sync documents & fetch inline completions.
    let mut opened_docs: HashMap<String, i64> = HashMap::new();
    while let Ok(msg) = cmd_rx.recv() {
        match msg {
            ServerMsg::Shutdown => break,
            ServerMsg::RequestCompletion(req) => {
                // Coalesce if a newer request is already queued.
                let mut latest = req;
                while let Ok(newer) = cmd_rx.try_recv() {
                    match newer {
                        ServerMsg::Shutdown => {
                            kill_child(&mut child);
                            return;
                        }
                        ServerMsg::RequestCompletion(q) => latest = q,
                    }
                }

                let doc_ver = if let Some(ver) = opened_docs.get_mut(&latest.uri) {
                    *ver += 1;
                    let v = *ver;
                    let _ = write_lsp_message(
                        &mut stdin,
                        &json!({
                            "jsonrpc": "2.0",
                            "method": "textDocument/didChange",
                            "params": {
                                "textDocument": { "uri": latest.uri, "version": v },
                                "contentChanges": [{ "text": latest.source }]
                            }
                        }),
                    );
                    v
                } else {
                    opened_docs.insert(latest.uri.clone(), 1);
                    let _ = write_lsp_message(
                        &mut stdin,
                        &json!({
                            "jsonrpc": "2.0",
                            "method": "textDocument/didOpen",
                            "params": {
                                "textDocument": {
                                    "uri": latest.uri,
                                    "languageId": latest.lang_id,
                                    "version": 1,
                                    "text": latest.source
                                }
                            }
                        }),
                    );
                    1
                };

                let req_id = next_id;
                next_id += 1;
                let comp_req = json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "method": "getCompletions",
                    "params": {
                        "doc": {
                            "source": latest.source,
                            "tabSize": latest.tab_size,
                            "indentSize": latest.tab_size,
                            "insertSpaces": latest.insert_spaces,
                            "path": latest.path,
                            "uri": latest.uri,
                            "relativePath": latest.rel_path,
                            "languageId": latest.lang_id,
                            "position": {
                                "line": latest.cursor.line,
                                "character": latest.cursor.col_grapheme
                            },
                            "version": doc_ver
                        }
                    }
                });

                if write_lsp_message(&mut stdin, &comp_req).is_err() {
                    break;
                }

                let suggestion = wait_for_response(&resp_rx, req_id, Duration::from_secs(5))
                    .and_then(|resp| parse_copilot_completion(&resp, &latest));
                let _ = evt_tx.send(ClientEvent::Suggestion(suggestion));
                wake.request_repaint();
            }
        }
    }

    kill_child(&mut child);
}

fn parse_copilot_completion(resp: &Value, req: &PendingQuery) -> Option<CopilotSuggestion> {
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
        let line_str = req.source.lines().nth(req.cursor.line).unwrap_or("");
        let prefix: String = line_str.chars().take(req.cursor.col_grapheme).collect();
        full_text
            .strip_prefix(&prefix)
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

fn wait_for_response(rx: &Receiver<Value>, target_id: i64, timeout: Duration) -> Option<Value> {
    let deadline = Instant::now() + timeout;
    loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return None;
        }
        let msg = rx.recv_timeout(rem).ok()?;
        if msg.get("id").and_then(Value::as_i64) == Some(target_id) {
            return Some(msg);
        }
    }
}

fn write_lsp_message(writer: &mut impl Write, payload: &Value) -> std::io::Result<()> {
    let body = serde_json::to_vec(payload)?;
    write!(writer, "Content-Length: {}\r\n\r\n", body.len())?;
    writer.write_all(&body)?;
    writer.flush()
}

fn read_lsp_message(reader: &mut impl BufRead) -> Option<Value> {
    let mut content_length: Option<usize> = None;
    let mut header = String::new();
    loop {
        header.clear();
        let bytes = reader.read_line(&mut header).ok()?;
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
    if len == 0 || len > 8 * 1024 * 1024 {
        return None;
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).ok()?;
    serde_json::from_slice(&buf).ok()
}

fn kill_child(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lsp_framing_round_trips_json_cleanly() {
        let payload = json!({ "jsonrpc": "2.0", "id": 1, "method": "checkStatus" });
        let mut wire = Vec::new();
        write_lsp_message(&mut wire, &payload).unwrap();
        let mut cursor = BufReader::new(wire.as_slice());
        let decoded = read_lsp_message(&mut cursor).unwrap();
        assert_eq!(decoded, payload);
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
}
