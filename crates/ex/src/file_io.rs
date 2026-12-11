//! File reading with encoding/line-ending detection, atomic save, and dirty-buffer protection.

use std::path::Path;

use vimrs_core::{Buffer, LineEnding, TextEncoding};

use crate::ExError;

/// Decoded file contents and metadata produced by [`read_file`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadedFile {
    /// Normalized UTF-8 text (using `\n` internally, with single EOF trailing newline stripped
    /// and recorded in `trailing_newline`).
    pub text: String,
    /// Detected source encoding.
    pub encoding: TextEncoding,
    /// Detected dominant line ending (`Lf` or `CrLf`).
    pub line_ending: LineEnding,
    /// Whether the file ended with a trailing newline on disk.
    pub trailing_newline: bool,
}

/// Reads `path` from disk, detects encoding (UTF-8, UTF-8 BOM, UTF-16 LE/BE, Latin-1 fallback)
/// and line endings, and returns a normalized [`LoadedFile`].
///
/// # Errors
///
/// Returns [`ExError::Io`] if the file cannot be read.
pub fn read_file(path: &Path) -> Result<LoadedFile, ExError> {
    let _ = path;
    todo!("Phase 1 (EX): implement file_io::read_file")
}

/// Atomically writes `buffer` to `path` using the buffer's configured encoding, line ending,
/// and `trailing_newline` flag.
///
/// Writes to a sibling temporary file in the same parent directory, flushes and calls
/// `sync_all()`, and atomically renames over `path` so a crash or I/O error never truncates
/// or corrupts existing user data.
///
/// # Errors
///
/// Returns [`ExError::Io`] on filesystem failure.
pub fn write_file_atomic(path: &Path, buffer: &Buffer) -> Result<(), ExError> {
    let _ = (path, buffer);
    todo!("Phase 1 (EX): implement file_io::write_file_atomic")
}

/// Enforces dirty-buffer protection for `:q`, `:e`, etc.
///
/// # Errors
///
/// Returns [`ExError::DirtyBuffer`] if `is_dirty` is `true` and `force` is `false`.
pub const fn check_dirty_guard(is_dirty: bool, force: bool) -> Result<(), ExError> {
    if is_dirty && !force {
        Err(ExError::DirtyBuffer)
    } else {
        Ok(())
    }
}
