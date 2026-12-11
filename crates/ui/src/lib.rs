//! Native `eframe`/`egui` GUI frontend for Vimrs.
//!
//! Renders the monospace text grid, cursors, selections, search highlights, line-number
//! gutter, split panes, statusline, and bottom command line via custom `egui::Painter`
//! calls (never `egui::TextEdit`).

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]
#![warn(missing_docs)]

pub mod app;
pub mod clipboard;
pub mod cmdline;
pub mod grid;
pub mod input;
pub mod statusline;
pub mod watcher;

pub use app::VimrsApp;
pub use clipboard::SystemClipboard;
pub use watcher::FileWatcher;
