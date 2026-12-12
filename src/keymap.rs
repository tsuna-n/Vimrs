//! User Neovim keymap layer: Thai Kedmanee `langmap`, `<Space>` leader sequences, and
//! custom `h/u/j/k` (`l` = Undo) navigation remapping.

use vimrs_modal::{KeyCode, KeyEvent, KeyModifiers, Mode};

/// Translates a Thai (Kedmanee) keyboard character to its physical US QWERTY equivalent.
///
/// Matches the user's `~/.config/nvim/lua/config/options.lua` `thai_to_us` langmap table so
/// Normal/Visual/Operator-pending commands work seamlessly even when the OS layout is Thai.
#[must_use]
pub const fn thai_kedmanee_to_us(ch: char) -> Option<char> {
    match ch {
        'ๅ' => Some('1'),
        '๑' => Some('@'),
        '๒' => Some('#'),
        'ภ' => Some('4'),
        '๓' => Some('$'),
        'ถ' => Some('5'),
        '๔' => Some('%'),
        'ุ' => Some('6'),
        'ู' => Some('^'),
        'ึ' => Some('7'),
        '฿' => Some('&'),
        'ค' => Some('8'),
        '๕' => Some('*'),
        'ต' => Some('9'),
        '๖' => Some('('),
        'จ' => Some('0'),
        '๗' => Some(')'),
        'ข' => Some('-'),
        '๘' => Some('_'),
        'ช' => Some('='),
        '๙' => Some('+'),
        'ๆ' => Some('q'),
        '๐' => Some('Q'),
        'ไ' => Some('w'),
        'ำ' => Some('e'),
        'ฎ' => Some('E'),
        'พ' => Some('r'),
        'ฑ' => Some('R'),
        'ะ' => Some('t'),
        'ธ' => Some('T'),
        'ั' => Some('y'),
        'ํ' => Some('Y'),
        'ี' => Some('u'),
        '๊' => Some('U'),
        'ร' => Some('i'),
        'ณ' => Some('I'),
        'น' => Some('o'),
        'ฯ' => Some('O'),
        'ย' => Some('p'),
        'ญ' => Some('P'),
        'บ' => Some('['),
        'ฐ' => Some('{'),
        'ล' => Some(']'),
        'ฟ' => Some('a'),
        'ฤ' => Some('A'),
        'ห' => Some('s'),
        'ฆ' => Some('S'),
        'ก' => Some('d'),
        'ฏ' => Some('D'),
        'ด' => Some('f'),
        'โ' => Some('F'),
        'เ' => Some('g'),
        'ฌ' => Some('G'),
        '้' => Some('h'),
        '็' => Some('H'),
        '่' => Some('j'),
        '๋' => Some('J'),
        'า' => Some('k'),
        'ษ' => Some('K'),
        'ส' => Some('l'),
        'ศ' => Some('L'),
        'ว' => Some(';'),
        'ซ' => Some(':'),
        'ง' => Some('\''),
        'ฃ' => Some('\\'),
        'ฅ' => Some('|'),
        'ผ' => Some('z'),
        'ป' => Some('x'),
        'แ' => Some('c'),
        'ฉ' => Some('C'),
        'อ' => Some('v'),
        'ฮ' => Some('V'),
        'ิ' => Some('b'),
        'ฺ' => Some('B'),
        'ื' => Some('n'),
        '์' => Some('N'),
        'ท' => Some('m'),
        'ม' => Some(','),
        'ฒ' => Some('<'),
        'ใ' => Some('.'),
        'ฬ' => Some('>'),
        'ฝ' => Some('/'),
        'ฦ' => Some('?'),
        _ => None,
    }
}

/// High-level semantic command emitted by a `<Space>` leader sequence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeaderCommand {
    /// `<leader>w` -> `:write`
    Save,
    /// `<leader>q` -> `:quit`
    Quit,
    /// `<leader>df` -> `/` (search prompt)
    Search,
    /// `<leader>nh` -> `:nohlsearch`
    NoHighlight,
    /// `<leader>bn` -> `:bnext`
    BufferNext,
    /// `<leader>bp` -> `:bprevious`
    BufferPrev,
    /// `<leader>bd` -> `:bdelete`
    BufferDelete,
    /// `<leader>sv` -> `:vsplit`
    SplitVertical,
    /// `<leader>sh` -> `:split`
    SplitHorizontal,
}

/// Resolution result after feeding a character into the `<Space>` leader state machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeaderStep {
    /// Valid prefix received; waiting for the next character.
    Pending,
    /// Complete leader sequence matched a [`LeaderCommand`].
    Matched(LeaderCommand),
    /// Sequence did not match any mapping (state cleared).
    Cancelled,
}

/// Resolves a leader sequence buffer (excluding the leading `<Space>`) into a [`LeaderStep`].
#[must_use]
pub fn match_leader_sequence(seq: &str) -> LeaderStep {
    match seq {
        "w" => LeaderStep::Matched(LeaderCommand::Save),
        "q" => LeaderStep::Matched(LeaderCommand::Quit),
        "df" => LeaderStep::Matched(LeaderCommand::Search),
        "nh" => LeaderStep::Matched(LeaderCommand::NoHighlight),
        "bn" => LeaderStep::Matched(LeaderCommand::BufferNext),
        "bp" => LeaderStep::Matched(LeaderCommand::BufferPrev),
        "bd" => LeaderStep::Matched(LeaderCommand::BufferDelete),
        "sv" => LeaderStep::Matched(LeaderCommand::SplitVertical),
        "sh" => LeaderStep::Matched(LeaderCommand::SplitHorizontal),
        "d" | "n" | "b" | "s" => LeaderStep::Pending,
        _ => LeaderStep::Cancelled,
    }
}

/// Returns `true` when `pending_keys` ends with a prefix expecting a literal character argument
/// (such as `f`, `F`, `t`, `T`, `r`, `"`, `'`, `` ` ``, `m`) so langmap/remapping should not
/// alter the literal character.
#[must_use]
pub fn awaiting_literal_operand(pending_keys: &str) -> bool {
    matches!(
        pending_keys.chars().last(),
        Some('f' | 'F' | 't' | 'T' | 'r' | '"' | '\'' | '`' | 'm')
    )
}

/// Applies Thai Kedmanee `langmap` normalization to `key` when in Normal, Visual, or
/// Operator-pending mode (leaving Insert, Replace, and Command-line modes untouched).
#[must_use]
pub fn apply_thai_langmap(key: KeyEvent, mode: Mode, pending_keys: &str) -> KeyEvent {
    if !matches!(
        mode,
        Mode::Normal | Mode::Visual(_) | Mode::OperatorPending(_)
    ) {
        return key;
    }
    if awaiting_literal_operand(pending_keys) {
        return key;
    }
    if key.modifiers.ctrl || key.modifiers.alt {
        return key;
    }
    if let KeyCode::Char(ch) = key.code {
        if let Some(us) = thai_kedmanee_to_us(ch) {
            return KeyEvent::new(KeyCode::Char(us), key.modifiers);
        }
    }
    key
}

/// Applies custom `h/u/j/k` (`l` = Undo) remapping in Normal, Visual, and Operator-pending modes
/// when no special prefix (`g`, `z`, `<C-w>`, `f/t/r/"/'/m`) is active.
#[must_use]
pub fn apply_hujk_remap(key: KeyEvent, mode: Mode, pending_keys: &str) -> KeyEvent {
    if !matches!(
        mode,
        Mode::Normal | Mode::Visual(_) | Mode::OperatorPending(_)
    ) {
        return key;
    }
    if key.modifiers.ctrl || key.modifiers.alt {
        return key;
    }
    if awaiting_literal_operand(pending_keys)
        || matches!(pending_keys.chars().last(), Some('g' | 'z' | 'i' | 'a'))
        || pending_keys.contains("<C-w>")
    {
        return key;
    }

    match key.code {
        KeyCode::Char('u') => KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE),
        KeyCode::Char('k') => KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE),
        KeyCode::Char('l') if matches!(mode, Mode::Normal) && pending_keys.is_empty() => {
            KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE)
        }
        KeyCode::Enter if matches!(mode, Mode::Normal) && pending_keys.is_empty() => {
            KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE)
        }
        _ => key,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vimrs_modal::VisualKind;

    #[test]
    fn thai_kedmanee_maps_normal_visual_and_preserves_insert() {
        assert_eq!(
            apply_thai_langmap(KeyEvent::char('ร'), Mode::Normal, ""),
            KeyEvent::char('i')
        );
        assert_eq!(
            apply_thai_langmap(KeyEvent::char('ซ'), Mode::Normal, ""),
            KeyEvent::char(':')
        );
        assert_eq!(
            apply_thai_langmap(KeyEvent::char('ร'), Mode::Insert, ""),
            KeyEvent::char('ร')
        );
        // Literal operand after `f` stays Thai.
        assert_eq!(
            apply_thai_langmap(KeyEvent::char('ก'), Mode::Normal, "f"),
            KeyEvent::char('ก')
        );
    }

    #[test]
    fn hujk_remaps_u_k_l_and_enter_without_breaking_text_objects() {
        assert_eq!(
            apply_hujk_remap(KeyEvent::char('u'), Mode::Normal, ""),
            KeyEvent::char('k')
        );
        assert_eq!(
            apply_hujk_remap(KeyEvent::char('k'), Mode::Visual(VisualKind::Char), ""),
            KeyEvent::char('l')
        );
        assert_eq!(
            apply_hujk_remap(KeyEvent::char('l'), Mode::Normal, ""),
            KeyEvent::char('u')
        );
        assert_eq!(
            apply_hujk_remap(KeyEvent::enter(), Mode::Normal, ""),
            KeyEvent::char('n')
        );
        // After `g` or `f`, keys are not remapped.
        assert_eq!(
            apply_hujk_remap(KeyEvent::char('u'), Mode::Normal, "g"),
            KeyEvent::char('u')
        );
    }

    #[test]
    fn leader_sequences_match_user_nvim_shortcuts() {
        assert_eq!(
            match_leader_sequence("w"),
            LeaderStep::Matched(LeaderCommand::Save)
        );
        assert_eq!(
            match_leader_sequence("q"),
            LeaderStep::Matched(LeaderCommand::Quit)
        );
        assert_eq!(match_leader_sequence("d"), LeaderStep::Pending);
        assert_eq!(
            match_leader_sequence("df"),
            LeaderStep::Matched(LeaderCommand::Search)
        );
        assert_eq!(
            match_leader_sequence("nh"),
            LeaderStep::Matched(LeaderCommand::NoHighlight)
        );
        assert_eq!(
            match_leader_sequence("bn"),
            LeaderStep::Matched(LeaderCommand::BufferNext)
        );
        assert_eq!(
            match_leader_sequence("bp"),
            LeaderStep::Matched(LeaderCommand::BufferPrev)
        );
        assert_eq!(
            match_leader_sequence("bd"),
            LeaderStep::Matched(LeaderCommand::BufferDelete)
        );
        assert_eq!(
            match_leader_sequence("sv"),
            LeaderStep::Matched(LeaderCommand::SplitVertical)
        );
        assert_eq!(
            match_leader_sequence("sh"),
            LeaderStep::Matched(LeaderCommand::SplitHorizontal)
        );
        assert_eq!(match_leader_sequence("xx"), LeaderStep::Cancelled);
    }
}
