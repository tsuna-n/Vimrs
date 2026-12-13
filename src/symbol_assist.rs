//! Lightweight, language-agnostic symbol completion ("local IntelliSense").
//!
//! Scans the active buffer for identifiers that the user already wrote — variables, function
//! and method names, types, and modules — then offers language keywords and snippets. This
//! works without an LSP server or network access, so the popup is instant and always available.
//!
//! Candidates are ranked so that the symbol the user is currently typing stays listed first,
//! followed by declarations (functions, types), then identifiers by usage frequency, then
//! keywords and snippets.

use std::collections::HashMap;

use vimrs_core::grapheme::{grapheme_count, grapheme_to_byte_offset};
use vimrs_core::{Buffer, Position};
use vimrs_syntax::LanguageId;

use crate::web_assist::{CompletionItem, CompletionKind};

/// Hard cap on rows returned to the popup to keep each keystroke bounded.
const MAX_ITEMS: usize = 40;
/// Maximum number of buffered lines scanned for symbols.
const MAX_SCAN_LINES: usize = 8_000;
/// Lines scanned around the cursor when the buffer exceeds [`MAX_SCAN_LINES`].
const NEAR_RADIUS: usize = 2_000;
/// Minimum identifier length collected as a symbol candidate.
const MIN_SYMBOL_LEN: usize = 2;

/// A static snippet template offered next to symbols.
///
/// `template` uses `|` to mark the final cursor position (e.g. `println!("|")`), which keeps
/// multi-line snippets correct without hand-counted offsets.
struct SnippetDef {
    label: &'static str,
    template: &'static str,
    detail: &'static str,
}

/// Computes symbol, keyword, and snippet completions for `cursor` in `buffer`.
///
/// Returns an empty vector when the cursor is not on an identifier, when no candidate matches
/// the typed prefix, or for languages without symbol support (plain text).
#[must_use]
pub fn compute_symbol_completions(
    buffer: &Buffer,
    cursor: Position,
    lang: LanguageId,
) -> Vec<CompletionItem> {
    if !supports_symbols(lang) && keywords(lang).is_empty() && snippets(lang).is_empty() {
        return Vec::new();
    }
    let Some((prefix, start_col, member_access)) = word_prefix_at(buffer, cursor) else {
        return Vec::new();
    };
    if prefix.is_empty() && !member_access {
        return Vec::new();
    }
    if prefix.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        return Vec::new();
    }

    let next_char = next_non_space_after_cursor(buffer, cursor);
    let mut scored: Vec<(i32, CompletionItem)> = Vec::new();
    scored.extend(symbol_items(
        buffer,
        cursor.line,
        lang,
        &prefix,
        start_col,
        next_char,
    ));
    scored.extend(keyword_items(lang, &prefix, start_col));
    scored.extend(snippet_items(lang, &prefix, start_col));

    // Never offer the exact word the user already finished: it would swallow `<CR>`/`<Tab>`
    // without changing the text.
    if !prefix.is_empty() {
        scored.retain(|(_, item)| item.label != prefix);
    }

    scored.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.label.len().cmp(&b.1.label.len()))
            .then_with(|| a.1.label.cmp(&b.1.label))
    });
    scored.dedup_by(|a, b| a.1.label == b.1.label);
    scored.truncate(MAX_ITEMS);
    scored.into_iter().map(|(_, item)| item).collect()
}

/// Returns the identifier prefix immediately before `cursor`, its grapheme start column, and
/// whether the cursor follows a member-access operator (`.` or `::`).
fn word_prefix_at(buffer: &Buffer, cursor: Position) -> Option<(String, usize, bool)> {
    let line = buffer.line_text(cursor.line)?;
    let byte = grapheme_to_byte_offset(&line, cursor.col_grapheme).min(line.len());
    let before = &line[..byte];

    let start = before
        .char_indices()
        .rev()
        .take_while(|(_, ch)| is_ident_char(*ch))
        .last()
        .map_or(byte, |(idx, _)| idx);
    let prefix = before[start..].to_owned();
    let start_col = grapheme_count(&before[..start]);
    let after_op = &before[..start];
    let member_access = after_op.ends_with('.') || after_op.ends_with("::");
    Some((prefix, start_col, member_access))
}

/// Returns the first non-whitespace character after `cursor` on the same line.
fn next_non_space_after_cursor(buffer: &Buffer, cursor: Position) -> Option<char> {
    let line = buffer.line_text(cursor.line)?;
    let byte = grapheme_to_byte_offset(&line, cursor.col_grapheme).min(line.len());
    line[byte..].chars().find(|ch| !ch.is_whitespace())
}

/// Builds ranked completion items from identifiers found in the scanned buffer window.
fn symbol_items(
    buffer: &Buffer,
    cursor_line: usize,
    lang: LanguageId,
    prefix: &str,
    start_col: usize,
    next_char: Option<char>,
) -> Vec<(i32, CompletionItem)> {
    let symbols = collect_symbols(buffer, cursor_line, lang);
    let lower_prefix = prefix.to_ascii_lowercase();
    let mut items = Vec::new();

    for (label, info) in symbols {
        if label.len() < MIN_SYMBOL_LEN && label != prefix {
            continue;
        }
        let exact = label.starts_with(prefix);
        let loose = !exact && label.to_ascii_lowercase().starts_with(&lower_prefix);
        if !exact && !loose {
            continue;
        }

        let mut score = kind_base(info.kind) + info.count.min(20) as i32;
        if exact {
            score += 12;
        } else {
            score -= 40;
        }
        if label == prefix {
            score += 30;
        }
        score += 4 - label.len().min(4) as i32;

        let (insert_text, cursor_back_chars) =
            if info.kind == CompletionKind::Function && next_char != Some('(') {
                (format!("{label}()"), 1)
            } else {
                (label.clone(), 0)
            };
        items.push((
            score,
            CompletionItem {
                label,
                insert_text,
                detail: detail_for(info.kind).to_owned(),
                kind: info.kind,
                color_swatch: None,
                replace_start_col: start_col,
                cursor_back_chars,
            },
        ));
    }
    items
}

/// Builds keyword completion items for `lang` filtered by `prefix`.
fn keyword_items(lang: LanguageId, prefix: &str, start_col: usize) -> Vec<(i32, CompletionItem)> {
    let lower_prefix = prefix.to_ascii_lowercase();
    keywords(lang)
        .iter()
        .filter(|kw| kw.starts_with(prefix) || kw.to_ascii_lowercase().starts_with(&lower_prefix))
        .map(|kw| {
            let score = if kw.starts_with(prefix) { 150 } else { 110 };
            let insert_text = if kw.ends_with('!') {
                format!("{kw}()")
            } else {
                (*kw).to_owned()
            };
            let cursor_back_chars = usize::from(kw.ends_with('!'));
            (
                score,
                CompletionItem {
                    label: (*kw).to_owned(),
                    insert_text,
                    detail: String::from("keyword"),
                    kind: CompletionKind::Keyword,
                    color_swatch: None,
                    replace_start_col: start_col,
                    cursor_back_chars,
                },
            )
        })
        .collect()
}

/// Builds snippet completion items for `lang` filtered by `prefix`.
fn snippet_items(lang: LanguageId, prefix: &str, start_col: usize) -> Vec<(i32, CompletionItem)> {
    let lower_prefix = prefix.to_ascii_lowercase();
    snippets(lang)
        .iter()
        .filter(|s| {
            s.label.starts_with(prefix) || s.label.to_ascii_lowercase().starts_with(&lower_prefix)
        })
        .map(|s| {
            let score = if s.label.starts_with(prefix) {
                200
            } else {
                160
            };
            let (insert_text, cursor_back_chars) = expand_template(s.template);
            (
                score,
                CompletionItem {
                    label: s.label.to_owned(),
                    insert_text,
                    detail: s.detail.to_owned(),
                    kind: CompletionKind::Snippet,
                    color_swatch: None,
                    replace_start_col: start_col,
                    cursor_back_chars,
                },
            )
        })
        .collect()
}

/// Splits a `|`-marked snippet template into inserted text and the cursor move-back distance.
fn expand_template(template: &str) -> (String, usize) {
    match template.split_once('|') {
        Some((head, tail)) => (format!("{head}{tail}"), grapheme_count(tail)),
        None => (template.to_owned(), 0),
    }
}

/// A collected symbol candidate together with its best classification and usage count.
struct SymbolInfo {
    count: u32,
    kind: CompletionKind,
}

const MAX_SYMBOL_SCAN_BYTES: usize = 512 * 1024;
const MAX_SYMBOL_LINE_BYTES: usize = 8 * 1024;

/// Scans a bounded line and byte window of [`Buffer`] without copying the entire slice into one
/// giant `String`, reusing a token-range vector across lines.
fn collect_symbols(
    buffer: &Buffer,
    cursor_line: usize,
    lang: LanguageId,
) -> HashMap<String, SymbolInfo> {
    let total_lines = buffer.len_lines();
    let (start_line, end_line) = scan_window(total_lines, cursor_line);

    let mut symbols: HashMap<String, SymbolInfo> = HashMap::new();
    let mut bytes_scanned = 0usize;
    let mut token_ranges: Vec<(usize, usize)> = Vec::with_capacity(32);

    for line_idx in start_line..end_line {
        if bytes_scanned >= MAX_SYMBOL_SCAN_BYTES {
            break;
        }
        let Some(line) = buffer.line_byte_window(line_idx, 0, MAX_SYMBOL_LINE_BYTES) else {
            continue;
        };
        bytes_scanned = bytes_scanned.saturating_add(line.len());
        collect_line_symbols(&line, lang, &mut symbols, &mut token_ranges);
    }
    symbols
}

/// Returns the inclusive-start/exclusive-end line window scanned for a buffer of `total_lines`.
fn scan_window(total_lines: usize, cursor_line: usize) -> (usize, usize) {
    if total_lines <= MAX_SCAN_LINES {
        return (0, total_lines);
    }
    let start = cursor_line.saturating_sub(NEAR_RADIUS);
    let end = (start + NEAR_RADIUS * 2).min(total_lines);
    (start, end)
}

/// Collects identifier tokens from a single line without allocating per token until inserted.
fn collect_line_symbols(
    line: &str,
    lang: LanguageId,
    symbols: &mut HashMap<String, SymbolInfo>,
    token_ranges: &mut Vec<(usize, usize)>,
) {
    tokenize_into(line, token_ranges);
    for (idx, &(s, end)) in token_ranges.iter().enumerate() {
        let token = &line[s..end];
        if !is_candidate_ident(token) || is_keyword(lang, token) {
            continue;
        }
        let prev = idx
            .checked_sub(1)
            .and_then(|i| token_ranges.get(i))
            .map(|&(ps, pe)| &line[ps..pe]);
        let kind = classify_token(token, end, line, prev);
        if let Some(entry) = symbols.get_mut(token) {
            entry.count = entry.count.saturating_add(1);
            if kind_rank(kind) > kind_rank(entry.kind) {
                entry.kind = kind;
            }
        } else {
            symbols.insert(token.to_owned(), SymbolInfo { count: 1, kind });
        }
    }
}

/// Splits `line` into identifier token byte spans `(start, end)` without heap-allocating `String`s.
fn tokenize_into(line: &str, out: &mut Vec<(usize, usize)>) {
    out.clear();
    let mut start: Option<usize> = None;
    for (idx, ch) in line.char_indices() {
        if is_ident_char(ch) {
            if start.is_none() {
                start = Some(idx);
            }
        } else if let Some(s) = start.take() {
            out.push((s, idx));
        }
    }
    if let Some(s) = start {
        out.push((s, line.len()));
    }
}

/// Classifies a token by its declaration keyword and the character that follows it.
fn classify_token(token: &str, end: usize, line: &str, prev: Option<&str>) -> CompletionKind {
    if let Some(prev) = prev {
        match prev {
            "fn" | "def" | "func" | "function" | "macro_rules" | "macro" => {
                return CompletionKind::Function;
            }
            "struct" | "enum" | "class" | "trait" | "interface" | "type" | "record" | "impl" => {
                return CompletionKind::Type;
            }
            "mod" | "module" | "namespace" | "package" => return CompletionKind::Module,
            "const" | "static" | "let" | "var" | "val" => return CompletionKind::Variable,
            _ => {}
        }
    }
    let mut rest = line[end..].chars();
    let next = rest.find(|ch| !ch.is_whitespace());
    if matches!(next, Some('(')) {
        return CompletionKind::Function;
    }
    if next == Some('!') && rest.find(|ch| !ch.is_whitespace()) == Some('(') {
        return CompletionKind::Function;
    }
    if token.chars().next().is_some_and(char::is_uppercase) {
        return CompletionKind::Type;
    }
    CompletionKind::Variable
}

/// Returns the base ranking score for a completion kind.
fn kind_base(kind: CompletionKind) -> i32 {
    match kind {
        CompletionKind::Function => 190,
        CompletionKind::Type => 180,
        CompletionKind::Module => 170,
        CompletionKind::Variable => 140,
        CompletionKind::Snippet => 200,
        _ => 120,
    }
}

/// Returns a priority rank used when merging duplicate symbols.
fn kind_rank(kind: CompletionKind) -> u8 {
    match kind {
        CompletionKind::Function => 5,
        CompletionKind::Type => 4,
        CompletionKind::Module => 3,
        CompletionKind::Variable => 2,
        _ => 1,
    }
}

/// Returns the popup detail string for `kind`.
fn detail_for(kind: CompletionKind) -> &'static str {
    match kind {
        CompletionKind::Function => "function",
        CompletionKind::Type => "type",
        CompletionKind::Module => "module",
        CompletionKind::Variable => "variable",
        CompletionKind::Keyword => "keyword",
        CompletionKind::Snippet => "snippet",
        _ => "",
    }
}

/// Returns `true` when the character can be part of an identifier.
fn is_ident_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

/// Returns `true` when `token` looks like an identifier worth completing.
fn is_candidate_ident(token: &str) -> bool {
    token
        .chars()
        .next()
        .is_some_and(|ch| ch.is_alphabetic() || ch == '_')
}

/// Returns `true` when `lang` has symbol completion enabled.
///
/// Plain text and unknown extensions still get word completion from the buffer (like Vim's
/// `<C-n>`), while prose/config formats are left alone.
fn supports_symbols(lang: LanguageId) -> bool {
    !matches!(
        lang,
        LanguageId::Markdown | LanguageId::Toml | LanguageId::Json
    )
}

/// Returns `true` when `token` is a reserved keyword for `lang`.
fn is_keyword(lang: LanguageId, token: &str) -> bool {
    keywords(lang).contains(&token)
}

/// Language keywords offered as completions.
fn keywords(lang: LanguageId) -> &'static [&'static str] {
    match lang {
        LanguageId::Rust => &[
            "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum",
            "extern", "false", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod",
            "move", "mut", "pub", "ref", "return", "self", "Self", "static", "struct", "super",
            "trait", "true", "type", "unsafe", "use", "where", "while",
        ],
        LanguageId::Python => &[
            "and", "as", "assert", "async", "await", "break", "class", "continue", "def", "del",
            "elif", "else", "except", "False", "finally", "for", "from", "global", "if", "import",
            "in", "is", "lambda", "None", "nonlocal", "not", "or", "pass", "raise", "return",
            "True", "try", "while", "with", "yield",
        ],
        LanguageId::JavaScript | LanguageId::TypeScript => &[
            "async",
            "await",
            "break",
            "case",
            "catch",
            "class",
            "const",
            "continue",
            "default",
            "delete",
            "do",
            "else",
            "export",
            "extends",
            "false",
            "finally",
            "for",
            "from",
            "function",
            "if",
            "import",
            "in",
            "instanceof",
            "interface",
            "let",
            "new",
            "null",
            "return",
            "static",
            "super",
            "switch",
            "this",
            "throw",
            "true",
            "try",
            "type",
            "typeof",
            "undefined",
            "var",
            "void",
            "while",
            "yield",
        ],
        LanguageId::Go => &[
            "break",
            "case",
            "chan",
            "const",
            "continue",
            "default",
            "defer",
            "else",
            "fallthrough",
            "false",
            "for",
            "func",
            "go",
            "goto",
            "if",
            "import",
            "interface",
            "map",
            "nil",
            "package",
            "range",
            "return",
            "select",
            "struct",
            "switch",
            "true",
            "type",
            "var",
        ],
        LanguageId::C | LanguageId::Cpp => &[
            "auto",
            "break",
            "case",
            "class",
            "const",
            "continue",
            "default",
            "delete",
            "do",
            "else",
            "enum",
            "false",
            "for",
            "if",
            "include",
            "namespace",
            "new",
            "nullptr",
            "private",
            "protected",
            "public",
            "return",
            "sizeof",
            "static",
            "struct",
            "switch",
            "template",
            "true",
            "typedef",
            "typename",
            "using",
            "virtual",
            "void",
            "while",
        ],
        LanguageId::Java => &[
            "abstract",
            "boolean",
            "break",
            "case",
            "catch",
            "class",
            "const",
            "continue",
            "default",
            "do",
            "else",
            "enum",
            "extends",
            "false",
            "final",
            "finally",
            "for",
            "if",
            "implements",
            "import",
            "instanceof",
            "interface",
            "new",
            "null",
            "package",
            "private",
            "protected",
            "public",
            "return",
            "static",
            "super",
            "switch",
            "this",
            "throw",
            "true",
            "try",
            "void",
            "while",
        ],
        LanguageId::Lua => &[
            "and", "break", "do", "else", "elseif", "end", "false", "for", "function", "if", "in",
            "local", "nil", "not", "or", "repeat", "return", "then", "true", "until", "while",
        ],
        LanguageId::Shell => &[
            "case", "do", "done", "elif", "else", "esac", "export", "fi", "for", "function", "if",
            "in", "local", "readonly", "return", "then", "until", "while",
        ],
        _ => &[],
    }
}

/// Language snippet templates offered as completions.
fn snippets(lang: LanguageId) -> &'static [SnippetDef] {
    match lang {
        LanguageId::Rust => &[
            SnippetDef {
                label: "fn",
                template: "fn |",
                detail: "function",
            },
            SnippetDef {
                label: "pub fn",
                template: "pub fn |",
                detail: "public function",
            },
            SnippetDef {
                label: "println!",
                template: "println!(\"|\")",
                detail: "print line",
            },
            SnippetDef {
                label: "format!",
                template: "format!(\"|\")",
                detail: "format string",
            },
            SnippetDef {
                label: "vec!",
                template: "vec![|]",
                detail: "vector literal",
            },
            SnippetDef {
                label: "match",
                template: "match | ",
                detail: "match expression",
            },
            SnippetDef {
                label: "impl",
                template: "impl |",
                detail: "implementation block",
            },
            SnippetDef {
                label: "struct",
                template: "struct |",
                detail: "struct definition",
            },
            SnippetDef {
                label: "enum",
                template: "enum |",
                detail: "enum definition",
            },
            SnippetDef {
                label: "let mut",
                template: "let mut |",
                detail: "mutable binding",
            },
        ],
        LanguageId::Python => &[
            SnippetDef {
                label: "def",
                template: "def |",
                detail: "function",
            },
            SnippetDef {
                label: "class",
                template: "class |",
                detail: "class",
            },
            SnippetDef {
                label: "print",
                template: "print(|)",
                detail: "print",
            },
            SnippetDef {
                label: "if __name__",
                template: "if __name__ == \"__main__\":\n    |",
                detail: "main guard",
            },
            SnippetDef {
                label: "for range",
                template: "for | in range():",
                detail: "range loop",
            },
            SnippetDef {
                label: "try",
                template: "try:\n    |",
                detail: "try block",
            },
        ],
        LanguageId::JavaScript | LanguageId::TypeScript => &[
            SnippetDef {
                label: "function",
                template: "function |",
                detail: "function",
            },
            SnippetDef {
                label: "const",
                template: "const |",
                detail: "constant binding",
            },
            SnippetDef {
                label: "console.log",
                template: "console.log(|)",
                detail: "log to console",
            },
            SnippetDef {
                label: "async",
                template: "async |",
                detail: "async function",
            },
            SnippetDef {
                label: "querySelector",
                template: "document.querySelector(\"|\")",
                detail: "DOM query",
            },
        ],
        LanguageId::Go => &[
            SnippetDef {
                label: "func",
                template: "func |",
                detail: "function",
            },
            SnippetDef {
                label: "fmt.Println",
                template: "fmt.Println(|)",
                detail: "print line",
            },
            SnippetDef {
                label: "if err",
                template: "if err != nil {\n\treturn err\n}|",
                detail: "error check",
            },
        ],
        LanguageId::C | LanguageId::Cpp => &[
            SnippetDef {
                label: "#include <stdio.h>",
                template: "#include <stdio.h>\n|",
                detail: "stdio include",
            },
            SnippetDef {
                label: "#include <iostream>",
                template: "#include <iostream>\n|",
                detail: "iostream include",
            },
            SnippetDef {
                label: "int main",
                template: "int main(|) {\n    \n}",
                detail: "main function",
            },
            SnippetDef {
                label: "printf",
                template: "printf(\"|\\n\")",
                detail: "print format",
            },
        ],
        LanguageId::Java => &[
            SnippetDef {
                label: "public class",
                template: "public class |",
                detail: "class",
            },
            SnippetDef {
                label: "main",
                template: "public static void main(String[] args) {\n    |\n}",
                detail: "main method",
            },
            SnippetDef {
                label: "System.out.println",
                template: "System.out.println(|);",
                detail: "print line",
            },
        ],
        LanguageId::Lua => &[
            SnippetDef {
                label: "function",
                template: "function |",
                detail: "function",
            },
            SnippetDef {
                label: "local",
                template: "local |",
                detail: "local binding",
            },
            SnippetDef {
                label: "print",
                template: "print(|)",
                detail: "print",
            },
        ],
        LanguageId::Shell => &[
            SnippetDef {
                label: "if",
                template: "if [ | ]; then\n    \nfi",
                detail: "if block",
            },
            SnippetDef {
                label: "for",
                template: "for | in; do\n    \ndone",
                detail: "for loop",
            },
            SnippetDef {
                label: "echo",
                template: "echo |",
                detail: "print",
            },
        ],
        _ => &[],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vimrs_core::BufferId;

    fn buffer(text: &str) -> Buffer {
        Buffer::from_text(BufferId(1), text)
    }

    #[test]
    fn completes_variables_from_buffer() {
        let buf = buffer("let alpha = 1;\nlet beta = 2;\n");
        let items = compute_symbol_completions(&buf, Position::new(0, 6), LanguageId::Rust);
        assert!(items.iter().any(|i| i.label == "alpha"));
        assert!(!items.iter().any(|i| i.label == "beta"));
    }

    #[test]
    fn ranks_function_declarations_above_plain_variables() {
        let buf = buffer("fn alpha() {}\nlet alpha_value = 1;\n");
        let items = compute_symbol_completions(&buf, Position::new(1, 6), LanguageId::Rust);
        let function = items
            .iter()
            .find(|i| i.label == "alpha")
            .expect("function symbol");
        let variable = items
            .iter()
            .find(|i| i.label == "alpha_value")
            .expect("variable symbol");
        assert_eq!(function.kind, CompletionKind::Function);
        assert_eq!(variable.kind, CompletionKind::Variable);
        let fn_pos = items.iter().position(|i| i.label == "alpha").unwrap();
        let var_pos = items.iter().position(|i| i.label == "alpha_value").unwrap();
        assert!(fn_pos < var_pos);
    }

    #[test]
    fn function_completion_inserts_parentheses_once() {
        let buf = buffer("fn alpha() {}\n");
        let items = compute_symbol_completions(&buf, Position::new(0, 7), LanguageId::Rust);
        let alpha = items.iter().find(|i| i.label == "alpha").expect("alpha");
        assert_eq!(alpha.insert_text, "alpha()");
        assert_eq!(alpha.cursor_back_chars, 1);

        // Cursor already sits right before `(`: never append a second pair of parens.
        let called = buffer("fn alpha() {}\nfn al(\n");
        let items = compute_symbol_completions(&called, Position::new(1, 5), LanguageId::Rust);
        assert!(items
            .iter()
            .any(|i| i.label == "alpha" && i.insert_text == "alpha"));
    }

    #[test]
    fn offers_keywords_and_snippets() {
        let keyword_buf = buffer("f\n");
        let items = compute_symbol_completions(&keyword_buf, Position::new(0, 1), LanguageId::Rust);
        assert!(items.iter().any(|i| i.label == "fn"));

        let snippet_buf = buffer("pri\n");
        let items = compute_symbol_completions(&snippet_buf, Position::new(0, 3), LanguageId::Rust);
        let println = items
            .iter()
            .find(|i| i.label == "println!")
            .expect("println snippet");
        assert_eq!(println.insert_text, "println!(\"\")");
        assert_eq!(println.cursor_back_chars, 2);
    }

    #[test]
    fn snippet_templates_place_cursor_inside_parens() {
        let buf = buffer("i\n");
        let items = compute_symbol_completions(&buf, Position::new(0, 1), LanguageId::C);
        let main = items
            .iter()
            .find(|i| i.label == "int main")
            .expect("int main snippet");
        assert_eq!(main.insert_text, "int main() {\n    \n}");
        assert_eq!(main.cursor_back_chars, grapheme_count(") {\n    \n}"));

        assert_eq!(expand_template("no marker"), (String::from("no marker"), 0));
    }

    #[test]
    fn member_access_after_dot_lists_symbols_without_prefix() {
        let buf = buffer("struct Config;\nfn alpha() {}\nself.\n");
        let items = compute_symbol_completions(&buf, Position::new(2, 5), LanguageId::Rust);
        assert!(items.iter().any(|i| i.label == "alpha"));
        assert!(items.iter().all(|i| i.replace_start_col == 5));
    }

    #[test]
    fn returns_empty_for_plain_text_and_non_identifier_context() {
        let md = buffer("# Title\ntext\n");
        assert!(
            compute_symbol_completions(&md, Position::new(0, 2), LanguageId::Markdown).is_empty()
        );

        let rust = buffer("fn main() {}\n");
        assert!(
            compute_symbol_completions(&rust, Position::new(1, 0), LanguageId::Rust).is_empty()
        );
    }

    #[test]
    fn replacement_starts_at_identifier_prefix() {
        let buf = buffer("let alphabet = 1;\nlet al\n");
        let items = compute_symbol_completions(&buf, Position::new(1, 6), LanguageId::Rust);
        let alphabet = items
            .iter()
            .find(|i| i.label == "alphabet")
            .expect("alphabet");
        assert_eq!(alphabet.replace_start_col, 4);
    }
}
