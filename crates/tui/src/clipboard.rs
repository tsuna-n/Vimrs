//! Lightweight OS clipboard adapter for the terminal frontend (`wl-copy`/`wl-paste` on Wayland,
//! `xclip`/`xsel` on X11, `pbcopy`/`pbpaste` on macOS) with an in-memory fallback.

use std::io::Write;
use std::process::{Command, Stdio};

use vimrs::Clipboard;

/// Terminal clipboard backend that talks to native OS clipboard utilities when available
/// and falls back gracefully to an in-memory buffer over SSH or headless sessions.
#[derive(Debug, Default)]
pub struct TuiClipboard {
    fallback: String,
}

impl TuiClipboard {
    /// Creates a new [`TuiClipboard`].
    #[must_use]
    pub const fn new() -> Self {
        Self {
            fallback: String::new(),
        }
    }
}

fn read_cmd(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

fn write_cmd(program: &str, args: &[&str], text: &str) -> bool {
    let Ok(mut child) = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    if let Some(mut stdin) = child.stdin.take() {
        if stdin.write_all(text.as_bytes()).is_err() {
            let _ = child.wait();
            return false;
        }
    }
    child.wait().is_ok_and(|status| status.success())
}

impl Clipboard for TuiClipboard {
    fn get_text(&mut self) -> Result<String, String> {
        #[cfg(target_os = "macos")]
        if let Some(text) = read_cmd("pbpaste", &[]) {
            self.fallback = text.clone();
            return Ok(text);
        }

        #[cfg(target_os = "linux")]
        {
            if std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty()) {
                if let Some(text) = read_cmd("wl-paste", &["--no-newline"]) {
                    self.fallback = text.clone();
                    return Ok(text);
                }
            }
            if std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty()) {
                if let Some(text) = read_cmd("xclip", &["-selection", "clipboard", "-o"])
                    .or_else(|| read_cmd("xsel", &["--clipboard", "--output"]))
                {
                    self.fallback = text.clone();
                    return Ok(text);
                }
            }
        }

        Ok(self.fallback.clone())
    }

    fn set_text(&mut self, text: &str) -> Result<(), String> {
        self.fallback = text.to_owned();

        #[cfg(target_os = "macos")]
        {
            let _ = write_cmd("pbcopy", &[], text);
            return Ok(());
        }

        #[cfg(target_os = "linux")]
        {
            if std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
                && write_cmd("wl-copy", &[], text)
            {
                return Ok(());
            }
            if std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty()) {
                let _ = write_cmd("xclip", &["-selection", "clipboard"], text)
                    || write_cmd("xsel", &["--clipboard", "--input"], text);
            }
        }

        Ok(())
    }
}
