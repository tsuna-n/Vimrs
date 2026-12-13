//! Asynchronous debounced Tree-sitter highlighting worker for the GUI frontend.
//!
//! Keeps all Tree-sitter full/incremental parsing completely off the `egui` UI thread by running
//! incremental [`Buffer::edits_since`] updates inside the shared [`UiWorkerPool`] with:
//! - 75ms edit debounce (coalescing rapid typing bursts without wasting CPU)
//! - Immediate atomic cancellation of superseded in-progress parses
//! - A bounded 64-entry `LruCache` of stateful per-buffer [`Highlighter`]s
//! - Bounded `mpsc` delivery of `Arc<Vec<Span>>` back to [`crate::VimrsApp`]

use std::collections::{HashMap, VecDeque};
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lru::LruCache;
use ropey::Rope;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use vimrs::core::{Buffer, BufferId, LineEnding, Range, TextEncoding};
use vimrs::syntax::{Highlighter, LanguageId, Span, TreeEdit};
use vimrs::WindowId;

use crate::worker_pool::{UiWorkerPool, WorkerDispatcher};

/// Debounce interval for Tree-sitter re-parses when buffer text changes (within 50–150ms).
const SYNTAX_DEBOUNCE: Duration = Duration::from_millis(75);

/// Cooperative parse timeout so pathological grammars never wedge worker threads.
const PARSE_TIMEOUT: Duration = Duration::from_millis(250);

/// Bounded LRU capacity for per-buffer Tree-sitter highlighters on the background worker.
const HIGHLIGHTER_LRU_CAP: usize = 64;

/// Bounded capacity for incoming syntax jobs and completed highlight spans.
const SYNTAX_CHANNEL_CAP: usize = 32;

/// Completed background highlight span batch delivered back to the UI cache.
#[derive(Clone, Debug)]
pub struct SyntaxResult {
    /// Target editor split window.
    pub window_id: WindowId,
    /// Buffer identifier matching `spans`.
    pub buffer_id: BufferId,
    /// Monotonic buffer revision matching `spans`.
    pub version: u64,
    /// First visible 0-based line covered by `spans`.
    pub scroll_line: usize,
    /// Number of visible viewport rows covered by `spans`.
    pub visible_rows: usize,
    /// Highlight spans ready for zero-copy sharing inside `highlight_cache`.
    pub spans: Arc<Vec<Span>>,
}

struct SyntaxJob {
    window_id: WindowId,
    buffer_id: BufferId,
    version: u64,
    language: LanguageId,
    scroll_line: usize,
    visible_rows: usize,
    rope: Rope,
    incremental_edits: Option<Vec<TreeEdit>>,
    cancel: Arc<AtomicBool>,
    wake: egui::Context,
}

type HighlighterEntry = (u64, LanguageId, Highlighter);

/// Off-thread incremental Tree-sitter highlighter coordinator backed by [`UiWorkerPool`].
pub struct SyntaxWorker {
    pool: Arc<UiWorkerPool>,
    cmd_tx: mpsc::Sender<SyntaxJob>,
    res_rx: mpsc::Receiver<SyntaxResult>,
    worker_task: Option<JoinHandle<()>>,
    synced_versions: LruCache<BufferId, (u64, LanguageId)>,
    last_scheduled: HashMap<WindowId, (BufferId, u64, LanguageId, usize, usize)>,
    active_cancels: HashMap<BufferId, (u64, Arc<AtomicBool>)>,
}

impl Drop for SyntaxWorker {
    fn drop(&mut self) {
        self.stop();
    }
}

impl SyntaxWorker {
    /// Launches the idle background syntax coordinator on `pool` (0% CPU until jobs arrive).
    #[must_use]
    pub fn new(pool: Arc<UiWorkerPool>) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel(SYNTAX_CHANNEL_CAP);
        let (res_tx, res_rx) = mpsc::channel(SYNTAX_CHANNEL_CAP);
        let synced_cap = NonZeroUsize::new(HIGHLIGHTER_LRU_CAP).unwrap_or(NonZeroUsize::MIN);

        let dispatcher = pool.dispatcher();
        let worker_task = pool.spawn_supervised("syntax-worker", async move {
            run_syntax_worker(dispatcher, cmd_rx, res_tx).await;
        });

        Self {
            pool,
            cmd_tx,
            res_rx,
            worker_task: Some(worker_task),
            synced_versions: LruCache::new(synced_cap),
            last_scheduled: HashMap::new(),
            active_cancels: HashMap::new(),
        }
    }

    /// Cancels all active parses cleanly and aborts the background coordinator task.
    pub fn stop(&mut self) {
        for (_, (_, flag)) in self.active_cancels.drain() {
            flag.store(true, Ordering::Release);
        }
        if let Some(task) = self.worker_task.take() {
            task.abort();
        }
        self.last_scheduled.clear();
        self.synced_versions.clear();
    }

    /// Invalidates cached state for a closed buffer and cancels any in-flight parse for it.
    pub fn invalidate_buffer(&mut self, buffer_id: BufferId) {
        self.synced_versions.pop(&buffer_id);
        if let Some((_, flag)) = self.active_cancels.remove(&buffer_id) {
            flag.store(true, Ordering::Release);
        }
        self.last_scheduled.retain(|_, v| v.0 != buffer_id);
    }

    /// Schedules a debounced off-thread Tree-sitter parse/query for `(window_id, buffer)` unless
    /// an identical `(buffer_id, version, language, scroll_line, visible_rows)` is already queued.
    pub fn schedule(
        &mut self,
        window_id: WindowId,
        buffer: &Buffer,
        language: LanguageId,
        scroll_line: usize,
        visible_rows: usize,
        ctx: &egui::Context,
    ) {
        let buffer_id = buffer.id();
        let version = buffer.version();
        let sig = (buffer_id, version, language, scroll_line, visible_rows);
        if self.last_scheduled.get(&window_id) == Some(&sig) {
            return;
        }

        // Cancel any in-flight parse on an older revision of this buffer.
        let cancel = match self.active_cancels.get(&buffer_id) {
            Some((active_ver, flag)) if *active_ver == version => Arc::clone(flag),
            Some((_, old_flag)) => {
                old_flag.store(true, Ordering::Release);
                let fresh = Arc::new(AtomicBool::new(false));
                self.active_cancels
                    .insert(buffer_id, (version, Arc::clone(&fresh)));
                fresh
            }
            None => {
                let fresh = Arc::new(AtomicBool::new(false));
                self.active_cancels
                    .insert(buffer_id, (version, Arc::clone(&fresh)));
                fresh
            }
        };

        let incremental_edits =
            if let Some(&(prev_ver, prev_lang)) = self.synced_versions.get(&buffer_id) {
                if prev_lang == language && prev_ver != version {
                    buffer.edits_since(prev_ver).map(|batches| {
                        batches
                            .into_iter()
                            .flat_map(|b| b.edits.iter().map(TreeEdit::from))
                            .collect()
                    })
                } else {
                    None
                }
            } else {
                None
            };

        let job = SyntaxJob {
            window_id,
            buffer_id,
            version,
            language,
            scroll_line,
            visible_rows,
            rope: buffer.rope().clone(),
            incremental_edits,
            cancel,
            wake: ctx.clone(),
        };

        if self.cmd_tx.try_send(job).is_ok() {
            self.last_scheduled.insert(window_id, sig);
            self.synced_versions.put(buffer_id, (version, language));
        }
        let _ = &self.pool;
    }

    /// Drains all completed highlight span results without blocking.
    pub fn poll(&mut self) -> Vec<SyntaxResult> {
        let mut out = Vec::new();
        while let Ok(res) = self.res_rx.try_recv() {
            out.push(res);
        }
        out
    }
}

async fn run_syntax_worker(
    dispatcher: WorkerDispatcher,
    mut cmd_rx: mpsc::Receiver<SyntaxJob>,
    res_tx: mpsc::Sender<SyntaxResult>,
) {
    let cap = NonZeroUsize::new(HIGHLIGHTER_LRU_CAP).unwrap_or(NonZeroUsize::MIN);
    let highlighters: Arc<Mutex<LruCache<BufferId, HighlighterEntry>>> =
        Arc::new(Mutex::new(LruCache::new(cap)));
    let mut synced_versions: HashMap<BufferId, (u64, LanguageId)> = HashMap::new();
    let mut pending: VecDeque<SyntaxJob> = VecDeque::new();

    loop {
        if pending.is_empty() {
            let Some(first) = cmd_rx.recv().await else {
                break;
            };
            push_coalesced(&mut pending, first);
            while let Ok(more) = cmd_rx.try_recv() {
                push_coalesced(&mut pending, more);
            }
        }

        // Determine if the front job requires a new Tree-sitter parse or is a scroll-only query.
        let needs_debounce = pending.front().is_some_and(|job| {
            synced_versions
                .get(&job.buffer_id)
                .is_none_or(|&(ver, lang)| ver != job.version || lang != job.language)
        });

        if needs_debounce {
            let mut deadline = tokio::time::Instant::now() + SYNTAX_DEBOUNCE;
            loop {
                tokio::select! {
                    biased;
                    maybe_more = cmd_rx.recv() => {
                        let Some(more) = maybe_more else {
                            return;
                        };
                        push_coalesced(&mut pending, more);
                        while let Ok(extra) = cmd_rx.try_recv() {
                            push_coalesced(&mut pending, extra);
                        }
                        deadline = tokio::time::Instant::now() + SYNTAX_DEBOUNCE;
                    }
                    () = tokio::time::sleep_until(deadline) => {
                        break;
                    }
                }
            }
            while let Ok(more) = cmd_rx.try_recv() {
                push_coalesced(&mut pending, more);
            }
        }

        let Some(job) = pending.pop_front() else {
            continue;
        };
        if job.cancel.load(Ordering::Acquire) {
            continue;
        }

        let expected_ver = job.version;
        let expected_lang = job.language;
        let expected_buf = job.buffer_id;
        let hl_cache = Arc::clone(&highlighters);
        let tx = res_tx.clone();
        let handle = dispatcher.spawn_blocking_compute_supervised("tree-sitter-parse", move || {
            process_syntax_job(job, &hl_cache, &tx);
        });
        if handle.await.is_ok() {
            synced_versions.insert(expected_buf, (expected_ver, expected_lang));
            if synced_versions.len() > HIGHLIGHTER_LRU_CAP * 2 {
                synced_versions.clear();
            }
        }
    }
}

fn push_coalesced(queue: &mut VecDeque<SyntaxJob>, job: SyntaxJob) {
    if let Some(pos) = queue.iter().position(|j| j.window_id == job.window_id) {
        queue.remove(pos);
    }
    queue.push_back(job);
}

fn process_syntax_job(
    job: SyntaxJob,
    hl_cache: &Arc<Mutex<LruCache<BufferId, HighlighterEntry>>>,
    res_tx: &mpsc::Sender<SyntaxResult>,
) {
    if job.cancel.load(Ordering::Acquire) {
        return;
    }

    let tmp_buf = Buffer::from_loaded_rope(
        job.buffer_id,
        PathBuf::new(),
        job.rope,
        TextEncoding::Utf8,
        LineEnding::Lf,
        false,
    );
    let len_lines = tmp_buf.len_lines();
    let start_line = job.scroll_line.min(len_lines);
    let end_line = job
        .scroll_line
        .saturating_add(job.visible_rows.max(1))
        .min(len_lines);
    let visible = Range::lines(start_line, end_line);

    let mut entry = {
        let Ok(mut guard) = hl_cache.lock() else {
            return;
        };
        guard.pop(&job.buffer_id)
    };

    let mut hl = match entry.take() {
        Some((prev_ver, prev_lang, mut existing)) if prev_lang == job.language => {
            if prev_ver != job.version {
                if let Some(edits) = &job.incremental_edits {
                    if existing
                        .apply_edits_with_cancel(
                            &tmp_buf,
                            edits,
                            Some(&job.cancel),
                            Some(PARSE_TIMEOUT),
                        )
                        .is_err()
                    {
                        if job.cancel.load(Ordering::Acquire) {
                            let _ = hl_cache
                                .lock()
                                .map(|mut g| g.put(job.buffer_id, (prev_ver, prev_lang, existing)));
                            return;
                        }
                        let Ok(fresh) = Highlighter::new(job.language) else {
                            return;
                        };
                        existing = fresh;
                        let _ = existing.sync_tree_from_buffer(
                            &tmp_buf,
                            Some(&job.cancel),
                            Some(PARSE_TIMEOUT),
                        );
                    }
                } else {
                    let Ok(fresh) = Highlighter::new(job.language) else {
                        return;
                    };
                    existing = fresh;
                    let _ = existing.sync_tree_from_buffer(
                        &tmp_buf,
                        Some(&job.cancel),
                        Some(PARSE_TIMEOUT),
                    );
                }
            }
            existing
        }
        _ => {
            let Ok(mut fresh) = Highlighter::new(job.language) else {
                return;
            };
            let _ = fresh.sync_tree_from_buffer(
                &tmp_buf,
                Some(&job.cancel),
                Some(PARSE_TIMEOUT),
            );
            fresh
        }
    };

    if job.cancel.load(Ordering::Acquire) {
        if let Ok(mut guard) = hl_cache.lock() {
            guard.put(job.buffer_id, (job.version, job.language, hl));
        }
        return;
    }

    let spans = hl
        .query_visible_cached(&tmp_buf, visible)
        .unwrap_or_default();

    if let Ok(mut guard) = hl_cache.lock() {
        guard.put(job.buffer_id, (job.version, job.language, hl));
    }

    let _ = res_tx.try_send(SyntaxResult {
        window_id: job.window_id,
        buffer_id: job.buffer_id,
        version: job.version,
        scroll_line: job.scroll_line,
        visible_rows: job.visible_rows,
        spans: Arc::new(spans),
    });
    job.wake.request_repaint();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn syntax_worker_parses_rust_buffer_and_returns_spans() {
        let pool = Arc::new(UiWorkerPool::new().expect("worker pool"));
        let mut worker = SyntaxWorker::new(pool);
        let buf = Buffer::from_text(BufferId(1), "fn main() {\n    let x: i32 = 42;\n}\n");
        let ctx = egui::Context::default();
        let win = WindowId(1);

        worker.schedule(win, &buf, LanguageId::Rust, 0, 20, &ctx);

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let mut received = Vec::new();
        while std::time::Instant::now() < deadline {
            received = worker.poll();
            if !received.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }

        assert!(
            !received.is_empty(),
            "expected async syntax worker to return highlight spans"
        );
        assert_eq!(received[0].buffer_id, buf.id());
        assert_eq!(received[0].version, buf.version());
        assert!(!received[0].spans.is_empty());
    }
}
