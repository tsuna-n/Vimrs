//! Headless Vimrs [`Editor`] facade.
//!
//! Coordinates [`vimrs_core`], [`vimrs_modal`], [`vimrs_ex`], [`vimrs_syntax`], and
//! [`vimrs_config`] with **zero** dependency on `egui`. The entire editor is drivable
//! headlessly via [`Editor::handle_key`], enabling deterministic integration testing.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]
#![warn(missing_docs)]

pub mod clipboard;
pub mod coding;
pub mod editor;
pub mod hooks;
pub mod keymap;
pub mod symbol_assist;
pub mod web_assist;
pub mod window;

pub use clipboard::{Clipboard, MemoryClipboard};
pub use editor::{
    AsyncIoRequest, CommandLineState, Editor, EditorError, SearchJumpMode, StatusInfo,
    UiPanelRequest,
};
pub use hooks::{
    EditorEvent, EditorHook, LspDiagnostic, LspDiagnosticCache, LspHook, MAX_DIAGNOSTICS_PER_FILE,
    MAX_DIAGNOSTIC_FILES,
};
pub use window::{
    NavDirection, SplitDirection, SplitLayout, SplitNode, Window, WindowId, WindowRect,
};

pub use vimrs_config as config;
pub use vimrs_core as core;
pub use vimrs_ex as ex;
pub use vimrs_modal as modal;
pub use vimrs_syntax as syntax;
