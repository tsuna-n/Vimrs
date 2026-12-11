//! Neovim-style modal editing engine for Vimrs.
//!
//! Zero dependency on `egui`. Implements the full modal state machine, pending-key grammar
//! `[count]["register][operator][count][motion|text-object]`, motions, operators,
//! text objects, registers, visual modes, and dot-repeat.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]
#![warn(missing_docs)]

pub mod action;
pub mod engine;
mod execute;
pub mod key;
pub mod mode;
mod motion;
mod parser;
pub mod register;
mod text_object;

pub use action::{
    Action, CommandLineEvent, InsertEntry, Motion, MotionResult, Operator, OperatorTarget,
    ScrollAction, SearchRequest, TextObject, TextObjectScope, ViewportContext, WindowAction,
};
pub use engine::{ModalEngine, ModalOutcome};
pub use key::{KeyCode, KeyEvent, KeyModifiers};
pub use mode::{CommandLineKind, CursorShape, Mode, VisualKind};
pub use register::{Register, RegisterBank, RegisterContent, RegisterKind};

use thiserror::Error;
use vimrs_core::CoreError;

/// Errors returned by `vimrs-modal` key parsing or action execution.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ModalError {
    /// Failed to parse a key-sequence notation string (e.g. `"<C-w>v"`).
    #[error("invalid key sequence '{0}'")]
    InvalidKeySequence(String),

    /// A core buffer operation failed while executing an action.
    #[error(transparent)]
    Core(#[from] CoreError),

    /// A referenced mark was not set in the current buffer.
    #[error("mark '{0}' is not set")]
    MarkNotSet(char),
}
