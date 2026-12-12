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

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, RwLock};

use agent_client_protocol::v1::schema::{McpServer as AcpMcpServer, McpServerStdio};
use futures::future::BoxFuture;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolResult, ContentBlock, Implementation, ProtocolVersion, ServerCapabilities, ServerConfig,
};
use rmcp::{tool, tool_handler, tool_router, ErrorData as McpError, ServerHandler, ServiceExt};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::compliance::{
    validate_no_credential_access_or_spoofing, verify_command_name, ComplianceGuard,
};
use crate::error::AgentsError;
use crate::router::{ChannelContext, MessageAuthor, RoomEvent};
use crate::team::{eq_mention_token, TeamConfig};

/// Default name announced for the embedded Vimrs room MCP server in ACP `mcpServers`.
pub const EMBEDDED_MCP_SERVER_NAME: &str = "vimrs-room";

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
            channels.insert(name.to_lowercase(), ChannelContext::new(name, cap));
        }
        Self {
            team: RwLock::new(team),
            compliance,
            channels: RwLock::new(channels),
            claims: RwLock::new(FileClaimRegistry::new()),
            ask_handler: RwLock::new(None),
            event_tx: RwLock::new(None),
        }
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
                ch_guard
                    .entry(name.to_lowercase())
                    .or_insert_with(|| ChannelContext::new(name, cap));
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

        let response = handler
            .ask_agent(
                &params.from_agent,
                &params.to_agent,
                &channel,
                &params.prompt,
                depth,
            )
            .await
            .map_err(|err| McpError::internal_error(err.to_string(), None))?;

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
            let ctx = ch_map
                .entry(channel.to_lowercase())
                .or_insert_with(|| ChannelContext::new(channel.clone(), cap));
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

        let (msg, in_ram_count) = {
            let mut ch_map = self
                .hub
                .channels
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let ctx = ch_map
                .entry(channel.to_lowercase())
                .or_insert_with(|| ChannelContext::new(channel.clone(), cap));
            let msg = ctx.push(
                MessageAuthor::Agent {
                    name: params.agent.clone(),
                    role,
                },
                params.message,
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
                                content: m.content.clone(),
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
        let outcome = self
            .hub
            .claims
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .claim_files(&params.agent, &params.paths);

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
                "Vimrs embedded AI Team room server: coordinate via list_agents, ask_agent, post_to_room, read_room, claim_files, and release_files.",
            )
    }
}

/// Embedded loopback TCP host serving [`RoomMcpServer`] with **0% idle CPU**.
///
/// Dropping [`EmbeddedMcpHost`] aborts its accept loop cleanly.
#[derive(Debug)]
pub struct EmbeddedMcpHost {
    local_addr: SocketAddr,
    accept_task: JoinHandle<()>,
}

impl Drop for EmbeddedMcpHost {
    fn drop(&mut self) {
        self.accept_task.abort();
    }
}

impl EmbeddedMcpHost {
    /// Starts an embedded `rmcp` MCP server listening on `127.0.0.1:0` (localhost only).
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError::Io`] if binding the loopback socket fails.
    pub async fn start_loopback(hub: Arc<RoomMcpHub>) -> Result<Self, AgentsError> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let local_addr = listener.local_addr()?;

        let accept_task = tokio::spawn(async move {
            while let Ok((stream, _peer)) = listener.accept().await {
                let server = RoomMcpServer::new(Arc::clone(&hub));
                tokio::spawn(async move {
                    if let Ok(running) = server.serve(stream).await {
                        let _ = running.waiting().await;
                    }
                });
            }
        });

        Ok(Self {
            local_addr,
            accept_task,
        })
    }

    /// Returns the bound `127.0.0.1:<port>` address of this embedded MCP host.
    #[must_use]
    pub const fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Builds an ACP `session/new` `McpServer::Stdio` descriptor pointing at a stdio bridge
    /// command (e.g. `vimrs --mcp-bridge 127.0.0.1:<port>`) so ANY ACP agent can connect to
    /// this embedded `rmcp` room server.
    #[must_use]
    pub fn acp_stdio_server(
        &self,
        bridge_executable: impl Into<PathBuf>,
        mut prefix_args: Vec<String>,
    ) -> AcpMcpServer {
        prefix_args.push(self.local_addr.to_string());
        AcpMcpServer::Stdio(
            McpServerStdio::new(EMBEDDED_MCP_SERVER_NAME, bridge_executable).args(prefix_args),
        )
    }

    /// Shuts down the embedded loopback listener immediately.
    pub fn shutdown(self) {
        self.accept_task.abort();
    }
}

/// Bridges stdin/stdout JSON-RPC lines to a running local [`EmbeddedMcpHost`] at `addr`.
///
/// Allows external ACP agent subprocesses that spawn an `McpServer::Stdio` command to talk
/// directly to Vimrs's in-process `rmcp` server over loopback TCP.
///
/// # Errors
///
/// Returns [`AgentsError::Io`] if connecting to `addr` or forwarding stdio fails.
pub async fn serve_stdio_bridge(addr: SocketAddr) -> Result<(), AgentsError> {
    if !addr.ip().is_loopback() {
        return Err(AgentsError::Config(format!(
            "MCP stdio bridge only permits loopback addresses, refused {addr}"
        )));
    }
    let mut stream = TcpStream::connect(addr).await?;
    let (mut tcp_read, mut tcp_write) = stream.split();
    let mut stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();

    let to_server = tokio::io::copy(&mut stdin, &mut tcp_write);
    let to_client = tokio::io::copy(&mut tcp_read, &mut stdout);
    let _ = tokio::try_join!(to_server, to_client)?;
    Ok(())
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

        // Connect a REAL rmcp client over loopback TCP.
        let stream = TcpStream::connect(host.local_addr())
            .await
            .expect("connect to loopback MCP host");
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
}
