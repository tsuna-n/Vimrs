//! Shared bounded Tokio worker pool for `ui`, enforcing strict UI/worker separation across
//! filesystem I/O, HTTP requests, syntax/regex computation, LSP communication, and AI Code Assist.
//!
//! All supervised tasks isolate panics (`catch_unwind` + `JoinHandle` panic capture) so a crash
//! inside a background AI, LSP, syntax, or I/O worker never terminates Vimrs and instead surfaces
//! a redacted notification to the UI.

use std::any::Any;
use std::future::Future;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{mpsc, Semaphore};
use tokio::task::JoinHandle;
use vimrs::config::SecretRedactor;

/// Maximum concurrent background disk I/O operations.
pub const MAX_CONCURRENT_IO_TASKS: usize = 4;
/// Maximum concurrent heavy CPU jobs (Tree-sitter parse / regex search / substitution).
pub const MAX_CONCURRENT_COMPUTE_TASKS: usize = 2;
/// Maximum concurrent HTTP requests.
pub const MAX_CONCURRENT_HTTP_TASKS: usize = 4;
/// Default request timeout for asynchronous HTTP requests (`15s`).
pub const DEFAULT_HTTP_TIMEOUT_SECS: u64 = 15;
/// Bounded capacity for background panic/failure notifications surfaced to the UI.
pub const MAX_BACKGROUND_FAILURES: usize = 32;

/// Isolated panic or fatal error captured from a background worker task.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackgroundTaskFailure {
    /// Human-readable subsystem label (e.g. `"copilot-lsp"`, `"code-assist"`, `"tree-sitter-parse"`).
    pub task_name: &'static str,
    /// Redacted panic payload or failure description.
    pub message: String,
}

struct AbortOnDrop(Option<tokio::task::AbortHandle>);

impl AbortOnDrop {
    const fn new(handle: tokio::task::AbortHandle) -> Self {
        Self(Some(handle))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

fn extract_panic_message(payload: Box<dyn Any + Send>) -> String {
    let raw = if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_owned()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unexpected background panic".to_owned()
    };
    SecretRedactor::redact(&raw)
}

/// Lightweight cloneable handle for submitting bounded tasks to a [`UiWorkerPool`] from
/// inside background workers without owning (or dropping) the underlying Tokio `Runtime`.
#[derive(Clone, Debug)]
pub struct WorkerDispatcher {
    handle: tokio::runtime::Handle,
    io_permits: Arc<Semaphore>,
    compute_permits: Arc<Semaphore>,
    http_permits: Arc<Semaphore>,
    http_client: reqwest::Client,
    failure_tx: mpsc::Sender<BackgroundTaskFailure>,
    wake_ctx: Arc<Mutex<Option<egui::Context>>>,
}

impl WorkerDispatcher {
    /// Clones a `tokio::runtime::Handle`.
    #[must_use]
    pub const fn handle(&self) -> &tokio::runtime::Handle {
        &self.handle
    }

    /// Shared non-blocking `reqwest::Client`.
    #[must_use]
    pub const fn http_client(&self) -> &reqwest::Client {
        &self.http_client
    }

    /// Installs the `egui::Context` woken whenever a supervised background task fails.
    pub fn set_wake_context(&self, ctx: egui::Context) {
        let mut guard = self
            .wake_ctx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = Some(ctx);
    }

    /// Records a redacted background task failure for the UI notification bar.
    pub fn report_failure(&self, task_name: &'static str, message: impl Into<String>) {
        let safe_msg = SecretRedactor::redact(&message.into());
        tracing::error!(task = task_name, error = %safe_msg, "isolated background task failure");
        let _ = self.failure_tx.try_send(BackgroundTaskFailure {
            task_name,
            message: safe_msg,
        });
        if let Some(ctx) = self
            .wake_ctx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        {
            ctx.request_repaint();
        }
    }

    /// Spawns a general async future on the shared Tokio pool.
    pub fn spawn<F>(&self, fut: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.handle.spawn(fut)
    }

    /// Spawns a panic-isolated async task; panics are caught via `JoinHandle` and reported to the UI.
    pub fn spawn_supervised<F>(&self, task_name: &'static str, fut: F) -> JoinHandle<()>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let dispatcher = self.clone();
        self.handle.spawn(async move {
            let inner = dispatcher.handle.spawn(fut);
            let mut inner_guard = AbortOnDrop::new(inner.abort_handle());
            let res = inner.await;
            inner_guard.disarm();
            if let Err(err) = res {
                if err.is_panic() {
                    dispatcher.report_failure(task_name, extract_panic_message(err.into_panic()));
                }
            }
        })
    }

    /// Spawns an async task gated by the bounded disk I/O semaphore (`MAX_CONCURRENT_IO_TASKS`).
    pub fn spawn_io<F>(&self, fut: F) -> JoinHandle<()>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.spawn_io_supervised("background-io", fut)
    }

    /// Spawns a panic-isolated async I/O task gated by `io_permits`.
    pub fn spawn_io_supervised<F>(&self, task_name: &'static str, fut: F) -> JoinHandle<()>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let sem = Arc::clone(&self.io_permits);
        let dispatcher = self.clone();
        self.handle.spawn(async move {
            let Ok(_permit) = sem.acquire_owned().await else {
                return;
            };
            let inner = dispatcher.handle.spawn(fut);
            let mut inner_guard = AbortOnDrop::new(inner.abort_handle());
            let res = inner.await;
            inner_guard.disarm();
            if let Err(err) = res {
                if err.is_panic() {
                    dispatcher.report_failure(task_name, extract_panic_message(err.into_panic()));
                }
            }
        })
    }

    /// Runs synchronous blocking I/O cleanly inside `spawn_blocking`, bounded by `io_permits`
    /// with panic isolation.
    pub fn spawn_blocking_io<F>(&self, task: F) -> JoinHandle<()>
    where
        F: FnOnce() + Send + 'static,
    {
        self.spawn_blocking_io_supervised("blocking-io", task)
    }

    /// Runs a panic-isolated blocking I/O closure bounded by `io_permits`.
    pub fn spawn_blocking_io_supervised<F>(
        &self,
        task_name: &'static str,
        task: F,
    ) -> JoinHandle<()>
    where
        F: FnOnce() + Send + 'static,
    {
        let sem = Arc::clone(&self.io_permits);
        let dispatcher = self.clone();
        self.handle.spawn(async move {
            let Ok(_permit) = sem.acquire_owned().await else {
                return;
            };
            let blocking =
                tokio::task::spawn_blocking(move || catch_unwind(AssertUnwindSafe(task)));
            let mut blocking_guard = AbortOnDrop::new(blocking.abort_handle());
            let res = blocking.await;
            blocking_guard.disarm();
            match res {
                Ok(Ok(())) => {}
                Ok(Err(payload)) => {
                    dispatcher.report_failure(task_name, extract_panic_message(payload));
                }
                Err(err) if err.is_panic() => {
                    dispatcher.report_failure(task_name, extract_panic_message(err.into_panic()));
                }
                Err(_) => {}
            }
        })
    }

    /// Runs a heavy CPU task cleanly inside `spawn_blocking`, bounded by `compute_permits`
    /// with panic isolation.
    pub fn spawn_blocking_compute<F>(&self, task: F) -> JoinHandle<()>
    where
        F: FnOnce() + Send + 'static,
    {
        self.spawn_blocking_compute_supervised("blocking-compute", task)
    }

    /// Runs a panic-isolated heavy CPU closure bounded by `compute_permits`.
    pub fn spawn_blocking_compute_supervised<F>(
        &self,
        task_name: &'static str,
        task: F,
    ) -> JoinHandle<()>
    where
        F: FnOnce() + Send + 'static,
    {
        let sem = Arc::clone(&self.compute_permits);
        let dispatcher = self.clone();
        self.handle.spawn(async move {
            let Ok(_permit) = sem.acquire_owned().await else {
                return;
            };
            let blocking =
                tokio::task::spawn_blocking(move || catch_unwind(AssertUnwindSafe(task)));
            let mut blocking_guard = AbortOnDrop::new(blocking.abort_handle());
            let res = blocking.await;
            blocking_guard.disarm();
            match res {
                Ok(Ok(())) => {}
                Ok(Err(payload)) => {
                    dispatcher.report_failure(task_name, extract_panic_message(payload));
                }
                Err(err) if err.is_panic() => {
                    dispatcher.report_failure(task_name, extract_panic_message(err.into_panic()));
                }
                Err(_) => {}
            }
        })
    }

    /// Spawns an asynchronous HTTP request gated by `http_permits` with panic isolation.
    pub fn spawn_http<F>(&self, fut: F) -> JoinHandle<()>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.spawn_http_supervised("background-http", fut)
    }

    /// Spawns a panic-isolated asynchronous HTTP task gated by `http_permits`.
    pub fn spawn_http_supervised<F>(&self, task_name: &'static str, fut: F) -> JoinHandle<()>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let sem = Arc::clone(&self.http_permits);
        let dispatcher = self.clone();
        self.handle.spawn(async move {
            let Ok(_permit) = sem.acquire_owned().await else {
                return;
            };
            let inner = dispatcher.handle.spawn(fut);
            let mut inner_guard = AbortOnDrop::new(inner.abort_handle());
            let res = inner.await;
            inner_guard.disarm();
            if let Err(err) = res {
                if err.is_panic() {
                    dispatcher.report_failure(task_name, extract_panic_message(err.into_panic()));
                }
            }
        })
    }
}

/// Single bounded background Tokio pool shared across all Vimrs UI subsystems.
#[derive(Debug)]
pub struct UiWorkerPool {
    runtime: tokio::runtime::Runtime,
    dispatcher: WorkerDispatcher,
    failure_rx: Mutex<mpsc::Receiver<BackgroundTaskFailure>>,
}

impl UiWorkerPool {
    /// Creates the shared bounded Tokio worker pool (2–4 async workers, 4 max blocking threads,
    /// and pre-configured `reqwest::Client` with explicit timeout).
    ///
    /// # Errors
    ///
    /// Returns a descriptive error string if the Tokio runtime or HTTP client fails to initialize.
    pub fn new() -> Result<Self, String> {
        let workers = std::thread::available_parallelism()
            .map(std::num::NonZeroUsize::get)
            .unwrap_or(2)
            .clamp(2, 4);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(workers)
            .max_blocking_threads(4)
            .thread_name("vimrs-worker")
            .enable_all()
            .build()
            .map_err(|err| format!("failed to build shared Tokio worker pool: {err}"))?;

        let http_client = reqwest::Client::builder()
            .timeout(Duration::from_secs(DEFAULT_HTTP_TIMEOUT_SECS))
            .user_agent(concat!("Vimrs/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|err| format!("failed to initialize async HTTP client: {err}"))?;

        let (failure_tx, failure_rx) = mpsc::channel(MAX_BACKGROUND_FAILURES);
        let dispatcher = WorkerDispatcher {
            handle: runtime.handle().clone(),
            io_permits: Arc::new(Semaphore::new(MAX_CONCURRENT_IO_TASKS)),
            compute_permits: Arc::new(Semaphore::new(MAX_CONCURRENT_COMPUTE_TASKS)),
            http_permits: Arc::new(Semaphore::new(MAX_CONCURRENT_HTTP_TASKS)),
            http_client,
            failure_tx,
            wake_ctx: Arc::new(Mutex::new(None)),
        };

        Ok(Self {
            runtime,
            dispatcher,
            failure_rx: Mutex::new(failure_rx),
        })
    }

    /// Installs the `egui::Context` woken when any supervised background task panics.
    pub fn set_wake_context(&self, ctx: egui::Context) {
        self.dispatcher.set_wake_context(ctx);
    }

    /// Drains all isolated background task panics/failures without blocking.
    #[must_use]
    pub fn drain_failures(&self) -> Vec<BackgroundTaskFailure> {
        let mut rx = self
            .failure_rx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut out = Vec::new();
        while let Ok(item) = rx.try_recv() {
            out.push(item);
        }
        out
    }

    /// Returns a lightweight cloneable [`WorkerDispatcher`] safe to pass into background tasks.
    #[must_use]
    pub fn dispatcher(&self) -> WorkerDispatcher {
        self.dispatcher.clone()
    }

    /// Returns a shared handle to the underlying Tokio runtime.
    #[must_use]
    pub const fn runtime(&self) -> &tokio::runtime::Runtime {
        &self.runtime
    }

    /// Clones a `tokio::runtime::Handle` for spawning bounded async tasks.
    #[must_use]
    pub fn handle(&self) -> tokio::runtime::Handle {
        self.runtime.handle().clone()
    }

    /// Shared non-blocking `reqwest::Client`.
    #[must_use]
    pub const fn http_client(&self) -> &reqwest::Client {
        &self.dispatcher.http_client
    }

    /// Spawns a general async future on the shared Tokio pool.
    pub fn spawn<F>(&self, fut: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.dispatcher.spawn(fut)
    }

    /// Spawns a panic-isolated async task that reports any panic via [`Self::drain_failures`].
    pub fn spawn_supervised<F>(&self, task_name: &'static str, fut: F) -> JoinHandle<()>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.dispatcher.spawn_supervised(task_name, fut)
    }

    /// Spawns an async task gated by the bounded disk I/O semaphore (`MAX_CONCURRENT_IO_TASKS`).
    pub fn spawn_io<F>(&self, fut: F) -> JoinHandle<()>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.dispatcher.spawn_io(fut)
    }

    /// Spawns a panic-isolated async I/O task gated by `io_permits`.
    pub fn spawn_io_supervised<F>(&self, task_name: &'static str, fut: F) -> JoinHandle<()>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.dispatcher.spawn_io_supervised(task_name, fut)
    }

    /// Runs synchronous blocking I/O cleanly inside `spawn_blocking`, bounded by `io_permits`.
    pub fn spawn_blocking_io<F>(&self, task: F) -> JoinHandle<()>
    where
        F: FnOnce() + Send + 'static,
    {
        self.dispatcher.spawn_blocking_io(task)
    }

    /// Runs a panic-isolated blocking I/O task gated by `io_permits`.
    pub fn spawn_blocking_io_supervised<F>(
        &self,
        task_name: &'static str,
        task: F,
    ) -> JoinHandle<()>
    where
        F: FnOnce() + Send + 'static,
    {
        self.dispatcher
            .spawn_blocking_io_supervised(task_name, task)
    }

    /// Runs a heavy CPU task (syntax parse or regex search) cleanly inside `spawn_blocking`,
    /// bounded by `compute_permits` (`MAX_CONCURRENT_COMPUTE_TASKS`).
    pub fn spawn_blocking_compute<F>(&self, task: F) -> JoinHandle<()>
    where
        F: FnOnce() + Send + 'static,
    {
        self.dispatcher.spawn_blocking_compute(task)
    }

    /// Runs a panic-isolated heavy CPU task bounded by `compute_permits`.
    pub fn spawn_blocking_compute_supervised<F>(
        &self,
        task_name: &'static str,
        task: F,
    ) -> JoinHandle<()>
    where
        F: FnOnce() + Send + 'static,
    {
        self.dispatcher
            .spawn_blocking_compute_supervised(task_name, task)
    }

    /// Spawns an asynchronous HTTP request gated by `http_permits`.
    pub fn spawn_http<F>(&self, fut: F) -> JoinHandle<()>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.dispatcher.spawn_http(fut)
    }

    /// Spawns a panic-isolated HTTP task gated by `http_permits`.
    pub fn spawn_http_supervised<F>(&self, task_name: &'static str, fut: F) -> JoinHandle<()>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.dispatcher.spawn_http_supervised(task_name, fut)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supervised_async_and_blocking_tasks_isolate_panics_and_redact_secrets() {
        let pool = UiWorkerPool::new().expect("worker pool");

        let async_handle = pool.spawn_supervised("ai-team-test", async {
            panic!("boom with secret sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456789");
        });
        let blocking_handle = pool.spawn_blocking_compute_supervised("tree-sitter-test", || {
            panic!("grammar panic");
        });

        pool.runtime().block_on(async {
            let _ = async_handle.await;
            let _ = blocking_handle.await;
        });

        let failures = pool.drain_failures();
        assert_eq!(failures.len(), 2);

        let async_failure = failures
            .iter()
            .find(|f| f.task_name == "ai-team-test")
            .expect("async panic failure");
        assert!(!async_failure.message.contains("sk-ant-api03-"));
        assert!(async_failure.message.contains("[REDACTED"));

        let blocking_failure = failures
            .iter()
            .find(|f| f.task_name == "tree-sitter-test")
            .expect("blocking panic failure");
        assert!(blocking_failure.message.contains("grammar panic"));
    }

    #[test]
    fn aborting_supervised_tasks_genuinely_aborts_inner_tasks_via_abort_on_drop() {
        use tokio::sync::oneshot;

        struct DropNotifier(Option<oneshot::Sender<()>>);
        impl Drop for DropNotifier {
            fn drop(&mut self) {
                if let Some(tx) = self.0.take() {
                    let _ = tx.send(());
                }
            }
        }

        let pool = UiWorkerPool::new().expect("worker pool");

        // Verify all three async supervised wrappers (`spawn_supervised`, `spawn_io_supervised`,
        // `spawn_http_supervised`) abort their inner Tokio tasks when the outer task is aborted,
        // and verify `AbortOnDrop` itself aborts on drop when armed.
        pool.runtime().block_on(async {
            for kind in ["general", "io", "http"] {
                let (started_tx, started_rx) = oneshot::channel::<()>();
                let (dropped_tx, dropped_rx) = oneshot::channel::<()>();

                let inner_fut = async move {
                    let _drop_guard = DropNotifier(Some(dropped_tx));
                    let _ = started_tx.send(());
                    std::future::pending::<()>().await;
                };

                let outer = match kind {
                    "general" => pool.spawn_supervised("cancel-general", inner_fut),
                    "io" => pool.spawn_io_supervised("cancel-io", inner_fut),
                    _ => pool.spawn_http_supervised("cancel-http", inner_fut),
                };

                tokio::time::timeout(Duration::from_secs(2), started_rx)
                    .await
                    .expect("inner task must start")
                    .expect("started signal");

                outer.abort();
                let _ = outer.await;

                tokio::time::timeout(Duration::from_secs(2), dropped_rx)
                    .await
                    .expect("aborting supervised handle must abort inner task (no detached leak)")
                    .expect("drop notifier fired");
            }

            // Directly verify dropping an armed `AbortOnDrop` aborts its target task.
            let (started_tx, started_rx) = oneshot::channel::<()>();
            let (dropped_tx, dropped_rx) = oneshot::channel::<()>();
            let inner = pool.spawn(async move {
                let _drop_guard = DropNotifier(Some(dropped_tx));
                let _ = started_tx.send(());
                std::future::pending::<()>().await;
            });
            let guard = AbortOnDrop::new(inner.abort_handle());
            tokio::time::timeout(Duration::from_secs(2), started_rx)
                .await
                .expect("direct inner start")
                .expect("started");
            drop(guard);
            tokio::time::timeout(Duration::from_secs(2), dropped_rx)
                .await
                .expect("dropping AbortOnDrop must abort inner task")
                .expect("drop notifier fired");
        });

        // Aborted tasks must not be reported as panics.
        assert!(pool.drain_failures().is_empty());
    }
}
