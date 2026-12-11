//! Ex command-line parser & executor, regex search engine, `:s` substitution,
//! command/search history, and atomic file I/O with encoding detection.
//!
//! Zero dependency on `egui`.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]
#![warn(missing_docs)]

pub mod command;
pub mod file_io;
pub mod history;
pub mod search;
pub mod substitute;

pub use command::{
    parse, ExCommand, LineRange, OptionToggle, SetOption, SetOptionQuery, SubstituteFlags,
};
pub use file_io::{check_dirty_guard, read_file, write_file_atomic, LoadedFile};
pub use history::History;
pub use search::{SearchDirection, SearchEngine, SearchMatch};
pub use substitute::{substitute, SubstituteResult};

use thiserror::Error;
use vimrs_core::CoreError;

/// Errors returned by Ex command parsing, search, substitution, and file I/O.
#[derive(Debug, Error)]
pub enum ExError {
    /// An empty command line was submitted.
    #[error("empty command")]
    EmptyCommand,

    /// Unrecognized Ex command verb.
    #[error("E492: Not an editor command: {0}")]
    UnknownCommand(String),

    /// Malformed or invalid line range prefix.
    #[error("E16: Invalid range: {0}")]
    InvalidRange(String),

    /// Invalid command arguments or flags.
    #[error("invalid argument: {0}")]
    InvalidArgument(String),

    /// Invalid regular expression in search or `:s`.
    #[error("invalid regex: {0}")]
    InvalidRegex(String),

    /// Attempted to quit or replace a buffer with unsaved changes without `!`.
    #[error("E37: No write since last change (add ! to override)")]
    DirtyBuffer,

    /// Attempted `:w` on an unnamed buffer without providing a file path.
    #[error("E32: No file name")]
    NoFileName,

    /// Pattern was not found during substitution or search.
    #[error("E486: Pattern not found: {0}")]
    PatternNotFound(String),

    /// Core buffer error encountered during substitution.
    #[error(transparent)]
    Core(#[from] CoreError),

    /// Underlying filesystem I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}
