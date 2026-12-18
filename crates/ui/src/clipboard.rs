//! OS clipboard backend supporting Wayland (`wl-paste`/`wl-copy` + `egui` host sync),
//! X11/macOS/Windows (`arboard`), and a safe in-memory fallback.

#[cfg(target_os = "linux")]
use std::io::Write;
#[cfg(target_os = "linux")]
use std::process::{Command, Stdio};

use vimrs::Clipboard;

/// System clipboard implementation with lazy `arboard` initialization, Wayland support,
/// and an in-process cache so headless environments or restricted compositors never panic.
#[derive(Default)]
pub struct SystemClipboard {
    inner: Option<arboard::Clipboard>,
    arboard_attempted: bool,
    host_syncs_writes: bool,
    disable_os: bool,
    cache: Option<String>,
}

impl std::fmt::Debug for SystemClipboard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SystemClipboard")
            .field("initialized", &self.inner.is_some())
            .field("host_syncs_writes", &self.host_syncs_writes)
            .finish()
    }
}

impl SystemClipboard {
    /// Creates a new [`SystemClipboard`] with lazy backend initialization.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            inner: None,
            arboard_attempted: false,
            host_syncs_writes: false,
            disable_os: false,
            cache: None,
        }
    }

    /// Creates a [`SystemClipboard`] paired with an `egui`/`egui-winit` GUI host that mirrors
    /// clipboard writes directly via `ctx.copy_text(...)` (`smithay-clipboard` on Wayland,
    /// `arboard` on X11/macOS/Windows), avoiding redundant subprocess spawns on every `Ctrl+C`.
    #[must_use]
    pub const fn new_for_gui() -> Self {
        Self {
            inner: None,
            arboard_attempted: false,
            host_syncs_writes: true,
            disable_os: false,
            cache: None,
        }
    }

    /// Creates an explicitly disconnected [`SystemClipboard`] (never touches OS clipboards).
    #[cfg(test)]
    #[must_use]
    const fn unavailable() -> Self {
        Self {
            inner: None,
            arboard_attempted: true,
            host_syncs_writes: false,
            disable_os: true,
            cache: None,
        }
    }

    fn ensure_arboard(&mut self) -> Option<&mut arboard::Clipboard> {
        if self.inner.is_none() && !self.arboard_attempted {
            self.arboard_attempted = true;
            self.inner = arboard::Clipboard::new().ok();
        }
        self.inner.as_mut()
    }
}

#[cfg(target_os = "linux")]
fn is_wayland_session() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
}

#[cfg(target_os = "linux")]
fn wayland_get_text() -> Option<String> {
    let output = Command::new("wl-paste")
        .arg("--no-newline")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

#[cfg(target_os = "linux")]
fn wayland_set_text(text: &str) -> bool {
    let Ok(mut child) = Command::new("wl-copy")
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

impl Clipboard for SystemClipboard {
    fn get_text(&mut self) -> Result<String, String> {
        if !self.disable_os {
            #[cfg(target_os = "linux")]
            if is_wayland_session() {
                if let Some(text) = wayland_get_text() {
                    self.cache = Some(text.clone());
                    return Ok(text);
                }
            }

            if let Some(clipboard) = self.ensure_arboard() {
                if let Ok(text) = clipboard.get_text() {
                    self.cache = Some(text.clone());
                    return Ok(text);
                }
            }
        }

        if let Some(cached) = &self.cache {
            return Ok(cached.clone());
        }

        Err(String::from("system clipboard unavailable"))
    }

    fn set_text(&mut self, text: &str) -> Result<(), String> {
        self.cache = Some(text.to_owned());

        if !self.disable_os {
            #[cfg(target_os = "linux")]
            if is_wayland_session() {
                // When paired with `egui-winit`, `ctx.copy_text(...)` updates the Wayland clipboard
                // in-process via `smithay-clipboard` with zero subprocess latency.
                if self.host_syncs_writes {
                    return Ok(());
                }
                if wayland_set_text(text) {
                    return Ok(());
                }
            }

            if let Some(clipboard) = self.ensure_arboard() {
                if clipboard.set_text(text.to_owned()).is_ok() {
                    return Ok(());
                }
            }
        }

        if self.host_syncs_writes {
            return Ok(());
        }

        Err(String::from("system clipboard unavailable"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_and_debug_never_panic() {
        let cb = SystemClipboard::new();
        let dbg = format!("{cb:?}");
        assert!(dbg.contains("SystemClipboard"));
    }

    #[test]
    fn gui_clipboard_caches_writes_without_error() {
        let mut cb = SystemClipboard::new_for_gui();
        cb.disable_os = true;
        cb.set_text("hello vimrs").expect("gui clipboard write");
        assert_eq!(cb.get_text().as_deref(), Ok("hello vimrs"));
    }

    #[test]
    fn default_and_unavailable_do_not_panic_on_access() {
        let mut cb = SystemClipboard::unavailable();
        // Either succeeds (if a desktop display server exists) or returns clean Err without panicking.
        let _ = cb.get_text();
        let _ = cb.set_text("vimrs-test");
    }
}
