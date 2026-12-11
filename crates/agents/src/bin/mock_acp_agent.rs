//! Headless mock ACP v1 agent binary used by `vimrs-agents` integration tests.
//!
//! Speaks real Agent Client Protocol v1 over stdio:
//! - Answers `initialize` and `session/new`.
//! - Streams `session/update` text chunks during `session/prompt`.
//! - Sends `session/request_permission` when a prompt contains `NEED_PERMISSION`
//!   and reports whether the client allowed or denied the request.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]
#![warn(missing_docs)]

use std::sync::{Arc, Mutex};

use agent_client_protocol::v1::schema::{
    AgentCapabilities, ContentBlock, ContentChunk, Implementation, InitializeRequest,
    InitializeResponse, LoadSessionRequest, LoadSessionResponse, McpServer, NewSessionRequest,
    NewSessionResponse, PermissionOption, PermissionOptionKind, PromptRequest, PromptResponse,
    RequestPermissionOutcome, RequestPermissionRequest, SessionNotification, SessionUpdate,
    StopReason, TextContent, ToolCallId, ToolCallUpdate, ToolCallUpdateFields,
};
use agent_client_protocol::{Agent, Stdio};

fn mcp_server_name(server: &McpServer) -> &str {
    match server {
        McpServer::Stdio(s) => &s.name,
        McpServer::Http(h) => &h.name,
        McpServer::Sse(s) => &s.name,
        _ => "unknown",
    }
}

fn extract_prompt_text(blocks: &[ContentBlock]) -> String {
    let mut parts = Vec::new();
    for block in blocks {
        if let ContentBlock::Text(text) = block {
            parts.push(text.text.as_str());
        }
    }
    parts.join(" ")
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Support `--version` for end-to-end binary verification tests.
    if std::env::args().nth(1).as_deref() == Some("--version") {
        println!("mock-acp-agent 0.1.0");
        return Ok(());
    }

    let injected_mcp: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let injected_mcp_new = Arc::clone(&injected_mcp);
    let injected_mcp_load = Arc::clone(&injected_mcp);
    let injected_mcp_prompt = Arc::clone(&injected_mcp);

    Agent
        .v1()
        .name("mock-acp-agent")
        .on_receive_request(
            async move |initialize: InitializeRequest, responder, _connection| {
                responder.respond(
                    InitializeResponse::new(initialize.protocol_version)
                        .agent_capabilities(AgentCapabilities::new().load_session(true))
                        .agent_info(Implementation::new("mock-acp-agent", "0.1.0")),
                )
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |load_session: LoadSessionRequest, responder, _connection| {
                let names: Vec<String> = load_session
                    .mcp_servers
                    .iter()
                    .map(|s| mcp_server_name(s).to_string())
                    .collect();
                *injected_mcp_load
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = names;
                responder.respond(LoadSessionResponse::new())
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |new_session: NewSessionRequest, responder, _connection| {
                let names: Vec<String> = new_session
                    .mcp_servers
                    .iter()
                    .map(|s| mcp_server_name(s).to_string())
                    .collect();
                *injected_mcp_new
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = names;
                responder.respond(NewSessionResponse::new("mock-session-1"))
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |prompt: PromptRequest, responder, connection| {
                // Spawn off the dispatch loop so outgoing `session/request_permission`
                // requests can receive client responses without deadlocking.
                let cx = connection.clone();
                let mcp_list = injected_mcp_prompt
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                connection.spawn(async move {
                    let session_id = prompt.session_id.clone();
                    let prompt_text = extract_prompt_text(&prompt.prompt);

                    cx.send_notification(SessionNotification::new(
                        session_id.clone(),
                        SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
                            TextContent::new(format!("ACK:{prompt_text}")),
                        ))),
                    ))?;

                    if prompt_text.contains("CHECK_MCP") {
                        cx.send_notification(SessionNotification::new(
                            session_id.clone(),
                            SessionUpdate::AgentMessageChunk(ContentChunk::new(
                                ContentBlock::Text(TextContent::new(format!(
                                    "MCP_SERVERS:{}",
                                    mcp_list.join(",")
                                ))),
                            )),
                        ))?;
                    } else if prompt_text.contains("NEED_PERMISSION") {
                        let perm_req = RequestPermissionRequest::new(
                            session_id.clone(),
                            ToolCallUpdate::new(
                                ToolCallId::new("mock-tool-1"),
                                ToolCallUpdateFields::new()
                                    .title("Run mock workspace command".to_string()),
                            ),
                            vec![
                                PermissionOption::new(
                                    "allow-once",
                                    "Allow once",
                                    PermissionOptionKind::AllowOnce,
                                ),
                                PermissionOption::new(
                                    "reject-once",
                                    "Reject once",
                                    PermissionOptionKind::RejectOnce,
                                ),
                            ],
                        );

                        let perm_resp = cx.send_request(perm_req).block_task().await?;
                        let outcome_tag = match perm_resp.outcome {
                            RequestPermissionOutcome::Selected(selected)
                                if selected.option_id.0.as_ref() == "allow-once" =>
                            {
                                "PERMISSION_ALLOWED"
                            }
                            RequestPermissionOutcome::Selected(_) => "PERMISSION_DENIED",
                            RequestPermissionOutcome::Cancelled => "PERMISSION_CANCELLED",
                            _ => "PERMISSION_UNKNOWN",
                        };

                        cx.send_notification(SessionNotification::new(
                            session_id.clone(),
                            SessionUpdate::AgentMessageChunk(ContentChunk::new(
                                ContentBlock::Text(TextContent::new(outcome_tag)),
                            )),
                        ))?;
                    } else {
                        cx.send_notification(SessionNotification::new(
                            session_id.clone(),
                            SessionUpdate::AgentMessageChunk(ContentChunk::new(
                                ContentBlock::Text(TextContent::new("DONE")),
                            )),
                        ))?;
                    }

                    responder.respond(PromptResponse::new(StopReason::EndTurn))
                })
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_to(Stdio::new())
        .await?;

    Ok(())
}
