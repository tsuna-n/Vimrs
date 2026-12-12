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

/// Target option queried via `:set <opt>?` or `:set all`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SetOptionQuery {
    /// Print a summary of all key editor options (`:set all` / `:set?`).
    All,
    /// Query `number` (`:set nu?`).
    Number,
    /// Query `relativenumber` (`:set rnu?`).
    RelativeNumber,
    /// Query `wrap` (`:set wrap?`).
    Wrap,
    /// Query `expandtab` (`:set et?`).
    ExpandTab,
    /// Query `cursorline` (`:set cul?`).
    CursorLine,
    /// Query `ignorecase` (`:set ic?`).
    IgnoreCase,
    /// Query `smartcase` (`:set scs?`).
    SmartCase,
    /// Query `thailangmap` (`:set thailangmap?`).
    ThaiLangmap,
    /// Query `hujk` (`:set hujk?`).
    HujkNav,
    /// Query `vim` (`:set vim?`).
    VimMode,
    /// Query `autopairs` (`:set autopairs?`).
    AutoPairs,
    /// Query `autotag` (`:set autotag?`).
    AutoTag,
    /// Query `copilot` (`:set copilot?`).
    Copilot,
    /// Query `autocomplete` (`:set ac?`).
    Autocomplete,
    /// Query `tabstop` (`:set ts?`).
    TabStop,
    /// Query `scrolloff` (`:set so?`).
    ScrollOff,
    /// Query `fontsize` (`:set fs?`).
    FontSize,
    /// Query `theme` (`:set theme?`).
    Theme,
}

/// Editor options configurable via Neovim-style `:set`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SetOption {
    /// Absolute line numbers (`number` / `nu`).
    Number(OptionToggle),
    /// Relative line numbers (`relativenumber` / `rnu`).
    RelativeNumber(OptionToggle),
    /// Soft line wrapping (`wrap`).
    Wrap(OptionToggle),
    /// Expand `<Tab>` into spaces (`expandtab` / `et`).
    ExpandTab(OptionToggle),
    /// Highlight the active cursor line (`cursorline` / `cul`).
    CursorLine(OptionToggle),
    /// Case-insensitive search (`ignorecase` / `ic`).
    IgnoreCase(OptionToggle),
    /// Smart-case search (`smartcase` / `scs`).
    SmartCase(OptionToggle),
    /// Thai Kedmanee Normal/Visual key mapping (`thailangmap`).
    ThaiLangmap(OptionToggle),
    /// Custom `h/u/j/k` + `<Space>` leader keymaps (`hujk`).
    HujkNav(OptionToggle),
    /// Toggle Neovim modal editing vs beginner-friendly Standard mode (`vim`).
    VimMode(OptionToggle),
    /// Toggle auto-closing brackets/quotes and smart auto-indent (`autopairs`).
    AutoPairs(OptionToggle),
    /// Toggle HTML/JSX auto-close/rename tag & Web autocomplete (`autotag`).
    AutoTag(OptionToggle),
    /// Toggle GitHub Copilot AI inline suggestions (`copilot`).
    Copilot(OptionToggle),
    /// Toggle the symbol/keyword/snippet completion popup (`autocomplete` / `ac`).
    Autocomplete(OptionToggle),
    /// Tab display width in cells (`tabstop=N` / `ts=N`).
    TabStop(usize),
    /// Minimum scroll context lines (`scrolloff=N` / `so=N`).
    ScrollOff(usize),
    /// Editor font size in logical points (`fontsize=N` / `fs=N`).
    FontSize(u16),
    /// Query one option or all options (`:set ts?`, `:set all`).
    Query(SetOptionQuery),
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
    /// Close the current buffer (`:bd` / `:bdelete`, with optional `!`).
    BufferDelete {
        /// Force closing even if modified (`!`).
        force: bool,
    },
    /// Display list of open buffers (`:ls` / `:buffers`).
    BufferList,
    /// Clear active search highlight (`:noh` / `:nohlsearch`).
    NoHighlight,
    /// Save and run the active source file in an external terminal (`:Runcode [args...]`).
    Runcode(Vec<String>),
    /// Switch or inspect color theme (`:colorscheme [name]` / `:colo [name]`).
    Colorscheme(Option<String>),
    /// Persist active configuration and theme to `~/.config/vimrs/config.toml` (`:saveconfig`).
    SaveConfig,
    /// Open `~/.config/vimrs/config.toml` in a buffer (`:config` / `:editconfig`).
    EditConfig,
    /// Reload configuration from `~/.config/vimrs/config.toml` (`:source` / `:reloadconfig`).
    ReloadConfig,
    /// Open the VS Code / Open VSX Extensions panel (`:extensions` / `:ext`).
    OpenExtensions,
    /// Open the interactive Settings panel (`:settings` / `:prefs`).
    OpenSettings,
    /// Open or focus the AI Team / Agents tab (`:Agents`).
    OpenAgents,
    /// Immediately trigger Stop All across all running AI agents (`:AgentStop`).
    AgentStop,
    /// Open the floating AI Code Assist palette (`:Assist` / `:assist`).
    OpenCodeAssist,
    /// Open the AI Team Local Skills browser tab (`:Skills` / `:skills`).
    OpenSkills,
}

/// Parses an Ex command string (with or without a leading `:`) into an [`ExCommand`].
///
/// # Errors
///
/// Returns [`ExError`] if the command is empty, unknown, or has invalid syntax/range/arguments.
pub fn parse(input: &str) -> Result<ExCommand, ExError> {
    let trimmed = input.trim();
    let rest = trimmed.strip_prefix(':').unwrap_or(trimmed).trim();
    if rest.is_empty() {
        return Err(ExError::EmptyCommand);
    }

    let (range, after_range) = parse_optional_range(rest)?;
    let cmd_str = after_range.trim_start();

    if cmd_str.is_empty() {
        return match range {
            Some(LineRange::Single(line)) => Ok(ExCommand::GotoLine(line)),
            Some(_) => Err(ExError::InvalidRange(rest.to_string())),
            None => Err(ExError::EmptyCommand),
        };
    }

    if let Some(sub_tail) = match_substitute_command(cmd_str) {
        return parse_substitute(range.unwrap_or(LineRange::Current), sub_tail);
    }

    if range.is_some() {
        return Err(ExError::InvalidRange(rest.to_string()));
    }

    parse_regular_command(rest)
}

fn parse_optional_range(input: &str) -> Result<(Option<LineRange>, &str), ExError> {
    if let Some(after_pct) = input.strip_prefix('%') {
        return Ok((Some(LineRange::All), after_pct));
    }
    if let Some(after_dot) = input.strip_prefix('.') {
        return Ok((Some(LineRange::Current), after_dot));
    }

    let first_byte = input.as_bytes().first().copied();
    if !matches!(first_byte, Some(b'0'..=b'9' | b'$')) {
        return Ok((None, input));
    }

    let (start, after_start) = parse_address(input)?;
    let trimmed_after = after_start.trim_start();
    if let Some(after_comma) = trimmed_after.strip_prefix(',') {
        let after_comma = after_comma.trim_start();
        let (end, after_end) = parse_address(after_comma)?;
        if start > end {
            return Err(ExError::InvalidRange(input.to_string()));
        }
        Ok((Some(LineRange::Lines { start, end }), after_end))
    } else {
        Ok((Some(LineRange::Single(start)), after_start))
    }
}

fn parse_address(input: &str) -> Result<(usize, &str), ExError> {
    if let Some(rest) = input.strip_prefix('$') {
        return Ok((usize::MAX, rest));
    }

    let digit_end = input.bytes().take_while(u8::is_ascii_digit).count();
    if digit_end == 0 {
        return Err(ExError::InvalidRange(input.to_string()));
    }

    let num_str = &input[..digit_end];
    let num = num_str
        .parse::<usize>()
        .map_err(|_| ExError::InvalidRange(num_str.to_string()))?;
    if num == 0 {
        return Err(ExError::InvalidRange("0".to_string()));
    }

    Ok((num, &input[digit_end..]))
}

fn match_substitute_command(cmd_str: &str) -> Option<&str> {
    let verb_end = cmd_str.bytes().take_while(u8::is_ascii_alphabetic).count();
    if verb_end == 0 {
        return None;
    }

    let verb = &cmd_str[..verb_end];
    let tail = &cmd_str[verb_end..];
    if !"substitute".starts_with(verb) {
        return None;
    }

    match tail.chars().next() {
        Some(ch) if !ch.is_alphanumeric() && !ch.is_whitespace() && ch != '\\' => Some(tail),
        None if verb == "s" || verb == "substitute" => Some(tail),
        _ => None,
    }
}

fn parse_substitute(range: LineRange, tail: &str) -> Result<ExCommand, ExError> {
    let mut chars = tail.chars().peekable();
    let Some(delim) = chars.next() else {
        return Err(ExError::InvalidArgument(
            "missing substitution delimiter".to_string(),
        ));
    };

    if delim.is_alphanumeric() || delim.is_whitespace() || delim == '\\' {
        return Err(ExError::InvalidArgument(format!(
            "invalid substitution delimiter '{delim}'"
        )));
    }

    let (pattern, found_pat_delim) = parse_delimited_segment(&mut chars, delim);
    if !found_pat_delim {
        return Err(ExError::InvalidArgument(
            "missing substitution delimiter".to_string(),
        ));
    }
    if pattern.is_empty() {
        return Err(ExError::InvalidArgument(
            "empty substitution pattern".to_string(),
        ));
    }

    let (replacement, found_rep_delim) = parse_delimited_segment(&mut chars, delim);
    let mut flags = SubstituteFlags::default();
    if found_rep_delim {
        for flag in chars {
            match flag {
                'g' => flags.global = true,
                'i' => flags.case_insensitive = true,
                'I' => flags.case_insensitive = false,
                other => {
                    return Err(ExError::InvalidArgument(format!(
                        "unknown substitute flag '{other}'"
                    )));
                }
            }
        }
    }

    Ok(ExCommand::Substitute {
        range,
        pattern,
        replacement,
        flags,
    })
}

fn parse_delimited_segment(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    delim: char,
) -> (String, bool) {
    let mut out = String::new();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.peek().copied() {
                Some(next) if next == delim => {
                    chars.next();
                    out.push(delim);
                }
                Some(next) => {
                    chars.next();
                    out.push('\\');
                    out.push(next);
                }
                None => out.push('\\'),
            }
        } else if ch == delim {
            return (out, true);
        } else {
            out.push(ch);
        }
    }
    (out, false)
}

fn parse_regular_command(rest: &str) -> Result<ExCommand, ExError> {
    let verb_end = rest.bytes().take_while(u8::is_ascii_alphabetic).count();
    if verb_end == 0 {
        return Err(ExError::UnknownCommand(rest.to_string()));
    }

    let verb = &rest[..verb_end];
    let tail = &rest[verb_end..];
    let (force, after_bang) = match tail.strip_prefix('!') {
        Some(after) => (true, after),
        None => (false, tail),
    };

    if !force && !after_bang.is_empty() && !after_bang.starts_with(char::is_whitespace) {
        return Err(ExError::UnknownCommand(rest.to_string()));
    }

    let args = after_bang.trim();

    match verb {
        "w" | "write" => Ok(ExCommand::Write {
            path: non_empty_path(args),
            force,
        }),
        "q" | "quit" => {
            reject_args(verb, args)?;
            Ok(ExCommand::Quit { force })
        }
        "wq" => Ok(ExCommand::WriteQuit {
            path: non_empty_path(args),
            force,
        }),
        "x" | "xit" => {
            reject_args(verb, args)?;
            Ok(ExCommand::Exit { force })
        }
        "e" | "edit" => {
            let Some(path) = non_empty_path(args) else {
                return Err(ExError::InvalidArgument(format!(
                    "missing file path for :{verb}"
                )));
            };
            Ok(ExCommand::Edit { path, force })
        }
        "set" | "se" => {
            reject_force(verb, force)?;
            parse_set_options(args)
        }
        "sp" | "split" => {
            reject_force(verb, force)?;
            Ok(ExCommand::Split {
                vertical: false,
                path: non_empty_path(args),
            })
        }
        "vsp" | "vsplit" => {
            reject_force(verb, force)?;
            Ok(ExCommand::Split {
                vertical: true,
                path: non_empty_path(args),
            })
        }
        "bn" | "bnext" => {
            reject_force(verb, force)?;
            reject_args(verb, args)?;
            Ok(ExCommand::BufferNext)
        }
        "bp" | "bprev" | "bprevious" => {
            reject_force(verb, force)?;
            reject_args(verb, args)?;
            Ok(ExCommand::BufferPrev)
        }
        "bd" | "bdelete" => {
            reject_args(verb, args)?;
            Ok(ExCommand::BufferDelete { force })
        }
        "ls" | "buffers" => {
            reject_force(verb, force)?;
            reject_args(verb, args)?;
            Ok(ExCommand::BufferList)
        }
        "noh" | "nohlsearch" => {
            reject_force(verb, force)?;
            reject_args(verb, args)?;
            Ok(ExCommand::NoHighlight)
        }
        "Runcode" | "runcode" => {
            reject_force(verb, force)?;
            let run_args = args.split_whitespace().map(str::to_owned).collect();
            Ok(ExCommand::Runcode(run_args))
        }
        "colo" | "colorscheme" | "theme" => {
            reject_force(verb, force)?;
            let name = if args.is_empty() {
                None
            } else {
                Some(args.to_owned())
            };
            Ok(ExCommand::Colorscheme(name))
        }
        "saveconfig" | "mkconfig" | "writeconfig" => {
            reject_force(verb, force)?;
            reject_args(verb, args)?;
            Ok(ExCommand::SaveConfig)
        }
        "config" | "editconfig" => {
            reject_force(verb, force)?;
            reject_args(verb, args)?;
            Ok(ExCommand::EditConfig)
        }
        "so" | "source" | "reloadconfig" => {
            reject_force(verb, force)?;
            Ok(ExCommand::ReloadConfig)
        }
        "ext" | "extensions" | "Extensions" => {
            reject_force(verb, force)?;
            reject_args(verb, args)?;
            Ok(ExCommand::OpenExtensions)
        }
        "settings" | "prefs" | "preferences" => {
            reject_force(verb, force)?;
            reject_args(verb, args)?;
            Ok(ExCommand::OpenSettings)
        }
        "Agents" | "agents" | "Team" | "team" => {
            reject_force(verb, force)?;
            reject_args(verb, args)?;
            Ok(ExCommand::OpenAgents)
        }
        "AgentStop" | "agentstop" => {
            reject_force(verb, force)?;
            reject_args(verb, args)?;
            Ok(ExCommand::AgentStop)
        }
        "Assist" | "assist" | "CodeAssist" | "codeassist" => {
            reject_force(verb, force)?;
            reject_args(verb, args)?;
            Ok(ExCommand::OpenCodeAssist)
        }
        "Skills" | "skills" => {
            reject_force(verb, force)?;
            reject_args(verb, args)?;
            Ok(ExCommand::OpenSkills)
        }
        _ => Err(ExError::UnknownCommand(rest.to_string())),
    }
}

fn non_empty_path(args: &str) -> Option<PathBuf> {
    if args.is_empty() {
        None
    } else {
        Some(PathBuf::from(args))
    }
}

fn reject_args(verb: &str, args: &str) -> Result<(), ExError> {
    if args.is_empty() {
        Ok(())
    } else {
        Err(ExError::InvalidArgument(format!(
            ":{verb} does not accept arguments: {args}"
        )))
    }
}

fn reject_force(verb: &str, force: bool) -> Result<(), ExError> {
    if force {
        Err(ExError::InvalidArgument(format!(
            ":{verb} does not support !"
        )))
    } else {
        Ok(())
    }
}

fn parse_set_options(args: &str) -> Result<ExCommand, ExError> {
    if args.is_empty() {
        return Err(ExError::InvalidArgument(
            "missing option for :set".to_string(),
        ));
    }

    let mut options = Vec::new();
    for token in args.split_whitespace() {
        let opt = parse_single_set_token(token)?;
        options.push(opt);
    }

    Ok(ExCommand::Set(options))
}

fn parse_single_set_token(token: &str) -> Result<SetOption, ExError> {
    if let Some((key, raw_val)) = token.split_once('=').or_else(|| token.split_once(':')) {
        return match key {
            "tabstop" | "ts" | "shiftwidth" | "sw" => {
                let n = parse_usize_range(key, raw_val, 1, 16)?;
                Ok(SetOption::TabStop(n))
            }
            "scrolloff" | "so" => {
                let n = parse_usize_range(key, raw_val, 0, 50)?;
                Ok(SetOption::ScrollOff(n))
            }
            "fontsize" | "fs" => {
                let n = parse_usize_range(key, raw_val, 8, 36)?;
                #[allow(clippy::cast_possible_truncation)]
                Ok(SetOption::FontSize(n as u16))
            }
            _ => Err(ExError::InvalidArgument(format!("unknown option: {token}"))),
        };
    }

    if let Some(key) = token.strip_suffix('?') {
        let q = match key {
            "" | "all" => SetOptionQuery::All,
            "number" | "nu" => SetOptionQuery::Number,
            "relativenumber" | "rnu" => SetOptionQuery::RelativeNumber,
            "wrap" => SetOptionQuery::Wrap,
            "expandtab" | "et" => SetOptionQuery::ExpandTab,
            "cursorline" | "cul" => SetOptionQuery::CursorLine,
            "ignorecase" | "ic" => SetOptionQuery::IgnoreCase,
            "smartcase" | "scs" => SetOptionQuery::SmartCase,
            "thailangmap" | "thai" => SetOptionQuery::ThaiLangmap,
            "hujk" | "hujknav" => SetOptionQuery::HujkNav,
            "vim" | "vimmode" => SetOptionQuery::VimMode,
            "autopairs" | "pairs" => SetOptionQuery::AutoPairs,
            "autotag" | "tags" => SetOptionQuery::AutoTag,
            "copilot" | "ai" => SetOptionQuery::Copilot,
            "autocomplete" | "ac" | "complete" => SetOptionQuery::Autocomplete,
            "tabstop" | "ts" => SetOptionQuery::TabStop,
            "scrolloff" | "so" => SetOptionQuery::ScrollOff,
            "fontsize" | "fs" => SetOptionQuery::FontSize,
            "theme" | "colorscheme" => SetOptionQuery::Theme,
            _ => return Err(ExError::InvalidArgument(format!("unknown option: {token}"))),
        };
        return Ok(SetOption::Query(q));
    }

    match token {
        "all" => Ok(SetOption::Query(SetOptionQuery::All)),
        "number" | "nu" => Ok(SetOption::Number(OptionToggle::Enable)),
        "nonumber" | "nonu" => Ok(SetOption::Number(OptionToggle::Disable)),
        "number!" | "nu!" | "invnumber" | "invnu" => Ok(SetOption::Number(OptionToggle::Toggle)),
        "relativenumber" | "rnu" => Ok(SetOption::RelativeNumber(OptionToggle::Enable)),
        "norelativenumber" | "nornu" => Ok(SetOption::RelativeNumber(OptionToggle::Disable)),
        "relativenumber!" | "rnu!" | "invrelativenumber" | "invrnu" => {
            Ok(SetOption::RelativeNumber(OptionToggle::Toggle))
        }
        "wrap" => Ok(SetOption::Wrap(OptionToggle::Enable)),
        "nowrap" => Ok(SetOption::Wrap(OptionToggle::Disable)),
        "wrap!" | "invwrap" => Ok(SetOption::Wrap(OptionToggle::Toggle)),
        "expandtab" | "et" => Ok(SetOption::ExpandTab(OptionToggle::Enable)),
        "noexpandtab" | "noet" => Ok(SetOption::ExpandTab(OptionToggle::Disable)),
        "expandtab!" | "et!" | "invexpandtab" | "invet" => {
            Ok(SetOption::ExpandTab(OptionToggle::Toggle))
        }
        "cursorline" | "cul" => Ok(SetOption::CursorLine(OptionToggle::Enable)),
        "nocursorline" | "nocul" => Ok(SetOption::CursorLine(OptionToggle::Disable)),
        "cursorline!" | "cul!" | "invcursorline" | "invcul" => {
            Ok(SetOption::CursorLine(OptionToggle::Toggle))
        }
        "ignorecase" | "ic" => Ok(SetOption::IgnoreCase(OptionToggle::Enable)),
        "noignorecase" | "noic" => Ok(SetOption::IgnoreCase(OptionToggle::Disable)),
        "ignorecase!" | "ic!" | "invignorecase" | "invic" => {
            Ok(SetOption::IgnoreCase(OptionToggle::Toggle))
        }
        "smartcase" | "scs" => Ok(SetOption::SmartCase(OptionToggle::Enable)),
        "nosmartcase" | "noscs" => Ok(SetOption::SmartCase(OptionToggle::Disable)),
        "smartcase!" | "scs!" | "invsmartcase" | "invscs" => {
            Ok(SetOption::SmartCase(OptionToggle::Toggle))
        }
        "thailangmap" | "thai" => Ok(SetOption::ThaiLangmap(OptionToggle::Enable)),
        "nothailangmap" | "nothai" => Ok(SetOption::ThaiLangmap(OptionToggle::Disable)),
        "thailangmap!" | "thai!" => Ok(SetOption::ThaiLangmap(OptionToggle::Toggle)),
        "hujk" | "hujknav" => Ok(SetOption::HujkNav(OptionToggle::Enable)),
        "nohujk" | "nohujknav" => Ok(SetOption::HujkNav(OptionToggle::Disable)),
        "hujk!" | "hujknav!" => Ok(SetOption::HujkNav(OptionToggle::Toggle)),
        "vim" | "vimmode" => Ok(SetOption::VimMode(OptionToggle::Enable)),
        "novim" | "novimmode" => Ok(SetOption::VimMode(OptionToggle::Disable)),
        "vim!" | "vimmode!" => Ok(SetOption::VimMode(OptionToggle::Toggle)),
        "autopairs" | "pairs" => Ok(SetOption::AutoPairs(OptionToggle::Enable)),
        "noautopairs" | "nopairs" => Ok(SetOption::AutoPairs(OptionToggle::Disable)),
        "autopairs!" | "pairs!" => Ok(SetOption::AutoPairs(OptionToggle::Toggle)),
        "autotag" | "tags" => Ok(SetOption::AutoTag(OptionToggle::Enable)),
        "noautotag" | "notags" => Ok(SetOption::AutoTag(OptionToggle::Disable)),
        "autotag!" | "tags!" => Ok(SetOption::AutoTag(OptionToggle::Toggle)),
        "copilot" | "ai" => Ok(SetOption::Copilot(OptionToggle::Enable)),
        "nocopilot" | "noai" => Ok(SetOption::Copilot(OptionToggle::Disable)),
        "copilot!" | "ai!" => Ok(SetOption::Copilot(OptionToggle::Toggle)),
        "autocomplete" | "ac" | "complete" => Ok(SetOption::Autocomplete(OptionToggle::Enable)),
        "noautocomplete" | "noac" | "nocomplete" => {
            Ok(SetOption::Autocomplete(OptionToggle::Disable))
        }
        "autocomplete!" | "ac!" | "complete!" => Ok(SetOption::Autocomplete(OptionToggle::Toggle)),
        other => Err(ExError::InvalidArgument(format!("unknown option: {other}"))),
    }
}

fn parse_usize_range(key: &str, raw: &str, min: usize, max: usize) -> Result<usize, ExError> {
    let val = raw
        .parse::<usize>()
        .map_err(|_| ExError::InvalidArgument(format!("invalid number for {key}: {raw}")))?;
    if val < min || val > max {
        return Err(ExError::InvalidArgument(format!(
            "{key} must be between {min} and {max}, got {val}"
        )));
    }
    Ok(val)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_write_variants() {
        assert_eq!(
            parse(":w").unwrap(),
            ExCommand::Write {
                path: None,
                force: false
            }
        );
        assert_eq!(
            parse("w!").unwrap(),
            ExCommand::Write {
                path: None,
                force: true
            }
        );
        assert_eq!(
            parse("  :write  foo/bar.rs  ").unwrap(),
            ExCommand::Write {
                path: Some(PathBuf::from("foo/bar.rs")),
                force: false
            }
        );
        assert_eq!(
            parse(":w! out.txt").unwrap(),
            ExCommand::Write {
                path: Some(PathBuf::from("out.txt")),
                force: true
            }
        );
    }

    #[test]
    fn parses_quit_wq_exit_edit() {
        assert_eq!(parse(":q").unwrap(), ExCommand::Quit { force: false });
        assert_eq!(parse("q!").unwrap(), ExCommand::Quit { force: true });
        assert_eq!(parse(":quit!").unwrap(), ExCommand::Quit { force: true });
        assert!(matches!(
            parse(":q extra"),
            Err(ExError::InvalidArgument(_))
        ));

        assert_eq!(
            parse(":wq").unwrap(),
            ExCommand::WriteQuit {
                path: None,
                force: false
            }
        );
        assert_eq!(
            parse(":wq!").unwrap(),
            ExCommand::WriteQuit {
                path: None,
                force: true
            }
        );
        assert_eq!(
            parse(":wq saved.txt").unwrap(),
            ExCommand::WriteQuit {
                path: Some(PathBuf::from("saved.txt")),
                force: false
            }
        );

        assert_eq!(parse(":x").unwrap(), ExCommand::Exit { force: false });
        assert_eq!(parse(":xit!").unwrap(), ExCommand::Exit { force: true });
        assert!(matches!(
            parse(":x extra"),
            Err(ExError::InvalidArgument(_))
        ));

        assert_eq!(
            parse(":e src/main.rs").unwrap(),
            ExCommand::Edit {
                path: PathBuf::from("src/main.rs"),
                force: false
            }
        );
        assert_eq!(
            parse(":edit! my file.txt").unwrap(),
            ExCommand::Edit {
                path: PathBuf::from("my file.txt"),
                force: true
            }
        );
        assert!(matches!(parse(":e"), Err(ExError::InvalidArgument(_))));
        assert!(matches!(parse(":e!"), Err(ExError::InvalidArgument(_))));
    }

    #[test]
    fn parses_goto_line_and_rejects_zero() {
        assert_eq!(parse(":1").unwrap(), ExCommand::GotoLine(1));
        assert_eq!(parse("42").unwrap(), ExCommand::GotoLine(42));
        assert_eq!(parse(" : 100 ").unwrap(), ExCommand::GotoLine(100));
        assert!(matches!(parse(":0"), Err(ExError::InvalidRange(_))));
        assert!(matches!(parse("0"), Err(ExError::InvalidRange(_))));
    }

    #[test]
    fn parses_substitute_ranges_delimiters_escapes_and_flags() {
        assert_eq!(
            parse(":s/foo/bar/").unwrap(),
            ExCommand::Substitute {
                range: LineRange::Current,
                pattern: "foo".to_string(),
                replacement: "bar".to_string(),
                flags: SubstituteFlags::default(),
            }
        );
        assert_eq!(
            parse(":%s/a/b/gi").unwrap(),
            ExCommand::Substitute {
                range: LineRange::All,
                pattern: "a".to_string(),
                replacement: "b".to_string(),
                flags: SubstituteFlags {
                    global: true,
                    case_insensitive: true,
                },
            }
        );
        assert_eq!(
            parse(":2,10s/foo/bar/g").unwrap(),
            ExCommand::Substitute {
                range: LineRange::Lines { start: 2, end: 10 },
                pattern: "foo".to_string(),
                replacement: "bar".to_string(),
                flags: SubstituteFlags {
                    global: true,
                    case_insensitive: false,
                },
            }
        );
        assert_eq!(
            parse(":3,$s/x/y/i").unwrap(),
            ExCommand::Substitute {
                range: LineRange::Lines {
                    start: 3,
                    end: usize::MAX,
                },
                pattern: "x".to_string(),
                replacement: "y".to_string(),
                flags: SubstituteFlags {
                    global: false,
                    case_insensitive: true,
                },
            }
        );
        assert_eq!(
            parse(":5s/hello/world").unwrap(),
            ExCommand::Substitute {
                range: LineRange::Single(5),
                pattern: "hello".to_string(),
                replacement: "world".to_string(),
                flags: SubstituteFlags::default(),
            }
        );
        assert_eq!(
            parse(":s#a#b#g").unwrap(),
            ExCommand::Substitute {
                range: LineRange::Current,
                pattern: "a".to_string(),
                replacement: "b".to_string(),
                flags: SubstituteFlags {
                    global: true,
                    case_insensitive: false,
                },
            }
        );
        assert_eq!(
            parse(r":s/a\/b/c\/d/g").unwrap(),
            ExCommand::Substitute {
                range: LineRange::Current,
                pattern: "a/b".to_string(),
                replacement: "c/d".to_string(),
                flags: SubstituteFlags {
                    global: true,
                    case_insensitive: false,
                },
            }
        );
        assert_eq!(
            parse(r":s/a\\/b/g").unwrap(),
            ExCommand::Substitute {
                range: LineRange::Current,
                pattern: r"a\\".to_string(),
                replacement: "b".to_string(),
                flags: SubstituteFlags {
                    global: true,
                    case_insensitive: false,
                },
            }
        );
        assert_eq!(
            parse(":s/foo//g").unwrap(),
            ExCommand::Substitute {
                range: LineRange::Current,
                pattern: "foo".to_string(),
                replacement: String::new(),
                flags: SubstituteFlags {
                    global: true,
                    case_insensitive: false,
                },
            }
        );
        assert_eq!(
            parse(":substitute/\\d+/NUM/g").unwrap(),
            ExCommand::Substitute {
                range: LineRange::Current,
                pattern: r"\d+".to_string(),
                replacement: "NUM".to_string(),
                flags: SubstituteFlags {
                    global: true,
                    case_insensitive: false,
                },
            }
        );

        assert_eq!(
            parse(":.s/a/b/g").unwrap(),
            ExCommand::Substitute {
                range: LineRange::Current,
                pattern: "a".to_string(),
                replacement: "b".to_string(),
                flags: SubstituteFlags {
                    global: true,
                    case_insensitive: false,
                },
            }
        );

        assert!(matches!(
            parse(":s/onlypat"),
            Err(ExError::InvalidArgument(_))
        ));
        assert!(matches!(
            parse(":s//rep/"),
            Err(ExError::InvalidArgument(_))
        ));
        assert!(matches!(
            parse(":s/a/b/z"),
            Err(ExError::InvalidArgument(_))
        ));
        assert!(matches!(parse(":0,2s/a/b/"), Err(ExError::InvalidRange(_))));
        assert!(matches!(parse(":5,2s/a/b/"), Err(ExError::InvalidRange(_))));
    }

    #[test]
    fn parses_set_options() {
        assert_eq!(
            parse(":set number relativenumber nowrap").unwrap(),
            ExCommand::Set(vec![
                SetOption::Number(OptionToggle::Enable),
                SetOption::RelativeNumber(OptionToggle::Enable),
                SetOption::Wrap(OptionToggle::Disable),
            ])
        );
        assert_eq!(
            parse(":set nu nonu nu! rnu nornu rnu! wrap nowrap wrap!").unwrap(),
            ExCommand::Set(vec![
                SetOption::Number(OptionToggle::Enable),
                SetOption::Number(OptionToggle::Disable),
                SetOption::Number(OptionToggle::Toggle),
                SetOption::RelativeNumber(OptionToggle::Enable),
                SetOption::RelativeNumber(OptionToggle::Disable),
                SetOption::RelativeNumber(OptionToggle::Toggle),
                SetOption::Wrap(OptionToggle::Enable),
                SetOption::Wrap(OptionToggle::Disable),
                SetOption::Wrap(OptionToggle::Toggle),
            ])
        );
        assert_eq!(
            parse(":set nonumber number! norelativenumber relativenumber!").unwrap(),
            ExCommand::Set(vec![
                SetOption::Number(OptionToggle::Disable),
                SetOption::Number(OptionToggle::Toggle),
                SetOption::RelativeNumber(OptionToggle::Disable),
                SetOption::RelativeNumber(OptionToggle::Toggle),
            ])
        );
        assert!(matches!(parse(":set"), Err(ExError::InvalidArgument(_))));
        assert!(matches!(
            parse(":set bogus"),
            Err(ExError::InvalidArgument(_))
        ));
    }

    #[test]
    fn parses_neovim_extended_set_and_app_commands() {
        assert_eq!(
            parse(":set ts=2 et nocul ic so=5 fs=16").unwrap(),
            ExCommand::Set(vec![
                SetOption::TabStop(2),
                SetOption::ExpandTab(OptionToggle::Enable),
                SetOption::CursorLine(OptionToggle::Disable),
                SetOption::IgnoreCase(OptionToggle::Enable),
                SetOption::ScrollOff(5),
                SetOption::FontSize(16),
            ])
        );
        assert_eq!(
            parse(":set ts? all").unwrap(),
            ExCommand::Set(vec![
                SetOption::Query(SetOptionQuery::TabStop),
                SetOption::Query(SetOptionQuery::All),
            ])
        );
        assert_eq!(
            parse(":colo Tokyo Night").unwrap(),
            ExCommand::Colorscheme(Some(String::from("Tokyo Night")))
        );
        assert_eq!(parse(":colorscheme").unwrap(), ExCommand::Colorscheme(None));
        assert_eq!(parse(":saveconfig").unwrap(), ExCommand::SaveConfig);
        assert_eq!(parse(":config").unwrap(), ExCommand::EditConfig);
        assert_eq!(parse(":source").unwrap(), ExCommand::ReloadConfig);
        assert_eq!(parse(":ext").unwrap(), ExCommand::OpenExtensions);
        assert_eq!(parse(":settings").unwrap(), ExCommand::OpenSettings);
    }

    #[test]
    fn parses_autocomplete_set_option() {
        assert_eq!(
            parse(":set ac").unwrap(),
            ExCommand::Set(vec![SetOption::Autocomplete(OptionToggle::Enable)])
        );
        assert_eq!(
            parse(":set noautocomplete").unwrap(),
            ExCommand::Set(vec![SetOption::Autocomplete(OptionToggle::Disable)])
        );
        assert_eq!(
            parse(":set complete!").unwrap(),
            ExCommand::Set(vec![SetOption::Autocomplete(OptionToggle::Toggle)])
        );
        assert_eq!(
            parse(":set ac?").unwrap(),
            ExCommand::Set(vec![SetOption::Query(SetOptionQuery::Autocomplete)])
        );
    }

    #[test]
    fn parses_splits_buffers_and_noh() {
        assert_eq!(
            parse(":sp").unwrap(),
            ExCommand::Split {
                vertical: false,
                path: None
            }
        );
        assert_eq!(
            parse(":split a.rs").unwrap(),
            ExCommand::Split {
                vertical: false,
                path: Some(PathBuf::from("a.rs"))
            }
        );
        assert_eq!(
            parse(":vsp").unwrap(),
            ExCommand::Split {
                vertical: true,
                path: None
            }
        );
        assert_eq!(
            parse(":vsplit b.rs").unwrap(),
            ExCommand::Split {
                vertical: true,
                path: Some(PathBuf::from("b.rs"))
            }
        );
        assert_eq!(parse(":bn").unwrap(), ExCommand::BufferNext);
        assert_eq!(parse(":bnext").unwrap(), ExCommand::BufferNext);
        assert_eq!(parse(":bp").unwrap(), ExCommand::BufferPrev);
        assert_eq!(parse(":bprev").unwrap(), ExCommand::BufferPrev);
        assert_eq!(parse(":ls").unwrap(), ExCommand::BufferList);
        assert_eq!(parse(":buffers").unwrap(), ExCommand::BufferList);
        assert_eq!(parse(":noh").unwrap(), ExCommand::NoHighlight);
        assert_eq!(parse(":nohlsearch").unwrap(), ExCommand::NoHighlight);
        assert_eq!(parse(":Agents").unwrap(), ExCommand::OpenAgents);
        assert_eq!(parse(":agents").unwrap(), ExCommand::OpenAgents);
        assert_eq!(parse(":AgentStop").unwrap(), ExCommand::AgentStop);
        assert_eq!(parse(":agentstop").unwrap(), ExCommand::AgentStop);
        assert_eq!(parse(":Assist").unwrap(), ExCommand::OpenCodeAssist);
        assert_eq!(parse(":assist").unwrap(), ExCommand::OpenCodeAssist);
        assert_eq!(parse(":CodeAssist").unwrap(), ExCommand::OpenCodeAssist);
        assert_eq!(parse(":codeassist").unwrap(), ExCommand::OpenCodeAssist);
        assert_eq!(parse(":Skills").unwrap(), ExCommand::OpenSkills);
        assert_eq!(parse(":skills").unwrap(), ExCommand::OpenSkills);
        assert!(matches!(
            parse(":Assist!"),
            Err(ExError::InvalidArgument(_))
        ));
        assert!(matches!(
            parse(":Assist extra"),
            Err(ExError::InvalidArgument(_))
        ));
        assert!(matches!(
            parse(":Skills!"),
            Err(ExError::InvalidArgument(_))
        ));
        assert!(matches!(
            parse(":Skills extra"),
            Err(ExError::InvalidArgument(_))
        ));
    }

    #[test]
    fn rejects_empty_and_unknown_commands() {
        assert!(matches!(parse(""), Err(ExError::EmptyCommand)));
        assert!(matches!(parse("   "), Err(ExError::EmptyCommand)));
        assert!(matches!(parse(":"), Err(ExError::EmptyCommand)));
        assert!(matches!(parse(" :  "), Err(ExError::EmptyCommand)));
        assert!(matches!(parse(":foobar"), Err(ExError::UnknownCommand(_))));
        assert!(matches!(
            parse(":writefoo"),
            Err(ExError::UnknownCommand(_))
        ));
        assert!(matches!(parse(":%q"), Err(ExError::InvalidRange(_))));
    }
}
