//! Embedded Model Context Protocol (MCP) server built with `rmcp` and injected into
//! ACP agents through `session/new` `mcpServers`.
//!
//! Exposes the 6 multi-agent collaboration tools:
//! - `list_agents` — inspect team roster, roles, Safe Mode status, and claimed files
//! - `ask_agent` — delegate a question to another compliant agent (enforcing loop & depth guards)
//! - `post_to_room` — post a message to an isolated channel timeline (bounded 500 messages in RAM)
//! - `read_room` — read recent messages from a specific channel
//! - `claim_files` — acquire exclusive advisory workspace file claims (prevents clobbering)
//! - `release_files` — release file claims held by the calling agent
//!
//! Zero `egui` deps, zero outbound HTTP clients, **0% idle CPU** (parks on async accept/read).

use std::collections::hash_map::RandomState;
use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher};
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use agent_client_protocol::v1::schema::{EnvVariable, McpServer as AcpMcpServer, McpServerStdio};
use futures::future::BoxFuture;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolResult, ContentBlock, Implementation, ProtocolVersion, ServerCapabilities, ServerConfig,
};
use rmcp::{tool, tool_handler, tool_router, ErrorData as McpError, ServerHandler, ServiceExt};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use vimrs_config::{SecretRedactor, SecurityPolicy};
use vimrs_syntax::DEFAULT_REPO_MAP_MAX_BYTES;

use crate::bounds::{truncate_with_head_tail_summary, MAX_TOOL_OUTPUT_BYTES};
use crate::compliance::{
    validate_no_credential_access_or_spoofing, verify_command_name, ComplianceGuard,
};
use crate::error::AgentsError;
use crate::exec_gate::ShellExecutionGate;
use crate::file_tools::{
    resolve_workspace_path, safe_grep_search, safe_list_directory,
    safe_read_file_lines_with_staged,
};
use crate::pipeline::{WorkspaceRepoMap, DEFAULT_PLANNER_MAP_BYTES};
use crate::router::{ChannelContext, MessageAuthor, RoomEvent};
use crate::staged_diff::{PatchBlock, StagedDiffStore};
use crate::team::{eq_mention_token, TeamConfig};
use crate::tool_loop::{DiagnosticChecker, TreeSitterDiagnosticChecker};

/// Default name announced for the embedded Vimrs room MCP server in ACP `mcpServers`.
pub const EMBEDDED_MCP_SERVER_NAME: &str = "vimrs-room";

/// Hard upper bound on distinct channel timelines retained in RAM inside [`RoomMcpHub`].
pub const MAX_MCP_CHANNELS: usize = 64;

/// Environment variable used to pass the per-session random bearer token to `--mcp-bridge`.
pub const MCP_AUTH_TOKEN_ENV: &str = "VIMRS_MCP_AUTH_TOKEN";

const MAX_MCP_AUTH_HEADER_BYTES: usize = 8 * 1024;
const MCP_AUTH_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const HTTP_401_RESPONSE: &[u8] = b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Bearer realm=\"vimrs-mcp\"\r\nContent-Type: text/plain\r\nContent-Length: 12\r\nConnection: close\r\n\r\nUnauthorized";
const HTTP_200_AUTH_OK_RESPONSE: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 37\r\nConnection: close\r\n\r\n{\"status\":\"ok\",\"server\":\"vimrs-room\"}";

static TOKEN_NONCE_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Conflict returned when an agent attempts to claim a file already owned by another agent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileClaimConflict {
    /// Normalized workspace-relative path.
    pub path: String,
    /// Agent currently holding the advisory lock.
    pub owner: String,
}

/// Outcome of calling [`FileClaimRegistry::claim_files`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileClaimOutcome {
    /// Paths successfully claimed (or already owned) by the requesting agent.
    pub claimed: Vec<String>,
    /// Paths rejected because another agent holds the lock (or invalid path).
    pub conflicts: Vec<FileClaimConflict>,
}

/// Thread-safe advisory file claim registry preventing concurrent edits to the same file.
#[derive(Clone, Debug, Default)]
pub struct FileClaimRegistry {
    claims: HashMap<String, String>,
}

impl FileClaimRegistry {
    /// Creates an empty [`FileClaimRegistry`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Attempts to claim `paths` for `agent`.
    ///
    /// Rejects empty paths and `..` traversal segments; never steals a file claimed by
    /// another agent.
    pub fn claim_files(&mut self, agent: &str, paths: &[String]) -> FileClaimOutcome {
        let mut outcome = FileClaimOutcome::default();
        for raw in paths {
            let Some(norm) = normalize_claim_path(raw) else {
                outcome.conflicts.push(FileClaimConflict {
                    path: raw.clone(),
                    owner: "invalid-path".to_string(),
                });
                continue;
            };
            match self.claims.get(&norm) {
                Some(existing) if !eq_mention_token(existing, agent) => {
                    outcome.conflicts.push(FileClaimConflict {
                        path: norm,
                        owner: existing.clone(),
                    });
                }
                _ => {
                    self.claims.insert(norm.clone(), agent.to_string());
                    outcome.claimed.push(norm);
                }
            }
        }
        outcome
    }

    /// Releases `paths` owned by `agent`, or all claims owned by `agent` when `paths` is empty.
    ///
    /// Never releases claims owned by a different agent.
    pub fn release_files(&mut self, agent: &str, paths: &[String]) -> Vec<String> {
        let mut released = Vec::new();
        if paths.is_empty() {
            let owned: Vec<String> = self
                .claims
                .iter()
                .filter(|(_, owner)| eq_mention_token(owner, agent))
                .map(|(p, _)| p.clone())
                .collect();
            for p in owned {
                self.claims.remove(&p);
                released.push(p);
            }
            released.sort();
            return released;
        }

        for raw in paths {
            let Some(norm) = normalize_claim_path(raw) else {
                continue;
            };
            let is_owner = self
                .claims
                .get(&norm)
                .is_some_and(|owner| eq_mention_token(owner, agent));
            if is_owner {
                self.claims.remove(&norm);
                released.push(norm);
            }
        }
        released
    }

    /// Returns all workspace paths currently claimed by `agent`.
    #[must_use]
    pub fn claims_by_agent(&self, agent: &str) -> Vec<String> {
        let mut list: Vec<String> = self
            .claims
            .iter()
            .filter(|(_, owner)| eq_mention_token(owner, agent))
            .map(|(p, _)| p.clone())
            .collect();
        list.sort();
        list
    }

    /// Returns a sorted snapshot of all `(path, owner)` advisory claims.
    #[must_use]
    pub fn all_claims(&self) -> Vec<(String, String)> {
        let mut list: Vec<(String, String)> = self
            .claims
            .iter()
            .map(|(p, o)| (p.clone(), o.clone()))
            .collect();
        list.sort_by(|a, b| a.0.cmp(&b.0));
        list
    }
}

fn normalize_claim_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let path = Path::new(trimmed);
    let mut parts = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => parts.push(seg.to_str()?.to_string()),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("/"))
}

/// Callback implemented by the host orchestrator to fulfill MCP `ask_agent` tool calls.
pub trait AskAgentHandler: Send + Sync {
    /// Routes a question from `from_agent` to `to_agent` inside `channel` at `depth`.
    fn ask_agent<'a>(
        &'a self,
        from_agent: &'a str,
        to_agent: &'a str,
        channel: &'a str,
        prompt: &'a str,
        depth: u32,
    ) -> BoxFuture<'a, Result<String, AgentsError>>;
}

/// Shared live room state backing [`RoomMcpServer`].
pub struct RoomMcpHub {
    team: RwLock<TeamConfig>,
    compliance: Arc<ComplianceGuard>,
    channels: RwLock<HashMap<String, ChannelContext>>,
    claims: RwLock<FileClaimRegistry>,
    ask_handler: RwLock<Option<Arc<dyn AskAgentHandler>>>,
    event_tx: RwLock<Option<mpsc::Sender<RoomEvent>>>,
    workspace_root: RwLock<Option<PathBuf>>,
    security_policy: RwLock<SecurityPolicy>,
    shell_gate: RwLock<Option<ShellExecutionGate>>,
    staged_diffs: RwLock<Arc<RwLock<StagedDiffStore>>>,
    repo_map: RwLock<WorkspaceRepoMap>,
}

impl std::fmt::Debug for RoomMcpHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RoomMcpHub")
            .field("compliance", &self.compliance)
            .finish_non_exhaustive()
    }
}

impl RoomMcpHub {
    /// Creates a new [`RoomMcpHub`] initialized with all channels defined in `team`.
    #[must_use]
    pub fn new(team: TeamConfig, compliance: Arc<ComplianceGuard>) -> Self {
        let mut channels = HashMap::new();
        let cap = team.limits.max_messages_in_ram;
        for ch in &team.channels {
            let name = ch.normalized_name().to_string();
            let _ = ensure_channel_bounded(&mut channels, &name, cap);
        }
        Self {
            team: RwLock::new(team),
            compliance,
            channels: RwLock::new(channels),
            claims: RwLock::new(FileClaimRegistry::new()),
            ask_handler: RwLock::new(None),
            event_tx: RwLock::new(None),
            workspace_root: RwLock::new(None),
            security_policy: RwLock::new(SecurityPolicy::default()),
            shell_gate: RwLock::new(None),
            staged_diffs: RwLock::new(Arc::new(RwLock::new(StagedDiffStore::new()))),
            repo_map: RwLock::new(WorkspaceRepoMap::default()),
        }
    }

    /// Installs a shared incremental [`WorkspaceRepoMap`] backing the `repo_map` MCP tool
    /// and AI team pipeline planners.
    pub fn set_repo_map(&self, repo_map: WorkspaceRepoMap) {
        let mut guard = self
            .repo_map
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = repo_map;
    }

    /// Returns a cloned handle to the shared incremental [`WorkspaceRepoMap`].
    #[must_use]
    pub fn repo_map(&self) -> WorkspaceRepoMap {
        self.repo_map
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Installs a shared [`StagedDiffStore`] so `patch_file` and `read_file` coordinate directly
    /// with the editor's live inline diff review buffer.
    pub fn set_staged_diffs(&self, store: Arc<RwLock<StagedDiffStore>>) {
        let mut guard = self
            .staged_diffs
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = store;
    }

    /// Returns a cloned handle to the shared [`StagedDiffStore`].
    #[must_use]
    pub fn staged_diffs(&self) -> Arc<RwLock<StagedDiffStore>> {
        Arc::clone(
            &self
                .staged_diffs
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    /// Configures the workspace root used by `read_file`, `grep_search`, and `run_command`.
    pub fn set_workspace_root(&self, root: PathBuf) {
        let mut guard = self
            .workspace_root
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = Some(root);
    }

    /// Updates the [`SecurityPolicy`] enforced on `read_file`, `grep_search`, `claim_files`, and
    /// outgoing message redaction.
    pub fn set_security_policy(&self, policy: SecurityPolicy) {
        let mut guard = self
            .security_policy
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = policy;
    }

    /// Returns a cloned snapshot of the active [`SecurityPolicy`].
    #[must_use]
    pub fn security_policy(&self) -> SecurityPolicy {
        self.security_policy
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Installs the human-in-the-loop [`ShellExecutionGate`] guarding `run_command`.
    pub fn set_shell_gate(&self, gate: ShellExecutionGate) {
        let mut guard = self
            .shell_gate
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = Some(gate);
    }

    /// Installs an [`AskAgentHandler`] used when an agent calls the `ask_agent` MCP tool.
    pub fn set_ask_handler(&self, handler: Arc<dyn AskAgentHandler>) {
        let mut guard = self
            .ask_handler
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = Some(handler);
    }

    /// Attaches a bounded [`RoomEvent`] sender so MCP tool actions stream live to the UI.
    pub fn set_event_sender(&self, tx: mpsc::Sender<RoomEvent>) {
        let mut guard = self
            .event_tx
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = Some(tx);
    }

    /// Replaces the active team configuration (e.g. when switching teams).
    pub fn set_team(&self, team: TeamConfig) {
        let cap = team.limits.max_messages_in_ram;
        {
            let mut ch_guard = self
                .channels
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for ch in &team.channels {
                let name = ch.normalized_name().to_string();
                let _ = ensure_channel_bounded(&mut ch_guard, &name, cap);
            }
        }
        let mut team_guard = self
            .team
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *team_guard = team;
    }

    /// Returns a snapshot of all current advisory file claims.
    #[must_use]
    pub fn all_file_claims(&self) -> Vec<(String, String)> {
        self.claims
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .all_claims()
    }

    /// Returns the number of channels currently tracked in RAM (always `<= MAX_MCP_CHANNELS`).
    #[must_use]
    pub fn channel_count(&self) -> usize {
        self.channels
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    /// Returns a cloned snapshot of a channel's bounded context.
    #[must_use]
    pub fn channel_snapshot(&self, channel: &str) -> Option<ChannelContext> {
        let key = channel.trim().trim_start_matches('#').to_lowercase();
        self.channels
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key)
            .cloned()
    }

    async fn emit_event(&self, event: RoomEvent) {
        let tx = self
            .event_tx
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(tx) = tx {
            let _ = tx.send(event).await;
        }
    }
}

/// Parameters for the `ask_agent` MCP tool.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct AskAgentParams {
    /// Calling agent handle.
    pub from_agent: String,
    /// Target agent handle to ask.
    pub to_agent: String,
    /// Question or delegation prompt.
    pub prompt: String,
    /// Optional channel name (defaults to `"general"`).
    #[serde(default)]
    pub channel: Option<String>,
    /// Current delegation depth (defaults to `1`, capped by team `max_delegation_depth`).
    #[serde(default)]
    pub depth: Option<u32>,
}

/// Parameters for the `post_to_room` MCP tool.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct PostToRoomParams {
    /// Posting agent handle.
    pub agent: String,
    /// Message content to append to the channel timeline.
    pub message: String,
    /// Optional channel name (defaults to `"general"`).
    #[serde(default)]
    pub channel: Option<String>,
}

/// Parameters for the `read_room` MCP tool.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReadRoomParams {
    /// Optional channel name (defaults to `"general"`).
    #[serde(default)]
    pub channel: Option<String>,
    /// Maximum number of recent messages to return (`1..=50`, default `20`).
    #[serde(default)]
    pub limit: Option<usize>,
}

/// Parameters for the `claim_files` MCP tool.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ClaimFilesParams {
    /// Agent requesting exclusive advisory file claims.
    pub agent: String,
    /// Workspace-relative file paths to claim.
    pub paths: Vec<String>,
}

/// Parameters for the `release_files` MCP tool.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReleaseFilesParams {
    /// Agent releasing its file claims.
    pub agent: String,
    /// Optional subset of workspace-relative paths to release (omit or empty to release all).
    #[serde(default)]
    pub paths: Vec<String>,
}

/// Parameters for the security-guarded `read_file` MCP tool.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReadFileParams {
    /// Workspace-relative file path to inspect.
    pub path: String,
    /// Optional 1-based inclusive start line (default: `1`).
    #[serde(default)]
    pub start_line: Option<usize>,
    /// Optional 1-based inclusive end line (capped at 500 lines per call).
    #[serde(default)]
    pub end_line: Option<usize>,
}

/// Parameters for the security-guarded `grep_search` MCP tool.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct GrepSearchParams {
    /// Regular expression pattern to search for.
    pub pattern: String,
    /// Optional workspace-relative subdirectory or file to restrict the search.
    #[serde(default)]
    pub subpath: Option<String>,
    /// Optional maximum number of matches to return (default `50`, max `200`).
    #[serde(default)]
    pub max_matches: Option<usize>,
}

/// Parameters for the `.gitignore`-aware `list_directory` MCP tool.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ListDirectoryParams {
    /// Optional workspace-relative directory path (defaults to workspace root).
    #[serde(default)]
    pub subpath: Option<String>,
    /// Optional maximum traversal depth (default `3`, max `8`).
    #[serde(default)]
    pub max_depth: Option<usize>,
    /// Optional maximum entries returned (default `200`, max `500`).
    #[serde(default)]
    pub max_entries: Option<usize>,
}

/// Parameters for the staged in-memory `patch_file` MCP tool.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct PatchFileParams {
    /// Workspace-relative file path to patch (staged strictly in memory, never written straight to disk).
    pub path: String,
    /// Exact Search & Replace blocks to stage against the file.
    pub edits: Vec<PatchBlock>,
}

/// Parameters for the incremental Tree-sitter `repo_map` MCP tool.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct RepoMapParams {
    /// Optional UTF-8 byte budget for the rendered Repo Map (default `12288`, clamped `256..=16384`).
    #[serde(default)]
    pub max_bytes: Option<usize>,
    /// Optional subset of workspace-relative file paths to render symbol signatures for.
    #[serde(default)]
    pub files: Vec<String>,
    /// Whether to incrementally refresh changed workspace files before rendering (default `true`).
    #[serde(default)]
    pub refresh: Option<bool>,
}

/// Parameters for the human-in-the-loop `run_command` MCP tool.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct RunCommandParams {
    /// Name of the requesting agent.
    #[serde(default)]
    pub agent: Option<String>,
    /// Command string or executable to run (requires explicit user confirmation).
    pub command: String,
    /// Optional explicit argument vector.
    #[serde(default)]
    pub args: Vec<String>,
    /// Optional workspace-relative working directory (defaults to workspace root).
    #[serde(default)]
    pub working_dir: Option<String>,
    /// Optional short explanation shown in the user confirmation prompt.
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Serialize)]
struct AgentRosterEntry {
    name: String,
    role: String,
    provider: Option<String>,
    auth: String,
    allowed_in_orchestration: bool,
    claimed_files: Vec<String>,
}

#[derive(Serialize)]
struct ReadRoomMessageDto {
    seq: u64,
    author: String,
    content: String,
    depth: u32,
}

/// Embedded `rmcp` MCP server exposing the 6 multi-agent collaboration tools.
#[derive(Clone, Debug)]
pub struct RoomMcpServer {
    hub: Arc<RoomMcpHub>,
    #[allow(dead_code)]
    tool_router: ToolRouter<Self>,
}

impl RoomMcpServer {
    /// Creates a new [`RoomMcpServer`] attached to `hub`.
    #[must_use]
    pub fn new(hub: Arc<RoomMcpHub>) -> Self {
        Self {
            hub,
            tool_router: Self::tool_router(),
        }
    }
}

fn json_tool_result(value: &impl Serialize) -> Result<CallToolResult, McpError> {
    let text = serde_json::to_string(value)
        .map_err(|err| McpError::internal_error(format!("serialization error: {err}"), None))?;
    Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
}

#[tool_router]
impl RoomMcpServer {
    /// Lists all configured AI team members, their roles, Safe Mode eligibility, and claimed files.
    #[tool(
        description = "List agents in the current AI team, their roles, Safe Mode compliance status, and claimed files"
    )]
    async fn list_agents(&self) -> Result<CallToolResult, McpError> {
        let (team_name, mode, entries) = {
            let team = self
                .hub
                .team
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let claims = self
                .hub
                .claims
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let audit = team.audit_compliance(&self.hub.compliance);

            let entries: Vec<AgentRosterEntry> = team
                .members
                .iter()
                .zip(audit.iter())
                .map(|(m, rep)| AgentRosterEntry {
                    name: m.name.clone(),
                    role: m.role.clone(),
                    provider: m.provider.map(|p| p.binary_name().to_string()),
                    auth: m.auth.as_str().to_string(),
                    allowed_in_orchestration: rep.is_allowed_in_orchestration(),
                    claimed_files: claims.claims_by_agent(&m.name),
                })
                .collect();
            (team.name.clone(), team.mode.as_str().to_string(), entries)
        };

        json_tool_result(&serde_json::json!({
            "team": team_name,
            "mode": mode,
            "agents": entries,
        }))
    }

    /// Asks another compliant agent a question while enforcing self-delegation, depth, and compliance guards.
    #[tool(
        description = "Ask another compliant agent in the team a question (enforces Safe Mode compliance and delegation depth <= 3)"
    )]
    async fn ask_agent(
        &self,
        Parameters(params): Parameters<AskAgentParams>,
    ) -> Result<CallToolResult, McpError> {
        if eq_mention_token(&params.from_agent, &params.to_agent) {
            return Err(McpError::invalid_params(
                format!("self-delegation blocked for agent '{}'", params.from_agent),
                None,
            ));
        }

        let depth = params.depth.unwrap_or(1);
        let channel = params
            .channel
            .as_deref()
            .map(|c| c.trim().trim_start_matches('#'))
            .filter(|c| !c.is_empty())
            .unwrap_or("general")
            .to_string();

        let (target_role, max_depth) = {
            let team = self
                .hub
                .team
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let max_depth = team.limits.max_delegation_depth;
            if depth > max_depth {
                return Err(McpError::invalid_params(
                    format!("delegation depth {depth} exceeds max_delegation_depth {max_depth}"),
                    None,
                ));
            }
            let Some(member) = team.find_member(&params.to_agent) else {
                return Err(McpError::invalid_params(
                    format!("unknown target agent '{}'", params.to_agent),
                    None,
                ));
            };
            // Mandatory Compliance Guard audit before dispatching any delegation!
            let provider = verify_command_name(&member.command, member.provider)
                .map_err(|err| McpError::invalid_params(err.to_string(), None))?;
            validate_no_credential_access_or_spoofing(member.auth, &member.args, &member.env)
                .map_err(|err| McpError::invalid_params(err.to_string(), None))?;
            let decision = self.hub.compliance.evaluate_policy(provider, member.auth);
            if !decision.is_allowed() {
                return Err(McpError::invalid_params(
                    format!(
                        "target agent '{}' is blocked by mandatory Safe Mode policy: {decision:?}",
                        member.name
                    ),
                    None,
                ));
            }
            (member.role.clone(), max_depth)
        };

        let handler = self
            .hub
            .ask_handler
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();

        let Some(handler) = handler else {
            return Err(McpError::internal_error(
                "no live ask_agent handler attached to room hub",
                None,
            ));
        };

        self.hub
            .emit_event(RoomEvent::Delegated {
                channel: channel.clone(),
                from: params.from_agent.clone(),
                to: params.to_agent.clone(),
                depth,
            })
            .await;

        let policy = self.hub.security_policy();
        let redact = policy.redact_outgoing_secrets();
        let safe_prompt = if redact {
            SecretRedactor::redact(&params.prompt)
        } else {
            params.prompt.clone()
        };

        let raw_response = handler
            .ask_agent(
                &params.from_agent,
                &params.to_agent,
                &channel,
                &safe_prompt,
                depth,
            )
            .await
            .map_err(|err| McpError::internal_error(err.to_string(), None))?;

        let scrubbed_response = if redact {
            SecretRedactor::redact(&raw_response)
        } else {
            raw_response
        };
        let response =
            truncate_with_head_tail_summary(&scrubbed_response, MAX_TOOL_OUTPUT_BYTES).into_owned();
        let msg = {
            let mut ch_map = self
                .hub
                .channels
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let cap = self
                .hub
                .team
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .limits
                .max_messages_in_ram;
            let ctx = ensure_channel_bounded(&mut ch_map, &channel, cap);
            ctx.push(
                MessageAuthor::Agent {
                    name: params.to_agent.clone(),
                    role: target_role,
                },
                &response,
                depth,
                None,
            )
        };
        self.hub
            .emit_event(RoomEvent::MessagePosted {
                channel: channel.clone(),
                message: msg,
            })
            .await;

        json_tool_result(&serde_json::json!({
            "from": params.from_agent,
            "to": params.to_agent,
            "channel": channel,
            "depth": depth,
            "max_depth": max_depth,
            "response": response,
        }))
    }

    /// Posts a message into a channel's bounded timeline (max 500 messages in RAM).
    #[tool(description = "Post a message from an agent into a team chat room channel")]
    async fn post_to_room(
        &self,
        Parameters(params): Parameters<PostToRoomParams>,
    ) -> Result<CallToolResult, McpError> {
        if params.message.trim().is_empty() {
            return Err(McpError::invalid_params("message must not be empty", None));
        }

        let channel = params
            .channel
            .as_deref()
            .map(|c| c.trim().trim_start_matches('#'))
            .filter(|c| !c.is_empty())
            .unwrap_or("general")
            .to_string();

        let (role, cap) = {
            let team = self
                .hub
                .team
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let role = team
                .find_member(&params.agent)
                .map(|m| m.role.clone())
                .unwrap_or_else(|| "agent".to_string());
            (role, team.limits.max_messages_in_ram)
        };

        let policy = self.hub.security_policy();
        let scrubbed_message = if policy.redact_outgoing_secrets() {
            SecretRedactor::redact(&params.message)
        } else {
            params.message.clone()
        };
        let bounded_message =
            truncate_with_head_tail_summary(&scrubbed_message, MAX_TOOL_OUTPUT_BYTES).into_owned();
        let (msg, in_ram_count) = {
            let mut ch_map = self
                .hub
                .channels
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let ctx = ensure_channel_bounded(&mut ch_map, &channel, cap);
            let msg = ctx.push(
                MessageAuthor::Agent {
                    name: params.agent.clone(),
                    role,
                },
                bounded_message,
                0,
                None,
            );
            (msg, ctx.messages().len())
        };

        let seq = msg.seq;
        self.hub
            .emit_event(RoomEvent::MessagePosted {
                channel: channel.clone(),
                message: msg,
            })
            .await;

        json_tool_result(&serde_json::json!({
            "channel": channel,
            "seq": seq,
            "in_ram_count": in_ram_count,
        }))
    }

    /// Reads the most recent messages from an isolated team channel.
    #[tool(description = "Read recent messages from a specific team chat room channel")]
    async fn read_room(
        &self,
        Parameters(params): Parameters<ReadRoomParams>,
    ) -> Result<CallToolResult, McpError> {
        let channel = params
            .channel
            .as_deref()
            .map(|c| c.trim().trim_start_matches('#'))
            .filter(|c| !c.is_empty())
            .unwrap_or("general")
            .to_string();
        let limit = params.limit.unwrap_or(20).clamp(1, 50);

        let (evicted_count, messages) = {
            let ch_map = self
                .hub
                .channels
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match ch_map.get(&channel.to_lowercase()) {
                Some(ctx) => {
                    let skip = ctx.messages().len().saturating_sub(limit);
                    let list: Vec<ReadRoomMessageDto> = ctx
                        .messages()
                        .iter()
                        .skip(skip)
                        .map(|m| {
                            let author = match &m.author {
                                MessageAuthor::User(u) => format!("user:{u}"),
                                MessageAuthor::Agent { name, role } => format!("{name} ({role})"),
                                MessageAuthor::System => "system".to_string(),
                            };
                            ReadRoomMessageDto {
                                seq: m.seq,
                                author,
                                content: truncate_with_head_tail_summary(
                                    &m.content,
                                    MAX_TOOL_OUTPUT_BYTES,
                                )
                                .into_owned(),
                                depth: m.depth,
                            }
                        })
                        .collect();
                    (ctx.evicted_count(), list)
                }
                None => (0, Vec::new()),
            }
        };

        json_tool_result(&serde_json::json!({
            "channel": channel,
            "evicted_count": evicted_count,
            "messages": messages,
        }))
    }

    /// Acquires exclusive advisory file locks so concurrent agents avoid clobbering edits.
    #[tool(description = "Claim exclusive advisory locks on workspace file paths before editing")]
    async fn claim_files(
        &self,
        Parameters(params): Parameters<ClaimFilesParams>,
    ) -> Result<CallToolResult, McpError> {
        let policy = self.hub.security_policy();
        let workspace_root = self
            .hub
            .workspace_root
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();

        let mut allowed_paths = Vec::with_capacity(params.paths.len());
        let mut blocked_conflicts = Vec::new();
        for path in &params.paths {
            let check_target = workspace_root
                .as_ref()
                .map_or_else(|| PathBuf::from(path), |root| root.join(path));
            if let Err(reason) = policy.check_path(workspace_root.as_deref(), &check_target) {
                blocked_conflicts.push(FileClaimConflict {
                    path: path.clone(),
                    owner: format!("security-policy-blocked: {reason}"),
                });
            } else {
                allowed_paths.push(path.clone());
            }
        }

        let mut outcome = self
            .hub
            .claims
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .claim_files(&params.agent, &allowed_paths);
        outcome.conflicts.extend(blocked_conflicts);

        json_tool_result(&serde_json::json!({
            "agent": params.agent,
            "claimed": outcome.claimed,
            "conflicts": outcome.conflicts,
        }))
    }

    /// Releases advisory file locks previously claimed by the calling agent.
    #[tool(
        description = "Release advisory file locks owned by the calling agent (omit paths to release all)"
    )]
    async fn release_files(
        &self,
        Parameters(params): Parameters<ReleaseFilesParams>,
    ) -> Result<CallToolResult, McpError> {
        let released = self
            .hub
            .claims
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .release_files(&params.agent, &params.paths);

        json_tool_result(&serde_json::json!({
            "agent": params.agent,
            "released": released,
        }))
    }

    /// Streams a line range from a workspace file after enforcing [`SecurityPolicy`].
    #[tool(
        description = "Read a line range from a workspace file (blocks sensitive files like .env, *.pem, *.key, credentials, and SSH keys by default)"
    )]
    async fn read_file(
        &self,
        Parameters(params): Parameters<ReadFileParams>,
    ) -> Result<CallToolResult, McpError> {
        let workspace_root = self
            .hub
            .workspace_root
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .ok_or_else(|| {
                McpError::internal_error("workspace_root is not configured on MCP hub", None)
            })?;
        let policy = self.hub.security_policy();
        let staged_diffs = self.hub.staged_diffs();
        let path = params.path;
        let start_line = params.start_line;
        let end_line = params.end_line;

        let result = tokio::task::spawn_blocking(move || {
            let store = staged_diffs
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            safe_read_file_lines_with_staged(
                &workspace_root,
                &path,
                start_line,
                end_line,
                &policy,
                Some(&store),
            )
        })
        .await
        .map_err(|err| McpError::internal_error(format!("read_file worker panicked: {err}"), None))?
        .map_err(|err| McpError::invalid_params(err.to_string(), None))?;

        json_tool_result(&result)
    }

    /// Lists workspace files respecting `.gitignore` (via `ignore`) and [`SecurityPolicy`].
    #[tool(
        description = "List workspace files and directories respecting .gitignore while excluding sensitive files"
    )]
    async fn list_directory(
        &self,
        Parameters(params): Parameters<ListDirectoryParams>,
    ) -> Result<CallToolResult, McpError> {
        let workspace_root = self
            .hub
            .workspace_root
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .ok_or_else(|| {
                McpError::internal_error("workspace_root is not configured on MCP hub", None)
            })?;
        let policy = self.hub.security_policy();
        let subpath = params.subpath;
        let max_depth = params.max_depth;
        let max_entries = params.max_entries;

        let result = tokio::task::spawn_blocking(move || {
            safe_list_directory(
                &workspace_root,
                subpath.as_deref(),
                max_depth,
                max_entries,
                &policy,
            )
        })
        .await
        .map_err(|err| {
            McpError::internal_error(format!("list_directory worker panicked: {err}"), None)
        })?
        .map_err(|err| McpError::invalid_params(err.to_string(), None))?;

        json_tool_result(&result)
    }

    /// Stages exact Search & Replace edits strictly in memory (never writes straight to disk)
    /// and runs instant incremental syntax checks fed back to the caller.
    #[tool(
        description = "Stage exact Search & Replace edits in memory for user inline diff approval and return immediate syntax/LSP diagnostics"
    )]
    async fn patch_file(
        &self,
        Parameters(params): Parameters<PatchFileParams>,
    ) -> Result<CallToolResult, McpError> {
        let workspace_root = self
            .hub
            .workspace_root
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .ok_or_else(|| {
                McpError::internal_error("workspace_root is not configured on MCP hub", None)
            })?;
        let policy = self.hub.security_policy();
        let staged_diffs = self.hub.staged_diffs();
        let repo_map = self.hub.repo_map();
        let path = params.path;
        let edits = params.edits;

        let redact = policy.redact_outgoing_secrets();
        let (stage_res, diagnostics) = tokio::task::spawn_blocking(move || {
            let resolved = resolve_workspace_path(&workspace_root, &path)?;
            let (mut stage_res, staged_text_opt) = {
                let mut store = staged_diffs
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let stage_res = store.stage_patch(&workspace_root, &path, &edits, None, &policy)?;
                let staged_text = store.staged_text_for(&resolved).map(str::to_owned);
                (stage_res, staged_text)
            };
            if redact {
                stage_res.diff_preview = SecretRedactor::redact(&stage_res.diff_preview);
            }
            let _ = repo_map.on_file_modified(
                &workspace_root,
                &resolved,
                staged_text_opt.as_deref(),
                &policy,
            );
            let mut diagnostics = match staged_text_opt {
                Some(text) => TreeSitterDiagnosticChecker.check(&workspace_root, &resolved, &text),
                None => Vec::new(),
            };
            if redact {
                for d in &mut diagnostics {
                    d.message = SecretRedactor::redact(&d.message);
                }
            }
            Ok::<_, AgentsError>((stage_res, diagnostics))
        })
        .await
        .map_err(|err| McpError::internal_error(format!("patch_file worker panicked: {err}"), None))?
        .map_err(|err| McpError::invalid_params(err.to_string(), None))?;

        json_tool_result(&serde_json::json!({
            "path": stage_res.path,
            "blocks_applied": stage_res.blocks_applied,
            "replacements": stage_res.replacements,
            "pending_hunks": stage_res.pending_hunks,
            "diff_preview": stage_res.diff_preview,
            "diagnostics": diagnostics,
        }))
    }

    /// Searches workspace files via streaming regex while skipping sensitive files protected by [`SecurityPolicy`].
    #[tool(
        description = "Search workspace files with a regex while automatically skipping sensitive files (.env, *.pem, *.key, credentials, SSH keys)"
    )]
    async fn grep_search(
        &self,
        Parameters(params): Parameters<GrepSearchParams>,
    ) -> Result<CallToolResult, McpError> {
        let workspace_root = self
            .hub
            .workspace_root
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .ok_or_else(|| {
                McpError::internal_error("workspace_root is not configured on MCP hub", None)
            })?;
        let policy = self.hub.security_policy();
        let pattern = params.pattern;
        let subpath = params.subpath;
        let max_matches = params.max_matches;

        let result = tokio::task::spawn_blocking(move || {
            safe_grep_search(
                &workspace_root,
                &pattern,
                subpath.as_deref(),
                max_matches,
                &policy,
            )
        })
        .await
        .map_err(|err| {
            McpError::internal_error(format!("grep_search worker panicked: {err}"), None)
        })?
        .map_err(|err| McpError::invalid_params(err.to_string(), None))?;

        json_tool_result(&result)
    }

    /// Runs a shell command inside the workspace ONLY after explicit human-in-the-loop UI confirmation.
    #[tool(
        description = "Execute a shell command in the workspace after explicit user confirmation showing exact working directory and command"
    )]
    async fn run_command(
        &self,
        Parameters(params): Parameters<RunCommandParams>,
    ) -> Result<CallToolResult, McpError> {
        let workspace_root = self
            .hub
            .workspace_root
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .ok_or_else(|| {
                McpError::internal_error("workspace_root is not configured on MCP hub", None)
            })?;

        let gate = self
            .hub
            .shell_gate
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .ok_or_else(|| {
                McpError::invalid_params(
                    "run_command denied: human-in-the-loop execution gate is not attached",
                    None,
                )
            })?;

        let effective_cwd = match params.working_dir.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(rel) => resolve_workspace_path(&workspace_root, rel)
                .map_err(|err| McpError::invalid_params(err.to_string(), None))?,
            None => workspace_root,
        };

        let agent_name = params
            .agent
            .filter(|a| !a.trim().is_empty())
            .unwrap_or_else(|| "agent".to_owned());

        let output = gate
            .request_and_execute(
                agent_name,
                effective_cwd,
                params.command,
                params.args,
                params.reason,
                None,
            )
            .await
            .map_err(|err| McpError::invalid_params(err.to_string(), None))?;

        json_tool_result(&output)
    }

    /// Returns a token-efficient, incrementally cached Tree-sitter Repo Map of public/key workspace
    /// symbol signatures while enforcing `.gitignore` and [`SecurityPolicy`].
    #[tool(
        description = "Return a compact incremental Tree-sitter Repo Map of workspace public symbol signatures (skips .gitignore and SecurityPolicy-blocked files)"
    )]
    async fn repo_map(
        &self,
        Parameters(params): Parameters<RepoMapParams>,
    ) -> Result<CallToolResult, McpError> {
        let workspace_root = self
            .hub
            .workspace_root
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .ok_or_else(|| {
                McpError::internal_error("workspace_root is not configured on MCP hub", None)
            })?;
        let policy = self.hub.security_policy();
        let repo_map = self.hub.repo_map();
        let budget = params
            .max_bytes
            .unwrap_or(DEFAULT_PLANNER_MAP_BYTES)
            .clamp(256, DEFAULT_REPO_MAP_MAX_BYTES);
        let should_refresh = params.refresh.unwrap_or(true);
        let files = params.files;

        let (rendered, stats) = tokio::task::spawn_blocking(move || {
            if should_refresh || repo_map.stats().tracked_files == 0 {
                let _ = repo_map.refresh(&workspace_root, &policy);
            }
            let raw = if files.is_empty() {
                repo_map.render_for_planner(budget)
            } else {
                let refs: Vec<&str> = files.iter().map(String::as_str).collect();
                repo_map.render_for_files(&refs, budget)
            };
            let cleaned = if policy.redact_outgoing_secrets() {
                let redacted = SecretRedactor::redact(&raw);
                truncate_with_head_tail_summary(&redacted, budget).into_owned()
            } else {
                raw
            };
            let stats = repo_map.stats();
            (cleaned, stats)
        })
        .await
        .map_err(|err| McpError::internal_error(format!("repo_map worker panicked: {err}"), None))?;

        json_tool_result(&serde_json::json!({
            "repo_map": rendered,
            "bytes": rendered.len(),
            "max_bytes": budget,
            "stats": {
                "tracked_files": stats.tracked_files,
                "total_symbols": stats.total_symbols,
                "parse_count": stats.parse_count,
                "cache_hits": stats.cache_hits,
                "estimated_bytes": stats.estimated_bytes,
            },
        }))
    }
}

#[allow(unknown_lints)]
#[allow(clippy::unused_async_trait_impl)]
#[tool_handler]
impl ServerHandler for RoomMcpServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(
                EMBEDDED_MCP_SERVER_NAME,
                env!("CARGO_PKG_VERSION"),
            ))
            .with_protocol_version(ProtocolVersion::V_2024_11_05)
            .with_instructions(
                "Vimrs embedded AI Team room server: coordinate via list_agents, ask_agent, post_to_room, read_room, claim_files, release_files, repo_map, read_file, list_directory, grep_search, patch_file (staged diff + diagnostics), and human-approved run_command.",
            )
    }
}

/// Embedded loopback TCP host serving [`RoomMcpServer`] with **0% idle CPU** and mandatory
/// per-session random bearer token authentication.
///
/// Dropping [`EmbeddedMcpHost`] aborts its accept loop cleanly.
pub struct EmbeddedMcpHost {
    local_addr: SocketAddr,
    auth_token: Arc<String>,
    accept_task: JoinHandle<()>,
}

impl std::fmt::Debug for EmbeddedMcpHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EmbeddedMcpHost")
            .field("local_addr", &self.local_addr)
            .field("auth_token", &"[REDACTED]")
            .finish_non_exhaustive()
    }
}

impl Drop for EmbeddedMcpHost {
    fn drop(&mut self) {
        self.accept_task.abort();
    }
}

impl EmbeddedMcpHost {
    /// Starts an authenticated embedded `rmcp` MCP server listening on `127.0.0.1:0` (localhost only).
    ///
    /// Every incoming connection must present the per-session bearer token exposed by
    /// [`Self::auth_token`] (via `Authorization: Bearer <token>`). Unauthorized HTTP requests and
    /// unauthenticated raw TCP connections are immediately rejected with `401 Unauthorized`.
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError::Io`] if binding the loopback socket fails.
    pub async fn start_loopback(hub: Arc<RoomMcpHub>) -> Result<Self, AgentsError> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let local_addr = listener.local_addr()?;
        let auth_token = Arc::new(generate_session_bearer_token());
        let expected_token = Arc::clone(&auth_token);

        let accept_task = tokio::spawn(async move {
            while let Ok((stream, _peer)) = listener.accept().await {
                let hub_clone = Arc::clone(&hub);
                let token_clone = Arc::clone(&expected_token);
                tokio::spawn(async move {
                    handle_authenticated_loopback_connection(stream, hub_clone, &token_clone).await;
                });
            }
        });

        Ok(Self {
            local_addr,
            auth_token,
            accept_task,
        })
    }

    /// Returns the bound `127.0.0.1:<port>` address of this embedded MCP host.
    #[must_use]
    pub const fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Returns the per-session random bearer token required to authenticate clients connecting
    /// to this loopback MCP host.
    #[must_use]
    pub fn auth_token(&self) -> &str {
        self.auth_token.as_str()
    }

    /// Builds an ACP `session/new` `McpServer::Stdio` descriptor pointing at a stdio bridge
    /// command (e.g. `vimrs --mcp-bridge 127.0.0.1:<port>`) with the session bearer token passed
    /// securely via [`MCP_AUTH_TOKEN_ENV`] (never in process CLI arguments).
    #[must_use]
    pub fn acp_stdio_server(
        &self,
        bridge_executable: impl Into<PathBuf>,
        mut prefix_args: Vec<String>,
    ) -> AcpMcpServer {
        prefix_args.push(self.local_addr.to_string());
        AcpMcpServer::Stdio(
            McpServerStdio::new(EMBEDDED_MCP_SERVER_NAME, bridge_executable)
                .args(prefix_args)
                .env(vec![EnvVariable::new(
                    MCP_AUTH_TOKEN_ENV,
                    self.auth_token.as_str(),
                )]),
        )
    }

    /// Shuts down the embedded loopback listener immediately.
    pub fn shutdown(self) {
        self.accept_task.abort();
    }
}

/// Opens an authenticated loopback TCP stream to [`EmbeddedMcpHost`] using `auth_token`
/// (`Authorization: Bearer <token>\r\n` preamble), ready for `rmcp` JSON-RPC framing.
///
/// # Errors
///
/// Returns [`AgentsError::Config`] for non-loopback addresses or empty tokens, or
/// [`AgentsError::Io`] on socket failure.
pub async fn connect_authenticated_stream(
    addr: SocketAddr,
    auth_token: &str,
) -> Result<TcpStream, AgentsError> {
    if !addr.ip().is_loopback() {
        return Err(AgentsError::Config(format!(
            "MCP loopback client only permits loopback addresses, refused {addr}"
        )));
    }
    let token = auth_token.trim();
    if token.is_empty() || token.contains('\r') || token.contains('\n') {
        return Err(AgentsError::Config(
            "MCP auth token must be a non-empty single-line bearer secret".to_owned(),
        ));
    }
    let mut stream = TcpStream::connect(addr).await?;
    let preamble = format!("Authorization: Bearer {token}\r\n");
    stream.write_all(preamble.as_bytes()).await?;
    stream.flush().await?;
    Ok(stream)
}

/// Bridges stdin/stdout JSON-RPC lines to a running local [`EmbeddedMcpHost`] at `addr`,
/// reading the required bearer token from [`MCP_AUTH_TOKEN_ENV`].
///
/// # Errors
///
/// Returns [`AgentsError::PermissionDenied`] if [`MCP_AUTH_TOKEN_ENV`] is unset, or
/// [`AgentsError::Io`] / [`AgentsError::Config`] if connecting or forwarding stdio fails.
pub async fn serve_stdio_bridge(addr: SocketAddr) -> Result<(), AgentsError> {
    let token = std::env::var(MCP_AUTH_TOKEN_ENV).map_err(|_| {
        AgentsError::PermissionDenied(format!(
            "MCP stdio bridge requires session bearer token in {MCP_AUTH_TOKEN_ENV}"
        ))
    })?;
    serve_stdio_bridge_with_token(addr, &token).await
}

/// Bridges stdin/stdout JSON-RPC lines to a running local [`EmbeddedMcpHost`] at `addr`
/// authenticating with explicit bearer `auth_token`.
///
/// # Errors
///
/// Returns [`AgentsError::Config`] or [`AgentsError::Io`] if connecting or forwarding fails.
pub async fn serve_stdio_bridge_with_token(
    addr: SocketAddr,
    auth_token: &str,
) -> Result<(), AgentsError> {
    let mut stream = connect_authenticated_stream(addr, auth_token).await?;
    let (mut tcp_read, mut tcp_write) = stream.split();
    let mut stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();

    let to_server = tokio::io::copy(&mut stdin, &mut tcp_write);
    let to_client = tokio::io::copy(&mut tcp_read, &mut stdout);
    let _ = tokio::try_join!(to_server, to_client)?;
    Ok(())
}

fn ensure_channel_bounded<'a>(
    ch_map: &'a mut HashMap<String, ChannelContext>,
    channel_display: &str,
    cap: usize,
) -> &'a mut ChannelContext {
    let key = channel_display.to_lowercase();
    if !ch_map.contains_key(&key) {
        while ch_map.len() >= MAX_MCP_CHANNELS {
            let victim = ch_map
                .iter()
                .filter(|(k, _)| k.as_str() != "general")
                .min_by(|(ka, ca), (kb, cb)| {
                    let seq_a = ca.messages().back().map_or(0, |m| m.seq);
                    let seq_b = cb.messages().back().map_or(0, |m| m.seq);
                    seq_a
                        .cmp(&seq_b)
                        .then_with(|| ca.messages().len().cmp(&cb.messages().len()))
                        .then_with(|| ka.cmp(kb))
                })
                .map(|(k, _)| k.clone());
            match victim {
                Some(v) => {
                    ch_map.remove(&v);
                }
                None => break,
            }
        }
        ch_map.insert(
            key.clone(),
            ChannelContext::new(channel_display.to_owned(), cap),
        );
    }
    ch_map
        .entry(key)
        .or_insert_with(|| ChannelContext::new(channel_display.to_owned(), cap))
}

fn generate_session_bearer_token() -> String {
    let mut bytes = [0u8; 32];
    let filled_from_os = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut bytes))
        .is_ok();
    if !filled_from_os {
        let now_nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0u128, |d| d.as_nanos());
        let pid = std::process::id();
        let inst = Instant::now();
        for chunk in bytes.as_chunks_mut::<8>().0 {
            let state = RandomState::new();
            let mut hasher = state.build_hasher();
            hasher.write_u128(now_nanos);
            hasher.write_u32(pid);
            hasher.write_u64(TOKEN_NONCE_COUNTER.fetch_add(1, Ordering::Relaxed));
            hasher.write_u128(inst.elapsed().as_nanos());
            chunk.copy_from_slice(&hasher.finish().to_le_bytes());
        }
    }

    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for b in bytes {
        out.push(char::from(HEX[usize::from(b >> 4)]));
        out.push(char::from(HEX[usize::from(b & 0x0f)]));
    }
    out
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn extract_bearer_token(header_value: &str) -> Option<&str> {
    let trimmed = header_value.trim();
    let (scheme, rest) = trimmed.split_once(char::is_whitespace)?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = rest.trim();
    if token.is_empty() {
        None
    } else {
        Some(token)
    }
}

fn looks_like_http_request(buf: &[u8]) -> bool {
    const METHODS: &[&[u8]] = &[
        b"GET ",
        b"POST ",
        b"PUT ",
        b"DELETE ",
        b"HEAD ",
        b"OPTIONS ",
        b"PATCH ",
        b"CONNECT ",
    ];
    METHODS.iter().any(|m| buf.starts_with(m))
}

async fn reject_unauthorized(stream: &mut TcpStream) {
    let _ = stream.write_all(HTTP_401_RESPONSE).await;
    let _ = stream.shutdown().await;
}

async fn handle_authenticated_loopback_connection(
    mut stream: TcpStream,
    hub: Arc<RoomMcpHub>,
    expected_token: &str,
) {
    let mut buf = Vec::with_capacity(512);
    let mut tmp = [0u8; 1024];

    let read_result = tokio::time::timeout(MCP_AUTH_HANDSHAKE_TIMEOUT, async {
        loop {
            let n = stream.read(&mut tmp).await?;
            if n == 0 {
                return Ok::<_, std::io::Error>(());
            }
            buf.extend_from_slice(&tmp[..n]);
            if buf.len() > MAX_MCP_AUTH_HEADER_BYTES {
                return Ok(());
            }
            if looks_like_http_request(&buf) {
                if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    return Ok(());
                }
            } else if buf.contains(&b'\n') {
                return Ok(());
            }
        }
    })
    .await;

    if read_result.is_err() || buf.is_empty() || buf.len() > MAX_MCP_AUTH_HEADER_BYTES {
        reject_unauthorized(&mut stream).await;
        return;
    }

    if looks_like_http_request(&buf) {
        let Some(header_end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
            reject_unauthorized(&mut stream).await;
            return;
        };
        let header_block = String::from_utf8_lossy(&buf[..header_end]);
        let authorized = header_block.lines().skip(1).any(|line| {
            let Some((name, value)) = line.split_once(':') else {
                return false;
            };
            name.trim().eq_ignore_ascii_case("authorization")
                && extract_bearer_token(value)
                    .is_some_and(|tok| constant_time_eq(tok.as_bytes(), expected_token.as_bytes()))
        });
        if authorized {
            let _ = stream.write_all(HTTP_200_AUTH_OK_RESPONSE).await;
            let _ = stream.shutdown().await;
        } else {
            reject_unauthorized(&mut stream).await;
        }
        return;
    }

    let Some(nl_pos) = buf.iter().position(|&b| b == b'\n') else {
        reject_unauthorized(&mut stream).await;
        return;
    };
    let first_line = String::from_utf8_lossy(&buf[..nl_pos]);
    let trimmed_line = first_line.trim_end_matches('\r');
    let authorized = trimmed_line.split_once(':').is_some_and(|(name, value)| {
        name.trim().eq_ignore_ascii_case("authorization")
            && extract_bearer_token(value)
                .is_some_and(|tok| constant_time_eq(tok.as_bytes(), expected_token.as_bytes()))
    });

    if !authorized {
        reject_unauthorized(&mut stream).await;
        return;
    }

    let leftover = buf.split_off(nl_pos + 1);
    let prefixed = PrefixedTcpStream {
        prefix: leftover,
        offset: 0,
        inner: stream,
    };
    let server = RoomMcpServer::new(hub);
    if let Ok(running) = server.serve(prefixed).await {
        let _ = running.waiting().await;
    }
}

struct PrefixedTcpStream {
    prefix: Vec<u8>,
    offset: usize,
    inner: TcpStream,
}

impl AsyncRead for PrefixedTcpStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.offset < self.prefix.len() {
            let remaining = &self.prefix[self.offset..];
            let to_copy = remaining.len().min(buf.remaining());
            buf.put_slice(&remaining[..to_copy]);
            self.offset = self.offset.saturating_add(to_copy);
            if self.offset >= self.prefix.len() {
                self.prefix.clear();
                self.prefix.shrink_to_fit();
            }
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for PrefixedTcpStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use rmcp::model::CallToolRequestParams;

    use super::*;
    use crate::compliance::PolicyTable;

    fn sample_hub() -> Arc<RoomMcpHub> {
        let team = TeamConfig::from_toml(
            r##"
name = "mcp-squad"
mode = "lead"
[[members]]
name = "codex"
role = "lead"
provider = "codex"
auth = "chatgpt"
[[members]]
name = "opencode"
role = "reviewer"
provider = "opencode"
auth = "other"
[[members]]
name = "claude-sub"
role = "tester"
provider = "claude"
auth = "subscription"
[[channels]]
name = "general"
[[channels]]
name = "review"
"##,
        )
        .expect("valid team");
        let guard = Arc::new(ComplianceGuard::new(
            PolicyTable::bundled_default().expect("policies"),
        ));
        Arc::new(RoomMcpHub::new(team, guard))
    }

    struct EchoAskHandler;

    impl AskAgentHandler for EchoAskHandler {
        fn ask_agent<'a>(
            &'a self,
            from_agent: &'a str,
            to_agent: &'a str,
            channel: &'a str,
            prompt: &'a str,
            depth: u32,
        ) -> BoxFuture<'a, Result<String, AgentsError>> {
            let reply = format!("reply({to_agent} <- {from_agent} #{channel} d{depth}): {prompt}");
            Box::pin(async move { Ok(reply) })
        }
    }

    fn extract_tool_json(result: &CallToolResult) -> serde_json::Value {
        let text = result
            .content
            .first()
            .and_then(|c| c.as_text())
            .map(|t| t.text.as_str())
            .expect("tool result text content");
        serde_json::from_str(text).expect("valid JSON tool payload")
    }

    fn tool_call_params(name: &'static str, args: serde_json::Value) -> CallToolRequestParams {
        let mut params = CallToolRequestParams::new(name);
        if let serde_json::Value::Object(map) = args {
            params = params.with_arguments(map);
        }
        params
    }

    #[tokio::test]
    async fn embedded_rmcp_server_exposes_and_executes_all_six_tools_over_loopback() {
        let hub = sample_hub();
        hub.set_ask_handler(Arc::new(EchoAskHandler));

        let host = EmbeddedMcpHost::start_loopback(Arc::clone(&hub))
            .await
            .expect("start loopback MCP host");
        assert!(host.local_addr().ip().is_loopback());

        // Connect an authenticated REAL rmcp client over loopback TCP.
        let stream = connect_authenticated_stream(host.local_addr(), host.auth_token())
            .await
            .expect("connect authenticated loopback MCP host");
        let client = ().serve(stream).await.expect("MCP initialize handshake");

        // 1. Verify all 6 tools are advertised via `tools/list`.
        let tools = client.list_tools(None).await.expect("list_tools");
        let names: Vec<&str> = tools.tools.iter().map(|t| t.name.as_ref()).collect();
        for expected in [
            "list_agents",
            "ask_agent",
            "post_to_room",
            "read_room",
            "claim_files",
            "release_files",
        ] {
            assert!(
                names.contains(&expected),
                "expected MCP tool '{expected}' in {names:?}"
            );
        }

        // 2. list_agents
        let roster = extract_tool_json(
            &client
                .call_tool(tool_call_params("list_agents", serde_json::json!({})))
                .await
                .expect("list_agents"),
        );
        assert_eq!(roster["team"], "mcp-squad");
        assert_eq!(roster["agents"].as_array().expect("agents array").len(), 3);
        assert_eq!(roster["agents"][0]["allowed_in_orchestration"], true);
        assert_eq!(roster["agents"][2]["allowed_in_orchestration"], false); // claude-sub blocked!

        // 3. post_to_room & read_room (isolated per channel)
        let posted = extract_tool_json(
            &client
                .call_tool(tool_call_params(
                    "post_to_room",
                    serde_json::json!({
                        "agent": "codex",
                        "channel": "review",
                        "message": "PR #12 ready for review"
                    }),
                ))
                .await
                .expect("post_to_room"),
        );
        assert_eq!(posted["channel"], "review");
        assert_eq!(posted["seq"], 1);

        let read_review = extract_tool_json(
            &client
                .call_tool(tool_call_params(
                    "read_room",
                    serde_json::json!({ "channel": "review", "limit": 10 }),
                ))
                .await
                .expect("read_room"),
        );
        assert_eq!(
            read_review["messages"][0]["content"],
            "PR #12 ready for review"
        );

        let read_general = extract_tool_json(
            &client
                .call_tool(tool_call_params(
                    "read_room",
                    serde_json::json!({ "channel": "general", "limit": 10 }),
                ))
                .await
                .expect("read_room general"),
        );
        assert_eq!(
            read_general["messages"].as_array().expect("messages").len(),
            0
        );

        // 4. claim_files & conflict detection & release_files
        let claim1 = extract_tool_json(
            &client
                .call_tool(tool_call_params(
                    "claim_files",
                    serde_json::json!({
                        "agent": "codex",
                        "paths": ["src/main.rs", "crates/agents/src/mcp.rs"]
                    }),
                ))
                .await
                .expect("claim_files codex"),
        );
        assert_eq!(claim1["claimed"].as_array().expect("claimed").len(), 2);
        assert_eq!(claim1["conflicts"].as_array().expect("conflicts").len(), 0);

        // Second agent tries to claim already-claimed file -> conflict!
        let claim2 = extract_tool_json(
            &client
                .call_tool(tool_call_params(
                    "claim_files",
                    serde_json::json!({
                        "agent": "opencode",
                        "paths": ["src/main.rs", "README.md", "../outside.rs"]
                    }),
                ))
                .await
                .expect("claim_files opencode"),
        );
        assert_eq!(claim2["claimed"], serde_json::json!(["README.md"]));
        assert_eq!(claim2["conflicts"].as_array().expect("conflicts").len(), 2);
        assert_eq!(claim2["conflicts"][0]["owner"], "codex");

        // opencode CANNOT release codex's claim; codex releases its own.
        let bad_release = extract_tool_json(
            &client
                .call_tool(tool_call_params(
                    "release_files",
                    serde_json::json!({ "agent": "opencode", "paths": ["src/main.rs"] }),
                ))
                .await
                .expect("release_files unauthorized"),
        );
        assert_eq!(bad_release["released"], serde_json::json!([]));

        let good_release = extract_tool_json(
            &client
                .call_tool(tool_call_params(
                    "release_files",
                    serde_json::json!({ "agent": "codex", "paths": ["src/main.rs"] }),
                ))
                .await
                .expect("release_files codex"),
        );
        assert_eq!(good_release["released"], serde_json::json!(["src/main.rs"]));

        // 5. ask_agent works for compliant target, blocks self-delegation, depth > 3, and blocked claude-sub!
        let ask_ok = extract_tool_json(
            &client
                .call_tool(tool_call_params(
                    "ask_agent",
                    serde_json::json!({
                        "from_agent": "codex",
                        "to_agent": "opencode",
                        "channel": "review",
                        "prompt": "please check diff",
                        "depth": 1
                    }),
                ))
                .await
                .expect("ask_agent compliant"),
        );
        assert_eq!(
            ask_ok["response"],
            "reply(opencode <- codex #review d1): please check diff"
        );

        // Blocked by Compliance Guard (claude-sub).
        let ask_blocked = client
            .call_tool(tool_call_params(
                "ask_agent",
                serde_json::json!({
                    "from_agent": "codex",
                    "to_agent": "claude-sub",
                    "prompt": "run tests"
                }),
            ))
            .await;
        assert!(
            ask_blocked.is_err(),
            "claude-sub must be blocked via MCP ask_agent"
        );

        // Blocked by max delegation depth (> 3).
        let ask_too_deep = client
            .call_tool(tool_call_params(
                "ask_agent",
                serde_json::json!({
                    "from_agent": "codex",
                    "to_agent": "opencode",
                    "prompt": "deep chain",
                    "depth": 4
                }),
            ))
            .await;
        assert!(
            ask_too_deep.is_err(),
            "depth 4 must be blocked via MCP ask_agent"
        );

        // Blocked by self-delegation guard.
        let ask_self = client
            .call_tool(tool_call_params(
                "ask_agent",
                serde_json::json!({
                    "from_agent": "codex",
                    "to_agent": "codex",
                    "prompt": "loop"
                }),
            ))
            .await;
        assert!(
            ask_self.is_err(),
            "self-delegation must be blocked via MCP ask_agent"
        );

        let _ = client.cancel().await;
        host.shutdown();
    }

    #[tokio::test]
    async fn embedded_mcp_guards_read_file_grep_search_and_human_approved_run_command() {
        use crate::exec_gate::ShellApprovalDecision;

        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("canonicalize tempdir");
        std::fs::write(root.join(".env"), "SECRET_NEEDLE=super_secret_value\n").expect("write .env");
        std::fs::create_dir_all(root.join("src")).expect("mkdir src");
        std::fs::write(root.join("src/lib.rs"), "pub const NEEDLE: &str = \"SECRET_NEEDLE\";\n")
            .expect("write src/lib.rs");

        let hub = sample_hub();
        hub.set_workspace_root(root.clone());

        let host = EmbeddedMcpHost::start_loopback(Arc::clone(&hub))
            .await
            .expect("bind mcp host");
        let stream = connect_authenticated_stream(host.local_addr(), host.auth_token())
            .await
            .expect("connect authenticated mcp host");
        let client = ().serve(stream).await.expect("mcp handshake");

        // 1. read_file blocks .env and allows src/lib.rs.
        let blocked_env = client
            .call_tool(tool_call_params(
                "read_file",
                serde_json::json!({ "path": ".env" }),
            ))
            .await;
        assert!(blocked_env.is_err(), "MCP read_file must block .env");

        let ok_src = extract_tool_json(
            &client
                .call_tool(tool_call_params(
                    "read_file",
                    serde_json::json!({ "path": "src/lib.rs", "start_line": 1, "end_line": 10 }),
                ))
                .await
                .expect("read_file src/lib.rs"),
        );
        assert!(ok_src["content"].as_str().expect("content").contains("NEEDLE"));

        // 2. grep_search skips .env and only returns src/lib.rs.
        let grep = extract_tool_json(
            &client
                .call_tool(tool_call_params(
                    "grep_search",
                    serde_json::json!({ "pattern": "SECRET_NEEDLE" }),
                ))
                .await
                .expect("grep_search"),
        );
        assert_eq!(grep["matches"].as_array().expect("matches").len(), 1);
        assert_eq!(grep["matches"][0]["path"], "src/lib.rs");
        assert!(grep["sensitive_files_skipped"].as_u64().expect("skipped") >= 1);

        // 3. run_command fails closed when no ShellExecutionGate is installed.
        let no_gate = client
            .call_tool(tool_call_params(
                "run_command",
                serde_json::json!({ "agent": "codex", "command": "echo hi" }),
            ))
            .await;
        assert!(no_gate.is_err(), "run_command must fail closed without a gate");

        // 4. With ShellExecutionGate attached: Deny blocks, ApproveOnce runs in exact cwd.
        let (gate, mut gate_rx) = ShellExecutionGate::channel(4);
        hub.set_shell_gate(gate);

        let deny_task = tokio::spawn(async move {
            let first = gate_rx.recv().await.expect("first approval");
            assert_eq!(first.request.command, "echo denied");
            first.respond(ShellApprovalDecision::Deny).expect("deny");

            let second = gate_rx.recv().await.expect("second approval");
            assert_eq!(second.request.command, "echo approved");
            second
                .respond(ShellApprovalDecision::ApproveOnce)
                .expect("approve");
        });

        let denied = client
            .call_tool(tool_call_params(
                "run_command",
                serde_json::json!({ "agent": "codex", "command": "echo denied" }),
            ))
            .await;
        assert!(denied.is_err(), "denied run_command must error");

        let approved = extract_tool_json(
            &client
                .call_tool(tool_call_params(
                    "run_command",
                    serde_json::json!({ "agent": "codex", "command": "echo approved" }),
                ))
                .await
                .expect("approved run_command"),
        );
        assert_eq!(approved["exit_code"], 0);
        assert!(approved["stdout"].as_str().expect("stdout").contains("approved"));

        // 5. list_directory respects .gitignore and excludes .env; patch_file stages in memory
        //    with Auto-LSP syntax feedback without touching disk!
        std::fs::write(root.join(".gitignore"), "ignored.tmp\n").expect("write .gitignore");
        std::fs::write(root.join("ignored.tmp"), "skip me\n").expect("write ignored");
        let listed = extract_tool_json(
            &client
                .call_tool(tool_call_params("list_directory", serde_json::json!({})))
                .await
                .expect("list_directory"),
        );
        let listed_paths: Vec<&str> = listed["entries"]
            .as_array()
            .expect("entries")
            .iter()
            .filter_map(|e| e["path"].as_str())
            .collect();
        assert!(listed_paths.contains(&"src/lib.rs"));
        assert!(!listed_paths.contains(&"ignored.tmp"));
        assert!(!listed_paths.contains(&".env"));

        let patched_broken = extract_tool_json(
            &client
                .call_tool(tool_call_params(
                    "patch_file",
                    serde_json::json!({
                        "path": "src/lib.rs",
                        "edits": [{
                            "search": "pub const NEEDLE: &str = \"SECRET_NEEDLE\";",
                            "replace": "pub const NEEDLE: &str = ;"
                        }]
                    }),
                ))
                .await
                .expect("patch_file broken"),
        );
        assert_eq!(patched_broken["pending_hunks"], 1);
        assert!(
            !patched_broken["diagnostics"]
                .as_array()
                .expect("diagnostics")
                .is_empty(),
            "patch_file must return Auto-LSP syntax diagnostics immediately"
        );
        // Disk MUST remain untouched!
        assert_eq!(
            std::fs::read_to_string(root.join("src/lib.rs")).expect("disk unchanged"),
            "pub const NEEDLE: &str = \"SECRET_NEEDLE\";\n"
        );

        // 6. repo_map returns compact public signatures + stats and skips .env and ignored files.
        let repo_map_resp = extract_tool_json(
            &client
                .call_tool(tool_call_params(
                    "repo_map",
                    serde_json::json!({ "max_bytes": 4096 }),
                ))
                .await
                .expect("repo_map"),
        );
        let rendered_map = repo_map_resp["repo_map"].as_str().expect("repo_map text");
        assert!(rendered_map.len() <= 4096);
        assert!(rendered_map.contains("src/lib.rs"));
        assert!(!rendered_map.contains(".env"));
        assert!(!rendered_map.contains("ignored.tmp"));
        assert!(
            repo_map_resp["stats"]["tracked_files"]
                .as_u64()
                .expect("tracked_files")
                >= 1
        );

        deny_task.await.expect("gate responder task");
        let _ = client.cancel().await;
        host.shutdown();
    }

    #[tokio::test]
    async fn embedded_mcp_enforces_bearer_auth_redacts_secrets_and_bounds_channels() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("canonicalize");
        std::fs::create_dir_all(root.join("src")).expect("mkdir src");
        std::fs::write(
            root.join("src/cfg.rs"),
            "pub const KEY: &str = \"placeholder\";\n",
        )
        .expect("write cfg.rs");

        let hub = sample_hub();
        hub.set_workspace_root(root);
        hub.set_ask_handler(Arc::new(EchoAskHandler));

        let host = EmbeddedMcpHost::start_loopback(Arc::clone(&hub))
            .await
            .expect("start authenticated mcp host");
        assert!(host.auth_token().len() >= 32);
        // Debug formatting must never expose the bearer token.
        let dbg = format!("{host:?}");
        assert!(dbg.contains("[REDACTED]"));
        assert!(!dbg.contains(host.auth_token()));

        // 1. Unauthorized HTTP request -> 401 Unauthorized.
        let mut unauth_http = TcpStream::connect(host.local_addr())
            .await
            .expect("connect http");
        unauth_http
            .write_all(b"GET /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .await
            .expect("send unauth http");
        let mut resp = String::new();
        unauth_http
            .read_to_string(&mut resp)
            .await
            .expect("read 401");
        assert!(
            resp.starts_with("HTTP/1.1 401 Unauthorized"),
            "expected 401 for missing bearer token, got: {resp}"
        );

        // 2. Wrong bearer token on HTTP request -> 401 Unauthorized.
        let mut wrong_http = TcpStream::connect(host.local_addr())
            .await
            .expect("connect http wrong token");
        wrong_http
            .write_all(
                b"POST /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer wrong-token\r\n\r\n",
            )
            .await
            .expect("send wrong token");
        let mut wrong_resp = String::new();
        wrong_http
            .read_to_string(&mut wrong_resp)
            .await
            .expect("read wrong token 401");
        assert!(wrong_resp.starts_with("HTTP/1.1 401 Unauthorized"));

        // 3. Unauthenticated raw TCP JSON-RPC -> 401 Unauthorized.
        let mut raw_unauth = TcpStream::connect(host.local_addr())
            .await
            .expect("connect raw unauth");
        raw_unauth
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\"}\n")
            .await
            .expect("send raw jsonrpc");
        let mut raw_resp = String::new();
        raw_unauth
            .read_to_string(&mut raw_resp)
            .await
            .expect("read raw 401");
        assert!(raw_resp.starts_with("HTTP/1.1 401 Unauthorized"));

        // 4. Authorized HTTP request -> 200 OK.
        let mut auth_http = TcpStream::connect(host.local_addr())
            .await
            .expect("connect auth http");
        let auth_req = format!(
            "GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {}\r\n\r\n",
            host.auth_token()
        );
        auth_http
            .write_all(auth_req.as_bytes())
            .await
            .expect("send auth http");
        let mut ok_resp = String::new();
        auth_http
            .read_to_string(&mut ok_resp)
            .await
            .expect("read 200");
        assert!(ok_resp.starts_with("HTTP/1.1 200 OK"));

        // 5. Authorized rmcp client: verify ask_agent + patch_file secret redaction and MAX_MCP_CHANNELS bound!
        let stream = connect_authenticated_stream(host.local_addr(), host.auth_token())
            .await
            .expect("connect authenticated rmcp");
        let client = ().serve(stream).await.expect("rmcp handshake");

        let ask_res = extract_tool_json(
            &client
                .call_tool(tool_call_params(
                    "ask_agent",
                    serde_json::json!({
                        "from_agent": "codex",
                        "to_agent": "opencode",
                        "channel": "review",
                        "prompt": "please rotate sk-proj-abcdefghijklmnopqrstuvwxyz0123456789 and AKIAIOSFODNN7EXAMPLE"
                    }),
                ))
                .await
                .expect("ask_agent redacted"),
        );
        let ask_reply = ask_res["response"].as_str().expect("ask reply string");
        assert!(!ask_reply.contains("sk-proj-"));
        assert!(!ask_reply.contains("AKIAIOSFODNN7EXAMPLE"));
        assert!(ask_reply.contains("[REDACTED"));

        let patch_res = extract_tool_json(
            &client
                .call_tool(tool_call_params(
                    "patch_file",
                    serde_json::json!({
                        "path": "src/cfg.rs",
                        "edits": [{
                            "search": "pub const KEY: &str = \"placeholder\";",
                            "replace": "pub const KEY: &str = \"sk-proj-abcdefghijklmnopqrstuvwxyz0123456789\";"
                        }]
                    }),
                ))
                .await
                .expect("patch_file redacted"),
        );
        let diff_preview = patch_res["diff_preview"].as_str().expect("diff preview");
        assert!(!diff_preview.contains("sk-proj-"));
        assert!(diff_preview.contains("[REDACTED"));

        // Flood 100 distinct channel names -> RoomMcpHub.channels stays strictly <= MAX_MCP_CHANNELS (64).
        for idx in 0..100usize {
            let _ = client
                .call_tool(tool_call_params(
                    "post_to_room",
                    serde_json::json!({
                        "agent": "codex",
                        "channel": format!("ephemeral-{idx:03}"),
                        "message": "ping"
                    }),
                ))
                .await
                .expect("post_to_room");
        }
        assert!(
            hub.channel_count() <= MAX_MCP_CHANNELS,
            "channel map must stay <= {MAX_MCP_CHANNELS}, got {}",
            hub.channel_count()
        );
        assert!(
            hub.channel_snapshot("general").is_some(),
            "#general channel must never be evicted"
        );

        let _ = client.cancel().await;
        host.shutdown();
    }
}
