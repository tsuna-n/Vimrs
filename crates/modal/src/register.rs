//! Vim register types and in-memory register bank.

use std::collections::HashMap;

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
    pub fn write(&mut self, register: Register, content: RegisterContent, is_yank: bool) {
        let _ = (self, register, content, is_yank);
        todo!("Phase 1 (MODAL): implement RegisterBank::write")
    }

    /// Reads the stored [`RegisterContent`] for `register`.
    #[must_use]
    pub fn read(&self, register: Register) -> Option<&RegisterContent> {
        let _ = (self, register);
        todo!("Phase 1 (MODAL): implement RegisterBank::read")
    }

    /// Updates the cached system clipboard content synchronized from the OS clipboard.
    pub fn set_clipboard_cache(&mut self, text: String) {
        self.clipboard_cache = Some(RegisterContent::new(text, RegisterKind::Charwise));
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
