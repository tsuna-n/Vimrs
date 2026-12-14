//! Fast, zero-RAM visible-line lexical syntax highlighter for common coding languages
//! that do not ship a compiled tree-sitter grammar (Python, JS/TS, C/C++, Go, Java, Lua,
//! Shell, HTML, CSS, YAML, SQL).

use vimrs_core::{Buffer, Position, Range};

use crate::highlighter::{HighlightGroup, Span};
use crate::language::LanguageId;

const MAX_LEXICAL_LINE_BYTES: usize = 16 * 1024;

/// Highlights strictly the visible line range `[start_line..end_line)` using a lightweight
/// single-pass lexical scanner (zero persistent AST memory) with bounded line slicing and
/// a reusable char scratch buffer.
#[must_use]
pub fn highlight_lexical_lines(
    buffer: &Buffer,
    visible_range: Range,
    lang: LanguageId,
) -> Vec<Span> {
    let norm = visible_range.normalized();
    let total_lines = buffer.len_lines();
    if total_lines == 0 || norm.is_empty() {
        return Vec::new();
    }

    let start_line = norm.start.line.min(total_lines);
    let end_line = if norm.end.col_grapheme > 0 {
        norm.end.line.saturating_add(1).min(total_lines)
    } else {
        norm.end.line.min(total_lines)
    };
    if start_line >= end_line {
        return Vec::new();
    }

    let mut spans = Vec::new();
    let mut in_block_comment = false;
    let mut scratch_chars: Vec<char> = Vec::with_capacity(256);

    for line_idx in start_line..end_line {
        let Some(line) = buffer.line_byte_window(line_idx, 0, MAX_LEXICAL_LINE_BYTES) else {
            continue;
        };
        scratch_chars.clear();
        scratch_chars.extend(line.chars());
        scan_line(
            &scratch_chars,
            line_idx,
            lang,
            &mut in_block_comment,
            &mut spans,
        );
    }

    spans
}

fn scan_line(
    chars: &[char],
    line_idx: usize,
    lang: LanguageId,
    in_block_comment: &mut bool,
    out: &mut Vec<Span>,
) {
    let len = chars.len();
    let mut i = 0usize;

    let push_span = |out: &mut Vec<Span>, start: usize, end: usize, group: HighlightGroup| {
        if start < end {
            out.push(Span::new(
                Range::new(Position::new(line_idx, start), Position::new(line_idx, end)),
                group,
            ));
        }
    };

    if lang == LanguageId::Html {
        scan_html_line(chars, line_idx, out);
        return;
    }

    while i < len {
        // Continue multi-line /* ... */ comment.
        if *in_block_comment {
            let start = i;
            while i < len {
                if chars[i] == '*' && i + 1 < len && chars[i + 1] == '/' {
                    i += 2;
                    *in_block_comment = false;
                    break;
                }
                i += 1;
            }
            push_span(out, start, i, HighlightGroup::Comment);
            continue;
        }

        let ch = chars[i];
        if ch.is_whitespace() {
            i += 1;
            continue;
        }

        // 1. Comments.
        if supports_slash_comments(lang) && ch == '/' && i + 1 < len {
            if chars[i + 1] == '/' {
                push_span(out, i, len, HighlightGroup::Comment);
                break;
            }
            if chars[i + 1] == '*' {
                let start = i;
                i += 2;
                *in_block_comment = true;
                while i < len {
                    if chars[i] == '*' && i + 1 < len && chars[i + 1] == '/' {
                        i += 2;
                        *in_block_comment = false;
                        break;
                    }
                    i += 1;
                }
                push_span(out, start, i, HighlightGroup::Comment);
                continue;
            }
        }
        if supports_hash_comments(lang) && ch == '#' {
            if matches!(lang, LanguageId::C | LanguageId::Cpp) {
                // C/C++ preprocessor directive (`#include`, `#define`, etc.).
                let start = i;
                i += 1;
                while i < len && (chars[i].is_alphanumeric() || chars[i] == '_') {
                    i += 1;
                }
                push_span(out, start, i, HighlightGroup::Attribute);
                continue;
            }
            push_span(out, i, len, HighlightGroup::Comment);
            break;
        }
        if supports_dash_comments(lang) && ch == '-' && i + 1 < len && chars[i + 1] == '-' {
            push_span(out, i, len, HighlightGroup::Comment);
            break;
        }

        // 2. Strings (`"..."`, `'...'`, `` `...` ``).
        if ch == '"'
            || ch == '\''
            || (ch == '`'
                && matches!(
                    lang,
                    LanguageId::JavaScript
                        | LanguageId::TypeScript
                        | LanguageId::Go
                        | LanguageId::Shell
                ))
        {
            let quote = ch;
            let start = i;
            i += 1;
            while i < len {
                if chars[i] == '\\' && i + 1 < len {
                    i += 2;
                    continue;
                }
                if chars[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            push_span(out, start, i, HighlightGroup::String);
            continue;
        }

        // 3. Decorators / Attributes (`@decorator` in Python/TS/Java/CSS).
        if ch == '@' && i + 1 < len && is_ident_start(chars[i + 1]) {
            let start = i;
            i += 1;
            while i < len && (is_ident_cont(chars[i]) || chars[i] == '.') {
                i += 1;
            }
            push_span(out, start, i, HighlightGroup::Attribute);
            continue;
        }

        // 4. Numbers (decimal, hex 0x, binary 0b, float).
        if ch.is_ascii_digit() {
            let start = i;
            i += 1;
            while i < len
                && (chars[i].is_ascii_alphanumeric() || chars[i] == '_' || chars[i] == '.')
            {
                i += 1;
            }
            push_span(out, start, i, HighlightGroup::Number);
            continue;
        }

        // 5. Identifiers, keywords, booleans, types, functions, YAML/CSS properties.
        if is_ident_start(ch) {
            let start = i;
            i += 1;
            while i < len
                && (is_ident_cont(chars[i]) || (lang == LanguageId::Css && chars[i] == '-'))
            {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();

            // Peek next non-space char to detect function calls `foo(` or YAML/CSS keys `key:`.
            let mut peek = i;
            while peek < len && chars[peek] == ' ' {
                peek += 1;
            }
            let next_ch = chars.get(peek).copied();

            let group = if is_boolean_or_null(&word, lang) {
                HighlightGroup::Boolean
            } else if is_keyword(&word, lang) {
                HighlightGroup::Keyword
            } else if is_builtin_type(&word, lang) {
                HighlightGroup::Type
            } else if matches!(lang, LanguageId::Yaml | LanguageId::Css) && next_ch == Some(':') {
                HighlightGroup::Property
            } else if next_ch == Some('(') {
                HighlightGroup::Function
            } else if word.chars().next().is_some_and(char::is_uppercase)
                && word.chars().any(char::is_lowercase)
            {
                HighlightGroup::Type
            } else if word.len() >= 2
                && word
                    .chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
                && word.chars().any(|c| c.is_ascii_uppercase())
            {
                HighlightGroup::Constant
            } else {
                HighlightGroup::Plain
            };

            if group != HighlightGroup::Plain {
                push_span(out, start, i, group);
            }
            continue;
        }

        // 6. Operators & punctuation.
        if matches!(
            ch,
            '+' | '-' | '*' | '/' | '%' | '=' | '!' | '<' | '>' | '&' | '|' | '^' | '~' | '?'
        ) {
            push_span(out, i, i + 1, HighlightGroup::Operator);
            i += 1;
            continue;
        }
        if matches!(ch, '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';' | ':') {
            push_span(out, i, i + 1, HighlightGroup::Punctuation);
            i += 1;
            continue;
        }

        i += 1;
    }
}

fn scan_html_line(chars: &[char], line_idx: usize, out: &mut Vec<Span>) {
    let len = chars.len();
    let mut i = 0;
    let push = |out: &mut Vec<Span>, s: usize, e: usize, g: HighlightGroup| {
        if s < e {
            out.push(Span::new(
                Range::new(Position::new(line_idx, s), Position::new(line_idx, e)),
                g,
            ));
        }
    };

    while i < len {
        if chars[i] == '<' {
            let start = i;
            // Comment `<!-- ... -->`
            if i + 3 < len && chars[i + 1] == '!' && chars[i + 2] == '-' && chars[i + 3] == '-' {
                i += 4;
                while i + 2 < len
                    && !(chars[i] == '-' && chars[i + 1] == '-' && chars[i + 2] == '>')
                {
                    i += 1;
                }
                i = (i + 3).min(len);
                push(out, start, i, HighlightGroup::Comment);
                continue;
            }
            push(out, i, i + 1, HighlightGroup::Punctuation);
            i += 1;
            if i < len && (chars[i] == '/' || chars[i] == '!') {
                push(out, i, i + 1, HighlightGroup::Punctuation);
                i += 1;
            }
            let tag_start = i;
            while i < len && (chars[i].is_alphanumeric() || chars[i] == '-' || chars[i] == ':') {
                i += 1;
            }
            push(out, tag_start, i, HighlightGroup::Keyword);

            // Attributes inside tag until `>`.
            while i < len && chars[i] != '>' {
                if chars[i].is_whitespace() {
                    i += 1;
                } else if chars[i] == '"' || chars[i] == '\'' {
                    let q = chars[i];
                    let s = i;
                    i += 1;
                    while i < len && chars[i] != q {
                        i += 1;
                    }
                    if i < len {
                        i += 1;
                    }
                    push(out, s, i, HighlightGroup::String);
                } else if chars[i] == '=' || chars[i] == '/' {
                    push(out, i, i + 1, HighlightGroup::Punctuation);
                    i += 1;
                } else {
                    let s = i;
                    while i < len
                        && !chars[i].is_whitespace()
                        && chars[i] != '='
                        && chars[i] != '>'
                        && chars[i] != '/'
                    {
                        i += 1;
                    }
                    push(out, s, i, HighlightGroup::Attribute);
                }
            }
            if i < len && chars[i] == '>' {
                push(out, i, i + 1, HighlightGroup::Punctuation);
                i += 1;
            }
        } else {
            i += 1;
        }
    }
}

const fn is_ident_start(ch: char) -> bool {
    ch.is_ascii_alphabetic() || ch == '_' || ch == '$'
}

const fn is_ident_cont(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

const fn supports_slash_comments(lang: LanguageId) -> bool {
    matches!(
        lang,
        LanguageId::JavaScript
            | LanguageId::TypeScript
            | LanguageId::C
            | LanguageId::Cpp
            | LanguageId::Go
            | LanguageId::Java
            | LanguageId::Css
    )
}

const fn supports_hash_comments(lang: LanguageId) -> bool {
    matches!(
        lang,
        LanguageId::Python | LanguageId::Shell | LanguageId::Yaml | LanguageId::C | LanguageId::Cpp
    )
}

const fn supports_dash_comments(lang: LanguageId) -> bool {
    matches!(lang, LanguageId::Lua | LanguageId::Sql)
}

fn is_boolean_or_null(word: &str, lang: LanguageId) -> bool {
    match lang {
        LanguageId::Python => matches!(word, "True" | "False" | "None"),
        LanguageId::Lua => matches!(word, "true" | "false" | "nil"),
        LanguageId::Go => matches!(word, "true" | "false" | "nil" | "iota"),
        LanguageId::Sql => {
            let up = word.to_ascii_uppercase();
            matches!(up.as_str(), "TRUE" | "FALSE" | "NULL")
        }
        _ => matches!(
            word,
            "true" | "false" | "null" | "undefined" | "nullptr" | "NULL"
        ),
    }
}

fn is_keyword(word: &str, lang: LanguageId) -> bool {
    match lang {
        LanguageId::Python => matches!(
            word,
            "def"
                | "class"
                | "if"
                | "elif"
                | "else"
                | "for"
                | "while"
                | "in"
                | "not"
                | "and"
                | "or"
                | "return"
                | "yield"
                | "import"
                | "from"
                | "as"
                | "with"
                | "try"
                | "except"
                | "finally"
                | "raise"
                | "pass"
                | "break"
                | "continue"
                | "lambda"
                | "async"
                | "await"
                | "global"
                | "nonlocal"
                | "assert"
                | "del"
                | "is"
                | "match"
                | "case"
        ),
        LanguageId::JavaScript | LanguageId::TypeScript => matches!(
            word,
            "function"
                | "const"
                | "let"
                | "var"
                | "if"
                | "else"
                | "for"
                | "while"
                | "do"
                | "switch"
                | "case"
                | "default"
                | "break"
                | "continue"
                | "return"
                | "try"
                | "catch"
                | "finally"
                | "throw"
                | "new"
                | "this"
                | "super"
                | "class"
                | "extends"
                | "import"
                | "export"
                | "from"
                | "as"
                | "async"
                | "await"
                | "yield"
                | "typeof"
                | "instanceof"
                | "in"
                | "of"
                | "void"
                | "delete"
                | "interface"
                | "type"
                | "enum"
                | "implements"
                | "public"
                | "private"
                | "protected"
                | "readonly"
                | "abstract"
                | "namespace"
        ),
        LanguageId::C | LanguageId::Cpp => matches!(
            word,
            "if" | "else"
                | "for"
                | "while"
                | "do"
                | "switch"
                | "case"
                | "default"
                | "break"
                | "continue"
                | "return"
                | "goto"
                | "struct"
                | "union"
                | "enum"
                | "typedef"
                | "sizeof"
                | "static"
                | "extern"
                | "const"
                | "volatile"
                | "inline"
                | "class"
                | "public"
                | "private"
                | "protected"
                | "virtual"
                | "override"
                | "template"
                | "typename"
                | "namespace"
                | "using"
                | "new"
                | "delete"
                | "try"
                | "catch"
                | "throw"
                | "auto"
                | "constexpr"
                | "noexcept"
                | "this"
        ),
        LanguageId::Go => matches!(
            word,
            "package"
                | "import"
                | "func"
                | "return"
                | "var"
                | "const"
                | "type"
                | "struct"
                | "interface"
                | "map"
                | "chan"
                | "if"
                | "else"
                | "for"
                | "range"
                | "switch"
                | "case"
                | "default"
                | "break"
                | "continue"
                | "go"
                | "defer"
                | "select"
                | "fallthrough"
        ),
        LanguageId::Java => matches!(
            word,
            "package"
                | "import"
                | "public"
                | "private"
                | "protected"
                | "class"
                | "interface"
                | "enum"
                | "extends"
                | "implements"
                | "static"
                | "final"
                | "abstract"
                | "void"
                | "if"
                | "else"
                | "for"
                | "while"
                | "do"
                | "switch"
                | "case"
                | "default"
                | "break"
                | "continue"
                | "return"
                | "new"
                | "this"
                | "super"
                | "try"
                | "catch"
                | "finally"
                | "throw"
                | "throws"
                | "record"
                | "var"
        ),
        LanguageId::Lua => matches!(
            word,
            "local"
                | "function"
                | "end"
                | "if"
                | "then"
                | "elseif"
                | "else"
                | "for"
                | "in"
                | "while"
                | "do"
                | "repeat"
                | "until"
                | "return"
                | "break"
                | "and"
                | "or"
                | "not"
        ),
        LanguageId::Shell => matches!(
            word,
            "if" | "then"
                | "else"
                | "elif"
                | "fi"
                | "for"
                | "in"
                | "do"
                | "done"
                | "while"
                | "until"
                | "case"
                | "esac"
                | "function"
                | "local"
                | "export"
                | "return"
                | "exit"
                | "set"
                | "unset"
                | "shift"
                | "trap"
                | "source"
                | "exec"
        ),
        LanguageId::Sql => {
            let up = word.to_ascii_uppercase();
            matches!(
                up.as_str(),
                "SELECT"
                    | "FROM"
                    | "WHERE"
                    | "INSERT"
                    | "INTO"
                    | "VALUES"
                    | "UPDATE"
                    | "SET"
                    | "DELETE"
                    | "CREATE"
                    | "TABLE"
                    | "DROP"
                    | "ALTER"
                    | "JOIN"
                    | "LEFT"
                    | "RIGHT"
                    | "INNER"
                    | "ON"
                    | "GROUP"
                    | "BY"
                    | "ORDER"
                    | "LIMIT"
                    | "AND"
                    | "OR"
                    | "NOT"
                    | "AS"
                    | "DISTINCT"
                    | "HAVING"
                    | "UNION"
                    | "INDEX"
                    | "PRIMARY"
                    | "KEY"
            )
        }
        LanguageId::Css => matches!(word, "important" | "from" | "to" | "media" | "keyframes"),
        LanguageId::Yaml => false,
        _ => false,
    }
}

fn is_builtin_type(word: &str, lang: LanguageId) -> bool {
    match lang {
        LanguageId::Python => matches!(
            word,
            "int" | "float" | "str" | "bool" | "list" | "dict" | "set" | "tuple" | "bytes" | "self"
        ),
        LanguageId::TypeScript | LanguageId::JavaScript => matches!(
            word,
            "string"
                | "number"
                | "boolean"
                | "any"
                | "unknown"
                | "never"
                | "object"
                | "bigint"
                | "symbol"
                | "Promise"
                | "Array"
                | "Record"
                | "Map"
                | "Set"
        ),
        LanguageId::C | LanguageId::Cpp => matches!(
            word,
            "void"
                | "bool"
                | "char"
                | "short"
                | "int"
                | "long"
                | "float"
                | "double"
                | "signed"
                | "unsigned"
                | "size_t"
                | "uint8_t"
                | "uint16_t"
                | "uint32_t"
                | "uint64_t"
                | "int8_t"
                | "int16_t"
                | "int32_t"
                | "int64_t"
                | "std"
        ),
        LanguageId::Go => matches!(
            word,
            "bool"
                | "byte"
                | "rune"
                | "string"
                | "int"
                | "int8"
                | "int16"
                | "int32"
                | "int64"
                | "uint"
                | "uint8"
                | "uint16"
                | "uint32"
                | "uint64"
                | "float32"
                | "float64"
                | "error"
        ),
        LanguageId::Java => matches!(
            word,
            "boolean" | "byte" | "char" | "short" | "int" | "long" | "float" | "double" | "String"
        ),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vimrs_core::BufferId;

    #[test]
    fn highlights_python_keywords_strings_comments_and_functions() {
        let buf = Buffer::from_text(
            BufferId(1),
            "# greeting\ndef hello(name: str):\n    return \"hi\"\n",
        );
        let spans = highlight_lexical_lines(&buf, Range::lines(0, 3), LanguageId::Python);
        assert!(spans.iter().any(|s| s.group == HighlightGroup::Comment));
        assert!(spans.iter().any(|s| s.group == HighlightGroup::Keyword));
        assert!(spans.iter().any(|s| s.group == HighlightGroup::Function));
        assert!(spans.iter().any(|s| s.group == HighlightGroup::String));
    }
}
