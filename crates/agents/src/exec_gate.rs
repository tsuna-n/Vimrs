//! Human-in-the-loop shell command execution gate (`run_command`).
//!
//! Guarantees that no AI agent or MCP tool can execute a shell command without explicit user
//! confirmation showing the exact working directory (`cwd`) and command string. Fails closed
//! whenever no UI confirmation responder is attached or the user declines.

use std::collections::VecDeque;
use std::ffi::OsStr;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot};
use vimrs_config::SecretRedactor;

use crate::bounds::{truncate_with_head_tail_summary, MAX_TOOL_OUTPUT_BYTES};
use crate::error::AgentsError;

/// Default bounded capacity for pending shell command confirmation prompts.
pub const DEFAULT_SHELL_GATE_CHANNEL_CAPACITY: usize = 32;

/// Default maximum wall-clock duration allowed for an approved shell command.
pub const DEFAULT_SHELL_COMMAND_TIMEOUT: Duration = Duration::from_secs(60);

/// Exact shell command invocation awaiting explicit user confirmation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShellCommandRequest {
    /// Monotonic identifier for UI tracking.
    pub id: u64,
    /// Name of the requesting AI agent or tool caller.
    pub agent_name: String,
    /// Exact working directory in which the command will execute.
    pub working_dir: PathBuf,
    /// Command string or executable name.
    pub command: String,
    /// Optional explicit argument vector (empty means `command` runs via platform shell).
    pub args: Vec<String>,
    /// Optional human-readable rationale provided by the agent.
    pub reason: Option<String>,
}

impl ShellCommandRequest {
    /// Returns the exact human-readable command string displayed in the UI confirmation prompt.
    #[must_use]
    pub fn formatted_command(&self) -> String {
        if self.args.is_empty() {
            return self.command.clone();
        }
        let mut out = String::from(&self.command);
        for arg in &self.args {
            out.push(' ');
            if arg.chars().any(char::is_whitespace) || arg.is_empty() {
                out.push('\'');
                out.push_str(&arg.replace('\'', "'\\''"));
                out.push('\'');
            } else {
                out.push_str(arg);
            }
        }
        out
    }
}

/// Explicit human decision for a [`PendingShellApproval`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShellApprovalDecision {
    /// Approve and run this exact command once in its declared working directory.
    ApproveOnce,
    /// Deny execution without spawning any child process.
    Deny,
}

/// Pending confirmation ticket forwarded to the UI layer.
#[derive(Debug)]
pub struct PendingShellApproval {
    /// Exact command details to render in the UI prompt.
    pub request: ShellCommandRequest,
    respond_tx: oneshot::Sender<ShellApprovalDecision>,
}

impl PendingShellApproval {
    /// Delivers the user's explicit decision back to the waiting execution gate.
    ///
    /// # Errors
    ///
    /// Returns `decision` if the requesting task was cancelled before receiving the reply.
    pub fn respond(self, decision: ShellApprovalDecision) -> Result<(), ShellApprovalDecision> {
        self.respond_tx.send(decision)
    }
}

/// Bounded, secret-redacted output from an approved shell command execution.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShellCommandOutput {
    /// Exact working directory where the command ran.
    pub working_dir: PathBuf,
    /// Exact formatted command string that was executed.
    pub command: String,
    /// Process exit status code (`None` when terminated by signal or timeout).
    pub exit_code: Option<i32>,
    /// Bounded, redacted standard output (<= 8 KiB).
    pub stdout: String,
    /// Bounded, redacted standard error (<= 8 KiB).
    pub stderr: String,
    /// `true` if execution hit its timeout and was terminated.
    pub timed_out: bool,
}

/// Cloneable human-in-the-loop gate guarding all AI shell command executions.
#[derive(Clone, Debug)]
pub struct ShellExecutionGate {
    approval_tx: mpsc::Sender<PendingShellApproval>,
    next_id: Arc<AtomicU64>,
    require_confirmation: Arc<AtomicBool>,
    redact_output: Arc<AtomicBool>,
}

impl ShellExecutionGate {
    /// Creates a new [`ShellExecutionGate`] and its bounded receiver for the UI approval prompt.
    #[must_use]
    pub fn channel(capacity: usize) -> (Self, mpsc::Receiver<PendingShellApproval>) {
        let (tx, rx) = mpsc::channel(capacity.max(1));
        let gate = Self {
            approval_tx: tx,
            next_id: Arc::new(AtomicU64::new(1)),
            require_confirmation: Arc::new(AtomicBool::new(true)),
            redact_output: Arc::new(AtomicBool::new(true)),
        };
        (gate, rx)
    }

    /// Configures whether explicit human confirmation is required before execution.
    pub fn set_require_confirmation(&self, required: bool) {
        self.require_confirmation.store(required, Ordering::Relaxed);
    }

    /// Returns `true` when explicit human confirmation is enforced (default: `true`).
    #[must_use]
    pub fn requires_confirmation(&self) -> bool {
        self.require_confirmation.load(Ordering::Relaxed)
    }

    /// Configures whether command stdout/stderr are scrubbed with [`SecretRedactor`].
    pub fn set_redact_output(&self, redact: bool) {
        self.redact_output.store(redact, Ordering::Relaxed);
    }

    /// Requests explicit user approval (when enabled) and runs the command inside `working_dir`.
    ///
    /// Fails closed with [`AgentsError::PermissionDenied`] if:
    /// - No UI approval receiver is listening,
    /// - The user clicks **Deny**, or
    /// - The approval channel closes before replying.
    ///
    /// # Errors
    ///
    /// Returns [`AgentsError::Config`] for empty commands or invalid working directories,
    /// [`AgentsError::PermissionDenied`] when denied or unconfirmed, or [`AgentsError::Io`] on
    /// process spawn failure.
    pub async fn request_and_execute(
        &self,
        agent_name: impl Into<String>,
        working_dir: PathBuf,
        command: String,
        args: Vec<String>,
        reason: Option<String>,
        timeout: Option<Duration>,
    ) -> Result<ShellCommandOutput, AgentsError> {
        let trimmed = command.trim();
        if trimmed.is_empty() {
            return Err(AgentsError::Config(
                "run_command requires a non-empty command".to_owned(),
            ));
        }
        if !working_dir.is_dir() {
            return Err(AgentsError::Config(format!(
                "run_command working directory does not exist or is not a directory: {}",
                working_dir.display()
            )));
        }

        let request = ShellCommandRequest {
            id: self.next_id.fetch_add(1, Ordering::Relaxed),
            agent_name: agent_name.into(),
            working_dir: working_dir.clone(),
            command: trimmed.to_owned(),
            args,
            reason,
        };
        let formatted = request.formatted_command();

        if self.requires_confirmation() {
            let (respond_tx, respond_rx) = oneshot::channel();
            let pending = PendingShellApproval {
                request: request.clone(),
                respond_tx,
            };
            self.approval_tx.send(pending).await.map_err(|_| {
                AgentsError::PermissionDenied(format!(
                    "no human-in-the-loop UI responder attached for command `{formatted}` in `{}`",
                    working_dir.display()
                ))
            })?;

            match respond_rx.await {
                Ok(ShellApprovalDecision::ApproveOnce) => {}
                Ok(ShellApprovalDecision::Deny) => {
                    return Err(AgentsError::PermissionDenied(format!(
                        "user denied shell command `{formatted}` in `{}`",
                        working_dir.display()
                    )));
                }
                Err(_) => {
                    return Err(AgentsError::PermissionDenied(format!(
                        "shell command confirmation was cancelled for `{formatted}`"
                    )));
                }
            }
        }

        let effective_timeout = timeout.unwrap_or(DEFAULT_SHELL_COMMAND_TIMEOUT);
        execute_command_bounded(
            &request,
            &formatted,
            effective_timeout,
            self.redact_output.load(Ordering::Relaxed),
        )
        .await
    }
}

async fn execute_command_bounded(
    request: &ShellCommandRequest,
    formatted: &str,
    timeout: Duration,
    redact: bool,
) -> Result<ShellCommandOutput, AgentsError> {
    let mut cmd = if request.args.is_empty() {
        #[cfg(windows)]
        {
            let mut c = Command::new("cmd");
            c.arg("/C").arg(&request.command);
            c
        }
        #[cfg(not(windows))]
        {
            let mut c = Command::new("sh");
            c.arg("-c").arg(&request.command);
            c
        }
    } else {
        let mut c = Command::new(&request.command);
        c.args(&request.args);
        c
    };

    cmd.current_dir(&request.working_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    scrub_sensitive_env(&mut cmd);

    let mut child = cmd.spawn()?;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let outcome = tokio::time::timeout(timeout, async {
        let status_fut = child.wait();
        let stdout_fut = drain_optional_pipe(stdout_pipe, MAX_TOOL_OUTPUT_BYTES);
        let stderr_fut = drain_optional_pipe(stderr_pipe, MAX_TOOL_OUTPUT_BYTES);
        tokio::join!(status_fut, stdout_fut, stderr_fut)
    })
    .await;

    match outcome {
        Ok((status_res, stdout_res, stderr_res)) => {
            let status = status_res?;
            let stdout_cap = stdout_res?;
            let stderr_cap = stderr_res?;

            Ok(ShellCommandOutput {
                working_dir: request.working_dir.clone(),
                command: formatted.to_owned(),
                exit_code: status.code(),
                stdout: stdout_cap.into_bounded_string(redact, MAX_TOOL_OUTPUT_BYTES),
                stderr: stderr_cap.into_bounded_string(redact, MAX_TOOL_OUTPUT_BYTES),
                timed_out: false,
            })
        }
        Err(_) => {
            // Explicitly kill and reap the timed-out child process.
            let _ = child.kill().await;
            let _ = child.wait().await;
            Ok(ShellCommandOutput {
                working_dir: request.working_dir.clone(),
                command: formatted.to_owned(),
                exit_code: None,
                stdout: String::new(),
                stderr: format!("command timed out after {timeout:?} and was terminated"),
                timed_out: true,
            })
        }
    }
}

fn scrub_sensitive_env(cmd: &mut Command) {
    for (key, _) in std::env::vars_os() {
        if should_scrub_shell_env_key(&key) {
            cmd.env_remove(&key);
        }
    }
}

fn should_scrub_shell_env_key(key: &OsStr) -> bool {
    let upper = key.to_string_lossy().to_ascii_uppercase();
    if matches!(
        upper.as_str(),
        "AWS_SECRET_ACCESS_KEY"
            | "AWS_SESSION_TOKEN"
            | "GITHUB_TOKEN"
            | "GH_TOKEN"
            | "OPENAI_API_KEY"
            | "ANTHROPIC_API_KEY"
            | "AZURE_OPENAI_API_KEY"
    ) {
        return true;
    }
    upper.ends_with("_API_KEY")
        || upper.contains("_API_KEY_")
        || upper == "API_KEY"
        || upper.contains("_SECRET")
        || upper.starts_with("SECRET_")
        || upper == "SECRET"
        || upper.contains("_TOKEN")
        || upper.starts_with("TOKEN_")
        || upper == "TOKEN"
        || upper.contains("_PASSWORD")
        || upper.starts_with("PASSWORD_")
        || upper == "PASSWORD"
        || upper.contains("_PRIVATE_KEY")
        || upper.starts_with("PRIVATE_KEY")
}

/// Streaming bounded accumulator keeping at most `max_bytes` across head + tail in RAM at all times
/// while draining arbitrarily large command output pipes to EOF.
struct BoundedPipeCapture {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    total_bytes: u64,
    overflowed: bool,
    max_bytes: usize,
    head_cap: usize,
    tail_cap: usize,
}

impl BoundedPipeCapture {
    fn new(max_bytes: usize) -> Self {
        let head_cap = max_bytes / 2;
        let tail_cap = max_bytes.saturating_sub(head_cap);
        Self {
            head: Vec::new(),
            tail: VecDeque::new(),
            total_bytes: 0,
            overflowed: false,
            max_bytes,
            head_cap,
            tail_cap,
        }
    }

    fn push_chunk(&mut self, chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }
        self.total_bytes = self.total_bytes.saturating_add(chunk.len() as u64);

        if !self.overflowed {
            if self.head.len().saturating_add(chunk.len()) <= self.max_bytes {
                self.head.extend_from_slice(chunk);
                return;
            }
            self.overflowed = true;
            if self.head.len() >= self.head_cap {
                let overflow_from_head = self.head.split_off(self.head_cap);
                self.push_tail(&overflow_from_head);
                self.push_tail(chunk);
            } else {
                let need = self.head_cap.saturating_sub(self.head.len()).min(chunk.len());
                self.head.extend_from_slice(&chunk[..need]);
                self.push_tail(&chunk[need..]);
            }
        } else {
            self.push_tail(chunk);
        }
    }

    fn push_tail(&mut self, bytes: &[u8]) {
        if self.tail_cap == 0 || bytes.is_empty() {
            return;
        }
        if bytes.len() >= self.tail_cap {
            self.tail.clear();
            let start = bytes.len() - self.tail_cap;
            self.tail.extend(&bytes[start..]);
            return;
        }
        let excess = self
            .tail
            .len()
            .saturating_add(bytes.len())
            .saturating_sub(self.tail_cap);
        if excess > 0 {
            self.tail.drain(..excess);
        }
        self.tail.extend(bytes);
    }

    fn into_bounded_string(mut self, redact: bool, max_bytes: usize) -> String {
        if !self.overflowed {
            let raw = String::from_utf8_lossy(&self.head);
            let clean = if redact {
                SecretRedactor::redact(&raw)
            } else {
                raw.into_owned()
            };
            return truncate_with_head_tail_summary(&clean, max_bytes).into_owned();
        }

        // Trim any partial trailing UTF-8 sequence on head and partial leading continuation bytes
        // on tail so valid UTF-8 streams stay clean across chunk boundaries.
        let head_slice = trim_incomplete_trailing_utf8(&self.head);
        let tail_contiguous = self.tail.make_contiguous();
        let tail_slice = trim_leading_utf8_continuations(tail_contiguous);

        let head_raw = String::from_utf8_lossy(head_slice);
        let tail_raw = String::from_utf8_lossy(tail_slice);
        let head_clean = if redact {
            SecretRedactor::redact(&head_raw)
        } else {
            head_raw.into_owned()
        };
        let tail_clean = if redact {
            SecretRedactor::redact(&tail_raw)
        } else {
            tail_raw.into_owned()
        };

        if max_bytes < 96 {
            let combined = format!("{head_clean}{tail_clean}");
            return truncate_with_head_tail_summary(&combined, max_bytes).into_owned();
        }

        let head_budget = max_bytes * 45 / 100;
        let tail_budget = max_bytes * 40 / 100;

        let mut head_end = floor_char_boundary(&head_clean, head_budget);
        if let Some(nl) = head_clean[..head_end].rfind('\n') {
            if nl >= head_budget / 2 {
                head_end = nl;
            }
        }
        let head_part = &head_clean[..head_end];

        let mut tail_start = ceil_char_boundary(
            &tail_clean,
            tail_clean.len().saturating_sub(tail_budget),
        );
        if let Some(rel_nl) = tail_clean[tail_start..].find('\n') {
            let candidate = tail_start + rel_nl + 1;
            if tail_clean.len().saturating_sub(candidate) >= tail_budget / 2 {
                tail_start = candidate;
            }
        }
        let tail_part = &tail_clean[tail_start..];

        let kept_bytes = (head_part.len() + tail_part.len()) as u64;
        let omitted_bytes = self.total_bytes.saturating_sub(kept_bytes);
        let marker = format!(
            "\n... [truncated {omitted_bytes} bytes streamed; kept {}B head + {}B tail] ...\n",
            head_part.len(),
            tail_part.len()
        );

        let mut combined =
            String::with_capacity(head_part.len() + marker.len() + tail_part.len());
        combined.push_str(head_part);
        combined.push_str(&marker);
        combined.push_str(tail_part);

        if combined.len() <= max_bytes {
            combined
        } else {
            truncate_with_head_tail_summary(&combined, max_bytes).into_owned()
        }
    }
}

async fn drain_optional_pipe<R: AsyncRead + Unpin>(
    pipe: Option<R>,
    max_bytes: usize,
) -> std::io::Result<BoundedPipeCapture> {
    let mut capture = BoundedPipeCapture::new(max_bytes);
    let Some(mut reader) = pipe else {
        return Ok(capture);
    };
    let mut buf = [0u8; 4096];
    loop {
        let n = reader.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        capture.push_chunk(&buf[..n]);
    }
    Ok(capture)
}

fn trim_incomplete_trailing_utf8(bytes: &[u8]) -> &[u8] {
    let len = bytes.len();
    if len == 0 {
        return bytes;
    }
    // Walk back up to 3 bytes looking for a UTF-8 leading byte.
    let scan_start = len.saturating_sub(4);
    for i in (scan_start..len).rev() {
        let b = bytes[i];
        if (b & 0b1000_0000) == 0 {
            // ASCII byte at `i` is complete; everything after it (if any) would be invalid,
            // so returning `bytes` if `i == len - 1` is exact.
            return bytes;
        }
        if (b & 0b1100_0000) != 0b1000_0000 {
            let expected_len = if (b & 0b1110_0000) == 0b1100_0000 {
                2
            } else if (b & 0b1111_0000) == 0b1110_0000 {
                3
            } else if (b & 0b1111_1000) == 0b1111_0000 {
                4
            } else {
                return bytes;
            };
            if len - i < expected_len {
                return &bytes[..i];
            }
            return bytes;
        }
    }
    bytes
}

fn trim_leading_utf8_continuations(bytes: &[u8]) -> &[u8] {
    let mut start = 0usize;
    while start < bytes.len() && start < 3 && (bytes[start] & 0b1100_0000) == 0b1000_0000 {
        start += 1;
    }
    &bytes[start..]
}

fn floor_char_boundary(s: &str, max_idx: usize) -> usize {
    let mut idx = max_idx.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn ceil_char_boundary(s: &str, min_idx: usize) -> usize {
    let mut idx = min_idx.min(s.len());
    while idx < s.len() && !s.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn shell_gate_blocks_execution_when_user_denies() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sentinel = dir.path().join("should_not_exist.txt");
        let (gate, mut rx) = ShellExecutionGate::channel(4);

        let responder = tokio::spawn(async move {
            let pending = rx.recv().await.expect("pending approval");
            assert_eq!(pending.request.agent_name, "coder");
            assert!(pending.request.formatted_command().contains("touch"));
            pending
                .respond(ShellApprovalDecision::Deny)
                .expect("respond deny");
        });

        let err = gate
            .request_and_execute(
                "coder",
                dir.path().to_path_buf(),
                format!("touch {}", sentinel.display()),
                Vec::new(),
                Some("create marker".to_owned()),
                Some(Duration::from_secs(5)),
            )
            .await
            .expect_err("denied command must fail");

        responder.await.expect("responder task");
        assert!(matches!(err, AgentsError::PermissionDenied(_)));
        assert!(
            !sentinel.exists(),
            "denied command must never execute side effects"
        );
    }

    #[tokio::test]
    async fn shell_gate_fails_closed_when_no_ui_responder_is_attached() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (gate, rx) = ShellExecutionGate::channel(4);
        drop(rx);

        let err = gate
            .request_and_execute(
                "coder",
                dir.path().to_path_buf(),
                "echo hi".to_owned(),
                Vec::new(),
                None,
                Some(Duration::from_secs(5)),
            )
            .await
            .expect_err("gate without UI responder must fail closed");

        assert!(matches!(err, AgentsError::PermissionDenied(_)));
    }

    #[tokio::test]
    async fn shell_gate_executes_in_exact_working_dir_and_redacts_secrets_when_approved() {
        let dir = tempfile::tempdir().expect("tempdir");
        let expected_dir = dir.path().canonicalize().expect("canonicalize tempdir");
        let (gate, mut rx) = ShellExecutionGate::channel(4);

        let expected_dir_clone = expected_dir.clone();
        let responder = tokio::spawn(async move {
            let pending = rx.recv().await.expect("pending approval");
            assert_eq!(pending.request.working_dir, expected_dir_clone);
            pending
                .respond(ShellApprovalDecision::ApproveOnce)
                .expect("respond approve");
        });

        let cmd = if cfg!(windows) {
            "cd && echo sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456789".to_owned()
        } else {
            "pwd && printf 'token=sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456789\\n'".to_owned()
        };

        let out = gate
            .request_and_execute(
                "coder",
                expected_dir.clone(),
                cmd,
                Vec::new(),
                Some("verify cwd".to_owned()),
                Some(Duration::from_secs(5)),
            )
            .await
            .expect("approved command should execute");

        responder.await.expect("responder task");
        assert_eq!(out.exit_code, Some(0));
        assert!(!out.timed_out);
        assert!(out.stdout.contains("[REDACTED"));
        assert!(!out.stdout.contains("sk-ant-api03-"));
    }

    #[test]
    fn should_scrub_shell_env_key_matches_sensitive_vars_and_preserves_safe_vars() {
        for sensitive in [
            "OPENAI_API_KEY",
            "ANTHROPIC_API_KEY",
            "AZURE_OPENAI_API_KEY",
            "CUSTOM_API_KEY",
            "AWS_SECRET_ACCESS_KEY",
            "APP_SECRET_KEY",
            "GITHUB_TOKEN",
            "GH_TOKEN",
            "NPM_TOKEN",
            "DB_PASSWORD",
            "POSTGRES_PASSWORD_FILE",
            "SSH_PRIVATE_KEY",
            "RSA_PRIVATE_KEY_PEM",
        ] {
            assert!(
                should_scrub_shell_env_key(OsStr::new(sensitive)),
                "expected '{sensitive}' to be scrubbed"
            );
        }

        for benign in [
            "PATH",
            "HOME",
            "USER",
            "CARGO_HOME",
            "RUST_LOG",
            "TERM",
            "LANG",
            "TMPDIR",
        ] {
            assert!(
                !should_scrub_shell_env_key(OsStr::new(benign)),
                "expected benign var '{benign}' not to be scrubbed"
            );
        }
    }

    #[tokio::test]
    async fn shell_gate_streams_noisy_output_bounded_in_ram_and_kills_on_timeout() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (gate, _rx) = ShellExecutionGate::channel(4);
        gate.set_require_confirmation(false);

        // 1. Bounded streaming capture unit invariant check (256 KiB streamed -> <= 8 KiB RAM).
        let mut cap = BoundedPipeCapture::new(MAX_TOOL_OUTPUT_BYTES);
        let first_line = "HEAD_MARKER_0001\n";
        let last_line = "TAIL_MARKER_9999\n";
        cap.push_chunk(first_line.as_bytes());
        let chunk = "middle-payload-line-0123456789abcdef\n".repeat(128);
        for _ in 0..64 {
            cap.push_chunk(chunk.as_bytes());
            assert!(
                cap.head.len() + cap.tail.len() <= MAX_TOOL_OUTPUT_BYTES,
                "streaming capture exceeded MAX_TOOL_OUTPUT_BYTES in RAM"
            );
        }
        cap.push_chunk(last_line.as_bytes());
        let rendered = cap.into_bounded_string(true, MAX_TOOL_OUTPUT_BYTES);
        assert!(rendered.len() <= MAX_TOOL_OUTPUT_BYTES);
        assert!(rendered.contains("HEAD_MARKER_0001"));
        assert!(rendered.contains("TAIL_MARKER_9999"));
        assert!(rendered.contains("truncated"));

        // 2. Real noisy subprocess streaming > 128 KiB stdout stays strictly <= MAX_TOOL_OUTPUT_BYTES.
        #[cfg(not(windows))]
        {
            let noisy_cmd = "printf 'START_MARKER\\n'; i=0; while [ $i -lt 4000 ]; do printf 'noisy_line_%04d_abcdefghijklmnopqrstuvwxyz0123456789\\n' \"$i\"; i=$((i+1)); done; printf 'END_MARKER\\n'";
            let out = gate
                .request_and_execute(
                    "reviewer",
                    dir.path().to_path_buf(),
                    noisy_cmd.to_owned(),
                    Vec::new(),
                    None,
                    Some(Duration::from_secs(10)),
                )
                .await
                .expect("noisy command should finish cleanly");
            assert_eq!(out.exit_code, Some(0));
            assert!(!out.timed_out);
            assert!(out.stdout.len() <= MAX_TOOL_OUTPUT_BYTES);
            assert!(out.stdout.contains("START_MARKER"));
            assert!(out.stdout.contains("END_MARKER"));
            assert!(out.stdout.contains("truncated"));

            // 3. Timeout kills the child process promptly and reports timed_out = true.
            let started = std::time::Instant::now();
            let timed = gate
                .request_and_execute(
                    "reviewer",
                    dir.path().to_path_buf(),
                    "sleep 30".to_owned(),
                    Vec::new(),
                    None,
                    Some(Duration::from_millis(150)),
                )
                .await
                .expect("timeout should return timed_out output");
            assert!(timed.timed_out);
            assert_eq!(timed.exit_code, None);
            assert!(started.elapsed() < Duration::from_secs(5));
        }
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn shell_gate_scrubs_sensitive_env_vars_from_child_process() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (gate, _rx) = ShellExecutionGate::channel(4);
        gate.set_require_confirmation(false);

        std::env::set_var("VIMRS_TEST_SCRUB_API_KEY", "should-not-leak-api-key");
        std::env::set_var("VIMRS_TEST_SCRUB_SECRET_VALUE", "should-not-leak-secret");
        std::env::set_var("VIMRS_TEST_SCRUB_TOKEN_1", "should-not-leak-token");
        std::env::set_var("VIMRS_TEST_SCRUB_PASSWORD", "should-not-leak-pass");
        std::env::set_var("VIMRS_TEST_SCRUB_PRIVATE_KEY", "should-not-leak-privkey");
        std::env::set_var("VIMRS_TEST_BENIGN_VAR", "safe-visible-value");

        let out = gate
            .request_and_execute(
                "reviewer",
                dir.path().to_path_buf(),
                "printf 'API=%s|SEC=%s|TOK=%s|PWD=%s|PK=%s|OK=%s\\n' \"$VIMRS_TEST_SCRUB_API_KEY\" \"$VIMRS_TEST_SCRUB_SECRET_VALUE\" \"$VIMRS_TEST_SCRUB_TOKEN_1\" \"$VIMRS_TEST_SCRUB_PASSWORD\" \"$VIMRS_TEST_SCRUB_PRIVATE_KEY\" \"$VIMRS_TEST_BENIGN_VAR\"".to_owned(),
                Vec::new(),
                None,
                Some(Duration::from_secs(5)),
            )
            .await
            .expect("env check command");

        std::env::remove_var("VIMRS_TEST_SCRUB_API_KEY");
        std::env::remove_var("VIMRS_TEST_SCRUB_SECRET_VALUE");
        std::env::remove_var("VIMRS_TEST_SCRUB_TOKEN_1");
        std::env::remove_var("VIMRS_TEST_SCRUB_PASSWORD");
        std::env::remove_var("VIMRS_TEST_SCRUB_PRIVATE_KEY");
        std::env::remove_var("VIMRS_TEST_BENIGN_VAR");

        assert_eq!(out.exit_code, Some(0));
        assert_eq!(
            out.stdout.trim(),
            "API=|SEC=|TOK=|PWD=|PK=|OK=safe-visible-value"
        );
    }
}
