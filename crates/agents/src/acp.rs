//! Agent Client Protocol (ACP) v1 client session driver and Safe Mode [`AgentManager`].
//!
//! Architecture:
//! - [`AcpSession`] speaks ACP v1 over arbitrary async byte streams (`ByteStreams`),
//!   running `initialize` -> `session/new` -> `session/prompt`, streaming `session/update`
//!   notifications into a bounded `tokio::sync::mpsc` channel, and forwarding
//!   `session/request_permission` requests to the UI via a `oneshot` decision channel
//!   without ever blocking the ACP dispatch loop.
//! - [`AgentManager`] is the **sole** process-spawning API in this crate and unconditionally
//!   enforces the non-optional [`ComplianceGuard`] and [`RateGuard`] on every spawn and prompt.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema::{
    CancelNotification, ContentBlock, Implementation, InitializeRequest, LoadSessionRequest,
    McpServer, NewSessionRequest, PermissionOptionKind, PromptRequest, RequestPermissionOutcome,
    RequestPermissionRequest, RequestPermissionResponse, SelectedPermissionOutcome, SessionId,
    SessionNotification, SessionUpdate, StopReason, TextContent, ToolKind,
};
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::{Agent, ByteStreams, Client};
use futures::io::{AsyncRead, AsyncWrite};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};
use vimrs_config::SecretRedactor;

use crate::bounds::{
    sanitize_session_update_bounds, truncate_with_head_tail_summary, MAX_ACTIVE_TURN_BYTES,
};
use crate::compliance::{
    looks_like_rate_limit_error, redact_sensitive_text, ApprovedLaunch, ComplianceGuard,
    OfficialProvider, RateGuard, RateGuardSnapshot,
};
use crate::config::AgentSpec;
use crate::error::AgentsError;

/// Default bounded capacity for agent event streams (keeps memory bounded).
pub const DEFAULT_EVENT_CHANNEL_CAPACITY: usize = 256;

/// Default bounded capacity for pending UI permission requests.
pub const DEFAULT_PERMISSION_CHANNEL_CAPACITY: usize = 32;

/// Default timeout for the ACP `initialize` + `session/new` startup handshake.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);

/// Events streamed from an active ACP agent into the UI / orchestrator via `mpsc`.
#[derive(Debug, Clone)]
pub enum AgentEvent {
    /// ACP `initialize` handshake completed.
    Initialized {
        /// Configured agent name.
        agent_name: String,
        /// Negotiated protocol version.
        protocol_version: String,
        /// Agent self-reported name/version, if provided.
        agent_info: Option<String>,
    },
    /// ACP `session/new` succeeded and assigned a session ID.
    SessionCreated {
        /// Configured agent name.
        agent_name: String,
        /// ACP session identifier.
        session_id: String,
    },
    /// ACP `session/load` succeeded and resumed a previously saved session.
    SessionResumed {
        /// Configured agent name.
        agent_name: String,
        /// Resumed ACP session identifier.
        session_id: String,
    },
    /// Real-time ACP `session/update` notification streamed from the agent.
    Update {
        /// Configured agent name.
        agent_name: String,
        /// ACP session identifier.
        session_id: String,
        /// Raw ACP session update payload (message chunks, tool calls, plans, etc.).
        update: Box<SessionUpdate>,
    },
    /// An ACP `session/prompt` turn finished.
    PromptCompleted {
        /// Configured agent name.
        agent_name: String,
        /// ACP session identifier.
        session_id: String,
        /// Reason the agent stopped processing the prompt.
        stop_reason: StopReason,
    },
    /// A rate-limit / HTTP 429 error was observed and exponential backoff was applied.
    RateLimited {
        /// Configured agent name.
        agent_name: String,
        /// Official provider whose backoff was updated.
        provider: OfficialProvider,
        /// Applied backoff delay before the next prompt is allowed.
        backoff: Duration,
    },
    /// The ACP connection terminated.
    Exited {
        /// Configured agent name.
        agent_name: String,
        /// Optional redacted termination reason.
        reason: Option<String>,
    },
}

/// UI user decision for an incoming ACP `session/request_permission` prompt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PermissionDecision {
    /// Allow this operation once (prefers `AllowOnce`, falls back to `AllowAlways`).
    Allow,
    /// Allow this operation and remember (prefers `AllowAlways`, falls back to `AllowOnce`).
    AllowAlways,
    /// Deny this operation once (prefers `RejectOnce`, falls back to `RejectAlways` or `Cancelled`).
    Deny,
    /// Deny this operation and remember (prefers `RejectAlways`, falls back to `RejectOnce` or `Cancelled`).
    DenyAlways,
}

/// Forwarded ACP `session/request_permission` payload delivered to the UI.
#[derive(Debug)]
pub struct PermissionRequestEvent {
    /// Name of the agent requesting permission.
    pub agent_name: String,
    /// Working directory associated with the agent session.
    pub working_dir: PathBuf,
    /// Full ACP permission request (session ID, tool call update, available options).
    pub request: RequestPermissionRequest,
    /// Oneshot sender used by the UI to reply with [`PermissionDecision`].
    pub respond_tx: oneshot::Sender<PermissionDecision>,
}

/// Extracts an exact `(working_dir, command)` preview from an ACP `session/request_permission`
/// payload when the tool call represents a shell or terminal execution.
#[must_use]
pub fn extract_shell_command_preview(
    request: &RequestPermissionRequest,
    default_cwd: &Path,
) -> Option<(PathBuf, String)> {
    let fields = &request.tool_call.fields;
    let is_execute_kind = matches!(fields.kind, Some(ToolKind::Execute));

    let mut extracted_cwd: Option<PathBuf> = None;
    let mut extracted_cmd: Option<String> = None;

    if let Some(raw_input) = &fields.raw_input {
        if let Some(obj) = raw_input.as_object() {
            for cwd_key in ["cwd", "working_dir", "workdir", "directory", "dir"] {
                if let Some(val) = obj.get(cwd_key).and_then(serde_json::Value::as_str) {
                    let trimmed = val.trim();
                    if !trimmed.is_empty() {
                        extracted_cwd = Some(PathBuf::from(trimmed));
                        break;
                    }
                }
            }
            for cmd_key in ["command", "cmd", "script", "shell_command"] {
                if let Some(val) = obj.get(cmd_key) {
                    if let Some(s) = val.as_str() {
                        let trimmed = s.trim();
                        if !trimmed.is_empty() {
                            extracted_cmd = Some(trimmed.to_owned());
                            break;
                        }
                    } else if let Some(arr) = val.as_array() {
                        let parts: Vec<&str> =
                            arr.iter().filter_map(serde_json::Value::as_str).collect();
                        if !parts.is_empty() {
                            extracted_cmd = Some(parts.join(" "));
                            break;
                        }
                    }
                }
            }
            if let (Some(cmd), Some(args_val)) = (&mut extracted_cmd, obj.get("args")) {
                if let Some(arr) = args_val.as_array() {
                    for arg in arr.iter().filter_map(serde_json::Value::as_str) {
                        cmd.push(' ');
                        cmd.push_str(arg);
                    }
                }
            }
        }
    }

    if extracted_cmd.is_none() && is_execute_kind {
        if let Some(title) = fields
            .title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            extracted_cmd = Some(title.to_owned());
        }
    }

    if !is_execute_kind && extracted_cmd.is_none() {
        return None;
    }

    let cwd = extracted_cwd.unwrap_or_else(|| default_cwd.to_path_buf());
    let cmd = extracted_cmd.unwrap_or_else(|| {
        fields
            .title
            .clone()
            .unwrap_or_else(|| "Shell command execution".to_owned())
    });
    Some((cwd, cmd))
}

impl PermissionRequestEvent {
    /// Sends the UI's [`PermissionDecision`] back to the awaiting ACP agent.
    ///
    /// # Errors
    ///
    /// Returns the original `decision` if the ACP session closed before receiving it.
    pub fn respond(self, decision: PermissionDecision) -> Result<(), PermissionDecision> {
        self.respond_tx.send(decision)
    }
}

/// Maps a UI [`PermissionDecision`] onto the matching ACP [`RequestPermissionResponse`]
/// by option `kind` (never by brittle index or label matching).
#[must_use]
pub fn resolve_permission_response(
    request: &RequestPermissionRequest,
    decision: PermissionDecision,
) -> RequestPermissionResponse {
    let preferred_kinds: [PermissionOptionKind; 2] = match decision {
        PermissionDecision::Allow => [
            PermissionOptionKind::AllowOnce,
            PermissionOptionKind::AllowAlways,
        ],
        PermissionDecision::AllowAlways => [
            PermissionOptionKind::AllowAlways,
            PermissionOptionKind::AllowOnce,
        ],
        PermissionDecision::Deny => [
            PermissionOptionKind::RejectOnce,
            PermissionOptionKind::RejectAlways,
        ],
        PermissionDecision::DenyAlways => [
            PermissionOptionKind::RejectAlways,
            PermissionOptionKind::RejectOnce,
        ],
    };

    let selected = preferred_kinds.iter().find_map(|kind| {
        request
            .options
            .iter()
            .find(|option| option.kind == *kind)
            .map(|option| option.option_id.clone())
    });

    match selected {
        Some(option_id) => RequestPermissionResponse::new(RequestPermissionOutcome::Selected(
            SelectedPermissionOutcome::new(option_id),
        )),
        None => RequestPermissionResponse::new(RequestPermissionOutcome::Cancelled),
    }
}

/// Result of a single ACP `session/prompt` turn including streamed agent message text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PromptTurnResult {
    /// Reason the agent stopped processing the prompt.
    pub stop_reason: StopReason,
    /// Concatenated text chunks streamed via `AgentMessageChunk` during this turn.
    pub text: String,
}

enum SessionCommand {
    Prompt {
        text: String,
        chunk_tx: Option<mpsc::Sender<String>>,
        reply_tx: oneshot::Sender<Result<PromptTurnResult, AgentsError>>,
    },
    Shutdown,
}

/// Configuration options for establishing an [`AcpSession`] over async byte streams.
#[derive(Clone, Debug)]
pub struct AcpSessionOptions {
    /// Working directory passed to ACP `session/new` or `session/load`.
    pub cwd: PathBuf,
    /// Optional MCP server descriptors injected into the ACP session.
    pub mcp_servers: Vec<McpServer>,
    /// Optional previous ACP session ID to resume via `session/load` (falling back to `session/new`).
    pub resume_session_id: Option<String>,
}

impl AcpSessionOptions {
    /// Creates default [`AcpSessionOptions`] for `cwd` with no MCP servers or resumed session.
    #[must_use]
    pub const fn new(cwd: PathBuf) -> Self {
        Self {
            cwd,
            mcp_servers: Vec::new(),
            resume_session_id: None,
        }
    }

    /// Attaches MCP server descriptors to inject into the ACP session.
    #[must_use]
    pub fn with_mcp_servers(mut self, mcp_servers: Vec<McpServer>) -> Self {
        self.mcp_servers = mcp_servers;
        self
    }

    /// Sets an optional previous session ID to resume via ACP `session/load`.
    #[must_use]
    pub fn with_resume_session_id(mut self, resume_session_id: Option<String>) -> Self {
        self.resume_session_id = resume_session_id;
        self
    }
}

/// Active ACP v1 client session running over async byte streams.
///
/// Consumes **0% CPU when idle** (parks on `tokio::sync::mpsc::Receiver::recv` and
/// async stream reads). Dropping the session aborts its background driver task.
#[derive(Debug)]
pub struct AcpSession {
    agent_name: String,
    session_id: String,
    resumed: bool,
    cmd_tx: mpsc::Sender<SessionCommand>,
    cancel_tx: mpsc::Sender<()>,
    driver_task: Option<JoinHandle<()>>,
}

impl Drop for AcpSession {
    fn drop(&mut self) {
        if let Some(task) = self.driver_task.take() {
            task.abort();
        }
    }
}

impl AcpSession {
    /// Connects an ACP v1 client over `writer` (client -> agent) and `reader` (agent -> client),
    /// completes `initialize` and `session/new`, and begins streaming `session/update` events
    /// and forwarding `session/request_permission` requests.
    ///
    /// This constructor operates purely on caller-supplied async byte streams and never spawns
    /// any subprocess. Production agent spawning MUST use [`AgentManager::spawn_agent`].
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError`] if the ACP `initialize` or `session/new` handshake fails or times out.
    pub async fn connect_streams<W, R>(
        agent_name: impl Into<String>,
        writer: W,
        reader: R,
        cwd: PathBuf,
        event_tx: mpsc::Sender<AgentEvent>,
        permission_tx: mpsc::Sender<PermissionRequestEvent>,
    ) -> Result<Self, AgentsError>
    where
        W: AsyncWrite + Send + 'static,
        R: AsyncRead + Send + 'static,
    {
        Self::connect_streams_with_mcp(
            agent_name,
            writer,
            reader,
            cwd,
            Vec::new(),
            event_tx,
            permission_tx,
        )
        .await
    }

    /// Connects an ACP v1 client over `writer` and `reader`, injecting `mcp_servers` into
    /// ACP `session/new` (`NewSessionRequest::mcp_servers`).
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError`] if the ACP `initialize` or `session/new` handshake fails or times out.
    pub async fn connect_streams_with_mcp<W, R>(
        agent_name: impl Into<String>,
        writer: W,
        reader: R,
        cwd: PathBuf,
        mcp_servers: Vec<McpServer>,
        event_tx: mpsc::Sender<AgentEvent>,
        permission_tx: mpsc::Sender<PermissionRequestEvent>,
    ) -> Result<Self, AgentsError>
    where
        W: AsyncWrite + Send + 'static,
        R: AsyncRead + Send + 'static,
    {
        Self::connect_streams_with_options(
            agent_name,
            writer,
            reader,
            AcpSessionOptions::new(cwd).with_mcp_servers(mcp_servers),
            event_tx,
            permission_tx,
        )
        .await
    }

    /// Connects an ACP v1 client over `writer` and `reader` using [`AcpSessionOptions`]
    /// (working directory, optional `mcp_servers`, and optional `resume_session_id` via ACP
    /// `session/load` when supported by the agent, falling back gracefully to `session/new`).
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError`] if the ACP `initialize` or session setup fails or times out.
    pub async fn connect_streams_with_options<W, R>(
        agent_name: impl Into<String>,
        writer: W,
        reader: R,
        options: AcpSessionOptions,
        event_tx: mpsc::Sender<AgentEvent>,
        permission_tx: mpsc::Sender<PermissionRequestEvent>,
    ) -> Result<Self, AgentsError>
    where
        W: AsyncWrite + Send + 'static,
        R: AsyncRead + Send + 'static,
    {
        let AcpSessionOptions {
            cwd,
            mcp_servers,
            resume_session_id,
        } = options;
        let agent_name = agent_name.into();
        let (cmd_tx, mut cmd_rx) = mpsc::channel::<SessionCommand>(32);
        let (cancel_tx, mut cancel_rx) = mpsc::channel::<()>(8);
        let (ready_tx, ready_rx) = oneshot::channel::<Result<(String, bool), AgentsError>>();
        let active_turn_text: Arc<std::sync::Mutex<Option<String>>> =
            Arc::new(std::sync::Mutex::new(None));
        let notif_turn_text = Arc::clone(&active_turn_text);
        let active_chunk_tx: Arc<std::sync::Mutex<Option<mpsc::Sender<String>>>> =
            Arc::new(std::sync::Mutex::new(None));
        let notif_chunk_tx = Arc::clone(&active_chunk_tx);

        let task_agent_name = agent_name.clone();
        let exit_agent_name = agent_name.clone();
        let notif_agent_name = agent_name.clone();
        let perm_agent_name = agent_name.clone();
        let perm_working_dir = cwd.clone();
        let notif_event_tx = event_tx.clone();
        let exit_event_tx = event_tx.clone();

        let driver_task = tokio::spawn(async move {
            let ready_tx = Arc::new(std::sync::Mutex::new(Some(ready_tx)));
            let ready_tx_inner = Arc::clone(&ready_tx);
            let transport = ByteStreams::new(writer, reader);

            let run_result = Client
                .v1()
                .name(task_agent_name.clone())
                .on_receive_notification(
                    async move |notification: SessionNotification, _cx| {
                        let mut update = notification.update;
                        sanitize_session_update_bounds(&mut update);
                        if let SessionUpdate::AgentMessageChunk(chunk) = &update {
                            if let ContentBlock::Text(text) = &chunk.content {
                                {
                                    let mut buf = notif_turn_text
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                                    if let Some(acc) = buf.as_mut() {
                                        acc.push_str(&text.text);
                                        if acc.len() > MAX_ACTIVE_TURN_BYTES {
                                            *acc = truncate_with_head_tail_summary(
                                                acc,
                                                MAX_ACTIVE_TURN_BYTES,
                                            )
                                            .into_owned();
                                        }
                                    }
                                }
                                if !text.text.is_empty() {
                                    let chunk_sender = notif_chunk_tx
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                                        .clone();
                                    if let Some(tx) = chunk_sender {
                                        let _ = tx.send(text.text.clone()).await;
                                    }
                                }
                            }
                        }
                        let _ = notif_event_tx
                            .send(AgentEvent::Update {
                                agent_name: notif_agent_name.clone(),
                                session_id: notification.session_id.to_string(),
                                update: Box::new(update),
                            })
                            .await;
                        Ok(())
                    },
                    agent_client_protocol::on_receive_notification!(),
                )
                .on_receive_request(
                    async move |request: RequestPermissionRequest, responder, connection| {
                        // Spawn off the dispatch loop so incoming notifications and responses
                        // continue flowing while the user reviews the permission card.
                        let (respond_tx, respond_rx) = oneshot::channel();
                        let event = PermissionRequestEvent {
                            agent_name: perm_agent_name.clone(),
                            working_dir: perm_working_dir.clone(),
                            request: request.clone(),
                            respond_tx,
                        };
                        let perm_tx = permission_tx.clone();
                        connection.spawn(async move {
                            let response = if perm_tx.send(event).await.is_ok() {
                                match respond_rx.await {
                                    Ok(decision) => resolve_permission_response(&request, decision),
                                    Err(_) => RequestPermissionResponse::new(
                                        RequestPermissionOutcome::Cancelled,
                                    ),
                                }
                            } else {
                                RequestPermissionResponse::new(RequestPermissionOutcome::Cancelled)
                            };
                            responder.respond(response)
                        })?;
                        Ok(())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .connect_with(transport, |connection: ConnectionTo<Agent>| async move {
                    // 1. ACP initialize handshake.
                    let init_req = InitializeRequest::new(ProtocolVersion::V1).client_info(
                        Implementation::new("vimrs-agents", env!("CARGO_PKG_VERSION")),
                    );
                    let init_resp = match connection.send_request(init_req).block_task().await {
                        Ok(resp) => resp,
                        Err(err) => {
                            if let Some(tx) = ready_tx_inner
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .take()
                            {
                                let _ = tx.send(Err(AgentsError::from(err.clone())));
                            }
                            return Err(err);
                        }
                    };

                    let agent_info = init_resp.agent_info.as_ref().map(|info| {
                        let label = info.title.as_deref().unwrap_or(&info.name);
                        format!("{label} {}", info.version)
                    });
                    let _ = event_tx
                        .send(AgentEvent::Initialized {
                            agent_name: task_agent_name.clone(),
                            protocol_version: format!("{:?}", init_resp.protocol_version),
                            agent_info,
                        })
                        .await;

                    // 2. ACP session/load (resume) when requested and supported, else session/new.
                    let mut resumed_ok: Option<SessionId> = None;
                    if init_resp.agent_capabilities.load_session {
                        if let Some(prev_id) = resume_session_id {
                            let load_req = LoadSessionRequest::new(prev_id.clone(), cwd.clone())
                                .mcp_servers(mcp_servers.clone());
                            if connection.send_request(load_req).block_task().await.is_ok() {
                                resumed_ok = Some(SessionId::new(prev_id));
                            }
                        }
                    }

                    let (session_id, was_resumed) = if let Some(loaded_id) = resumed_ok {
                        let _ = event_tx
                            .send(AgentEvent::SessionResumed {
                                agent_name: task_agent_name.clone(),
                                session_id: loaded_id.to_string(),
                            })
                            .await;
                        (loaded_id, true)
                    } else {
                        let new_session_req = NewSessionRequest::new(cwd).mcp_servers(mcp_servers);
                        let session_resp =
                            match connection.send_request(new_session_req).block_task().await {
                                Ok(resp) => resp,
                                Err(err) => {
                                    if let Some(tx) = ready_tx_inner
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                                        .take()
                                    {
                                        let _ = tx.send(Err(AgentsError::from(err.clone())));
                                    }
                                    return Err(err);
                                }
                            };
                        let _ = event_tx
                            .send(AgentEvent::SessionCreated {
                                agent_name: task_agent_name.clone(),
                                session_id: session_resp.session_id.to_string(),
                            })
                            .await;
                        (session_resp.session_id, false)
                    };

                    let session_id_str = session_id.to_string();

                    if let Some(tx) = ready_tx_inner
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .take()
                    {
                        let _ = tx.send(Ok((session_id_str.clone(), was_resumed)));
                    }

                    // Forward out-of-band `session/cancel` notifications even while a prompt is active,
                    // and immediately release any active streaming chunk sender so callers never hang.
                    let cancel_cx = connection.clone();
                    let cancel_session_id = session_id.clone();
                    let cancel_chunk_tx = Arc::clone(&active_chunk_tx);
                    let _ = connection.spawn(async move {
                        while cancel_rx.recv().await.is_some() {
                            {
                                let mut sink = cancel_chunk_tx
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                *sink = None;
                            }
                            let _ = cancel_cx.send_notification(CancelNotification::new(
                                cancel_session_id.clone(),
                            ));
                        }
                        Ok(())
                    });

                    // 3. Idle-zero-CPU command loop for session/prompt & shutdown.
                    while let Some(cmd) = cmd_rx.recv().await {
                        match cmd {
                            SessionCommand::Prompt {
                                text,
                                chunk_tx,
                                reply_tx,
                            } => {
                                {
                                    let mut buf = active_turn_text
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                                    *buf = Some(String::new());
                                }
                                {
                                    let mut sink = active_chunk_tx
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                                    *sink = chunk_tx;
                                }
                                let safe_text = SecretRedactor::redact(&text);
                                let prompt_req = PromptRequest::new(
                                    session_id.clone(),
                                    vec![ContentBlock::Text(TextContent::new(safe_text))],
                                );
                                let outcome =
                                    connection.send_request(prompt_req).block_task().await;
                                {
                                    let mut sink = active_chunk_tx
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                                    *sink = None;
                                }
                                let collected_text = active_turn_text
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .take()
                                    .unwrap_or_default();
                                match outcome {
                                    Ok(resp) => {
                                        let _ = event_tx
                                            .send(AgentEvent::PromptCompleted {
                                                agent_name: task_agent_name.clone(),
                                                session_id: session_id_str.clone(),
                                                stop_reason: resp.stop_reason,
                                            })
                                            .await;
                                        let _ = reply_tx.send(Ok(PromptTurnResult {
                                            stop_reason: resp.stop_reason,
                                            text: collected_text,
                                        }));
                                    }
                                    Err(err) => {
                                        let _ = reply_tx.send(Err(AgentsError::from(err)));
                                    }
                                }
                            }
                            SessionCommand::Shutdown => break,
                        }
                    }

                    Ok(())
                })
                .await;

            let exit_reason = match run_result {
                Ok(()) => None,
                Err(err) => {
                    let msg = redact_sensitive_text(&err.to_string());
                    if let Some(tx) = ready_tx
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .take()
                    {
                        let _ = tx.send(Err(AgentsError::Protocol(msg.clone())));
                    }
                    Some(msg)
                }
            };

            let _ = exit_event_tx
                .send(AgentEvent::Exited {
                    agent_name: exit_agent_name,
                    reason: exit_reason,
                })
                .await;
        });

        let (session_id, resumed) = tokio::time::timeout(HANDSHAKE_TIMEOUT, ready_rx)
            .await
            .map_err(|_| AgentsError::Timeout(HANDSHAKE_TIMEOUT))?
            .map_err(|_| {
                AgentsError::SessionClosed(format!(
                    "agent '{agent_name}' closed before completing ACP handshake"
                ))
            })??;

        Ok(Self {
            agent_name,
            session_id,
            resumed,
            cmd_tx,
            cancel_tx,
            driver_task: Some(driver_task),
        })
    }

    /// Configured agent name.
    #[must_use]
    pub fn agent_name(&self) -> &str {
        &self.agent_name
    }

    /// ACP session identifier returned by `session/new` or resumed via `session/load`.
    #[must_use]
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Returns `true` if this session was resumed via ACP `session/load`.
    #[must_use]
    pub const fn was_resumed(&self) -> bool {
        self.resumed
    }

    /// Sends an ACP `session/prompt` turn and awaits the agent's [`StopReason`].
    ///
    /// Streamed `session/update` notifications are emitted concurrently to the `event_tx`
    /// channel supplied at connection time.
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError::SessionClosed`] if the agent has exited, or
    /// [`AgentsError::Protocol`] if the agent returned a JSON-RPC error.
    pub async fn send_prompt(&self, prompt: impl Into<String>) -> Result<StopReason, AgentsError> {
        Ok(self.send_prompt_with_text(prompt).await?.stop_reason)
    }

    /// Sends an ACP `session/prompt` turn and returns both [`StopReason`] and the
    /// concatenated streamed `AgentMessageChunk` text while still forwarding every
    /// `session/update` to `event_tx` in real time.
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError::SessionClosed`] if the agent has exited, or
    /// [`AgentsError::Protocol`] if the agent returned a JSON-RPC error.
    pub async fn send_prompt_with_text(
        &self,
        prompt: impl Into<String>,
    ) -> Result<PromptTurnResult, AgentsError> {
        self.send_prompt_streaming(prompt, None).await
    }

    /// Sends an ACP `session/prompt` turn, forwarding incremental `AgentMessageChunk` text
    /// deltas into `chunk_tx` in real time while also returning the full [`PromptTurnResult`].
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError::SessionClosed`] if the agent has exited, or
    /// [`AgentsError::Protocol`] if the agent returned a JSON-RPC error.
    pub async fn send_prompt_streaming(
        &self,
        prompt: impl Into<String>,
        chunk_tx: Option<mpsc::Sender<String>>,
    ) -> Result<PromptTurnResult, AgentsError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(SessionCommand::Prompt {
                text: prompt.into(),
                chunk_tx,
                reply_tx,
            })
            .await
            .map_err(|_| {
                AgentsError::SessionClosed(format!(
                    "agent '{}' command channel closed",
                    self.agent_name
                ))
            })?;

        reply_rx.await.map_err(|_| {
            AgentsError::SessionClosed(format!(
                "agent '{}' closed while processing prompt",
                self.agent_name
            ))
        })?
    }

    /// Sends an out-of-band ACP `session/cancel` notification to interrupt an active turn.
    pub fn cancel(&self) {
        let _ = self.cancel_tx.try_send(());
    }

    /// Gracefully shuts down the ACP connection and waits for the driver task to finish.
    pub async fn shutdown(mut self) {
        let _ = self.cmd_tx.send(SessionCommand::Shutdown).await;
        if let Some(mut task) = self.driver_task.take() {
            if tokio::time::timeout(Duration::from_secs(5), &mut task)
                .await
                .is_err()
            {
                task.abort();
            }
        }
    }
}

/// Compliance-verified running ACP agent subprocess managed by [`AgentManager`].
///
/// Every prompt automatically passes through the mandatory [`RateGuard`] before reaching
/// the agent subprocess, and dropping this handle kills the child process (`kill_on_drop`)
/// and aborts helper tasks.
#[derive(Debug)]
pub struct ManagedAgent {
    session: AcpSession,
    child: Child,
    stderr_task: Option<JoinHandle<()>>,
    approved: ApprovedLaunch,
    rate_guard: Arc<RateGuard>,
    event_tx: mpsc::Sender<AgentEvent>,
}

impl Drop for ManagedAgent {
    fn drop(&mut self) {
        if let Some(task) = self.stderr_task.take() {
            task.abort();
        }
    }
}

impl ManagedAgent {
    /// Configured agent name.
    #[must_use]
    pub fn agent_name(&self) -> &str {
        self.session.agent_name()
    }

    /// ACP session identifier returned by `session/new` or resumed via `session/load`.
    #[must_use]
    pub fn session_id(&self) -> &str {
        self.session.session_id()
    }

    /// Returns `true` if this agent resumed an existing ACP session via `session/load`.
    #[must_use]
    pub const fn was_resumed(&self) -> bool {
        self.session.was_resumed()
    }

    /// Compliance approval metadata (verified official binary, `--version`, policy decision, rate limits).
    #[must_use]
    pub const fn approved_launch(&self) -> &ApprovedLaunch {
        &self.approved
    }

    /// Point-in-time Safe Mode Rate Guard status snapshot for this agent's provider.
    #[must_use]
    pub fn rate_snapshot(&self) -> RateGuardSnapshot {
        self.rate_guard
            .snapshot(self.approved.binary.provider, &self.approved.rate_limits)
    }

    /// Sends a prompt guarded by the mandatory [`RateGuard`].
    ///
    /// Automatically enforces per-provider concurrency, minimum interval, exponential
    /// backoff on 429, daily round budget, human checkpoints, and 30-minute idle auto-pause.
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError::RateLimited`] if Safe Mode Rate Guard blocks dispatch, or
    /// [`AgentsError::Protocol`] / [`AgentsError::SessionClosed`] on ACP failures.
    pub async fn send_prompt(&self, prompt: impl Into<String>) -> Result<StopReason, AgentsError> {
        Ok(self.send_prompt_with_text(prompt).await?.stop_reason)
    }

    /// Sends a prompt guarded by the mandatory [`RateGuard`] and returns both [`StopReason`]
    /// and the concatenated streamed response text.
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError::RateLimited`] if Safe Mode Rate Guard blocks dispatch, or
    /// [`AgentsError::Protocol`] / [`AgentsError::SessionClosed`] on ACP failures.
    pub async fn send_prompt_with_text(
        &self,
        prompt: impl Into<String>,
    ) -> Result<PromptTurnResult, AgentsError> {
        self.send_prompt_streaming(prompt, None).await
    }

    /// Sends a prompt guarded by the mandatory [`RateGuard`], streaming live text chunks into
    /// `chunk_tx` and returning both [`StopReason`] and the concatenated response text.
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError::RateLimited`] if Safe Mode Rate Guard blocks dispatch, or
    /// [`AgentsError::Protocol`] / [`AgentsError::SessionClosed`] on ACP failures.
    pub async fn send_prompt_streaming(
        &self,
        prompt: impl Into<String>,
        chunk_tx: Option<mpsc::Sender<String>>,
    ) -> Result<PromptTurnResult, AgentsError> {
        let provider = self.approved.binary.provider;
        let limits = &self.approved.rate_limits;
        let _permit = self.rate_guard.try_acquire(provider, limits)?;

        match self.session.send_prompt_streaming(prompt, chunk_tx).await {
            Ok(result) => {
                self.rate_guard.record_success(provider);
                Ok(result)
            }
            Err(err) => {
                if looks_like_rate_limit_error(&err.to_string()) {
                    let backoff = self.rate_guard.record_rate_limited(provider, limits);
                    let _ = self
                        .event_tx
                        .send(AgentEvent::RateLimited {
                            agent_name: self.session.agent_name().to_string(),
                            provider,
                            backoff,
                        })
                        .await;
                }
                Err(err)
            }
        }
    }

    /// Sends an out-of-band ACP `session/cancel` notification to interrupt an active turn.
    pub fn cancel(&self) {
        self.session.cancel();
    }

    /// Gracefully shuts down the ACP session and terminates the agent subprocess.
    pub async fn shutdown(mut self) {
        self.session.cancel();
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
        if let Some(stderr_task) = self.stderr_task.take() {
            stderr_task.abort();
        }
        // `self.session` is dropped here, aborting its driver task cleanly.
    }
}

/// Safe Mode ACP agent lifecycle manager.
///
/// Owns a non-optional [`ComplianceGuard`] and is the **only** component in `vimrs-agents`
/// that spawns agent subprocesses.
#[derive(Debug)]
pub struct AgentManager {
    compliance: ComplianceGuard,
}

impl AgentManager {
    /// Creates an [`AgentManager`] loading `~/.config/vimrs/policies.toml` if present,
    /// or falling back to the bundled Safe Mode policy table.
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError`] if the policy table cannot be parsed or validated.
    pub fn load_default() -> Result<Self, AgentsError> {
        Ok(Self {
            compliance: ComplianceGuard::load_default()?,
        })
    }

    /// Creates an [`AgentManager`] backed by an explicit [`ComplianceGuard`].
    #[must_use]
    pub const fn new(compliance: ComplianceGuard) -> Self {
        Self { compliance }
    }

    /// Returns a reference to the mandatory [`ComplianceGuard`].
    #[must_use]
    pub const fn compliance(&self) -> &ComplianceGuard {
        &self.compliance
    }

    /// Validates `spec` against the mandatory [`ComplianceGuard`], spawns the verified
    /// official binary directly (never via a shell), runs ACP `initialize` + `session/new`,
    /// and returns a [`ManagedAgent`] wired to [`RateGuard`].
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError::Config`], [`AgentsError::Compliance`], [`AgentsError::Io`],
    /// or [`AgentsError::Protocol`] if validation, spawning, or ACP initialization fails.
    pub async fn spawn_agent(
        &self,
        spec: &AgentSpec,
        cwd: PathBuf,
        event_tx: mpsc::Sender<AgentEvent>,
        permission_tx: mpsc::Sender<PermissionRequestEvent>,
    ) -> Result<ManagedAgent, AgentsError> {
        self.spawn_agent_with_mcp(spec, cwd, Vec::new(), event_tx, permission_tx)
            .await
    }

    /// Validates `spec` against the mandatory [`ComplianceGuard`], spawns the verified
    /// official binary directly, runs ACP `initialize` + `session/new` with `mcp_servers`
    /// injected, and returns a [`ManagedAgent`] wired to [`RateGuard`].
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError::Config`], [`AgentsError::Compliance`], [`AgentsError::Io`],
    /// or [`AgentsError::Protocol`] if validation, spawning, or ACP initialization fails.
    pub async fn spawn_agent_with_mcp(
        &self,
        spec: &AgentSpec,
        cwd: PathBuf,
        mcp_servers: Vec<McpServer>,
        event_tx: mpsc::Sender<AgentEvent>,
        permission_tx: mpsc::Sender<PermissionRequestEvent>,
    ) -> Result<ManagedAgent, AgentsError> {
        self.spawn_agent_resuming(spec, cwd, mcp_servers, None, event_tx, permission_tx)
            .await
    }

    /// Validates `spec` against the mandatory [`ComplianceGuard`], spawns the verified
    /// official binary directly, injects `mcp_servers`, and attempts ACP `session/load`
    /// when `resume_session_id` is provided (falling back to `session/new`).
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError::Config`], [`AgentsError::Compliance`], [`AgentsError::Io`],
    /// or [`AgentsError::Protocol`] if validation, spawning, or ACP initialization fails.
    pub async fn spawn_agent_resuming(
        &self,
        spec: &AgentSpec,
        cwd: PathBuf,
        mcp_servers: Vec<McpServer>,
        resume_session_id: Option<String>,
        event_tx: mpsc::Sender<AgentEvent>,
        permission_tx: mpsc::Sender<PermissionRequestEvent>,
    ) -> Result<ManagedAgent, AgentsError> {
        spec.validate_syntax()?;
        let approved = self.compliance.authorize_launch(spec).await?;
        let effective_args = spec.effective_args();

        let mut cmd = Command::new(&approved.binary.resolved_path);
        cmd.args(&effective_args)
            .envs(&spec.env)
            .current_dir(&cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd.spawn()?;
        let stdin = child.stdin.take().ok_or_else(|| {
            AgentsError::SessionClosed(format!(
                "failed to open stdin pipe for agent '{}'",
                spec.name
            ))
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            AgentsError::SessionClosed(format!(
                "failed to open stdout pipe for agent '{}'",
                spec.name
            ))
        })?;

        let stderr_task = child.stderr.take().map(|stderr| {
            let name = spec.name.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let safe_line = redact_sensitive_text(&line);
                    tracing::debug!(agent = %name, stderr = %safe_line, "agent stderr");
                }
            })
        });

        let session_options = AcpSessionOptions::new(cwd)
            .with_mcp_servers(mcp_servers)
            .with_resume_session_id(resume_session_id);
        let session = match AcpSession::connect_streams_with_options(
            spec.name.clone(),
            stdin.compat_write(),
            stdout.compat(),
            session_options,
            event_tx.clone(),
            permission_tx,
        )
        .await
        {
            Ok(session) => session,
            Err(err) => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                if let Some(task) = stderr_task {
                    task.abort();
                }
                return Err(err);
            }
        };

        Ok(ManagedAgent {
            session,
            child,
            stderr_task,
            approved,
            rate_guard: self.compliance.rate_guard(),
            event_tx,
        })
    }
}

#[cfg(test)]
mod tests {
    use agent_client_protocol::v1::schema::{
        PermissionOption, ToolCallId, ToolCallUpdate, ToolCallUpdateFields,
    };

    use super::*;

    fn sample_permission_request() -> RequestPermissionRequest {
        RequestPermissionRequest::new(
            "sess-1",
            ToolCallUpdate::new(
                ToolCallId::new("call-1"),
                ToolCallUpdateFields::new().title("Run cargo test".to_string()),
            ),
            vec![
                PermissionOption::new("allow-once", "Allow once", PermissionOptionKind::AllowOnce),
                PermissionOption::new(
                    "allow-always",
                    "Allow always",
                    PermissionOptionKind::AllowAlways,
                ),
                PermissionOption::new(
                    "reject-once",
                    "Reject once",
                    PermissionOptionKind::RejectOnce,
                ),
            ],
        )
    }

    #[test]
    fn resolves_permission_decisions_by_kind() {
        let req = sample_permission_request();

        let allow = resolve_permission_response(&req, PermissionDecision::Allow);
        assert_eq!(
            allow.outcome,
            RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new("allow-once"))
        );

        let allow_always = resolve_permission_response(&req, PermissionDecision::AllowAlways);
        assert_eq!(
            allow_always.outcome,
            RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new("allow-always"))
        );

        let deny = resolve_permission_response(&req, PermissionDecision::Deny);
        assert_eq!(
            deny.outcome,
            RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new("reject-once"))
        );

        // When no matching option exists, fail-closed to Cancelled.
        let no_reject_req = RequestPermissionRequest::new(
            "sess-1",
            ToolCallUpdate::new(ToolCallId::new("call-2"), ToolCallUpdateFields::new()),
            vec![PermissionOption::new(
                "allow-once",
                "Allow once",
                PermissionOptionKind::AllowOnce,
            )],
        );
        let fallback_deny = resolve_permission_response(&no_reject_req, PermissionDecision::Deny);
        assert_eq!(fallback_deny.outcome, RequestPermissionOutcome::Cancelled);
    }
}
