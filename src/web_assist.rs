//! Native zero-RAM Web coding engine: HTML Auto-Close Tag, Close-on-Slash, Auto-Rename Tag,
//! Emmet-lite (`!`, `div.flex.p-4`), and HTML / CSS / Tailwind CSS autocomplete with live RGB
//! color swatches.

use vimrs_config::Color;
use vimrs_core::grapheme::{grapheme_count, grapheme_to_byte_offset};
use vimrs_core::{Buffer, Position};
use vimrs_syntax::LanguageId;

/// Category of an autocomplete suggestion item.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompletionKind {
    /// HTML element tag (`<div>`, `<button>`).
    HtmlTag,
    /// HTML / JSX attribute (`class=""`, `href=""`).
    HtmlAttr,
    /// CSS property (`display`, `border-radius`).
    CssProp,
    /// CSS property value (`flex`, `space-between`).
    CssValue,
    /// Tailwind CSS utility class (`bg-blue-500`, `flex`, `p-4`).
    Tailwind,
    /// Multi-line snippet or Emmet template.
    Snippet,
    /// Reserved language keyword (`fn`, `def`, `const`).
    Keyword,
    /// Variable or constant binding found in the buffer.
    Variable,
    /// Function, method, or macro found in the buffer.
    Function,
    /// Type, struct, enum, class, or trait found in the buffer.
    Type,
    /// Module, namespace, or package found in the buffer.
    Module,
}

impl CompletionKind {
    /// Short single-letter badge shown in the macOS completion popup.
    #[must_use]
    pub const fn badge(self) -> &'static str {
        match self {
            Self::HtmlTag => "T",
            Self::HtmlAttr => "A",
            Self::CssProp => "P",
            Self::CssValue => "V",
            Self::Tailwind => "W",
            Self::Snippet => "S",
            Self::Keyword => "K",
            Self::Variable => "V",
            Self::Function => "F",
            Self::Type => "C",
            Self::Module => "M",
        }
    }
}

/// A single suggestion item rendered in the floating autocomplete menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompletionItem {
    /// Display label in the popup list.
    pub label: String,
    /// Text inserted when accepted.
    pub insert_text: String,
    /// Concise CSS/HTML description shown on the right side.
    pub detail: String,
    /// Semantic kind badge.
    pub kind: CompletionKind,
    /// Optional live RGB color swatch (e.g. for Tailwind `bg-blue-500`).
    pub color_swatch: Option<Color>,
    /// 0-based grapheme column on the cursor line where replacement starts.
    pub replace_start_col: usize,
    /// Number of grapheme steps to move cursor backward after insertion (e.g. inside `""`).
    pub cursor_back_chars: usize,
}

/// HTML void elements that must never receive an auto-closing `</tag>`.
const VOID_HTML_TAGS: &[&str] = &[
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source",
    "track", "wbr",
];

/// Returns `true` if `lang` supports HTML/JSX auto-tag behaviors.
#[must_use]
pub const fn supports_html_tags(lang: LanguageId) -> bool {
    matches!(
        lang,
        LanguageId::Html | LanguageId::JavaScript | LanguageId::TypeScript
    )
}

/// Returns `true` if `tag` is an HTML5 void (self-closing) element.
#[must_use]
pub fn is_void_html_tag(tag: &str) -> bool {
    VOID_HTML_TAGS.contains(&tag.to_ascii_lowercase().as_str())
}

/// Checks if typing `>` at `(line, col_grapheme)` closes an opening HTML/JSX tag (`<div ...`)
/// and returns the tag name to auto-close (`</div>`).
#[must_use]
pub fn detect_auto_close_tag(line: &str, col_grapheme: usize) -> Option<String> {
    let byte_idx = grapheme_to_byte_offset(line, col_grapheme).min(line.len());
    let before = &line[..byte_idx];
    let open_idx = before.rfind('<')?;
    // Ensure there isn't already a `>` after that `<` (meaning we aren't inside a tag).
    let fragment = &before[open_idx + 1..];
    if fragment.contains('>') || fragment.is_empty() {
        return None;
    }
    // Skip closing tags `</div`, comments `<!--`, doctypes `<!DOCTYPE`, or self-closing `<img /`.
    if fragment.starts_with('/')
        || fragment.starts_with('!')
        || fragment.starts_with('?')
        || fragment.trim_end().ends_with('/')
    {
        return None;
    }

    let tag_name: String = fragment
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'))
        .collect();
    if tag_name.is_empty()
        || !tag_name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic())
    {
        return None;
    }
    if is_void_html_tag(&tag_name) {
        return None;
    }
    // Avoid closing generic TypeScript types like `Vec<String` if there's an identifier right before `<`.
    if open_idx > 0 {
        let prev = before[..open_idx].chars().last();
        if prev.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_') {
            return None;
        }
    }
    Some(tag_name)
}

/// Checks if typing `/` right after `<` (`</`) can auto-complete the innermost unclosed outer tag.
#[must_use]
pub fn find_unclosed_outer_tag(buffer: &Buffer, cursor: Position) -> Option<String> {
    let line = buffer.line_text(cursor.line)?;
    let byte_idx = grapheme_to_byte_offset(&line, cursor.col_grapheme).min(line.len());
    if !line[..byte_idx].ends_with('<') {
        return None;
    }

    let start_line = cursor.line.saturating_sub(80);
    let mut stack: Vec<String> = Vec::new();

    for l in start_line..=cursor.line {
        let text = buffer.line_text(l)?;
        let slice = if l == cursor.line {
            let cut = byte_idx.saturating_sub(1);
            &text[..cut]
        } else {
            &text
        };
        scan_tags_into_stack(slice, &mut stack);
    }

    stack.pop()
}

fn scan_tags_into_stack(text: &str, stack: &mut Vec<String>) {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    while i < len {
        if bytes[i] == b'<' {
            let Some(rel_end) = text[i + 1..].find('>') else {
                break;
            };
            let inside = text[i + 1..i + 1 + rel_end].trim();
            i = i + 1 + rel_end + 1;
            if inside.is_empty() || inside.starts_with('!') || inside.starts_with('?') {
                continue;
            }
            if let Some(closing) = inside.strip_prefix('/') {
                let name: String = closing
                    .trim_start()
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'))
                    .collect();
                if let Some(pos) = stack.iter().rposition(|t| t == &name) {
                    stack.truncate(pos);
                }
            } else if !inside.ends_with('/') {
                let name: String = inside
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'))
                    .collect();
                if !name.is_empty()
                    && name.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
                    && !is_void_html_tag(&name)
                {
                    stack.push(name);
                }
            }
        } else {
            i += 1;
        }
    }
}

/// Checks if pressing `Enter` sits directly between an opening and closing HTML tag (`<div>|</div>`),
/// returning `(replacement_text, delta_line, new_col)` for a clean 3-line indented block.
#[must_use]
pub fn smart_html_tag_enter(
    line: &str,
    col_grapheme: usize,
    tabstop: usize,
    expandtab: bool,
) -> Option<(String, usize, usize)> {
    let byte_idx = grapheme_to_byte_offset(line, col_grapheme).min(line.len());
    let before = &line[..byte_idx];
    let after = &line[byte_idx..];

    if !before.trim_end().ends_with('>') || !after.trim_start().starts_with("</") {
        return None;
    }

    let base_indent: String = line
        .chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .collect();
    let base_cols = grapheme_count(&base_indent);
    let unit = if expandtab {
        " ".repeat(tabstop.max(1))
    } else {
        String::from("\t")
    };
    let unit_cols = grapheme_count(&unit);

    let rep = format!("\n{base_indent}{unit}\n{base_indent}");
    Some((rep, 1, base_cols + unit_cols))
}

/// Checks if the cursor is inside an opening tag name `<tagName ...>` on `line`, returning
/// `(tag_name, closing_tag_byte_range_in_buffer)` when a paired `</tagName>` exists within ±40 lines
/// so Auto-Rename Tag can keep opening and closing tags in sync.
#[must_use]
pub fn extract_opening_tag_at_cursor(
    line: &str,
    col_grapheme: usize,
) -> Option<(String, usize, usize)> {
    let byte_idx = grapheme_to_byte_offset(line, col_grapheme).min(line.len());
    let before = &line[..byte_idx];
    let lt = before.rfind('<')?;
    let after_lt = &line[lt + 1..];
    if after_lt.starts_with('/') || after_lt.starts_with('!') || after_lt.starts_with('?') {
        return None;
    }
    let name_len = after_lt
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
        .count();
    let name_start = lt + 1;
    let name_end = name_start + name_len;
    if byte_idx < name_start || byte_idx > name_end || name_len == 0 {
        return None;
    }
    // Must actually be a closed tag `<name...>` on this line so we don't misfire mid-typing.
    if !after_lt[name_len..].contains('>') {
        return None;
    }
    Some((line[name_start..name_end].to_owned(), name_start, name_end))
}

/// Finds the matching `</old_tag>` position `(line, start_col_grapheme, end_col_grapheme)` starting
/// right after the opening tag at `(open_line, open_tag_end_byte)`.
#[must_use]
pub fn find_matching_closing_tag(
    buffer: &Buffer,
    open_line: usize,
    open_tag_end_byte: usize,
    old_tag: &str,
) -> Option<(usize, usize, usize)> {
    if old_tag.is_empty() || is_void_html_tag(old_tag) {
        return None;
    }
    let max_line = (open_line + 60).min(buffer.len_lines());
    let mut depth = 1usize;
    let open_pat = format!("<{old_tag}");
    let close_pat = format!("</{old_tag}>");

    for l in open_line..max_line {
        let text = buffer.line_text(l)?;
        let mut idx = if l == open_line {
            open_tag_end_byte.min(text.len())
        } else {
            0
        };
        while idx < text.len() {
            let rem = &text[idx..];
            if rem.starts_with(&close_pat) {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    let name_byte_start = idx + 2;
                    let name_byte_end = name_byte_start + old_tag.len();
                    let start_col = grapheme_count(&text[..name_byte_start]);
                    let end_col = grapheme_count(&text[..name_byte_end]);
                    return Some((l, start_col, end_col));
                }
                idx += close_pat.len();
            } else if rem.starts_with(&open_pat) {
                let next_byte = rem.as_bytes().get(open_pat.len()).copied();
                if matches!(next_byte, Some(b'>' | b' ' | b'\t' | b'/')) {
                    depth += 1;
                }
                idx += open_pat.len();
            } else {
                idx += rem.chars().next().map_or(1, char::len_utf8);
            }
        }
    }
    None
}

/// Attempts an Emmet-lite expansion right before `col_grapheme` on `line` when pressing `Tab`:
/// - `!` -> full HTML5 + Tailwind CSS CDN starter template
/// - `div.flex.p-4` / `button#save.bg-blue-500` -> `<div class="flex p-4">|</div>`
///
/// Returns `(replace_start_col, expanded_text, cursor_line_offset, cursor_col)`.
#[must_use]
pub fn try_emmet_expand(
    line: &str,
    col_grapheme: usize,
    lang: LanguageId,
) -> Option<(usize, String, usize, usize)> {
    if !supports_html_tags(lang) {
        return None;
    }
    let byte_idx = grapheme_to_byte_offset(line, col_grapheme).min(line.len());
    let before = &line[..byte_idx];
    let token_start = before
        .rfind(|c: char| c.is_whitespace() || matches!(c, '>' | '<' | '"' | '\'' | '(' | '{'))
        .map_or(0, |i| i + 1);
    let token = &before[token_start..];
    if token.is_empty() {
        return None;
    }
    let replace_start_col = grapheme_count(&before[..token_start]);

    // 1. `!` or `html:5` -> full HTML5 + Tailwind starter page.
    if lang == LanguageId::Html && (token == "!" || token == "html:5") {
        let tpl = "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n    <meta charset=\"UTF-8\">\n    <meta name=\"viewport\" content=\"width=device-width, initial-scale=1.0\">\n    <title>Document</title>\n    <script src=\"https://cdn.tailwindcss.com\"></script>\n</head>\n<body class=\"bg-slate-950 text-slate-100 min-h-screen p-8\">\n    \n</body>\n</html>";
        return Some((replace_start_col, tpl.to_owned(), 9, 4));
    }

    // 2. `tag.class1.class2` or `tag#id.class1` (must contain `.` or `#` to avoid firing on normal words).
    if !token.contains('.') && !token.contains('#') {
        return None;
    }
    if token.starts_with('.') && token.len() > 1 {
        // `.card.p-4` shorthand -> `<div class="card p-4"></div>`
        let classes: Vec<&str> = token[1..].split('.').filter(|s| !s.is_empty()).collect();
        if classes.is_empty() {
            return None;
        }
        let attr = if lang == LanguageId::Html {
            "class"
        } else {
            "className"
        };
        let open = format!("<div {attr}=\"{}\">", classes.join(" "));
        let cursor_col = replace_start_col + grapheme_count(&open);
        return Some((replace_start_col, format!("{open}</div>"), 0, cursor_col));
    }

    let first_sep = token.find(['.', '#'])?;
    let tag = &token[..first_sep];
    if tag.is_empty() || !tag.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        return None;
    }
    if !HTML_TAGS.iter().any(|(t, _)| *t == tag) {
        return None;
    }

    let mut id_val: Option<String> = None;
    let mut classes: Vec<String> = Vec::new();
    let mut cur_kind = ' ';
    let mut cur_buf = String::new();

    for ch in token[first_sep..].chars() {
        if ch == '.' || ch == '#' {
            if !cur_buf.is_empty() {
                if cur_kind == '#' {
                    id_val = Some(cur_buf.clone());
                } else if cur_kind == '.' {
                    classes.push(cur_buf.clone());
                }
                cur_buf.clear();
            }
            cur_kind = ch;
        } else {
            cur_buf.push(ch);
        }
    }
    if !cur_buf.is_empty() {
        if cur_kind == '#' {
            id_val = Some(cur_buf);
        } else if cur_kind == '.' {
            classes.push(cur_buf);
        }
    }

    let attr_name = if lang == LanguageId::Html {
        "class"
    } else {
        "className"
    };
    let mut open = format!("<{tag}");
    if let Some(id) = id_val {
        open.push_str(&format!(" id=\"{id}\""));
    }
    if !classes.is_empty() {
        open.push_str(&format!(" {attr_name}=\"{}\"", classes.join(" ")));
    }
    if is_void_html_tag(tag) {
        open.push_str(" />");
        let cursor_col = replace_start_col + grapheme_count(&open);
        return Some((replace_start_col, open, 0, cursor_col));
    }
    open.push('>');
    let cursor_col = replace_start_col + grapheme_count(&open);
    Some((replace_start_col, format!("{open}</{tag}>"), 0, cursor_col))
}

/// Computes context-aware HTML / CSS / Tailwind CSS autocomplete suggestions at `cursor`.
#[must_use]
pub fn compute_web_completions(
    buffer: &Buffer,
    cursor: Position,
    lang: LanguageId,
) -> Vec<CompletionItem> {
    if !matches!(
        lang,
        LanguageId::Html | LanguageId::Css | LanguageId::JavaScript | LanguageId::TypeScript
    ) {
        return Vec::new();
    }
    let Some(line) = buffer.line_text(cursor.line) else {
        return Vec::new();
    };
    let byte_idx = grapheme_to_byte_offset(&line, cursor.col_grapheme).min(line.len());
    let before = &line[..byte_idx];

    // 1. Tailwind CSS inside `class="..."` / `className="..."` / `@apply ...`.
    if let Some((prefix, start_col)) = extract_tailwind_prefix(before) {
        if !prefix.is_empty() {
            return suggest_tailwind(&prefix, start_col);
        }
    }

    // 2. CSS property/value completions inside `.css` or `<style>` block.
    if lang == LanguageId::Css || is_inside_style_block(buffer, cursor.line) {
        return suggest_css(before);
    }

    // 3. HTML tag / attribute completions inside `.html` / `.jsx` / `.tsx`.
    if supports_html_tags(lang) {
        return suggest_html(before, lang);
    }

    Vec::new()
}

fn is_inside_style_block(buffer: &Buffer, cursor_line: usize) -> bool {
    let start = cursor_line.saturating_sub(120);
    let mut in_style = false;
    for l in start..=cursor_line {
        if let Some(t) = buffer.line_text(l) {
            let low = t.to_ascii_lowercase();
            if low.contains("<style") {
                in_style = true;
            }
            if low.contains("</style>") {
                in_style = false;
            }
        }
    }
    in_style
}

fn extract_tailwind_prefix(before: &str) -> Option<(String, usize)> {
    // Detect `@apply ...` in CSS.
    if let Some(apply_idx) = before.rfind("@apply ") {
        let after = &before[apply_idx + 7..];
        if !after.contains(';') {
            let word_start = apply_idx + 7 + after.rfind(char::is_whitespace).map_or(0, |i| i + 1);
            return Some((
                before[word_start..].to_owned(),
                grapheme_count(&before[..word_start]),
            ));
        }
    }

    // Detect `class="...` or `className="...` (single or double quote) still unclosed.
    for attr in ["className=\"", "className='", "class=\"", "class='"] {
        if let Some(idx) = before.rfind(attr) {
            let quote = attr.as_bytes()[attr.len() - 1] as char;
            let content = &before[idx + attr.len()..];
            if !content.contains(quote) {
                let word_offset = content.rfind(char::is_whitespace).map_or(0, |i| i + 1);
                let abs_start = idx + attr.len() + word_offset;
                return Some((
                    before[abs_start..].to_owned(),
                    grapheme_count(&before[..abs_start]),
                ));
            }
        }
    }
    None
}

fn suggest_tailwind(raw_prefix: &str, start_col: usize) -> Vec<CompletionItem> {
    // Support state/responsive variants like `hover:bg-blue-` or `md:flex`.
    let (variant_prefix, core_needle) = match raw_prefix.rfind(':') {
        Some(idx) => (&raw_prefix[..=idx], &raw_prefix[idx + 1..]),
        None => ("", raw_prefix),
    };
    let needle_low = core_needle.to_ascii_lowercase();
    let mut results = Vec::new();

    // 1. Dynamic Tailwind color classes (`bg-`, `text-`, `border-`, `ring-`, `from-`, `to-`).
    for &(prop_prefix, css_prop) in TAILWIND_COLOR_PREFIXES {
        if needle_low.starts_with(prop_prefix)
            || (needle_low.len() >= 2 && prop_prefix.starts_with(&needle_low))
        {
            let rest = needle_low.strip_prefix(prop_prefix).unwrap_or("");
            for &(cname, shades) in TAILWIND_COLORS {
                for &(shade, hex_r, hex_g, hex_b) in shades {
                    let full_core = format!("{prop_prefix}{cname}-{shade}");
                    if full_core.starts_with(&needle_low)
                        || (!rest.is_empty() && full_core.contains(&needle_low))
                    {
                        let label = format!("{variant_prefix}{full_core}");
                        results.push(CompletionItem {
                            label: label.clone(),
                            insert_text: label,
                            detail: format!("{css_prop}: #{hex_r:02x}{hex_g:02x}{hex_b:02x};"),
                            kind: CompletionKind::Tailwind,
                            color_swatch: Some(Color::rgb(hex_r, hex_g, hex_b)),
                            replace_start_col: start_col,
                            cursor_back_chars: 0,
                        });
                        if results.len() >= 14 {
                            return results;
                        }
                    }
                }
            }
        }
    }

    // 2. Core Tailwind utility classes.
    for &(util, css) in TAILWIND_UTILITIES {
        if util.starts_with(&needle_low) {
            let label = format!("{variant_prefix}{util}");
            results.push(CompletionItem {
                label: label.clone(),
                insert_text: label,
                detail: css.to_owned(),
                kind: CompletionKind::Tailwind,
                color_swatch: None,
                replace_start_col: start_col,
                cursor_back_chars: 0,
            });
            if results.len() >= 14 {
                return results;
            }
        }
    }

    // 3. Variant prefixes (`hover:`, `focus:`, `dark:`, `sm:`, `md:`, `lg:`) if no variant yet.
    if variant_prefix.is_empty() {
        for &(variant, desc) in TAILWIND_VARIANTS {
            if variant.starts_with(&needle_low) {
                results.push(CompletionItem {
                    label: variant.to_owned(),
                    insert_text: variant.to_owned(),
                    detail: desc.to_owned(),
                    kind: CompletionKind::Tailwind,
                    color_swatch: None,
                    replace_start_col: start_col,
                    cursor_back_chars: 0,
                });
                if results.len() >= 14 {
                    break;
                }
            }
        }
    }

    results
}

fn suggest_html(before: &str, lang: LanguageId) -> Vec<CompletionItem> {
    let Some(lt) = before.rfind('<') else {
        return Vec::new();
    };
    let inside = &before[lt + 1..];
    if inside.contains('>') || inside.starts_with('/') || inside.starts_with('!') {
        return Vec::new();
    }

    // Tag name completion (`<bu` -> `button`).
    if !inside.contains(char::is_whitespace) {
        if inside.is_empty() {
            return Vec::new();
        }
        let needle = inside.to_ascii_lowercase();
        let start_col = grapheme_count(&before[..lt + 1]);
        let mut out = Vec::new();
        for &(tag, desc) in HTML_TAGS {
            if tag.starts_with(&needle) {
                out.push(CompletionItem {
                    label: tag.to_owned(),
                    insert_text: tag.to_owned(),
                    detail: desc.to_owned(),
                    kind: CompletionKind::HtmlTag,
                    color_swatch: None,
                    replace_start_col: start_col,
                    cursor_back_chars: 0,
                });
                if out.len() >= 12 {
                    break;
                }
            }
        }
        return out;
    }

    // Attribute completion inside `<tag ...` after space.
    let word_off = inside.rfind(char::is_whitespace).map_or(0, |i| i + 1);
    let attr_prefix = &inside[word_off..];
    if attr_prefix.is_empty() || attr_prefix.contains('=') || attr_prefix.contains('"') {
        return Vec::new();
    }
    let needle = attr_prefix.to_ascii_lowercase();
    let start_col = grapheme_count(&before[..lt + 1 + word_off]);
    let mut out = Vec::new();
    for &(attr, insert, back, desc) in HTML_ATTRS {
        if lang == LanguageId::Html && attr == "className" {
            continue;
        }
        if attr.to_ascii_lowercase().starts_with(&needle) {
            out.push(CompletionItem {
                label: attr.to_owned(),
                insert_text: insert.to_owned(),
                detail: desc.to_owned(),
                kind: CompletionKind::HtmlAttr,
                color_swatch: None,
                replace_start_col: start_col,
                cursor_back_chars: back,
            });
            if out.len() >= 12 {
                break;
            }
        }
    }
    out
}

fn suggest_css(before: &str) -> Vec<CompletionItem> {
    // Check if we're after `property: ` for value suggestions.
    if let Some(colon) = before.rfind(':') {
        let after_colon = &before[colon + 1..];
        if !after_colon.contains(';') && !after_colon.contains('{') {
            let prop_slice = before[..colon].trim();
            let prop_name = prop_slice
                .rsplit(|c: char| c.is_whitespace() || matches!(c, '{' | ';'))
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            let val_trim = after_colon.trim_start();
            let start_col = grapheme_count(&before[..before.len() - val_trim.len()]);
            let needle = val_trim.to_ascii_lowercase();
            let mut out = Vec::new();
            for &(prop, vals) in CSS_VALUES {
                if prop == prop_name {
                    for &v in vals {
                        if v.starts_with(&needle) {
                            out.push(CompletionItem {
                                label: v.to_owned(),
                                insert_text: format!("{v};"),
                                detail: format!("{prop}: {v};"),
                                kind: CompletionKind::CssValue,
                                color_swatch: None,
                                replace_start_col: start_col,
                                cursor_back_chars: 0,
                            });
                        }
                    }
                    return out;
                }
            }
            return Vec::new();
        }
    }

    // Property name completion.
    let word_start = before
        .rfind(|c: char| c.is_whitespace() || matches!(c, '{' | ';' | '}'))
        .map_or(0, |i| i + 1);
    let prefix = &before[word_start..];
    if prefix.is_empty() {
        return Vec::new();
    }
    let needle = prefix.to_ascii_lowercase();
    let start_col = grapheme_count(&before[..word_start]);
    let mut out = Vec::new();
    for &(prop, desc) in CSS_PROPERTIES {
        if prop.starts_with(&needle) {
            out.push(CompletionItem {
                label: prop.to_owned(),
                insert_text: format!("{prop}: "),
                detail: desc.to_owned(),
                kind: CompletionKind::CssProp,
                color_swatch: None,
                replace_start_col: start_col,
                cursor_back_chars: 0,
            });
            if out.len() >= 12 {
                break;
            }
        }
    }
    out
}

const HTML_TAGS: &[(&str, &str)] = &[
    ("div", "Generic block container"),
    ("section", "Thematic document section"),
    ("header", "Header / top bar container"),
    ("main", "Primary page content"),
    ("footer", "Page or section footer"),
    ("nav", "Navigation links container"),
    ("article", "Self-contained content"),
    ("aside", "Sidebar or secondary content"),
    ("button", "Clickable button control"),
    ("input", "Interactive form input (void)"),
    ("form", "HTML form container"),
    ("label", "Caption for a form input"),
    ("select", "Dropdown selection control"),
    ("option", "Option inside <select>"),
    ("textarea", "Multi-line text input"),
    ("a", "Hyperlink anchor"),
    ("img", "Embedded image (void)"),
    ("span", "Inline text container"),
    ("p", "Paragraph text"),
    ("h1", "Top-level heading"),
    ("h2", "Section heading"),
    ("h3", "Subsection heading"),
    ("h4", "Heading level 4"),
    ("ul", "Unordered bullet list"),
    ("ol", "Ordered numbered list"),
    ("li", "List item"),
    ("table", "Data table"),
    ("thead", "Table header group"),
    ("tbody", "Table body group"),
    ("tr", "Table row"),
    ("th", "Table header cell"),
    ("td", "Table data cell"),
    ("script", "JavaScript block or module"),
    ("style", "Embedded CSS stylesheet"),
    ("link", "External resource link (void)"),
    ("meta", "Document metadata (void)"),
    ("svg", "Scalable Vector Graphics"),
    ("dialog", "Native modal dialog"),
    ("code", "Inline code snippet"),
    ("pre", "Preformatted text block"),
];

const HTML_ATTRS: &[(&str, &str, usize, &str)] = &[
    ("class", "class=\"\"", 1, "CSS / Tailwind classes"),
    (
        "className",
        "className=\"\"",
        1,
        "JSX / React Tailwind classes",
    ),
    ("id", "id=\"\"", 1, "Unique element identifier"),
    ("href", "href=\"\"", 1, "Link destination URL"),
    ("src", "src=\"\"", 1, "Image or script source URL"),
    ("alt", "alt=\"\"", 1, "Accessible image description"),
    ("type", "type=\"\"", 1, "Input or button type"),
    ("name", "name=\"\"", 1, "Form field name"),
    ("value", "value=\"\"", 1, "Control value"),
    ("placeholder", "placeholder=\"\"", 1, "Input hint text"),
    ("style", "style=\"\"", 1, "Inline CSS declarations"),
    ("title", "title=\"\"", 1, "Advisory tooltip text"),
    ("target", "target=\"_blank\"", 0, "Open link in new tab"),
    ("rel", "rel=\"noopener noreferrer\"", 0, "Link relationship"),
    ("aria-label", "aria-label=\"\"", 1, "Accessible label"),
    ("disabled", "disabled", 0, "Disable interactive control"),
    ("required", "required", 0, "Require form field input"),
    ("onClick", "onClick={}", 1, "JSX click event handler"),
    ("onChange", "onChange={}", 1, "JSX change event handler"),
];

const CSS_PROPERTIES: &[(&str, &str)] = &[
    ("display", "Layout box type (flex, grid, block)"),
    ("flex-direction", "Main axis direction (row, column)"),
    ("justify-content", "Main-axis alignment"),
    ("align-items", "Cross-axis alignment"),
    ("flex-wrap", "Wrap flex items across lines"),
    ("gap", "Space between flex/grid children"),
    ("grid-template-columns", "Define CSS Grid columns"),
    ("position", "Positioning scheme (relative, absolute, fixed)"),
    ("inset", "Shorthand for top/right/bottom/left"),
    ("top", "Top offset"),
    ("right", "Right offset"),
    ("bottom", "Bottom offset"),
    ("left", "Left offset"),
    ("width", "Element width"),
    ("height", "Element height"),
    ("min-height", "Minimum height"),
    ("max-width", "Maximum width"),
    ("padding", "Inner spacing"),
    ("margin", "Outer spacing"),
    ("background-color", "Background fill color"),
    ("background", "Background shorthand"),
    ("color", "Text foreground color"),
    ("font-size", "Typography size"),
    ("font-weight", "Typography weight (400..700)"),
    ("font-family", "Font stack"),
    ("line-height", "Line spacing"),
    ("text-align", "Horizontal text alignment"),
    ("border", "Border width, style, and color"),
    ("border-radius", "Rounded corner radius"),
    ("box-shadow", "Elevation drop shadow"),
    ("opacity", "Element transparency (0..1)"),
    ("overflow", "Overflow clipping/scrolling"),
    ("z-index", "Stacking layer order"),
    ("cursor", "Pointer cursor style"),
    ("transition", "Smooth property transition"),
    ("transform", "2D/3D GPU transform"),
    ("backdrop-filter", "Glassmorphism backdrop blur"),
];

const CSS_VALUES: &[(&str, &[&str])] = &[
    (
        "display",
        &[
            "flex",
            "grid",
            "block",
            "inline-flex",
            "inline-block",
            "none",
        ],
    ),
    (
        "flex-direction",
        &["row", "column", "row-reverse", "column-reverse"],
    ),
    (
        "justify-content",
        &[
            "center",
            "space-between",
            "space-around",
            "space-evenly",
            "flex-start",
            "flex-end",
        ],
    ),
    (
        "align-items",
        &["center", "flex-start", "flex-end", "stretch", "baseline"],
    ),
    (
        "position",
        &["relative", "absolute", "fixed", "sticky", "static"],
    ),
    ("overflow", &["hidden", "auto", "scroll", "visible"]),
    (
        "cursor",
        &["pointer", "default", "text", "not-allowed", "grab"],
    ),
    ("text-align", &["left", "center", "right", "justify"]),
];

const TAILWIND_VARIANTS: &[(&str, &str)] = &[
    ("hover:", "Apply on pointer hover"),
    ("focus:", "Apply when element is focused"),
    ("active:", "Apply while pressed"),
    ("dark:", "Apply in dark mode"),
    ("sm:", "@media (min-width: 640px)"),
    ("md:", "@media (min-width: 768px)"),
    ("lg:", "@media (min-width: 1024px)"),
    ("xl:", "@media (min-width: 1280px)"),
    ("disabled:", "Apply when disabled"),
    ("group-hover:", "Apply when parent .group is hovered"),
];

const TAILWIND_COLOR_PREFIXES: &[(&str, &str)] = &[
    ("bg-", "background-color"),
    ("text-", "color"),
    ("border-", "border-color"),
    ("ring-", "--tw-ring-color"),
    ("from-", "--tw-gradient-from"),
    ("to-", "--tw-gradient-to"),
];

#[allow(clippy::type_complexity)]
const TAILWIND_COLORS: &[(&str, &[(&str, u8, u8, u8)])] = &[
    (
        "slate",
        &[
            ("100", 0xf1, 0xf5, 0xf9),
            ("300", 0xcb, 0xd5, 0xe1),
            ("500", 0x64, 0x74, 0x8b),
            ("700", 0x33, 0x41, 0x55),
            ("800", 0x1e, 0x29, 0x3b),
            ("900", 0x0f, 0x17, 0x2a),
            ("950", 0x02, 0x06, 0x17),
        ],
    ),
    (
        "gray",
        &[
            ("100", 0xf3, 0xf4, 0xf6),
            ("300", 0xd1, 0xd5, 0xdb),
            ("500", 0x6b, 0x72, 0x80),
            ("700", 0x37, 0x41, 0x51),
            ("900", 0x11, 0x18, 0x27),
        ],
    ),
    (
        "zinc",
        &[
            ("100", 0xf4, 0xf4, 0xf5),
            ("400", 0xa1, 0xa1, 0xaa),
            ("700", 0x3f, 0x3f, 0x46),
            ("800", 0x27, 0x27, 0x2a),
            ("900", 0x18, 0x18, 0x1b),
        ],
    ),
    (
        "blue",
        &[
            ("400", 0x60, 0xa5, 0xfa),
            ("500", 0x3b, 0x82, 0xf6),
            ("600", 0x25, 0x63, 0xeb),
            ("700", 0x1d, 0x4e, 0xd8),
        ],
    ),
    (
        "sky",
        &[
            ("400", 0x38, 0xbd, 0xf8),
            ("500", 0x0e, 0xa5, 0xe9),
            ("600", 0x02, 0x84, 0xc7),
        ],
    ),
    (
        "indigo",
        &[
            ("400", 0x81, 0x8c, 0xf8),
            ("500", 0x63, 0x66, 0xf1),
            ("600", 0x4f, 0x46, 0xe5),
        ],
    ),
    (
        "violet",
        &[
            ("400", 0xa7, 0x8b, 0xfa),
            ("500", 0x8b, 0x5c, 0xf6),
            ("600", 0x7c, 0x3a, 0xed),
        ],
    ),
    (
        "purple",
        &[
            ("400", 0xc0, 0x84, 0xfc),
            ("500", 0xa8, 0x55, 0xf7),
            ("600", 0x93, 0x33, 0xea),
        ],
    ),
    (
        "emerald",
        &[
            ("400", 0x34, 0xd3, 0x99),
            ("500", 0x10, 0xb9, 0x81),
            ("600", 0x05, 0x96, 0x69),
        ],
    ),
    (
        "green",
        &[
            ("400", 0x4a, 0xde, 0x80),
            ("500", 0x22, 0xc5, 0x5e),
            ("600", 0x16, 0xa3, 0x4a),
        ],
    ),
    (
        "teal",
        &[("400", 0x2d, 0xd4, 0xbf), ("500", 0x14, 0xb8, 0xa6)],
    ),
    (
        "amber",
        &[("400", 0xfb, 0xbf, 0x24), ("500", 0xf5, 0x9e, 0x0b)],
    ),
    (
        "orange",
        &[("400", 0xfb, 0x92, 0x3c), ("500", 0xf9, 0x73, 0x16)],
    ),
    (
        "red",
        &[
            ("400", 0xf8, 0x71, 0x71),
            ("500", 0xef, 0x44, 0x44),
            ("600", 0xdc, 0x26, 0x26),
        ],
    ),
    (
        "rose",
        &[("400", 0xfb, 0x71, 0x85), ("500", 0xf4, 0x3f, 0x5e)],
    ),
    (
        "pink",
        &[("400", 0xf4, 0x72, 0xb6), ("500", 0xec, 0x48, 0x99)],
    ),
];

const TAILWIND_UTILITIES: &[(&str, &str)] = &[
    // Layout & Flexbox / Grid
    ("flex", "display: flex;"),
    ("inline-flex", "display: inline-flex;"),
    ("flex-col", "flex-direction: column;"),
    ("flex-row", "flex-direction: row;"),
    ("flex-wrap", "flex-wrap: wrap;"),
    ("flex-1", "flex: 1 1 0%;"),
    ("items-center", "align-items: center;"),
    ("items-start", "align-items: flex-start;"),
    ("items-end", "align-items: flex-end;"),
    ("justify-center", "justify-content: center;"),
    ("justify-between", "justify-content: space-between;"),
    ("justify-around", "justify-content: space-around;"),
    ("justify-end", "justify-content: flex-end;"),
    ("grid", "display: grid;"),
    (
        "grid-cols-1",
        "grid-template-columns: repeat(1, minmax(0, 1fr));",
    ),
    (
        "grid-cols-2",
        "grid-template-columns: repeat(2, minmax(0, 1fr));",
    ),
    (
        "grid-cols-3",
        "grid-template-columns: repeat(3, minmax(0, 1fr));",
    ),
    (
        "grid-cols-4",
        "grid-template-columns: repeat(4, minmax(0, 1fr));",
    ),
    ("block", "display: block;"),
    ("inline-block", "display: inline-block;"),
    ("hidden", "display: none;"),
    ("relative", "position: relative;"),
    ("absolute", "position: absolute;"),
    ("fixed", "position: fixed;"),
    ("sticky", "position: sticky;"),
    ("inset-0", "inset: 0px;"),
    ("z-10", "z-index: 10;"),
    ("z-50", "z-index: 50;"),
    // Spacing
    ("gap-1", "gap: 0.25rem;"),
    ("gap-2", "gap: 0.5rem;"),
    ("gap-3", "gap: 0.75rem;"),
    ("gap-4", "gap: 1rem;"),
    ("gap-6", "gap: 1.5rem;"),
    ("gap-8", "gap: 2rem;"),
    ("p-0", "padding: 0px;"),
    ("p-1", "padding: 0.25rem;"),
    ("p-2", "padding: 0.5rem;"),
    ("p-3", "padding: 0.75rem;"),
    ("p-4", "padding: 1rem;"),
    ("p-6", "padding: 1.5rem;"),
    ("p-8", "padding: 2rem;"),
    ("px-2", "padding-inline: 0.5rem;"),
    ("px-3", "padding-inline: 0.75rem;"),
    ("px-4", "padding-inline: 1rem;"),
    ("px-6", "padding-inline: 1.5rem;"),
    ("py-1", "padding-block: 0.25rem;"),
    ("py-2", "padding-block: 0.5rem;"),
    ("py-3", "padding-block: 0.75rem;"),
    ("py-4", "padding-block: 1rem;"),
    ("m-0", "margin: 0px;"),
    ("m-2", "margin: 0.5rem;"),
    ("m-4", "margin: 1rem;"),
    ("mx-auto", "margin-inline: auto;"),
    ("mt-2", "margin-top: 0.5rem;"),
    ("mt-4", "margin-top: 1rem;"),
    ("mb-2", "margin-bottom: 0.5rem;"),
    ("mb-4", "margin-bottom: 1rem;"),
    ("space-y-2", "vertical child spacing 0.5rem"),
    ("space-y-4", "vertical child spacing 1rem"),
    // Sizing
    ("w-full", "width: 100%;"),
    ("w-screen", "width: 100vw;"),
    ("w-fit", "width: fit-content;"),
    ("h-full", "height: 100%;"),
    ("h-screen", "height: 100vh;"),
    ("min-h-screen", "min-height: 100vh;"),
    ("max-w-md", "max-width: 28rem;"),
    ("max-w-xl", "max-width: 36rem;"),
    ("max-w-4xl", "max-width: 56rem;"),
    ("max-w-6xl", "max-width: 72rem;"),
    ("container", "responsive container width"),
    // Typography
    ("text-xs", "font-size: 0.75rem;"),
    ("text-sm", "font-size: 0.875rem;"),
    ("text-base", "font-size: 1rem;"),
    ("text-lg", "font-size: 1.125rem;"),
    ("text-xl", "font-size: 1.25rem;"),
    ("text-2xl", "font-size: 1.5rem;"),
    ("text-3xl", "font-size: 1.875rem;"),
    ("text-4xl", "font-size: 2.25rem;"),
    ("text-white", "color: #ffffff;"),
    ("text-black", "color: #000000;"),
    ("text-center", "text-align: center;"),
    ("text-left", "text-align: left;"),
    ("text-right", "text-align: right;"),
    ("font-normal", "font-weight: 400;"),
    ("font-medium", "font-weight: 500;"),
    ("font-semibold", "font-weight: 600;"),
    ("font-bold", "font-weight: 700;"),
    ("tracking-tight", "letter-spacing: -0.025em;"),
    ("leading-relaxed", "line-height: 1.625;"),
    ("truncate", "overflow: hidden; text-overflow: ellipsis;"),
    // Colors & Surfaces
    ("bg-white", "background-color: #ffffff;"),
    ("bg-black", "background-color: #000000;"),
    ("bg-transparent", "background-color: transparent;"),
    ("bg-gradient-to-r", "linear-gradient(to right, ...)"),
    // Borders & Effects
    ("border", "border-width: 1px;"),
    ("border-2", "border-width: 2px;"),
    ("border-b", "border-bottom-width: 1px;"),
    ("rounded", "border-radius: 0.25rem;"),
    ("rounded-md", "border-radius: 0.375rem;"),
    ("rounded-lg", "border-radius: 0.5rem;"),
    ("rounded-xl", "border-radius: 0.75rem;"),
    ("rounded-2xl", "border-radius: 1rem;"),
    ("rounded-full", "border-radius: 9999px;"),
    ("shadow", "box-shadow: 0 1px 3px rgb(0 0 0 / 0.1);"),
    ("shadow-md", "box-shadow: 0 4px 6px rgb(0 0 0 / 0.1);"),
    ("shadow-lg", "box-shadow: 0 10px 15px rgb(0 0 0 / 0.1);"),
    ("shadow-xl", "box-shadow: 0 20px 25px rgb(0 0 0 / 0.1);"),
    ("backdrop-blur-md", "backdrop-filter: blur(12px);"),
    ("opacity-50", "opacity: 0.5;"),
    ("opacity-75", "opacity: 0.75;"),
    ("overflow-hidden", "overflow: hidden;"),
    ("overflow-auto", "overflow: auto;"),
    ("cursor-pointer", "cursor: pointer;"),
    ("select-none", "user-select: none;"),
    (
        "transition",
        "transition-property: color, bg, border, opacity, transform;",
    ),
    ("duration-200", "transition-duration: 200ms;"),
    ("scale-105", "transform: scale(1.05);"),
];

#[cfg(test)]
mod tests {
    use super::*;
    use vimrs_core::BufferId;

    #[test]
    fn auto_close_tag_detects_opening_tags_and_skips_void_elements() {
        assert_eq!(
            detect_auto_close_tag("<div class=\"p-4\"", 16),
            Some(String::from("div"))
        );
        assert_eq!(
            detect_auto_close_tag("<Button", 7),
            Some(String::from("Button"))
        );
        assert_eq!(detect_auto_close_tag("<br", 3), None);
        assert_eq!(detect_auto_close_tag("<img src=\"a.png\"", 16), None);
        assert_eq!(detect_auto_close_tag("<div /", 6), None);
        assert_eq!(detect_auto_close_tag("</div", 5), None);
    }

    #[test]
    fn emmet_expands_html5_and_tailwind_div_shorthand() {
        let (start, tpl, dl, col) = try_emmet_expand("!", 1, LanguageId::Html).unwrap();
        assert_eq!(start, 0);
        assert!(tpl.contains("tailwindcss.com"));
        assert_eq!((dl, col), (9, 4));

        let (s2, div, dl2, col2) =
            try_emmet_expand("  div.flex.p-4", 14, LanguageId::Html).unwrap();
        assert_eq!(s2, 2);
        assert_eq!(div, "<div class=\"flex p-4\"></div>");
        assert_eq!((dl2, col2), (0, 24));
    }

    #[test]
    fn tailwind_autocomplete_returns_utilities_and_rgb_swatches() {
        let buf = Buffer::from_text(BufferId(1), "<div class=\"hover:bg-blue-5\">");
        let items = compute_web_completions(&buf, Position::new(0, 27), LanguageId::Html);
        assert!(items
            .iter()
            .any(|i| i.label == "hover:bg-blue-500" && i.color_swatch.is_some()));
    }

    #[test]
    fn css_and_html_autocomplete_suggest_properties_and_tags() {
        let css = Buffer::from_text(BufferId(1), ".card { disp");
        let props = compute_web_completions(&css, Position::new(0, 12), LanguageId::Css);
        assert!(props.iter().any(|i| i.label == "display"));

        let html = Buffer::from_text(BufferId(1), "<but");
        let tags = compute_web_completions(&html, Position::new(0, 4), LanguageId::Html);
        assert!(tags.iter().any(|i| i.label == "button"));
    }
}
