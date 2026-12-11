//! Multi-agent message router, bilingual `@mention` resolver, loop guard, per-channel
//! bounded context, Stop All controller, and OpenBot collaboration modes (`chat`, `lead`,
//! `debate`, `parallel`).
//!
//! Zero dependency on `egui`. Consumes **0% idle CPU** (all cancellation and orchestration
//! waits use Tokio `watch` / `mpsc` / `timeout` primitives with zero polling loops).

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;

use crate::acp::{AcpSession, ManagedAgent};
use crate::compliance::{
    validate_no_credential_access_or_spoofing, verify_command_name, ComplianceGuard,
};
use crate::error::AgentsError;
use crate::team::{
    eq_mention_token, TeamConfig, TeamLimits, TeamMember, TeamMode, MAX_MESSAGES_IN_RAM,
};

/// Thai broadcast mention keyword equivalent to `@all`.
pub const THAI_ALL_MENTION: &str = "ทุกคน";

/// Result of resolving `@mention` directives inside a message against a channel's members.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MentionResolution {
    /// True if `@all` or `@ทุกคน` was present in the message.
    pub broadcast_all: bool,
    /// Ordered, deduplicated member names resolved from `@name`, `@role`, or `@all`/`@ทุกคน`.
    pub targets: Vec<String>,
}

/// Resolves `@mention` directives by agent name, Thai/English role name, or `@all` / `@ทุกคน`.
///
/// Handles:
/// - `@all` and `@ทุกคน` (broadcast to all channel members in order)
/// - `@agent_name`, `@english_role`, `@thai_role` (case-insensitive for ASCII)
/// - Punctuation after mentions (`@codex:`, `@หัวหน้า,`)
/// - Unspaced Thai text after Thai mentions (`@หัวหน้าช่วยตรวจโค้ดหน่อย`) using longest-match first
/// - Ignores email addresses (`user@example.com`)
#[must_use]
pub fn resolve_mentions(text: &str, channel_members: &[&TeamMember]) -> MentionResolution {
    // Build a lookup table of (token, member_name) sorted by longest token first so
    // longer roles/names (e.g. "หัวหน้าทีม" vs "หัวหน้า") always win cleanly.
    let mut candidates: Vec<(String, String)> = Vec::new();
    for member in channel_members {
        for token in member.mention_tokens() {
            candidates.push((token, member.name.clone()));
        }
    }
    candidates.sort_by_key(|a| std::cmp::Reverse(a.0.len()));

    let mut broadcast_all = false;
    let mut targets: Vec<String> = Vec::new();
    let mut push_target = |name: &str| {
        if !targets.iter().any(|existing| eq_mention_token(existing, name)) {
            targets.push(name.to_string());
        }
    };

    for (at_idx, _) in text.match_indices('@') {
        if !is_valid_mention_boundary(text, at_idx) {
            continue;
        }
        let rest = &text[at_idx + 1..];
        if rest.is_empty() {
            continue;
        }

        if matches_all_keyword(rest) {
            broadcast_all = true;
            for member in channel_members {
                push_target(&member.name);
            }
            continue;
        }

        // Match longest matching member name or role token at the start of `rest`.
        let mut matched_token: Option<String> = None;
        for (token, _) in &candidates {
            if starts_with_mention_token(rest, token) {
                matched_token = Some(token.clone());
                break;
            }
        }

        if let Some(best_token) = matched_token {
            // If multiple members share the same role (e.g., two `coder`s), include all of them
            // in channel declaration order!
            for member in channel_members {
                if member.matches_mention(&best_token) {
                    push_target(&member.name);
                }
            }
        }
    }

    MentionResolution {
        broadcast_all,
        targets,
    }
}

fn is_valid_mention_boundary(text: &str, at_idx: usize) -> bool {
    if at_idx == 0 {
        return true;
    }
    let Some(prev) = text[..at_idx].chars().next_back() else {
        return true;
    };
    prev.is_whitespace()
        || matches!(
            prev,
            '(' | '[' | '{' | '<' | '"' | '\'' | ',' | ';' | ':' | '/' | '-' | '“' | '‘'
        )
}

fn matches_all_keyword(rest: &str) -> bool {
    if starts_with_ascii_token(rest, "all") {
        return true;
    }
    rest.starts_with(THAI_ALL_MENTION)
}

fn starts_with_mention_token(rest: &str, token: &str) -> bool {
    if token.is_ascii() {
        starts_with_ascii_token(rest, token)
    } else {
        rest.starts_with(token) || rest.to_lowercase().starts_with(&token.to_lowercase())
    }
}

fn starts_with_ascii_token(rest: &str, token: &str) -> bool {
    if rest.len() < token.len() || !rest.is_char_boundary(token.len()) {
        return false;
    }
    let prefix = &rest[..token.len()];
    if !prefix.eq_ignore_ascii_case(token) {
        return false;
    }
    match rest[token.len()..].chars().next() {
        None => true,
        Some(next) => !(next.is_ascii_alphanumeric() || next == '_' || next == '-'),
    }
}

/// Violation reported by [`LoopGuard`] when stopping an unsafe loop or runaway chain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoopGuardViolation {
    /// Total agent turns reached the maximum turn cap (default: 10).
    MaxTurnsExceeded {
        /// Turns already executed in this run.
        used: u32,
        /// Configured turn ceiling.
        max: u32,
    },
    /// Delegation chain depth exceeded the allowed ceiling (default: 3).
    MaxDelegationDepthExceeded {
        /// Attempted delegation depth.
        depth: u32,
        /// Configured delegation depth ceiling.
        max: u32,
    },
    /// An agent attempted to delegate a task to itself.
    SelfDelegation {
        /// Agent that tried to self-delegate.
        agent: String,
    },
    /// Identical delegation `(from -> to, prompt)` repeated inside the same run.
    CycleDetected {
        /// Delegating agent.
        from: String,
        /// Target agent.
        to: String,
    },
    /// Single agent turn exceeded `per_agent_timeout`.
    AgentTimedOut {
        /// Agent whose turn timed out.
        agent: String,
        /// Timeout duration exceeded.
        timeout: Duration,
    },
}

impl fmt::Display for LoopGuardViolation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MaxTurnsExceeded { used, max } => {
                write!(f, "max turns reached ({used}/{max})")
            }
            Self::MaxDelegationDepthExceeded { depth, max } => {
                write!(f, "delegation depth {depth} exceeds max depth {max}")
            }
            Self::SelfDelegation { agent } => {
                write!(f, "self-delegation blocked for agent '{agent}'")
            }
            Self::CycleDetected { from, to } => {
                write!(f, "repeated delegation cycle detected ({from} -> {to})")
            }
            Self::AgentTimedOut { agent, timeout } => {
                write!(f, "agent '{agent}' timed out after {timeout:?}")
            }
        }
    }
}

/// Stateful per-run loop guard enforcing max turns, max delegation depth, self-delegation
/// prevention, cycle detection, and per-agent timeout.
#[derive(Debug)]
pub struct LoopGuard {
    max_turns: u32,
    max_delegation_depth: u32,
    per_agent_timeout: Duration,
    turns_used: u32,
    seen_edges: HashSet<(String, String, String)>,
}

impl LoopGuard {
    /// Builds a new [`LoopGuard`] from validated [`TeamLimits`].
    #[must_use]
    pub fn from_limits(limits: TeamLimits) -> Self {
        Self {
            max_turns: limits.max_turns,
            max_delegation_depth: limits.max_delegation_depth,
            per_agent_timeout: limits.per_agent_timeout(),
            turns_used: 0,
            seen_edges: HashSet::new(),
        }
    }

    /// Configured per-agent execution timeout.
    #[must_use]
    pub const fn per_agent_timeout(&self) -> Duration {
        self.per_agent_timeout
    }

    /// Number of agent turns already reserved/executed in this run.
    #[must_use]
    pub const fn turns_used(&self) -> u32 {
        self.turns_used
    }

    /// Maximum turns permitted in this run.
    #[must_use]
    pub const fn max_turns(&self) -> u32 {
        self.max_turns
    }

    /// Maximum delegation depth permitted in this run.
    #[must_use]
    pub const fn max_delegation_depth(&self) -> u32 {
        self.max_delegation_depth
    }

    /// Validates and reserves a single agent turn.
    ///
    /// # Errors
    ///
    /// Returns [`LoopGuardViolation`] if self-delegation, depth limit, turn cap, or cycle
    /// repetition is violated.
    pub fn reserve_turn(
        &mut self,
        from: Option<&str>,
        to: &str,
        depth: u32,
        fingerprint: &str,
    ) -> Result<u32, LoopGuardViolation> {
        if let Some(src) = from {
            if eq_mention_token(src, to) {
                return Err(LoopGuardViolation::SelfDelegation {
                    agent: to.to_string(),
                });
            }
        }

        if depth > self.max_delegation_depth {
            return Err(LoopGuardViolation::MaxDelegationDepthExceeded {
                depth,
                max: self.max_delegation_depth,
            });
        }

        if self.turns_used >= self.max_turns {
            return Err(LoopGuardViolation::MaxTurnsExceeded {
                used: self.turns_used,
                max: self.max_turns,
            });
        }

        if let Some(src) = from {
            let key = (
                src.to_lowercase(),
                to.to_lowercase(),
                fingerprint.trim().chars().take(160).collect::<String>(),
            );
            if !self.seen_edges.insert(key) {
                return Err(LoopGuardViolation::CycleDetected {
                    from: src.to_string(),
                    to: to.to_string(),
                });
            }
        }

        self.turns_used = self.turns_used.saturating_add(1);
        Ok(self.turns_used)
    }
}

/// Cooperative Stop All controller backed by `tokio::sync::watch` (0% idle CPU).
///
/// Clone this handle freely to trigger [`Self::stop_all`] from the UI or `:AgentStop`
/// while an orchestration run is in flight.
#[derive(Clone, Debug)]
pub struct StopController {
    tx: Arc<watch::Sender<bool>>,
}

impl StopController {
    /// Creates a new non-stopped [`StopController`].
    #[must_use]
    pub fn new() -> Self {
        let (tx, _rx) = watch::channel(false);
        Self { tx: Arc::new(tx) }
    }

    /// Immediately triggers Stop All across every active task watching this controller.
    pub fn stop_all(&self) {
        let _ = self.tx.send(true);
    }

    /// Resets the stop flag to `false` before starting a fresh user-initiated run.
    pub fn reset(&self) {
        let _ = self.tx.send(false);
    }

    /// Returns `true` if Stop All is currently active.
    #[must_use]
    pub fn is_stopped(&self) -> bool {
        *self.tx.borrow()
    }

    /// Subscribes a lightweight [`StopSignal`] for `tokio::select!` racing.
    #[must_use]
    pub fn signal(&self) -> StopSignal {
        StopSignal {
            rx: self.tx.subscribe(),
        }
    }
}

impl Default for StopController {
    fn default() -> Self {
        Self::new()
    }
}

/// Async cancellation signal derived from [`StopController`].
#[derive(Clone, Debug)]
pub struct StopSignal {
    rx: watch::Receiver<bool>,
}

impl StopSignal {
    /// Returns `true` if Stop All has already been triggered.
    #[must_use]
    pub fn is_stopped(&self) -> bool {
        *self.rx.borrow()
    }

    /// Resolves immediately if stopped, otherwise parks with 0% CPU until [`StopController::stop_all`].
    pub async fn cancelled(&mut self) {
        if *self.rx.borrow() {
            return;
        }
        while self.rx.changed().await.is_ok() {
            if *self.rx.borrow() {
                return;
            }
        }
    }
}

/// Author of a message stored inside a [`ChannelContext`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MessageAuthor {
    /// Human user in the editor.
    User(String),
    /// AI team member (agent handle + role).
    Agent {
        /// Agent name.
        name: String,
        /// Agent role.
        role: String,
    },
    /// System / Safe Mode notice.
    System,
}

/// Single chat message inside an isolated channel timeline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoomMessage {
    /// Monotonic per-channel sequence ID.
    pub seq: u64,
    /// Channel name (without `#`).
    pub channel: String,
    /// Message author.
    pub author: MessageAuthor,
    /// Plain-text content.
    pub content: String,
    /// Delegation depth (`0` for direct user/root turns, `1..=3` for worker delegations).
    pub depth: u32,
    /// Debate round number if emitted during [`TeamMode::Debate`].
    pub round: Option<u32>,
}

/// Isolated, RAM-bounded message history for a single channel.
///
/// Retains at most `max_messages_in_ram` (default & ceiling: 500) messages in memory;
/// older entries are evicted from RAM (and counted in `evicted_count` for Phase 5 disk persistence).
#[derive(Clone, Debug)]
pub struct ChannelContext {
    name: String,
    max_messages_in_ram: usize,
    next_seq: u64,
    evicted_count: u64,
    messages: VecDeque<RoomMessage>,
}

impl ChannelContext {
    /// Creates an empty bounded [`ChannelContext`].
    #[must_use]
    pub fn new(name: impl Into<String>, max_messages_in_ram: usize) -> Self {
        let cap = max_messages_in_ram.clamp(1, MAX_MESSAGES_IN_RAM);
        Self {
            name: name.into(),
            max_messages_in_ram: cap,
            next_seq: 1,
            evicted_count: 0,
            messages: VecDeque::with_capacity(cap.min(64)),
        }
    }

    /// Channel name (without `#`).
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Appends a message to this channel, evicting the oldest RAM message if at capacity.
    pub fn push(
        &mut self,
        author: MessageAuthor,
        content: impl Into<String>,
        depth: u32,
        round: Option<u32>,
    ) -> RoomMessage {
        let msg = RoomMessage {
            seq: self.next_seq,
            channel: self.name.clone(),
            author,
            content: content.into(),
            depth,
            round,
        };
        self.next_seq = self.next_seq.saturating_add(1);
        if self.messages.len() >= self.max_messages_in_ram {
            self.messages.pop_front();
            self.evicted_count = self.evicted_count.saturating_add(1);
        }
        self.messages.push_back(msg.clone());
        msg
    }

    /// Current messages held in RAM (always `<= max_messages_in_ram`).
    #[must_use]
    pub const fn messages(&self) -> &VecDeque<RoomMessage> {
        &self.messages
    }

    /// Total number of older messages evicted from RAM due to the 500-message cap.
    #[must_use]
    pub const fn evicted_count(&self) -> u64 {
        self.evicted_count
    }

    /// Renders up to `limit` recent messages from THIS channel only as prompt context.
    #[must_use]
    pub fn render_recent_transcript(&self, limit: usize) -> String {
        let skip = self.messages.len().saturating_sub(limit);
        let mut lines = Vec::new();
        for msg in self.messages.iter().skip(skip) {
            let speaker = match &msg.author {
                MessageAuthor::User(name) => format!("User({name})"),
                MessageAuthor::Agent { name, role } => format!("{name} [{role}]"),
                MessageAuthor::System => "System".to_string(),
            };
            lines.push(format!("[#{} | {}]: {}", self.name, speaker, msg.content));
        }
        lines.join("\n")
    }
}

/// Real-time orchestration events emitted by [`TeamRoom`] over a bounded `mpsc` channel.
#[derive(Clone, Debug)]
pub enum RoomEvent {
    /// A user, agent, or system message was appended to a channel timeline.
    MessagePosted {
        /// Target channel name.
        channel: String,
        /// Posted message.
        message: RoomMessage,
    },
    /// An agent turn started.
    TurnStarted {
        /// Target channel name.
        channel: String,
        /// Agent handle.
        agent: String,
        /// Delegation depth.
        depth: u32,
        /// Debate round (if in `debate` mode).
        round: Option<u32>,
    },
    /// An agent turn completed and produced a response.
    TurnCompleted {
        /// Target channel name.
        channel: String,
        /// Agent handle.
        agent: String,
        /// Delegation depth.
        depth: u32,
        /// Debate round (if in `debate` mode).
        round: Option<u32>,
        /// Response text.
        response: String,
    },
    /// In `lead` mode, one agent delegated work to another via `@mention`.
    Delegated {
        /// Target channel name.
        channel: String,
        /// Delegating agent.
        from: String,
        /// Target worker agent.
        to: String,
        /// Delegation depth (`1..=3`).
        depth: u32,
    },
    /// A guard (Compliance Guard, Rate Guard, or Loop Guard) blocked a turn or delegation.
    GuardBlocked {
        /// Target channel name.
        channel: String,
        /// Affected agent handle.
        agent: String,
        /// Human-readable reason.
        reason: String,
    },
    /// An agent turn exceeded `per_agent_timeout`.
    AgentTimedOut {
        /// Target channel name.
        channel: String,
        /// Agent handle that timed out.
        agent: String,
        /// Timeout duration.
        timeout: Duration,
    },
    /// Stop All interrupted execution.
    StoppedAll {
        /// Active channel name.
        channel: String,
    },
    /// Orchestration run finished.
    RunFinished {
        /// Target channel name.
        channel: String,
        /// Mode used for this run.
        mode: TeamMode,
        /// Total agent turns executed.
        turns_used: u32,
        /// Termination outcome.
        outcome: RunOutcome,
    },
}

/// Outcome of a single [`TeamRoom::send_user_message`] orchestration run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunOutcome {
    /// All scheduled turns finished cleanly.
    Completed,
    /// In `chat` (Manual) mode, no `@mention` matched any member in the channel.
    NoMentionTarget,
    /// Every targeted member was blocked by the mandatory Compliance Guard.
    AllTargetsBlockedByCompliance,
    /// Execution stopped because [`LoopGuard`] hit its ceiling or detected a cycle.
    StoppedByLoopGuard(LoopGuardViolation),
    /// Execution was immediately halted by [`StopController::stop_all`].
    StoppedAll,
}

/// Summary returned by [`TeamRoom::send_user_message`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunSummary {
    /// Channel where the prompt ran.
    pub channel: String,
    /// Effective collaboration mode used.
    pub mode: TeamMode,
    /// Total agent turns executed.
    pub turns_used: u32,
    /// Ordered list of `(agent_name, response)` replies produced during this run.
    pub replies: Vec<(String, String)>,
    /// Final run outcome.
    pub outcome: RunOutcome,
}

/// Execution backend trait for dispatching a prompt to a named agent.
///
/// Production code uses [`ManagedAgentPool`] (every agent verified by [`ComplianceGuard`]
/// and throttled by [`crate::RateGuard`]). Tests may also use [`AcpSessionPool`] or mock
/// executors.
pub trait TurnExecutor: Send + Sync {
    /// Runs a single prompt turn on `agent_name` and returns the agent's text response.
    fn execute_turn<'a>(
        &'a self,
        agent_name: &'a str,
        prompt: &'a str,
    ) -> BoxFuture<'a, Result<String, AgentsError>>;

    /// Best-effort out-of-band cancellation (e.g. ACP `session/cancel`) called on Stop All
    /// or per-agent timeout.
    fn cancel_agent(&self, _agent_name: &str) {}
}

/// Production [`TurnExecutor`] backed by compliance-verified [`ManagedAgent`] handles.
#[derive(Debug, Default)]
pub struct ManagedAgentPool {
    agents: HashMap<String, Arc<ManagedAgent>>,
}

impl ManagedAgentPool {
    /// Creates an empty [`ManagedAgentPool`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a compliance-verified [`ManagedAgent`] by its configured name.
    pub fn insert(&mut self, agent: Arc<ManagedAgent>) {
        self.agents
            .insert(agent.agent_name().to_lowercase(), agent);
    }

    /// Sends ACP `session/cancel` to every agent currently in the pool.
    pub fn cancel_all(&self) {
        for agent in self.agents.values() {
            agent.cancel();
        }
    }
}

impl TurnExecutor for ManagedAgentPool {
    fn execute_turn<'a>(
        &'a self,
        agent_name: &'a str,
        prompt: &'a str,
    ) -> BoxFuture<'a, Result<String, AgentsError>> {
        let key = agent_name.to_lowercase();
        let agent = self.agents.get(&key).cloned();
        let prompt_owned = prompt.to_string();
        let name_owned = agent_name.to_string();
        Box::pin(async move {
            let Some(agent) = agent else {
                return Err(AgentsError::SessionClosed(format!(
                    "agent '{name_owned}' is not connected"
                )));
            };
            let result = agent.send_prompt_with_text(prompt_owned).await?;
            Ok(result.text)
        })
    }

    fn cancel_agent(&self, agent_name: &str) {
        if let Some(agent) = self.agents.get(&agent_name.to_lowercase()) {
            agent.cancel();
        }
    }
}

/// Stream-backed [`TurnExecutor`] over raw [`AcpSession`] handles (used by headless ACP
/// integration tests without bypassing [`TeamRoom`]'s mandatory compliance checks).
#[derive(Debug, Default)]
pub struct AcpSessionPool {
    sessions: HashMap<String, Arc<AcpSession>>,
}

impl AcpSessionPool {
    /// Creates an empty [`AcpSessionPool`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Inserts a connected [`AcpSession`] keyed by its agent name.
    pub fn insert(&mut self, session: Arc<AcpSession>) {
        self.sessions
            .insert(session.agent_name().to_lowercase(), session);
    }
}

impl TurnExecutor for AcpSessionPool {
    fn execute_turn<'a>(
        &'a self,
        agent_name: &'a str,
        prompt: &'a str,
    ) -> BoxFuture<'a, Result<String, AgentsError>> {
        let key = agent_name.to_lowercase();
        let session = self.sessions.get(&key).cloned();
        let prompt_owned = prompt.to_string();
        let name_owned = agent_name.to_string();
        Box::pin(async move {
            let Some(session) = session else {
                return Err(AgentsError::SessionClosed(format!(
                    "session '{name_owned}' is not connected"
                )));
            };
            let result = session.send_prompt_with_text(prompt_owned).await?;
            Ok(result.text)
        })
    }

    fn cancel_agent(&self, agent_name: &str) {
        if let Some(session) = self.sessions.get(&agent_name.to_lowercase()) {
            session.cancel();
        }
    }
}

/// Multi-agent room orchestrator owning team config, isolated per-channel bounded contexts,
/// mandatory [`ComplianceGuard`], and [`StopController`].
#[derive(Debug)]
pub struct TeamRoom {
    team: TeamConfig,
    compliance: Arc<ComplianceGuard>,
    channels: HashMap<String, ChannelContext>,
    stop: StopController,
}

impl TeamRoom {
    /// Creates a new [`TeamRoom`] with isolated bounded contexts for every channel in `team`.
    #[must_use]
    pub fn new(team: TeamConfig, compliance: Arc<ComplianceGuard>) -> Self {
        let mut channels = HashMap::new();
        let cap = team.limits.max_messages_in_ram;
        for ch in &team.channels {
            let name = ch.normalized_name().to_string();
            channels.insert(name.to_lowercase(), ChannelContext::new(name, cap));
        }
        Self {
            team,
            compliance,
            channels,
            stop: StopController::new(),
        }
    }

    /// Active [`TeamConfig`].
    #[must_use]
    pub const fn team(&self) -> &TeamConfig {
        &self.team
    }

    /// Mandatory [`ComplianceGuard`].
    #[must_use]
    pub fn compliance(&self) -> Arc<ComplianceGuard> {
        Arc::clone(&self.compliance)
    }

    /// Returns a clonable [`StopController`] handle for triggering Stop All concurrently
    /// from the UI or `:AgentStop` while a run is executing.
    #[must_use]
    pub fn stop_controller(&self) -> StopController {
        self.stop.clone()
    }

    /// Triggers Stop All immediately.
    pub fn stop_all(&self) {
        self.stop.stop_all();
    }

    /// Returns the isolated [`ChannelContext`] for `channel_name`, if it exists.
    #[must_use]
    pub fn channel_context(&self, channel_name: &str) -> Option<&ChannelContext> {
        let norm = channel_name.trim().trim_start_matches('#').to_lowercase();
        self.channels.get(&norm)
    }

    /// Routes a user message inside `channel_name` according to the active [`TeamMode`]
    /// (`chat`, `lead`, `debate`, or `parallel`), enforcing:
    /// - Per-channel isolated context (bounded to `max_messages_in_ram`, default 500)
    /// - Mandatory [`ComplianceGuard`] check on every target member
    /// - [`LoopGuard`] (`max_turns` <= 10, `max_delegation_depth` <= 3, `per_agent_timeout`,
    ///   self-delegation & cycle prevention)
    /// - Cooperative instant [`StopController`] cancellation
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError::TeamConfig`] if `channel_name` does not exist in the team.
    pub async fn send_user_message(
        &mut self,
        channel_name: &str,
        sender_label: &str,
        content: &str,
        mode_override: Option<TeamMode>,
        executor: &dyn TurnExecutor,
        event_tx: Option<&mpsc::Sender<RoomEvent>>,
    ) -> Result<RunSummary, AgentsError> {
        let channel_cfg = self.team.find_channel(channel_name).cloned().ok_or_else(|| {
            AgentsError::TeamConfig(format!(
                "channel '{channel_name}' not found in team '{}'",
                self.team.name
            ))
        })?;
        let canonical_channel = channel_cfg.normalized_name().to_string();
        let mode = mode_override.or(channel_cfg.mode).unwrap_or(self.team.mode);

        // User message counts as live user interaction for the 30-minute idle auto-pause guard.
        self.compliance.rate_guard().record_user_interaction();
        self.stop.reset();

        // Record the user message inside THIS channel's isolated bounded context.
        let user_msg = self.push_channel_message(
            &canonical_channel,
            MessageAuthor::User(sender_label.to_string()),
            content,
            0,
            None,
        );
        emit(
            event_tx,
            RoomEvent::MessagePosted {
                channel: canonical_channel.clone(),
                message: user_msg,
            },
        )
        .await;

        let mut guard = LoopGuard::from_limits(self.team.limits);
        let mut replies: Vec<(String, String)> = Vec::new();

        let outcome = match mode {
            TeamMode::Chat => {
                self.run_chat_mode(
                    &canonical_channel,
                    content,
                    &mut guard,
                    &mut replies,
                    executor,
                    event_tx,
                )
                .await
            }
            TeamMode::Lead => {
                self.run_lead_mode(
                    &canonical_channel,
                    content,
                    &mut guard,
                    &mut replies,
                    executor,
                    event_tx,
                )
                .await
            }
            TeamMode::Debate => {
                self.run_debate_mode(
                    &canonical_channel,
                    content,
                    &mut guard,
                    &mut replies,
                    executor,
                    event_tx,
                )
                .await
            }
            TeamMode::Parallel => {
                self.run_parallel_mode(
                    &canonical_channel,
                    content,
                    &mut guard,
                    &mut replies,
                    executor,
                    event_tx,
                )
                .await
            }
        };

        let summary = RunSummary {
            channel: canonical_channel.clone(),
            mode,
            turns_used: guard.turns_used(),
            replies,
            outcome: outcome.clone(),
        };

        emit(
            event_tx,
            RoomEvent::RunFinished {
                channel: canonical_channel,
                mode,
                turns_used: summary.turns_used,
                outcome,
            },
        )
        .await;

        Ok(summary)
    }

    async fn run_chat_mode(
        &mut self,
        channel: &str,
        user_content: &str,
        guard: &mut LoopGuard,
        replies: &mut Vec<(String, String)>,
        executor: &dyn TurnExecutor,
        event_tx: Option<&mpsc::Sender<RoomEvent>>,
    ) -> RunOutcome {
        let resolved = {
            let members = self.team.members_in_channel(channel);
            resolve_mentions(user_content, &members)
        };
        if resolved.targets.is_empty() {
            return RunOutcome::NoMentionTarget;
        }

        let eligible = self
            .filter_compliant_targets(channel, &resolved.targets, event_tx)
            .await;
        if eligible.is_empty() {
            return RunOutcome::AllTargetsBlockedByCompliance;
        }

        for target in eligible {
            if self.stop.is_stopped() {
                emit(
                    event_tx,
                    RoomEvent::StoppedAll {
                        channel: channel.to_string(),
                    },
                )
                .await;
                return RunOutcome::StoppedAll;
            }

            if let Err(violation) = guard.reserve_turn(None, &target, 0, user_content) {
                emit(
                    event_tx,
                    RoomEvent::GuardBlocked {
                        channel: channel.to_string(),
                        agent: target,
                        reason: violation.to_string(),
                    },
                )
                .await;
                return RunOutcome::StoppedByLoopGuard(violation);
            }

            let prompt = self.build_prompt(channel, &target, user_content, 0, None);
            match self
                .execute_single_turn(channel, &target, &prompt, 0, None, guard.per_agent_timeout(), executor, event_tx)
                .await
            {
                TurnOutcome::Replied(text) => replies.push((target, text)),
                TurnOutcome::StoppedAll => return RunOutcome::StoppedAll,
                TurnOutcome::TimedOut(timeout) => {
                    return RunOutcome::StoppedByLoopGuard(LoopGuardViolation::AgentTimedOut {
                        agent: target,
                        timeout,
                    });
                }
                TurnOutcome::BlockedOrFailed => {}
            }
        }

        RunOutcome::Completed
    }

    async fn run_lead_mode(
        &mut self,
        channel: &str,
        user_content: &str,
        guard: &mut LoopGuard,
        replies: &mut Vec<(String, String)>,
        executor: &dyn TurnExecutor,
        event_tx: Option<&mpsc::Sender<RoomEvent>>,
    ) -> RunOutcome {
        let initial_targets = {
            let members = self.team.members_in_channel(channel);
            let resolved = resolve_mentions(user_content, &members);
            if !resolved.targets.is_empty() {
                resolved.targets
            } else if let Some(lead) = self.team.lead_in_channel(channel) {
                vec![lead.name.clone()]
            } else {
                Vec::new()
            }
        };

        let eligible_initial = self
            .filter_compliant_targets(channel, &initial_targets, event_tx)
            .await;
        if eligible_initial.is_empty() {
            return RunOutcome::AllTargetsBlockedByCompliance;
        }

        // Queue entries: (delegated_from, target_agent, task_text, depth)
        let mut queue: VecDeque<(Option<String>, String, String, u32)> = VecDeque::new();
        for target in eligible_initial {
            queue.push_back((None, target, user_content.to_string(), 0));
        }

        let mut loop_guard_hit: Option<LoopGuardViolation> = None;

        while let Some((from, target, task_text, depth)) = queue.pop_front() {
            if self.stop.is_stopped() {
                emit(
                    event_tx,
                    RoomEvent::StoppedAll {
                        channel: channel.to_string(),
                    },
                )
                .await;
                return RunOutcome::StoppedAll;
            }

            if let Err(violation) = guard.reserve_turn(from.as_deref(), &target, depth, &task_text)
            {
                emit(
                    event_tx,
                    RoomEvent::GuardBlocked {
                        channel: channel.to_string(),
                        agent: target,
                        reason: violation.to_string(),
                    },
                )
                .await;
                let fatal = matches!(violation, LoopGuardViolation::MaxTurnsExceeded { .. });
                loop_guard_hit = Some(violation);
                if fatal {
                    break;
                }
                continue;
            }

            let prompt = self.build_prompt(channel, &target, &task_text, depth, None);
            let response_text = match self
                .execute_single_turn(
                    channel,
                    &target,
                    &prompt,
                    depth,
                    None,
                    guard.per_agent_timeout(),
                    executor,
                    event_tx,
                )
                .await
            {
                TurnOutcome::Replied(text) => {
                    replies.push((target.clone(), text.clone()));
                    text
                }
                TurnOutcome::StoppedAll => return RunOutcome::StoppedAll,
                TurnOutcome::TimedOut(timeout) => {
                    return RunOutcome::StoppedByLoopGuard(LoopGuardViolation::AgentTimedOut {
                        agent: target,
                        timeout,
                    });
                }
                TurnOutcome::BlockedOrFailed => continue,
            };

            // Inspect the agent's reply for @mention delegations to workers!
            let delegated_raw = {
                let members = self.team.members_in_channel(channel);
                resolve_mentions(&response_text, &members).targets
            };
            let delegated_compliant = self
                .filter_compliant_targets(channel, &delegated_raw, event_tx)
                .await;

            for next_agent in delegated_compliant {
                if eq_mention_token(&next_agent, &target) {
                    // Explicitly block self-delegation without spinning.
                    let violation = LoopGuardViolation::SelfDelegation {
                        agent: next_agent.clone(),
                    };
                    emit(
                        event_tx,
                        RoomEvent::GuardBlocked {
                            channel: channel.to_string(),
                            agent: next_agent,
                            reason: violation.to_string(),
                        },
                    )
                    .await;
                    loop_guard_hit = Some(violation);
                    continue;
                }

                let next_depth = depth.saturating_add(1);
                if next_depth > guard.max_delegation_depth() {
                    let violation = LoopGuardViolation::MaxDelegationDepthExceeded {
                        depth: next_depth,
                        max: guard.max_delegation_depth(),
                    };
                    emit(
                        event_tx,
                        RoomEvent::GuardBlocked {
                            channel: channel.to_string(),
                            agent: next_agent,
                            reason: violation.to_string(),
                        },
                    )
                    .await;
                    loop_guard_hit = Some(violation);
                    continue;
                }

                emit(
                    event_tx,
                    RoomEvent::Delegated {
                        channel: channel.to_string(),
                        from: target.clone(),
                        to: next_agent.clone(),
                        depth: next_depth,
                    },
                )
                .await;

                queue.push_back((
                    Some(target.clone()),
                    next_agent,
                    response_text.clone(),
                    next_depth,
                ));
            }
        }

        match loop_guard_hit {
            Some(v) => RunOutcome::StoppedByLoopGuard(v),
            None => RunOutcome::Completed,
        }
    }

    async fn run_debate_mode(
        &mut self,
        channel: &str,
        user_content: &str,
        guard: &mut LoopGuard,
        replies: &mut Vec<(String, String)>,
        executor: &dyn TurnExecutor,
        event_tx: Option<&mpsc::Sender<RoomEvent>>,
    ) -> RunOutcome {
        let participants_raw = {
            let members = self.team.members_in_channel(channel);
            let resolved = resolve_mentions(user_content, &members);
            if !resolved.targets.is_empty() {
                resolved.targets
            } else {
                members.into_iter().map(|m| m.name.clone()).collect()
            }
        };

        let participants = self
            .filter_compliant_targets(channel, &participants_raw, event_tx)
            .await;
        if participants.is_empty() {
            return RunOutcome::AllTargetsBlockedByCompliance;
        }

        let total_rounds = self.team.limits.debate_rounds;
        for round in 1..=total_rounds {
            for participant in &participants {
                if self.stop.is_stopped() {
                    emit(
                        event_tx,
                        RoomEvent::StoppedAll {
                            channel: channel.to_string(),
                        },
                    )
                    .await;
                    return RunOutcome::StoppedAll;
                }

                let fingerprint = format!("debate-r{round}:{user_content}");
                if let Err(violation) = guard.reserve_turn(None, participant, 0, &fingerprint) {
                    emit(
                        event_tx,
                        RoomEvent::GuardBlocked {
                            channel: channel.to_string(),
                            agent: participant.clone(),
                            reason: violation.to_string(),
                        },
                    )
                    .await;
                    return RunOutcome::StoppedByLoopGuard(violation);
                }

                let task = format!(
                    "[Debate Round {round}/{total_rounds}] Respond constructively to the topic and previous team points: {user_content}"
                );
                let prompt = self.build_prompt(channel, participant, &task, 0, Some(round));

                match self
                    .execute_single_turn(
                        channel,
                        participant,
                        &prompt,
                        0,
                        Some(round),
                        guard.per_agent_timeout(),
                        executor,
                        event_tx,
                    )
                    .await
                {
                    TurnOutcome::Replied(text) => replies.push((participant.clone(), text)),
                    TurnOutcome::StoppedAll => return RunOutcome::StoppedAll,
                    TurnOutcome::TimedOut(timeout) => {
                        return RunOutcome::StoppedByLoopGuard(LoopGuardViolation::AgentTimedOut {
                            agent: participant.clone(),
                            timeout,
                        });
                    }
                    TurnOutcome::BlockedOrFailed => {}
                }
            }
        }

        RunOutcome::Completed
    }

    async fn run_parallel_mode(
        &mut self,
        channel: &str,
        user_content: &str,
        guard: &mut LoopGuard,
        replies: &mut Vec<(String, String)>,
        executor: &dyn TurnExecutor,
        event_tx: Option<&mpsc::Sender<RoomEvent>>,
    ) -> RunOutcome {
        let targets_raw = {
            let members = self.team.members_in_channel(channel);
            let resolved = resolve_mentions(user_content, &members);
            if !resolved.targets.is_empty() {
                resolved.targets
            } else {
                members.into_iter().map(|m| m.name.clone()).collect()
            }
        };

        let eligible = self
            .filter_compliant_targets(channel, &targets_raw, event_tx)
            .await;
        if eligible.is_empty() {
            return RunOutcome::AllTargetsBlockedByCompliance;
        }

        // Reserve LoopGuard turns up front so parallel fan-out NEVER exceeds `max_turns`.
        let mut scheduled: Vec<(String, String)> = Vec::new();
        let mut loop_guard_hit: Option<LoopGuardViolation> = None;

        for target in eligible {
            match guard.reserve_turn(None, &target, 0, user_content) {
                Ok(_) => {
                    let prompt = self.build_prompt(channel, &target, user_content, 0, None);
                    scheduled.push((target, prompt));
                }
                Err(violation) => {
                    emit(
                        event_tx,
                        RoomEvent::GuardBlocked {
                            channel: channel.to_string(),
                            agent: target,
                            reason: violation.to_string(),
                        },
                    )
                    .await;
                    loop_guard_hit = Some(violation);
                    break;
                }
            }
        }

        for (agent, _) in &scheduled {
            emit(
                event_tx,
                RoomEvent::TurnStarted {
                    channel: channel.to_string(),
                    agent: agent.clone(),
                    depth: 0,
                    round: None,
                },
            )
            .await;
        }

        let timeout = guard.per_agent_timeout();
        let active_names: Vec<String> = scheduled.iter().map(|(name, _)| name.clone()).collect();

        // Execute all scheduled targets concurrently without spawning `'static` clones of `&dyn TurnExecutor`.
        let futures_list = scheduled.into_iter().map(|(agent, prompt)| {
            let mut stop_sig = self.stop.signal();
            async move {
                let outcome = tokio::select! {
                    biased;
                    () = stop_sig.cancelled() => {
                        executor.cancel_agent(&agent);
                        ParallelTaskResult::StoppedAll
                    }
                    res = tokio::time::timeout(timeout, executor.execute_turn(&agent, &prompt)) => {
                        match res {
                            Ok(Ok(text)) => ParallelTaskResult::Replied(text),
                            Ok(Err(err)) => ParallelTaskResult::Error(err.to_string()),
                            Err(_) => {
                                executor.cancel_agent(&agent);
                                ParallelTaskResult::TimedOut
                            }
                        }
                    }
                };
                (agent, outcome)
            }
        });

        let results = futures::future::join_all(futures_list).await;

        let mut saw_stop = self.stop.is_stopped();
        let mut first_timeout: Option<String> = None;

        for (agent, outcome) in results {
            match outcome {
                ParallelTaskResult::Replied(text) => {
                    let role = self
                        .team
                        .find_member(&agent)
                        .map(|m| m.role.clone())
                        .unwrap_or_default();
                    let msg = self.push_channel_message(
                        channel,
                        MessageAuthor::Agent {
                            name: agent.clone(),
                            role,
                        },
                        &text,
                        0,
                        None,
                    );
                    emit(
                        event_tx,
                        RoomEvent::MessagePosted {
                            channel: channel.to_string(),
                            message: msg,
                        },
                    )
                    .await;
                    emit(
                        event_tx,
                        RoomEvent::TurnCompleted {
                            channel: channel.to_string(),
                            agent: agent.clone(),
                            depth: 0,
                            round: None,
                            response: text.clone(),
                        },
                    )
                    .await;
                    replies.push((agent, text));
                }
                ParallelTaskResult::StoppedAll => {
                    saw_stop = true;
                }
                ParallelTaskResult::TimedOut => {
                    if first_timeout.is_none() {
                        first_timeout = Some(agent.clone());
                    }
                    emit(
                        event_tx,
                        RoomEvent::AgentTimedOut {
                            channel: channel.to_string(),
                            agent,
                            timeout,
                        },
                    )
                    .await;
                }
                ParallelTaskResult::Error(reason) => {
                    emit(
                        event_tx,
                        RoomEvent::GuardBlocked {
                            channel: channel.to_string(),
                            agent,
                            reason,
                        },
                    )
                    .await;
                }
            }
        }

        if saw_stop {
            for name in active_names {
                executor.cancel_agent(&name);
            }
            emit(
                event_tx,
                RoomEvent::StoppedAll {
                    channel: channel.to_string(),
                },
            )
            .await;
            return RunOutcome::StoppedAll;
        }
        if let Some(agent) = first_timeout {
            return RunOutcome::StoppedByLoopGuard(LoopGuardViolation::AgentTimedOut {
                agent,
                timeout,
            });
        }
        if let Some(v) = loop_guard_hit {
            return RunOutcome::StoppedByLoopGuard(v);
        }
        RunOutcome::Completed
    }

    /// Executes a single turn raced against both `per_agent_timeout` and `StopController`.
    #[allow(clippy::too_many_arguments)]
    async fn execute_single_turn(
        &mut self,
        channel: &str,
        agent: &str,
        prompt: &str,
        depth: u32,
        round: Option<u32>,
        timeout: Duration,
        executor: &dyn TurnExecutor,
        event_tx: Option<&mpsc::Sender<RoomEvent>>,
    ) -> TurnOutcome {
        emit(
            event_tx,
            RoomEvent::TurnStarted {
                channel: channel.to_string(),
                agent: agent.to_string(),
                depth,
                round,
            },
        )
        .await;

        let mut stop_sig = self.stop.signal();
        let outcome = tokio::select! {
            biased;
            () = stop_sig.cancelled() => {
                executor.cancel_agent(agent);
                emit(
                    event_tx,
                    RoomEvent::StoppedAll {
                        channel: channel.to_string(),
                    },
                )
                .await;
                return TurnOutcome::StoppedAll;
            }
            res = tokio::time::timeout(timeout, executor.execute_turn(agent, prompt)) => res,
        };

        match outcome {
            Ok(Ok(text)) => {
                let role = self
                    .team
                    .find_member(agent)
                    .map(|m| m.role.clone())
                    .unwrap_or_default();
                let msg = self.push_channel_message(
                    channel,
                    MessageAuthor::Agent {
                        name: agent.to_string(),
                        role,
                    },
                    &text,
                    depth,
                    round,
                );
                emit(
                    event_tx,
                    RoomEvent::MessagePosted {
                        channel: channel.to_string(),
                        message: msg,
                    },
                )
                .await;
                emit(
                    event_tx,
                    RoomEvent::TurnCompleted {
                        channel: channel.to_string(),
                        agent: agent.to_string(),
                        depth,
                        round,
                        response: text.clone(),
                    },
                )
                .await;
                TurnOutcome::Replied(text)
            }
            Ok(Err(err)) => {
                emit(
                    event_tx,
                    RoomEvent::GuardBlocked {
                        channel: channel.to_string(),
                        agent: agent.to_string(),
                        reason: err.to_string(),
                    },
                )
                .await;
                TurnOutcome::BlockedOrFailed
            }
            Err(_) => {
                executor.cancel_agent(agent);
                emit(
                    event_tx,
                    RoomEvent::AgentTimedOut {
                        channel: channel.to_string(),
                        agent: agent.to_string(),
                        timeout,
                    },
                )
                .await;
                TurnOutcome::TimedOut(timeout)
            }
        }
    }

    /// Filters candidate target names through the mandatory [`ComplianceGuard`] so blocked
    /// members (e.g., `claude+subscription`, `opencode+claude_subscription`, unofficial
    /// binaries, credential leaks) can NEVER be dispatched by any routing mode.
    async fn filter_compliant_targets(
        &self,
        channel: &str,
        targets: &[String],
        event_tx: Option<&mpsc::Sender<RoomEvent>>,
    ) -> Vec<String> {
        let mut allowed = Vec::new();
        for name in targets {
            let Some(member) = self.team.find_member(name) else {
                continue;
            };
            match self.check_member_compliance(member) {
                Ok(()) => allowed.push(member.name.clone()),
                Err(reason) => {
                    emit(
                        event_tx,
                        RoomEvent::GuardBlocked {
                            channel: channel.to_string(),
                            agent: member.name.clone(),
                            reason,
                        },
                    )
                    .await;
                }
            }
        }
        allowed
    }

    fn check_member_compliance(&self, member: &TeamMember) -> Result<(), String> {
        let provider = verify_command_name(&member.command, member.provider)
            .map_err(|err| err.to_string())?;
        validate_no_credential_access_or_spoofing(member.auth, &member.args, &member.env)
            .map_err(|err| err.to_string())?;
        let decision = self.compliance.evaluate_policy(provider, member.auth);
        if decision.is_allowed() {
            Ok(())
        } else {
            Err(format!(
                "blocked by mandatory Safe Mode policy: {decision:?}"
            ))
        }
    }

    fn build_prompt(
        &self,
        channel: &str,
        agent_name: &str,
        task_text: &str,
        depth: u32,
        round: Option<u32>,
    ) -> String {
        let member = self.team.find_member(agent_name);
        let role_header = member.map_or_else(
            || format!("You are agent '{agent_name}'."),
            |m| {
                let mut header = format!("You are '{}' (role: {}).", m.name, m.role);
                if let Some(sys) = &m.system_prompt {
                    header.push(' ');
                    header.push_str(sys);
                }
                header
            },
        );

        let transcript = self
            .channel_context(channel)
            .map(|ctx| ctx.render_recent_transcript(20))
            .unwrap_or_default();

        let meta = match round {
            Some(r) => format!("Channel: #{channel} | Debate Round: {r}"),
            None => format!("Channel: #{channel} | Delegation Depth: {depth}"),
        };

        format!("{role_header}\n{meta}\n\nRecent channel context:\n{transcript}\n\nCurrent instruction:\n{task_text}")
    }

    fn push_channel_message(
        &mut self,
        channel: &str,
        author: MessageAuthor,
        content: &str,
        depth: u32,
        round: Option<u32>,
    ) -> RoomMessage {
        let key = channel.to_lowercase();
        let cap = self.team.limits.max_messages_in_ram;
        let ctx = self
            .channels
            .entry(key)
            .or_insert_with(|| ChannelContext::new(channel.to_string(), cap));
        ctx.push(author, content, depth, round)
    }
}

enum TurnOutcome {
    Replied(String),
    StoppedAll,
    TimedOut(Duration),
    BlockedOrFailed,
}

enum ParallelTaskResult {
    Replied(String),
    StoppedAll,
    TimedOut,
    Error(String),
}

async fn emit(event_tx: Option<&mpsc::Sender<RoomEvent>>, event: RoomEvent) {
    if let Some(tx) = event_tx {
        let _ = tx.send(event).await;
    }
}

/// Helper to spawn and stop a background task set cleanly when shutting down rooms.
pub async fn abort_join_set<T: 'static>(mut set: JoinSet<T>) {
    set.abort_all();
    while set.join_next().await.is_some() {}
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    use super::*;
    use crate::compliance::PolicyTable;

    fn test_team() -> TeamConfig {
        TeamConfig::from_toml(
            r##"
name = "dev-team"
description = "Test team"
mode = "chat"
safety = "standard"

[limits]
max_turns = 10
max_delegation_depth = 3
per_agent_timeout_secs = 2
debate_rounds = 3
max_messages_in_ram = 500

[[members]]
name = "codex"
role = "lead"
provider = "codex"
auth = "chatgpt"
color = "#10B981"

[[members]]
name = "agy"
role = "นักพัฒนา"
role_aliases = ["frontend"]
provider = "agy"
auth = "google"
color = "#6366F1"

[[members]]
name = "opencode"
role = "ผู้ตรวจโค้ด"
provider = "opencode"
auth = "other"
color = "#EC4899"

[[members]]
name = "claude-sub"
role = "tester"
provider = "claude"
auth = "subscription"
color = "#F59E0B"

[[channels]]
name = "general"

[[channels]]
name = "backend"
members = ["codex", "opencode"]
"##,
        )
        .expect("valid test team")
    }

    fn default_compliance() -> Arc<ComplianceGuard> {
        Arc::new(ComplianceGuard::new(
            PolicyTable::bundled_default().expect("policies"),
        ))
    }

    type ScriptHandler = Box<dyn Fn(&str, &str) -> String + Send + Sync>;

    struct ScriptedExecutor {
        handler: ScriptHandler,
        delay: Duration,
        in_flight: AtomicUsize,
        peak_concurrency: AtomicUsize,
        seen_prompts: Mutex<Vec<(String, String)>>,
    }

    impl ScriptedExecutor {
        fn new(handler: impl Fn(&str, &str) -> String + Send + Sync + 'static) -> Self {
            Self {
                handler: Box::new(handler),
                delay: Duration::ZERO,
                in_flight: AtomicUsize::new(0),
                peak_concurrency: AtomicUsize::new(0),
                seen_prompts: Mutex::new(Vec::new()),
            }
        }

        fn with_delay(mut self, delay: Duration) -> Self {
            self.delay = delay;
            self
        }
    }

    impl TurnExecutor for ScriptedExecutor {
        fn execute_turn<'a>(
            &'a self,
            agent_name: &'a str,
            prompt: &'a str,
        ) -> BoxFuture<'a, Result<String, AgentsError>> {
            let name = agent_name.to_string();
            let prompt_owned = prompt.to_string();
            Box::pin(async move {
                let current = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                self.peak_concurrency.fetch_max(current, Ordering::SeqCst);
                if !self.delay.is_zero() {
                    tokio::time::sleep(self.delay).await;
                }
                self.seen_prompts
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push((name.clone(), prompt_owned.clone()));
                let reply = (self.handler)(&name, &prompt_owned);
                self.in_flight.fetch_sub(1, Ordering::SeqCst);
                Ok(reply)
            })
        }
    }

    #[test]
    fn resolves_mentions_by_agent_name_thai_english_roles_and_all() {
        let team = test_team();
        let general = team.members_in_channel("general");

        // Agent name + email ignored
        let r1 = resolve_mentions("send to @codex, ignore user@agy.com", &general);
        assert!(!r1.broadcast_all);
        assert_eq!(r1.targets, vec!["codex"]);

        // English role names
        let r2 = resolve_mentions("@reviewer and @developer please check", &general);
        assert_eq!(r2.targets, vec!["opencode", "agy"]);

        // Thai role names WITH and WITHOUT trailing spaces
        let r3 = resolve_mentions("@หัวหน้าช่วยวางแผน และ @นักพัฒนาช่วยเขียนโค้ด กับ @ผู้ตรวจโค้ด: รีวิวด้วย", &general);
        assert_eq!(r3.targets, vec!["codex", "agy", "opencode"]);

        // @all and Thai @ทุกคน
        let r4 = resolve_mentions("@all sync up", &general);
        assert!(r4.broadcast_all);
        assert_eq!(r4.targets, vec!["codex", "agy", "opencode", "claude-sub"]);

        let r5 = resolve_mentions("@ทุกคนช่วยดูหน่อย", &general);
        assert!(r5.broadcast_all);
        assert_eq!(r5.targets, vec!["codex", "agy", "opencode", "claude-sub"]);
    }

    #[tokio::test]
    async fn chat_mode_routes_mentions_isolates_channels_and_blocks_noncompliant_member() {
        let mut room = TeamRoom::new(test_team(), default_compliance());
        let exec = ScriptedExecutor::new(|agent, _| format!("reply from {agent}"));

        // No mention in chat mode -> NoMentionTarget (0 turns).
        let none = room
            .send_user_message("general", "tsuna", "just thinking aloud", Some(TeamMode::Chat), &exec, None)
            .await
            .expect("chat run");
        assert_eq!(none.outcome, RunOutcome::NoMentionTarget);
        assert_eq!(none.turns_used, 0);

        // Thai role mention routes to agy, while blocked claude-sub is rejected by Compliance Guard!
        let (tx, mut rx) = mpsc::channel(32);
        let res = room
            .send_user_message(
                "general",
                "tsuna",
                "@นักพัฒนา @tester ช่วยดูหน่อย",
                Some(TeamMode::Chat),
                &exec,
                Some(&tx),
            )
            .await
            .expect("chat run");
        assert_eq!(res.outcome, RunOutcome::Completed);
        assert_eq!(res.turns_used, 1);
        assert_eq!(res.replies, vec![("agy".to_string(), "reply from agy".to_string())]);

        // Verify GuardBlocked event was emitted for claude-sub.
        let mut saw_compliance_block = false;
        while let Ok(evt) = rx.try_recv() {
            if let RoomEvent::GuardBlocked { agent, .. } = evt {
                if agent == "claude-sub" {
                    saw_compliance_block = true;
                }
            }
        }
        assert!(saw_compliance_block, "claude-sub must be blocked by Compliance Guard");

        // Per-channel context isolation: message in #backend must NOT see #general history!
        let _ = room
            .send_user_message(
                "backend",
                "tsuna",
                "@opencode check backend api",
                Some(TeamMode::Chat),
                &exec,
                None,
            )
            .await
            .expect("backend run");

        let prompts = exec
            .seen_prompts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let backend_prompt = &prompts.last().expect("backend prompt").1;
        assert!(backend_prompt.contains("check backend api"));
        assert!(
            !backend_prompt.contains("just thinking aloud"),
            "#backend context must remain isolated from #general"
        );
    }

    #[tokio::test]
    async fn lead_mode_delegates_with_depth_3_and_max_10_turns_loop_guards() {
        let mut room = TeamRoom::new(test_team(), default_compliance());

        // Chain: lead(codex, d0) -> agy(d1) -> opencode(d2) -> codex(d3) -> agy(d4 BLOCKED!).
        let step = Arc::new(AtomicUsize::new(0));
        let step_clone = Arc::clone(&step);
        let exec = ScriptedExecutor::new(move |agent, _| {
            let n = step_clone.fetch_add(1, Ordering::SeqCst);
            match (agent, n) {
                ("codex", 0) => "@นักพัฒนา implement feature step 1".to_string(),
                ("agy", 1) => "@ผู้ตรวจโค้ด review implementation step 2".to_string(),
                ("opencode", 2) => "@หัวหน้า verify fix step 3".to_string(),
                ("codex", 3) => "@agy extra step 4 exceeds depth 3".to_string(),
                _ => "done".to_string(),
            }
        });

        let summary = room
            .send_user_message(
                "general",
                "tsuna",
                "build auth module",
                Some(TeamMode::Lead),
                &exec,
                None,
            )
            .await
            .expect("lead run");

        // Depth 0, 1, 2, 3 executed (4 turns total); depth 4 blocked by MaxDelegationDepthExceeded!
        assert_eq!(summary.turns_used, 4);
        assert_eq!(
            summary.outcome,
            RunOutcome::StoppedByLoopGuard(LoopGuardViolation::MaxDelegationDepthExceeded {
                depth: 4,
                max: 3,
            })
        );

        // Now verify max 10 turns cap when Lead fans out `@all` recursively!
        let mut room2 = TeamRoom::new(test_team(), default_compliance());
        let counter = Arc::new(AtomicUsize::new(0));
        let counter_clone = Arc::clone(&counter);
        let fanout_exec = ScriptedExecutor::new(move |agent, _| {
            let i = counter_clone.fetch_add(1, Ordering::SeqCst);
            // Each agent keeps delegating uniquely to the others to force hitting max_turns = 10.
            match agent {
                "codex" => format!("@agy @opencode task-{i}"),
                "agy" => format!("@codex @opencode task-{i}"),
                _ => format!("@codex @agy task-{i}"),
            }
        });

        let capped = room2
            .send_user_message(
                "general",
                "tsuna",
                "start big fanout",
                Some(TeamMode::Lead),
                &fanout_exec,
                None,
            )
            .await
            .expect("capped lead run");
        assert!(capped.turns_used <= 10, "must never exceed max_turns=10");
        assert!(matches!(
            capped.outcome,
            RunOutcome::StoppedByLoopGuard(
                LoopGuardViolation::MaxTurnsExceeded { used: 10, max: 10 }
                    | LoopGuardViolation::MaxDelegationDepthExceeded { .. }
            )
        ));
    }

    #[tokio::test]
    async fn debate_mode_runs_3_rounds_bounded_by_max_10_turns() {
        let mut room = TeamRoom::new(test_team(), default_compliance());
        let exec = ScriptedExecutor::new(|agent, _| format!("{agent} argument"));

        // 3 compliant members (codex, agy, opencode) * 3 rounds = 9 turns (<= 10).
        // claude-sub is skipped by mandatory Compliance Guard!
        let summary = room
            .send_user_message(
                "general",
                "tsuna",
                "Tabs vs spaces?",
                Some(TeamMode::Debate),
                &exec,
                None,
            )
            .await
            .expect("debate run");

        assert_eq!(summary.outcome, RunOutcome::Completed);
        assert_eq!(summary.turns_used, 9);
        assert_eq!(summary.replies.len(), 9);
        assert!(summary.replies.iter().all(|(a, _)| a != "claude-sub"));
    }

    #[tokio::test]
    async fn parallel_mode_runs_concurrently_and_enforces_timeout_and_stop_all() {
        // 1. Verify genuine concurrent fan-out (peak_concurrency >= 2).
        let mut room = TeamRoom::new(test_team(), default_compliance());
        let exec = ScriptedExecutor::new(|agent, _| format!("parallel:{agent}"))
            .with_delay(Duration::from_millis(40));

        let summary = room
            .send_user_message(
                "general",
                "tsuna",
                "analyze repo",
                Some(TeamMode::Parallel),
                &exec,
                None,
            )
            .await
            .expect("parallel run");
        assert_eq!(summary.outcome, RunOutcome::Completed);
        assert_eq!(summary.turns_used, 3);
        assert!(
            exec.peak_concurrency.load(Ordering::SeqCst) >= 2,
            "parallel mode should run agents concurrently"
        );

        // 2. Verify per-agent timeout guard fires cleanly.
        let mut fast_timeout_team = test_team();
        fast_timeout_team.limits.per_agent_timeout_secs = 1;
        let mut room_timeout = TeamRoom::new(fast_timeout_team, default_compliance());
        let slow_exec = ScriptedExecutor::new(|agent, _| format!("late:{agent}"))
            .with_delay(Duration::from_secs(3));
        let timed_out = room_timeout
            .send_user_message(
                "general",
                "tsuna",
                "@codex slow task",
                Some(TeamMode::Chat),
                &slow_exec,
                None,
            )
            .await
            .expect("timeout run");
        assert!(matches!(
            timed_out.outcome,
            RunOutcome::StoppedByLoopGuard(LoopGuardViolation::AgentTimedOut { ref agent, .. })
                if agent == "codex"
        ));

        // 3. Verify Stop All cancels an in-flight parallel run immediately.
        let mut room_stop = TeamRoom::new(test_team(), default_compliance());
        let stop_handle = room_stop.stop_controller();
        let hanging_exec = ScriptedExecutor::new(|agent, _| format!("never:{agent}"))
            .with_delay(Duration::from_secs(10));

        let stopper = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            stop_handle.stop_all();
        });

        let started = tokio::time::Instant::now();
        let stopped = room_stop
            .send_user_message(
                "general",
                "tsuna",
                "long task",
                Some(TeamMode::Parallel),
                &hanging_exec,
                None,
            )
            .await
            .expect("stop all run");
        stopper.await.expect("stopper task");

        assert_eq!(stopped.outcome, RunOutcome::StoppedAll);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "Stop All must abort immediately rather than waiting for timeout"
        );
    }

    #[test]
    fn loop_guard_rejects_self_delegation_and_repeated_cycles() {
        let mut guard = LoopGuard::from_limits(TeamLimits::default());

        // Self-delegation blocked immediately.
        assert_eq!(
            guard.reserve_turn(Some("codex"), "codex", 1, "check again"),
            Err(LoopGuardViolation::SelfDelegation {
                agent: "codex".to_string()
            })
        );

        // First codex -> agy delegation succeeds.
        assert_eq!(
            guard.reserve_turn(Some("codex"), "agy", 1, "same task"),
            Ok(1)
        );
        // Repeated identical codex -> agy delegation in the same run is blocked as a cycle.
        assert_eq!(
            guard.reserve_turn(Some("codex"), "agy", 1, "same task"),
            Err(LoopGuardViolation::CycleDetected {
                from: "codex".to_string(),
                to: "agy".to_string(),
            })
        );
    }

    #[test]
    fn channel_context_bounds_ram_to_500_messages() {
        let mut ctx = ChannelContext::new("general", MAX_MESSAGES_IN_RAM);
        for i in 0..650 {
            ctx.push(MessageAuthor::User("u".to_string()), format!("msg-{i}"), 0, None);
        }
        assert_eq!(ctx.messages().len(), 500);
        assert_eq!(ctx.evicted_count(), 150);
        assert_eq!(
            ctx.messages().front().map(|m| m.content.as_str()),
            Some("msg-150")
        );
        assert_eq!(
            ctx.messages().back().map(|m| m.content.as_str()),
            Some("msg-649")
        );
    }
}
