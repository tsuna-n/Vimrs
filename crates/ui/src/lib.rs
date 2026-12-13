//! Native `eframe`/`egui` GUI frontend for Vimrs.
//!
//! Renders the macOS-inspired unified titlebar, buffer tabs, collapsible lazy file sidebar,
//! monospace text grid, cursors, selections, search highlights, overlay scrollbars, split panes,
//! status bar, and Spotlight-style command bar via lightweight `egui::Painter` calls
//! (never `egui::TextEdit`) for minimal RAM usage and crisp HiDPI typography.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]
#![warn(missing_docs)]

pub mod agents_panel;
pub mod app;
pub mod autocomplete;
pub mod clipboard;
pub mod cmdline;
pub mod code_assist;
pub mod copilot;
pub mod extensions;
pub mod grid;
pub mod icons;
pub mod inline_diff;
pub mod input;
pub mod markdown;
pub mod overlay;
pub mod runcode;
pub mod settings;
pub mod sidebar;
pub mod statusline;
pub mod syntax_worker;
pub mod telemetry;
pub mod topbar;
pub mod ui_theme;
pub mod watcher;
pub mod worker_pool;

pub use app::VimrsApp;
pub use clipboard::SystemClipboard;
pub use syntax_worker::SyntaxWorker;
pub use watcher::FileWatcher;
pub use worker_pool::{UiWorkerPool, WorkerDispatcher};
