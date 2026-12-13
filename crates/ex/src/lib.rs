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
pub use file_io::{
    atomic_write_bytes, check_dirty_guard, read_file, read_file_line_range, read_file_streaming,
    write_file_atomic, write_rope_encoded_atomic, LineRangeSlice, LoadedFile, LoadedRopeFile,
    DEFAULT_MAX_OPEN_BYTES,
};
pub use history::History;
pub use search::{
    stream_search_file, SearchDirection, SearchEngine, SearchMatch, StreamSearchMatch,
    StreamSearchOptions, StreamSearchResult,
};
pub use substitute::{plan_substitute, substitute, SubstituteResult};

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

    /// Attempted to open or inspect a binary file containing NUL bytes as text.
    #[error("binary file skipped: {path}")]
    BinaryFile {
        /// Path of the rejected binary file.
        path: String,
    },

    /// Attempted to open a file exceeding the configured safe memory limit.
    #[error("file too large ({size_bytes} bytes > {limit_bytes} byte limit): {path}")]
    FileTooLarge {
        /// Path of the oversized file.
        path: String,
        /// Actual byte size reported by filesystem metadata.
        size_bytes: u64,
        /// Configured limit in bytes.
        limit_bytes: u64,
    },

    /// Core buffer error encountered during substitution.
    #[error(transparent)]
    Core(#[from] CoreError),

    /// Underlying filesystem I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}
