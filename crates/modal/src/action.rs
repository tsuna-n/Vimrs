//! Composable motions, operators, text objects, and high-level modal actions.

use vimrs_core::Position;

use crate::mode::{CommandLineKind, VisualKind};
use crate::register::Register;

/// Cursor motions supporting standalone movement and operator composition.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Motion {
    /// Move left one grapheme (`h`).
    Left,
    /// Move down one line (`j`).
    Down,
    /// Move up one line (`k`).
    Up,
    /// Move right one grapheme (`l`).
    Right,
    /// Start of next word (`w`).
    WordForward,
    /// Start of previous word (`b`).
    WordBackward,
    /// End of current/next word (`e`).
    WordEnd,
    /// Start of next whitespace-delimited WORD (`W`).
    BigWordForward,
    /// Start of previous whitespace-delimited WORD (`B`).
    BigWordBackward,
    /// End of current/next whitespace-delimited WORD (`E`).
    BigWordEnd,
    /// Column 0 of current line (`0`).
    LineStart,
    /// First non-blank grapheme of current line (`^`).
    FirstNonBlank,
    /// End of current line (`$`).
    LineEnd,
    /// First line of buffer, or `{count}gg` (`gg`).
    DocStart,
    /// Last line of buffer (`G`).
    DocEnd,
    /// Go to 1-based line number (`{count}G` or `{count}gg`).
    GotoLine(usize),
    /// Inline character search (`f`, `F`, `t`, `T`).
    FindChar {
        /// Target character to search for.
        ch: char,
        /// `true` for forward (`f`/`t`), `false` for backward (`F`/`T`).
        forward: bool,
        /// `true` to stop one grapheme before target (`t`/`T`), `false` to land on it (`f`/`F`).
        till: bool,
    },
    /// Repeat last `f`/`F`/`t`/`T` search (`;` forward, `,` reversed).
    RepeatFind {
        /// `true` for `,` (opposite direction), `false` for `;` (same direction).
        reverse: bool,
    },
    /// Jump to matching delimiter `()`, `[]`, `{}` (`%`).
    MatchingBracket,
    /// Move to previous blank-line paragraph boundary (`{`).
    ParagraphPrev,
    /// Move to next blank-line paragraph boundary (`}`).
    ParagraphNext,
    /// Move to top visible line of viewport (`H`).
    ScreenTop,
    /// Move to middle visible line of viewport (`M`).
    ScreenMiddle,
    /// Move to bottom visible line of viewport (`L`).
    ScreenBottom,
}

/// Composable modal operators.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Operator {
    /// Delete range into register (`d`).
    Delete,
    /// Delete range into register and enter Insert mode (`c`).
    Change,
    /// Copy range into register (`y`).
    Yank,
    /// Shift lines right by one indent level (`>`).
    Indent,
    /// Shift lines left by one indent level (`<`).
    Dedent,
    /// Transform range to uppercase (`gU`).
    Uppercase,
    /// Transform range to lowercase (`gu`).
    Lowercase,
    /// Toggle ASCII/Unicode case of range (`~` / `g~`).
    ToggleCase,
}

/// Whether a text object excludes (`i`) or includes (`a`) surrounding delimiters/whitespace.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TextObjectScope {
    /// Inner object (`i`).
    Inner,
    /// Around object (`a`).
    Around,
}

/// Composable text objects (`iw`, `aw`, `i"`, `a"`, `i(`, `a(`, `i{`, `a{`, `i[`, `a[`, `ip`, `ap`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TextObject {
    /// Word object (`w`).
    Word,
    /// Whitespace-delimited WORD object (`W`).
    BigWord,
    /// Double-quoted string (`"`).
    DoubleQuote,
    /// Single-quoted string (`'`).
    SingleQuote,
    /// Backtick-quoted string (`` ` ``).
    Backtick,
    /// Parenthesized region (`(` / `)` / `b`).
    Paren,
    /// Braced region (`{` / `}` / `B`).
    Brace,
    /// Bracketed region (`[` / `]`).
    Bracket,
    /// Paragraph (`p`).
    Paragraph,
}

/// Target region to which an [`Operator`] is applied.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum OperatorTarget {
    /// Span covered by moving with a [`Motion`].
    Motion(Motion),
    /// Span covered by a [`TextObject`] with its [`TextObjectScope`].
    TextObject {
        /// Inner or around scope.
        scope: TextObjectScope,
        /// Target text object kind.
        object: TextObject,
    },
    /// Current line (repeated `count` lines, e.g. `dd`, `cc`, `yy`, `>>`, `<<`).
    Lines,
    /// From cursor to end of current line (`D`, `C`, `Y`).
    ToLineEnd,
    /// Current active visual selection.
    VisualSelection,
}

/// Ways to enter Insert mode from Normal mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum InsertEntry {
    /// Insert before cursor (`i`).
    Before,
    /// Append after cursor (`a`).
    After,
    /// Insert before first non-blank on line (`I`).
    LineStart,
    /// Append at end of line (`A`).
    LineEnd,
    /// Open new line below and insert (`o`).
    OpenBelow,
    /// Open new line above and insert (`O`).
    OpenAbove,
    /// Substitute `count` characters under cursor (`s`).
    SubstituteChar,
    /// Substitute `count` whole lines (`S`).
    SubstituteLine,
}

/// Viewport scrolling actions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ScrollAction {
    /// Scroll down half a page (`Ctrl-d`).
    HalfPageDown,
    /// Scroll up half a page (`Ctrl-u`).
    HalfPageUp,
    /// Scroll down a full page (`Ctrl-f`).
    PageDown,
    /// Scroll up a full page (`Ctrl-b`).
    PageUp,
    /// Center cursor line vertically (`zz`).
    CenterCursor,
    /// Align cursor line to top of viewport (`zt`).
    CursorTop,
    /// Align cursor line to bottom of viewport (`zb`).
    CursorBottom,
}

/// Window navigation and lifecycle actions (`Ctrl-w ...`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WindowAction {
    /// Focus split to the left (`Ctrl-w h`).
    FocusLeft,
    /// Focus split below (`Ctrl-w j`).
    FocusDown,
    /// Focus split above (`Ctrl-w k`).
    FocusUp,
    /// Focus split to the right (`Ctrl-w l`).
    FocusRight,
    /// Cycle focus to the next window (`Ctrl-w w`).
    FocusNext,
    /// Close active window (`Ctrl-w q`).
    Close,
    /// Open horizontal split (`Ctrl-w s`).
    SplitHorizontal,
    /// Open vertical split (`Ctrl-w v`).
    SplitVertical,
}

/// Command-line editing events forwarded to the editor facade.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommandLineEvent {
    /// Opened command-line or search prompt.
    Open(CommandLineKind),
    /// Appended a character to the prompt.
    PushChar(char),
    /// Deleted character before prompt cursor.
    Backspace,
    /// Submitted the prompt (`<CR>`).
    Submit,
    /// Cancelled the prompt (`<Esc>` or `<C-[>`).
    Cancel,
    /// Recalled previous history entry (`Up`).
    HistoryPrev,
    /// Recalled next history entry (`Down`).
    HistoryNext,
}

/// Search actions triggered from Normal mode (`n`, `N`, `*`, `#`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SearchRequest {
    /// Jump to next/previous match of active pattern (`n` / `N`).
    Repeat {
        /// `true` for `N` (reverse direction), `false` for `n`.
        reverse: bool,
        /// Repeat count.
        count: usize,
    },
    /// Search for word under cursor (`*` forward, `#` backward).
    WordUnderCursor {
        /// `true` for `*`, `false` for `#`.
        forward: bool,
    },
}

/// Viewport geometry needed by motions (`H`/`M`/`L`) and tab expansion.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ViewportContext {
    /// 0-based first visible buffer line in the active window.
    pub top_line: usize,
    /// Number of visible text rows in the active window.
    pub height: usize,
    /// Configured tab width in display columns.
    pub tabstop: usize,
}

impl Default for ViewportContext {
    fn default() -> Self {
        Self {
            top_line: 0,
            height: 24,
            tabstop: 4,
        }
    }
}

/// Result of resolving a [`Motion`] against a [`vimrs_core::Buffer`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MotionResult {
    /// Target grapheme position reached by the motion.
    pub target: Position,
    /// Whether the target grapheme is included when used with an operator (e.g. `e`, `f`, `$`, `%`).
    pub inclusive: bool,
    /// Whether the motion operates linewise when combined with an operator (e.g. `j`, `k`, `G`, `gg`).
    pub linewise: bool,
}

/// Semantic editor action emitted by [`crate::ModalEngine::feed_key`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// Key was consumed as a partial prefix or had no effect.
    Noop,
    /// Move cursor according to `motion` repeated `count` times.
    Move {
        /// Motion to resolve.
        motion: Motion,
        /// Repeat count (`>= 1`).
        count: usize,
    },
    /// Apply `operator` to `target` repeated `count` times using `register`.
    Operate {
        /// Operator to execute.
        operator: Operator,
        /// Motion, text object, lines, or visual selection target.
        target: OperatorTarget,
        /// Effective repeat count (`>= 1`).
        count: usize,
        /// Target register for yanked/deleted text.
        register: Register,
    },
    /// Enter Insert mode via the given [`InsertEntry`] command.
    EnterInsert {
        /// Entry variant (`i`, `a`, `I`, `A`, `o`, `O`, `s`, `S`).
        entry: InsertEntry,
        /// Repeat count (`>= 1`).
        count: usize,
        /// Register used by `s`/`S`.
        register: Register,
    },
    /// Return to Normal mode (`<Esc>` or `Ctrl-[`).
    ExitToNormal,
    /// Enter or toggle Visual mode (`v`, `V`, `Ctrl-v`).
    EnterVisual(VisualKind),
    /// Swap anchor and cursor head in Visual mode (`o`).
    SwapVisualEnds,
    /// Enter Replace mode (`R`).
    EnterReplace,
    /// Insert a character in Insert mode.
    InsertChar(char),
    /// Insert a newline in Insert mode (`<CR>`).
    InsertNewline,
    /// Insert a tab (or spaces) in Insert mode (`<Tab>`).
    InsertTab,
    /// Delete grapheme before cursor in Insert/Replace mode (`<BS>`).
    InsertBackspace,
    /// Delete grapheme at cursor in Insert mode (`<Del>`).
    InsertDeleteForward,
    /// Overwrite character(s) under cursor (`r{ch}` in Normal mode, or typing in Replace mode).
    ReplaceChar {
        /// Replacement character.
        ch: char,
        /// Repeat count (`>= 1`).
        count: usize,
        /// `true` when advancing cursor continuously in Replace mode (`R`).
        advance_cursor: bool,
    },
    /// Delete `count` grapheme(s) under (`x`) or before (`X`) cursor into `register`.
    DeleteChar {
        /// `true` for `X` (before cursor), `false` for `x` (under cursor).
        before: bool,
        /// Repeat count (`>= 1`).
        count: usize,
        /// Target register.
        register: Register,
    },
    /// Toggle case of `count` grapheme(s) under cursor in Normal mode (`~`).
    ToggleCaseChar {
        /// Repeat count (`>= 1`).
        count: usize,
    },
    /// Put register contents after (`p`) or before (`P`) cursor.
    Put {
        /// `true` for `P` (before), `false` for `p` (after).
        before: bool,
        /// Repeat count (`>= 1`).
        count: usize,
        /// Source register.
        register: Register,
    },
    /// Join `count` lines (`J`).
    JoinLines {
        /// Repeat count (`>= 1`).
        count: usize,
    },
    /// Undo `count` transactions (`u`).
    Undo {
        /// Repeat count (`>= 1`).
        count: usize,
    },
    /// Redo `count` transactions (`Ctrl-r`).
    Redo {
        /// Repeat count (`>= 1`).
        count: usize,
    },
    /// Repeat last repeatable change (`.`), optionally overriding count.
    DotRepeat {
        /// Explicit count override if provided before `.`.
        count: Option<usize>,
    },
    /// Set local mark `m{a-z}` at cursor.
    SetMark(char),
    /// Jump to local mark (`'{a-z}` linewise to first non-blank, `` `{a-z} `` exact).
    JumpMark {
        /// Local mark name (`'a'..='z'`).
        name: char,
        /// `true` for `'`, `false` for `` ` ``.
        linewise: bool,
    },
    /// Search request (`n`, `N`, `*`, `#`).
    Search(SearchRequest),
    /// Viewport scroll action (`Ctrl-d/u/f/b`, `zz`, `zt`, `zb`).
    Scroll(ScrollAction),
    /// Window navigation/split/close action (`Ctrl-w ...`).
    Window(WindowAction),
    /// Command-line / incremental search prompt event.
    CommandLine(CommandLineEvent),
}
