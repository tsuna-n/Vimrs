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

use agent_client_protocol::v1::schema::{ContentBlock, SessionUpdate};
use futures::future::BoxFuture;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use vimrs_config::SecretRedactor;

use crate::acp::{AcpSession, AgentEvent, ManagedAgent};
use crate::assist::CodeContext;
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
        if !targets
            .iter()
            .any(|existing| eq_mention_token(existing, name))
        {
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
/// Retains at most `max_messages_in_ram` (default & ceiling: 500) AND at most `max_bytes_in_ram`
/// (`2 MiB`) of message text in memory; older entries are evicted automatically via FIFO ring
/// semantics.
#[derive(Clone, Debug)]
pub struct ChannelContext {
    name: String,
    max_messages_in_ram: usize,
    max_bytes_in_ram: usize,
    total_bytes: usize,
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
            max_bytes_in_ram: crate::bounds::MAX_CHANNEL_RAM_BYTES,
            total_bytes: 0,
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

    /// Approximate heap bytes currently occupied by messages stored in this channel.
    #[must_use]
    pub const fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    /// Appends a message to this channel, bounding single-message size and evicting oldest
    /// RAM messages whenever count or heap byte limits would be exceeded.
    pub fn push(
        &mut self,
        author: MessageAuthor,
        content: impl Into<String>,
        depth: u32,
        round: Option<u32>,
    ) -> RoomMessage {
        let raw_content: String = content.into();
        let max_single = crate::bounds::MAX_TOOL_OUTPUT_BYTES * 8;
        let bounded_content = if raw_content.len() > max_single {
            crate::bounds::truncate_with_head_tail_summary(&raw_content, max_single).into_owned()
        } else {
            raw_content
        };
        let msg_weight = bounded_content.len().saturating_add(64);
        let msg = RoomMessage {
            seq: self.next_seq,
            channel: self.name.clone(),
            author,
            content: bounded_content,
            depth,
            round,
        };
        self.next_seq = self.next_seq.saturating_add(1);
        while self.messages.len() >= self.max_messages_in_ram
            || (!self.messages.is_empty()
                && self.total_bytes.saturating_add(msg_weight) > self.max_bytes_in_ram)
        {
            if let Some(evicted) = self.messages.pop_front() {
                self.total_bytes = self
                    .total_bytes
                    .saturating_sub(evicted.content.len().saturating_add(64));
                self.evicted_count = self.evicted_count.saturating_add(1);
            } else {
                break;
            }
        }
        self.total_bytes = self.total_bytes.saturating_add(msg_weight);
        self.messages.push_back(msg.clone());
        msg
    }

    /// Current messages held in RAM (always `<= max_messages_in_ram` and `<= max_bytes_in_ram`).
    #[must_use]
    pub const fn messages(&self) -> &VecDeque<RoomMessage> {
        &self.messages
    }

    /// Total number of older messages evicted from RAM due to the count/byte caps.
    #[must_use]
    pub const fn evicted_count(&self) -> u64 {
        self.evicted_count
    }

    /// Renders up to `limit` recent messages from THIS channel only as prompt context.
    #[must_use]
    pub fn render_recent_transcript(&self, limit: usize) -> String {
        self.render_recent_transcript_budgeted(limit, crate::bounds::MAX_PROMPT_TRANSCRIPT_BYTES)
    }

    /// Renders recent messages from THIS channel bounded by both message `limit` and total
    /// `max_bytes`, preserving newest messages cleanly without blowing prompt context budgets.
    #[must_use]
    pub fn render_recent_transcript_budgeted(&self, limit: usize, max_bytes: usize) -> String {
        if limit == 0 || max_bytes == 0 || self.messages.is_empty() {
            return String::new();
        }
        let max_line_bytes = crate::bounds::MAX_TOOL_OUTPUT_BYTES;
        let mut selected_rev = Vec::new();
        let mut used_bytes = 0usize;
        let mut omitted = 0usize;

        for msg in self.messages.iter().rev().take(limit) {
            let speaker = match &msg.author {
                MessageAuthor::User(name) => format!("User({name})"),
                MessageAuthor::Agent { name, role } => format!("{name} [{role}]"),
                MessageAuthor::System => "System".to_string(),
            };
            let body = crate::bounds::truncate_with_head_tail_summary(&msg.content, max_line_bytes);
            let formatted = format!("[#{} | {}]: {}", self.name, speaker, body);
            let next_bytes = used_bytes
                .saturating_add(formatted.len())
                .saturating_add(usize::from(!selected_rev.is_empty()));
            if next_bytes > max_bytes && !selected_rev.is_empty() {
                omitted = omitted.saturating_add(1);
                continue;
            }
            used_bytes = next_bytes;
            selected_rev.push(formatted);
        }

        if omitted > 0 {
            selected_rev.push(format!(
                "[#{} | Context Summary]: ({omitted} older recent turn(s) omitted to fit prompt byte budget)",
                self.name
            ));
        }
        selected_rev.reverse();
        selected_rev.join("\n")
    }
}

/// Parameters for dispatching a user message into a [`TeamRoom`] channel via
/// [`TeamRoom::send_user_message_with_extras`].
#[derive(Clone, Debug)]
pub struct UserMessageRequest<'a> {
    /// Target channel name (with or without leading `#`).
    pub channel: &'a str,
    /// Display label for the human sender (e.g. `"You"`).
    pub sender_label: &'a str,
    /// User message content (including any leading `@mentions`).
    pub content: &'a str,
    /// Optional per-run collaboration mode override.
    pub mode_override: Option<TeamMode>,
    /// Optional skill prompt blocks and active editor context.
    pub extras: &'a PromptExtras,
}

/// Optional skill prompt blocks and active editor context injected into routed agent turns.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PromptExtras {
    /// Rendered `<skill ...>` prompt injection blocks (e.g. from [`crate::render_skill_injection`]).
    pub skill_blocks: Vec<String>,
    /// Optional active editor file/selection context attached to the prompt.
    pub editor_context: Option<CodeContext>,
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
    /// Live incremental response text chunk streamed from an active agent turn.
    TurnChunk {
        /// Target channel name.
        channel: String,
        /// Agent handle streaming this delta.
        agent: String,
        /// Incremental text delta.
        text_delta: String,
    },
    /// One or more local skills were invoked for the resolved target agents.
    SkillInvoked {
        /// Target channel name.
        channel: String,
        /// Invoked skill name.
        skill_name: String,
        /// Target agent handles receiving the skill instructions.
        targets: Vec<String>,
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

/// Converts a live ACP [`AgentEvent`] text chunk (`SessionUpdate::AgentMessageChunk`) into a
/// [`RoomEvent::TurnChunk`] for `channel`, returning `None` for non-text or empty updates.
#[must_use]
pub fn agent_event_to_turn_chunk(channel: &str, event: &AgentEvent) -> Option<RoomEvent> {
    let AgentEvent::Update {
        agent_name, update, ..
    } = event
    else {
        return None;
    };
    let SessionUpdate::AgentMessageChunk(chunk) = update.as_ref() else {
        return None;
    };
    let ContentBlock::Text(text) = &chunk.content else {
        return None;
    };
    if text.text.is_empty() {
        return None;
    }
    Some(RoomEvent::TurnChunk {
        channel: channel.to_string(),
        agent: agent_name.clone(),
        text_delta: text.text.clone(),
    })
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

    /// Runs a single prompt turn on `agent_name`, optionally streaming incremental text deltas
    /// into `chunk_tx` while returning the full response text.
    ///
    /// Defaults to [`Self::execute_turn`] for full backward compatibility with mock executors.
    fn execute_turn_streaming<'a>(
        &'a self,
        agent_name: &'a str,
        prompt: &'a str,
        _chunk_tx: Option<mpsc::Sender<String>>,
    ) -> BoxFuture<'a, Result<String, AgentsError>> {
        self.execute_turn(agent_name, prompt)
    }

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
        self.agents.insert(agent.agent_name().to_lowercase(), agent);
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
        self.execute_turn_streaming(agent_name, prompt, None)
    }

    fn execute_turn_streaming<'a>(
        &'a self,
        agent_name: &'a str,
        prompt: &'a str,
        chunk_tx: Option<mpsc::Sender<String>>,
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
            let result = agent.send_prompt_streaming(prompt_owned, chunk_tx).await?;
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
        self.execute_turn_streaming(agent_name, prompt, None)
    }

    fn execute_turn_streaming<'a>(
        &'a self,
        agent_name: &'a str,
        prompt: &'a str,
        chunk_tx: Option<mpsc::Sender<String>>,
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
            let result = session
                .send_prompt_streaming(prompt_owned, chunk_tx)
                .await?;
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

    /// Replaces or hydrates the bounded [`ChannelContext`] for `channel` (for example, after
    /// restoring persisted JSONL history from [`crate::SessionStore::restore_channel_context`])
    /// so subsequent turns preserve multi-turn conversation memory.
    pub fn hydrate_channel(&mut self, channel: &str, ctx: ChannelContext) {
        let norm = channel.trim().trim_start_matches('#').to_lowercase();
        self.channels.insert(norm, ctx);
    }

    /// Updates the collaboration [`TeamMode`] for either a specific channel (`Some(name)`) or
    /// the team-wide default (`None`), e.g. from `/mode <chat|lead|debate|parallel>`.
    pub fn set_mode(&mut self, channel: Option<&str>, mode: TeamMode) {
        match channel {
            Some(ch_name) => {
                let norm = ch_name.trim().trim_start_matches('#');
                if let Some(ch) = self
                    .team
                    .channels
                    .iter_mut()
                    .find(|c| eq_mention_token(c.normalized_name(), norm))
                {
                    ch.mode = Some(mode);
                }
            }
            None => {
                self.team.mode = mode;
            }
        }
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
        let extras = PromptExtras::default();
        self.send_user_message_with_extras(
            UserMessageRequest {
                channel: channel_name,
                sender_label,
                content,
                mode_override,
                extras: &extras,
            },
            executor,
            event_tx,
        )
        .await
    }

    /// Routes a user message inside `request.channel` with optional [`PromptExtras`] (local
    /// `SKILL.md` prompt blocks and active editor context), streaming live [`RoomEvent::TurnChunk`]
    /// and [`RoomEvent::SkillInvoked`] updates when `event_tx` is provided.
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError::TeamConfig`] if `request.channel` does not exist in the team.
    pub async fn send_user_message_with_extras(
        &mut self,
        request: UserMessageRequest<'_>,
        executor: &dyn TurnExecutor,
        event_tx: Option<&mpsc::Sender<RoomEvent>>,
    ) -> Result<RunSummary, AgentsError> {
        let UserMessageRequest {
            channel: channel_name,
            sender_label,
            content,
            mode_override,
            extras,
        } = request;
        let channel_cfg = self
            .team
            .find_channel(channel_name)
            .cloned()
            .ok_or_else(|| {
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
        let mut run_ctx = ModeRunContext {
            channel: &canonical_channel,
            user_content: content,
            extras,
            guard: &mut guard,
            replies: &mut replies,
            executor,
            event_tx,
        };

        let outcome = match mode {
            TeamMode::Chat => self.run_chat_mode(&mut run_ctx).await,
            TeamMode::Lead => self.run_lead_mode(&mut run_ctx).await,
            TeamMode::Debate => self.run_debate_mode(&mut run_ctx).await,
            TeamMode::Parallel => self.run_parallel_mode(&mut run_ctx).await,
            // Structured Planner -> Coder -> Reviewer orchestration runs via `AiTeamPipeline`;
            // fall back to Lead routing when invoked through the legacy chat-room router.
            TeamMode::StructuredPipeline => self.run_lead_mode(&mut run_ctx).await,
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

    async fn run_chat_mode(&mut self, ctx: &mut ModeRunContext<'_>) -> RunOutcome {
        let resolved = {
            let members = self.team.members_in_channel(ctx.channel);
            resolve_mentions(ctx.user_content, &members)
        };
        if resolved.targets.is_empty() {
            return RunOutcome::NoMentionTarget;
        }

        let eligible = self
            .filter_compliant_targets(ctx.channel, &resolved.targets, ctx.event_tx)
            .await;
        if eligible.is_empty() {
            return RunOutcome::AllTargetsBlockedByCompliance;
        }
        emit_invoked_skills(ctx.channel, ctx.extras, &eligible, ctx.event_tx).await;

        for target in eligible {
            if self.stop.is_stopped() {
                emit(
                    ctx.event_tx,
                    RoomEvent::StoppedAll {
                        channel: ctx.channel.to_string(),
                    },
                )
                .await;
                return RunOutcome::StoppedAll;
            }

            if let Err(violation) = ctx.guard.reserve_turn(None, &target, 0, ctx.user_content) {
                emit(
                    ctx.event_tx,
                    RoomEvent::GuardBlocked {
                        channel: ctx.channel.to_string(),
                        agent: target,
                        reason: violation.to_string(),
                    },
                )
                .await;
                return RunOutcome::StoppedByLoopGuard(violation);
            }

            let prompt =
                self.build_prompt(ctx.channel, &target, ctx.user_content, 0, None, ctx.extras);
            match self
                .execute_single_turn(SingleTurnParams {
                    channel: ctx.channel,
                    agent: &target,
                    prompt: &prompt,
                    depth: 0,
                    round: None,
                    timeout: ctx.guard.per_agent_timeout(),
                    executor: ctx.executor,
                    event_tx: ctx.event_tx,
                })
                .await
            {
                TurnOutcome::Replied(text) => ctx.replies.push((target, text)),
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

    async fn run_lead_mode(&mut self, ctx: &mut ModeRunContext<'_>) -> RunOutcome {
        let initial_targets = {
            let members = self.team.members_in_channel(ctx.channel);
            let resolved = resolve_mentions(ctx.user_content, &members);
            if !resolved.targets.is_empty() {
                resolved.targets
            } else if let Some(lead) = self.team.lead_in_channel(ctx.channel) {
                vec![lead.name.clone()]
            } else {
                Vec::new()
            }
        };

        let eligible_initial = self
            .filter_compliant_targets(ctx.channel, &initial_targets, ctx.event_tx)
            .await;
        if eligible_initial.is_empty() {
            return RunOutcome::AllTargetsBlockedByCompliance;
        }
        emit_invoked_skills(ctx.channel, ctx.extras, &eligible_initial, ctx.event_tx).await;

        // Queue entries: (delegated_from, target_agent, task_text, depth)
        let mut queue: VecDeque<(Option<String>, String, String, u32)> = VecDeque::new();
        for target in eligible_initial {
            queue.push_back((None, target, ctx.user_content.to_string(), 0));
        }

        let mut loop_guard_hit: Option<LoopGuardViolation> = None;

        while let Some((from, target, task_text, depth)) = queue.pop_front() {
            if self.stop.is_stopped() {
                emit(
                    ctx.event_tx,
                    RoomEvent::StoppedAll {
                        channel: ctx.channel.to_string(),
                    },
                )
                .await;
                return RunOutcome::StoppedAll;
            }

            if let Err(violation) =
                ctx.guard
                    .reserve_turn(from.as_deref(), &target, depth, &task_text)
            {
                emit(
                    ctx.event_tx,
                    RoomEvent::GuardBlocked {
                        channel: ctx.channel.to_string(),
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

            let prompt =
                self.build_prompt(ctx.channel, &target, &task_text, depth, None, ctx.extras);
            let response_text = match self
                .execute_single_turn(SingleTurnParams {
                    channel: ctx.channel,
                    agent: &target,
                    prompt: &prompt,
                    depth,
                    round: None,
                    timeout: ctx.guard.per_agent_timeout(),
                    executor: ctx.executor,
                    event_tx: ctx.event_tx,
                })
                .await
            {
                TurnOutcome::Replied(text) => {
                    ctx.replies.push((target.clone(), text.clone()));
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
                let members = self.team.members_in_channel(ctx.channel);
                resolve_mentions(&response_text, &members).targets
            };
            let delegated_compliant = self
                .filter_compliant_targets(ctx.channel, &delegated_raw, ctx.event_tx)
                .await;

            for next_agent in delegated_compliant {
                if eq_mention_token(&next_agent, &target) {
                    // Explicitly block self-delegation without spinning.
                    let violation = LoopGuardViolation::SelfDelegation {
                        agent: next_agent.clone(),
                    };
                    emit(
                        ctx.event_tx,
                        RoomEvent::GuardBlocked {
                            channel: ctx.channel.to_string(),
                            agent: next_agent,
                            reason: violation.to_string(),
                        },
                    )
                    .await;
                    loop_guard_hit = Some(violation);
                    continue;
                }

                let next_depth = depth.saturating_add(1);
                if next_depth > ctx.guard.max_delegation_depth() {
                    let violation = LoopGuardViolation::MaxDelegationDepthExceeded {
                        depth: next_depth,
                        max: ctx.guard.max_delegation_depth(),
                    };
                    emit(
                        ctx.event_tx,
                        RoomEvent::GuardBlocked {
                            channel: ctx.channel.to_string(),
                            agent: next_agent,
                            reason: violation.to_string(),
                        },
                    )
                    .await;
                    loop_guard_hit = Some(violation);
                    continue;
                }

                emit(
                    ctx.event_tx,
                    RoomEvent::Delegated {
                        channel: ctx.channel.to_string(),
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

    async fn run_debate_mode(&mut self, ctx: &mut ModeRunContext<'_>) -> RunOutcome {
        let participants_raw = {
            let members = self.team.members_in_channel(ctx.channel);
            let resolved = resolve_mentions(ctx.user_content, &members);
            if !resolved.targets.is_empty() {
                resolved.targets
            } else {
                members.into_iter().map(|m| m.name.clone()).collect()
            }
        };

        let participants = self
            .filter_compliant_targets(ctx.channel, &participants_raw, ctx.event_tx)
            .await;
        if participants.is_empty() {
            return RunOutcome::AllTargetsBlockedByCompliance;
        }
        emit_invoked_skills(ctx.channel, ctx.extras, &participants, ctx.event_tx).await;

        let total_rounds = self.team.limits.debate_rounds;
        for round in 1..=total_rounds {
            for participant in &participants {
                if self.stop.is_stopped() {
                    emit(
                        ctx.event_tx,
                        RoomEvent::StoppedAll {
                            channel: ctx.channel.to_string(),
                        },
                    )
                    .await;
                    return RunOutcome::StoppedAll;
                }

                let fingerprint = format!("debate-r{round}:{}", ctx.user_content);
                if let Err(violation) = ctx.guard.reserve_turn(None, participant, 0, &fingerprint) {
                    emit(
                        ctx.event_tx,
                        RoomEvent::GuardBlocked {
                            channel: ctx.channel.to_string(),
                            agent: participant.clone(),
                            reason: violation.to_string(),
                        },
                    )
                    .await;
                    return RunOutcome::StoppedByLoopGuard(violation);
                }

                let task = format!(
                    "[Debate Round {round}/{total_rounds}] Respond constructively to the topic and previous team points: {}",
                    ctx.user_content
                );
                let prompt =
                    self.build_prompt(ctx.channel, participant, &task, 0, Some(round), ctx.extras);

                match self
                    .execute_single_turn(SingleTurnParams {
                        channel: ctx.channel,
                        agent: participant,
                        prompt: &prompt,
                        depth: 0,
                        round: Some(round),
                        timeout: ctx.guard.per_agent_timeout(),
                        executor: ctx.executor,
                        event_tx: ctx.event_tx,
                    })
                    .await
                {
                    TurnOutcome::Replied(text) => ctx.replies.push((participant.clone(), text)),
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

    async fn run_parallel_mode(&mut self, ctx: &mut ModeRunContext<'_>) -> RunOutcome {
        let targets_raw = {
            let members = self.team.members_in_channel(ctx.channel);
            let resolved = resolve_mentions(ctx.user_content, &members);
            if !resolved.targets.is_empty() {
                resolved.targets
            } else {
                members.into_iter().map(|m| m.name.clone()).collect()
            }
        };

        let eligible = self
            .filter_compliant_targets(ctx.channel, &targets_raw, ctx.event_tx)
            .await;
        if eligible.is_empty() {
            return RunOutcome::AllTargetsBlockedByCompliance;
        }
        emit_invoked_skills(ctx.channel, ctx.extras, &eligible, ctx.event_tx).await;

        // Reserve LoopGuard turns up front so parallel fan-out NEVER exceeds `max_turns`.
        let mut scheduled: Vec<(String, String)> = Vec::new();
        let mut loop_guard_hit: Option<LoopGuardViolation> = None;

        for target in eligible {
            match ctx.guard.reserve_turn(None, &target, 0, ctx.user_content) {
                Ok(_) => {
                    let prompt = self.build_prompt(
                        ctx.channel,
                        &target,
                        ctx.user_content,
                        0,
                        None,
                        ctx.extras,
                    );
                    scheduled.push((target, prompt));
                }
                Err(violation) => {
                    emit(
                        ctx.event_tx,
                        RoomEvent::GuardBlocked {
                            channel: ctx.channel.to_string(),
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
                ctx.event_tx,
                RoomEvent::TurnStarted {
                    channel: ctx.channel.to_string(),
                    agent: agent.clone(),
                    depth: 0,
                    round: None,
                },
            )
            .await;
        }

        let timeout = ctx.guard.per_agent_timeout();
        let active_names: Vec<String> = scheduled.iter().map(|(name, _)| name.clone()).collect();
        let event_tx_owned = ctx.event_tx.cloned();
        let executor = ctx.executor;

        // Execute all scheduled targets concurrently without spawning `'static` clones of `&dyn TurnExecutor`.
        let futures_list = scheduled.into_iter().map(|(agent, prompt)| {
            let mut stop_sig = self.stop.signal();
            let ch_owned = ctx.channel.to_string();
            let tx_clone = event_tx_owned.clone();
            async move {
                let (chunk_tx, fwd_handle) =
                    spawn_chunk_forwarder(&ch_owned, &agent, tx_clone.as_ref());
                let outcome = tokio::select! {
                    biased;
                    () = stop_sig.cancelled() => {
                        executor.cancel_agent(&agent);
                        if let Some(h) = fwd_handle {
                            h.abort();
                        }
                        ParallelTaskResult::StoppedAll
                    }
                    res = tokio::time::timeout(timeout, executor.execute_turn_streaming(&agent, &prompt, chunk_tx)) => {
                        match res {
                            Ok(Ok(text)) => {
                                if let Some(h) = fwd_handle {
                                    let _ = h.await;
                                }
                                ParallelTaskResult::Replied(text)
                            }
                            Ok(Err(err)) => {
                                if let Some(h) = fwd_handle {
                                    let _ = h.await;
                                }
                                ParallelTaskResult::Error(err.to_string())
                            }
                            Err(_) => {
                                executor.cancel_agent(&agent);
                                if let Some(h) = fwd_handle {
                                    h.abort();
                                }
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
                        ctx.channel,
                        MessageAuthor::Agent {
                            name: agent.clone(),
                            role,
                        },
                        &text,
                        0,
                        None,
                    );
                    emit(
                        ctx.event_tx,
                        RoomEvent::MessagePosted {
                            channel: ctx.channel.to_string(),
                            message: msg,
                        },
                    )
                    .await;
                    emit(
                        ctx.event_tx,
                        RoomEvent::TurnCompleted {
                            channel: ctx.channel.to_string(),
                            agent: agent.clone(),
                            depth: 0,
                            round: None,
                            response: text.clone(),
                        },
                    )
                    .await;
                    ctx.replies.push((agent, text));
                }
                ParallelTaskResult::StoppedAll => {
                    saw_stop = true;
                }
                ParallelTaskResult::TimedOut => {
                    if first_timeout.is_none() {
                        first_timeout = Some(agent.clone());
                    }
                    emit(
                        ctx.event_tx,
                        RoomEvent::AgentTimedOut {
                            channel: ctx.channel.to_string(),
                            agent,
                            timeout,
                        },
                    )
                    .await;
                }
                ParallelTaskResult::Error(reason) => {
                    emit(
                        ctx.event_tx,
                        RoomEvent::GuardBlocked {
                            channel: ctx.channel.to_string(),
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
                ctx.executor.cancel_agent(&name);
            }
            emit(
                ctx.event_tx,
                RoomEvent::StoppedAll {
                    channel: ctx.channel.to_string(),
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
    async fn execute_single_turn(&mut self, params: SingleTurnParams<'_>) -> TurnOutcome {
        let SingleTurnParams {
            channel,
            agent,
            prompt,
            depth,
            round,
            timeout,
            executor,
            event_tx,
        } = params;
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

        let (chunk_tx, fwd_handle) = spawn_chunk_forwarder(channel, agent, event_tx);
        let mut stop_sig = self.stop.signal();
        let outcome = tokio::select! {
            biased;
            () = stop_sig.cancelled() => {
                executor.cancel_agent(agent);
                if let Some(h) = fwd_handle {
                    h.abort();
                }
                emit(
                    event_tx,
                    RoomEvent::StoppedAll {
                        channel: channel.to_string(),
                    },
                )
                .await;
                return TurnOutcome::StoppedAll;
            }
            res = tokio::time::timeout(timeout, executor.execute_turn_streaming(agent, prompt, chunk_tx)) => res,
        };

        match outcome {
            Ok(Ok(text)) => {
                if let Some(h) = fwd_handle {
                    let _ = h.await;
                }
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
                if let Some(h) = fwd_handle {
                    let _ = h.await;
                }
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
                if let Some(h) = fwd_handle {
                    h.abort();
                }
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
        let provider =
            verify_command_name(&member.command, member.provider).map_err(|err| err.to_string())?;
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
        extras: &PromptExtras,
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
            .map(|ctx| {
                ctx.render_recent_transcript_budgeted(
                    20,
                    crate::bounds::MAX_PROMPT_TRANSCRIPT_BYTES,
                )
            })
            .unwrap_or_default();

        let meta = match round {
            Some(r) => format!("Channel: #{channel} | Debate Round: {r}"),
            None => format!("Channel: #{channel} | Delegation Depth: {depth}"),
        };

        let mut sections = vec![format!("{role_header}\n{meta}")];
        for block in &extras.skill_blocks {
            if !block.trim().is_empty() {
                sections.push(format!("Active Skills:\n{}", block.trim()));
            }
        }
        if let Some(editor_ctx) = &extras.editor_context {
            sections.push(editor_ctx.render_summary_block());
        }
        sections.push(format!("Recent channel context:\n{transcript}"));
        sections.push(format!("Current instruction:\n{task_text}"));
        SecretRedactor::redact(&sections.join("\n\n"))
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

struct ModeRunContext<'a> {
    channel: &'a str,
    user_content: &'a str,
    extras: &'a PromptExtras,
    guard: &'a mut LoopGuard,
    replies: &'a mut Vec<(String, String)>,
    executor: &'a dyn TurnExecutor,
    event_tx: Option<&'a mpsc::Sender<RoomEvent>>,
}

struct SingleTurnParams<'a> {
    channel: &'a str,
    agent: &'a str,
    prompt: &'a str,
    depth: u32,
    round: Option<u32>,
    timeout: Duration,
    executor: &'a dyn TurnExecutor,
    event_tx: Option<&'a mpsc::Sender<RoomEvent>>,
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

fn spawn_chunk_forwarder(
    channel: &str,
    agent: &str,
    event_tx: Option<&mpsc::Sender<RoomEvent>>,
) -> (
    Option<mpsc::Sender<String>>,
    Option<tokio::task::JoinHandle<()>>,
) {
    let Some(out_tx) = event_tx.cloned() else {
        return (None, None);
    };
    let (chunk_tx, mut chunk_rx) = mpsc::channel::<String>(64);
    let ch = channel.to_string();
    let ag = agent.to_string();
    let handle = tokio::spawn(async move {
        while let Some(delta) = chunk_rx.recv().await {
            if !delta.is_empty() {
                let _ = out_tx
                    .send(RoomEvent::TurnChunk {
                        channel: ch.clone(),
                        agent: ag.clone(),
                        text_delta: delta,
                    })
                    .await;
            }
        }
    });
    (Some(chunk_tx), Some(handle))
}

async fn emit_invoked_skills(
    channel: &str,
    extras: &PromptExtras,
    targets: &[String],
    event_tx: Option<&mpsc::Sender<RoomEvent>>,
) {
    if extras.skill_blocks.is_empty() || event_tx.is_none() {
        return;
    }
    for skill_name in extract_skill_names_from_blocks(&extras.skill_blocks) {
        emit(
            event_tx,
            RoomEvent::SkillInvoked {
                channel: channel.to_string(),
                skill_name,
                targets: targets.to_vec(),
            },
        )
        .await;
    }
}

fn extract_skill_names_from_blocks(blocks: &[String]) -> Vec<String> {
    let mut names = Vec::new();
    const NEEDLE: &str = "<skill name=\"";
    for block in blocks {
        let mut rest = block.as_str();
        while let Some(idx) = rest.find(NEEDLE) {
            let after = &rest[idx + NEEDLE.len()..];
            if let Some(end_quote) = after.find('"') {
                let name = &after[..end_quote];
                if !name.is_empty() && !names.iter().any(|existing: &String| existing == name) {
                    names.push(name.to_string());
                }
                rest = &after[end_quote + 1..];
            } else {
                break;
            }
        }
    }
    names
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
        let r3 = resolve_mentions(
            "@หัวหน้าช่วยวางแผน และ @นักพัฒนาช่วยเขียนโค้ด กับ @ผู้ตรวจโค้ด: รีวิวด้วย",
            &general,
        );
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
            .send_user_message(
                "general",
                "tsuna",
                "just thinking aloud",
                Some(TeamMode::Chat),
                &exec,
                None,
            )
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
        assert_eq!(
            res.replies,
            vec![("agy".to_string(), "reply from agy".to_string())]
        );

        // Verify GuardBlocked event was emitted for claude-sub.
        let mut saw_compliance_block = false;
        while let Ok(evt) = rx.try_recv() {
            if let RoomEvent::GuardBlocked { agent, .. } = evt {
                if agent == "claude-sub" {
                    saw_compliance_block = true;
                }
            }
        }
        assert!(
            saw_compliance_block,
            "claude-sub must be blocked by Compliance Guard"
        );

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
            ctx.push(
                MessageAuthor::User("u".to_string()),
                format!("msg-{i}"),
                0,
                None,
            );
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

    struct StreamingMockExecutor {
        captured_prompts: Mutex<Vec<String>>,
    }

    impl TurnExecutor for StreamingMockExecutor {
        fn execute_turn<'a>(
            &'a self,
            agent_name: &'a str,
            prompt: &'a str,
        ) -> BoxFuture<'a, Result<String, AgentsError>> {
            self.execute_turn_streaming(agent_name, prompt, None)
        }

        fn execute_turn_streaming<'a>(
            &'a self,
            agent_name: &'a str,
            prompt: &'a str,
            chunk_tx: Option<mpsc::Sender<String>>,
        ) -> BoxFuture<'a, Result<String, AgentsError>> {
            self.captured_prompts
                .lock()
                .expect("lock prompts")
                .push(prompt.to_string());
            let name = agent_name.to_string();
            Box::pin(async move {
                if let Some(tx) = chunk_tx {
                    let _ = tx.send(format!("chunk1:{name} ")).await;
                    let _ = tx.send("chunk2".to_string()).await;
                }
                Ok(format!("chunk1:{name} chunk2"))
            })
        }
    }

    #[tokio::test]
    async fn hydrate_channel_set_mode_prompt_extras_and_streaming_chunks_work() {
        let mut room = TeamRoom::new(test_team(), default_compliance());

        // Hydrate prior history so multi-turn context survives across room instances.
        let mut prior = ChannelContext::new("general", MAX_MESSAGES_IN_RAM);
        prior.push(
            MessageAuthor::User("tsuna".to_string()),
            "earlier context note",
            0,
            None,
        );
        room.hydrate_channel("general", prior);

        // Switch `#general` to Lead mode via `set_mode` (so no `@mention` is needed).
        room.set_mode(Some("general"), TeamMode::Lead);

        let extras = PromptExtras {
            skill_blocks: vec![
                "<skill name=\"at-review\" source=\"~/.agents/skills\" dir=\"/skills/at-review\">\nReview carefully.\n</skill>"
                    .to_string(),
            ],
            editor_context: Some(CodeContext {
                file_path: Some(std::path::PathBuf::from("src/lib.rs")),
                language: "rust".to_string(),
                cursor_line: 10,
                cursor_col: 0,
                selection_range: Some((8, 12)),
                selected_text: Some("fn demo() {}".to_string()),
                prefix_context: String::new(),
                suffix_context: String::new(),
            }),
        };

        let exec = StreamingMockExecutor {
            captured_prompts: Mutex::new(Vec::new()),
        };
        let (evt_tx, mut evt_rx) = mpsc::channel(64);

        let summary = room
            .send_user_message_with_extras(
                UserMessageRequest {
                    channel: "general",
                    sender_label: "tsuna",
                    content: "Please inspect this function",
                    mode_override: None,
                    extras: &extras,
                },
                &exec,
                Some(&evt_tx),
            )
            .await
            .expect("send with extras");
        assert_eq!(summary.mode, TeamMode::Lead);
        assert_eq!(summary.outcome, RunOutcome::Completed);

        {
            let prompts = exec.captured_prompts.lock().expect("lock prompts");
            assert_eq!(prompts.len(), 1);
            assert!(prompts[0].contains("earlier context note"));
            assert!(prompts[0].contains("<skill name=\"at-review\""));
            assert!(prompts[0].contains("src/lib.rs"));
            assert!(prompts[0].contains("fn demo() {}"));
        }

        drop(evt_tx);
        let mut saw_skill = false;
        let mut streamed = String::new();
        while let Some(evt) = evt_rx.recv().await {
            match evt {
                RoomEvent::SkillInvoked {
                    skill_name,
                    targets,
                    ..
                } => {
                    assert_eq!(skill_name, "at-review");
                    assert_eq!(targets, vec!["codex"]);
                    saw_skill = true;
                }
                RoomEvent::TurnChunk { text_delta, .. } => {
                    streamed.push_str(&text_delta);
                }
                _ => {}
            }
        }
        assert!(saw_skill);
        assert_eq!(streamed, "chunk1:codex chunk2");

        // Verify `agent_event_to_turn_chunk` converts ACP text chunks cleanly.
        let acp_evt = AgentEvent::Update {
            agent_name: "agy".to_string(),
            session_id: "s1".to_string(),
            update: Box::new(SessionUpdate::AgentMessageChunk(
                agent_client_protocol::v1::schema::ContentChunk::new(ContentBlock::Text(
                    agent_client_protocol::v1::schema::TextContent::new("hello"),
                )),
            )),
        };
        assert!(matches!(
            agent_event_to_turn_chunk("general", &acp_evt),
            Some(RoomEvent::TurnChunk { ref channel, ref agent, ref text_delta })
                if channel == "general" && agent == "agy" && text_delta == "hello"
        ));
    }

    struct HungStreamingExecutor {
        held_senders: Mutex<Vec<mpsc::Sender<String>>>,
        cancelled_agents: Mutex<Vec<String>>,
    }

    impl TurnExecutor for HungStreamingExecutor {
        fn execute_turn<'a>(
            &'a self,
            agent_name: &'a str,
            prompt: &'a str,
        ) -> BoxFuture<'a, Result<String, AgentsError>> {
            self.execute_turn_streaming(agent_name, prompt, None)
        }

        fn execute_turn_streaming<'a>(
            &'a self,
            _agent_name: &'a str,
            _prompt: &'a str,
            chunk_tx: Option<mpsc::Sender<String>>,
        ) -> BoxFuture<'a, Result<String, AgentsError>> {
            // Retain `chunk_tx` past timeout to simulate an ACP session whose driver task
            // still owns a clone of `chunk_tx` when `per_agent_timeout` fires.
            if let Some(tx) = chunk_tx {
                self.held_senders.lock().expect("lock senders").push(tx);
            }
            Box::pin(async move {
                tokio::time::sleep(Duration::from_secs(30)).await;
                Ok("never".to_string())
            })
        }

        fn cancel_agent(&self, agent_name: &str) {
            self.cancelled_agents
                .lock()
                .expect("lock cancelled")
                .push(agent_name.to_string());
        }
    }

    #[tokio::test]
    async fn streaming_timeout_aborts_forwarder_without_deadlocking_in_single_and_parallel_modes() {
        let mut team = test_team();
        team.limits.per_agent_timeout_secs = 1;

        // 1. Single-turn path (`Chat` mode -> `execute_single_turn`).
        let mut room_chat = TeamRoom::new(team.clone(), default_compliance());
        let exec_chat = HungStreamingExecutor {
            held_senders: Mutex::new(Vec::new()),
            cancelled_agents: Mutex::new(Vec::new()),
        };
        let (tx1, _rx1) = mpsc::channel(16);
        let started = tokio::time::Instant::now();
        let res1 = tokio::time::timeout(
            Duration::from_secs(3),
            room_chat.send_user_message(
                "general",
                "tsuna",
                "@codex hang",
                Some(TeamMode::Chat),
                &exec_chat,
                Some(&tx1),
            ),
        )
        .await
        .expect("single-turn timeout must not deadlock waiting on held chunk_tx")
        .expect("run finishes");
        assert!(matches!(
            res1.outcome,
            RunOutcome::StoppedByLoopGuard(LoopGuardViolation::AgentTimedOut { ref agent, .. })
                if agent == "codex"
        ));
        assert!(started.elapsed() < Duration::from_secs(3));
        assert!(exec_chat
            .cancelled_agents
            .lock()
            .expect("lock")
            .iter()
            .any(|a| a == "codex"));

        // 2. Parallel fan-out path (`Parallel` mode -> `run_parallel_mode`).
        let mut room_par = TeamRoom::new(team, default_compliance());
        let exec_par = HungStreamingExecutor {
            held_senders: Mutex::new(Vec::new()),
            cancelled_agents: Mutex::new(Vec::new()),
        };
        let (tx2, _rx2) = mpsc::channel(16);
        let started_par = tokio::time::Instant::now();
        let res2 = tokio::time::timeout(
            Duration::from_secs(3),
            room_par.send_user_message(
                "general",
                "tsuna",
                "@codex @agy hang",
                Some(TeamMode::Parallel),
                &exec_par,
                Some(&tx2),
            ),
        )
        .await
        .expect("parallel timeout must not deadlock waiting on held chunk_tx")
        .expect("run finishes");
        assert!(matches!(
            res2.outcome,
            RunOutcome::StoppedByLoopGuard(LoopGuardViolation::AgentTimedOut { .. })
        ));
        assert!(started_par.elapsed() < Duration::from_secs(3));
        assert!(exec_par.cancelled_agents.lock().expect("lock").len() >= 2);
    }

    #[tokio::test]
    async fn targeted_embedded_skill_routing_preserves_mentions_without_broadcasting() {
        use crate::skills::{
            parse_embedded_skill_invocation, parse_skill_markdown, parse_slash_command,
            render_skill_injection, SkillDiscoveryReport, SkillRegistry, SkillScope, SlashCommand,
        };
        use std::path::PathBuf;

        let review_skill = parse_skill_markdown(
            "---\nname: at-review\ndescription: Code review\n---\nInspect diff carefully.",
            "at-review",
            SkillScope::User,
            "~/.agents/skills".to_string(),
            PathBuf::from("/skills/at-review/SKILL.md"),
        )
        .expect("review skill");
        let simplify_skill = parse_skill_markdown(
            "---\nname: at-simplify\ndescription: Simplify\n---\nReduce duplication cleanly.",
            "at-simplify",
            SkillScope::User,
            "~/.agents/skills".to_string(),
            PathBuf::from("/skills/at-simplify/SKILL.md"),
        )
        .expect("simplify skill");
        let registry = SkillRegistry::from_report(SkillDiscoveryReport {
            skills: vec![review_skill, simplify_skill],
            scanned_roots: Vec::new(),
            warnings: Vec::new(),
        });

        // 1. Single-target `@agy /at-review check this diff` in Lead mode MUST go ONLY to `agy`
        //    (not fall back to lead `codex` and not broadcast to `opencode`).
        let inv = parse_embedded_skill_invocation("@agy /at-review check this diff", &registry)
            .expect("parse embedded skill");
        let block = inv.render_injection(&registry).expect("render block");
        let extras = PromptExtras {
            skill_blocks: vec![block],
            editor_context: None,
        };
        let mut room_lead = TeamRoom::new(test_team(), default_compliance());
        let exec_lead = ScriptedExecutor::new(|agent, _| format!("reviewed by {agent}"));
        let (tx1, mut rx1) = mpsc::channel(32);

        let summary_lead = room_lead
            .send_user_message_with_extras(
                UserMessageRequest {
                    channel: "general",
                    sender_label: "tsuna",
                    content: &inv.dispatch_text(),
                    mode_override: Some(TeamMode::Lead),
                    extras: &extras,
                },
                &exec_lead,
                Some(&tx1),
            )
            .await
            .expect("lead targeted skill run");
        assert_eq!(summary_lead.outcome, RunOutcome::Completed);
        assert_eq!(summary_lead.turns_used, 1);
        assert_eq!(
            summary_lead.replies,
            vec![("agy".to_string(), "reviewed by agy".to_string())]
        );

        {
            let prompts = exec_lead
                .seen_prompts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert_eq!(prompts.len(), 1);
            assert_eq!(prompts[0].0, "agy");
            assert!(prompts[0].1.contains("<skill name=\"at-review\""));
            assert!(prompts[0].1.contains("check this diff"));
        }

        drop(tx1);
        let mut saw_skill_event = false;
        while let Some(evt) = rx1.recv().await {
            if let RoomEvent::SkillInvoked {
                skill_name,
                targets,
                ..
            } = evt
            {
                assert_eq!(skill_name, "at-review");
                assert_eq!(targets, vec!["agy"]);
                saw_skill_event = true;
            }
        }
        assert!(saw_skill_event, "SkillInvoked must target only agy");

        // 2. Multi-target `@codex @opencode /at-simplify` in Parallel mode MUST route strictly
        //    to `codex` and `opencode` (skipping `agy`).
        let multi = parse_embedded_skill_invocation("@codex @opencode /at-simplify", &registry)
            .expect("parse multi targeted skill");
        let multi_extras = PromptExtras {
            skill_blocks: vec![multi.render_injection(&registry).expect("render simplify")],
            editor_context: None,
        };
        let mut room_par = TeamRoom::new(test_team(), default_compliance());
        let exec_par = ScriptedExecutor::new(|agent, _| format!("simplified by {agent}"));
        let (tx2, mut rx2) = mpsc::channel(32);

        let summary_par = room_par
            .send_user_message_with_extras(
                UserMessageRequest {
                    channel: "general",
                    sender_label: "tsuna",
                    content: &multi.dispatch_text(),
                    mode_override: Some(TeamMode::Parallel),
                    extras: &multi_extras,
                },
                &exec_par,
                Some(&tx2),
            )
            .await
            .expect("parallel multi-target skill run");
        assert_eq!(summary_par.outcome, RunOutcome::Completed);
        assert_eq!(summary_par.turns_used, 2);
        let replied_agents: Vec<&str> = summary_par
            .replies
            .iter()
            .map(|(a, _)| a.as_str())
            .collect();
        assert_eq!(replied_agents, vec!["codex", "opencode"]);
        assert!(!replied_agents.contains(&"agy"));

        drop(tx2);
        let mut saw_multi_skill = false;
        while let Some(evt) = rx2.recv().await {
            if let RoomEvent::SkillInvoked {
                skill_name,
                targets,
                ..
            } = evt
            {
                assert_eq!(skill_name, "at-simplify");
                assert_eq!(targets, vec!["codex", "opencode"]);
                saw_multi_skill = true;
            }
        }
        assert!(saw_multi_skill);

        // 3. Backwards-compatible `parse_slash_command` path with Thai role mention in Chat mode:
        //    `@ผู้ตรวจโค้ด /at-review ตรวจความปลอดภัย` resolves to `opencode` ONLY.
        let parsed = parse_slash_command("@ผู้ตรวจโค้ด /at-review ตรวจความปลอดภัย", &registry)
            .expect("slash command parsed");
        let SlashCommand::InvokeSkill { name, args } = parsed else {
            panic!("expected InvokeSkill");
        };
        assert_eq!(name, "at-review");
        let skill = registry.get(&name).expect("skill");
        let compat_extras = PromptExtras {
            skill_blocks: vec![render_skill_injection(&[skill], &args)],
            editor_context: None,
        };
        let mut room_chat = TeamRoom::new(test_team(), default_compliance());
        let exec_chat = ScriptedExecutor::new(|agent, _| format!("ok:{agent}"));
        let summary_chat = room_chat
            .send_user_message_with_extras(
                UserMessageRequest {
                    channel: "general",
                    sender_label: "tsuna",
                    content: &args,
                    mode_override: Some(TeamMode::Chat),
                    extras: &compat_extras,
                },
                &exec_chat,
                None,
            )
            .await
            .expect("chat compat run");
        assert_eq!(summary_chat.outcome, RunOutcome::Completed);
        assert_eq!(summary_chat.turns_used, 1);
        assert_eq!(
            summary_chat.replies,
            vec![("opencode".to_string(), "ok:opencode".to_string())]
        );

        // 4. Debate mode with `@reviewer /at-review check security` narrows debate to `opencode` ONLY.
        let mut debate_team = test_team();
        debate_team.limits.debate_rounds = 2;
        let mut room_debate = TeamRoom::new(debate_team, default_compliance());
        let exec_debate = ScriptedExecutor::new(|agent, _| format!("debate:{agent}"));
        let debate_inv =
            parse_embedded_skill_invocation("@reviewer /at-review check security", &registry)
                .expect("debate targeted skill");
        let debate_extras = PromptExtras {
            skill_blocks: vec![debate_inv.render_injection(&registry).expect("block")],
            editor_context: None,
        };
        let summary_debate = room_debate
            .send_user_message_with_extras(
                UserMessageRequest {
                    channel: "general",
                    sender_label: "tsuna",
                    content: &debate_inv.dispatch_text(),
                    mode_override: Some(TeamMode::Debate),
                    extras: &debate_extras,
                },
                &exec_debate,
                None,
            )
            .await
            .expect("debate targeted skill run");
        assert_eq!(summary_debate.outcome, RunOutcome::Completed);
        assert_eq!(summary_debate.turns_used, 2);
        assert!(summary_debate.replies.iter().all(|(a, _)| a == "opencode"));
    }
}
