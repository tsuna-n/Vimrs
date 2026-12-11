//! Editing modes and cursor shapes.

use crate::action::Operator;

/// Visual selection sub-mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum VisualKind {
    /// Characterwise visual mode (`v`).
    Char,
    /// Linewise visual mode (`V`).
    Line,
    /// Blockwise visual mode (`Ctrl-v`).
    Block,
}

/// Command-line prompt sub-mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CommandLineKind {
    /// Ex command prompt (`:`).
    Ex,
    /// Forward search prompt (`/`).
    SearchForward,
    /// Backward search prompt (`?`).
    SearchBackward,
}

impl CommandLineKind {
    /// Returns the leading prompt character (`':'`, `'/'`, or `'?'`).
    #[must_use]
    pub const fn prefix(self) -> char {
        match self {
            Self::Ex => ':',
            Self::SearchForward => '/',
            Self::SearchBackward => '?',
        }
    }
}

/// Visual cursor geometry rendered in the monospace grid.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CursorShape {
    /// Solid full-cell block cursor (Normal and Visual modes).
    Block,
    /// Thin vertical bar cursor (Insert and Command-line modes).
    Bar,
    /// Bottom horizontal underline cursor (Replace and Operator-pending modes).
    Underline,
}

/// Active modal editing state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Mode {
    /// Normal mode: motions, operators, counts, registers.
    #[default]
    Normal,
    /// Insert mode: direct text entry.
    Insert,
    /// Visual selection mode (`v`, `V`, `Ctrl-v`).
    Visual(VisualKind),
    /// Command-line or incremental search prompt (`:`, `/`, `?`).
    CommandLine(CommandLineKind),
    /// Overwrite character mode (`R`).
    Replace,
    /// Waiting for a motion or text object to complete a pending [`Operator`].
    OperatorPending(Operator),
}

impl Mode {
    /// Returns the [`CursorShape`] associated with this mode.
    #[must_use]
    pub const fn cursor_shape(self) -> CursorShape {
        match self {
            Self::Normal | Self::Visual(_) => CursorShape::Block,
            Self::Insert | Self::CommandLine(_) => CursorShape::Bar,
            Self::Replace | Self::OperatorPending(_) => CursorShape::Underline,
        }
    }

    /// Returns the short uppercase statusline label for this mode.
    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Normal => "NORMAL",
            Self::Insert => "INSERT",
            Self::Visual(VisualKind::Char) => "VISUAL",
            Self::Visual(VisualKind::Line) => "V-LINE",
            Self::Visual(VisualKind::Block) => "V-BLOCK",
            Self::CommandLine(CommandLineKind::Ex) => "COMMAND",
            Self::CommandLine(CommandLineKind::SearchForward) => "SEARCH",
            Self::CommandLine(CommandLineKind::SearchBackward) => "SEARCH?",
            Self::Replace => "REPLACE",
            Self::OperatorPending(_) => "OP-PENDING",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_cursor_shapes_and_display_names() {
        assert_eq!(Mode::Normal.cursor_shape(), CursorShape::Block);
        assert_eq!(Mode::Normal.display_name(), "NORMAL");
        assert_eq!(Mode::Insert.cursor_shape(), CursorShape::Bar);
        assert_eq!(Mode::Insert.display_name(), "INSERT");
        assert_eq!(
            Mode::Visual(VisualKind::Char).cursor_shape(),
            CursorShape::Block
        );
        assert_eq!(Mode::Visual(VisualKind::Char).display_name(), "VISUAL");
        assert_eq!(Mode::Visual(VisualKind::Line).display_name(), "V-LINE");
        assert_eq!(Mode::Visual(VisualKind::Block).display_name(), "V-BLOCK");
        assert_eq!(Mode::Replace.cursor_shape(), CursorShape::Underline);
        assert_eq!(Mode::Replace.display_name(), "REPLACE");
        assert_eq!(
            Mode::OperatorPending(Operator::Delete).cursor_shape(),
            CursorShape::Underline
        );
        assert_eq!(
            Mode::OperatorPending(Operator::Delete).display_name(),
            "OP-PENDING"
        );
        assert_eq!(
            Mode::CommandLine(CommandLineKind::Ex).cursor_shape(),
            CursorShape::Bar
        );
        assert_eq!(CommandLineKind::Ex.prefix(), ':');
        assert_eq!(CommandLineKind::SearchForward.prefix(), '/');
        assert_eq!(CommandLineKind::SearchBackward.prefix(), '?');
    }
}
