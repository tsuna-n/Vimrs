//! JSONL channel history persistence and ACP session resume manifests.
//!
//! Layout under a workspace root:
//! - `.agents/sessions/<team>/<channel>.jsonl` — append-only newline-delimited JSON chat log
//! - `.agents/sessions/<team>/session_state.json` — atomic session manifest (ACP `session_id`
//!   per agent, active channel, optional git worktree path/branch)
//!
//! # Memory & Security Guarantees
//! - Streaming tail reader (`load_tail`) keeps strictly `<= max_messages_in_ram` (<= 500)
//!   messages in RAM regardless of how large the `.jsonl` file grows on disk.
//! - All message text is scrubbed through [`redact_sensitive_text`] before writing to disk;
//!   OAuth tokens, cookies, and API keys are NEVER persisted.
//! - Zero `egui` deps, zero `unwrap`/`expect` in library code, 0% idle CPU.

use std::collections::{BTreeMap, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::compliance::redact_sensitive_text;
use crate::error::AgentsError;
use crate::router::{ChannelContext, MessageAuthor, RoomMessage};
use crate::team::MAX_MESSAGES_IN_RAM;

/// Relative directory under a workspace root where JSONL channel logs and manifests live.
pub const SESSIONS_RELATIVE_DIR: &str = ".agents/sessions";

/// Serialized author discriminator stored in JSONL entries.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PersistedAuthorKind {
    /// Human user.
    User,
    /// AI team member.
    Agent,
    /// System / Safe Mode notice.
    System,
}

/// Single redacted chat message persisted as one JSON line in `<channel>.jsonl`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedMessage {
    /// Monotonic per-channel sequence ID.
    pub seq: u64,
    /// Unix epoch timestamp in milliseconds.
    pub timestamp_ms: u64,
    /// Channel name (without `#`).
    pub channel: String,
    /// Author kind (`user`, `agent`, `system`).
    pub author_kind: PersistedAuthorKind,
    /// Author handle or display name.
    pub author_name: String,
    /// Role label (for `agent` messages; empty otherwise).
    #[serde(default)]
    pub author_role: String,
    /// Redacted message body.
    pub content: String,
    /// Delegation depth (`0..=3`).
    #[serde(default)]
    pub depth: u32,
    /// Debate round number if emitted during Debate mode.
    #[serde(default)]
    pub round: Option<u32>,
}

impl PersistedMessage {
    /// Converts a live [`RoomMessage`] into a redacted [`PersistedMessage`] stamped with
    /// the current Unix epoch time.
    #[must_use]
    pub fn from_room_message(msg: &RoomMessage) -> Self {
        let (author_kind, author_name, author_role) = match &msg.author {
            MessageAuthor::User(name) => (PersistedAuthorKind::User, name.clone(), String::new()),
            MessageAuthor::Agent { name, role } => {
                (PersistedAuthorKind::Agent, name.clone(), role.clone())
            }
            MessageAuthor::System => (
                PersistedAuthorKind::System,
                "Safe Mode".to_string(),
                String::new(),
            ),
        };

        Self {
            seq: msg.seq,
            timestamp_ms: now_unix_ms(),
            channel: msg.channel.clone(),
            author_kind,
            author_name,
            author_role,
            content: redact_sensitive_text(&msg.content),
            depth: msg.depth,
            round: msg.round,
        }
    }

    /// Converts back into a [`RoomMessage`] for hydrating a [`ChannelContext`].
    #[must_use]
    pub fn to_room_message(&self) -> RoomMessage {
        let author = match self.author_kind {
            PersistedAuthorKind::User => MessageAuthor::User(self.author_name.clone()),
            PersistedAuthorKind::Agent => MessageAuthor::Agent {
                name: self.author_name.clone(),
                role: self.author_role.clone(),
            },
            PersistedAuthorKind::System => MessageAuthor::System,
        };
        RoomMessage {
            seq: self.seq,
            channel: self.channel.clone(),
            author,
            content: self.content.clone(),
            depth: self.depth,
            round: self.round,
        }
    }
}

/// Bounded tail loaded from a channel's JSONL log file.
#[derive(Clone, Debug, Default)]
pub struct LoadedChannelLog {
    /// Most recent messages kept in RAM (`len() <= max_messages_in_ram <= 500`).
    pub messages: VecDeque<PersistedMessage>,
    /// Number of valid older messages left archived on disk outside RAM.
    pub archived_on_disk: u64,
    /// Total valid JSONL messages scanned.
    pub total_messages: u64,
    /// Number of malformed/partial lines skipped gracefully.
    pub corrupted_lines_skipped: u64,
}

/// Saved ACP session metadata for a single agent inside [`TeamSessionManifest`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedAgentSession {
    /// Agent handle name.
    pub agent_name: String,
    /// Last known ACP `session_id` used for `session/load` resume.
    pub session_id: String,
    /// Optional git worktree directory assigned to this agent.
    #[serde(default)]
    pub worktree_path: Option<PathBuf>,
    /// Optional git branch name attached to this agent's worktree.
    #[serde(default)]
    pub branch_name: Option<String>,
    /// Last updated Unix epoch timestamp in milliseconds.
    pub updated_at_ms: u64,
}

/// Lightweight per-team session resume manifest saved at `.agents/sessions/<team>/session_state.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamSessionManifest {
    /// Schema version (`1`).
    pub schema_version: u32,
    /// Team slug name.
    pub team_name: String,
    /// Last active channel name (without `#`).
    pub active_channel: String,
    /// Saved ACP session IDs and optional worktree metadata keyed by lowercase agent name.
    #[serde(default)]
    pub agent_sessions: BTreeMap<String, SavedAgentSession>,
}

impl TeamSessionManifest {
    /// Creates an empty manifest for `team_name`.
    #[must_use]
    pub fn new(team_name: impl Into<String>, active_channel: impl Into<String>) -> Self {
        Self {
            schema_version: 1,
            team_name: team_name.into(),
            active_channel: active_channel.into(),
            agent_sessions: BTreeMap::new(),
        }
    }

    /// Records or updates an agent's ACP `session_id` (and optional worktree metadata).
    pub fn record_agent_session(
        &mut self,
        agent_name: impl Into<String>,
        session_id: impl Into<String>,
        worktree_path: Option<PathBuf>,
        branch_name: Option<String>,
    ) {
        let name = agent_name.into();
        let key = name.to_lowercase();
        self.agent_sessions.insert(
            key,
            SavedAgentSession {
                agent_name: name,
                session_id: session_id.into(),
                worktree_path,
                branch_name,
                updated_at_ms: now_unix_ms(),
            },
        );
    }

    /// Looks up a previously saved ACP `session_id` for `agent_name` to pass to `session/load`.
    #[must_use]
    pub fn saved_session_id(&self, agent_name: &str) -> Option<&str> {
        self.agent_sessions
            .get(&agent_name.to_lowercase())
            .map(|s| s.session_id.as_str())
    }
}

/// File-backed JSONL history and session manifest store under `.agents/sessions/<team>/`.
#[derive(Clone, Debug)]
pub struct SessionStore {
    workspace_root: PathBuf,
}

impl SessionStore {
    /// Creates a [`SessionStore`] rooted at `workspace_root`.
    #[must_use]
    pub fn new(workspace_root: impl Into<PathBuf>) -> Self {
        Self {
            workspace_root: workspace_root.into(),
        }
    }

    /// Resolves `<workspace_root>/.agents/sessions/<team>/<channel>.jsonl`.
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError::Config`] if `team_name` or `channel` contains unsafe path segments.
    pub fn channel_log_path(&self, team_name: &str, channel: &str) -> Result<PathBuf, AgentsError> {
        validate_safe_slug(team_name, "team_name")?;
        let norm_ch = channel.trim().trim_start_matches('#');
        validate_safe_slug(norm_ch, "channel")?;
        Ok(self
            .workspace_root
            .join(SESSIONS_RELATIVE_DIR)
            .join(team_name)
            .join(format!("{norm_ch}.jsonl")))
    }

    /// Resolves `<workspace_root>/.agents/sessions/<team>/session_state.json`.
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError::Config`] if `team_name` contains unsafe path segments.
    pub fn manifest_path(&self, team_name: &str) -> Result<PathBuf, AgentsError> {
        validate_safe_slug(team_name, "team_name")?;
        Ok(self
            .workspace_root
            .join(SESSIONS_RELATIVE_DIR)
            .join(team_name)
            .join("session_state.json"))
    }

    /// Appends a single redacted [`PersistedMessage`] line to `<channel>.jsonl`.
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError`] if the slug is invalid, serialization fails, or I/O fails.
    pub fn append_message(
        &self,
        team_name: &str,
        channel: &str,
        message: &PersistedMessage,
    ) -> Result<(), AgentsError> {
        let path = self.channel_log_path(team_name, channel)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }

        // Always scrub & bound message text before touching disk.
        let mut safe_msg = message.clone();
        let redacted = redact_sensitive_text(&safe_msg.content);
        safe_msg.content =
            crate::bounds::truncate_with_head_tail_summary(&redacted, 64 * 1024).into_owned();

        let mut line = serde_json::to_string(&safe_msg)
            .map_err(|err| AgentsError::Config(format!("failed to encode JSONL message: {err}")))?;
        line.push('\n');

        let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
        file.write_all(line.as_bytes())?;
        Ok(())
    }

    /// Appends a live [`RoomMessage`] directly to `<channel>.jsonl`.
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError`] if writing fails.
    pub fn append_room_message(
        &self,
        team_name: &str,
        msg: &RoomMessage,
    ) -> Result<(), AgentsError> {
        let persisted = PersistedMessage::from_room_message(msg);
        self.append_message(team_name, &msg.channel, &persisted)
    }

    /// Streams `<channel>.jsonl` line-by-line into a RAM-bounded tail of at most
    /// `max_messages_in_ram` (`<= 500`) messages.
    ///
    /// Returns an empty [`LoadedChannelLog`] when the log file does not exist yet.
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError`] on invalid slugs or filesystem read errors.
    pub fn load_tail(
        &self,
        team_name: &str,
        channel: &str,
        max_messages_in_ram: usize,
    ) -> Result<LoadedChannelLog, AgentsError> {
        let path = self.channel_log_path(team_name, channel)?;
        if !path.exists() {
            return Ok(LoadedChannelLog::default());
        }

        let cap = max_messages_in_ram.clamp(1, MAX_MESSAGES_IN_RAM);
        let file = File::open(&path)?;
        let reader = BufReader::new(file);

        let mut ring: VecDeque<PersistedMessage> = VecDeque::with_capacity(cap.min(64));
        let mut archived_on_disk: u64 = 0;
        let mut total_messages: u64 = 0;
        let mut corrupted_lines_skipped: u64 = 0;

        for line_res in reader.lines() {
            let line = line_res?;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            match serde_json::from_str::<PersistedMessage>(trimmed) {
                Ok(msg) => {
                    total_messages = total_messages.saturating_add(1);
                    if ring.len() >= cap {
                        ring.pop_front();
                        archived_on_disk = archived_on_disk.saturating_add(1);
                    }
                    ring.push_back(msg);
                }
                Err(_) => {
                    corrupted_lines_skipped = corrupted_lines_skipped.saturating_add(1);
                }
            }
        }

        Ok(LoadedChannelLog {
            messages: ring,
            archived_on_disk,
            total_messages,
            corrupted_lines_skipped,
        })
    }

    /// Loads up to `limit` archived messages with `seq < before_seq` from disk (newest page
    /// right before `before_seq`) without loading the entire file into RAM.
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError`] on invalid slugs or I/O errors.
    pub fn load_page_before(
        &self,
        team_name: &str,
        channel: &str,
        before_seq: u64,
        limit: usize,
    ) -> Result<Vec<PersistedMessage>, AgentsError> {
        let path = self.channel_log_path(team_name, channel)?;
        if !path.exists() || limit == 0 {
            return Ok(Vec::new());
        }

        let cap = limit.min(MAX_MESSAGES_IN_RAM);
        let file = File::open(&path)?;
        let reader = BufReader::new(file);
        let mut page: VecDeque<PersistedMessage> = VecDeque::with_capacity(cap.min(64));

        for line_res in reader.lines() {
            let line = line_res?;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(msg) = serde_json::from_str::<PersistedMessage>(trimmed) {
                if msg.seq < before_seq {
                    if page.len() >= cap {
                        page.pop_front();
                    }
                    page.push_back(msg);
                }
            }
        }

        Ok(page.into_iter().collect())
    }

    /// Hydrates a [`ChannelContext`] from the last `max_messages_in_ram` messages on disk.
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError`] if reading the JSONL file fails.
    pub fn restore_channel_context(
        &self,
        team_name: &str,
        channel: &str,
        max_messages_in_ram: usize,
    ) -> Result<(ChannelContext, LoadedChannelLog), AgentsError> {
        let loaded = self.load_tail(team_name, channel, max_messages_in_ram)?;
        let norm_ch = channel.trim().trim_start_matches('#');
        let mut ctx = ChannelContext::new(norm_ch.to_string(), max_messages_in_ram);
        for persisted in &loaded.messages {
            let room_msg = persisted.to_room_message();
            ctx.push(
                room_msg.author,
                room_msg.content,
                room_msg.depth,
                room_msg.round,
            );
        }
        Ok((ctx, loaded))
    }

    /// Clears (or removes) the persisted JSONL log for `channel` when `/clear` is requested.
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError`] if the slug is invalid or file removal fails.
    pub fn clear_channel_log(&self, team_name: &str, channel: &str) -> Result<(), AgentsError> {
        let path = self.channel_log_path(team_name, channel)?;
        if path.exists() {
            fs::remove_file(path)?;
        }
        Ok(())
    }

    /// Atomically saves [`TeamSessionManifest`] to `.agents/sessions/<team>/session_state.json`.
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError`] if serialization or atomic temp-file rename fails.
    pub fn save_manifest(&self, manifest: &TeamSessionManifest) -> Result<PathBuf, AgentsError> {
        let path = self.manifest_path(&manifest.team_name)?;
        let json = serde_json::to_string_pretty(manifest).map_err(|err| {
            AgentsError::Config(format!("failed to serialize session manifest: {err}"))
        })?;
        crate::file_tools::atomic_write_text_file(&path, &json)?;
        Ok(path)
    }

    /// Loads [`TeamSessionManifest`] from `.agents/sessions/<team>/session_state.json`, or
    /// returns `Ok(None)` when no saved session exists yet.
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError`] if the file exists but cannot be read or parsed.
    pub fn load_manifest(
        &self,
        team_name: &str,
    ) -> Result<Option<TeamSessionManifest>, AgentsError> {
        let path = self.manifest_path(team_name)?;
        if !path.exists() {
            return Ok(None);
        }
        let raw = fs::read_to_string(&path)?;
        let manifest: TeamSessionManifest = serde_json::from_str(&raw).map_err(|err| {
            AgentsError::Config(format!(
                "invalid session_state.json for '{team_name}': {err}"
            ))
        })?;
        Ok(Some(manifest))
    }
}

fn validate_safe_slug(slug: &str, label: &str) -> Result<(), AgentsError> {
    let trimmed = slug.trim();
    if trimmed.is_empty() || trimmed != slug {
        return Err(AgentsError::Config(format!(
            "{label} must be non-empty without surrounding whitespace"
        )));
    }
    if trimmed.contains("..")
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
    {
        return Err(AgentsError::Config(format!(
            "unsafe {label} '{slug}': must not contain path separators or '..'"
        )));
    }
    Ok(())
}

fn now_unix_ms() -> u64 {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    u64::try_from(millis).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jsonl_persistence_redacts_secrets_and_streams_bounded_500_tail() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = SessionStore::new(dir.path());

        // Write 620 messages, including one containing a bearer token that MUST be redacted on disk.
        for seq in 1..=620_u64 {
            let content = if seq == 619 {
                "Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.supersecret.sig".to_string()
            } else {
                format!("message-{seq}")
            };
            let msg = PersistedMessage {
                seq,
                timestamp_ms: 1_700_000_000_000 + seq,
                channel: "general".to_string(),
                author_kind: PersistedAuthorKind::Agent,
                author_name: "codex".to_string(),
                author_role: "lead".to_string(),
                content,
                depth: 0,
                round: None,
            };
            store
                .append_message("web-squad", "general", &msg)
                .expect("append jsonl");
        }

        // Inject a corrupted trailing line to verify resilient recovery.
        let log_path = store
            .channel_log_path("web-squad", "general")
            .expect("log path");
        let mut f = OpenOptions::new()
            .append(true)
            .open(&log_path)
            .expect("open");
        writeln!(f, "{{partial-corrupt-line").expect("write corrupt line");

        // Verify raw file on disk NEVER contains the secret token.
        let disk_raw = fs::read_to_string(&log_path).expect("read raw jsonl");
        assert!(!disk_raw.contains("eyJhbGciOiJIUzI1NiJ9"));
        assert!(disk_raw.contains("[REDACTED]"));

        // Load tail capped at 500 in RAM.
        let loaded = store
            .load_tail("web-squad", "general", MAX_MESSAGES_IN_RAM)
            .expect("load tail");
        assert_eq!(loaded.messages.len(), 500);
        assert_eq!(loaded.archived_on_disk, 120);
        assert_eq!(loaded.total_messages, 620);
        assert_eq!(loaded.corrupted_lines_skipped, 1);
        assert_eq!(loaded.messages.front().map(|m| m.seq), Some(121));
        assert_eq!(loaded.messages.back().map(|m| m.seq), Some(620));

        // Load older archived page before seq 121 on demand.
        let older = store
            .load_page_before("web-squad", "general", 121, 25)
            .expect("load older page");
        assert_eq!(older.len(), 25);
        assert_eq!(older.first().map(|m| m.seq), Some(96));
        assert_eq!(older.last().map(|m| m.seq), Some(120));
    }

    #[test]
    fn session_manifest_atomic_save_and_reload_and_rejects_traversal() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = SessionStore::new(dir.path());

        let mut manifest = TeamSessionManifest::new("web-squad", "review");
        manifest.record_agent_session(
            "codex",
            "acp-sess-42",
            Some(dir.path().join(".agents/worktrees/web-squad/codex")),
            Some("vimrs-agent/web-squad/codex".to_string()),
        );
        manifest.record_agent_session("opencode", "acp-sess-99", None, None);

        let saved = store.save_manifest(&manifest).expect("save manifest");
        assert!(saved.exists());

        let reloaded = store
            .load_manifest("web-squad")
            .expect("load manifest")
            .expect("manifest exists");
        assert_eq!(reloaded.active_channel, "review");
        assert_eq!(reloaded.saved_session_id("codex"), Some("acp-sess-42"));
        assert_eq!(reloaded.saved_session_id("OPENCODE"), Some("acp-sess-99"));

        // Path traversal rejected cleanly.
        assert!(store.channel_log_path("../evil", "general").is_err());
        assert!(store.channel_log_path("web-squad", "../passwd").is_err());
    }
}
