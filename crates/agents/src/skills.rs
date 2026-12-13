//! Local `SKILL.md` discovery, zero-dependency YAML frontmatter parsing, slash-command
//! routing, and prompt injection for Vimrs AI Team & Code Assist.
//!
//! # Discovery Precedence (Highest -> Lowest)
//! 1. Workspace roots: `<ws>/.agents/skills`, `<ws>/skills`, `<ws>/.claude/skills`,
//!    `<ws>/.gemini/skills`, `<ws>/.codex/skills`, `<ws>/.opencode/skills`
//! 2. User global roots: `~/.agents/skills`, `~/.claude/skills`, `~/.gemini/skills`,
//!    `~/.gemini/config/skills`, `~/.codex/skills`, `~/.opencode/skills`,
//!    `~/.config/opencode/skills`
//!
//! When two roots define a skill with the same case-insensitive `name`, the higher-precedence
//! root wins so project-local overrides beat global skills cleanly.
//!
//! # Guarantees
//! - Zero new external crate dependencies (pure-Rust YAML frontmatter parser).
//! - Zero `unsafe`, zero `unwrap`/`expect` in library code, zero `egui` deps, 0% idle CPU.
//! - Follows symlinked skill directories and handles real-world `SKILL.md` edge cases
//!   (UTF-8 BOM, leading blank lines before `---`, quoted values, YAML `>` / `|` block
//!   scalars, nested `metadata:` maps, and `<skill-dir>` path substitution).

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::team::TeamMode;

/// Maximum raw `SKILL.md` file size read from disk (256 KiB) to protect RAM.
pub const MAX_SKILL_FILE_BYTES: u64 = 256 * 1024;

/// Maximum per-skill body bytes injected into an agent prompt (32 KiB).
pub const MAX_SKILL_BODY_BYTES: usize = 32 * 1024;

/// Scope where a discovered local skill originated.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillScope {
    /// Discovered inside the active workspace repository (highest precedence).
    Workspace,
    /// Discovered inside the user's home configuration directories.
    User,
    /// Discovered from a caller-supplied custom root directory.
    Custom,
}

impl SkillScope {
    /// Canonical lowercase scope label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Workspace => "workspace",
            Self::User => "user",
            Self::Custom => "custom",
        }
    }
}

impl fmt::Display for SkillScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Parsed frontmatter and filesystem provenance for a local `SKILL.md` skill.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillMeta {
    /// Canonical skill name used for `/skill` invocation (e.g. `"at-commit"`, `"hallmark"`).
    pub name: String,
    /// Concise human-readable description shown in pickers and autocomplete.
    pub description: String,
    /// Optional argument usage hint from `argument-hint:` (e.g. `"[<language>]"`).
    pub argument_hint: Option<String>,
    /// Optional semantic version string from `version:` or `metadata.version`.
    pub version: Option<String>,
    /// Optional extra key-value pairs parsed from frontmatter `metadata:`.
    pub metadata: BTreeMap<String, String>,
    /// Discovery scope (`Workspace`, `User`, or `Custom`).
    pub scope: SkillScope,
    /// Short display label for the root directory (e.g. `"~/.agents/skills"`, `".agents/skills"`).
    pub source_label: String,
    /// Directory containing `SKILL.md` (and optional `references/` or `scripts/`).
    pub dir: PathBuf,
    /// Full path to the `SKILL.md` file.
    pub skill_file: PathBuf,
}

/// Fully loaded local skill consisting of [`SkillMeta`] and Markdown instructions body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skill {
    /// Parsed frontmatter and source metadata.
    pub meta: SkillMeta,
    /// Markdown instructions body following the frontmatter block.
    pub body: String,
}

impl Skill {
    /// Canonical skill name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.meta.name
    }

    /// Skill description text.
    #[must_use]
    pub fn description(&self) -> &str {
        &self.meta.description
    }

    /// Returns the skill body with `<skill-dir>` placeholders expanded to the concrete skill
    /// directory path and truncated safely to [`MAX_SKILL_BODY_BYTES`] on a UTF-8 boundary.
    #[must_use]
    pub fn rendered_body(&self) -> String {
        let dir_str = self.meta.dir.to_string_lossy();
        let expanded = self.body.replace("<skill-dir>", &dir_str);
        truncate_utf8_bytes(&expanded, MAX_SKILL_BODY_BYTES)
    }
}

/// Output of scanning one or more skill root directories.
#[derive(Clone, Debug, Default)]
pub struct SkillDiscoveryReport {
    /// Deduplicated skills sorted by name (higher-precedence roots win on duplicates).
    pub skills: Vec<Skill>,
    /// Root directories that existed and were scanned.
    pub scanned_roots: Vec<PathBuf>,
    /// Non-fatal warnings encountered while scanning or parsing individual skills.
    pub warnings: Vec<String>,
}

/// In-memory index of locally installed `SKILL.md` skills with search and reload support.
#[derive(Clone, Debug, Default)]
pub struct SkillRegistry {
    skills: Vec<Skill>,
    by_lower_name: BTreeMap<String, usize>,
    scanned_roots: Vec<PathBuf>,
    warnings: Vec<String>,
}

impl SkillRegistry {
    /// Discovers local skills from workspace and user directories in precedence order.
    #[must_use]
    pub fn discover(workspace_root: Option<&Path>) -> Self {
        let roots = Self::default_search_roots(workspace_root);
        let report = Self::discover_with_roots(&roots);
        Self::from_report(report)
    }

    /// Builds a [`SkillRegistry`] directly from a [`SkillDiscoveryReport`].
    #[must_use]
    pub fn from_report(report: SkillDiscoveryReport) -> Self {
        let mut by_lower_name = BTreeMap::new();
        for (idx, skill) in report.skills.iter().enumerate() {
            by_lower_name.insert(skill.meta.name.to_lowercase(), idx);
        }
        Self {
            skills: report.skills,
            by_lower_name,
            scanned_roots: report.scanned_roots,
            warnings: report.warnings,
        }
    }

    /// Returns the default skill discovery roots ordered from highest to lowest precedence.
    #[must_use]
    pub fn default_search_roots(
        workspace_root: Option<&Path>,
    ) -> Vec<(SkillScope, String, PathBuf)> {
        let mut roots = Vec::new();
        if let Some(ws) = workspace_root {
            for rel in [
                ".agents/skills",
                "skills",
                ".claude/skills",
                ".gemini/skills",
                ".codex/skills",
                ".opencode/skills",
            ] {
                roots.push((SkillScope::Workspace, rel.to_string(), ws.join(rel)));
            }
        }

        if let Some(home) = user_home_dir() {
            let user_entries: [(&str, &[&str]); 7] = [
                ("~/.agents/skills", &[".agents", "skills"]),
                ("~/.claude/skills", &[".claude", "skills"]),
                ("~/.gemini/skills", &[".gemini", "skills"]),
                ("~/.gemini/config/skills", &[".gemini", "config", "skills"]),
                ("~/.codex/skills", &[".codex", "skills"]),
                ("~/.opencode/skills", &[".opencode", "skills"]),
                (
                    "~/.config/opencode/skills",
                    &[".config", "opencode", "skills"],
                ),
            ];
            for (label, parts) in user_entries {
                let mut path = home.clone();
                for part in parts {
                    path.push(part);
                }
                roots.push((SkillScope::User, label.to_string(), path));
            }
        }

        roots
    }

    /// Scans an explicit ordered list of `(scope, source_label, root_dir)` directories.
    ///
    /// Earlier entries take precedence over later entries when two skills share a name.
    /// Follows symlinked skill directories cleanly and never fails the entire scan if one
    /// file is unreadable or malformed.
    #[must_use]
    pub fn discover_with_roots(roots: &[(SkillScope, String, PathBuf)]) -> SkillDiscoveryReport {
        let mut report = SkillDiscoveryReport::default();
        let mut seen_names: HashSet<String> = HashSet::new();
        let mut seen_dirs: HashSet<PathBuf> = HashSet::new();

        for (scope, source_label, root_dir) in roots {
            let Ok(meta) = fs::metadata(root_dir) else {
                continue;
            };
            if !meta.is_dir() {
                continue;
            }
            let canonical_root = fs::canonicalize(root_dir).unwrap_or_else(|_| root_dir.clone());
            if !seen_dirs.insert(canonical_root) {
                continue;
            }
            report.scanned_roots.push(root_dir.clone());

            let entries = match fs::read_dir(root_dir) {
                Ok(rd) => rd,
                Err(err) => {
                    report.warnings.push(format!(
                        "unable to read skill directory '{}': {err}",
                        root_dir.display()
                    ));
                    continue;
                }
            };

            let mut child_paths: Vec<PathBuf> = Vec::new();
            for entry in entries.flatten() {
                child_paths.push(entry.path());
            }
            child_paths.sort();

            for entry_path in child_paths {
                // Use `fs::metadata` (not `symlink_metadata`) so symlinked skill dirs work!
                let Ok(child_meta) = fs::metadata(&entry_path) else {
                    continue;
                };
                if !child_meta.is_dir() {
                    continue;
                }

                let Some(skill_file) = find_skill_markdown_file(&entry_path) else {
                    continue;
                };
                let fallback_name = entry_path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("skill");

                match read_and_parse_skill_file(
                    &skill_file,
                    fallback_name,
                    *scope,
                    source_label.clone(),
                ) {
                    Ok(skill) => {
                        let key = skill.meta.name.to_lowercase();
                        if seen_names.insert(key) {
                            report.skills.push(skill);
                        }
                    }
                    Err(reason) => {
                        report.warnings.push(format!(
                            "skipped skill '{}': {reason}",
                            skill_file.display()
                        ));
                    }
                }
            }
        }

        report.skills.sort_by_key(|a| a.meta.name.to_lowercase());
        report
    }

    /// Re-scans workspace and user skill directories in place and returns the total skill count.
    pub fn reload(&mut self, workspace_root: Option<&Path>) -> usize {
        *self = Self::discover(workspace_root);
        self.skills.len()
    }

    /// Returns all discovered skills sorted alphabetically by name.
    #[must_use]
    pub fn list(&self) -> &[Skill] {
        &self.skills
    }

    /// Returns `true` if no skills were discovered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.skills.is_empty()
    }

    /// Returns the number of discovered skills.
    #[must_use]
    pub fn len(&self) -> usize {
        self.skills.len()
    }

    /// Looks up a skill by case-insensitive name.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&Skill> {
        let idx = *self.by_lower_name.get(&name.trim().to_lowercase())?;
        self.skills.get(idx)
    }

    /// Searches skills matching `query` across name, description, and source label.
    ///
    /// Exact and prefix name matches are ranked ahead of substring matches in name or description.
    #[must_use]
    pub fn search(&self, query: &str) -> Vec<&Skill> {
        let needle = query.trim().trim_start_matches('/').to_lowercase();
        if needle.is_empty() {
            return self.skills.iter().collect();
        }

        let mut scored: Vec<(u8, &Skill)> = Vec::new();
        for skill in &self.skills {
            let name_low = skill.meta.name.to_lowercase();
            let desc_low = skill.meta.description.to_lowercase();
            let src_low = skill.meta.source_label.to_lowercase();

            let rank = if name_low == needle {
                Some(0)
            } else if name_low.starts_with(&needle) {
                Some(1)
            } else if name_low.contains(&needle) {
                Some(2)
            } else if desc_low.contains(&needle) || src_low.contains(&needle) {
                Some(3)
            } else {
                None
            };

            if let Some(r) = rank {
                scored.push((r, skill));
            }
        }

        scored.sort_by(|(ra, a), (rb, b)| {
            ra.cmp(rb)
                .then_with(|| a.meta.name.to_lowercase().cmp(&b.meta.name.to_lowercase()))
        });
        scored.into_iter().map(|(_, s)| s).collect()
    }

    /// Non-fatal discovery or frontmatter parsing warnings.
    #[must_use]
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Existing skill root directories that were scanned.
    #[must_use]
    pub fn scanned_roots(&self) -> &[PathBuf] {
        &self.scanned_roots
    }
}

/// Kind of entry returned by [`autocomplete_slash`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlashCompletionKind {
    /// Built-in AI Team slash command (`/mode`, `/connect`, `/stop`, `/clear`, `/skills`, `/help`).
    Builtin,
    /// Locally discovered `SKILL.md` skill (`/<skill-name>`).
    Skill,
}

/// Single autocomplete suggestion for `/...` composer popups.
#[derive(Clone, Debug)]
pub struct SlashCompletion<'a> {
    /// Command token without leading `/` (e.g. `"mode"`, `"at-commit"`).
    pub command: String,
    /// Short human-readable summary shown beside the command.
    pub description: String,
    /// Optional usage hint (e.g. `"<chat|lead|debate|parallel>"` or `"[<language>]"`).
    pub argument_hint: Option<String>,
    /// Source badge label (`"built-in"`, `"~/.agents/skills"`, `".agents/skills"`).
    pub source_label: String,
    /// Built-in command vs local skill.
    pub kind: SlashCompletionKind,
    /// Reference to the underlying [`Skill`] when `kind == SlashCompletionKind::Skill`.
    pub skill: Option<&'a Skill>,
}

/// Parsed slash command from the AI Team composer or command palette.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SlashCommand {
    /// Invoke a discovered local skill by canonical name with optional arguments.
    InvokeSkill {
        /// Canonical skill name from [`SkillRegistry`].
        name: String,
        /// Remainder of the input line after the skill name.
        args: String,
    },
    /// Switch active channel/team orchestration mode (`/mode chat|lead|debate|parallel|pipeline`).
    Mode(TeamMode),
    /// Connect a named agent or all compliant team members (`/connect [agent]`).
    Connect(Option<String>),
    /// Immediately halt all running agents (`/stop`).
    Stop,
    /// Clear the active channel timeline (`/clear`).
    Clear,
    /// Open or list discovered local skills (`/skills`).
    Skills,
    /// Display slash-command & mention help (`/help`).
    Help,
    /// Unrecognized slash command (neither built-in nor a discovered skill).
    Unknown {
        /// Raw command token without leading `/`.
        name: String,
        /// Remaining argument string.
        args: String,
    },
}

const BUILTIN_SLASH_SPECS: [(&str, &str, Option<&str>); 7] = [
    (
        "mode",
        "Switch team mode (chat, lead, debate, parallel, pipeline)",
        Some("<chat|lead|debate|parallel|pipeline>"),
    ),
    (
        "connect",
        "Connect all agents or a specific member",
        Some("[agent]"),
    ),
    ("stop", "Stop all active agent turns immediately", None),
    ("clear", "Clear messages in the current channel", None),
    ("skills", "Browse and reload local SKILL.md skills", None),
    (
        "skill",
        "Invoke a local skill by name",
        Some("<name> [args]"),
    ),
    ("help", "Show available slash commands and @mentions", None),
];

/// Parsed local skill invocation, supporting both plain `/<skill> [args]` and
/// mention-targeted `@agent [@agent2 ...] /<skill> [args]` syntax.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedSkillInvocation {
    /// Verbatim leading `@mention` prefix (e.g. `"@codex"`, `"@coder @reviewer"`),
    /// or empty when the input started directly with `/`.
    pub mention_prefix: String,
    /// Individual cleaned leading `@mention` tokens in order (e.g. `["@codex"]`).
    pub leading_mentions: Vec<String>,
    /// Canonical skill name from [`SkillRegistry`].
    pub skill_name: String,
    /// User arguments following the `/<skill>` token (trimmed).
    pub args: String,
}

impl ParsedSkillInvocation {
    /// Returns `true` if one or more leading `@mentions` targeted specific agent(s).
    #[must_use]
    pub fn has_leading_mentions(&self) -> bool {
        !self.leading_mentions.is_empty()
    }

    /// Formats the message text for [`crate::TeamRoom`] dispatch, preserving any leading
    /// `@mentions` so target routing sends the skill strictly to the mentioned agent(s).
    #[must_use]
    pub fn dispatch_text(&self) -> String {
        let body = if self.args.is_empty() {
            format!(
                "Apply local skill /{} to the current request.",
                self.skill_name
            )
        } else {
            self.args.clone()
        };
        if self.mention_prefix.is_empty() {
            body
        } else {
            format!("{} {body}", self.mention_prefix)
        }
    }

    /// Renders this invocation's `<skill ...>` prompt injection block from `registry`,
    /// using only the clean user arguments (without duplicating leading `@mentions`).
    #[must_use]
    pub fn render_injection(&self, registry: &SkillRegistry) -> Option<String> {
        let skill = registry.get(&self.skill_name)?;
        Some(render_skill_injection(&[skill], &self.args))
    }
}

/// Parses either a plain `/<skill> [args]` (or `/skill <name> [args]`) or an embedded
/// mention-targeted `@agent [@agent2 ...] /<skill> [args]` invocation against `registry`.
///
/// Only matches known skills registered in `registry` when preceded by leading `@mentions`,
/// so URLs (`https://example.com/at-review`), Unix paths (`/usr/bin/env`), scoped package
/// names (`@types/node`), and non-leading slashes (`@codex check /at-review`) are never
/// falsely interpreted as skill invocations.
#[must_use]
pub fn parse_embedded_skill_invocation(
    input: &str,
    registry: &SkillRegistry,
) -> Option<ParsedSkillInvocation> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }

    let (after_mentions_idx, leading_mentions) = scan_leading_mentions(trimmed);
    let mention_prefix = trimmed[..after_mentions_idx].trim_end().to_string();
    let remainder = &trimmed[after_mentions_idx..];

    // If leading `@mentions` were present, require whitespace between the last mention and `/`.
    if !leading_mentions.is_empty() {
        let ws_len = remainder.len() - remainder.trim_start().len();
        if ws_len == 0 {
            return None;
        }
    }

    let slash_part = remainder.trim_start();
    let rest = slash_part.strip_prefix('/')?;
    if rest.is_empty() {
        return None;
    }

    let (cmd_raw, args_raw) = split_first_token(rest);
    if cmd_raw.is_empty() || cmd_raw.contains('/') {
        return None;
    }
    let cmd_lower = cmd_raw.to_ascii_lowercase();
    let args = args_raw.trim();

    if cmd_lower == "skill" {
        if args.is_empty() {
            return None;
        }
        let (skill_tok, skill_args) = split_first_token(args);
        if skill_tok.is_empty() || skill_tok.contains('/') {
            return None;
        }
        let skill = registry.get(skill_tok)?;
        return Some(ParsedSkillInvocation {
            mention_prefix,
            leading_mentions,
            skill_name: skill.meta.name.clone(),
            args: skill_args.trim().to_string(),
        });
    }

    // For plain `/...` lines (no leading mentions), built-in commands take precedence so
    // `/mode debate`, `/stop`, `/clear`, `/connect`, `/skills`, `/help` are not shadowed.
    if leading_mentions.is_empty() {
        match cmd_lower.as_str() {
            "stop" | "clear" | "skills" | "help" | "connect" => return None,
            "mode" if parse_team_mode_token(args).is_some() => return None,
            _ => {}
        }
    }

    let skill = registry.get(cmd_raw)?;
    Some(ParsedSkillInvocation {
        mention_prefix,
        leading_mentions,
        skill_name: skill.meta.name.clone(),
        args: args.to_string(),
    })
}

/// Locates an active `/...` token being typed at the end of `input`, either at the start
/// of the line (`"/at-r"`) or immediately after one or more leading `@mentions`
/// (`"@codex /at-r"`, `"@coder @reviewer /"`).
///
/// Returns `Some((slash_byte_offset, token_after_slash, after_mentions))` while the user
/// is still typing the command/skill token (no whitespace or nested `/` after `/`), or
/// `None` otherwise.
#[must_use]
pub fn active_slash_token(input: &str) -> Option<(usize, &str, bool)> {
    let leading_ws = input.len() - input.trim_start().len();
    let trimmed_start = &input[leading_ws..];

    if let Some(after_slash) = trimmed_start.strip_prefix('/') {
        if !after_slash.chars().any(char::is_whitespace) && !after_slash.contains('/') {
            return Some((leading_ws, after_slash, false));
        }
        return None;
    }

    if trimmed_start.starts_with('@') {
        let (after_mentions_idx, mentions) = scan_leading_mentions(trimmed_start);
        if mentions.is_empty() {
            return None;
        }
        let remainder = &trimmed_start[after_mentions_idx..];
        let ws_len = remainder.len() - remainder.trim_start().len();
        if ws_len == 0 {
            return None;
        }
        let candidate = &remainder[ws_len..];
        if let Some(after_slash) = candidate.strip_prefix('/') {
            if !after_slash.chars().any(char::is_whitespace) && !after_slash.contains('/') {
                let slash_idx = leading_ws + after_mentions_idx + ws_len;
                return Some((slash_idx, after_slash, true));
            }
        }
    }

    None
}

/// Parses a `/...` composer command or mention-targeted `@agent /<skill> [args]` invocation
/// against built-in commands and `registry`.
///
/// - Plain `/...` lines parse built-in commands (`/mode`, `/connect`, `/stop`, `/clear`,
///   `/skills`, `/skill`, `/help`), registered local skills (`/<skill-name>`), or
///   [`SlashCommand::Unknown`].
/// - Leading `@mention` lines (e.g. `@codex /at-review check this diff`) match registered
///   local skills via [`parse_embedded_skill_invocation`] and preserve the leading `@mentions`
///   inside [`SlashCommand::InvokeSkill::args`] so target routing is never lost. Unrecognized
///   tokens or paths/URLs after `@mentions` return `None` (normal chat message).
/// - Returns `None` for normal chat messages.
#[must_use]
pub fn parse_slash_command(input: &str, registry: &SkillRegistry) -> Option<SlashCommand> {
    let trimmed = input.trim();
    if trimmed.starts_with('@') {
        let inv = parse_embedded_skill_invocation(trimmed, registry)?;
        let preserved_args = if inv.args.is_empty() {
            inv.mention_prefix
        } else {
            format!("{} {}", inv.mention_prefix, inv.args)
        };
        return Some(SlashCommand::InvokeSkill {
            name: inv.skill_name,
            args: preserved_args,
        });
    }

    let rest = trimmed.strip_prefix('/')?;
    if rest.is_empty() {
        return None;
    }

    let (cmd_raw, args_raw) = split_first_token(rest);
    let cmd_lower = cmd_raw.to_ascii_lowercase();
    let args = args_raw.trim().to_string();

    match cmd_lower.as_str() {
        "stop" => return Some(SlashCommand::Stop),
        "clear" => return Some(SlashCommand::Clear),
        "skills" => return Some(SlashCommand::Skills),
        "help" => return Some(SlashCommand::Help),
        "connect" => {
            let target = (!args.is_empty()).then_some(args);
            return Some(SlashCommand::Connect(target));
        }
        "mode" => {
            if let Some(mode) = parse_team_mode_token(&args) {
                return Some(SlashCommand::Mode(mode));
            }
            return Some(SlashCommand::Unknown {
                name: cmd_raw.to_string(),
                args,
            });
        }
        "skill" => {
            if args.is_empty() {
                return Some(SlashCommand::Skills);
            }
            let (skill_tok, skill_args) = split_first_token(&args);
            if let Some(skill) = registry.get(skill_tok) {
                return Some(SlashCommand::InvokeSkill {
                    name: skill.meta.name.clone(),
                    args: skill_args.trim().to_string(),
                });
            }
            return Some(SlashCommand::Unknown {
                name: skill_tok.to_string(),
                args: skill_args.trim().to_string(),
            });
        }
        _ => {}
    }

    if let Some(skill) = registry.get(cmd_raw) {
        return Some(SlashCommand::InvokeSkill {
            name: skill.meta.name.clone(),
            args,
        });
    }

    Some(SlashCommand::Unknown {
        name: cmd_raw.to_string(),
        args,
    })
}

/// Computes slash-command and local-skill autocomplete suggestions for `prefix`
/// (with or without a leading `/`).
#[must_use]
pub fn autocomplete_slash<'a>(
    prefix: &str,
    registry: &'a SkillRegistry,
) -> Vec<SlashCompletion<'a>> {
    let needle = prefix.trim().trim_start_matches('/').to_lowercase();
    let mut results: Vec<(u8, SlashCompletion<'a>)> = Vec::new();

    for (cmd, desc, hint) in BUILTIN_SLASH_SPECS {
        let rank = if needle.is_empty() || cmd.starts_with(&needle) {
            Some(0)
        } else if cmd.contains(&needle) || desc.to_lowercase().contains(&needle) {
            Some(2)
        } else {
            None
        };
        if let Some(r) = rank {
            results.push((
                r,
                SlashCompletion {
                    command: cmd.to_string(),
                    description: desc.to_string(),
                    argument_hint: hint.map(ToString::to_string),
                    source_label: "built-in".to_string(),
                    kind: SlashCompletionKind::Builtin,
                    skill: None,
                },
            ));
        }
    }

    for skill in registry.search(&needle) {
        let name_low = skill.meta.name.to_lowercase();
        let rank = if needle.is_empty() || name_low.starts_with(&needle) {
            1
        } else {
            3
        };
        results.push((
            rank,
            SlashCompletion {
                command: skill.meta.name.clone(),
                description: skill.meta.description.clone(),
                argument_hint: skill.meta.argument_hint.clone(),
                source_label: skill.meta.source_label.clone(),
                kind: SlashCompletionKind::Skill,
                skill: Some(skill),
            },
        ));
    }

    results.sort_by(|(ra, a), (rb, b)| {
        ra.cmp(rb)
            .then_with(|| a.command.to_lowercase().cmp(&b.command.to_lowercase()))
    });
    results.into_iter().map(|(_, item)| item).collect()
}

/// Parses a raw `SKILL.md` document (with optional YAML frontmatter) into a [`Skill`].
///
/// Handles:
/// - Leading UTF-8 BOM (`\u{feff}`) and leading blank lines before `---`
/// - Quoted (`"..."`, `'...'`) and unquoted scalar values
/// - YAML folded (`>`, `>-`, `>+`) and literal (`|`, `|-`, `|+`) indented block scalars
/// - Nested `metadata:` key-value maps (including keys with `/` like `opencode/slash`)
/// - Graceful fallback to `fallback_name` when `name:` is absent
///
/// # Errors
///
/// Returns a diagnostic string if the document is completely empty or has an unterminated
/// frontmatter block.
pub fn parse_skill_markdown(
    raw: &str,
    fallback_name: &str,
    scope: SkillScope,
    source_label: String,
    skill_file: PathBuf,
) -> Result<Skill, String> {
    let cleaned = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let normalized = cleaned.replace("\r\n", "\n").replace('\r', "\n");
    if normalized.trim().is_empty() {
        return Err("SKILL.md is empty".to_string());
    }

    let (frontmatter, body) = split_frontmatter(&normalized)?;
    let mut name: Option<String> = None;
    let mut description = String::new();
    let mut argument_hint: Option<String> = None;
    let mut version: Option<String> = None;
    let mut metadata: BTreeMap<String, String> = BTreeMap::new();

    if let Some(fm) = frontmatter {
        let parsed = parse_frontmatter_map(fm);
        name = parsed
            .scalars
            .get("name")
            .cloned()
            .filter(|s| !s.trim().is_empty());
        if let Some(desc) = parsed.scalars.get("description") {
            description = desc.trim().to_string();
        }
        argument_hint = parsed
            .scalars
            .get("argument-hint")
            .or_else(|| parsed.scalars.get("argument_hint"))
            .cloned()
            .filter(|s| !s.trim().is_empty());
        version = parsed
            .scalars
            .get("version")
            .cloned()
            .filter(|s| !s.trim().is_empty());
        metadata = parsed.metadata;
        if version.is_none() {
            version = metadata
                .get("version")
                .cloned()
                .filter(|s| !s.trim().is_empty());
        }
    }

    let final_name = name
        .unwrap_or_else(|| fallback_name.trim().to_string())
        .trim()
        .to_string();
    if final_name.is_empty() {
        return Err("skill name could not be determined".to_string());
    }

    if description.is_empty() {
        description = infer_description_from_body(body);
    }

    let dir = skill_file
        .parent()
        .map_or_else(PathBuf::new, Path::to_path_buf);

    Ok(Skill {
        meta: SkillMeta {
            name: final_name,
            description,
            argument_hint,
            version,
            metadata,
            scope,
            source_label,
            dir,
            skill_file,
        },
        body: body.trim().to_string(),
    })
}

/// Renders one or more active [`Skill`]s and optional `user_args` into a structured prompt
/// injection block ready for [`crate::PromptExtras::skill_blocks`] or ACP agent dispatch.
#[must_use]
pub fn render_skill_injection(skills: &[&Skill], user_args: &str) -> String {
    if skills.is_empty() {
        return user_args.trim().to_string();
    }

    let mut sections = Vec::with_capacity(skills.len() + 1);
    for skill in skills {
        let dir_display = skill.meta.dir.display();
        let body = skill.rendered_body();
        sections.push(format!(
            "<skill name=\"{}\" source=\"{}\" dir=\"{}\">\n{}\n</skill>",
            skill.meta.name, skill.meta.source_label, dir_display, body
        ));
    }

    let trimmed_args = user_args.trim();
    if !trimmed_args.is_empty() {
        sections.push(format!("User arguments:\n{trimmed_args}"));
    }

    sections.join("\n\n")
}

fn find_skill_markdown_file(dir: &Path) -> Option<PathBuf> {
    for candidate in ["SKILL.md", "skill.md", "Skill.md"] {
        let path = dir.join(candidate);
        if fs::metadata(&path).is_ok_and(|m| m.is_file()) {
            return Some(path);
        }
    }
    None
}

fn read_and_parse_skill_file(
    skill_file: &Path,
    fallback_name: &str,
    scope: SkillScope,
    source_label: String,
) -> Result<Skill, String> {
    let file_meta = fs::metadata(skill_file).map_err(|err| format!("metadata error: {err}"))?;
    if file_meta.len() > MAX_SKILL_FILE_BYTES {
        return Err(format!(
            "file exceeds max size ({} > {} bytes)",
            file_meta.len(),
            MAX_SKILL_FILE_BYTES
        ));
    }
    let raw = fs::read_to_string(skill_file).map_err(|err| format!("read error: {err}"))?;
    parse_skill_markdown(
        &raw,
        fallback_name,
        scope,
        source_label,
        skill_file.to_path_buf(),
    )
}

fn user_home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    }
}

fn split_first_token(s: &str) -> (&str, &str) {
    match s.find(char::is_whitespace) {
        Some(idx) => (&s[..idx], &s[idx..]),
        None => (s, ""),
    }
}

fn scan_leading_mentions(s: &str) -> (usize, Vec<String>) {
    let mut cursor = 0usize;
    let mut mentions = Vec::new();

    loop {
        let rest = &s[cursor..];
        let ws_len = rest.len() - rest.trim_start().len();
        let after_ws = &rest[ws_len..];
        if !after_ws.starts_with('@') {
            break;
        }
        let (tok, _) = split_first_token(after_ws);
        if !is_valid_leading_mention_token(tok) {
            break;
        }
        let cleaned = tok.trim_end_matches([',', ':', ';', '.', '!', '?']);
        mentions.push(cleaned.to_string());
        cursor += ws_len + tok.len();
    }

    (cursor, mentions)
}

fn is_valid_leading_mention_token(tok: &str) -> bool {
    let Some(handle) = tok.strip_prefix('@') else {
        return false;
    };
    let core = handle.trim_end_matches([',', ':', ';', '.', '!', '?']);
    if core.is_empty() || core.contains('/') || core.contains('@') {
        return false;
    }
    core.chars()
        .any(|c| c.is_alphanumeric() || c == '_' || c == '-' || !c.is_ascii())
}

fn parse_team_mode_token(token: &str) -> Option<TeamMode> {
    match token.trim().to_ascii_lowercase().as_str() {
        "chat" | "manual" => Some(TeamMode::Chat),
        "lead" | "lead_workers" => Some(TeamMode::Lead),
        "debate" => Some(TeamMode::Debate),
        "parallel" => Some(TeamMode::Parallel),
        "pipeline" | "structured_pipeline" => Some(TeamMode::StructuredPipeline),
        _ => None,
    }
}

fn split_frontmatter(doc: &str) -> Result<(Option<&str>, &str), String> {
    // Skip leading blank lines before checking for opening `---` delimiter.
    let mut offset = 0usize;
    for line in doc.split_inclusive('\n') {
        if line.trim().is_empty() {
            offset += line.len();
        } else {
            break;
        }
    }

    let rest = &doc[offset..];
    let first_line_end = rest.find('\n').unwrap_or(rest.len());
    let first_line = rest[..first_line_end].trim();
    if first_line != "---" {
        return Ok((None, doc));
    }

    let fm_start = if first_line_end < rest.len() {
        offset + first_line_end + 1
    } else {
        return Err("unterminated YAML frontmatter (missing closing '---')".to_string());
    };

    let after_open = &doc[fm_start..];
    let mut cursor = 0usize;
    for line in after_open.split_inclusive('\n') {
        let trimmed = line.trim();
        if trimmed == "---" || trimmed == "..." {
            let fm_slice = &after_open[..cursor];
            let body_slice = &after_open[cursor + line.len()..];
            return Ok((Some(fm_slice), body_slice));
        }
        cursor += line.len();
    }

    Err("unterminated YAML frontmatter (missing closing '---')".to_string())
}

struct ParsedFrontmatter {
    scalars: BTreeMap<String, String>,
    metadata: BTreeMap<String, String>,
}

#[derive(Clone, Copy)]
enum BlockStyle {
    Folded,
    Literal,
}

fn parse_frontmatter_map(fm: &str) -> ParsedFrontmatter {
    let lines: Vec<&str> = fm.lines().collect();
    let mut scalars: BTreeMap<String, String> = BTreeMap::new();
    let mut metadata: BTreeMap<String, String> = BTreeMap::new();

    let mut idx = 0usize;
    while idx < lines.len() {
        let line = lines[idx];
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            idx += 1;
            continue;
        }

        // Ignore unexpected top-level indented lines.
        if indent_width(line) > 0 {
            idx += 1;
            continue;
        }

        let Some((raw_key, raw_val)) = line.split_once(':') else {
            idx += 1;
            continue;
        };
        let key = raw_key.trim().to_ascii_lowercase();
        let val = raw_val.trim();

        // Nested `metadata:` map (e.g., `opencode/slash: "true"`, `homepage: ...`).
        if key == "metadata" && val.is_empty() {
            idx += 1;
            while idx < lines.len() {
                let sub = lines[idx];
                if sub.trim().is_empty() || sub.trim().starts_with('#') {
                    idx += 1;
                    continue;
                }
                if indent_width(sub) == 0 {
                    break;
                }
                if let Some((mk, mv)) = sub.trim().split_once(':') {
                    let mk_clean = unquote_yaml_scalar(mk.trim());
                    let mv_clean = unquote_yaml_scalar(mv.trim());
                    if !mk_clean.is_empty() {
                        metadata.insert(mk_clean, mv_clean);
                    }
                }
                idx += 1;
            }
            continue;
        }

        // YAML block scalar (`>`, `>-`, `>+`, `|`, `|-`, `|+`).
        if let Some(style) = parse_block_scalar_indicator(val) {
            idx += 1;
            let (block_text, next_idx) = collect_block_scalar(&lines, idx, style);
            scalars.insert(key, block_text);
            idx = next_idx;
            continue;
        }

        // Skip other nested maps/lists cleanly without corrupting top-level fields.
        if val.is_empty() {
            idx += 1;
            while idx < lines.len() {
                let sub = lines[idx];
                if sub.trim().is_empty() || sub.trim().starts_with('#') {
                    idx += 1;
                    continue;
                }
                if indent_width(sub) == 0 {
                    break;
                }
                idx += 1;
            }
            continue;
        }

        scalars.insert(key, unquote_yaml_scalar(val));
        idx += 1;
    }

    ParsedFrontmatter { scalars, metadata }
}

fn indent_width(line: &str) -> usize {
    line.chars().take_while(|c| *c == ' ' || *c == '\t').count()
}

fn parse_block_scalar_indicator(val: &str) -> Option<BlockStyle> {
    match val {
        ">" | ">-" | ">+" => Some(BlockStyle::Folded),
        "|" | "|-" | "|+" => Some(BlockStyle::Literal),
        _ => None,
    }
}

fn collect_block_scalar(lines: &[&str], start: usize, style: BlockStyle) -> (String, usize) {
    let mut idx = start;
    let mut block_indent: Option<usize> = None;
    let mut raw_lines: Vec<String> = Vec::new();

    while idx < lines.len() {
        let line = lines[idx];
        if line.trim().is_empty() {
            raw_lines.push(String::new());
            idx += 1;
            continue;
        }
        let ind = indent_width(line);
        if ind == 0 {
            break;
        }
        let base = *block_indent.get_or_insert(ind);
        let stripped = strip_leading_indent(line, base);
        raw_lines.push(stripped.to_string());
        idx += 1;
    }

    while raw_lines.last().is_some_and(String::is_empty) {
        raw_lines.pop();
    }

    let rendered = match style {
        BlockStyle::Literal => raw_lines.join("\n"),
        BlockStyle::Folded => {
            let mut out = String::new();
            let mut prev_empty = true;
            for line in raw_lines {
                if line.is_empty() {
                    if !out.is_empty() && !out.ends_with('\n') {
                        out.push('\n');
                    }
                    prev_empty = true;
                } else {
                    if !out.is_empty() && !prev_empty {
                        out.push(' ');
                    }
                    out.push_str(line.trim_end());
                    prev_empty = false;
                }
            }
            out
        }
    };

    (rendered.trim().to_string(), idx)
}

fn strip_leading_indent(line: &str, count: usize) -> &str {
    let mut byte_idx = 0usize;
    for (removed, ch) in line.chars().enumerate() {
        if removed >= count || (ch != ' ' && ch != '\t') {
            break;
        }
        byte_idx += ch.len_utf8();
    }
    &line[byte_idx..]
}

fn unquote_yaml_scalar(val: &str) -> String {
    let trimmed = val.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        let inner = &trimmed[1..trimmed.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('t') => out.push('\t'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => out.push('\\'),
                }
            } else {
                out.push(ch);
            }
        }
        return out;
    }

    if trimmed.len() >= 2 && trimmed.starts_with('\'') && trimmed.ends_with('\'') {
        let inner = &trimmed[1..trimmed.len() - 1];
        return inner.replace("''", "'");
    }

    trimmed.to_string()
}

fn infer_description_from_body(body: &str) -> String {
    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with("```") {
            continue;
        }
        let cleaned = trimmed.trim_start_matches(['-', '*', '>']).trim();
        if !cleaned.is_empty() {
            return cleaned.chars().take(160).collect();
        }
    }
    String::new()
}

fn truncate_utf8_bytes(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut cut = max_bytes;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    format!(
        "{}\n\n[skill body truncated to {max_bytes} bytes]",
        &text[..cut]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_leading_blank_line_bom_quoted_and_folded_frontmatter() {
        // Real edge case from `~/.gemini/config/skills/mode/SKILL.md`: leading blank line before `---`.
        let mode_md = "\u{feff}\n---\nname: mode\ndescription: Select single, multi, team or auto agent orchestration mode.\n---\n\n# Agent Mode Manager\nBody text.";
        let skill = parse_skill_markdown(
            mode_md,
            "fallback",
            SkillScope::User,
            "~/.gemini/config/skills".to_string(),
            PathBuf::from("/home/user/.gemini/config/skills/mode/SKILL.md"),
        )
        .expect("parses mode skill with BOM and leading blank line");
        assert_eq!(skill.meta.name, "mode");
        assert_eq!(
            skill.meta.description,
            "Select single, multi, team or auto agent orchestration mode."
        );
        assert!(skill.body.contains("# Agent Mode Manager"));

        // Real edge case from `agent-reach/SKILL.md`: YAML folded `>` block + nested `metadata:`.
        let reach_md = r#"---
name: agent-reach
description: >
  Read-only access to platform content:
  search, read posts, and view comments.
argument-hint: "<url> | channels"
metadata:
  homepage: https://github.com/Panniantong/Agent-Reach
  version: "1.6.1"
  opencode/slash: "true"
---

# Agent Reach
Run `<skill-dir>/scripts/check.py` first.
"#;
        let reach = parse_skill_markdown(
            reach_md,
            "agent-reach",
            SkillScope::User,
            "~/.agents/skills".to_string(),
            PathBuf::from("/home/user/.agents/skills/agent-reach/SKILL.md"),
        )
        .expect("parses folded description and metadata");
        assert_eq!(reach.meta.name, "agent-reach");
        assert_eq!(
            reach.meta.description,
            "Read-only access to platform content: search, read posts, and view comments."
        );
        assert_eq!(
            reach.meta.argument_hint.as_deref(),
            Some("<url> | channels")
        );
        assert_eq!(reach.meta.version.as_deref(), Some("1.6.1"));
        assert_eq!(
            reach
                .meta
                .metadata
                .get("opencode/slash")
                .map(String::as_str),
            Some("true")
        );
        assert!(reach
            .rendered_body()
            .contains("/home/user/.agents/skills/agent-reach/scripts/check.py"));
    }

    #[test]
    fn parses_literal_block_scalar_and_double_quoted_escapes() {
        let md = r#"---
name: "custom-skill"
description: |
  Line one.
  Line two.
argument-hint: "[--fix] \"path\""
version: 2.0.0
---
Body instructions
"#;
        let skill = parse_skill_markdown(
            md,
            "fallback",
            SkillScope::Workspace,
            ".agents/skills".to_string(),
            PathBuf::from("/ws/.agents/skills/custom-skill/SKILL.md"),
        )
        .expect("parses literal block");
        assert_eq!(skill.meta.name, "custom-skill");
        assert_eq!(skill.meta.description, "Line one.\nLine two.");
        assert_eq!(
            skill.meta.argument_hint.as_deref(),
            Some("[--fix] \"path\"")
        );
        assert_eq!(skill.meta.version.as_deref(), Some("2.0.0"));
    }

    #[test]
    fn workspace_precedence_overrides_user_and_follows_symlinks() {
        let ws_root = tempfile::tempdir().expect("ws tempdir");
        let user_root = tempfile::tempdir().expect("user tempdir");
        let external_skill = tempfile::tempdir().expect("ext skill tempdir");

        let ws_skills = ws_root.path().join(".agents/skills");
        let user_skills = user_root.path().join(".agents/skills");
        fs::create_dir_all(ws_skills.join("at-commit")).expect("mkdir ws at-commit");
        fs::create_dir_all(user_skills.join("at-commit")).expect("mkdir user at-commit");
        fs::create_dir_all(user_skills.join("hallmark")).expect("mkdir user hallmark");
        fs::create_dir_all(external_skill.path().join("linked-skill")).expect("mkdir ext skill");

        fs::write(
            ws_skills.join("at-commit/SKILL.md"),
            "---\nname: at-commit\ndescription: Workspace override commit skill\n---\nWorkspace body",
        )
        .expect("write ws skill");
        fs::write(
            user_skills.join("at-commit/SKILL.md"),
            "---\nname: at-commit\ndescription: Global commit skill\n---\nUser body",
        )
        .expect("write user at-commit");
        fs::write(
            user_skills.join("hallmark/SKILL.md"),
            "---\nname: hallmark\ndescription: Design craft skill\n---\nDesign body",
        )
        .expect("write hallmark");
        fs::write(
            external_skill.path().join("linked-skill/SKILL.md"),
            "---\nname: linked-skill\ndescription: Symlinked local skill\n---\nLinked body",
        )
        .expect("write linked skill");

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(
                external_skill.path().join("linked-skill"),
                user_skills.join("linked-skill"),
            )
            .expect("create symlink");
        }

        let roots = vec![
            (
                SkillScope::Workspace,
                ".agents/skills".to_string(),
                ws_skills,
            ),
            (
                SkillScope::User,
                "~/.agents/skills".to_string(),
                user_skills,
            ),
        ];
        let report = SkillRegistry::discover_with_roots(&roots);
        let reg = SkillRegistry::from_report(report);

        let commit = reg.get("AT-COMMIT").expect("case-insensitive lookup");
        assert_eq!(commit.meta.scope, SkillScope::Workspace);
        assert_eq!(commit.meta.description, "Workspace override commit skill");
        assert!(reg.get("hallmark").is_some());
        #[cfg(unix)]
        assert!(reg.get("linked-skill").is_some());
    }

    #[test]
    fn slash_command_parsing_autocomplete_and_prompt_injection() {
        let skill_commit = parse_skill_markdown(
            "---\nname: at-commit\ndescription: Commit generator\nargument-hint: \"[lang]\"\n---\nRun `git diff --staged` from `<skill-dir>`.",
            "at-commit",
            SkillScope::User,
            "~/.agents/skills".to_string(),
            PathBuf::from("/skills/at-commit/SKILL.md"),
        )
        .expect("skill");
        let skill_review = parse_skill_markdown(
            "---\nname: at-review\ndescription: Code review\n---\nReview the diff.",
            "at-review",
            SkillScope::User,
            "~/.agents/skills".to_string(),
            PathBuf::from("/skills/at-review/SKILL.md"),
        )
        .expect("skill");
        let reg = SkillRegistry::from_report(SkillDiscoveryReport {
            skills: vec![skill_commit, skill_review],
            scanned_roots: Vec::new(),
            warnings: Vec::new(),
        });

        assert_eq!(parse_slash_command("hello team", &reg), None);
        assert_eq!(
            parse_slash_command("/mode debate", &reg),
            Some(SlashCommand::Mode(TeamMode::Debate))
        );
        assert_eq!(
            parse_slash_command("/mode pipeline", &reg),
            Some(SlashCommand::Mode(TeamMode::StructuredPipeline))
        );
        assert_eq!(
            parse_slash_command("/mode structured_pipeline", &reg),
            Some(SlashCommand::Mode(TeamMode::StructuredPipeline))
        );
        assert_eq!(
            parse_slash_command("/connect agy", &reg),
            Some(SlashCommand::Connect(Some("agy".to_string())))
        );
        assert_eq!(parse_slash_command("/stop", &reg), Some(SlashCommand::Stop));
        assert_eq!(
            parse_slash_command("/clear", &reg),
            Some(SlashCommand::Clear)
        );
        assert_eq!(
            parse_slash_command("/at-commit th", &reg),
            Some(SlashCommand::InvokeSkill {
                name: "at-commit".to_string(),
                args: "th".to_string(),
            })
        );
        assert_eq!(
            parse_slash_command("/skill at-review --fix", &reg),
            Some(SlashCommand::InvokeSkill {
                name: "at-review".to_string(),
                args: "--fix".to_string(),
            })
        );

        let ac = autocomplete_slash("/at-", &reg);
        assert_eq!(ac.len(), 2);
        assert_eq!(ac[0].command, "at-commit");
        assert_eq!(ac[1].command, "at-review");
        assert_eq!(ac[0].kind, SlashCompletionKind::Skill);

        let all_ac = autocomplete_slash("/", &reg);
        assert!(all_ac
            .iter()
            .any(|c| c.command == "mode" && c.kind == SlashCompletionKind::Builtin));
        assert!(all_ac
            .iter()
            .any(|c| c.command == "at-commit" && c.kind == SlashCompletionKind::Skill));

        let s = reg.get("at-commit").expect("at-commit");
        let injected = render_skill_injection(&[s], "Thai commit message");
        assert!(injected.contains("<skill name=\"at-commit\""));
        assert!(injected.contains("/skills/at-commit"));
        assert!(injected.contains("User arguments:\nThai commit message"));
    }

    #[test]
    fn truncates_oversized_skill_bodies_safely_on_utf8_boundary() {
        let big = "สวัสดี".repeat(4000); // > 32 KiB multibyte UTF-8
        let truncated = truncate_utf8_bytes(&big, MAX_SKILL_BODY_BYTES);
        assert!(truncated.contains("[skill body truncated"));
        assert!(truncated.len() < big.len());
    }

    #[test]
    fn default_search_roots_cover_workspace_skills_and_global_dirs_deterministically() {
        let ws = tempfile::tempdir().expect("ws tempdir");
        let roots = SkillRegistry::default_search_roots(Some(ws.path()));
        let labels: Vec<&str> = roots.iter().map(|(_, label, _)| label.as_str()).collect();

        // Workspace roots take highest precedence, including both `.agents/skills` and `skills`.
        assert_eq!(labels[0], ".agents/skills");
        assert_eq!(labels[1], "skills");
        assert!(labels.contains(&".claude/skills"));
        assert!(labels.contains(&".gemini/skills"));
        assert!(labels.contains(&".codex/skills"));
        assert!(labels.contains(&".opencode/skills"));

        // Global user roots appear after workspace roots (when HOME/USERPROFILE is set).
        if user_home_dir().is_some() {
            assert!(labels.contains(&"~/.agents/skills"));
            assert!(labels.contains(&"~/.gemini/config/skills"));
            assert!(labels.contains(&"~/.claude/skills"));
            assert!(labels.contains(&"~/.codex/skills"));
            assert!(labels.contains(&"~/.opencode/skills"));
            assert!(labels.contains(&"~/.config/opencode/skills"));

            let ws_pos = labels.iter().position(|l| *l == "skills").expect("skills");
            let user_pos = labels
                .iter()
                .position(|l| *l == "~/.agents/skills")
                .expect("user agents skills");
            assert!(ws_pos < user_pos);
        }

        // Verify a skill placed under `<ws>/skills/<name>/SKILL.md` is discovered cleanly,
        // and `.agents/skills` takes precedence over `skills` on duplicate names.
        let ws_plain_skills = ws.path().join("skills/repo-helper");
        let ws_agents_override = ws.path().join(".agents/skills/shared-skill");
        let ws_plain_shadowed = ws.path().join("skills/shared-skill");
        fs::create_dir_all(&ws_plain_skills).expect("mkdir ws skills");
        fs::create_dir_all(&ws_agents_override).expect("mkdir ws .agents/skills");
        fs::create_dir_all(&ws_plain_shadowed).expect("mkdir ws skills shadowed");
        fs::write(
            ws_plain_skills.join("SKILL.md"),
            "---\nname: repo-helper\ndescription: Workspace skills dir test\n---\nHelper instructions",
        )
        .expect("write ws skill");
        fs::write(
            ws_agents_override.join("SKILL.md"),
            "---\nname: shared-skill\ndescription: From .agents/skills\n---\nPreferred",
        )
        .expect("write override skill");
        fs::write(
            ws_plain_shadowed.join("SKILL.md"),
            "---\nname: shared-skill\ndescription: From skills\n---\nShadowed",
        )
        .expect("write shadowed skill");
        let ws_only_roots: Vec<_> = roots
            .into_iter()
            .filter(|(scope, _, _)| *scope == SkillScope::Workspace)
            .collect();
        let reg = SkillRegistry::from_report(SkillRegistry::discover_with_roots(&ws_only_roots));
        let found = reg.get("repo-helper").expect("repo-helper discovered");
        assert_eq!(found.meta.scope, SkillScope::Workspace);
        assert_eq!(found.meta.source_label, "skills");
        let shared = reg.get("shared-skill").expect("shared-skill discovered");
        assert_eq!(shared.meta.source_label, ".agents/skills");
        assert_eq!(shared.meta.description, "From .agents/skills");
    }

    #[test]
    fn parses_embedded_skill_after_single_and_multiple_mentions_and_rejects_paths_and_urls() {
        let skill_review = parse_skill_markdown(
            "---\nname: at-review\ndescription: Code review\n---\nReview the diff.",
            "at-review",
            SkillScope::User,
            "~/.agents/skills".to_string(),
            PathBuf::from("/skills/at-review/SKILL.md"),
        )
        .expect("review skill");
        let skill_simplify = parse_skill_markdown(
            "---\nname: at-simplify\ndescription: Simplify code\n---\nSimplify carefully.",
            "at-simplify",
            SkillScope::User,
            "~/.agents/skills".to_string(),
            PathBuf::from("/skills/at-simplify/SKILL.md"),
        )
        .expect("simplify skill");
        let reg = SkillRegistry::from_report(SkillDiscoveryReport {
            skills: vec![skill_review, skill_simplify],
            scanned_roots: Vec::new(),
            warnings: Vec::new(),
        });

        // 1. Single leading mention + embedded `/skill` + args.
        let single = parse_embedded_skill_invocation("@codex /at-review check this diff", &reg)
            .expect("single targeted skill");
        assert_eq!(single.mention_prefix, "@codex");
        assert_eq!(single.leading_mentions, vec!["@codex"]);
        assert_eq!(single.skill_name, "at-review");
        assert_eq!(single.args, "check this diff");
        assert!(single.has_leading_mentions());
        assert_eq!(single.dispatch_text(), "@codex check this diff");

        // `parse_slash_command` preserves the leading mention inside args!
        assert_eq!(
            parse_slash_command("@codex /at-review check this diff", &reg),
            Some(SlashCommand::InvokeSkill {
                name: "at-review".to_string(),
                args: "@codex check this diff".to_string(),
            })
        );

        // 2. Multiple leading mentions (including punctuation & no trailing args).
        let multi = parse_embedded_skill_invocation("@coder @reviewer /at-simplify", &reg)
            .expect("multi targeted skill");
        assert_eq!(multi.mention_prefix, "@coder @reviewer");
        assert_eq!(multi.leading_mentions, vec!["@coder", "@reviewer"]);
        assert_eq!(multi.skill_name, "at-simplify");
        assert_eq!(multi.args, "");
        assert_eq!(
            multi.dispatch_text(),
            "@coder @reviewer Apply local skill /at-simplify to the current request."
        );
        assert_eq!(
            parse_slash_command("@coder @reviewer /at-simplify", &reg),
            Some(SlashCommand::InvokeSkill {
                name: "at-simplify".to_string(),
                args: "@coder @reviewer".to_string(),
            })
        );

        // 3. Explicit `/skill <name> [args]` after leading Thai/punctuated mentions.
        let thai_explicit =
            parse_embedded_skill_invocation("@หัวหน้า, @นักพัฒนา: /skill at-review ตรวจโค้ด", &reg)
                .expect("thai targeted explicit /skill");
        assert_eq!(thai_explicit.mention_prefix, "@หัวหน้า, @นักพัฒนา:");
        assert_eq!(thai_explicit.leading_mentions, vec!["@หัวหน้า", "@นักพัฒนา"]);
        assert_eq!(thai_explicit.skill_name, "at-review");
        assert_eq!(thai_explicit.args, "ตรวจโค้ด");
        assert_eq!(thai_explicit.dispatch_text(), "@หัวหน้า, @นักพัฒนา: ตรวจโค้ด");

        // 4. Plain `/skill args` continues working identically.
        let plain =
            parse_embedded_skill_invocation("/at-review check main.rs", &reg).expect("plain skill");
        assert_eq!(plain.mention_prefix, "");
        assert!(plain.leading_mentions.is_empty());
        assert!(!plain.has_leading_mentions());
        assert_eq!(plain.skill_name, "at-review");
        assert_eq!(plain.args, "check main.rs");
        assert_eq!(plain.dispatch_text(), "check main.rs");

        // 5. Edge cases: URLs, file paths, npm scoped packages, non-leading slashes, unknown tokens.
        for non_skill in [
            "@codex check https://example.com/at-review",
            "@codex https://example.com/at-review",
            "@codex inspect crates/agents/src/skills.rs",
            "@codex check /usr/local/bin/at-review",
            "@codex /etc/hosts",
            "@codex /at-review/subpath",
            "@codex /nonexistent-skill foo",
            "@codex check /at-review now",
            "hello @codex /at-review",
            "@types/node /at-review",
            "@codex/at-review",
            "@ /at-review",
            "user@example.com /at-review",
            "@codex /",
        ] {
            assert_eq!(
                parse_embedded_skill_invocation(non_skill, &reg),
                None,
                "must NOT falsely parse '{non_skill}' as a skill invocation"
            );
            assert_eq!(
                parse_slash_command(non_skill, &reg),
                None,
                "parse_slash_command must treat '{non_skill}' as normal chat text"
            );
        }

        // 6. Active slash token detection for composer autocomplete after leading `@mentions`.
        assert_eq!(active_slash_token("/at-r"), Some((0, "at-r", false)));
        assert_eq!(active_slash_token("@codex /at-r"), Some((7, "at-r", true)));
        assert_eq!(
            active_slash_token("@coder @reviewer /"),
            Some((17, "", true))
        );
        assert_eq!(active_slash_token("@codex /at-review args"), None);
        assert_eq!(active_slash_token("@codex /usr/bin"), None);
        assert_eq!(active_slash_token("@codex https://a.b/c"), None);
        assert_eq!(active_slash_token("@codex check /at-r"), None);
        assert_eq!(active_slash_token("@types/node"), None);
    }
}
