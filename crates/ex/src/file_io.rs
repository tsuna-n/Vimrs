//! File reading with encoding/line-ending detection, atomic save, and dirty-buffer protection.

use std::fs::{self, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use vimrs_core::{Buffer, LineEnding, TextEncoding};

use crate::ExError;

const UTF8_BOM: &[u8; 3] = &[0xEF, 0xBB, 0xBF];
const UTF16_LE_BOM: &[u8; 2] = &[0xFF, 0xFE];
const UTF16_BE_BOM: &[u8; 2] = &[0xFE, 0xFF];
const MAX_TEMP_ATTEMPTS: usize = 128;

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

/// Reads `path` from disk, detects encoding (UTF-8, UTF-8 BOM, UTF-16 LE/BE, Latin-1 fallback)
/// and line endings, and returns a normalized [`LoadedFile`].
///
/// # Errors
///
/// Returns [`ExError::Io`] if the file cannot be read.
pub fn read_file(path: &Path) -> Result<LoadedFile, ExError> {
    let bytes = fs::read(path)?;
    Ok(decode_file_bytes(&bytes))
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
    let text = buffer.text();
    write_encoded_atomic(
        path,
        &text,
        buffer.encoding(),
        buffer.line_ending(),
        buffer.trailing_newline(),
    )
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

pub(crate) fn write_encoded_atomic(
    path: &Path,
    text: &str,
    encoding: TextEncoding,
    line_ending: LineEnding,
    trailing_newline: bool,
) -> Result<(), ExError> {
    let (temp_path, file) = create_sibling_temp_file(path)?;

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

    if let Err(err) = fs::rename(&temp_path, path) {
        let _ = fs::remove_file(&temp_path);
        return Err(ExError::Io(err));
    }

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
}
