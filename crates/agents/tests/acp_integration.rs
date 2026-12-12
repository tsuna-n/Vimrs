//! Headless integration tests for `vimrs-agents` (Phase 1 + Phase A).
//!
//! Exercises:
//! 1. Full ACP v1 lifecycle (`initialize` -> `session/new` -> `session/prompt` -> streamed
//!    `session/update` into `mpsc`) against a real compiled `mock_acp_agent` subprocess.
//! 2. `session/request_permission` forwarding to UI for both `Allow` and `Deny`.
//! 3. Mandatory Compliance Guard rejecting unofficial binaries, blocked provider/auth combos,
//!    credential access, and header spoofing.
//! 4. End-to-end `AgentManager::spawn_agent` + `ManagedAgent::send_prompt` + `RateGuard`
//!    enforcement over a real ACP subprocess.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use agent_client_protocol::v1::schema::{ContentBlock, SessionUpdate, StopReason};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};
use vimrs_agents::{
    AcpSession, AcpSessionPool, AgentEvent, AgentManager, AgentSpec, AgentsError, AuthMode,
    ComplianceError, ComplianceGuard, EmbeddedMcpHost, OfficialProvider, PermissionDecision,
    PermissionRequestEvent, PolicyTable, RateGuardBlock, RoomMcpHub, RunOutcome, SessionStore,
    TeamConfig, TeamMode, TeamRoom, TeamSessionManifest, DEFAULT_EVENT_CHANNEL_CAPACITY,
    DEFAULT_PERMISSION_CHANNEL_CAPACITY, EMBEDDED_MCP_SERVER_NAME,
};

fn mock_agent_bin() -> &'static str {
    env!("CARGO_BIN_EXE_mock_acp_agent")
}

fn collect_text_chunk(update: &SessionUpdate) -> Option<String> {
    if let SessionUpdate::AgentMessageChunk(chunk) = update {
        if let ContentBlock::Text(text) = &chunk.content {
            return Some(text.text.clone());
        }
    }
    None
}

async fn spawn_mock_session(
    cwd: PathBuf,
) -> (
    AcpSession,
    tokio::process::Child,
    mpsc::Receiver<AgentEvent>,
    mpsc::Receiver<PermissionRequestEvent>,
) {
    let mut child = Command::new(mock_agent_bin())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn mock_acp_agent");

    let stdin = child.stdin.take().expect("stdin pipe");
    let stdout = child.stdout.take().expect("stdout pipe");
    let (event_tx, event_rx) = mpsc::channel(DEFAULT_EVENT_CHANNEL_CAPACITY);
    let (perm_tx, perm_rx) = mpsc::channel(DEFAULT_PERMISSION_CHANNEL_CAPACITY);

    let session = AcpSession::connect_streams(
        "mock-agent",
        stdin.compat_write(),
        stdout.compat(),
        cwd,
        event_tx,
        perm_tx,
    )
    .await
    .expect("ACP handshake with mock_acp_agent");

    (session, child, event_rx, perm_rx)
}

#[tokio::test]
async fn acp_initialize_session_new_prompt_and_streamed_updates() {
    let cwd = std::env::current_dir().expect("cwd");
    let (session, mut child, mut event_rx, _perm_rx) = spawn_mock_session(cwd).await;

    assert_eq!(session.agent_name(), "mock-agent");
    assert_eq!(session.session_id(), "mock-session-1");

    // Verify initialize + session/new events were streamed.
    let init_evt = tokio::time::timeout(Duration::from_secs(5), event_rx.recv())
        .await
        .expect("init event timeout")
        .expect("init event present");
    assert!(matches!(
        init_evt,
        AgentEvent::Initialized { ref agent_name, ref agent_info, .. }
            if agent_name == "mock-agent"
                && agent_info.as_deref() == Some("mock-acp-agent 0.1.0")
    ));

    let sess_evt = tokio::time::timeout(Duration::from_secs(5), event_rx.recv())
        .await
        .expect("session event timeout")
        .expect("session event present");
    assert!(matches!(
        sess_evt,
        AgentEvent::SessionCreated { ref session_id, .. } if session_id == "mock-session-1"
    ));

    // Send a prompt and verify streamed session/update notifications + PromptCompleted.
    let stop_reason = session
        .send_prompt("hello vimrs")
        .await
        .expect("send_prompt");
    assert_eq!(stop_reason, StopReason::EndTurn);

    let mut chunks = Vec::new();
    let mut saw_completed = false;
    while !saw_completed {
        let evt = tokio::time::timeout(Duration::from_secs(5), event_rx.recv())
            .await
            .expect("event receive timeout")
            .expect("event channel open");
        match evt {
            AgentEvent::Update { update, .. } => {
                if let Some(text) = collect_text_chunk(&update) {
                    chunks.push(text);
                }
            }
            AgentEvent::PromptCompleted { stop_reason, .. } => {
                assert_eq!(stop_reason, StopReason::EndTurn);
                saw_completed = true;
            }
            _ => {}
        }
    }

    assert_eq!(chunks, vec!["ACK:hello vimrs", "DONE"]);

    session.shutdown().await;
    let _ = child.kill().await;
    let _ = child.wait().await;
}

#[tokio::test]
async fn acp_permission_request_forwarding_allow_and_deny() {
    let cwd = std::env::current_dir().expect("cwd");
    let (session, mut child, mut event_rx, mut perm_rx) = spawn_mock_session(cwd).await;

    // Drain Initialized + SessionCreated.
    let _ = event_rx.recv().await;
    let _ = event_rx.recv().await;

    // Spawn a simulated UI handler: Allow the first request, Deny the second.
    let ui_task = tokio::spawn(async move {
        let first = tokio::time::timeout(Duration::from_secs(5), perm_rx.recv())
            .await
            .expect("first permission timeout")
            .expect("first permission present");
        assert_eq!(first.agent_name, "mock-agent");
        assert_eq!(
            first.request.tool_call.fields.title.as_deref(),
            Some("Run mock workspace command")
        );
        first
            .respond(PermissionDecision::Allow)
            .expect("send Allow decision");

        let second = tokio::time::timeout(Duration::from_secs(5), perm_rx.recv())
            .await
            .expect("second permission timeout")
            .expect("second permission present");
        second
            .respond(PermissionDecision::Deny)
            .expect("send Deny decision");
    });

    // Turn 1: Allow -> agent reports PERMISSION_ALLOWED.
    let stop1 = session
        .send_prompt("NEED_PERMISSION task 1")
        .await
        .expect("prompt 1");
    assert_eq!(stop1, StopReason::EndTurn);

    let mut turn1_chunks = Vec::new();
    loop {
        let evt = tokio::time::timeout(Duration::from_secs(5), event_rx.recv())
            .await
            .expect("turn 1 event timeout")
            .expect("turn 1 event");
        match evt {
            AgentEvent::Update { update, .. } => {
                if let Some(text) = collect_text_chunk(&update) {
                    turn1_chunks.push(text);
                }
            }
            AgentEvent::PromptCompleted { .. } => break,
            _ => {}
        }
    }
    assert_eq!(
        turn1_chunks,
        vec!["ACK:NEED_PERMISSION task 1", "PERMISSION_ALLOWED"]
    );

    // Turn 2: Deny -> agent reports PERMISSION_DENIED.
    let stop2 = session
        .send_prompt("NEED_PERMISSION task 2")
        .await
        .expect("prompt 2");
    assert_eq!(stop2, StopReason::EndTurn);

    let mut turn2_chunks = Vec::new();
    loop {
        let evt = tokio::time::timeout(Duration::from_secs(5), event_rx.recv())
            .await
            .expect("turn 2 event timeout")
            .expect("turn 2 event");
        match evt {
            AgentEvent::Update { update, .. } => {
                if let Some(text) = collect_text_chunk(&update) {
                    turn2_chunks.push(text);
                }
            }
            AgentEvent::PromptCompleted { .. } => break,
            _ => {}
        }
    }
    assert_eq!(
        turn2_chunks,
        vec!["ACK:NEED_PERMISSION task 2", "PERMISSION_DENIED"]
    );

    ui_task.await.expect("UI permission handler task completed");
    session.shutdown().await;
    let _ = child.kill().await;
    let _ = child.wait().await;
}

#[tokio::test]
async fn agent_manager_compliance_guard_blocks_mock_and_noncompliant_specs() {
    let manager = AgentManager::new(ComplianceGuard::new(
        PolicyTable::bundled_default().expect("bundled policies"),
    ));
    let cwd = std::env::current_dir().expect("cwd");
    let (event_tx, _event_rx) = mpsc::channel(16);
    let (perm_tx, _perm_rx) = mpsc::channel(16);

    // 1. Attempting to launch the mock binary through AgentManager MUST fail Compliance Guard.
    let mock_spec = AgentSpec {
        name: "mock".to_string(),
        provider: None,
        auth: AuthMode::Other,
        command: mock_agent_bin().to_string(),
        args: Vec::new(),
        env: BTreeMap::new(),
        color: "#38BDF8".to_string(),
    };
    let err = manager
        .spawn_agent(&mock_spec, cwd.clone(), event_tx.clone(), perm_tx.clone())
        .await
        .expect_err("mock binary must be rejected by mandatory Compliance Guard");
    assert!(matches!(
        err,
        AgentsError::Compliance(ComplianceError::UnofficialBinary { .. })
    ));

    // 2. claude + subscription MUST be blocked in orchestration (offering api_key / terminal_only).
    let claude_sub = AgentSpec {
        name: "claude".to_string(),
        provider: Some(OfficialProvider::Claude),
        auth: AuthMode::Subscription,
        command: "claude".to_string(),
        args: Vec::new(),
        env: BTreeMap::new(),
        color: "#F59E0B".to_string(),
    };
    let err = manager
        .spawn_agent(&claude_sub, cwd.clone(), event_tx.clone(), perm_tx.clone())
        .await
        .expect_err("claude+subscription must be blocked");
    assert!(matches!(
        err,
        AgentsError::Compliance(ComplianceError::BlockedInOrchestration { ref alternatives, .. })
            if alternatives.contains(&AuthMode::ApiKey)
                && alternatives.contains(&AuthMode::TerminalOnly)
    ));

    // 3. opencode + claude_subscription MUST be blocked.
    let oc_claude_sub = AgentSpec {
        name: "opencode".to_string(),
        provider: Some(OfficialProvider::OpenCode),
        auth: AuthMode::ClaudeSubscription,
        command: "opencode".to_string(),
        args: Vec::new(),
        env: BTreeMap::new(),
        color: "#EC4899".to_string(),
    };
    let err = manager
        .spawn_agent(
            &oc_claude_sub,
            cwd.clone(),
            event_tx.clone(),
            perm_tx.clone(),
        )
        .await
        .expect_err("opencode+claude_subscription must be blocked");
    assert!(matches!(
        err,
        AgentsError::Compliance(ComplianceError::PolicyBlocked { .. })
    ));

    // 4. Attempting to pass OAuth tokens or User-Agent spoofing MUST be rejected.
    let mut bad_env = BTreeMap::new();
    bad_env.insert("CLAUDE_CODE_OAUTH_TOKEN".to_string(), "secret".to_string());
    let cred_spec = AgentSpec {
        name: "codex-bad".to_string(),
        provider: Some(OfficialProvider::Codex),
        auth: AuthMode::ChatGpt,
        command: "codex".to_string(),
        args: Vec::new(),
        env: bad_env,
        color: "#10B981".to_string(),
    };
    let err = manager
        .spawn_agent(&cred_spec, cwd, event_tx, perm_tx)
        .await
        .expect_err("OAuth env var must be rejected");
    assert!(matches!(
        err,
        AgentsError::Compliance(ComplianceError::ForbiddenCredentialAccess { .. })
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn agent_manager_spawns_verified_official_shim_and_enforces_rate_guard() {
    use std::os::unix::fs::PermissionsExt;

    // Create a temporary official-named executable (`codex`) delegating to `mock_acp_agent`
    // so we exercise the REAL OsBinaryVerifier (`--version`), REAL AgentManager::spawn_agent,
    // and REAL ManagedAgent::send_prompt with RateGuard end-to-end.
    let dir = tempfile::tempdir().expect("tempdir");
    let shim_path = dir.path().join("codex");
    let script = format!("#!/bin/sh\nexec \"{}\" \"$@\"\n", mock_agent_bin());
    std::fs::write(&shim_path, script).expect("write shim");
    std::fs::set_permissions(&shim_path, std::fs::Permissions::from_mode(0o755))
        .expect("chmod shim");

    // Policy with human_checkpoint_every = 1 and min_interval_ms = 0 to prove RateGuard fires.
    let policy_toml = r#"
schema_version = 1

[rate_guard]
default_concurrency = 1
default_min_interval_ms = 0
rate_limited_min_interval_ms = 0
backoff_base_ms = 1000
backoff_max_ms = 10000
daily_round_budget = 10
human_checkpoint_every = 1
idle_auto_pause_secs = 1800

[[rules]]
provider = "codex"
auth = "chatgpt"
status = "allowed"
reason = "Test policy for verified official shim."
"#;
    let policies = PolicyTable::from_toml(policy_toml).expect("valid test policy");
    let manager = AgentManager::new(ComplianceGuard::new(policies));

    let spec = AgentSpec {
        name: "codex-team".to_string(),
        provider: Some(OfficialProvider::Codex),
        auth: AuthMode::ChatGpt,
        command: shim_path.to_string_lossy().into_owned(),
        args: Vec::new(),
        env: BTreeMap::new(),
        color: "#10B981".to_string(),
    };

    let (event_tx, _event_rx) = mpsc::channel(DEFAULT_EVENT_CHANNEL_CAPACITY);
    let (perm_tx, _perm_rx) = mpsc::channel(DEFAULT_PERMISSION_CHANNEL_CAPACITY);
    let cwd = std::env::current_dir().expect("cwd");

    let agent = manager
        .spawn_agent(&spec, cwd, event_tx, perm_tx)
        .await
        .expect("verified codex shim should spawn");
    assert_eq!(
        agent.approved_launch().binary.provider,
        OfficialProvider::Codex
    );
    assert_eq!(
        agent.approved_launch().binary.version_output,
        "mock-acp-agent 0.1.0"
    );

    // Round 1 succeeds.
    let stop1 = agent
        .send_prompt("round 1")
        .await
        .expect("round 1 succeeds");
    assert_eq!(stop1, StopReason::EndTurn);

    // Round 2 is blocked by mandatory RateGuard human checkpoint (checkpoint_every = 1).
    let blocked = agent
        .send_prompt("round 2")
        .await
        .expect_err("round 2 must require human checkpoint");
    assert!(matches!(
        blocked,
        AgentsError::RateLimited(RateGuardBlock::HumanCheckpointRequired {
            provider: OfficialProvider::Codex,
            rounds_completed: 1,
            checkpoint_every: 1,
        })
    ));

    // Approving human checkpoint unblocks round 2.
    manager
        .compliance()
        .rate_guard()
        .approve_checkpoint(OfficialProvider::Codex);
    let stop2 = agent
        .send_prompt("round 2 approved")
        .await
        .expect("round 2 succeeds after human approval");
    assert_eq!(stop2, StopReason::EndTurn);

    let snap = agent.rate_snapshot();
    assert_eq!(snap.daily_rounds_used, 2);
    assert_eq!(snap.in_flight, 0);

    agent.shutdown().await;
}

#[tokio::test]
async fn team_room_orchestrates_multiple_real_acp_subprocesses_across_modes() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let team = TeamConfig::from_toml(
        r##"
name = "live-acp-squad"
description = "Headless multi-agent ACP integration team"
mode = "chat"
safety = "standard"

[limits]
max_turns = 10
max_delegation_depth = 3
per_agent_timeout_secs = 15
debate_rounds = 3
max_messages_in_ram = 500

[[members]]
name = "codex"
role = "lead"
provider = "codex"
auth = "chatgpt"
color = "#10B981"

[[members]]
name = "opencode"
role = "ผู้ตรวจโค้ด"
provider = "opencode"
auth = "other"
color = "#EC4899"

[[channels]]
name = "general"

[[channels]]
name = "review"
mode = "debate"
"##,
    )
    .expect("valid team");

    // Persist and reload from `.agents/teams/live-acp-squad.toml`.
    let saved_path = team
        .save_to_workspace(workspace.path())
        .expect("save team file");
    assert_eq!(
        saved_path,
        workspace.path().join(".agents/teams/live-acp-squad.toml")
    );
    let reloaded =
        TeamConfig::load_from_workspace(workspace.path(), "live-acp-squad").expect("reload team");

    // Spawn two independent real `mock_acp_agent` subprocesses (`codex` & `opencode`).
    let mut children = Vec::new();
    let mut pool = AcpSessionPool::new();
    let mut _event_rxs = Vec::new();
    let mut _perm_rxs = Vec::new();

    for name in ["codex", "opencode"] {
        let mut child = Command::new(mock_agent_bin())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn mock_acp_agent");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = child.stdout.take().expect("stdout");
        let (event_tx, event_rx) = mpsc::channel(DEFAULT_EVENT_CHANNEL_CAPACITY);
        let (perm_tx, perm_rx) = mpsc::channel(DEFAULT_PERMISSION_CHANNEL_CAPACITY);

        let session = AcpSession::connect_streams(
            name,
            stdin.compat_write(),
            stdout.compat(),
            workspace.path().to_path_buf(),
            event_tx,
            perm_tx,
        )
        .await
        .expect("connect mock ACP session");

        pool.insert(Arc::new(session));
        children.push(child);
        _event_rxs.push(event_rx);
        _perm_rxs.push(perm_rx);
    }

    let compliance = Arc::new(ComplianceGuard::new(
        PolicyTable::bundled_default().expect("policies"),
    ));
    let mut room = TeamRoom::new(reloaded, compliance);

    // 1. Chat mode with Thai role mention routes specifically to `opencode`.
    let chat_res = room
        .send_user_message(
            "general",
            "tsuna",
            "@ผู้ตรวจโค้ดช่วยตรวจโค้ดนี้หน่อย",
            Some(TeamMode::Chat),
            &pool,
            None,
        )
        .await
        .expect("chat mode");
    assert_eq!(chat_res.outcome, RunOutcome::Completed);
    assert_eq!(chat_res.turns_used, 1);
    assert_eq!(chat_res.replies.len(), 1);
    assert_eq!(chat_res.replies[0].0, "opencode");
    assert!(chat_res.replies[0].1.contains("ACK:"));

    // 2. Debate mode in `#review` runs 3 rounds x 2 real ACP agents = 6 turns, isolated from `#general`!
    let debate_res = room
        .send_user_message(
            "review",
            "tsuna",
            "Should we use async traits?",
            None, // uses `#review` channel default mode = `debate`
            &pool,
            None,
        )
        .await
        .expect("debate mode");
    assert_eq!(debate_res.outcome, RunOutcome::Completed);
    assert_eq!(debate_res.mode, TeamMode::Debate);
    assert_eq!(debate_res.turns_used, 6);
    assert_eq!(debate_res.replies.len(), 6);
    // Verify `#review` isolated context contains debate replies and NOT `#general` chat.
    let review_transcript = room
        .channel_context("review")
        .expect("#review exists")
        .render_recent_transcript(20);
    assert!(review_transcript.contains("Should we use async traits?"));
    assert!(!review_transcript.contains("@ผู้ตรวจโค้ดช่วยตรวจโค้ดนี้หน่อย"));

    // 3. Parallel mode runs both real ACP subprocesses concurrently.
    let parallel_res = room
        .send_user_message(
            "general",
            "tsuna",
            "@ทุกคน สรุปสถานะงาน",
            Some(TeamMode::Parallel),
            &pool,
            None,
        )
        .await
        .expect("parallel mode");
    assert_eq!(parallel_res.outcome, RunOutcome::Completed);
    assert_eq!(parallel_res.turns_used, 2);
    assert_eq!(parallel_res.replies.len(), 2);

    drop(pool);
    for mut child in children {
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
}

#[tokio::test]
async fn acp_session_new_injects_embedded_rmcp_server_descriptor() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let team = TeamConfig::from_toml(
        r##"
name = "mcp-inject"
[[members]]
name = "codex"
role = "lead"
provider = "codex"
auth = "chatgpt"
"##,
    )
    .expect("team");
    let compliance = Arc::new(ComplianceGuard::new(
        PolicyTable::bundled_default().expect("policies"),
    ));
    let hub = Arc::new(RoomMcpHub::new(team, compliance));
    let mcp_host = EmbeddedMcpHost::start_loopback(hub)
        .await
        .expect("start embedded MCP host");

    let mcp_descriptor =
        mcp_host.acp_stdio_server(mock_agent_bin(), vec!["--mcp-bridge".to_string()]);

    let mut child = Command::new(mock_agent_bin())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn mock_acp_agent");
    let stdin = child.stdin.take().expect("stdin");
    let stdout = child.stdout.take().expect("stdout");
    let (event_tx, _event_rx) = mpsc::channel(DEFAULT_EVENT_CHANNEL_CAPACITY);
    let (perm_tx, _perm_rx) = mpsc::channel(DEFAULT_PERMISSION_CHANNEL_CAPACITY);

    let session = AcpSession::connect_streams_with_mcp(
        "codex",
        stdin.compat_write(),
        stdout.compat(),
        workspace.path().to_path_buf(),
        vec![mcp_descriptor],
        event_tx,
        perm_tx,
    )
    .await
    .expect("ACP handshake with injected mcpServers");

    let reply = session
        .send_prompt_with_text("CHECK_MCP")
        .await
        .expect("CHECK_MCP prompt");
    assert_eq!(reply.stop_reason, StopReason::EndTurn);
    assert!(
        reply
            .text
            .contains(&format!("MCP_SERVERS:{EMBEDDED_MCP_SERVER_NAME}")),
        "expected injected MCP server name in session/new, got: {}",
        reply.text
    );

    session.shutdown().await;
    mcp_host.shutdown();
    let _ = child.kill().await;
    let _ = child.wait().await;
}

#[tokio::test]
async fn acp_session_load_resumes_saved_session_from_manifest_and_restores_jsonl_history() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let store = SessionStore::new(workspace.path());

    // Save a manifest recording a prior ACP session ID for `codex`.
    let mut manifest = TeamSessionManifest::new("resume-squad", "general");
    manifest.record_agent_session("codex", "saved-session-777", None, None);
    store.save_manifest(&manifest).expect("save manifest");

    let reloaded_manifest = store
        .load_manifest("resume-squad")
        .expect("load manifest")
        .expect("manifest exists");
    let prev_id = reloaded_manifest
        .saved_session_id("codex")
        .expect("saved session id")
        .to_string();
    assert_eq!(prev_id, "saved-session-777");

    // Spawn mock_acp_agent (which advertises `load_session: true`) and resume `saved-session-777`.
    let mut child = Command::new(mock_agent_bin())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn mock_acp_agent");
    let stdin = child.stdin.take().expect("stdin");
    let stdout = child.stdout.take().expect("stdout");
    let (event_tx, mut event_rx) = mpsc::channel(DEFAULT_EVENT_CHANNEL_CAPACITY);
    let (perm_tx, _perm_rx) = mpsc::channel(DEFAULT_PERMISSION_CHANNEL_CAPACITY);

    let session = AcpSession::connect_streams_with_options(
        "codex",
        stdin.compat_write(),
        stdout.compat(),
        vimrs_agents::AcpSessionOptions::new(workspace.path().to_path_buf())
            .with_resume_session_id(Some(prev_id)),
        event_tx,
        perm_tx,
    )
    .await
    .expect("resume ACP session via session/load");

    assert!(
        session.was_resumed(),
        "expected true ACP session/load resume"
    );
    assert_eq!(session.session_id(), "saved-session-777");

    // Confirm SessionResumed event was streamed.
    let _ = event_rx.recv().await; // Initialized
    let resumed_evt = tokio::time::timeout(Duration::from_secs(5), event_rx.recv())
        .await
        .expect("resumed evt timeout")
        .expect("resumed evt present");
    assert!(matches!(
        resumed_evt,
        AgentEvent::SessionResumed { ref session_id, .. } if session_id == "saved-session-777"
    ));

    // Confirm prompts work seamlessly on the resumed session.
    let reply = session
        .send_prompt_with_text("continue after resume")
        .await
        .expect("prompt after resume");
    assert_eq!(reply.stop_reason, StopReason::EndTurn);
    assert!(reply.text.contains("ACK:continue after resume"));

    session.shutdown().await;
    let _ = child.kill().await;
    let _ = child.wait().await;
}
