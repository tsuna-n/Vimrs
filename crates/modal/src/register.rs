//! Vim register types and in-memory register bank.

use std::collections::HashMap;

/// Maximum UTF-8 bytes retained in any single register slot (`4 MiB`) so huge yanks/deletes
/// cannot pin unbounded memory across an 8+ hour editing session.
pub const MAX_REGISTER_BYTES: usize = 4 * 1024 * 1024;

fn bound_register_text(text: &mut String, max_bytes: usize) {
    if text.len() <= max_bytes {
        return;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
}

/// Register selection prefix (`"x`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Register {
    /// Unnamed default register (`""`).
    #[default]
    Unnamed,
    /// Named lowercase register (`"a`..=`"z`), replacing contents.
    Named(char),
    /// Named uppercase register (`"A`..=`"Z`), appending to the matching lowercase register.
    NamedAppend(char),
    /// Yank register (`"0`), updated on yank operations.
    Yank,
    /// System clipboard register (`"+` / `"*`).
    SystemClipboard,
    /// Black-hole register (`"_`), discards writes.
    BlackHole,
}

impl Register {
    /// Parses a register designator character following `"` (returns `None` if unsupported).
    #[must_use]
    pub const fn from_char(ch: char) -> Option<Self> {
        match ch {
            '"' => Some(Self::Unnamed),
            'a'..='z' => Some(Self::Named(ch)),
            'A'..='Z' => Some(Self::NamedAppend(ch)),
            '0' => Some(Self::Yank),
            '+' | '*' => Some(Self::SystemClipboard),
            '_' => Some(Self::BlackHole),
            _ => None,
        }
    }
}

/// Shape of stored register contents, controlling how `p`/`P` pastes text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum RegisterKind {
    /// Pasted inline after/before cursor.
    #[default]
    Charwise,
    /// Pasted as complete line(s) below/above current line.
    Linewise,
    /// Pasted as a rectangular column block.
    Blockwise,
}

/// Payload stored inside a register slot.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RegisterContent {
    /// Text payload.
    pub text: String,
    /// Charwise, linewise, or blockwise paste semantics.
    pub kind: RegisterKind,
}

impl RegisterContent {
    /// Creates a new [`RegisterContent`].
    #[must_use]
    pub fn new(text: impl Into<String>, kind: RegisterKind) -> Self {
        Self {
            text: text.into(),
            kind,
        }
    }
}

/// Storage for unnamed, yank (`"0`), named (`"a`..=`"z`), and cached clipboard registers.
#[derive(Clone, Debug, Default)]
pub struct RegisterBank {
    unnamed: Option<RegisterContent>,
    yank: Option<RegisterContent>,
    named: HashMap<char, RegisterContent>,
    clipboard_cache: Option<RegisterContent>,
}

impl RegisterBank {
    /// Creates an empty [`RegisterBank`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Writes `content` to `register` (also updating unnamed `""` and `"0` on yank per Neovim rules).
    pub fn write(&mut self, register: Register, mut content: RegisterContent, is_yank: bool) {
        bound_register_text(&mut content.text, MAX_REGISTER_BYTES);
        match register {
            Register::BlackHole => {}
            Register::Unnamed => {
                if is_yank {
                    self.yank = Some(content.clone());
                }
                self.unnamed = Some(content);
            }
            Register::Yank => {
                self.yank = Some(content.clone());
                self.unnamed = Some(content);
            }
            Register::Named(ch) => {
                let key = ch.to_ascii_lowercase();
                self.named.insert(key, content.clone());
                self.unnamed = Some(content);
            }
            Register::NamedAppend(ch) => {
                let key = ch.to_ascii_lowercase();
                let updated = if let Some(existing) = self.named.get_mut(&key) {
                    let becomes_linewise = existing.kind == RegisterKind::Linewise
                        || content.kind == RegisterKind::Linewise;
                    if becomes_linewise {
                        if (existing.kind == RegisterKind::Linewise || !existing.text.is_empty())
                            && !existing.text.ends_with('\n')
                            && !content.text.starts_with('\n')
                        {
                            existing.text.push('\n');
                        }
                        existing.text.push_str(&content.text);
                        existing.kind = RegisterKind::Linewise;
                    } else {
                        existing.text.push_str(&content.text);
                    }
                    bound_register_text(&mut existing.text, MAX_REGISTER_BYTES);
                    existing.clone()
                } else {
                    self.named.insert(key, content.clone());
                    content
                };
                self.unnamed = Some(updated);
            }
            Register::SystemClipboard => {
                self.clipboard_cache = Some(content.clone());
                self.unnamed = Some(content);
            }
        }
    }

    /// Reads the stored [`RegisterContent`] for `register`.
    #[must_use]
    pub fn read(&self, register: Register) -> Option<&RegisterContent> {
        match register {
            Register::Unnamed => self.unnamed.as_ref(),
            Register::Yank => self.yank.as_ref(),
            Register::Named(ch) | Register::NamedAppend(ch) => {
                self.named.get(&ch.to_ascii_lowercase())
            }
            Register::SystemClipboard => self.clipboard_cache.as_ref(),
            Register::BlackHole => None,
        }
    }

    /// Updates the cached system clipboard content synchronized from the OS clipboard.
    pub fn set_clipboard_cache(&mut self, mut text: String) {
        bound_register_text(&mut text, MAX_REGISTER_BYTES);
        let kind = match &self.clipboard_cache {
            Some(existing) if existing.text == text => existing.kind,
            _ => RegisterKind::Charwise,
        };
        self.clipboard_cache = Some(RegisterContent::new(text, kind));
    }

    /// Reads the cached system clipboard slot without touching unnamed/named slots.
    #[must_use]
    pub fn clipboard_cache(&self) -> Option<&RegisterContent> {
        self.clipboard_cache.as_ref()
    }

    /// Inspects the internal map of named registers (read-only).
    #[must_use]
    pub fn named_registers(&self) -> &HashMap<char, RegisterContent> {
        &self.named
    }

    /// Inspects the unnamed register slot directly.
    #[must_use]
    pub fn unnamed(&self) -> Option<&RegisterContent> {
        self.unnamed.as_ref()
    }

    /// Inspects the `"0` yank register slot directly.
    #[must_use]
    pub fn yank_slot(&self) -> Option<&RegisterContent> {
        self.yank.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unnamed_and_yank_register_semantics() {
        let mut bank = RegisterBank::new();
        bank.write(
            Register::Unnamed,
            RegisterContent::new("yanked", RegisterKind::Charwise),
            true,
        );
        assert_eq!(
            bank.read(Register::Unnamed).map(|c| c.text.as_str()),
            Some("yanked")
        );
        assert_eq!(
            bank.read(Register::Yank).map(|c| c.text.as_str()),
            Some("yanked")
        );

        // A subsequent delete updates unnamed `""`, but preserves yank `"0`.
        bank.write(
            Register::Unnamed,
            RegisterContent::new("deleted", RegisterKind::Charwise),
            false,
        );
        assert_eq!(
            bank.read(Register::Unnamed).map(|c| c.text.as_str()),
            Some("deleted")
        );
        assert_eq!(
            bank.read(Register::Yank).map(|c| c.text.as_str()),
            Some("yanked")
        );
    }

    #[test]
    fn named_overwrite_and_append_semantics() {
        let mut bank = RegisterBank::new();
        bank.write(
            Register::Named('a'),
            RegisterContent::new("hello", RegisterKind::Charwise),
            true,
        );
        bank.write(
            Register::NamedAppend('A'),
            RegisterContent::new(" world", RegisterKind::Charwise),
            true,
        );
        assert_eq!(
            bank.read(Register::Named('a')).map(|c| c.text.as_str()),
            Some("hello world")
        );
        assert_eq!(
            bank.read(Register::Unnamed).map(|c| c.text.as_str()),
            Some("hello world")
        );

        // Linewise append inserts newline separator and promotes kind to Linewise.
        bank.write(
            Register::Named('b'),
            RegisterContent::new("line1", RegisterKind::Linewise),
            true,
        );
        bank.write(
            Register::NamedAppend('B'),
            RegisterContent::new("line2", RegisterKind::Linewise),
            false,
        );
        let b = bank.read(Register::Named('b')).expect("register b exists");
        assert_eq!(b.text, "line1\nline2");
        assert_eq!(b.kind, RegisterKind::Linewise);
    }

    #[test]
    fn black_hole_and_system_clipboard_semantics() {
        let mut bank = RegisterBank::new();
        bank.write(
            Register::Unnamed,
            RegisterContent::new("keep", RegisterKind::Charwise),
            true,
        );
        bank.write(
            Register::BlackHole,
            RegisterContent::new("discard", RegisterKind::Charwise),
            false,
        );
        assert!(bank.read(Register::BlackHole).is_none());
        assert_eq!(
            bank.read(Register::Unnamed).map(|c| c.text.as_str()),
            Some("keep")
        );

        bank.write(
            Register::SystemClipboard,
            RegisterContent::new("clip", RegisterKind::Linewise),
            true,
        );
        assert_eq!(
            bank.read(Register::SystemClipboard)
                .map(|c| c.text.as_str()),
            Some("clip")
        );
        assert_eq!(
            bank.read(Register::Unnamed).map(|c| c.text.as_str()),
            Some("clip")
        );

        // Refreshing clipboard cache with identical text preserves Linewise kind.
        bank.set_clipboard_cache(String::from("clip"));
        assert_eq!(
            bank.read(Register::SystemClipboard).map(|c| c.kind),
            Some(RegisterKind::Linewise)
        );

        // External clipboard text switches to Charwise.
        bank.set_clipboard_cache(String::from("external"));
        assert_eq!(
            bank.read(Register::SystemClipboard)
                .map(|c| (c.text.as_str(), c.kind)),
            Some(("external", RegisterKind::Charwise))
        );
    }
}
