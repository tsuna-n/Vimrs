//! Ex command AST and parser (`:w`, `:q`, `:q!`, `:wq`, `:x`, `:e`, `:{n}`, `:s`, `:set`, `:sp`, `:vsp`, `:bn`, `:bp`, `:ls`, `:noh`).

use std::path::PathBuf;

use crate::ExError;

/// Line range specifier for range-capable Ex commands such as `:s`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum LineRange {
    /// Current cursor line (default when no range prefix is given).
    #[default]
    Current,
    /// A single 1-based line number (e.g. `:5s/...`).
    Single(usize),
    /// An inclusive 1-based line span (e.g. `:2,10s/...`; `end` may be `usize::MAX` for `$`).
    Lines {
        /// 1-based start line.
        start: usize,
        /// 1-based inclusive end line (`usize::MAX` denotes `$`, last line).
        end: usize,
    },
    /// Entire buffer (`%`).
    All,
}

/// Flags parsed from `:s/pattern/replacement/[flags]`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct SubstituteFlags {
    /// Replace all matches on each line (`g`), rather than only the first.
    pub global: bool,
    /// Case-insensitive matching (`i`).
    pub case_insensitive: bool,
}

/// Boolean toggle directive for `:set` options.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum OptionToggle {
    /// Enable option (e.g. `:set number`).
    Enable,
    /// Disable option (e.g. `:set nonumber`).
    Disable,
    /// Invert option (e.g. `:set number!`).
    Toggle,
}

/// Editor options configurable via `:set`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SetOption {
    /// Absolute line numbers (`number` / `nu`).
    Number(OptionToggle),
    /// Relative line numbers (`relativenumber` / `rnu`).
    RelativeNumber(OptionToggle),
    /// Soft line wrapping (`wrap`).
    Wrap(OptionToggle),
}

/// Parsed Ex command ready for execution by the editor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExCommand {
    /// Write buffer to its path or a specified path (`:w`, `:w <file>`, `:w!`).
    Write {
        /// Optional destination path.
        path: Option<PathBuf>,
        /// Force overwrite (`!`).
        force: bool,
    },
    /// Quit current window or editor (`:q`, `:q!`).
    Quit {
        /// Discard unsaved changes (`!`).
        force: bool,
    },
    /// Write buffer and quit (`:wq`, `:wq <file>`, `:wq!`).
    WriteQuit {
        /// Optional destination path.
        path: Option<PathBuf>,
        /// Force flag (`!`).
        force: bool,
    },
    /// Write buffer only if modified, then quit (`:x`, `:x!`).
    Exit {
        /// Force flag (`!`).
        force: bool,
    },
    /// Open/edit a file into a buffer (`:e <file>`, `:e! <file>`).
    Edit {
        /// Target file path.
        path: PathBuf,
        /// Force discarding unsaved changes if replacing dirty buffer (`!`).
        force: bool,
    },
    /// Jump to 1-based line number (`:{n}`).
    GotoLine(usize),
    /// Regex substitution (`:s/pat/rep/[g]`, `:%s/...`, `:{a},{b}s/...`).
    Substitute {
        /// Target line range.
        range: LineRange,
        /// Regular expression pattern.
        pattern: String,
        /// Replacement string.
        replacement: String,
        /// Substitution modifier flags.
        flags: SubstituteFlags,
    },
    /// Modify one or more editor options (`:set ...`).
    Set(Vec<SetOption>),
    /// Split the active window horizontally (`:sp [file]`) or vertically (`:vsp [file]`).
    Split {
        /// `true` for vertical split (`:vsp`), `false` for horizontal split (`:sp`).
        vertical: bool,
        /// Optional file path to open in the new split.
        path: Option<PathBuf>,
    },
    /// Switch active window to next buffer (`:bn` / `:bnext`).
    BufferNext,
    /// Switch active window to previous buffer (`:bp` / `:bprev`).
    BufferPrev,
    /// Display list of open buffers (`:ls` / `:buffers`).
    BufferList,
    /// Clear active search highlight (`:noh` / `:nohlsearch`).
    NoHighlight,
}

/// Parses an Ex command string (with or without a leading `:`) into an [`ExCommand`].
///
/// # Errors
///
/// Returns [`ExError`] if the command is empty, unknown, or has invalid syntax/range/arguments.
pub fn parse(input: &str) -> Result<ExCommand, ExError> {
    let _ = input;
    todo!("Phase 1 (EX): implement ex::parse")
}
