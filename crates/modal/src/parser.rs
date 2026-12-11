//! Stateful Neovim modal grammar parser (`[count]["register][operator][count][motion|text-object]`).

use vimrs_core::Position;

use crate::action::{
    Action, CommandLineEvent, InsertEntry, Motion, Operator, OperatorTarget, ScrollAction,
    SearchRequest, TextObject, TextObjectScope, WindowAction,
};
use crate::key::{KeyCode, KeyEvent};
use crate::mode::{CommandLineKind, Mode, VisualKind};
use crate::register::Register;

/// Upper bound for numeric repeat counts to prevent arithmetic overflow or DoS.
const MAX_COUNT: usize = 10_000_000;

/// Pending multi-key prefix currently being accumulated by the parser.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum PendingPrefix {
    #[default]
    None,
    /// Saw `"` and waiting for a register designator.
    Register,
    /// Saw `g` (`gg`, `gU`, `gu`, `g~`).
    G,
    /// Saw `z` (`zz`, `zt`, `zb`).
    Z,
    /// Saw `Ctrl-w` (`h`/`j`/`k`/`l`/`w`/`q`/`s`/`v`).
    CtrlW,
    /// Saw `f`, `F`, `t`, or `T` and waiting for a target character.
    FindChar { forward: bool, till: bool },
    /// Saw `r` and waiting for a replacement character.
    ReplaceChar,
    /// Saw `m` and waiting for a local mark name (`a`..=`z`).
    SetMark,
    /// Saw `'` or `` ` `` and waiting for a local mark name (`a`..=`z`).
    JumpMark { linewise: bool },
    /// Saw `i` or `a` in operator-pending mode and waiting for a text-object key.
    TextObject(TextObjectScope),
}

/// Accumulated prefix state for the modal grammar parser.
#[derive(Clone, Debug, Default)]
pub(crate) struct ParserState {
    pub(crate) count1: Option<usize>,
    pub(crate) register: Option<Register>,
    pub(crate) operator: Option<Operator>,
    pub(crate) count2: Option<usize>,
    pub(crate) prefix: PendingPrefix,
}

impl ParserState {
    pub(crate) fn reset(&mut self) {
        self.count1 = None;
        self.register = None;
        self.operator = None;
        self.count2 = None;
        self.prefix = PendingPrefix::None;
    }

    pub(crate) fn register_or_default(&self) -> Register {
        self.register.unwrap_or(Register::Unnamed)
    }

    pub(crate) fn effective_count(&self) -> usize {
        self.count1
            .unwrap_or(1)
            .saturating_mul(self.count2.unwrap_or(1))
            .clamp(1, MAX_COUNT)
    }

    pub(crate) fn has_explicit_count(&self) -> bool {
        self.count1.is_some() || self.count2.is_some()
    }
}

/// Output of feeding a single key event through the grammar parser.
pub(crate) struct ParseOutput {
    pub(crate) actions: Vec<Action>,
    /// Captured `(anchor, kind)` when a visual operator exits Visual mode so execution can read it.
    pub(crate) pending_visual: Option<(Option<Position>, VisualKind)>,
}

impl ParseOutput {
    fn empty() -> Self {
        Self {
            actions: Vec::new(),
            pending_visual: None,
        }
    }

    fn single(action: Action) -> Self {
        Self {
            actions: vec![action],
            pending_visual: None,
        }
    }
}

/// Feeds a single [`KeyEvent`] into the parser, mutating `mode`, `pending_keys`, `parser`, and
/// `visual_anchor` as appropriate.
pub(crate) fn feed_key(
    mode: &mut Mode,
    pending_keys: &mut String,
    parser: &mut ParserState,
    visual_anchor: &mut Option<Position>,
    key: KeyEvent,
) -> ParseOutput {
    match *mode {
        Mode::Normal => feed_normal(mode, pending_keys, parser, key),
        Mode::OperatorPending(op) => feed_operator_pending(mode, pending_keys, parser, op, key),
        Mode::Visual(kind) => feed_visual(mode, pending_keys, parser, visual_anchor, kind, key),
        Mode::Insert => feed_insert(mode, pending_keys, parser, key),
        Mode::Replace => feed_replace(mode, pending_keys, parser, key),
        Mode::CommandLine(_) => feed_cmdline(mode, pending_keys, parser, key),
    }
}

fn is_escape(key: KeyEvent) -> bool {
    key.code == KeyCode::Escape || ctrl_char(key) == Some('[')
}

fn ctrl_char(key: KeyEvent) -> Option<char> {
    if key.modifiers.ctrl && !key.modifiers.alt {
        if let KeyCode::Char(ch) = key.code {
            return Some(ch.to_ascii_lowercase());
        }
    }
    None
}

fn plain_char(key: KeyEvent) -> Option<char> {
    if !key.modifiers.ctrl && !key.modifiers.alt {
        if let KeyCode::Char(ch) = key.code {
            return Some(ch);
        }
    }
    None
}

fn push_digit(slot: &mut Option<usize>, digit: usize) {
    let next = slot
        .unwrap_or(0)
        .saturating_mul(10)
        .saturating_add(digit)
        .min(MAX_COUNT);
    *slot = Some(next);
}

fn clear_pending(pending_keys: &mut String, parser: &mut ParserState) {
    pending_keys.clear();
    parser.reset();
}

fn parse_text_object_char(ch: char) -> Option<TextObject> {
    match ch {
        'w' => Some(TextObject::Word),
        'W' => Some(TextObject::BigWord),
        '"' => Some(TextObject::DoubleQuote),
        '\'' => Some(TextObject::SingleQuote),
        '`' => Some(TextObject::Backtick),
        '(' | ')' | 'b' => Some(TextObject::Paren),
        '{' | '}' | 'B' => Some(TextObject::Brace),
        '[' | ']' => Some(TextObject::Bracket),
        'p' => Some(TextObject::Paragraph),
        _ => None,
    }
}

fn parse_direct_motion(key: KeyEvent) -> Option<Motion> {
    match key.code {
        KeyCode::Left => return Some(Motion::Left),
        KeyCode::Down => return Some(Motion::Down),
        KeyCode::Up => return Some(Motion::Up),
        KeyCode::Right => return Some(Motion::Right),
        KeyCode::Home => return Some(Motion::LineStart),
        KeyCode::End => return Some(Motion::LineEnd),
        _ => {}
    }

    let ch = plain_char(key)?;
    match ch {
        'h' => Some(Motion::Left),
        'j' => Some(Motion::Down),
        'k' => Some(Motion::Up),
        'l' | ' ' => Some(Motion::Right),
        'w' => Some(Motion::WordForward),
        'b' => Some(Motion::WordBackward),
        'e' => Some(Motion::WordEnd),
        'W' => Some(Motion::BigWordForward),
        'B' => Some(Motion::BigWordBackward),
        'E' => Some(Motion::BigWordEnd),
        '^' => Some(Motion::FirstNonBlank),
        '$' => Some(Motion::LineEnd),
        '%' => Some(Motion::MatchingBracket),
        '{' => Some(Motion::ParagraphPrev),
        '}' => Some(Motion::ParagraphNext),
        'H' => Some(Motion::ScreenTop),
        'M' => Some(Motion::ScreenMiddle),
        'L' => Some(Motion::ScreenBottom),
        ';' => Some(Motion::RepeatFind { reverse: false }),
        ',' => Some(Motion::RepeatFind { reverse: true }),
        _ => None,
    }
}

fn feed_normal(
    mode: &mut Mode,
    pending_keys: &mut String,
    parser: &mut ParserState,
    key: KeyEvent,
) -> ParseOutput {
    if is_escape(key) {
        clear_pending(pending_keys, parser);
        return ParseOutput::single(Action::ExitToNormal);
    }

    if parser.prefix != PendingPrefix::None {
        return feed_normal_prefix(mode, pending_keys, parser, key);
    }

    // Control key commands in Normal mode.
    if let Some(c) = ctrl_char(key) {
        let count = parser.count1.unwrap_or(1).max(1);
        match c {
            'w' => {
                parser.prefix = PendingPrefix::CtrlW;
                pending_keys.push_str("^W");
                return ParseOutput::empty();
            }
            'r' => {
                clear_pending(pending_keys, parser);
                return ParseOutput::single(Action::Redo { count });
            }
            'd' => {
                clear_pending(pending_keys, parser);
                return ParseOutput::single(Action::Scroll(ScrollAction::HalfPageDown));
            }
            'u' => {
                clear_pending(pending_keys, parser);
                return ParseOutput::single(Action::Scroll(ScrollAction::HalfPageUp));
            }
            'f' => {
                clear_pending(pending_keys, parser);
                return ParseOutput::single(Action::Scroll(ScrollAction::PageDown));
            }
            'b' => {
                clear_pending(pending_keys, parser);
                return ParseOutput::single(Action::Scroll(ScrollAction::PageUp));
            }
            'v' => {
                clear_pending(pending_keys, parser);
                *mode = Mode::Visual(VisualKind::Block);
                return ParseOutput::single(Action::EnterVisual(VisualKind::Block));
            }
            _ => {
                clear_pending(pending_keys, parser);
                return ParseOutput::empty();
            }
        }
    }

    // Non-character special keys in Normal mode.
    match key.code {
        KeyCode::Backspace => {
            let count = parser.count1.unwrap_or(1).max(1);
            clear_pending(pending_keys, parser);
            return ParseOutput::single(Action::Move {
                motion: Motion::Left,
                count,
            });
        }
        KeyCode::Delete => {
            let count = parser.count1.unwrap_or(1).max(1);
            let register = parser.register_or_default();
            clear_pending(pending_keys, parser);
            return ParseOutput::single(Action::DeleteChar {
                before: false,
                count,
                register,
            });
        }
        KeyCode::PageDown => {
            clear_pending(pending_keys, parser);
            return ParseOutput::single(Action::Scroll(ScrollAction::PageDown));
        }
        KeyCode::PageUp => {
            clear_pending(pending_keys, parser);
            return ParseOutput::single(Action::Scroll(ScrollAction::PageUp));
        }
        KeyCode::Left
        | KeyCode::Down
        | KeyCode::Up
        | KeyCode::Right
        | KeyCode::Home
        | KeyCode::End => {
            if let Some(motion) = parse_direct_motion(key) {
                let count = parser.count1.unwrap_or(1).max(1);
                clear_pending(pending_keys, parser);
                return ParseOutput::single(Action::Move { motion, count });
            }
        }
        _ => {}
    }

    let Some(ch) = plain_char(key) else {
        clear_pending(pending_keys, parser);
        return ParseOutput::empty();
    };

    // Numeric count accumulation (`1`..=`9`, or `0` when already accumulating a count).
    if ch.is_ascii_digit() {
        let digit = usize::from(ch as u8 - b'0');
        if ch == '0' && parser.count1.is_none() {
            clear_pending(pending_keys, parser);
            return ParseOutput::single(Action::Move {
                motion: Motion::LineStart,
                count: 1,
            });
        }
        push_digit(&mut parser.count1, digit);
        pending_keys.push(ch);
        return ParseOutput::empty();
    }

    let explicit_count = parser.count1;
    let count = explicit_count.unwrap_or(1).max(1);
    let register = parser.register_or_default();

    // Multi-key prefixes.
    match ch {
        '"' => {
            parser.prefix = PendingPrefix::Register;
            pending_keys.push('"');
            return ParseOutput::empty();
        }
        'g' => {
            parser.prefix = PendingPrefix::G;
            pending_keys.push('g');
            return ParseOutput::empty();
        }
        'z' => {
            parser.prefix = PendingPrefix::Z;
            pending_keys.push('z');
            return ParseOutput::empty();
        }
        'f' => {
            parser.prefix = PendingPrefix::FindChar {
                forward: true,
                till: false,
            };
            pending_keys.push('f');
            return ParseOutput::empty();
        }
        'F' => {
            parser.prefix = PendingPrefix::FindChar {
                forward: false,
                till: false,
            };
            pending_keys.push('F');
            return ParseOutput::empty();
        }
        't' => {
            parser.prefix = PendingPrefix::FindChar {
                forward: true,
                till: true,
            };
            pending_keys.push('t');
            return ParseOutput::empty();
        }
        'T' => {
            parser.prefix = PendingPrefix::FindChar {
                forward: false,
                till: true,
            };
            pending_keys.push('T');
            return ParseOutput::empty();
        }
        'r' => {
            parser.prefix = PendingPrefix::ReplaceChar;
            pending_keys.push('r');
            return ParseOutput::empty();
        }
        'm' => {
            parser.prefix = PendingPrefix::SetMark;
            pending_keys.push('m');
            return ParseOutput::empty();
        }
        '\'' => {
            parser.prefix = PendingPrefix::JumpMark { linewise: true };
            pending_keys.push('\'');
            return ParseOutput::empty();
        }
        '`' => {
            parser.prefix = PendingPrefix::JumpMark { linewise: false };
            pending_keys.push('`');
            return ParseOutput::empty();
        }
        _ => {}
    }

    // Operators entering OperatorPending mode.
    let operator = match ch {
        'd' => Some(Operator::Delete),
        'c' => Some(Operator::Change),
        'y' => Some(Operator::Yank),
        '>' => Some(Operator::Indent),
        '<' => Some(Operator::Dedent),
        _ => None,
    };
    if let Some(op) = operator {
        parser.operator = Some(op);
        pending_keys.push(ch);
        *mode = Mode::OperatorPending(op);
        return ParseOutput::empty();
    }

    // Single-key motions (including `G`).
    if ch == 'G' {
        clear_pending(pending_keys, parser);
        let motion = match explicit_count {
            Some(line) => Motion::GotoLine(line),
            None => Motion::DocEnd,
        };
        return ParseOutput::single(Action::Move { motion, count: 1 });
    }
    if let Some(motion) = parse_direct_motion(key) {
        clear_pending(pending_keys, parser);
        return ParseOutput::single(Action::Move { motion, count });
    }

    // Remaining single-key Normal actions.
    clear_pending(pending_keys, parser);
    match ch {
        'D' => ParseOutput::single(Action::Operate {
            operator: Operator::Delete,
            target: OperatorTarget::ToLineEnd,
            count,
            register,
        }),
        'C' => {
            *mode = Mode::Insert;
            ParseOutput::single(Action::Operate {
                operator: Operator::Change,
                target: OperatorTarget::ToLineEnd,
                count,
                register,
            })
        }
        'Y' => ParseOutput::single(Action::Operate {
            operator: Operator::Yank,
            target: OperatorTarget::ToLineEnd,
            count,
            register,
        }),
        'x' => ParseOutput::single(Action::DeleteChar {
            before: false,
            count,
            register,
        }),
        'X' => ParseOutput::single(Action::DeleteChar {
            before: true,
            count,
            register,
        }),
        '~' => ParseOutput::single(Action::ToggleCaseChar { count }),
        'p' => ParseOutput::single(Action::Put {
            before: false,
            count,
            register,
        }),
        'P' => ParseOutput::single(Action::Put {
            before: true,
            count,
            register,
        }),
        'J' => ParseOutput::single(Action::JoinLines { count }),
        'i' => {
            *mode = Mode::Insert;
            ParseOutput::single(Action::EnterInsert {
                entry: InsertEntry::Before,
                count,
                register,
            })
        }
        'a' => {
            *mode = Mode::Insert;
            ParseOutput::single(Action::EnterInsert {
                entry: InsertEntry::After,
                count,
                register,
            })
        }
        'I' => {
            *mode = Mode::Insert;
            ParseOutput::single(Action::EnterInsert {
                entry: InsertEntry::LineStart,
                count,
                register,
            })
        }
        'A' => {
            *mode = Mode::Insert;
            ParseOutput::single(Action::EnterInsert {
                entry: InsertEntry::LineEnd,
                count,
                register,
            })
        }
        'o' => {
            *mode = Mode::Insert;
            ParseOutput::single(Action::EnterInsert {
                entry: InsertEntry::OpenBelow,
                count,
                register,
            })
        }
        'O' => {
            *mode = Mode::Insert;
            ParseOutput::single(Action::EnterInsert {
                entry: InsertEntry::OpenAbove,
                count,
                register,
            })
        }
        's' => {
            *mode = Mode::Insert;
            ParseOutput::single(Action::EnterInsert {
                entry: InsertEntry::SubstituteChar,
                count,
                register,
            })
        }
        'S' => {
            *mode = Mode::Insert;
            ParseOutput::single(Action::EnterInsert {
                entry: InsertEntry::SubstituteLine,
                count,
                register,
            })
        }
        'R' => {
            *mode = Mode::Replace;
            ParseOutput::single(Action::EnterReplace)
        }
        'v' => {
            *mode = Mode::Visual(VisualKind::Char);
            ParseOutput::single(Action::EnterVisual(VisualKind::Char))
        }
        'V' => {
            *mode = Mode::Visual(VisualKind::Line);
            ParseOutput::single(Action::EnterVisual(VisualKind::Line))
        }
        'u' => ParseOutput::single(Action::Undo { count }),
        '.' => ParseOutput::single(Action::DotRepeat {
            count: explicit_count,
        }),
        ':' => {
            *mode = Mode::CommandLine(CommandLineKind::Ex);
            ParseOutput::single(Action::CommandLine(CommandLineEvent::Open(
                CommandLineKind::Ex,
            )))
        }
        '/' => {
            *mode = Mode::CommandLine(CommandLineKind::SearchForward);
            ParseOutput::single(Action::CommandLine(CommandLineEvent::Open(
                CommandLineKind::SearchForward,
            )))
        }
        '?' => {
            *mode = Mode::CommandLine(CommandLineKind::SearchBackward);
            ParseOutput::single(Action::CommandLine(CommandLineEvent::Open(
                CommandLineKind::SearchBackward,
            )))
        }
        'n' => ParseOutput::single(Action::Search(SearchRequest::Repeat {
            reverse: false,
            count,
        })),
        'N' => ParseOutput::single(Action::Search(SearchRequest::Repeat {
            reverse: true,
            count,
        })),
        '*' => ParseOutput::single(Action::Search(SearchRequest::WordUnderCursor {
            forward: true,
        })),
        '#' => ParseOutput::single(Action::Search(SearchRequest::WordUnderCursor {
            forward: false,
        })),
        _ => ParseOutput::empty(),
    }
}

fn feed_normal_prefix(
    mode: &mut Mode,
    pending_keys: &mut String,
    parser: &mut ParserState,
    key: KeyEvent,
) -> ParseOutput {
    let prefix = parser.prefix;
    let explicit_count = parser.count1;
    let count = explicit_count.unwrap_or(1).max(1);

    match prefix {
        PendingPrefix::Register => {
            if let Some(ch) = plain_char(key) {
                if let Some(reg) = Register::from_char(ch) {
                    parser.register = Some(reg);
                    parser.prefix = PendingPrefix::None;
                    pending_keys.push(ch);
                    return ParseOutput::empty();
                }
            }
            clear_pending(pending_keys, parser);
            ParseOutput::empty()
        }
        PendingPrefix::G => {
            let Some(ch) = plain_char(key) else {
                clear_pending(pending_keys, parser);
                return ParseOutput::empty();
            };
            match ch {
                'g' => {
                    clear_pending(pending_keys, parser);
                    let motion = match explicit_count {
                        Some(line) => Motion::GotoLine(line),
                        None => Motion::DocStart,
                    };
                    ParseOutput::single(Action::Move { motion, count: 1 })
                }
                'U' => {
                    parser.prefix = PendingPrefix::None;
                    parser.operator = Some(Operator::Uppercase);
                    pending_keys.push('U');
                    *mode = Mode::OperatorPending(Operator::Uppercase);
                    ParseOutput::empty()
                }
                'u' => {
                    parser.prefix = PendingPrefix::None;
                    parser.operator = Some(Operator::Lowercase);
                    pending_keys.push('u');
                    *mode = Mode::OperatorPending(Operator::Lowercase);
                    ParseOutput::empty()
                }
                '~' => {
                    parser.prefix = PendingPrefix::None;
                    parser.operator = Some(Operator::ToggleCase);
                    pending_keys.push('~');
                    *mode = Mode::OperatorPending(Operator::ToggleCase);
                    ParseOutput::empty()
                }
                _ => {
                    clear_pending(pending_keys, parser);
                    ParseOutput::empty()
                }
            }
        }
        PendingPrefix::Z => {
            let action = match plain_char(key) {
                Some('z') => Some(Action::Scroll(ScrollAction::CenterCursor)),
                Some('t') => Some(Action::Scroll(ScrollAction::CursorTop)),
                Some('b') => Some(Action::Scroll(ScrollAction::CursorBottom)),
                _ => None,
            };
            clear_pending(pending_keys, parser);
            action.map_or_else(ParseOutput::empty, ParseOutput::single)
        }
        PendingPrefix::CtrlW => {
            let win_action = match key.code {
                KeyCode::Left => Some(WindowAction::FocusLeft),
                KeyCode::Down => Some(WindowAction::FocusDown),
                KeyCode::Up => Some(WindowAction::FocusUp),
                KeyCode::Right => Some(WindowAction::FocusRight),
                _ => match plain_char(key).or_else(|| ctrl_char(key)) {
                    Some('h') => Some(WindowAction::FocusLeft),
                    Some('j') => Some(WindowAction::FocusDown),
                    Some('k') => Some(WindowAction::FocusUp),
                    Some('l') => Some(WindowAction::FocusRight),
                    Some('w') => Some(WindowAction::FocusNext),
                    Some('q') => Some(WindowAction::Close),
                    Some('s') => Some(WindowAction::SplitHorizontal),
                    Some('v') => Some(WindowAction::SplitVertical),
                    _ => None,
                },
            };
            clear_pending(pending_keys, parser);
            win_action.map_or_else(ParseOutput::empty, |a| {
                ParseOutput::single(Action::Window(a))
            })
        }
        PendingPrefix::FindChar { forward, till } => {
            let ch = plain_char(key);
            clear_pending(pending_keys, parser);
            ch.map_or_else(ParseOutput::empty, |ch| {
                ParseOutput::single(Action::Move {
                    motion: Motion::FindChar { ch, forward, till },
                    count,
                })
            })
        }
        PendingPrefix::ReplaceChar => {
            let ch = match key.code {
                KeyCode::Enter => Some('\n'),
                KeyCode::Tab => Some('\t'),
                _ => plain_char(key),
            };
            clear_pending(pending_keys, parser);
            ch.map_or_else(ParseOutput::empty, |ch| {
                ParseOutput::single(Action::ReplaceChar {
                    ch,
                    count,
                    advance_cursor: false,
                })
            })
        }
        PendingPrefix::SetMark => {
            let ch = plain_char(key).filter(char::is_ascii_lowercase);
            clear_pending(pending_keys, parser);
            ch.map_or_else(ParseOutput::empty, |name| {
                ParseOutput::single(Action::SetMark(name))
            })
        }
        PendingPrefix::JumpMark { linewise } => {
            let ch = plain_char(key).filter(char::is_ascii_lowercase);
            clear_pending(pending_keys, parser);
            ch.map_or_else(ParseOutput::empty, |name| {
                ParseOutput::single(Action::JumpMark { name, linewise })
            })
        }
        PendingPrefix::None | PendingPrefix::TextObject(_) => {
            clear_pending(pending_keys, parser);
            ParseOutput::empty()
        }
    }
}

fn finish_operator(
    mode: &mut Mode,
    pending_keys: &mut String,
    parser: &mut ParserState,
    operator: Operator,
    target: OperatorTarget,
    count: usize,
) -> ParseOutput {
    let register = parser.register_or_default();
    clear_pending(pending_keys, parser);
    *mode = if operator == Operator::Change {
        Mode::Insert
    } else {
        Mode::Normal
    };
    ParseOutput::single(Action::Operate {
        operator,
        target,
        count,
        register,
    })
}

fn feed_operator_pending(
    mode: &mut Mode,
    pending_keys: &mut String,
    parser: &mut ParserState,
    op: Operator,
    key: KeyEvent,
) -> ParseOutput {
    if is_escape(key) {
        clear_pending(pending_keys, parser);
        *mode = Mode::Normal;
        return ParseOutput::single(Action::ExitToNormal);
    }

    let eff_count = parser.effective_count();
    let has_count = parser.has_explicit_count();

    match parser.prefix {
        PendingPrefix::TextObject(scope) => {
            if let Some(object) = plain_char(key).and_then(parse_text_object_char) {
                return finish_operator(
                    mode,
                    pending_keys,
                    parser,
                    op,
                    OperatorTarget::TextObject { scope, object },
                    eff_count,
                );
            }
            clear_pending(pending_keys, parser);
            *mode = Mode::Normal;
            return ParseOutput::empty();
        }
        PendingPrefix::FindChar { forward, till } => {
            if let Some(ch) = plain_char(key) {
                return finish_operator(
                    mode,
                    pending_keys,
                    parser,
                    op,
                    OperatorTarget::Motion(Motion::FindChar { ch, forward, till }),
                    eff_count,
                );
            }
            clear_pending(pending_keys, parser);
            *mode = Mode::Normal;
            return ParseOutput::empty();
        }
        PendingPrefix::G => match plain_char(key) {
            Some('g') => {
                let motion = if has_count {
                    Motion::GotoLine(eff_count)
                } else {
                    Motion::DocStart
                };
                return finish_operator(
                    mode,
                    pending_keys,
                    parser,
                    op,
                    OperatorTarget::Motion(motion),
                    1,
                );
            }
            Some('U') if op == Operator::Uppercase => {
                return finish_operator(
                    mode,
                    pending_keys,
                    parser,
                    op,
                    OperatorTarget::Lines,
                    eff_count,
                );
            }
            Some('u') if op == Operator::Lowercase => {
                return finish_operator(
                    mode,
                    pending_keys,
                    parser,
                    op,
                    OperatorTarget::Lines,
                    eff_count,
                );
            }
            Some('~') if op == Operator::ToggleCase => {
                return finish_operator(
                    mode,
                    pending_keys,
                    parser,
                    op,
                    OperatorTarget::Lines,
                    eff_count,
                );
            }
            _ => {
                clear_pending(pending_keys, parser);
                *mode = Mode::Normal;
                return ParseOutput::empty();
            }
        },
        PendingPrefix::None => {}
        _ => {
            clear_pending(pending_keys, parser);
            *mode = Mode::Normal;
            return ParseOutput::empty();
        }
    }

    // Arrow / Home / End motions in OperatorPending.
    if matches!(
        key.code,
        KeyCode::Left | KeyCode::Down | KeyCode::Up | KeyCode::Right | KeyCode::Home | KeyCode::End
    ) {
        if let Some(motion) = parse_direct_motion(key) {
            return finish_operator(
                mode,
                pending_keys,
                parser,
                op,
                OperatorTarget::Motion(motion),
                eff_count,
            );
        }
    }

    let Some(ch) = plain_char(key) else {
        clear_pending(pending_keys, parser);
        *mode = Mode::Normal;
        return ParseOutput::empty();
    };

    // Second count (`count2`) accumulation.
    if ch.is_ascii_digit() {
        let digit = usize::from(ch as u8 - b'0');
        if ch == '0' && parser.count2.is_none() {
            return finish_operator(
                mode,
                pending_keys,
                parser,
                op,
                OperatorTarget::Motion(Motion::LineStart),
                1,
            );
        }
        push_digit(&mut parser.count2, digit);
        pending_keys.push(ch);
        return ParseOutput::empty();
    }

    // Doubled operator operates on `count` whole lines (`dd`, `cc`, `yy`, `>>`, `<<`, `gUU`, `guu`, `g~~`).
    let is_doubled = matches!(
        (op, ch),
        (Operator::Delete, 'd')
            | (Operator::Change, 'c')
            | (Operator::Yank, 'y')
            | (Operator::Indent, '>')
            | (Operator::Dedent, '<')
            | (Operator::Uppercase, 'U')
            | (Operator::Lowercase, 'u')
            | (Operator::ToggleCase, '~')
    );
    if is_doubled {
        return finish_operator(
            mode,
            pending_keys,
            parser,
            op,
            OperatorTarget::Lines,
            eff_count,
        );
    }

    // Sub-prefixes inside OperatorPending.
    match ch {
        'i' => {
            parser.prefix = PendingPrefix::TextObject(TextObjectScope::Inner);
            pending_keys.push('i');
            return ParseOutput::empty();
        }
        'a' => {
            parser.prefix = PendingPrefix::TextObject(TextObjectScope::Around);
            pending_keys.push('a');
            return ParseOutput::empty();
        }
        'g' => {
            parser.prefix = PendingPrefix::G;
            pending_keys.push('g');
            return ParseOutput::empty();
        }
        'f' => {
            parser.prefix = PendingPrefix::FindChar {
                forward: true,
                till: false,
            };
            pending_keys.push('f');
            return ParseOutput::empty();
        }
        'F' => {
            parser.prefix = PendingPrefix::FindChar {
                forward: false,
                till: false,
            };
            pending_keys.push('F');
            return ParseOutput::empty();
        }
        't' => {
            parser.prefix = PendingPrefix::FindChar {
                forward: true,
                till: true,
            };
            pending_keys.push('t');
            return ParseOutput::empty();
        }
        'T' => {
            parser.prefix = PendingPrefix::FindChar {
                forward: false,
                till: true,
            };
            pending_keys.push('T');
            return ParseOutput::empty();
        }
        'G' => {
            let motion = if has_count {
                Motion::GotoLine(eff_count)
            } else {
                Motion::DocEnd
            };
            return finish_operator(
                mode,
                pending_keys,
                parser,
                op,
                OperatorTarget::Motion(motion),
                1,
            );
        }
        _ => {}
    }

    if let Some(motion) = parse_direct_motion(key) {
        return finish_operator(
            mode,
            pending_keys,
            parser,
            op,
            OperatorTarget::Motion(motion),
            eff_count,
        );
    }

    // Invalid key cancels OperatorPending cleanly back to Normal.
    clear_pending(pending_keys, parser);
    *mode = Mode::Normal;
    ParseOutput::empty()
}

fn finish_visual_operator(
    mode: &mut Mode,
    pending_keys: &mut String,
    parser: &mut ParserState,
    visual_anchor: &mut Option<Position>,
    kind: VisualKind,
    operator: Operator,
    count: usize,
) -> ParseOutput {
    let register = parser.register_or_default();
    let captured_anchor = visual_anchor.take();
    clear_pending(pending_keys, parser);
    *mode = if operator == Operator::Change {
        Mode::Insert
    } else {
        Mode::Normal
    };
    ParseOutput {
        actions: vec![Action::Operate {
            operator,
            target: OperatorTarget::VisualSelection,
            count,
            register,
        }],
        pending_visual: Some((captured_anchor, kind)),
    }
}

fn feed_visual(
    mode: &mut Mode,
    pending_keys: &mut String,
    parser: &mut ParserState,
    visual_anchor: &mut Option<Position>,
    kind: VisualKind,
    key: KeyEvent,
) -> ParseOutput {
    if is_escape(key) {
        clear_pending(pending_keys, parser);
        *visual_anchor = None;
        *mode = Mode::Normal;
        return ParseOutput::single(Action::ExitToNormal);
    }

    let explicit_count = parser.count1;
    let count = explicit_count.unwrap_or(1).max(1);

    // Handle active prefix inside Visual mode.
    match parser.prefix {
        PendingPrefix::Register => {
            if let Some(ch) = plain_char(key) {
                if let Some(reg) = Register::from_char(ch) {
                    parser.register = Some(reg);
                    parser.prefix = PendingPrefix::None;
                    pending_keys.push(ch);
                    return ParseOutput::empty();
                }
            }
            clear_pending(pending_keys, parser);
            return ParseOutput::empty();
        }
        PendingPrefix::G => {
            let ch = plain_char(key);
            match ch {
                Some('g') => {
                    clear_pending(pending_keys, parser);
                    let motion = match explicit_count {
                        Some(line) => Motion::GotoLine(line),
                        None => Motion::DocStart,
                    };
                    return ParseOutput::single(Action::Move { motion, count: 1 });
                }
                Some('U') => {
                    return finish_visual_operator(
                        mode,
                        pending_keys,
                        parser,
                        visual_anchor,
                        kind,
                        Operator::Uppercase,
                        1,
                    );
                }
                Some('u') => {
                    return finish_visual_operator(
                        mode,
                        pending_keys,
                        parser,
                        visual_anchor,
                        kind,
                        Operator::Lowercase,
                        1,
                    );
                }
                Some('~') => {
                    return finish_visual_operator(
                        mode,
                        pending_keys,
                        parser,
                        visual_anchor,
                        kind,
                        Operator::ToggleCase,
                        1,
                    );
                }
                _ => {
                    clear_pending(pending_keys, parser);
                    return ParseOutput::empty();
                }
            }
        }
        PendingPrefix::Z => {
            let action = match plain_char(key) {
                Some('z') => Some(Action::Scroll(ScrollAction::CenterCursor)),
                Some('t') => Some(Action::Scroll(ScrollAction::CursorTop)),
                Some('b') => Some(Action::Scroll(ScrollAction::CursorBottom)),
                _ => None,
            };
            clear_pending(pending_keys, parser);
            return action.map_or_else(ParseOutput::empty, ParseOutput::single);
        }
        PendingPrefix::FindChar { forward, till } => {
            let ch = plain_char(key);
            clear_pending(pending_keys, parser);
            return ch.map_or_else(ParseOutput::empty, |ch| {
                ParseOutput::single(Action::Move {
                    motion: Motion::FindChar { ch, forward, till },
                    count,
                })
            });
        }
        PendingPrefix::ReplaceChar => {
            let ch = match key.code {
                KeyCode::Enter => Some('\n'),
                KeyCode::Tab => Some('\t'),
                _ => plain_char(key),
            };
            let captured_anchor = visual_anchor.take();
            clear_pending(pending_keys, parser);
            *mode = Mode::Normal;
            return ch.map_or_else(ParseOutput::empty, |ch| ParseOutput {
                actions: vec![Action::ReplaceChar {
                    ch,
                    count: 1,
                    advance_cursor: false,
                }],
                pending_visual: Some((captured_anchor, kind)),
            });
        }
        PendingPrefix::JumpMark { linewise } => {
            let ch = plain_char(key).filter(char::is_ascii_lowercase);
            clear_pending(pending_keys, parser);
            return ch.map_or_else(ParseOutput::empty, |name| {
                ParseOutput::single(Action::JumpMark { name, linewise })
            });
        }
        PendingPrefix::None => {}
        _ => {
            clear_pending(pending_keys, parser);
            return ParseOutput::empty();
        }
    }

    // Control keys in Visual mode.
    if let Some(c) = ctrl_char(key) {
        clear_pending(pending_keys, parser);
        return match c {
            'v' => {
                if kind == VisualKind::Block {
                    *visual_anchor = None;
                    *mode = Mode::Normal;
                    ParseOutput::single(Action::ExitToNormal)
                } else {
                    *mode = Mode::Visual(VisualKind::Block);
                    ParseOutput::single(Action::EnterVisual(VisualKind::Block))
                }
            }
            'd' => ParseOutput::single(Action::Scroll(ScrollAction::HalfPageDown)),
            'u' => ParseOutput::single(Action::Scroll(ScrollAction::HalfPageUp)),
            'f' => ParseOutput::single(Action::Scroll(ScrollAction::PageDown)),
            'b' => ParseOutput::single(Action::Scroll(ScrollAction::PageUp)),
            _ => ParseOutput::empty(),
        };
    }

    match key.code {
        KeyCode::Delete => {
            return finish_visual_operator(
                mode,
                pending_keys,
                parser,
                visual_anchor,
                kind,
                Operator::Delete,
                1,
            );
        }
        KeyCode::Backspace => {
            clear_pending(pending_keys, parser);
            return ParseOutput::single(Action::Move {
                motion: Motion::Left,
                count,
            });
        }
        KeyCode::PageDown => {
            clear_pending(pending_keys, parser);
            return ParseOutput::single(Action::Scroll(ScrollAction::PageDown));
        }
        KeyCode::PageUp => {
            clear_pending(pending_keys, parser);
            return ParseOutput::single(Action::Scroll(ScrollAction::PageUp));
        }
        KeyCode::Left
        | KeyCode::Down
        | KeyCode::Up
        | KeyCode::Right
        | KeyCode::Home
        | KeyCode::End => {
            if let Some(motion) = parse_direct_motion(key) {
                clear_pending(pending_keys, parser);
                return ParseOutput::single(Action::Move { motion, count });
            }
        }
        _ => {}
    }

    let Some(ch) = plain_char(key) else {
        clear_pending(pending_keys, parser);
        return ParseOutput::empty();
    };

    // Count accumulation in Visual mode.
    if ch.is_ascii_digit() {
        let digit = usize::from(ch as u8 - b'0');
        if ch == '0' && parser.count1.is_none() {
            clear_pending(pending_keys, parser);
            return ParseOutput::single(Action::Move {
                motion: Motion::LineStart,
                count: 1,
            });
        }
        push_digit(&mut parser.count1, digit);
        pending_keys.push(ch);
        return ParseOutput::empty();
    }

    // Visual prefixes.
    match ch {
        '"' => {
            parser.prefix = PendingPrefix::Register;
            pending_keys.push('"');
            return ParseOutput::empty();
        }
        'g' => {
            parser.prefix = PendingPrefix::G;
            pending_keys.push('g');
            return ParseOutput::empty();
        }
        'z' => {
            parser.prefix = PendingPrefix::Z;
            pending_keys.push('z');
            return ParseOutput::empty();
        }
        'f' => {
            parser.prefix = PendingPrefix::FindChar {
                forward: true,
                till: false,
            };
            pending_keys.push('f');
            return ParseOutput::empty();
        }
        'F' => {
            parser.prefix = PendingPrefix::FindChar {
                forward: false,
                till: false,
            };
            pending_keys.push('F');
            return ParseOutput::empty();
        }
        't' => {
            parser.prefix = PendingPrefix::FindChar {
                forward: true,
                till: true,
            };
            pending_keys.push('t');
            return ParseOutput::empty();
        }
        'T' => {
            parser.prefix = PendingPrefix::FindChar {
                forward: false,
                till: true,
            };
            pending_keys.push('T');
            return ParseOutput::empty();
        }
        'r' => {
            parser.prefix = PendingPrefix::ReplaceChar;
            pending_keys.push('r');
            return ParseOutput::empty();
        }
        '\'' => {
            parser.prefix = PendingPrefix::JumpMark { linewise: true };
            pending_keys.push('\'');
            return ParseOutput::empty();
        }
        '`' => {
            parser.prefix = PendingPrefix::JumpMark { linewise: false };
            pending_keys.push('`');
            return ParseOutput::empty();
        }
        _ => {}
    }

    // Visual mode operators.
    match ch {
        'd' | 'x' => {
            return finish_visual_operator(
                mode,
                pending_keys,
                parser,
                visual_anchor,
                kind,
                Operator::Delete,
                1,
            );
        }
        'c' | 's' => {
            return finish_visual_operator(
                mode,
                pending_keys,
                parser,
                visual_anchor,
                kind,
                Operator::Change,
                1,
            );
        }
        'y' => {
            return finish_visual_operator(
                mode,
                pending_keys,
                parser,
                visual_anchor,
                kind,
                Operator::Yank,
                1,
            );
        }
        '>' => {
            return finish_visual_operator(
                mode,
                pending_keys,
                parser,
                visual_anchor,
                kind,
                Operator::Indent,
                count,
            );
        }
        '<' => {
            return finish_visual_operator(
                mode,
                pending_keys,
                parser,
                visual_anchor,
                kind,
                Operator::Dedent,
                count,
            );
        }
        '~' => {
            return finish_visual_operator(
                mode,
                pending_keys,
                parser,
                visual_anchor,
                kind,
                Operator::ToggleCase,
                1,
            );
        }
        'U' => {
            return finish_visual_operator(
                mode,
                pending_keys,
                parser,
                visual_anchor,
                kind,
                Operator::Uppercase,
                1,
            );
        }
        'u' => {
            return finish_visual_operator(
                mode,
                pending_keys,
                parser,
                visual_anchor,
                kind,
                Operator::Lowercase,
                1,
            );
        }
        'p' | 'P' => {
            let register = parser.register_or_default();
            let captured_anchor = visual_anchor.take();
            clear_pending(pending_keys, parser);
            *mode = Mode::Normal;
            return ParseOutput {
                actions: vec![Action::Put {
                    before: ch == 'P',
                    count,
                    register,
                }],
                pending_visual: Some((captured_anchor, kind)),
            };
        }
        'J' => {
            let captured_anchor = visual_anchor.take();
            clear_pending(pending_keys, parser);
            *mode = Mode::Normal;
            return ParseOutput {
                actions: vec![Action::JoinLines { count: 1 }],
                pending_visual: Some((captured_anchor, kind)),
            };
        }
        'o' => {
            clear_pending(pending_keys, parser);
            return ParseOutput::single(Action::SwapVisualEnds);
        }
        'v' => {
            clear_pending(pending_keys, parser);
            if kind == VisualKind::Char {
                *visual_anchor = None;
                *mode = Mode::Normal;
                return ParseOutput::single(Action::ExitToNormal);
            }
            *mode = Mode::Visual(VisualKind::Char);
            return ParseOutput::single(Action::EnterVisual(VisualKind::Char));
        }
        'V' => {
            clear_pending(pending_keys, parser);
            if kind == VisualKind::Line {
                *visual_anchor = None;
                *mode = Mode::Normal;
                return ParseOutput::single(Action::ExitToNormal);
            }
            *mode = Mode::Visual(VisualKind::Line);
            return ParseOutput::single(Action::EnterVisual(VisualKind::Line));
        }
        'G' => {
            clear_pending(pending_keys, parser);
            let motion = match explicit_count {
                Some(line) => Motion::GotoLine(line),
                None => Motion::DocEnd,
            };
            return ParseOutput::single(Action::Move { motion, count: 1 });
        }
        'n' => {
            clear_pending(pending_keys, parser);
            return ParseOutput::single(Action::Search(SearchRequest::Repeat {
                reverse: false,
                count,
            }));
        }
        'N' => {
            clear_pending(pending_keys, parser);
            return ParseOutput::single(Action::Search(SearchRequest::Repeat {
                reverse: true,
                count,
            }));
        }
        _ => {}
    }

    if let Some(motion) = parse_direct_motion(key) {
        clear_pending(pending_keys, parser);
        return ParseOutput::single(Action::Move { motion, count });
    }

    clear_pending(pending_keys, parser);
    ParseOutput::empty()
}

fn feed_insert(
    mode: &mut Mode,
    pending_keys: &mut String,
    parser: &mut ParserState,
    key: KeyEvent,
) -> ParseOutput {
    if is_escape(key) {
        clear_pending(pending_keys, parser);
        *mode = Mode::Normal;
        return ParseOutput::single(Action::ExitToNormal);
    }

    match key.code {
        KeyCode::Enter => ParseOutput::single(Action::InsertNewline),
        KeyCode::Tab => ParseOutput::single(Action::InsertTab),
        KeyCode::Backspace => ParseOutput::single(Action::InsertBackspace),
        KeyCode::Delete => ParseOutput::single(Action::InsertDeleteForward),
        KeyCode::Left => ParseOutput::single(Action::Move {
            motion: Motion::Left,
            count: 1,
        }),
        KeyCode::Right => ParseOutput::single(Action::Move {
            motion: Motion::Right,
            count: 1,
        }),
        KeyCode::Up => ParseOutput::single(Action::Move {
            motion: Motion::Up,
            count: 1,
        }),
        KeyCode::Down => ParseOutput::single(Action::Move {
            motion: Motion::Down,
            count: 1,
        }),
        KeyCode::Home => ParseOutput::single(Action::Move {
            motion: Motion::LineStart,
            count: 1,
        }),
        KeyCode::End => ParseOutput::single(Action::Move {
            motion: Motion::LineEnd,
            count: 1,
        }),
        KeyCode::Char(ch) if !key.modifiers.ctrl && !key.modifiers.alt => {
            ParseOutput::single(Action::InsertChar(ch))
        }
        _ => ParseOutput::empty(),
    }
}

fn feed_replace(
    mode: &mut Mode,
    pending_keys: &mut String,
    parser: &mut ParserState,
    key: KeyEvent,
) -> ParseOutput {
    if is_escape(key) {
        clear_pending(pending_keys, parser);
        *mode = Mode::Normal;
        return ParseOutput::single(Action::ExitToNormal);
    }

    match key.code {
        KeyCode::Enter => ParseOutput::single(Action::InsertNewline),
        KeyCode::Tab => ParseOutput::single(Action::InsertTab),
        KeyCode::Backspace => ParseOutput::single(Action::InsertBackspace),
        KeyCode::Delete => ParseOutput::single(Action::InsertDeleteForward),
        KeyCode::Left => ParseOutput::single(Action::Move {
            motion: Motion::Left,
            count: 1,
        }),
        KeyCode::Right => ParseOutput::single(Action::Move {
            motion: Motion::Right,
            count: 1,
        }),
        KeyCode::Up => ParseOutput::single(Action::Move {
            motion: Motion::Up,
            count: 1,
        }),
        KeyCode::Down => ParseOutput::single(Action::Move {
            motion: Motion::Down,
            count: 1,
        }),
        KeyCode::Home => ParseOutput::single(Action::Move {
            motion: Motion::LineStart,
            count: 1,
        }),
        KeyCode::End => ParseOutput::single(Action::Move {
            motion: Motion::LineEnd,
            count: 1,
        }),
        KeyCode::Char(ch) if !key.modifiers.ctrl && !key.modifiers.alt => {
            ParseOutput::single(Action::ReplaceChar {
                ch,
                count: 1,
                advance_cursor: true,
            })
        }
        _ => ParseOutput::empty(),
    }
}

fn feed_cmdline(
    mode: &mut Mode,
    pending_keys: &mut String,
    parser: &mut ParserState,
    key: KeyEvent,
) -> ParseOutput {
    if is_escape(key) {
        clear_pending(pending_keys, parser);
        *mode = Mode::Normal;
        return ParseOutput::single(Action::CommandLine(CommandLineEvent::Cancel));
    }

    match key.code {
        KeyCode::Enter => {
            clear_pending(pending_keys, parser);
            *mode = Mode::Normal;
            ParseOutput::single(Action::CommandLine(CommandLineEvent::Submit))
        }
        KeyCode::Backspace => ParseOutput::single(Action::CommandLine(CommandLineEvent::Backspace)),
        KeyCode::Up => ParseOutput::single(Action::CommandLine(CommandLineEvent::HistoryPrev)),
        KeyCode::Down => ParseOutput::single(Action::CommandLine(CommandLineEvent::HistoryNext)),
        KeyCode::Char(ch) if !key.modifiers.ctrl && !key.modifiers.alt => {
            ParseOutput::single(Action::CommandLine(CommandLineEvent::PushChar(ch)))
        }
        _ => ParseOutput::empty(),
    }
}

#[cfg(test)]
mod tests {
    use crate::engine::ModalEngine;
    use crate::key::KeyEvent;
    use crate::mode::{CommandLineKind, Mode, VisualKind};
    use crate::register::Register;
    use crate::{
        Action, CommandLineEvent, InsertEntry, Motion, Operator, OperatorTarget, ScrollAction,
        SearchRequest, TextObject, TextObjectScope, WindowAction,
    };

    fn feed_seq(engine: &mut ModalEngine, seq: &str) -> Vec<Action> {
        let mut out = Vec::new();
        for ev in KeyEvent::parse_sequence(seq).expect("valid sequence") {
            out.extend(engine.feed_key(ev));
        }
        out
    }

    #[test]
    fn grammar_count_multiplication_and_pending_keys() {
        let mut engine = ModalEngine::new();
        assert!(engine.feed_key(KeyEvent::char('2')).is_empty());
        assert_eq!(engine.pending_keys(), "2");
        assert!(engine.feed_key(KeyEvent::char('d')).is_empty());
        assert_eq!(engine.mode(), Mode::OperatorPending(Operator::Delete));
        assert_eq!(engine.pending_keys(), "2d");
        assert!(engine.feed_key(KeyEvent::char('3')).is_empty());
        assert_eq!(engine.pending_keys(), "2d3");

        let actions = engine.feed_key(KeyEvent::char('w'));
        assert_eq!(engine.mode(), Mode::Normal);
        assert_eq!(engine.pending_keys(), "");
        assert_eq!(
            actions,
            vec![Action::Operate {
                operator: Operator::Delete,
                target: OperatorTarget::Motion(Motion::WordForward),
                count: 6,
                register: Register::Unnamed,
            }]
        );
    }

    #[test]
    fn grammar_register_prefix_and_text_object() {
        let mut engine = ModalEngine::new();
        assert!(engine.feed_key(KeyEvent::char('"')).is_empty());
        assert_eq!(engine.pending_keys(), "\"");
        assert!(engine.feed_key(KeyEvent::char('a')).is_empty());
        assert_eq!(engine.pending_keys(), "\"a");
        assert!(engine.feed_key(KeyEvent::char('y')).is_empty());
        assert_eq!(engine.pending_keys(), "\"ay");
        assert!(engine.feed_key(KeyEvent::char('i')).is_empty());
        assert_eq!(engine.pending_keys(), "\"ayi");

        let actions = engine.feed_key(KeyEvent::char('w'));
        assert_eq!(engine.pending_keys(), "");
        assert_eq!(
            actions,
            vec![Action::Operate {
                operator: Operator::Yank,
                target: OperatorTarget::TextObject {
                    scope: TextObjectScope::Inner,
                    object: TextObject::Word,
                },
                count: 1,
                register: Register::Named('a'),
            }]
        );
    }

    #[test]
    fn grammar_case_operators_and_doubled_lines() {
        let mut engine = ModalEngine::new();
        assert_eq!(
            feed_seq(&mut engine, "gUiw"),
            vec![Action::Operate {
                operator: Operator::Uppercase,
                target: OperatorTarget::TextObject {
                    scope: TextObjectScope::Inner,
                    object: TextObject::Word,
                },
                count: 1,
                register: Register::Unnamed,
            }]
        );
        assert_eq!(
            feed_seq(&mut engine, "2gUU"),
            vec![Action::Operate {
                operator: Operator::Uppercase,
                target: OperatorTarget::Lines,
                count: 2,
                register: Register::Unnamed,
            }]
        );
        assert_eq!(
            feed_seq(&mut engine, "gu$"),
            vec![Action::Operate {
                operator: Operator::Lowercase,
                target: OperatorTarget::Motion(Motion::LineEnd),
                count: 1,
                register: Register::Unnamed,
            }]
        );
        assert_eq!(
            feed_seq(&mut engine, "g~~"),
            vec![Action::Operate {
                operator: Operator::ToggleCase,
                target: OperatorTarget::Lines,
                count: 1,
                register: Register::Unnamed,
            }]
        );
        assert_eq!(
            feed_seq(&mut engine, "3dd"),
            vec![Action::Operate {
                operator: Operator::Delete,
                target: OperatorTarget::Lines,
                count: 3,
                register: Register::Unnamed,
            }]
        );
    }

    #[test]
    fn grammar_insert_replace_visual_and_cmdline_transitions() {
        let mut engine = ModalEngine::new();

        // Insert mode with Ctrl-[ exit.
        let actions = feed_seq(&mut engine, "iab<C-[>");
        assert_eq!(engine.mode(), Mode::Normal);
        assert_eq!(
            actions,
            vec![
                Action::EnterInsert {
                    entry: InsertEntry::Before,
                    count: 1,
                    register: Register::Unnamed,
                },
                Action::InsertChar('a'),
                Action::InsertChar('b'),
                Action::ExitToNormal,
            ]
        );

        // Replace mode.
        let actions = feed_seq(&mut engine, "Rx<Esc>");
        assert_eq!(engine.mode(), Mode::Normal);
        assert_eq!(
            actions,
            vec![
                Action::EnterReplace,
                Action::ReplaceChar {
                    ch: 'x',
                    count: 1,
                    advance_cursor: true,
                },
                Action::ExitToNormal,
            ]
        );

        // Visual mode switch + operator.
        let actions = feed_seq(&mut engine, "vVogU");
        assert_eq!(engine.mode(), Mode::Normal);
        assert_eq!(
            actions,
            vec![
                Action::EnterVisual(VisualKind::Char),
                Action::EnterVisual(VisualKind::Line),
                Action::SwapVisualEnds,
                Action::Operate {
                    operator: Operator::Uppercase,
                    target: OperatorTarget::VisualSelection,
                    count: 1,
                    register: Register::Unnamed,
                },
            ]
        );

        // Command-line Ex and Search prompts.
        let actions = feed_seq(&mut engine, ":wq<CR>");
        assert_eq!(engine.mode(), Mode::Normal);
        assert_eq!(
            actions,
            vec![
                Action::CommandLine(CommandLineEvent::Open(CommandLineKind::Ex)),
                Action::CommandLine(CommandLineEvent::PushChar('w')),
                Action::CommandLine(CommandLineEvent::PushChar('q')),
                Action::CommandLine(CommandLineEvent::Submit),
            ]
        );

        let actions = feed_seq(&mut engine, "/foo<Esc>");
        assert_eq!(engine.mode(), Mode::Normal);
        assert_eq!(
            actions,
            vec![
                Action::CommandLine(CommandLineEvent::Open(CommandLineKind::SearchForward)),
                Action::CommandLine(CommandLineEvent::PushChar('f')),
                Action::CommandLine(CommandLineEvent::PushChar('o')),
                Action::CommandLine(CommandLineEvent::PushChar('o')),
                Action::CommandLine(CommandLineEvent::Cancel),
            ]
        );
    }

    #[test]
    fn grammar_scrolling_windows_marks_and_search() {
        let mut engine = ModalEngine::new();
        assert_eq!(
            feed_seq(&mut engine, "<C-d><C-u><C-f><C-b>zzztzb"),
            vec![
                Action::Scroll(ScrollAction::HalfPageDown),
                Action::Scroll(ScrollAction::HalfPageUp),
                Action::Scroll(ScrollAction::PageDown),
                Action::Scroll(ScrollAction::PageUp),
                Action::Scroll(ScrollAction::CenterCursor),
                Action::Scroll(ScrollAction::CursorTop),
                Action::Scroll(ScrollAction::CursorBottom),
            ]
        );
        assert_eq!(
            feed_seq(
                &mut engine,
                "<C-w>h<C-w>j<C-w>k<C-w>l<C-w>w<C-w>q<C-w>s<C-w>v"
            ),
            vec![
                Action::Window(WindowAction::FocusLeft),
                Action::Window(WindowAction::FocusDown),
                Action::Window(WindowAction::FocusUp),
                Action::Window(WindowAction::FocusRight),
                Action::Window(WindowAction::FocusNext),
                Action::Window(WindowAction::Close),
                Action::Window(WindowAction::SplitHorizontal),
                Action::Window(WindowAction::SplitVertical),
            ]
        );
        assert_eq!(
            feed_seq(&mut engine, "ma'a`an2N*#"),
            vec![
                Action::SetMark('a'),
                Action::JumpMark {
                    name: 'a',
                    linewise: true,
                },
                Action::JumpMark {
                    name: 'a',
                    linewise: false,
                },
                Action::Search(SearchRequest::Repeat {
                    reverse: false,
                    count: 1,
                }),
                Action::Search(SearchRequest::Repeat {
                    reverse: true,
                    count: 2,
                }),
                Action::Search(SearchRequest::WordUnderCursor { forward: true }),
                Action::Search(SearchRequest::WordUnderCursor { forward: false }),
            ]
        );
    }

    #[test]
    fn grammar_goto_line_zero_and_dot_repeat_counts() {
        let mut engine = ModalEngine::new();
        assert_eq!(
            feed_seq(&mut engine, "010j5Ggg3gg.4."),
            vec![
                Action::Move {
                    motion: Motion::LineStart,
                    count: 1,
                },
                Action::Move {
                    motion: Motion::Down,
                    count: 10,
                },
                Action::Move {
                    motion: Motion::GotoLine(5),
                    count: 1,
                },
                Action::Move {
                    motion: Motion::DocStart,
                    count: 1,
                },
                Action::Move {
                    motion: Motion::GotoLine(3),
                    count: 1,
                },
                Action::DotRepeat { count: None },
                Action::DotRepeat { count: Some(4) },
            ]
        );
    }
}
