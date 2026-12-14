//! Fast in-memory Tree-sitter syntax diagnostic checker for the Auto-LSP feedback loop.
//!
//! Parses staged file contents incrementally in memory (never touching disk) and collects
//! bounded `ERROR` / `MISSING` AST diagnostics for Rust, JSON, TOML, and Markdown, plus a
//! balanced-delimiter fallback for other source languages so AI patch loops immediately detect
//! broken syntax before finishing.

use std::path::Path;

use tree_sitter::{Language, Parser};

use crate::language::LanguageId;
use crate::MAX_TREESITTER_BYTES;

/// Hard cap on diagnostics reported per file check so tool observations stay compact.
pub const MAX_SYNTAX_DIAGNOSTICS_PER_FILE: usize = 32;

/// Severity level of an in-memory syntax or structural diagnostic.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyntaxDiagnosticSeverity {
    /// Hard syntax error (`ERROR` / `MISSING` AST node or unmatched delimiter).
    Error,
    /// Non-fatal structural warning.
    Warning,
}

/// Single syntax diagnostic produced by [`check_syntax_diagnostics`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyntaxDiagnostic {
    /// 1-based start line number.
    pub line: usize,
    /// 1-based start column (byte offset within line).
    pub col: usize,
    /// 1-based end line number.
    pub end_line: usize,
    /// 1-based end column.
    pub end_col: usize,
    /// Diagnostic severity.
    pub severity: SyntaxDiagnosticSeverity,
    /// Human-readable error message suitable for LLM self-correction.
    pub message: String,
    /// Bounded source snippet near the syntax error.
    pub snippet: String,
}

/// Inspects `source` using Tree-sitter (for Rust, TOML, JSON, Markdown) or a lightweight
/// balanced-delimiter check for other programming languages, returning up to
/// [`MAX_SYNTAX_DIAGNOSTICS_PER_FILE`] diagnostics.
#[must_use]
pub fn check_syntax_diagnostics(source: &str, language: LanguageId) -> Vec<SyntaxDiagnostic> {
    if source.len() > MAX_TREESITTER_BYTES {
        return Vec::new();
    }

    if let Some(ts_lang) = treesitter_language_for(language) {
        return collect_treesitter_errors(source, ts_lang);
    }

    // For languages without a compiled Tree-sitter grammar (Python/JS/TS/Go/C/etc.), run a
    // fast quote- and comment-aware delimiter balance check so obvious truncated patches fail fast.
    if supports_delimiter_fallback(language) {
        return collect_unbalanced_delimiter_errors(source);
    }

    Vec::new()
}

/// Convenience wrapper inferring [`LanguageId`] from `path` before running
/// [`check_syntax_diagnostics`].
#[must_use]
pub fn check_path_syntax_diagnostics(path: &Path, source: &str) -> Vec<SyntaxDiagnostic> {
    check_syntax_diagnostics(source, LanguageId::from_path(path))
}

fn treesitter_language_for(language: LanguageId) -> Option<Language> {
    match language {
        LanguageId::Rust => Some(tree_sitter_rust::LANGUAGE.into()),
        LanguageId::Toml => Some(tree_sitter_toml_ng::LANGUAGE.into()),
        LanguageId::Json => Some(tree_sitter_json::LANGUAGE.into()),
        LanguageId::Markdown => Some(tree_sitter_md::LANGUAGE.into()),
        _ => None,
    }
}

fn supports_delimiter_fallback(language: LanguageId) -> bool {
    !matches!(
        language,
        LanguageId::PlainText | LanguageId::Markdown | LanguageId::Html
    )
}

fn collect_treesitter_errors(source: &str, ts_lang: Language) -> Vec<SyntaxDiagnostic> {
    let mut parser = Parser::new();
    if parser.set_language(&ts_lang).is_err() {
        return Vec::new();
    }
    let Some(tree) = parser.parse(source, None) else {
        return Vec::new();
    };
    let root = tree.root_node();
    if !root.has_error() {
        return Vec::new();
    }

    let mut out = Vec::new();
    let mut cursor = root.walk();

    // Iterative pre-order AST traversal (zero recursion, safe on deeply nested inputs).
    'walk: loop {
        let node = cursor.node();
        let is_diag = node.is_error() || node.is_missing();
        if is_diag {
            let start = node.start_position();
            let end = node.end_position();
            let snippet = extract_snippet(source, node.start_byte(), node.end_byte(), start.row);
            let message = if node.is_missing() {
                format!("syntax error: missing expected `{}`", node.kind())
            } else if snippet.is_empty() {
                "syntax error: unexpected token".to_owned()
            } else {
                format!("syntax error near `{snippet}`")
            };

            out.push(SyntaxDiagnostic {
                line: start.row.saturating_add(1),
                col: start.column.saturating_add(1),
                end_line: end.row.saturating_add(1),
                end_col: end.column.saturating_add(1),
                severity: SyntaxDiagnosticSeverity::Error,
                message,
                snippet,
            });
            if out.len() >= MAX_SYNTAX_DIAGNOSTICS_PER_FILE {
                break 'walk;
            }
        }

        // Only descend into subtrees that actually contain errors (skips healthy AST branches!).
        if !is_diag && node.has_error() && cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                break 'walk;
            }
        }
    }

    out
}

fn extract_snippet(source: &str, start_byte: usize, end_byte: usize, line_idx: usize) -> String {
    let clamped_start = start_byte.min(source.len());
    let clamped_end = end_byte.min(source.len()).max(clamped_start);
    let raw = if clamped_start < clamped_end
        && source.is_char_boundary(clamped_start)
        && source.is_char_boundary(clamped_end)
    {
        source[clamped_start..clamped_end].trim()
    } else {
        source.lines().nth(line_idx).map_or("", str::trim)
    };
    let single_line = raw.lines().next().unwrap_or("").trim();
    if single_line.len() <= 80 {
        single_line.to_owned()
    } else {
        let mut end = 80;
        while end > 0 && !single_line.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}...", &single_line[..end])
    }
}

fn collect_unbalanced_delimiter_errors(source: &str) -> Vec<SyntaxDiagnostic> {
    let mut stack: Vec<(char, usize, usize)> = Vec::new();
    let mut out = Vec::new();

    for (line_idx, line) in source.lines().enumerate() {
        let line_no = line_idx + 1;
        let mut in_single = false;
        let mut in_double = false;
        let mut escaped = false;
        let bytes = line.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            let ch = bytes[i] as char;
            if !in_single && !in_double {
                if ch == '/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                    break;
                }
                if ch == '#' {
                    break;
                }
            }
            if escaped {
                escaped = false;
                i += 1;
                continue;
            }
            if ch == '\\' && (in_single || in_double) {
                escaped = true;
                i += 1;
                continue;
            }
            if ch == '"' && !in_single {
                in_double = !in_double;
                i += 1;
                continue;
            }
            if ch == '\'' && !in_double {
                in_single = !in_single;
                i += 1;
                continue;
            }
            if !in_single && !in_double {
                match ch {
                    '(' | '[' | '{' => stack.push((ch, line_no, i + 1)),
                    ')' | ']' | '}' => {
                        let expected_open = match ch {
                            ')' => '(',
                            ']' => '[',
                            _ => '{',
                        };
                        match stack.pop() {
                            Some((open, _, _)) if open == expected_open => {}
                            Some((open, open_line, _)) => {
                                out.push(SyntaxDiagnostic {
                                    line: line_no,
                                    col: i + 1,
                                    end_line: line_no,
                                    end_col: i + 2,
                                    severity: SyntaxDiagnosticSeverity::Error,
                                    message: format!(
                                        "syntax error: mismatched closing `{ch}` (expected closing for `{open}` opened at line {open_line})"
                                    ),
                                    snippet: line.trim().chars().take(80).collect(),
                                });
                            }
                            None => {
                                out.push(SyntaxDiagnostic {
                                    line: line_no,
                                    col: i + 1,
                                    end_line: line_no,
                                    end_col: i + 2,
                                    severity: SyntaxDiagnosticSeverity::Error,
                                    message: format!("syntax error: unexpected closing `{ch}`"),
                                    snippet: line.trim().chars().take(80).collect(),
                                });
                            }
                        }
                    }
                    _ => {}
                }
                if out.len() >= MAX_SYNTAX_DIAGNOSTICS_PER_FILE {
                    return out;
                }
            }
            i += 1;
        }
    }

    for (open, open_line, open_col) in stack {
        out.push(SyntaxDiagnostic {
            line: open_line,
            col: open_col,
            end_line: open_line,
            end_col: open_col + 1,
            severity: SyntaxDiagnosticSeverity::Error,
            message: format!("syntax error: unclosed delimiter `{open}`"),
            snippet: source
                .lines()
                .nth(open_line.saturating_sub(1))
                .unwrap_or("")
                .trim()
                .chars()
                .take(80)
                .collect(),
        });
        if out.len() >= MAX_SYNTAX_DIAGNOSTICS_PER_FILE {
            break;
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn treesitter_diagnostics_detects_rust_json_and_toml_syntax_errors() {
        assert!(
            check_syntax_diagnostics("pub fn ok(x: i32) -> i32 { x + 1 }\n", LanguageId::Rust)
                .is_empty()
        );

        let rust_err =
            check_syntax_diagnostics("pub fn broken(x: i32 -> i32 { x + }\n", LanguageId::Rust);
        assert!(!rust_err.is_empty(), "expected Rust syntax error");
        assert_eq!(rust_err[0].line, 1);

        assert!(check_syntax_diagnostics("{\"ok\": true}\n", LanguageId::Json).is_empty());
        let json_err = check_syntax_diagnostics("{\"bad\": [1, 2, }\n", LanguageId::Json);
        assert!(!json_err.is_empty(), "expected JSON syntax error");

        assert!(check_syntax_diagnostics("[pkg]\nname = \"vimrs\"\n", LanguageId::Toml).is_empty());
        let toml_err = check_syntax_diagnostics("[pkg\nname = \"vimrs\"\n", LanguageId::Toml);
        assert!(!toml_err.is_empty(), "expected TOML syntax error");
    }

    #[test]
    fn fallback_diagnostics_detects_unbalanced_delimiters_in_non_ts_languages() {
        assert!(
            check_syntax_diagnostics("function ok(a) { return a; }\n", LanguageId::JavaScript)
                .is_empty()
        );
        let js_err =
            check_syntax_diagnostics("function bad(a { return a; }\n", LanguageId::JavaScript);
        assert!(
            !js_err.is_empty(),
            "expected unbalanced delimiter diagnostic"
        );
    }
}
