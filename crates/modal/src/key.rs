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
        let mut events = Vec::new();
        let mut idx = 0;

        while idx < seq.len() {
            let rest = &seq[idx..];
            let Some(ch) = rest.chars().next() else {
                break;
            };

            if ch == '<' {
                let after_open = &rest[1..];
                if let Some(close_rel) = find_angle_close(after_open) {
                    let token = &after_open[..close_rel];
                    let event = parse_angle_token(token)
                        .ok_or_else(|| ModalError::InvalidKeySequence(format!("<{token}>")))?;
                    events.push(event);
                    idx += 1 + close_rel + 1;
                    continue;
                }
                events.push(Self::char('<'));
                idx += 1;
                continue;
            }

            events.push(Self::char(ch));
            idx += ch.len_utf8();
        }

        Ok(events)
    }
}

/// Finds the byte offset of the closing `>` in `after_open` only if no nested `<` precedes it.
fn find_angle_close(after_open: &str) -> Option<usize> {
    for (byte_idx, ch) in after_open.char_indices() {
        if ch == '<' {
            return None;
        }
        if ch == '>' {
            return Some(byte_idx);
        }
    }
    None
}

/// Parses the body of an angle-bracket key token (without the surrounding `<` and `>`).
fn parse_angle_token(token: &str) -> Option<KeyEvent> {
    if token.is_empty() {
        return None;
    }

    let mut mods = KeyModifiers::NONE;
    let mut has_mod = false;
    let mut explicit_shift = false;
    let mut body = token;

    loop {
        let bytes = body.as_bytes();
        if bytes.len() >= 3 && bytes[1] == b'-' {
            match bytes[0] {
                b'C' | b'c' => {
                    mods.ctrl = true;
                    has_mod = true;
                    body = &body[2..];
                    continue;
                }
                b'A' | b'a' | b'M' | b'm' => {
                    mods.alt = true;
                    has_mod = true;
                    body = &body[2..];
                    continue;
                }
                b'S' | b's' => {
                    mods.shift = true;
                    explicit_shift = true;
                    has_mod = true;
                    body = &body[2..];
                    continue;
                }
                _ => {}
            }
        }
        break;
    }

    let lower = body.to_ascii_lowercase();
    let named_code = match lower.as_str() {
        "esc" | "escape" => Some(KeyCode::Escape),
        "cr" | "enter" | "return" => Some(KeyCode::Enter),
        "bs" | "backspace" => Some(KeyCode::Backspace),
        "del" | "delete" => Some(KeyCode::Delete),
        "tab" => Some(KeyCode::Tab),
        "space" => Some(KeyCode::Char(' ')),
        "up" => Some(KeyCode::Up),
        "down" => Some(KeyCode::Down),
        "left" => Some(KeyCode::Left),
        "right" => Some(KeyCode::Right),
        "home" => Some(KeyCode::Home),
        "end" => Some(KeyCode::End),
        "pageup" | "pgup" => Some(KeyCode::PageUp),
        "pagedown" | "pgdown" | "pgdn" => Some(KeyCode::PageDown),
        "lt" => Some(KeyCode::Char('<')),
        "gt" => Some(KeyCode::Char('>')),
        "bar" => Some(KeyCode::Char('|')),
        "bslash" => Some(KeyCode::Char('\\')),
        _ => parse_function_key(&lower),
    };

    if let Some(code) = named_code {
        return Some(KeyEvent::new(code, mods));
    }

    if has_mod {
        let mut chars = body.chars();
        if let (Some(ch), None) = (chars.next(), chars.next()) {
            let final_ch = if mods.ctrl && !explicit_shift && ch.is_ascii_uppercase() {
                ch.to_ascii_lowercase()
            } else if mods.shift && !mods.ctrl && !mods.alt && ch.is_ascii_lowercase() {
                ch.to_ascii_uppercase()
            } else {
                ch
            };
            if !mods.ctrl && final_ch.is_ascii_uppercase() {
                mods.shift = true;
            }
            return Some(KeyEvent::new(KeyCode::Char(final_ch), mods));
        }
    }

    None
}

fn parse_function_key(lower: &str) -> Option<KeyCode> {
    let digits = lower.strip_prefix('f')?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let num: u8 = digits.parse().ok()?;
    if (1..=12).contains(&num) {
        Some(KeyCode::F(num))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_special_keys_and_aliases() {
        let events = KeyEvent::parse_sequence(
            "<Esc><CR><Enter><BS><Del><Tab><Space><Up><Down><Left><Right><Home><End><PageUp><PageDown><lt>",
        )
        .expect("valid special key sequence");

        assert_eq!(
            events,
            vec![
                KeyEvent::esc(),
                KeyEvent::enter(),
                KeyEvent::enter(),
                KeyEvent::backspace(),
                KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE),
                KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
                KeyEvent::char(' '),
                KeyEvent::new(KeyCode::Up, KeyModifiers::NONE),
                KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
                KeyEvent::new(KeyCode::Left, KeyModifiers::NONE),
                KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
                KeyEvent::new(KeyCode::Home, KeyModifiers::NONE),
                KeyEvent::new(KeyCode::End, KeyModifiers::NONE),
                KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE),
                KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE),
                KeyEvent::char('<'),
            ]
        );
    }

    #[test]
    fn parse_ctrl_alt_meta_and_function_keys() {
        let events =
            KeyEvent::parse_sequence("<C-[><C-r><C-w><C-d><C-u><C-f><C-b><C-v><A-x><M-y><F1><F12>")
                .expect("valid modified and function keys");

        assert_eq!(
            events,
            vec![
                KeyEvent::ctrl('['),
                KeyEvent::ctrl('r'),
                KeyEvent::ctrl('w'),
                KeyEvent::ctrl('d'),
                KeyEvent::ctrl('u'),
                KeyEvent::ctrl('f'),
                KeyEvent::ctrl('b'),
                KeyEvent::ctrl('v'),
                KeyEvent::new(
                    KeyCode::Char('x'),
                    KeyModifiers {
                        ctrl: false,
                        alt: true,
                        shift: false,
                    }
                ),
                KeyEvent::new(
                    KeyCode::Char('y'),
                    KeyModifiers {
                        ctrl: false,
                        alt: true,
                        shift: false,
                    }
                ),
                KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE),
                KeyEvent::new(KeyCode::F(12), KeyModifiers::NONE),
            ]
        );
    }

    #[test]
    fn parse_utf8_thai_and_emoji_literals() {
        let events = KeyEvent::parse_sequence("iสวัสดี👍<Esc>").expect("valid utf-8 sequence");
        assert_eq!(events.first(), Some(&KeyEvent::char('i')));
        assert_eq!(events.last(), Some(&KeyEvent::esc()));
        let chars: String = events[1..events.len() - 1]
            .iter()
            .filter_map(|e| match e.code {
                KeyCode::Char(c) => Some(c),
                _ => None,
            })
            .collect();
        assert_eq!(chars, "สวัสดี👍");
    }

    #[test]
    fn parse_dedent_literal_less_than_and_lt_token() {
        assert_eq!(
            KeyEvent::parse_sequence("<<").expect("dedent sequence"),
            vec![KeyEvent::char('<'), KeyEvent::char('<')]
        );
        assert_eq!(
            KeyEvent::parse_sequence("V<").expect("visual dedent"),
            vec![KeyEvent::char('V'), KeyEvent::char('<')]
        );
        assert_eq!(
            KeyEvent::parse_sequence("i<lt>div><Esc>").expect("lt token"),
            vec![
                KeyEvent::char('i'),
                KeyEvent::char('<'),
                KeyEvent::char('d'),
                KeyEvent::char('i'),
                KeyEvent::char('v'),
                KeyEvent::char('>'),
                KeyEvent::esc(),
            ]
        );
    }

    #[test]
    fn parse_rejects_malformed_angle_tokens() {
        for bad in ["<>", "<Unknown>", "<C->", "<F0>", "<F13>", "<a>", "<C-foo>"] {
            assert!(
                KeyEvent::parse_sequence(bad).is_err(),
                "expected error for malformed token {bad}"
            );
        }
    }
}
