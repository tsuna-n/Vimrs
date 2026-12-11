//! Platform-agnostic keyboard event representation and Neovim-style key-sequence parser.

use crate::ModalError;

/// Keyboard modifier flags.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct KeyModifiers {
    /// Control modifier (`Ctrl`).
    pub ctrl: bool,
    /// Alt / Option modifier (`Alt`).
    pub alt: bool,
    /// Shift modifier (`Shift`).
    pub shift: bool,
}

impl KeyModifiers {
    /// Empty modifier set (no modifiers pressed).
    pub const NONE: Self = Self {
        ctrl: false,
        alt: false,
        shift: false,
    };

    /// Control modifier only.
    pub const CTRL: Self = Self {
        ctrl: true,
        alt: false,
        shift: false,
    };
}

/// Logical key identifier independent of any GUI toolkit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum KeyCode {
    /// A committed Unicode character (including composed IME/dead-key output and Thai/emoji).
    Char(char),
    /// Enter / Return (`<CR>`).
    Enter,
    /// Escape (`<Esc>`).
    Escape,
    /// Backspace (`<BS>`).
    Backspace,
    /// Forward Delete (`<Del>`).
    Delete,
    /// Horizontal Tab (`<Tab>`).
    Tab,
    /// Up arrow.
    Up,
    /// Down arrow.
    Down,
    /// Left arrow.
    Left,
    /// Right arrow.
    Right,
    /// Home key.
    Home,
    /// End key.
    End,
    /// Page Up key.
    PageUp,
    /// Page Down key.
    PageDown,
    /// Function key `F1`..=`F12`.
    F(u8),
}

/// A single keyboard input event consumed by [`crate::ModalEngine`] and `vimrs::Editor`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct KeyEvent {
    /// Logical key code.
    pub code: KeyCode,
    /// Active modifier flags.
    pub modifiers: KeyModifiers,
}

impl KeyEvent {
    /// Creates a new [`KeyEvent`].
    #[must_use]
    pub const fn new(code: KeyCode, modifiers: KeyModifiers) -> Self {
        Self { code, modifiers }
    }

    /// Creates a plain character key event (setting `shift` if `ch.is_ascii_uppercase()`).
    #[must_use]
    pub const fn char(ch: char) -> Self {
        Self {
            code: KeyCode::Char(ch),
            modifiers: KeyModifiers {
                ctrl: false,
                alt: false,
                shift: ch.is_ascii_uppercase(),
            },
        }
    }

    /// Creates a `Ctrl-<ch>` key event.
    #[must_use]
    pub const fn ctrl(ch: char) -> Self {
        Self {
            code: KeyCode::Char(ch),
            modifiers: KeyModifiers::CTRL,
        }
    }

    /// Creates an `<Esc>` key event.
    #[must_use]
    pub const fn esc() -> Self {
        Self::new(KeyCode::Escape, KeyModifiers::NONE)
    }

    /// Creates an `<CR>` / Enter key event.
    #[must_use]
    pub const fn enter() -> Self {
        Self::new(KeyCode::Enter, KeyModifiers::NONE)
    }

    /// Creates a `<BS>` / Backspace key event.
    #[must_use]
    pub const fn backspace() -> Self {
        Self::new(KeyCode::Backspace, KeyModifiers::NONE)
    }

    /// Parses a Neovim-style key notation string into a sequence of [`KeyEvent`]s.
    ///
    /// Supports angle-bracket tokens such as `<Esc>`, `<CR>`, `<Enter>`, `<BS>`, `<Del>`,
    /// `<Tab>`, `<Space>`, `<Up>`, `<Down>`, `<Left>`, `<Right>`, `<C-r>`, `<C-w>`,
    /// `<C-[>`, `<C-d>`, `<C-u>`, `<C-f>`, `<C-b>`, `<C-v>`, `<lt>`, as well as arbitrary
    /// UTF-8 literal characters.
    ///
    /// # Errors
    ///
    /// Returns [`ModalError::InvalidKeySequence`] for malformed `<...>` tokens.
    pub fn parse_sequence(seq: &str) -> Result<Vec<Self>, ModalError> {
        let _ = seq;
        todo!("Phase 1 (MODAL): implement KeyEvent::parse_sequence")
    }
}
