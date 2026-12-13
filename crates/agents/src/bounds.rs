//! Bounded RAM limits, ring buffers, LRU caches, and 8KB head/tail tool output truncation
//! for long-running enterprise AI sessions.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::num::NonZeroUsize;

use agent_client_protocol::v1::schema::{ContentBlock, SessionUpdate, ToolCallContent};
use lru::LruCache;

/// Maximum UTF-8 byte size permitted for a single tool/grep/terminal output stored in memory or
/// sent to an LLM (`8 KiB`). Larger outputs are summarized with head + tail excerpts.
pub const MAX_TOOL_OUTPUT_BYTES: usize = 8 * 1024;

/// Maximum UTF-8 byte size retained in a single in-memory `ChannelContext` (`2 MiB`).
pub const MAX_CHANNEL_RAM_BYTES: usize = 2 * 1024 * 1024;

/// Maximum UTF-8 byte size of recent channel history injected into an LLM prompt (`24 KiB`).
pub const MAX_PROMPT_TRANSCRIPT_BYTES: usize = 24 * 1024;

/// Maximum UTF-8 byte size accumulated for a single streaming agent response turn (`256 KiB`).
pub const MAX_ACTIVE_TURN_BYTES: usize = 256 * 1024;

/// Maximum entries retained in [`ToolOutputRing`].
pub const MAX_TOOL_LOG_ENTRIES: usize = 256;

/// Maximum entries retained in [`BoundedToolLru`].
pub const MAX_TOOL_LRU_ENTRIES: usize = 128;

/// Maximum `ToolCallContent` blocks retained in a single ACP tool update.
const MAX_TOOL_CONTENT_BLOCKS: usize = 32;

/// Truncates `input` cleanly at UTF-8 and line boundaries when `input.len() > max_bytes`,
/// preserving balanced head and tail slices around an informative omission summary.
///
/// Guarantees the returned string's byte length is `<= max_bytes` (returns borrowed input
/// with zero allocation when already within budget).
#[must_use]
pub fn truncate_with_head_tail_summary(input: &str, max_bytes: usize) -> Cow<'_, str> {
    if input.len() <= max_bytes {
        return Cow::Borrowed(input);
    }
    if max_bytes == 0 {
        return Cow::Owned(String::new());
    }
    if max_bytes < 96 {
        let end = floor_utf8(input, max_bytes);
        return Cow::Owned(input[..end].to_string());
    }

    // Reserve conservative space for the separator, then iterate once if actual counts vary.
    let head_budget = max_bytes * 45 / 100;
    let tail_budget = max_bytes * 40 / 100;

    let mut head_end = floor_utf8(input, head_budget);
    if let Some(nl) = input[..head_end].rfind('\n') {
        if nl >= head_budget / 2 {
            head_end = nl;
        }
    }

    let mut tail_start = ceil_utf8(input, input.len().saturating_sub(tail_budget));
    if tail_start < head_end {
        tail_start = ceil_utf8(input, head_end);
    } else if let Some(rel_nl) = input[tail_start..].find('\n') {
        let candidate = tail_start + rel_nl + 1;
        if input.len().saturating_sub(candidate) >= tail_budget / 2 {
            tail_start = candidate;
        }
    }

    let omitted = &input[head_end..tail_start];
    let omitted_bytes = omitted.len();
    let omitted_lines = omitted.bytes().filter(|&b| b == b'\n').count();
    let marker = format!(
        "\n... [truncated {omitted_bytes} bytes ({omitted_lines} lines); kept {}B head + {}B tail] ...\n",
        head_end,
        input.len().saturating_sub(tail_start)
    );

    if head_end + marker.len() + input.len().saturating_sub(tail_start) <= max_bytes {
        let mut out = String::with_capacity(
            head_end + marker.len() + input.len().saturating_sub(tail_start),
        );
        out.push_str(&input[..head_end]);
        out.push_str(&marker);
        out.push_str(&input[tail_start..]);
        return Cow::Owned(out);
    }

    // Tight fallback: shrink tail/head proportionally to strictly honor `max_bytes`.
    let rem_budget = max_bytes.saturating_sub(marker.len());
    let final_head = floor_utf8(input, (rem_budget / 2).min(head_end));
    let final_tail_len = rem_budget.saturating_sub(final_head);
    let final_tail_start = ceil_utf8(
        input,
        input.len().saturating_sub(final_tail_len).max(final_head),
    );
    let mut out = String::with_capacity(max_bytes);
    out.push_str(&input[..final_head]);
    if out.len() + marker.len() <= max_bytes {
        out.push_str(&marker);
    }
    let avail = max_bytes.saturating_sub(out.len());
    let clamped_start = ceil_utf8(input, input.len().saturating_sub(avail).max(final_tail_start));
    out.push_str(&input[clamped_start..]);
    Cow::Owned(out)
}

/// Sanitizes an incoming ACP [`SessionUpdate`] in place so oversized tool logs (`> 8 KiB`) and
/// diff payloads are truncated with head/tail summaries before entering queues, UI, or logs.
pub fn sanitize_session_update_bounds(update: &mut SessionUpdate) {
    match update {
        SessionUpdate::ToolCall(tc) => {
            truncate_tool_content_vec(&mut tc.content);
        }
        SessionUpdate::ToolCallUpdate(upd) => {
            if let Some(content) = upd.fields.content.as_mut() {
                truncate_tool_content_vec(content);
            }
        }
        _ => {}
    }
}

fn truncate_tool_content_vec(items: &mut Vec<ToolCallContent>) {
    if items.len() > MAX_TOOL_CONTENT_BLOCKS {
        items.truncate(MAX_TOOL_CONTENT_BLOCKS);
    }
    let per_block_limit = if items.len() <= 1 {
        MAX_TOOL_OUTPUT_BYTES
    } else {
        (MAX_TOOL_OUTPUT_BYTES / items.len()).max(512)
    };
    for item in items {
        match item {
            ToolCallContent::Content(c) => {
                if let ContentBlock::Text(txt) = &mut c.content {
                    if txt.text.len() > per_block_limit {
                        txt.text = truncate_with_head_tail_summary(&txt.text, per_block_limit)
                            .into_owned();
                    }
                }
            }
            ToolCallContent::Diff(diff) => {
                let half = (per_block_limit / 2).max(256);
                if let Some(old) = diff.old_text.as_mut() {
                    if old.len() > half {
                        *old = truncate_with_head_tail_summary(old, half).into_owned();
                    }
                }
                if diff.new_text.len() > half {
                    diff.new_text =
                        truncate_with_head_tail_summary(&diff.new_text, half).into_owned();
                }
            }
            _ => {}
        }
    }
}

/// Single summarized tool execution record stored inside [`ToolOutputRing`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolOutputRecord {
    /// Tool call identifier.
    pub id: String,
    /// Agent name producing the tool call.
    pub agent: String,
    /// Human-readable title or command.
    pub title: String,
    /// Execution status string.
    pub status: String,
    /// Bounded output summary (`<= MAX_TOOL_OUTPUT_BYTES`).
    pub output_summary: String,
    /// Original byte length prior to head/tail truncation.
    pub original_bytes: usize,
}

/// Bounded FIFO ring buffer retaining the most recent tool output logs within strict entry and
/// heap byte caps so long-running sessions stay flat in RAM.
#[derive(Clone, Debug)]
pub struct ToolOutputRing {
    entries: VecDeque<ToolOutputRecord>,
    total_bytes: usize,
    max_entries: usize,
    max_bytes: usize,
}

impl Default for ToolOutputRing {
    fn default() -> Self {
        Self::new(MAX_TOOL_LOG_ENTRIES, MAX_CHANNEL_RAM_BYTES)
    }
}

impl ToolOutputRing {
    /// Creates a new [`ToolOutputRing`] capped at `max_entries` items and `max_bytes` payload RAM.
    #[must_use]
    pub fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            entries: VecDeque::with_capacity(max_entries.clamp(1, 64)),
            total_bytes: 0,
            max_entries: max_entries.max(1),
            max_bytes: max_bytes.max(MAX_TOOL_OUTPUT_BYTES),
        }
    }

    /// Appends or updates a tool output record, automatically truncating >8 KiB payloads with a
    /// head/tail summary and evicting oldest entries when over budget.
    pub fn push_truncated(
        &mut self,
        id: impl Into<String>,
        agent: impl Into<String>,
        title: impl Into<String>,
        status: impl Into<String>,
        raw_output: &str,
    ) {
        let id = id.into();
        let agent = agent.into();
        let title = title.into();
        let status = status.into();
        let original_bytes = raw_output.len();
        let output_summary =
            truncate_with_head_tail_summary(raw_output, MAX_TOOL_OUTPUT_BYTES).into_owned();
        let weight =
            id.len() + agent.len() + title.len() + status.len() + output_summary.len() + 64;

        if let Some(pos) = self.entries.iter().position(|e| e.id == id) {
            if let Some(old) = self.entries.remove(pos) {
                let old_w = old.id.len()
                    + old.agent.len()
                    + old.title.len()
                    + old.status.len()
                    + old.output_summary.len()
                    + 64;
                self.total_bytes = self.total_bytes.saturating_sub(old_w);
            }
        }

        while self.entries.len() >= self.max_entries
            || (!self.entries.is_empty() && self.total_bytes.saturating_add(weight) > self.max_bytes)
        {
            if let Some(evicted) = self.entries.pop_front() {
                let ev_w = evicted.id.len()
                    + evicted.agent.len()
                    + evicted.title.len()
                    + evicted.status.len()
                    + evicted.output_summary.len()
                    + 64;
                self.total_bytes = self.total_bytes.saturating_sub(ev_w);
            } else {
                break;
            }
        }

        self.total_bytes = self.total_bytes.saturating_add(weight);
        self.entries.push_back(ToolOutputRecord {
            id,
            agent,
            title,
            status,
            output_summary,
            original_bytes,
        });
    }

    /// Returns stored records in chronological order.
    #[must_use]
    pub const fn entries(&self) -> &VecDeque<ToolOutputRecord> {
        &self.entries
    }

    /// Returns current estimated payload RAM in bytes.
    #[must_use]
    pub const fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    /// Clears all stored records.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.total_bytes = 0;
    }
}

/// Bounded LRU cache of summarized tool outputs keyed by `(tool_id / cache_key)`, backed by `lru::LruCache`.
#[derive(Debug)]
pub struct BoundedToolLru {
    cache: LruCache<String, String>,
}

impl Default for BoundedToolLru {
    fn default() -> Self {
        Self::new(MAX_TOOL_LRU_ENTRIES)
    }
}

impl BoundedToolLru {
    /// Creates a new [`BoundedToolLru`] holding at most `capacity` summarized entries.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        let cap = NonZeroUsize::new(capacity.max(1)).unwrap_or(NonZeroUsize::MIN);
        Self {
            cache: LruCache::new(cap),
        }
    }

    /// Inserts `raw_output`, storing at most [`MAX_TOOL_OUTPUT_BYTES`] with head/tail summary.
    pub fn put_truncated(&mut self, key: impl Into<String>, raw_output: &str) {
        let summarized =
            truncate_with_head_tail_summary(raw_output, MAX_TOOL_OUTPUT_BYTES).into_owned();
        self.cache.put(key.into(), summarized);
    }

    /// Retrieves a cached summarized output, updating recency order.
    pub fn get(&mut self, key: &str) -> Option<&str> {
        self.cache.get(key).map(String::as_str)
    }

    /// Number of entries currently retained in cache.
    #[must_use]
    pub fn len(&self) -> usize {
        self.cache.len()
    }

    /// Returns `true` when empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.cache.is_empty()
    }
}

fn floor_utf8(s: &str, max_idx: usize) -> usize {
    let mut idx = max_idx.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn ceil_utf8(s: &str, min_idx: usize) -> usize {
    let mut idx = min_idx.min(s.len());
    while idx < s.len() && !s.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_strings_borrow_without_copying() {
        let sample = "short log output";
        assert!(matches!(
            truncate_with_head_tail_summary(sample, MAX_TOOL_OUTPUT_BYTES),
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn oversized_tool_output_truncates_below_8kb_with_head_tail_summary() {
        let mut big = String::new();
        for i in 0..500 {
            big.push_str(&format!(
                "match line {i:04}: src/editor.rs ก้ 👍🏽 detailed diagnostic message\n"
            ));
        }
        assert!(big.len() > 20 * 1024);

        let summarized = truncate_with_head_tail_summary(&big, MAX_TOOL_OUTPUT_BYTES);
        assert!(summarized.len() <= MAX_TOOL_OUTPUT_BYTES);
        assert!(summarized.contains("match line 0000"));
        assert!(summarized.contains("match line 0499"));
        assert!(summarized.contains("truncated"));
        assert!(summarized.contains("head +"));
    }

    #[test]
    fn tool_output_ring_and_lru_respect_strict_caps() {
        let mut ring = ToolOutputRing::new(4, 16 * 1024);
        let payload = "x\n".repeat(12_000);
        for i in 0..8 {
            ring.push_truncated(
                format!("call-{i}"),
                "codex",
                "grep",
                "Completed",
                &payload,
            );
        }
        assert!(ring.entries().len() <= 4);
        assert!(ring.total_bytes() <= 16 * 1024);
        assert!(ring
            .entries()
            .iter()
            .all(|e| e.output_summary.len() <= MAX_TOOL_OUTPUT_BYTES));

        let mut lru = BoundedToolLru::new(2);
        lru.put_truncated("k1", &payload);
        lru.put_truncated("k2", "small");
        lru.put_truncated("k3", "newest");
        assert_eq!(lru.len(), 2);
        assert!(lru.get("k1").is_none());
        assert_eq!(lru.get("k2"), Some("small"));
    }
}
