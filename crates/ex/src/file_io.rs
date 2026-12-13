//! File reading with encoding/line-ending detection, atomic save, and dirty-buffer protection.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use ropey::{Rope, RopeBuilder};
use vimrs_core::{Buffer, LineEnding, TextEncoding};

use crate::ExError;

const UTF8_BOM: &[u8; 3] = &[0xEF, 0xBB, 0xBF];
const UTF16_LE_BOM: &[u8; 2] = &[0xFF, 0xFE];
const UTF16_BE_BOM: &[u8; 2] = &[0xFE, 0xFF];
const MAX_TEMP_ATTEMPTS: usize = 128;
const STREAM_CHUNK_BYTES: usize = 64 * 1024;
const BINARY_SNIFF_BYTES: usize = 8 * 1024;
const MAX_LINE_SCAN_BYTES: usize = 1024 * 1024;

/// Default maximum file size (`256 MiB`) permitted for synchronous full-file open operations.
pub const DEFAULT_MAX_OPEN_BYTES: u64 = 256 * 1024 * 1024;

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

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

/// Streaming rope-backed file payload produced by [`read_file_streaming`] without allocating a
/// giant contiguous `String` for UTF-8 files.
#[derive(Clone, Debug)]
pub struct LoadedRopeFile {
    /// Streamed [`Rope`] normalized to `\n` with optional trailing EOF newline stripped.
    pub rope: Rope,
    /// Detected source encoding.
    pub encoding: TextEncoding,
    /// Detected dominant line ending (`Lf` or `CrLf`).
    pub line_ending: LineEnding,
    /// Whether the file ended with a trailing newline on disk.
    pub trailing_newline: bool,
}

/// Bounded slice of lines loaded cleanly via [`read_file_line_range`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LineRangeSlice {
    /// Joined UTF-8 lines for the requested `[start_line, end_line)` window.
    pub text: String,
    /// Number of lines included in `text`.
    pub lines_returned: usize,
    /// Number of lines scanned from line 0 through the end of the returned range.
    pub total_lines_scanned: usize,
    /// `true` if `max_bytes` terminated reading before reaching `end_line`.
    pub truncated_by_bytes: bool,
    /// `true` if the file contains additional lines after the returned range.
    pub has_more_lines: bool,
}

/// Reads `path` from disk (guarded by [`DEFAULT_MAX_OPEN_BYTES`]), detects encoding and line
/// endings, and returns a normalized [`LoadedFile`].
///
/// # Errors
///
/// Returns [`ExError::FileTooLarge`] if larger than [`DEFAULT_MAX_OPEN_BYTES`] or
/// [`ExError::Io`] on filesystem failure.
pub fn read_file(path: &Path) -> Result<LoadedFile, ExError> {
    let meta = fs::metadata(path)?;
    if meta.len() > DEFAULT_MAX_OPEN_BYTES {
        return Err(ExError::FileTooLarge {
            path: path.display().to_string(),
            size_bytes: meta.len(),
            limit_bytes: DEFAULT_MAX_OPEN_BYTES,
        });
    }
    let bytes = fs::read(path)?;
    Ok(decode_file_bytes(&bytes))
}

/// Streams only lines in `start_line..end_line` (0-based, half-open) using a buffered
/// `BufReader`, never loading the entire file into memory.
///
/// # Errors
///
/// Returns [`ExError::BinaryFile`] if the file contains NUL bytes (for non-UTF-16 streams),
/// or [`ExError::Io`] on filesystem failure.
pub fn read_file_line_range(
    path: &Path,
    start_line: usize,
    end_line: usize,
    max_bytes: usize,
) -> Result<LineRangeSlice, ExError> {
    if start_line >= end_line || max_bytes == 0 {
        return Ok(LineRangeSlice {
            text: String::new(),
            lines_returned: 0,
            total_lines_scanned: start_line,
            truncated_by_bytes: false,
            has_more_lines: false,
        });
    }

    let file = File::open(path)?;
    let mut reader = BufReader::with_capacity(STREAM_CHUNK_BYTES, file);
    let mut sniff = [0u8; 3];
    let sniff_len = reader.fill_buf()?.len().min(3);
    sniff[..sniff_len].copy_from_slice(&reader.fill_buf()?[..sniff_len]);
    if sniff_len >= 3 && &sniff == UTF8_BOM {
        reader.consume(3);
    }

    let mut line_buf = Vec::with_capacity(512);
    let mut line_idx = 0usize;
    let mut out = String::new();
    let mut lines_returned = 0usize;
    let mut truncated_by_bytes = false;
    let mut has_more_lines = false;
    let mut checked_binary = false;

    loop {
        line_buf.clear();
        let read_bytes = reader.read_until(b'\n', &mut line_buf)?;
        if read_bytes == 0 {
            break;
        }
        if !checked_binary {
            checked_binary = true;
            let probe_len = line_buf.len().min(BINARY_SNIFF_BYTES);
            if line_buf[..probe_len].contains(&0) {
                return Err(ExError::BinaryFile {
                    path: path.display().to_string(),
                });
            }
        }
        if line_idx < start_line {
            line_idx = line_idx.saturating_add(1);
            continue;
        }
        if line_idx >= end_line {
            has_more_lines = true;
            break;
        }

        // Strip trailing `\n` or `\r\n`.
        let mut slice = line_buf.as_slice();
        if let Some(stripped) = slice.strip_suffix(b"\n") {
            slice = stripped.strip_suffix(b"\r").unwrap_or(stripped);
        }
        let capped = &slice[..slice.len().min(MAX_LINE_SCAN_BYTES)];
        let decoded = String::from_utf8_lossy(capped);
        let needed = decoded.len() + usize::from(lines_returned > 0);
        if out.len().saturating_add(needed) > max_bytes {
            let remaining = max_bytes.saturating_sub(out.len());
            if remaining > 0 {
                if lines_returned > 0 {
                    out.push('\n');
                }
                let mut end = remaining.saturating_sub(usize::from(lines_returned > 0));
                let s_ref = decoded.as_ref();
                end = end.min(s_ref.len());
                while end > 0 && !s_ref.is_char_boundary(end) {
                    end -= 1;
                }
                out.push_str(&s_ref[..end]);
            }
            truncated_by_bytes = true;
            has_more_lines = reader.fill_buf().is_ok_and(|b| !b.is_empty());
            line_idx = line_idx.saturating_add(1);
            break;
        }

        if lines_returned > 0 {
            out.push('\n');
        }
        out.push_str(&decoded);
        lines_returned = lines_returned.saturating_add(1);
        line_idx = line_idx.saturating_add(1);
    }

    Ok(LineRangeSlice {
        text: out,
        lines_returned,
        total_lines_scanned: line_idx,
        truncated_by_bytes,
        has_more_lines,
    })
}

/// Streams a text file into a [`LoadedRopeFile`] (`ropey::Rope`), checking file size metadata,
/// rejecting binary files containing NUL bytes (for non-UTF-16 streams), and avoiding
/// contiguous whole-file `String` allocations on UTF-8 files.
///
/// # Errors
///
/// Returns [`ExError::FileTooLarge`], [`ExError::BinaryFile`], or [`ExError::Io`].
pub fn read_file_streaming(path: &Path, max_file_bytes: u64) -> Result<LoadedRopeFile, ExError> {
    let meta = fs::metadata(path)?;
    if meta.len() > max_file_bytes {
        return Err(ExError::FileTooLarge {
            path: path.display().to_string(),
            size_bytes: meta.len(),
            limit_bytes: max_file_bytes,
        });
    }

    let mut file = File::open(path)?;
    let mut sniff = vec![0u8; BINARY_SNIFF_BYTES];
    let sniff_n = read_up_to(&mut file, &mut sniff)?;
    sniff.truncate(sniff_n);

    // UTF-16 BOM paths must read full units because every ASCII char contains a 0x00 byte.
    if sniff.starts_with(UTF16_LE_BOM) || sniff.starts_with(UTF16_BE_BOM) {
        let mut all = sniff;
        file.read_to_end(&mut all)?;
        let loaded = decode_file_bytes(&all);
        return Ok(LoadedRopeFile {
            rope: rope_from_normalized(&loaded.text),
            encoding: loaded.encoding,
            line_ending: loaded.line_ending,
            trailing_newline: loaded.trailing_newline,
        });
    }

    if sniff.contains(&0) {
        return Err(ExError::BinaryFile {
            path: path.display().to_string(),
        });
    }

    let (has_utf8_bom, initial_slice) = match sniff.strip_prefix(UTF8_BOM) {
        Some(rest) => (true, rest),
        None => (false, sniff.as_slice()),
    };

    // Fast streaming UTF-8 build into `RopeBuilder`.
    let mut builder = RopeBuilder::new();
    let mut chunk_buf = vec![0u8; STREAM_CHUNK_BYTES];
    let mut carry = Vec::<u8>::with_capacity(4);
    let mut crlf_count = 0usize;
    let mut lf_only_count = 0usize;
    let mut pending_cr = false;
    let mut prev_was_newline = false;
    let mut fell_back_to_latin1 = false;
    let mut all_fallback = Vec::new();

    // Helper closure to feed UTF-8 chunks while stripping `\r` of `\r\n`.
    let mut process_utf8_chunk = |bytes: &[u8]| -> bool {
        if bytes.contains(&0) {
            return false;
        }
        carry.extend_from_slice(bytes);
        match std::str::from_utf8(&carry) {
            Ok(valid) => {
                feed_normalized_utf8(
                    valid,
                    &mut builder,
                    &mut pending_cr,
                    &mut crlf_count,
                    &mut lf_only_count,
                    &mut prev_was_newline,
                );
                carry.clear();
                true
            }
            Err(err) if err.error_len().is_none() => {
                let valid_len = err.valid_up_to();
                if valid_len > 0 {
                    if let Ok(valid) = std::str::from_utf8(&carry[..valid_len]) {
                        feed_normalized_utf8(
                            valid,
                            &mut builder,
                            &mut pending_cr,
                            &mut crlf_count,
                            &mut lf_only_count,
                            &mut prev_was_newline,
                        );
                    }
                }
                let rem = carry.split_off(valid_len);
                carry = rem;
                true
            }
            Err(_) => false,
        }
    };

    if !process_utf8_chunk(initial_slice) {
        fell_back_to_latin1 = true;
        all_fallback.extend_from_slice(&sniff);
        file.read_to_end(&mut all_fallback)?;
    }

    if !fell_back_to_latin1 {
        loop {
            let n = file.read(&mut chunk_buf)?;
            if n == 0 {
                break;
            }
            if !process_utf8_chunk(&chunk_buf[..n]) {
                return Err(ExError::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid UTF-8 encountered mid-file; use read_file fallback",
                )));
            }
        }
        if !carry.is_empty() {
            let lossy = String::from_utf8_lossy(&carry);
            feed_normalized_utf8(
                &lossy,
                &mut builder,
                &mut pending_cr,
                &mut crlf_count,
                &mut lf_only_count,
                &mut prev_was_newline,
            );
        }
        if pending_cr {
            builder.append("\r");
            prev_was_newline = false;
        }
    } else {
        if all_fallback.contains(&0) {
            return Err(ExError::BinaryFile {
                path: path.display().to_string(),
            });
        }
        let loaded = decode_file_bytes(&all_fallback);
        return Ok(LoadedRopeFile {
            rope: rope_from_normalized(&loaded.text),
            encoding: loaded.encoding,
            line_ending: loaded.line_ending,
            trailing_newline: loaded.trailing_newline,
        });
    }

    let mut rope = builder.finish();
    let trailing_newline = if prev_was_newline && rope.len_chars() > 0 {
        let last = rope.len_chars() - 1;
        rope.remove(last..last + 1);
        true
    } else {
        false
    };

    let line_ending = if crlf_count > 0 && crlf_count >= lf_only_count {
        LineEnding::CrLf
    } else {
        LineEnding::Lf
    };
    let encoding = if has_utf8_bom {
        TextEncoding::Utf8Bom
    } else {
        TextEncoding::Utf8
    };

    Ok(LoadedRopeFile {
        rope,
        encoding,
        line_ending,
        trailing_newline,
    })
}

fn read_up_to<R: Read>(reader: &mut R, dst: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0usize;
    while filled < dst.len() {
        let n = reader.read(&mut dst[filled..])?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    Ok(filled)
}

fn feed_normalized_utf8(
    chunk: &str,
    builder: &mut RopeBuilder,
    pending_cr: &mut bool,
    crlf_count: &mut usize,
    lf_only_count: &mut usize,
    prev_was_newline: &mut bool,
) {
    let bytes = chunk.as_bytes();
    let mut idx = 0usize;
    if *pending_cr {
        *pending_cr = false;
        if bytes.first() == Some(&b'\n') {
            *crlf_count = crlf_count.saturating_add(1);
            builder.append("\n");
            *prev_was_newline = true;
            idx = 1;
        } else {
            builder.append("\r");
            *prev_was_newline = false;
        }
    }

    let rest = &chunk[idx..];
    if !rest.contains('\r') {
        for b in rest.bytes() {
            if b == b'\n' {
                *lf_only_count = lf_only_count.saturating_add(1);
            }
        }
        if let Some(last) = rest.as_bytes().last() {
            *prev_was_newline = *last == b'\n';
        }
        builder.append(rest);
        return;
    }

    let mut seg_start = 0usize;
    let rest_bytes = rest.as_bytes();
    let mut i = 0usize;
    while i < rest_bytes.len() {
        if rest_bytes[i] == b'\r' {
            if i + 1 < rest_bytes.len() {
                if rest_bytes[i + 1] == b'\n' {
                    if seg_start < i {
                        builder.append(&rest[seg_start..i]);
                    }
                    builder.append("\n");
                    *crlf_count = crlf_count.saturating_add(1);
                    *prev_was_newline = true;
                    i += 2;
                    seg_start = i;
                    continue;
                }
            } else {
                if seg_start < i {
                    builder.append(&rest[seg_start..i]);
                }
                *pending_cr = true;
                seg_start = rest_bytes.len();
                break;
            }
        } else if rest_bytes[i] == b'\n' {
            *lf_only_count = lf_only_count.saturating_add(1);
            *prev_was_newline = true;
        } else {
            *prev_was_newline = false;
        }
        i += 1;
    }
    if seg_start < rest_bytes.len() {
        builder.append(&rest[seg_start..]);
        *prev_was_newline = rest_bytes.last() == Some(&b'\n');
    }
}

fn rope_from_normalized(text: &str) -> Rope {
    if text.contains("\r\n") {
        Rope::from_str(&text.replace("\r\n", "\n"))
    } else {
        Rope::from_str(text)
    }
}

/// Atomically writes `buffer` to `path` by streaming [`Buffer::rope`] chunks directly into a
/// sibling temporary file, flushing and calling `sync_all()`, preserving file permissions and
/// symlink targets, and atomically renaming + fsyncing the parent directory.
///
/// # Errors
///
/// Returns [`ExError::Io`] on filesystem failure.
pub fn write_file_atomic(path: &Path, buffer: &Buffer) -> Result<(), ExError> {
    write_rope_encoded_atomic(
        path,
        buffer.rope(),
        buffer.encoding(),
        buffer.line_ending(),
        buffer.trailing_newline(),
    )
}

/// Atomically streams `rope` to `path` with full durability (file `sync_all` + parent dir
/// `sync_all`, permission preservation, and symlink resolution) without calling `rope.to_string()`.
///
/// # Errors
///
/// Returns [`ExError::Io`] on filesystem failure.
pub fn write_rope_encoded_atomic(
    path: &Path,
    rope: &Rope,
    encoding: TextEncoding,
    line_ending: LineEnding,
    trailing_newline: bool,
) -> Result<(), ExError> {
    let target = resolve_write_target(path);
    let existing_perms = fs::metadata(&target).ok().map(|m| m.permissions());
    let (temp_path, file) = create_sibling_temp_file(&target)?;
    if let Some(perms) = existing_perms {
        let _ = fs::set_permissions(&temp_path, perms);
    }

    let write_res = {
        let mut writer = BufWriter::new(file);
        write_rope_encoded(&mut writer, rope, encoding, line_ending, trailing_newline)
            .and_then(|()| writer.flush())
            .and_then(|()| {
                let inner = writer
                    .into_inner()
                    .map_err(io::IntoInnerError::into_error)?;
                inner.sync_all()
            })
    };

    if let Err(err) = write_res {
        let _ = fs::remove_file(&temp_path);
        return Err(ExError::Io(err));
    }

    if let Err(err) = fs::rename(&temp_path, &target) {
        let _ = fs::remove_file(&temp_path);
        return Err(ExError::Io(err));
    }

    sync_parent_dir(&target);
    Ok(())
}

/// Atomically writes raw `bytes` to `path` with sibling temp file, `sync_all()`, permission
/// preservation, and parent directory sync.
///
/// # Errors
///
/// Returns [`ExError::Io`] on filesystem failure.
pub fn atomic_write_bytes(path: &Path, bytes: &[u8]) -> Result<(), ExError> {
    let target = resolve_write_target(path);
    if let Some(parent) = target.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let existing_perms = fs::metadata(&target).ok().map(|m| m.permissions());
    let (temp_path, file) = create_sibling_temp_file(&target)?;
    if let Some(perms) = existing_perms {
        let _ = fs::set_permissions(&temp_path, perms);
    }

    let write_res = {
        let mut writer = BufWriter::new(file);
        writer
            .write_all(bytes)
            .and_then(|()| writer.flush())
            .and_then(|()| {
                let inner = writer
                    .into_inner()
                    .map_err(io::IntoInnerError::into_error)?;
                inner.sync_all()
            })
    };

    if let Err(err) = write_res {
        let _ = fs::remove_file(&temp_path);
        return Err(ExError::Io(err));
    }

    if let Err(err) = fs::rename(&temp_path, &target) {
        let _ = fs::remove_file(&temp_path);
        return Err(ExError::Io(err));
    }

    sync_parent_dir(&target);
    Ok(())
}

fn resolve_write_target(path: &Path) -> PathBuf {
    if fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        if let Ok(resolved) = fs::canonicalize(path) {
            return resolved;
        }
    }
    path.to_path_buf()
}

fn sync_parent_dir(path: &Path) {
    #[cfg(unix)]
    {
        let parent = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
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

fn decode_file_bytes(bytes: &[u8]) -> LoadedFile {
    let (raw, encoding) = decode_encoding(bytes);
    let (crlf_count, lf_only_count) = count_line_endings(&raw);
    let line_ending = if crlf_count > 0 && crlf_count >= lf_only_count {
        LineEnding::CrLf
    } else {
        LineEnding::Lf
    };

    let mut normalized = if crlf_count > 0 {
        raw.replace("\r\n", "\n")
    } else {
        raw
    };

    let trailing_newline = if normalized.ends_with('\n') {
        normalized.pop();
        true
    } else {
        false
    };

    LoadedFile {
        text: normalized,
        encoding,
        line_ending,
        trailing_newline,
    }
}

fn decode_encoding(bytes: &[u8]) -> (String, TextEncoding) {
    if let Some(rest) = bytes.strip_prefix(UTF8_BOM) {
        if let Ok(text) = std::str::from_utf8(rest) {
            return (text.to_string(), TextEncoding::Utf8Bom);
        }
    }

    if let Some(rest) = bytes.strip_prefix(UTF16_LE_BOM) {
        let (pairs, rem) = rest.as_chunks::<2>();
        if rem.is_empty() {
            let units: Vec<u16> = pairs.iter().map(|&pair| u16::from_le_bytes(pair)).collect();
            if let Ok(text) = String::from_utf16(&units) {
                return (text, TextEncoding::Utf16Le);
            }
        }
    }

    if let Some(rest) = bytes.strip_prefix(UTF16_BE_BOM) {
        let (pairs, rem) = rest.as_chunks::<2>();
        if rem.is_empty() {
            let units: Vec<u16> = pairs.iter().map(|&pair| u16::from_be_bytes(pair)).collect();
            if let Ok(text) = String::from_utf16(&units) {
                return (text, TextEncoding::Utf16Be);
            }
        }
    }

    if let Ok(text) = std::str::from_utf8(bytes) {
        return (text.to_string(), TextEncoding::Utf8);
    }

    let latin1: String = bytes.iter().copied().map(char::from).collect();
    (latin1, TextEncoding::Latin1)
}

fn count_line_endings(text: &str) -> (usize, usize) {
    let mut crlf = 0usize;
    let mut lf_only = 0usize;
    let bytes = text.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'\n' {
            if idx > 0 && bytes[idx - 1] == b'\r' {
                crlf += 1;
            } else {
                lf_only += 1;
            }
        }
    }
    (crlf, lf_only)
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn write_encoded_atomic(
    path: &Path,
    text: &str,
    encoding: TextEncoding,
    line_ending: LineEnding,
    trailing_newline: bool,
) -> Result<(), ExError> {
    let target = resolve_write_target(path);
    let existing_perms = fs::metadata(&target).ok().map(|m| m.permissions());
    let (temp_path, file) = create_sibling_temp_file(&target)?;
    if let Some(perms) = existing_perms {
        let _ = fs::set_permissions(&temp_path, perms);
    }

    let write_res = {
        let mut writer = BufWriter::new(file);
        write_encoded(&mut writer, text, encoding, line_ending, trailing_newline)
            .and_then(|()| writer.flush())
            .and_then(|()| {
                let inner = writer
                    .into_inner()
                    .map_err(io::IntoInnerError::into_error)?;
                inner.sync_all()
            })
    };

    if let Err(err) = write_res {
        let _ = fs::remove_file(&temp_path);
        return Err(ExError::Io(err));
    }

    if let Err(err) = fs::rename(&temp_path, &target) {
        let _ = fs::remove_file(&temp_path);
        return Err(ExError::Io(err));
    }

    sync_parent_dir(&target);
    Ok(())
}

fn create_sibling_temp_file(path: &Path) -> Result<(PathBuf, fs::File), ExError> {
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let base_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("vimrs");
    let pid = std::process::id();

    for _ in 0..MAX_TEMP_ATTEMPTS {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let seq = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let temp_path = parent.join(format!(".{base_name}.vimrs-tmp-{pid}-{nanos}-{seq}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
        {
            Ok(file) => return Ok((temp_path, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(ExError::Io(err)),
        }
    }

    Err(ExError::Io(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "failed to create unique temporary file",
    )))
}

fn write_rope_encoded<W: Write>(
    writer: &mut W,
    rope: &Rope,
    encoding: TextEncoding,
    line_ending: LineEnding,
    trailing_newline: bool,
) -> io::Result<()> {
    let eol = line_ending.as_str();
    match encoding {
        TextEncoding::Utf8 => write_rope_utf8_stream(writer, rope, eol, trailing_newline),
        TextEncoding::Utf8Bom => {
            writer.write_all(UTF8_BOM)?;
            write_rope_utf8_stream(writer, rope, eol, trailing_newline)
        }
        TextEncoding::Utf16Le => {
            writer.write_all(UTF16_LE_BOM)?;
            write_rope_utf16_stream(writer, rope, eol, trailing_newline, true)
        }
        TextEncoding::Utf16Be => {
            writer.write_all(UTF16_BE_BOM)?;
            write_rope_utf16_stream(writer, rope, eol, trailing_newline, false)
        }
        TextEncoding::Latin1 => write_rope_latin1_stream(writer, rope, eol, trailing_newline),
    }
}

fn write_rope_utf8_stream<W: Write>(
    writer: &mut W,
    rope: &Rope,
    eol: &str,
    trailing_newline: bool,
) -> io::Result<()> {
    if eol == "\n" {
        for chunk in rope.chunks() {
            writer.write_all(chunk.as_bytes())?;
        }
    } else {
        for chunk in rope.chunks() {
            for (idx, part) in chunk.split('\n').enumerate() {
                if idx > 0 {
                    writer.write_all(eol.as_bytes())?;
                }
                writer.write_all(part.as_bytes())?;
            }
        }
    }
    if trailing_newline {
        writer.write_all(eol.as_bytes())?;
    }
    Ok(())
}

fn write_rope_utf16_stream<W: Write>(
    writer: &mut W,
    rope: &Rope,
    eol: &str,
    trailing_newline: bool,
    little_endian: bool,
) -> io::Result<()> {
    let write_str = |w: &mut W, s: &str| -> io::Result<()> {
        let mut buf = [0u16; 2];
        for ch in s.chars() {
            for unit in ch.encode_utf16(&mut buf).iter().copied() {
                let bytes = if little_endian {
                    unit.to_le_bytes()
                } else {
                    unit.to_be_bytes()
                };
                w.write_all(&bytes)?;
            }
        }
        Ok(())
    };

    for chunk in rope.chunks() {
        for (idx, part) in chunk.split('\n').enumerate() {
            if idx > 0 {
                write_str(writer, eol)?;
            }
            write_str(writer, part)?;
        }
    }
    if trailing_newline {
        write_str(writer, eol)?;
    }
    Ok(())
}

fn write_rope_latin1_stream<W: Write>(
    writer: &mut W,
    rope: &Rope,
    eol: &str,
    trailing_newline: bool,
) -> io::Result<()> {
    let write_str = |w: &mut W, s: &str| -> io::Result<()> {
        for ch in s.chars() {
            let byte = u8::try_from(u32::from(ch)).unwrap_or(b'?');
            w.write_all(&[byte])?;
        }
        Ok(())
    };

    for chunk in rope.chunks() {
        for (idx, part) in chunk.split('\n').enumerate() {
            if idx > 0 {
                write_str(writer, eol)?;
            }
            write_str(writer, part)?;
        }
    }
    if trailing_newline {
        write_str(writer, eol)?;
    }
    Ok(())
}

fn write_encoded<W: Write>(
    writer: &mut W,
    text: &str,
    encoding: TextEncoding,
    line_ending: LineEnding,
    trailing_newline: bool,
) -> io::Result<()> {
    let eol = line_ending.as_str();
    match encoding {
        TextEncoding::Utf8 => write_utf8_stream(writer, text, eol, trailing_newline),
        TextEncoding::Utf8Bom => {
            writer.write_all(UTF8_BOM)?;
            write_utf8_stream(writer, text, eol, trailing_newline)
        }
        TextEncoding::Utf16Le => {
            writer.write_all(UTF16_LE_BOM)?;
            write_utf16_stream(writer, text, eol, trailing_newline, true)
        }
        TextEncoding::Utf16Be => {
            writer.write_all(UTF16_BE_BOM)?;
            write_utf16_stream(writer, text, eol, trailing_newline, false)
        }
        TextEncoding::Latin1 => write_latin1_stream(writer, text, eol, trailing_newline),
    }
}

fn write_utf8_stream<W: Write>(
    writer: &mut W,
    text: &str,
    eol: &str,
    trailing_newline: bool,
) -> io::Result<()> {
    if eol == "\n" {
        writer.write_all(text.as_bytes())?;
    } else {
        for (idx, part) in text.split('\n').enumerate() {
            if idx > 0 {
                writer.write_all(eol.as_bytes())?;
            }
            writer.write_all(part.as_bytes())?;
        }
    }
    if trailing_newline {
        writer.write_all(eol.as_bytes())?;
    }
    Ok(())
}

fn write_utf16_stream<W: Write>(
    writer: &mut W,
    text: &str,
    eol: &str,
    trailing_newline: bool,
    little_endian: bool,
) -> io::Result<()> {
    let write_str = |w: &mut W, s: &str| -> io::Result<()> {
        let mut buf = [0u16; 2];
        for ch in s.chars() {
            for unit in ch.encode_utf16(&mut buf).iter().copied() {
                let bytes = if little_endian {
                    unit.to_le_bytes()
                } else {
                    unit.to_be_bytes()
                };
                w.write_all(&bytes)?;
            }
        }
        Ok(())
    };

    for (idx, part) in text.split('\n').enumerate() {
        if idx > 0 {
            write_str(writer, eol)?;
        }
        write_str(writer, part)?;
    }
    if trailing_newline {
        write_str(writer, eol)?;
    }
    Ok(())
}

fn write_latin1_stream<W: Write>(
    writer: &mut W,
    text: &str,
    eol: &str,
    trailing_newline: bool,
) -> io::Result<()> {
    let write_str = |w: &mut W, s: &str| -> io::Result<()> {
        for ch in s.chars() {
            let byte = u8::try_from(u32::from(ch)).unwrap_or(b'?');
            w.write_all(&[byte])?;
        }
        Ok(())
    };

    for (idx, part) in text.split('\n').enumerate() {
        if idx > 0 {
            write_str(writer, eol)?;
        }
        write_str(writer, part)?;
    }
    if trailing_newline {
        write_str(writer, eol)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use vimrs_core::BufferId;

    #[test]
    fn dirty_guard_enforces_force_flag() {
        assert!(check_dirty_guard(false, false).is_ok());
        assert!(check_dirty_guard(false, true).is_ok());
        assert!(check_dirty_guard(true, true).is_ok());
        assert!(matches!(
            check_dirty_guard(true, false),
            Err(ExError::DirtyBuffer)
        ));
    }

    #[test]
    fn read_file_detects_utf8_lf_and_trailing_newline() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("utf8_lf.txt");
        fs::write(&path, "hello\nสวัสดี\n👨‍👩‍👧‍👦\n").unwrap();

        let loaded = read_file(&path).unwrap();
        assert_eq!(loaded.encoding, TextEncoding::Utf8);
        assert_eq!(loaded.line_ending, LineEnding::Lf);
        assert!(loaded.trailing_newline);
        assert_eq!(loaded.text, "hello\nสวัสดี\n👨‍👩‍👧‍👦");

        let no_eof_nl = dir.path().join("no_nl.txt");
        fs::write(&no_eof_nl, "line1\nline2").unwrap();
        let loaded2 = read_file(&no_eof_nl).unwrap();
        assert!(!loaded2.trailing_newline);
        assert_eq!(loaded2.text, "line1\nline2");

        let empty = dir.path().join("empty.txt");
        fs::write(&empty, "").unwrap();
        let loaded3 = read_file(&empty).unwrap();
        assert_eq!(loaded3.text, "");
        assert!(!loaded3.trailing_newline);
        assert_eq!(loaded3.encoding, TextEncoding::Utf8);
        assert_eq!(loaded3.line_ending, LineEnding::Lf);

        let single_lf = dir.path().join("single_lf.txt");
        fs::write(&single_lf, "\n").unwrap();
        let loaded4 = read_file(&single_lf).unwrap();
        assert_eq!(loaded4.text, "");
        assert!(loaded4.trailing_newline);
        assert_eq!(loaded4.line_ending, LineEnding::Lf);

        let single_crlf = dir.path().join("single_crlf.txt");
        fs::write(&single_crlf, "\r\n").unwrap();
        let loaded5 = read_file(&single_crlf).unwrap();
        assert_eq!(loaded5.text, "");
        assert!(loaded5.trailing_newline);
        assert_eq!(loaded5.line_ending, LineEnding::CrLf);
    }

    #[test]
    fn read_file_detects_utf8_bom_and_crlf() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("bom_crlf.txt");
        let mut data = UTF8_BOM.to_vec();
        data.extend_from_slice("first\r\nsecond\r\n".as_bytes());
        fs::write(&path, &data).unwrap();

        let loaded = read_file(&path).unwrap();
        assert_eq!(loaded.encoding, TextEncoding::Utf8Bom);
        assert_eq!(loaded.line_ending, LineEnding::CrLf);
        assert!(loaded.trailing_newline);
        assert_eq!(loaded.text, "first\nsecond");

        // Round-trip via atomic encoded write.
        let out = dir.path().join("bom_crlf_out.txt");
        write_encoded_atomic(
            &out,
            &loaded.text,
            loaded.encoding,
            loaded.line_ending,
            loaded.trailing_newline,
        )
        .unwrap();
        assert_eq!(fs::read(&out).unwrap(), data);
    }

    #[test]
    fn read_file_detects_utf16_le_and_be_with_round_trip() {
        let dir = TempDir::new().unwrap();
        let sample = "hello\r\nก้👍🏽\r\n";

        let mut le_bytes = UTF16_LE_BOM.to_vec();
        for unit in sample.encode_utf16() {
            le_bytes.extend_from_slice(&unit.to_le_bytes());
        }
        let le_path = dir.path().join("utf16le.txt");
        fs::write(&le_path, &le_bytes).unwrap();
        let loaded_le = read_file(&le_path).unwrap();
        assert_eq!(loaded_le.encoding, TextEncoding::Utf16Le);
        assert_eq!(loaded_le.line_ending, LineEnding::CrLf);
        assert!(loaded_le.trailing_newline);
        assert_eq!(loaded_le.text, "hello\nก้👍🏽");

        let le_out = dir.path().join("utf16le_out.txt");
        write_encoded_atomic(
            &le_out,
            &loaded_le.text,
            loaded_le.encoding,
            loaded_le.line_ending,
            loaded_le.trailing_newline,
        )
        .unwrap();
        assert_eq!(fs::read(&le_out).unwrap(), le_bytes);

        let mut be_bytes = UTF16_BE_BOM.to_vec();
        for unit in sample.encode_utf16() {
            be_bytes.extend_from_slice(&unit.to_be_bytes());
        }
        let be_path = dir.path().join("utf16be.txt");
        fs::write(&be_path, &be_bytes).unwrap();
        let loaded_be = read_file(&be_path).unwrap();
        assert_eq!(loaded_be.encoding, TextEncoding::Utf16Be);
        assert_eq!(loaded_be.line_ending, LineEnding::CrLf);
        assert!(loaded_be.trailing_newline);
        assert_eq!(loaded_be.text, "hello\nก้👍🏽");

        let be_out = dir.path().join("utf16be_out.txt");
        write_encoded_atomic(
            &be_out,
            &loaded_be.text,
            loaded_be.encoding,
            loaded_be.line_ending,
            loaded_be.trailing_newline,
        )
        .unwrap();
        assert_eq!(fs::read(&be_out).unwrap(), be_bytes);
    }

    #[test]
    fn read_file_falls_back_to_latin1_and_round_trips() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("latin1.txt");
        // "café\n" in ISO-8859-1 (0xE9 is invalid UTF-8)
        let raw = vec![b'c', b'a', b'f', 0xE9, b'\n'];
        fs::write(&path, &raw).unwrap();

        let loaded = read_file(&path).unwrap();
        assert_eq!(loaded.encoding, TextEncoding::Latin1);
        assert_eq!(loaded.line_ending, LineEnding::Lf);
        assert!(loaded.trailing_newline);
        assert_eq!(loaded.text, "café");

        let out = dir.path().join("latin1_out.txt");
        write_encoded_atomic(
            &out,
            &loaded.text,
            loaded.encoding,
            loaded.line_ending,
            loaded.trailing_newline,
        )
        .unwrap();
        assert_eq!(fs::read(&out).unwrap(), raw);
    }

    #[test]
    fn atomic_write_overwrites_cleanly_and_leaves_no_temp_files() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("target.txt");
        fs::write(&path, "old content\n").unwrap();

        write_encoded_atomic(
            &path,
            "new content",
            TextEncoding::Utf8,
            LineEnding::Lf,
            true,
        )
        .unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "new content\n");

        let entries: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries.len(), 1);
    }

    #[test]
    fn atomic_write_cleans_up_temp_file_on_rename_failure() {
        let dir = TempDir::new().unwrap();
        // Attempting to overwrite an existing directory triggers rename error.
        let target_dir = dir.path().join("subdir");
        fs::create_dir(&target_dir).unwrap();

        let res = write_encoded_atomic(
            &target_dir,
            "content",
            TextEncoding::Utf8,
            LineEnding::Lf,
            true,
        );
        assert!(matches!(res, Err(ExError::Io(_))));

        let entries: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries.len(), 1);
    }

    #[test]
    fn buffer_write_file_atomic_round_trips_buffer() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("from_buf.txt");
        let buf = Buffer::from_file_contents(
            BufferId(1),
            path.clone(),
            "alpha\nbeta",
            TextEncoding::Utf8Bom,
            LineEnding::CrLf,
            true,
        );
        write_file_atomic(&path, &buf).unwrap();

        let loaded = read_file(&path).unwrap();
        assert_eq!(loaded.text, "alpha\nbeta");
        assert_eq!(loaded.encoding, TextEncoding::Utf8Bom);
        assert_eq!(loaded.line_ending, LineEnding::CrLf);
        assert!(loaded.trailing_newline);
    }

    #[test]
    fn read_file_line_range_and_streaming_avoid_full_file_allocations() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("lines.txt");
        let mut content = String::new();
        for i in 0..100 {
            content.push_str(&format!("row-{i:03} ก้\r\n"));
        }
        fs::write(&path, &content).unwrap();

        let range = read_file_line_range(&path, 10, 13, 1024).unwrap();
        assert_eq!(range.lines_returned, 3);
        assert_eq!(range.text, "row-010 ก้\nrow-011 ก้\nrow-012 ก้");
        assert!(range.has_more_lines);

        let streamed = read_file_streaming(&path, 1024 * 1024).unwrap();
        assert_eq!(streamed.encoding, TextEncoding::Utf8);
        assert_eq!(streamed.line_ending, LineEnding::CrLf);
        assert!(streamed.trailing_newline);
        assert_eq!(streamed.rope.len_lines(), 100);
        assert_eq!(streamed.rope.line(10).to_string(), "row-010 ก้\n");

        // Binary NUL rejection
        let bin_path = dir.path().join("bin.dat");
        fs::write(&bin_path, b"ELF\x00\x01\x02").unwrap();
        assert!(matches!(
            read_file_streaming(&bin_path, 1024),
            Err(ExError::BinaryFile { .. })
        ));
        assert!(matches!(
            read_file_line_range(&bin_path, 0, 5, 1024),
            Err(ExError::BinaryFile { .. })
        ));
    }

    #[test]
    fn atomic_write_bytes_replaces_atomically_without_leaving_temp_files() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("state.json");

        atomic_write_bytes(&path, b"{\"version\":1}").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"{\"version\":1}");

        atomic_write_bytes(&path, b"{\"version\":2,\"ok\":true}").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"{\"version\":2,\"ok\":true}");

        let entries: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["state.json".to_owned()]);
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_preserves_symlink_and_permissions() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let dir = TempDir::new().unwrap();
        let target = dir.path().join("real_script.sh");
        let link = dir.path().join("linked_script.sh");
        fs::write(&target, "#!/bin/sh\necho v1\n").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
        symlink(&target, &link).unwrap();

        let buf = Buffer::from_file_contents(
            BufferId(1),
            link.clone(),
            "#!/bin/sh\necho v2",
            TextEncoding::Utf8,
            LineEnding::Lf,
            true,
        );
        write_file_atomic(&link, &buf).unwrap();

        // Symlink itself must remain a symlink, while the real target receives the atomic update.
        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read_to_string(&target).unwrap(), "#!/bin/sh\necho v2\n");
        let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);
    }
}
