//! Parser for VS Code `.vsix` extension manifests (`package.json`) and Color Theme JSON/JSONC
//! files, mapping VS Code `colors` + `tokenColors` into Vimrs [`Theme`] palettes.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::theme::{Color, Theme};
use crate::ConfigError;

/// A color theme entry declared inside a VS Code extension's `package.json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstalledThemeEntry {
    /// Human-readable theme label (e.g. `"Tokyo Night"`, `"Catppuccin Mocha"`).
    pub label: String,
    /// VS Code `uiTheme` hint (`"vs"`, `"vs-dark"`, `"hc-black"`, `"hc-light"`).
    pub ui_theme: String,
    /// Absolute path to the theme JSON/JSONC file on disk.
    pub path: PathBuf,
}

/// Metadata for an installed VS Code-format extension directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstalledExtension {
    /// Canonical `publisher.name` identifier.
    pub id: String,
    /// Human-readable display name.
    pub display_name: String,
    /// Publisher namespace.
    pub publisher: String,
    /// Extension version string.
    pub version: String,
    /// Short description from `package.json`.
    pub description: String,
    /// Root folder on disk containing the unpacked extension.
    pub install_dir: PathBuf,
    /// Color themes contributed by this extension.
    pub themes: Vec<InstalledThemeEntry>,
    /// Whether the extension also defines a JS/Node entrypoint (`main` / `browser`).
    pub has_js_runtime: bool,
    /// Whether this entry was discovered in VS Code's own `~/.vscode/extensions` folder.
    pub from_vscode_dir: bool,
}

/// Scans `dir` for unpacked VS Code extensions (supporting both `<dir>/<id>/extension/package.json`
/// from `.vsix` archives and `<dir>/<id>/package.json` from `~/.vscode/extensions`).
#[must_use]
pub fn scan_extensions_dir(dir: &Path, from_vscode_dir: bool) -> Vec<InstalledExtension> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let root = entry.path();
        if !root.is_dir() {
            continue;
        }
        let pkg_root = if root.join("extension").join("package.json").is_file() {
            root.join("extension")
        } else if root.join("package.json").is_file() {
            root.clone()
        } else {
            continue;
        };
        if let Some(ext) = parse_extension_manifest(&root, &pkg_root, from_vscode_dir) {
            found.push(ext);
        }
    }
    found.sort_by(|a, b| {
        b.themes
            .is_empty()
            .cmp(&a.themes.is_empty())
            .reverse()
            .then_with(|| {
                a.display_name
                    .to_ascii_lowercase()
                    .cmp(&b.display_name.to_ascii_lowercase())
            })
    });
    found
}

fn parse_extension_manifest(
    install_dir: &Path,
    pkg_root: &Path,
    from_vscode_dir: bool,
) -> Option<InstalledExtension> {
    let raw = std::fs::read_to_string(pkg_root.join("package.json")).ok()?;
    let json: Value = serde_json::from_str(&raw).ok()?;

    let name = json.get("name").and_then(Value::as_str)?.trim();
    if name.is_empty() {
        return None;
    }
    let publisher = json
        .get("publisher")
        .and_then(Value::as_str)
        .unwrap_or("local")
        .trim();
    let id = format!("{publisher}.{name}");
    let raw_display = json
        .get("displayName")
        .and_then(Value::as_str)
        .unwrap_or(name)
        .trim();
    let display_name = if raw_display.starts_with('%') && raw_display.ends_with('%') {
        resolve_nls_key(pkg_root, raw_display).unwrap_or_else(|| name.to_owned())
    } else {
        raw_display.to_owned()
    };

    let version = json
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or("0.0.0")
        .to_owned();
    let raw_desc = json
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let description = if raw_desc.starts_with('%') && raw_desc.ends_with('%') {
        resolve_nls_key(pkg_root, raw_desc).unwrap_or_default()
    } else {
        raw_desc.to_owned()
    };

    let has_js_runtime = json.get("main").and_then(Value::as_str).is_some()
        || json.get("browser").and_then(Value::as_str).is_some();

    let mut themes = Vec::new();
    if let Some(theme_arr) = json
        .get("contributes")
        .and_then(|c| c.get("themes"))
        .and_then(Value::as_array)
    {
        for item in theme_arr {
            let Some(rel_path) = item.get("path").and_then(Value::as_str) else {
                continue;
            };
            let theme_path = pkg_root.join(rel_path);
            if !theme_path.is_file() {
                continue;
            }
            let label = item
                .get("label")
                .or_else(|| item.get("id"))
                .and_then(Value::as_str)
                .unwrap_or(&display_name)
                .trim()
                .to_owned();
            let ui_theme = item
                .get("uiTheme")
                .and_then(Value::as_str)
                .unwrap_or("vs-dark")
                .to_owned();
            themes.push(InstalledThemeEntry {
                label,
                ui_theme,
                path: theme_path,
            });
        }
    }

    Some(InstalledExtension {
        id,
        display_name,
        publisher: publisher.to_owned(),
        version,
        description,
        install_dir: install_dir.to_path_buf(),
        themes,
        has_js_runtime,
        from_vscode_dir,
    })
}

fn resolve_nls_key(pkg_root: &Path, wrapped_key: &str) -> Option<String> {
    let key = wrapped_key.trim_matches('%');
    let raw = std::fs::read_to_string(pkg_root.join("package.nls.json")).ok()?;
    let map: Value = serde_json::from_str(&raw).ok()?;
    map.get(key).and_then(Value::as_str).map(str::to_owned)
}

/// Loads a VS Code Color Theme JSON/JSONC file from `path` and converts it to a Vimrs [`Theme`].
///
/// # Errors
///
/// Returns [`ConfigError::Io`] or [`ConfigError::InvalidColor`] if the theme file cannot be read
/// or parsed as valid JSON/JSONC.
pub fn load_vscode_theme_file(
    path: &Path,
    label_override: Option<&str>,
    ui_theme_hint: Option<&str>,
) -> Result<Theme, ConfigError> {
    let mut colors = HashMap::new();
    let mut token_colors = Vec::new();
    let mut detected_type = ui_theme_hint.map(str::to_owned);
    let mut detected_name = label_override.map(str::to_owned);

    merge_vscode_theme_recursive(
        path,
        0,
        &mut colors,
        &mut token_colors,
        &mut detected_type,
        &mut detected_name,
    )?;

    let is_light = detected_type.as_deref().is_some_and(|t| {
        t.eq_ignore_ascii_case("light")
            || t.eq_ignore_ascii_case("vs")
            || t.eq_ignore_ascii_case("hc-light")
    });

    let mut theme = if is_light {
        Theme::macos_light()
    } else {
        Theme::macos_dark()
    };

    if let Some(name) = detected_name.filter(|s| !s.trim().is_empty()) {
        theme.name = name;
    } else if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
        theme.name = stem.to_owned();
    }

    // 1. Background first so alpha-blended colors (e.g. `#RRGGBBAA` selection/line highlight)
    //    composite cleanly onto the actual theme canvas.
    let bg = pick_color(&colors, &["editor.background"], theme.ui.background)
        .unwrap_or(theme.ui.background);
    theme.ui.background = bg;

    // Refine light/dark detection from actual background luminance if uiTheme wasn't explicit.
    let bg_is_light = theme.is_light();
    if bg_is_light != is_light {
        let name_keep = theme.name.clone();
        theme = if bg_is_light {
            Theme::macos_light()
        } else {
            Theme::macos_dark()
        };
        theme.name = name_keep;
        theme.ui.background = bg;
    }

    if let Some(c) = pick_color(&colors, &["editor.foreground", "foreground"], bg) {
        theme.ui.foreground = c;
        theme.syntax.plain = c;
        theme.syntax.variable = c;
    }
    if let Some(c) = pick_color(&colors, &["editor.lineHighlightBackground"], bg) {
        theme.ui.current_line_bg = c;
    }
    if let Some(c) = pick_color(&colors, &["editorGutter.background"], bg) {
        theme.ui.gutter_bg = c;
    } else {
        theme.ui.gutter_bg = bg;
    }
    if let Some(c) = pick_color(&colors, &["editorLineNumber.foreground"], bg) {
        theme.ui.gutter_fg = c;
    }
    if let Some(c) = pick_color(&colors, &["editorLineNumber.activeForeground"], bg) {
        theme.ui.gutter_active_fg = c;
    }
    if let Some(c) = pick_color(&colors, &["editorCursor.foreground", "focusBorder"], bg) {
        theme.ui.cursor_bg = c;
        theme.ui.cursor_fg = contrasting_rgb(c);
    }
    if let Some(c) = pick_color(
        &colors,
        &[
            "editor.selectionBackground",
            "editor.selectionHighlightBackground",
        ],
        bg,
    ) {
        theme.ui.selection_bg = c;
    }
    if let Some(c) = pick_color(
        &colors,
        &[
            "editor.findMatchBackground",
            "editor.findMatchHighlightBackground",
        ],
        bg,
    ) {
        theme.ui.search_match_bg = c;
        theme.ui.search_match_fg = contrasting_rgb(c);
    }
    if let Some(c) = pick_color(
        &colors,
        &[
            "titleBar.activeBackground",
            "sideBar.background",
            "statusBar.background",
            "activityBar.background",
        ],
        bg,
    ) {
        theme.ui.statusline_bg = c;
        theme.ui.cmdline_bg = c;
    }
    if let Some(c) = pick_color(
        &colors,
        &[
            "statusBar.foreground",
            "sideBar.foreground",
            "editor.foreground",
        ],
        theme.ui.statusline_bg,
    ) {
        theme.ui.statusline_fg = c;
        theme.ui.cmdline_fg = c;
    }
    if let Some(c) = pick_color(
        &colors,
        &[
            "panel.border",
            "sideBar.border",
            "editorGroup.border",
            "tab.border",
        ],
        bg,
    ) {
        theme.ui.split_border = c;
    }
    if let Some(c) = pick_color(
        &colors,
        &[
            "focusBorder",
            "button.background",
            "textLink.foreground",
            "editorCursor.foreground",
        ],
        bg,
    ) {
        theme.ui.split_border_active = c;
        theme.ui.statusline_mode_normal = c;
    }
    if let Some(c) = pick_color(&colors, &["errorForeground", "editorError.foreground"], bg) {
        theme.ui.error_fg = c;
        theme.ui.statusline_mode_replace = c;
    }

    // 2. Map VS Code TextMate `tokenColors` scopes into Vimrs `SyntaxPalette`.
    apply_token_colors(&token_colors, bg, &mut theme);

    Ok(theme)
}

/// Searches installed extensions in `dirs` for a VS Code theme whose label matches `query`
/// (exact or case-insensitive substring match) and loads it.
#[must_use]
pub fn find_installed_theme_by_name(dirs: &[PathBuf], query: &str) -> Option<Theme> {
    let needle = query.trim().to_ascii_lowercase();
    if needle.is_empty() {
        return None;
    }

    let mut partial_match: Option<InstalledThemeEntry> = None;
    for dir in dirs {
        for ext in scan_extensions_dir(dir, false) {
            for t in ext.themes {
                let lower = t.label.to_ascii_lowercase();
                if lower == needle {
                    return load_vscode_theme_file(&t.path, Some(&t.label), Some(&t.ui_theme)).ok();
                }
                if partial_match.is_none() && lower.contains(&needle) {
                    partial_match = Some(t);
                }
            }
        }
    }

    let entry = partial_match?;
    load_vscode_theme_file(&entry.path, Some(&entry.label), Some(&entry.ui_theme)).ok()
}

fn merge_vscode_theme_recursive(
    path: &Path,
    depth: usize,
    colors: &mut HashMap<String, String>,
    token_colors: &mut Vec<(Vec<String>, String)>,
    detected_type: &mut Option<String>,
    detected_name: &mut Option<String>,
) -> Result<(), ConfigError> {
    if depth > 4 {
        return Ok(());
    }
    let raw = std::fs::read_to_string(path)?;
    let cleaned = strip_jsonc(&raw);
    let json: Value = serde_json::from_str(&cleaned)
        .map_err(|err| ConfigError::InvalidColor(format!("invalid VS Code theme JSON: {err}")))?;

    // Process parent `"include"` first so child definitions override parent values.
    if let Some(inc) = json.get("include").and_then(Value::as_str) {
        if let Some(parent_dir) = path.parent() {
            let inc_path = parent_dir.join(inc);
            if inc_path.is_file() {
                let _ = merge_vscode_theme_recursive(
                    &inc_path,
                    depth + 1,
                    colors,
                    token_colors,
                    detected_type,
                    detected_name,
                );
            }
        }
    }

    if detected_type.is_none() {
        if let Some(ty) = json.get("type").and_then(Value::as_str) {
            *detected_type = Some(ty.to_owned());
        }
    }
    if detected_name.is_none() {
        if let Some(name) = json.get("name").and_then(Value::as_str) {
            *detected_name = Some(name.to_owned());
        }
    }

    if let Some(obj) = json.get("colors").and_then(Value::as_object) {
        for (k, v) in obj {
            if let Some(s) = v.as_str() {
                colors.insert(k.clone(), s.to_owned());
            }
        }
    }

    if let Some(arr) = json.get("tokenColors").and_then(Value::as_array) {
        for rule in arr {
            let Some(fg) = rule
                .get("settings")
                .and_then(|s| s.get("foreground"))
                .and_then(Value::as_str)
            else {
                continue;
            };
            let scopes = extract_scopes(rule.get("scope"));
            if !scopes.is_empty() {
                token_colors.push((scopes, fg.to_owned()));
            }
        }
    }

    Ok(())
}

fn extract_scopes(val: Option<&Value>) -> Vec<String> {
    match val {
        Some(Value::String(s)) => s
            .split(',')
            .map(|part| part.trim().to_ascii_lowercase())
            .filter(|part| !part.is_empty())
            .collect(),
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(Value::as_str)
            .flat_map(|s| s.split(','))
            .map(|part| part.trim().to_ascii_lowercase())
            .filter(|part| !part.is_empty())
            .collect(),
        _ => Vec::new(),
    }
}

fn apply_token_colors(rules: &[(Vec<String>, String)], bg: Color, theme: &mut Theme) {
    let assign = |prefixes: &[&str], target: &mut Color| {
        if let Some(hex) = find_scope_color(rules, prefixes) {
            if let Some(c) = parse_vscode_hex(&hex, bg) {
                *target = c;
            }
        }
    };

    assign(
        &["comment", "punctuation.definition.comment"],
        &mut theme.syntax.comment,
    );
    assign(
        &["keyword.control", "keyword", "storage.type", "storage"],
        &mut theme.syntax.keyword,
    );
    assign(
        &[
            "entity.name.function",
            "support.function",
            "meta.function-call",
        ],
        &mut theme.syntax.function,
    );
    assign(
        &[
            "entity.name.type",
            "support.type",
            "entity.name.class",
            "support.class",
        ],
        &mut theme.syntax.type_name,
    );
    assign(&["string.quoted", "string"], &mut theme.syntax.string);
    assign(&["constant.numeric"], &mut theme.syntax.number);
    assign(
        &["constant.language.boolean", "constant.language"],
        &mut theme.syntax.boolean,
    );
    assign(
        &[
            "constant.other",
            "constant.language",
            "variable.other.constant",
        ],
        &mut theme.syntax.constant,
    );
    assign(
        &["variable.parameter", "variable.other", "variable"],
        &mut theme.syntax.variable,
    );
    assign(&["keyword.operator"], &mut theme.syntax.operator);
    assign(&["punctuation"], &mut theme.syntax.punctuation);
    assign(
        &["entity.other.attribute-name", "meta.attribute"],
        &mut theme.syntax.attribute,
    );
    assign(
        &[
            "entity.name.function.macro",
            "support.macro",
            "entity.name.function",
        ],
        &mut theme.syntax.macro_name,
    );
    assign(
        &[
            "variable.other.property",
            "support.type.property-name",
            "meta.object-literal.key",
        ],
        &mut theme.syntax.property,
    );
    assign(&["constant.character.escape"], &mut theme.syntax.escape);
    assign(
        &["entity.name.label", "storage.modifier.lifetime"],
        &mut theme.syntax.label,
    );
    assign(
        &["markup.heading", "entity.name.section"],
        &mut theme.syntax.heading,
    );
    assign(&["markup.italic"], &mut theme.syntax.emphasis);
    assign(&["markup.bold"], &mut theme.syntax.strong);
    assign(
        &["markup.underline.link", "string.other.link"],
        &mut theme.syntax.link,
    );
    assign(
        &["markup.inline.raw", "markup.fenced_code"],
        &mut theme.syntax.code,
    );
}

fn find_scope_color(rules: &[(Vec<String>, String)], prefixes: &[&str]) -> Option<String> {
    for &wanted in prefixes {
        // Exact match first, then prefix match.
        for (scopes, hex) in rules {
            if scopes.iter().any(|s| s == wanted) {
                return Some(hex.clone());
            }
        }
        for (scopes, hex) in rules {
            if scopes
                .iter()
                .any(|s| s.starts_with(wanted) || wanted.starts_with(s.as_str()))
            {
                return Some(hex.clone());
            }
        }
    }
    None
}

fn pick_color(map: &HashMap<String, String>, keys: &[&str], bg: Color) -> Option<Color> {
    for &key in keys {
        if let Some(raw) = map.get(key) {
            if let Some(c) = parse_vscode_hex(raw, bg) {
                return Some(c);
            }
        }
    }
    None
}

/// Parses `#RGB`, `#RRGGBB`, or `#RRGGBBAA` (alpha-composited over `bg`).
#[must_use]
pub fn parse_vscode_hex(raw: &str, bg: Color) -> Option<Color> {
    let hex = raw.trim().strip_prefix('#').unwrap_or(raw.trim());
    match hex.len() {
        3 => {
            let b = hex.as_bytes();
            let r = nibble(b[0])? * 17;
            let g = nibble(b[1])? * 17;
            let bl = nibble(b[2])? * 17;
            Some(Color::rgb(r, g, bl))
        }
        6 => Color::from_hex(hex).ok(),
        8 => {
            let fg = Color::from_hex(&hex[..6]).ok()?;
            let a_hi = nibble(hex.as_bytes()[6])?;
            let a_lo = nibble(hex.as_bytes()[7])?;
            let alpha = f32::from((a_hi << 4) | a_lo) / 255.0;
            Some(blend(fg, bg, alpha))
        }
        _ => None,
    }
}

const fn nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn blend(fg: Color, bg: Color, alpha: f32) -> Color {
    let a = alpha.clamp(0.0, 1.0);
    let inv = 1.0 - a;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let r = (f32::from(fg.r) * a + f32::from(bg.r) * inv).round() as u8;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let g = (f32::from(fg.g) * a + f32::from(bg.g) * inv).round() as u8;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let b = (f32::from(fg.b) * a + f32::from(bg.b) * inv).round() as u8;
    Color::rgb(r, g, b)
}

fn contrasting_rgb(bg: Color) -> Color {
    let lum = 0.299 * f32::from(bg.r) + 0.587 * f32::from(bg.g) + 0.114 * f32::from(bg.b);
    if lum >= 140.0 {
        Color::rgb(0x1C, 0x1C, 0x1E)
    } else {
        Color::rgb(0xFF, 0xFF, 0xFF)
    }
}

/// Strips JSONC comments (`// ...`, `/* ... */`) and trailing commas before `}` or `]`
/// while preserving string literals intact.
#[must_use]
pub fn strip_jsonc(input: &str) -> String {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut no_comments = Vec::with_capacity(len);
    let mut i = 0;
    let mut in_string = false;
    let mut escaped = false;

    while i < len {
        let b = bytes[i];
        if in_string {
            no_comments.push(b);
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }

        if b == b'"' {
            in_string = true;
            no_comments.push(b);
            i += 1;
        } else if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
        } else if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(len);
        } else {
            no_comments.push(b);
            i += 1;
        }
    }

    // Remove trailing commas before `}` or `]` outside strings.
    let mut out = Vec::with_capacity(no_comments.len());
    let n = no_comments.len();
    let mut j = 0;
    in_string = false;
    escaped = false;
    while j < n {
        let b = no_comments[j];
        if in_string {
            out.push(b);
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            j += 1;
            continue;
        }
        if b == b'"' {
            in_string = true;
            out.push(b);
            j += 1;
            continue;
        }
        if b == b',' {
            let mut k = j + 1;
            while k < n && no_comments[k].is_ascii_whitespace() {
                k += 1;
            }
            if k < n && (no_comments[k] == b'}' || no_comments[k] == b']') {
                j += 1;
                continue;
            }
        }
        out.push(b);
        j += 1;
    }

    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_jsonc_handles_comments_urls_and_trailing_commas() {
        let src = r#"{
            // line comment
            "url": "https://open-vsx.org/test",
            /* block comment */
            "arr": [1, 2,],
        }"#;
        let cleaned = strip_jsonc(src);
        let parsed: Value = serde_json::from_str(&cleaned).expect("valid JSON");
        assert_eq!(parsed["url"], "https://open-vsx.org/test");
        assert_eq!(parsed["arr"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn parse_vscode_hex_supports_3_6_and_8_digit_alpha_blending() {
        let bg = Color::rgb(0x00, 0x00, 0x00);
        assert_eq!(
            parse_vscode_hex("#fff", bg),
            Some(Color::rgb(255, 255, 255))
        );
        assert_eq!(
            parse_vscode_hex("#1a1b26", bg),
            Some(Color::rgb(0x1A, 0x1B, 0x26))
        );
        assert_eq!(
            parse_vscode_hex("#ffffff80", bg),
            Some(Color::rgb(128, 128, 128))
        );
    }

    #[test]
    fn load_vscode_theme_file_maps_colors_and_token_scopes() {
        let dir = std::env::temp_dir().join(format!("vimrs-vscode-theme-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let file = dir.join("tokyo.json");
        let sample = r##"{
            // Tokyo Night style sample
            "name": "Tokyo Night Sample",
            "type": "dark",
            "colors": {
                "editor.background": "#1a1b26",
                "editor.foreground": "#c0caf5",
                "editor.selectionBackground": "#33467C80",
                "focusBorder": "#7aa2f7",
            },
            "tokenColors": [
                { "scope": "comment", "settings": { "foreground": "#565f89" } },
                { "scope": ["keyword", "storage"], "settings": { "foreground": "#bb9af7" } },
                { "scope": "string", "settings": { "foreground": "#9ece6a" } },
            ]
        }"##;
        std::fs::write(&file, sample).unwrap();

        let theme = load_vscode_theme_file(&file, None, None).unwrap();
        assert_eq!(theme.name, "Tokyo Night Sample");
        assert_eq!(theme.ui.background, Color::rgb(0x1A, 0x1B, 0x26));
        assert_eq!(theme.ui.foreground, Color::rgb(0xC0, 0xCA, 0xF5));
        assert_eq!(theme.syntax.comment, Color::rgb(0x56, 0x5F, 0x89));
        assert_eq!(theme.syntax.keyword, Color::rgb(0xBB, 0x9A, 0xF7));
        assert_eq!(theme.syntax.string, Color::rgb(0x9E, 0xCE, 0x6A));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
