//! Translation from `egui::Event` (keys, IME commits, dead keys) to `vimrs::modal::KeyEvent`.
//!
//! # Double-fire prevention
//!
//! For printable characters (ASCII letters, shifted symbols such as `:` / `/` / `?` / `~` / `"`,
//! dead-key compositions such as `é`, Thai combining marks, and emoji), `eframe`/`egui` may emit
//! both a raw `Event::Key` and a resolved `Event::Text` (or `Event::Ime(ImeEvent::Commit)`).
//! To prevent double-firing while preserving full IME and dead-key fidelity:
//!
//! - **Special non-text keys** (`Escape`, `Enter`, `Backspace`, `Delete`, `Tab`, arrows, `Home`,
//!   `End`, `PageUp`, `PageDown`, `F1..F12`) are translated exclusively from `Event::Key`.
//! - **Control combinations** (`Ctrl-a`..`Ctrl-z`, `Ctrl-[`, `Ctrl-w`, `Ctrl-r`, `Ctrl-d`,
//!   `Ctrl-u`, `Ctrl-f`, `Ctrl-b`, `Ctrl-v`, etc.) are translated from `Event::Key` when
//!   `modifiers.ctrl` is set (excluding AltGr text compositions when `Event::Text` is present).
//! - **Plain printable `Event::Key`** (without `ctrl`/`alt`) is ignored; all printable text comes
//!   strictly from `Event::Text` and `Event::Ime(ImeEvent::Commit)`.

use vimrs::modal::{KeyCode, KeyEvent, KeyModifiers};

/// Translates `egui` input events from the current frame into platform-agnostic [`KeyEvent`]s,
/// preserving IME composition commits and dead-key characters without double-firing.
#[must_use]
pub fn extract_key_events(events: &[egui::Event]) -> Vec<KeyEvent> {
    // Detect whether this frame carries printable text or an IME commit.
    // On Linux/Windows (AltGr = Ctrl+Alt) and macOS (Option = Alt), modifier+key
    // combos produce composed text in `Event::Text` / `Event::Ime(Commit)`.
    // When such composed text is present, we suppress `alt`-modified printable `Event::Key`
    // events so the composed glyph is emitted exactly once.
    let frame_has_printable_text = events.iter().any(|ev| match ev {
        egui::Event::Text(text) | egui::Event::Ime(egui::ImeEvent::Commit(text)) => {
            text.chars().any(|ch| !ch.is_control())
        }
        _ => false,
    });

    let mut out = Vec::new();

    for event in events {
        match event {
            egui::Event::Key {
                key,
                physical_key,
                pressed: true,
                modifiers,
                ..
            } => {
                if let Some(ke) =
                    translate_key_event(*key, *physical_key, *modifiers, frame_has_printable_text)
                {
                    out.push(ke);
                }
            }
            egui::Event::Text(text) | egui::Event::Ime(egui::ImeEvent::Commit(text)) => {
                push_committed_text(text, &mut out);
            }
            egui::Event::Ime(
                egui::ImeEvent::Enabled | egui::ImeEvent::Preedit(_) | egui::ImeEvent::Disabled,
            )
            | egui::Event::Key { pressed: false, .. }
            | egui::Event::Copy
            | egui::Event::Cut
            | egui::Event::Paste(_)
            | egui::Event::PointerMoved(_)
            | egui::Event::MouseMoved(_)
            | egui::Event::PointerButton { .. }
            | egui::Event::PointerGone
            | egui::Event::Zoom(_)
            | egui::Event::Touch { .. }
            | egui::Event::MouseWheel { .. }
            | egui::Event::WindowFocused(_)
            | egui::Event::AccessKitActionRequest(_)
            | egui::Event::Screenshot { .. } => {}
        }
    }

    out
}

fn push_committed_text(text: &str, out: &mut Vec<KeyEvent>) {
    for ch in text.chars() {
        // Filter ASCII/C1 control codes (e.g. '\r', '\n', '\t', '\x1b', '\x08') which are
        // delivered via dedicated `Event::Key` variants. Combining marks, Thai vowels/tones,
        // ZWJ (U+200D), variation selectors, and emoji are NOT control chars and pass through.
        if !ch.is_control() {
            out.push(KeyEvent::char(ch));
        }
    }
}

fn translate_key_event(
    key: egui::Key,
    physical_key: Option<egui::Key>,
    modifiers: egui::Modifiers,
    frame_has_printable_text: bool,
) -> Option<KeyEvent> {
    let key_mods = KeyModifiers {
        ctrl: modifiers.ctrl,
        alt: modifiers.alt,
        shift: modifiers.shift,
    };

    // 1. Special non-text keys always originate from `Event::Key`.
    if let Some(special) = map_special_key(key) {
        return Some(KeyEvent::new(special, key_mods));
    }

    // 2. Ignore macOS Command shortcuts (without Control) so Cmd+Q/Cmd+H/etc. are not
    //    misinterpreted as plain Vim keystrokes.
    if modifiers.mac_cmd && !modifiers.ctrl {
        return None;
    }

    // 3. Control combinations (Ctrl-a..z, Ctrl-[, Ctrl-w, Ctrl-r, Ctrl-d/u/f/b/v, etc.).
    //    If Alt is also held AND this frame carries composed text (Windows/Linux AltGr),
    //    defer to `Event::Text` to prevent double-firing.
    if modifiers.ctrl {
        if modifiers.alt && frame_has_printable_text {
            return None;
        }
        let ch = map_chord_char(key).or_else(|| physical_key.and_then(map_chord_char))?;
        return Some(KeyEvent::new(KeyCode::Char(ch), key_mods));
    }

    // 4. Alt combinations (e.g. Alt-x) when no composed text was produced by OS dead keys
    //    or macOS Option composition.
    if modifiers.alt && !frame_has_printable_text {
        let ch = map_chord_char(key).or_else(|| physical_key.and_then(map_chord_char))?;
        return Some(KeyEvent::new(KeyCode::Char(ch), key_mods));
    }

    // 5. Plain printable keys (with or without Shift) are intentionally ignored here;
    //    they arrive via `Event::Text` or `Event::Ime(ImeEvent::Commit)`.
    None
}

const fn map_special_key(key: egui::Key) -> Option<KeyCode> {
    match key {
        egui::Key::Escape => Some(KeyCode::Escape),
        egui::Key::Enter => Some(KeyCode::Enter),
        egui::Key::Backspace => Some(KeyCode::Backspace),
        egui::Key::Delete => Some(KeyCode::Delete),
        egui::Key::Tab => Some(KeyCode::Tab),
        egui::Key::ArrowUp => Some(KeyCode::Up),
        egui::Key::ArrowDown => Some(KeyCode::Down),
        egui::Key::ArrowLeft => Some(KeyCode::Left),
        egui::Key::ArrowRight => Some(KeyCode::Right),
        egui::Key::Home => Some(KeyCode::Home),
        egui::Key::End => Some(KeyCode::End),
        egui::Key::PageUp => Some(KeyCode::PageUp),
        egui::Key::PageDown => Some(KeyCode::PageDown),
        egui::Key::F1 => Some(KeyCode::F(1)),
        egui::Key::F2 => Some(KeyCode::F(2)),
        egui::Key::F3 => Some(KeyCode::F(3)),
        egui::Key::F4 => Some(KeyCode::F(4)),
        egui::Key::F5 => Some(KeyCode::F(5)),
        egui::Key::F6 => Some(KeyCode::F(6)),
        egui::Key::F7 => Some(KeyCode::F(7)),
        egui::Key::F8 => Some(KeyCode::F(8)),
        egui::Key::F9 => Some(KeyCode::F(9)),
        egui::Key::F10 => Some(KeyCode::F(10)),
        egui::Key::F11 => Some(KeyCode::F(11)),
        egui::Key::F12 => Some(KeyCode::F(12)),
        _ => None,
    }
}

const fn map_chord_char(key: egui::Key) -> Option<char> {
    match key {
        egui::Key::A => Some('a'),
        egui::Key::B => Some('b'),
        egui::Key::C => Some('c'),
        egui::Key::D => Some('d'),
        egui::Key::E => Some('e'),
        egui::Key::F => Some('f'),
        egui::Key::G => Some('g'),
        egui::Key::H => Some('h'),
        egui::Key::I => Some('i'),
        egui::Key::J => Some('j'),
        egui::Key::K => Some('k'),
        egui::Key::L => Some('l'),
        egui::Key::M => Some('m'),
        egui::Key::N => Some('n'),
        egui::Key::O => Some('o'),
        egui::Key::P => Some('p'),
        egui::Key::Q => Some('q'),
        egui::Key::R => Some('r'),
        egui::Key::S => Some('s'),
        egui::Key::T => Some('t'),
        egui::Key::U => Some('u'),
        egui::Key::V => Some('v'),
        egui::Key::W => Some('w'),
        egui::Key::X => Some('x'),
        egui::Key::Y => Some('y'),
        egui::Key::Z => Some('z'),
        egui::Key::Num0 => Some('0'),
        egui::Key::Num1 => Some('1'),
        egui::Key::Num2 => Some('2'),
        egui::Key::Num3 => Some('3'),
        egui::Key::Num4 => Some('4'),
        egui::Key::Num5 => Some('5'),
        egui::Key::Num6 => Some('6'),
        egui::Key::Num7 => Some('7'),
        egui::Key::Num8 => Some('8'),
        egui::Key::Num9 => Some('9'),
        egui::Key::OpenBracket => Some('['),
        egui::Key::CloseBracket => Some(']'),
        egui::Key::Backslash => Some('\\'),
        egui::Key::Slash => Some('/'),
        egui::Key::Minus => Some('-'),
        egui::Key::Equals => Some('='),
        egui::Key::Plus => Some('+'),
        egui::Key::Space => Some(' '),
        egui::Key::Backtick => Some('`'),
        egui::Key::Comma => Some(','),
        egui::Key::Period => Some('.'),
        egui::Key::Semicolon => Some(';'),
        egui::Key::Quote => Some('\''),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key_press(key: egui::Key, modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: false,
            modifiers,
        }
    }

    fn key_release(key: egui::Key, modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: false,
            repeat: false,
            modifiers,
        }
    }

    #[test]
    fn plain_chars_do_not_double_fire() {
        let events = vec![
            key_press(egui::Key::I, egui::Modifiers::NONE),
            egui::Event::Text(String::from("i")),
            key_release(egui::Key::I, egui::Modifiers::NONE),
            key_press(egui::Key::Space, egui::Modifiers::NONE),
            egui::Event::Text(String::from(" ")),
        ];
        assert_eq!(
            extract_key_events(&events),
            vec![KeyEvent::char('i'), KeyEvent::char(' ')]
        );
    }

    #[test]
    fn shifted_symbols_and_uppercase_come_from_text_without_double_firing() {
        let events = vec![
            key_press(egui::Key::Semicolon, egui::Modifiers::SHIFT),
            egui::Event::Text(String::from(":")),
            key_press(egui::Key::Slash, egui::Modifiers::NONE),
            egui::Event::Text(String::from("/")),
            key_press(egui::Key::Slash, egui::Modifiers::SHIFT),
            egui::Event::Text(String::from("?")),
            key_press(egui::Key::Backtick, egui::Modifiers::SHIFT),
            egui::Event::Text(String::from("~")),
            key_press(egui::Key::Quote, egui::Modifiers::SHIFT),
            egui::Event::Text(String::from("\"")),
            key_press(egui::Key::G, egui::Modifiers::SHIFT),
            egui::Event::Text(String::from("G")),
        ];
        assert_eq!(
            extract_key_events(&events),
            vec![
                KeyEvent::char(':'),
                KeyEvent::char('/'),
                KeyEvent::char('?'),
                KeyEvent::char('~'),
                KeyEvent::char('"'),
                KeyEvent::char('G'),
            ]
        );
    }

    #[test]
    fn control_combos_all_map_cleanly() {
        let ctrl = egui::Modifiers {
            ctrl: true,
            ..egui::Modifiers::NONE
        };
        let events = vec![
            key_press(egui::Key::R, ctrl),
            key_press(egui::Key::W, ctrl),
            key_press(egui::Key::OpenBracket, ctrl),
            key_press(egui::Key::D, ctrl),
            key_press(egui::Key::U, ctrl),
            key_press(egui::Key::F, ctrl),
            key_press(egui::Key::B, ctrl),
            key_press(egui::Key::V, ctrl),
            key_press(egui::Key::A, ctrl),
            key_press(egui::Key::Z, ctrl),
        ];
        assert_eq!(
            extract_key_events(&events),
            vec![
                KeyEvent::ctrl('r'),
                KeyEvent::ctrl('w'),
                KeyEvent::ctrl('['),
                KeyEvent::ctrl('d'),
                KeyEvent::ctrl('u'),
                KeyEvent::ctrl('f'),
                KeyEvent::ctrl('b'),
                KeyEvent::ctrl('v'),
                KeyEvent::ctrl('a'),
                KeyEvent::ctrl('z'),
            ]
        );
    }

    #[test]
    fn special_non_text_keys_translate_and_filter_control_text() {
        let events = vec![
            key_press(egui::Key::Escape, egui::Modifiers::NONE),
            egui::Event::Text(String::from("\x1b")),
            key_press(egui::Key::Enter, egui::Modifiers::NONE),
            egui::Event::Text(String::from("\n")),
            key_press(egui::Key::Backspace, egui::Modifiers::NONE),
            key_press(egui::Key::Delete, egui::Modifiers::NONE),
            key_press(egui::Key::Tab, egui::Modifiers::NONE),
            egui::Event::Text(String::from("\t")),
            key_press(egui::Key::ArrowUp, egui::Modifiers::NONE),
            key_press(egui::Key::ArrowDown, egui::Modifiers::NONE),
            key_press(egui::Key::ArrowLeft, egui::Modifiers::NONE),
            key_press(egui::Key::ArrowRight, egui::Modifiers::NONE),
            key_press(egui::Key::Home, egui::Modifiers::NONE),
            key_press(egui::Key::End, egui::Modifiers::NONE),
            key_press(egui::Key::PageUp, egui::Modifiers::NONE),
            key_press(egui::Key::PageDown, egui::Modifiers::NONE),
            key_press(egui::Key::F1, egui::Modifiers::NONE),
            key_press(egui::Key::F12, egui::Modifiers::NONE),
        ];

        let expected = vec![
            KeyEvent::esc(),
            KeyEvent::enter(),
            KeyEvent::backspace(),
            KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Up, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Left, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Home, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::End, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE),
            KeyEvent::new(KeyCode::F(12), KeyModifiers::NONE),
        ];
        assert_eq!(extract_key_events(&events), expected);
    }

    #[test]
    fn ime_commit_with_thai_combining_marks_and_zwj_emoji_ignores_preedit() {
        let thai = "สวัสดีก้ผู้";
        let emoji = "👨‍👩‍👧‍👦🇹🇭";
        let events = vec![
            egui::Event::Ime(egui::ImeEvent::Enabled),
            egui::Event::Ime(egui::ImeEvent::Preedit(String::from("สว"))),
            egui::Event::Ime(egui::ImeEvent::Commit(thai.to_owned())),
            egui::Event::Ime(egui::ImeEvent::Commit(emoji.to_owned())),
            egui::Event::Ime(egui::ImeEvent::Disabled),
        ];

        let result = extract_key_events(&events);
        let expected: Vec<KeyEvent> = thai
            .chars()
            .chain(emoji.chars())
            .map(KeyEvent::char)
            .collect();
        assert_eq!(result, expected);
        // Verify ZWJ (U+200D) and Thai tone marks were preserved, not stripped.
        assert!(result.contains(&KeyEvent::char('\u{200D}')));
        assert!(result.contains(&KeyEvent::char('\u{0E49}')));
    }

    #[test]
    fn dead_key_and_altgr_composition_do_not_double_fire() {
        let altgr = egui::Modifiers {
            ctrl: true,
            alt: true,
            ..egui::Modifiers::NONE
        };
        let events = vec![
            // Dead key followed by 'e' -> 'é'
            key_press(egui::Key::E, egui::Modifiers::NONE),
            egui::Event::Text(String::from("é")),
            // AltGr+Q -> '@' on German/EU layouts
            key_press(egui::Key::Q, altgr),
            egui::Event::Text(String::from("@")),
        ];
        assert_eq!(
            extract_key_events(&events),
            vec![KeyEvent::char('é'), KeyEvent::char('@')]
        );
    }

    #[test]
    fn mixed_text_and_ctrl_combo_in_same_frame() {
        let ctrl = egui::Modifiers {
            ctrl: true,
            ..egui::Modifiers::NONE
        };
        let events = vec![
            key_press(egui::Key::A, egui::Modifiers::NONE),
            egui::Event::Text(String::from("a")),
            key_press(egui::Key::R, ctrl),
        ];
        assert_eq!(
            extract_key_events(&events),
            vec![KeyEvent::char('a'), KeyEvent::ctrl('r')]
        );
    }

    #[test]
    fn key_releases_and_non_keyboard_events_are_ignored() {
        let events = vec![
            key_release(egui::Key::Enter, egui::Modifiers::NONE),
            key_release(egui::Key::R, egui::Modifiers::CTRL),
            egui::Event::PointerMoved(egui::Pos2::new(10.0, 20.0)),
            egui::Event::WindowFocused(true),
            egui::Event::Copy,
            egui::Event::Cut,
            egui::Event::Paste(String::from("dd")),
        ];
        assert!(extract_key_events(&events).is_empty());
    }
}
