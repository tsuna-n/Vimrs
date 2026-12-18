//! Toolkit-agnostic RGB color values and Vimrs UI/syntax theme palettes.

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::ConfigError;

/// Toolkit-agnostic 24-bit RGB color serializable as `"#RRGGBB"` in TOML.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Color {
    /// Red channel (`0..=255`).
    pub r: u8,
    /// Green channel (`0..=255`).
    pub g: u8,
    /// Blue channel (`0..=255`).
    pub b: u8,
}

impl Color {
    /// Creates a new [`Color`] from RGB channels.
    #[must_use]
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    /// Parses a `#RRGGBB` (or `RRGGBB`) hex string into a [`Color`].
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::InvalidColor`] if `hex` is not a valid 6-digit hex color.
    pub fn from_hex(hex: &str) -> Result<Self, ConfigError> {
        let digits = hex.strip_prefix('#').unwrap_or(hex);
        let [r1, r2, g1, g2, b1, b2] = digits.as_bytes() else {
            return Err(ConfigError::InvalidColor(hex.to_owned()));
        };
        let (Some(r), Some(g), Some(b)) =
            (hex_pair(*r1, *r2), hex_pair(*g1, *g2), hex_pair(*b1, *b2))
        else {
            return Err(ConfigError::InvalidColor(hex.to_owned()));
        };
        Ok(Self::rgb(r, g, b))
    }

    /// Formats this color as an uppercase `#RRGGBB` string.
    #[must_use]
    pub fn to_hex(self) -> String {
        format!("#{:02X}{:02X}{:02X}", self.r, self.g, self.b)
    }
}

impl Serialize for Color {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for Color {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::from_hex(&s).map_err(serde::de::Error::custom)
    }
}

/// Colors for editor chrome (background, gutter, cursor, selection, statusline, splits).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiPalette {
    /// Primary editor canvas background.
    pub background: Color,
    /// Default text foreground.
    pub foreground: Color,
    /// Subtle highlight on the active cursor line.
    pub current_line_bg: Color,
    /// Line-number gutter background.
    pub gutter_bg: Color,
    /// Inactive line-number foreground.
    pub gutter_fg: Color,
    /// Active cursor line-number foreground.
    pub gutter_active_fg: Color,
    /// Cursor fill color.
    pub cursor_bg: Color,
    /// Text color drawn beneath a block cursor.
    pub cursor_fg: Color,
    /// Visual selection highlight background.
    pub selection_bg: Color,
    /// Search match highlight background.
    pub search_match_bg: Color,
    /// Search match highlight foreground.
    pub search_match_fg: Color,
    /// Statusline background.
    pub statusline_bg: Color,
    /// Statusline default foreground.
    pub statusline_fg: Color,
    /// Statusline badge color in Normal mode.
    pub statusline_mode_normal: Color,
    /// Statusline badge color in Insert mode.
    pub statusline_mode_insert: Color,
    /// Statusline badge color in Visual modes.
    pub statusline_mode_visual: Color,
    /// Statusline badge color in Command-line / Search modes.
    pub statusline_mode_command: Color,
    /// Statusline badge color in Replace mode.
    pub statusline_mode_replace: Color,
    /// Bottom command-line background.
    pub cmdline_bg: Color,
    /// Bottom command-line foreground.
    pub cmdline_fg: Color,
    /// Error message foreground in the command line.
    pub error_fg: Color,
    /// Divider border color between split windows.
    pub split_border: Color,
    /// Active split border / accent color.
    pub split_border_active: Color,
}

impl Default for UiPalette {
    fn default() -> Self {
        Theme::classic_dark().ui
    }
}

/// Colors for semantic syntax highlighting groups.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SyntaxPalette {
    /// Plain / unstyled tokens.
    pub plain: Color,
    /// Comments.
    pub comment: Color,
    /// Keywords.
    pub keyword: Color,
    /// Function and method names.
    pub function: Color,
    /// Types, traits, structs, enums.
    pub type_name: Color,
    /// String and char literals.
    pub string: Color,
    /// Numeric literals.
    pub number: Color,
    /// Boolean literals.
    pub boolean: Color,
    /// Constants and enum variants.
    pub constant: Color,
    /// Variables and parameters.
    pub variable: Color,
    /// Operators.
    pub operator: Color,
    /// Punctuation and delimiters.
    pub punctuation: Color,
    /// Attributes / annotations.
    pub attribute: Color,
    /// Macro names.
    pub macro_name: Color,
    /// Fields / keys / properties.
    pub property: Color,
    /// String escape sequences.
    pub escape: Color,
    /// Lifetimes / loop labels.
    pub label: Color,
    /// Markdown headings.
    pub heading: Color,
    /// Markdown italic emphasis.
    pub emphasis: Color,
    /// Markdown bold emphasis.
    pub strong: Color,
    /// Markdown links.
    pub link: Color,
    /// Markdown inline/fenced code.
    pub code: Color,
}

impl Default for SyntaxPalette {
    fn default() -> Self {
        Theme::classic_dark().syntax
    }
}

/// Complete Vimrs color theme containing UI chrome and syntax palettes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Theme {
    /// Human-readable theme identifier.
    pub name: String,
    /// Editor chrome palette.
    pub ui: UiPalette,
    /// Syntax highlight palette.
    pub syntax: SyntaxPalette,
}

impl Default for Theme {
    fn default() -> Self {
        Self::classic_dark()
    }
}

impl Theme {
    /// Returns the built-in default classic dark Vim-inspired theme.
    #[must_use]
    pub fn classic_dark() -> Self {
        Self {
            name: String::from("classic-dark"),
            ui: UiPalette {
                background: Color::rgb(0x1D, 0x20, 0x21),
                foreground: Color::rgb(0xEB, 0xDB, 0xB2),
                current_line_bg: Color::rgb(0x28, 0x28, 0x28),
                gutter_bg: Color::rgb(0x1D, 0x20, 0x21),
                gutter_fg: Color::rgb(0x7C, 0x6F, 0x64),
                gutter_active_fg: Color::rgb(0xFA, 0xBD, 0x2F),
                cursor_bg: Color::rgb(0xEB, 0xDB, 0xB2),
                cursor_fg: Color::rgb(0x1D, 0x20, 0x21),
                selection_bg: Color::rgb(0x50, 0x49, 0x45),
                search_match_bg: Color::rgb(0xFA, 0xBD, 0x2F),
                search_match_fg: Color::rgb(0x1D, 0x20, 0x21),
                statusline_bg: Color::rgb(0x3C, 0x38, 0x36),
                statusline_fg: Color::rgb(0xEB, 0xDB, 0xB2),
                statusline_mode_normal: Color::rgb(0x83, 0xA5, 0x98),
                statusline_mode_insert: Color::rgb(0xB8, 0xBB, 0x26),
                statusline_mode_visual: Color::rgb(0xFE, 0x80, 0x19),
                statusline_mode_command: Color::rgb(0xD3, 0x86, 0x9B),
                statusline_mode_replace: Color::rgb(0xFB, 0x49, 0x34),
                cmdline_bg: Color::rgb(0x1D, 0x20, 0x21),
                cmdline_fg: Color::rgb(0xEB, 0xDB, 0xB2),
                error_fg: Color::rgb(0xFB, 0x49, 0x34),
                split_border: Color::rgb(0x3C, 0x38, 0x36),
                split_border_active: Color::rgb(0x83, 0xA5, 0x98),
            },
            syntax: SyntaxPalette {
                plain: Color::rgb(0xEB, 0xDB, 0xB2),
                comment: Color::rgb(0x92, 0x83, 0x74),
                keyword: Color::rgb(0xFB, 0x49, 0x34),
                function: Color::rgb(0x8E, 0xC0, 0x7C),
                type_name: Color::rgb(0xFA, 0xBD, 0x2F),
                string: Color::rgb(0xB8, 0xBB, 0x26),
                number: Color::rgb(0xD3, 0x86, 0x9B),
                boolean: Color::rgb(0xD3, 0x86, 0x9B),
                constant: Color::rgb(0xD3, 0x86, 0x9B),
                variable: Color::rgb(0xEB, 0xDB, 0xB2),
                operator: Color::rgb(0xFE, 0x80, 0x19),
                punctuation: Color::rgb(0xA8, 0x99, 0x84),
                attribute: Color::rgb(0xFE, 0x80, 0x19),
                macro_name: Color::rgb(0x8E, 0xC0, 0x7C),
                property: Color::rgb(0x83, 0xA5, 0x98),
                escape: Color::rgb(0xFE, 0x80, 0x19),
                label: Color::rgb(0xFE, 0x80, 0x19),
                heading: Color::rgb(0xFA, 0xBD, 0x2F),
                emphasis: Color::rgb(0xD3, 0x86, 0x9B),
                strong: Color::rgb(0xFE, 0x80, 0x19),
                link: Color::rgb(0x83, 0xA5, 0x98),
                code: Color::rgb(0x8E, 0xC0, 0x7C),
            },
        }
    }

    /// Returns the built-in modern Vimrs Obsidian Slate Dark theme (`"vimrs-dark"`).
    #[must_use]
    pub fn vimrs_dark() -> Self {
        Self {
            name: String::from("vimrs-dark"),
            ui: UiPalette {
                background: Color::rgb(0x0F, 0x14, 0x1C),
                foreground: Color::rgb(0xE8, 0xEE, 0xF7),
                current_line_bg: Color::rgb(0x18, 0x20, 0x2E),
                gutter_bg: Color::rgb(0x0F, 0x14, 0x1C),
                gutter_fg: Color::rgb(0x52, 0x60, 0x77),
                gutter_active_fg: Color::rgb(0xE8, 0xEE, 0xF7),
                cursor_bg: Color::rgb(0x38, 0xBD, 0xF8),
                cursor_fg: Color::rgb(0x0B, 0x11, 0x1B),
                selection_bg: Color::rgb(0x1E, 0x3A, 0x5F),
                search_match_bg: Color::rgb(0xF5, 0x9E, 0x0B),
                search_match_fg: Color::rgb(0x0F, 0x14, 0x1C),
                statusline_bg: Color::rgb(0x15, 0x1C, 0x27),
                statusline_fg: Color::rgb(0xCB, 0xD5, 0xE1),
                statusline_mode_normal: Color::rgb(0x38, 0xBD, 0xF8),
                statusline_mode_insert: Color::rgb(0x22, 0xC5, 0x5E),
                statusline_mode_visual: Color::rgb(0xA7, 0x8B, 0xFA),
                statusline_mode_command: Color::rgb(0xF5, 0x9E, 0x0B),
                statusline_mode_replace: Color::rgb(0xF4, 0x3F, 0x5E),
                cmdline_bg: Color::rgb(0x15, 0x1C, 0x27),
                cmdline_fg: Color::rgb(0xE8, 0xEE, 0xF7),
                error_fg: Color::rgb(0xFB, 0x71, 0x85),
                split_border: Color::rgb(0x25, 0x30, 0x44),
                split_border_active: Color::rgb(0x38, 0xBD, 0xF8),
            },
            syntax: SyntaxPalette {
                plain: Color::rgb(0xE8, 0xEE, 0xF7),
                comment: Color::rgb(0x64, 0x74, 0x8B),
                keyword: Color::rgb(0xC0, 0x84, 0xFC),
                function: Color::rgb(0x38, 0xBD, 0xF8),
                type_name: Color::rgb(0x67, 0xE8, 0xF9),
                string: Color::rgb(0x4A, 0xDE, 0x80),
                number: Color::rgb(0xFB, 0xBF, 0x24),
                boolean: Color::rgb(0xF4, 0x72, 0xB6),
                constant: Color::rgb(0xFB, 0x92, 0x3C),
                variable: Color::rgb(0xE8, 0xEE, 0xF7),
                operator: Color::rgb(0x93, 0xC5, 0xFD),
                punctuation: Color::rgb(0x94, 0xA3, 0xB8),
                attribute: Color::rgb(0xFB, 0xBF, 0x24),
                macro_name: Color::rgb(0x2D, 0xD4, 0xBF),
                property: Color::rgb(0x7D, 0xD3, 0xFC),
                escape: Color::rgb(0xFB, 0x92, 0x3C),
                label: Color::rgb(0xFB, 0x71, 0x85),
                heading: Color::rgb(0x38, 0xBD, 0xF8),
                emphasis: Color::rgb(0xC0, 0x84, 0xFC),
                strong: Color::rgb(0xFB, 0xBF, 0x24),
                link: Color::rgb(0x2D, 0xD4, 0xBF),
                code: Color::rgb(0x4A, 0xDE, 0x80),
            },
        }
    }

    /// Returns the built-in modern Vimrs Crisp Paper Light theme (`"vimrs-light"`).
    #[must_use]
    pub fn vimrs_light() -> Self {
        Self {
            name: String::from("vimrs-light"),
            ui: UiPalette {
                background: Color::rgb(0xFA, 0xFB, 0xFD),
                foreground: Color::rgb(0x0F, 0x17, 0x2A),
                current_line_bg: Color::rgb(0xEE, 0xF3, 0xF9),
                gutter_bg: Color::rgb(0xFA, 0xFB, 0xFD),
                gutter_fg: Color::rgb(0x94, 0xA3, 0xB8),
                gutter_active_fg: Color::rgb(0x0F, 0x17, 0x2A),
                cursor_bg: Color::rgb(0x02, 0x84, 0xC7),
                cursor_fg: Color::rgb(0xFF, 0xFF, 0xFF),
                selection_bg: Color::rgb(0xBF, 0xDB, 0xFE),
                search_match_bg: Color::rgb(0xFD, 0xE0, 0x47),
                search_match_fg: Color::rgb(0x0F, 0x17, 0x2A),
                statusline_bg: Color::rgb(0xF1, 0xF5, 0xF9),
                statusline_fg: Color::rgb(0x33, 0x41, 0x55),
                statusline_mode_normal: Color::rgb(0x02, 0x84, 0xC7),
                statusline_mode_insert: Color::rgb(0x16, 0xA3, 0x4A),
                statusline_mode_visual: Color::rgb(0x7C, 0x3A, 0xED),
                statusline_mode_command: Color::rgb(0xD9, 0x77, 0x06),
                statusline_mode_replace: Color::rgb(0xE1, 0x1D, 0x48),
                cmdline_bg: Color::rgb(0xF1, 0xF5, 0xF9),
                cmdline_fg: Color::rgb(0x0F, 0x17, 0x2A),
                error_fg: Color::rgb(0xDC, 0x26, 0x26),
                split_border: Color::rgb(0xD8, 0xE0, 0xEC),
                split_border_active: Color::rgb(0x02, 0x84, 0xC7),
            },
            syntax: SyntaxPalette {
                plain: Color::rgb(0x0F, 0x17, 0x2A),
                comment: Color::rgb(0x64, 0x74, 0x8B),
                keyword: Color::rgb(0x7C, 0x3A, 0xED),
                function: Color::rgb(0x03, 0x69, 0xA1),
                type_name: Color::rgb(0x0F, 0x76, 0x6E),
                string: Color::rgb(0x15, 0x80, 0x3D),
                number: Color::rgb(0xB4, 0x53, 0x09),
                boolean: Color::rgb(0xBE, 0x18, 0x5D),
                constant: Color::rgb(0xC2, 0x41, 0x0C),
                variable: Color::rgb(0x0F, 0x17, 0x2A),
                operator: Color::rgb(0x33, 0x41, 0x55),
                punctuation: Color::rgb(0x47, 0x55, 0x69),
                attribute: Color::rgb(0xB4, 0x53, 0x09),
                macro_name: Color::rgb(0x0F, 0x76, 0x6E),
                property: Color::rgb(0x03, 0x69, 0xA1),
                escape: Color::rgb(0xC2, 0x41, 0x0C),
                label: Color::rgb(0xBE, 0x12, 0x3C),
                heading: Color::rgb(0x03, 0x69, 0xA1),
                emphasis: Color::rgb(0x7C, 0x3A, 0xED),
                strong: Color::rgb(0xB4, 0x53, 0x09),
                link: Color::rgb(0x02, 0x84, 0xC7),
                code: Color::rgb(0x15, 0x80, 0x3D),
            },
        }
    }

    /// Legacy compatibility alias returning the Vimrs Obsidian Slate Dark palette with name `"macos-dark"`.
    #[must_use]
    pub fn macos_dark() -> Self {
        let mut theme = Self::vimrs_dark();
        theme.name = String::from("macos-dark");
        theme
    }

    /// Legacy compatibility alias returning the Vimrs Crisp Paper Light palette with name `"macos-light"`.
    #[must_use]
    pub fn macos_light() -> Self {
        let mut theme = Self::vimrs_light();
        theme.name = String::from("macos-light");
        theme
    }

    /// Resolves a built-in theme preset by name (`"vimrs-dark"`, `"vimrs-light"`, `"classic-dark"`,
    /// or legacy `"macos-dark"` / `"macos-light"` aliases).
    #[must_use]
    pub fn by_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "vimrs-dark" | "obsidian" | "slate-dark" => Some(Self::vimrs_dark()),
            "vimrs-light" | "paper" | "slate-light" => Some(Self::vimrs_light()),
            "macos-dark" | "macos" | "dark" => Some(Self::macos_dark()),
            "macos-light" | "light" => Some(Self::macos_light()),
            "classic-dark" | "classic" | "gruvbox" => Some(Self::classic_dark()),
            _ => None,
        }
    }

    /// Returns `true` if this theme uses a light background surface.
    #[must_use]
    pub fn is_light(&self) -> bool {
        let bg = self.ui.background;
        let lum = 0.299 * f32::from(bg.r) + 0.587 * f32::from(bg.g) + 0.114 * f32::from(bg.b);
        lum >= 128.0
    }

    /// Parses a [`Theme`] from a TOML string (merging omitted fields with [`Theme::classic_dark`]).
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::Toml`] if the TOML is invalid or contains malformed colors.
    pub fn from_toml(toml_str: &str) -> Result<Self, ConfigError> {
        Ok(toml::from_str(toml_str)?)
    }
}

const fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

const fn hex_pair(hi: u8, lo: u8) -> Option<u8> {
    let Some(h) = hex_nibble(hi) else {
        return None;
    };
    let Some(l) = hex_nibble(lo) else {
        return None;
    };
    Some((h << 4) | l)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_from_hex_parses_valid_formats() {
        assert_eq!(
            Color::from_hex("#1D2021").unwrap(),
            Color::rgb(0x1D, 0x20, 0x21)
        );
        assert_eq!(
            Color::from_hex("#1d2021").unwrap(),
            Color::rgb(0x1D, 0x20, 0x21)
        );
        assert_eq!(
            Color::from_hex("abcdef").unwrap(),
            Color::rgb(0xAB, 0xCD, 0xEF)
        );
        assert_eq!(
            Color::from_hex("00FF7a").unwrap(),
            Color::rgb(0x00, 0xFF, 0x7A)
        );
        assert_eq!(Color::from_hex("#000000").unwrap(), Color::rgb(0, 0, 0));
        assert_eq!(
            Color::from_hex("#FFFFFF").unwrap(),
            Color::rgb(255, 255, 255)
        );
    }

    #[test]
    fn color_from_hex_rejects_invalid_inputs() {
        for bad in [
            "",
            "#",
            "#123",
            "123",
            "#12345",
            "#1234567",
            "##112233",
            "#GGGGGG",
            "#12345z",
            "#+12345",
            "#-12345",
            "#12 345",
            " #112233",
            "#112233 ",
            "#กขคงจฉ",
        ] {
            let err = Color::from_hex(bad).unwrap_err();
            assert!(
                matches!(err, ConfigError::InvalidColor(ref s) if s == bad),
                "expected InvalidColor for {bad:?}, got {err:?}"
            );
        }
    }

    #[test]
    fn color_hex_round_trip() {
        let color = Color::rgb(0x0A, 0xB4, 0xFF);
        let hex = color.to_hex();
        assert_eq!(hex, "#0AB4FF");
        assert_eq!(Color::from_hex(&hex).unwrap(), color);
    }

    #[test]
    fn theme_from_toml_empty_returns_classic_dark() {
        let theme = Theme::from_toml("").unwrap();
        assert_eq!(theme, Theme::classic_dark());
    }

    #[test]
    fn theme_from_toml_merges_partial_overrides() {
        let toml = r##"
name = "midnight-custom"

[ui]
background = "#0D1117"
cursor_bg = "FFCC00"

[syntax]
keyword = "#ff5555"
string = "#50fa7b"
"##;
        let theme = Theme::from_toml(toml).unwrap();
        let base = Theme::classic_dark();

        assert_eq!(theme.name, "midnight-custom");
        assert_eq!(theme.ui.background, Color::rgb(0x0D, 0x11, 0x17));
        assert_eq!(theme.ui.cursor_bg, Color::rgb(0xFF, 0xCC, 0x00));
        assert_eq!(theme.ui.foreground, base.ui.foreground);
        assert_eq!(theme.ui.statusline_bg, base.ui.statusline_bg);

        assert_eq!(theme.syntax.keyword, Color::rgb(0xFF, 0x55, 0x55));
        assert_eq!(theme.syntax.string, Color::rgb(0x50, 0xFA, 0x7B));
        assert_eq!(theme.syntax.comment, base.syntax.comment);
        assert_eq!(theme.syntax.function, base.syntax.function);
    }

    #[test]
    fn theme_from_toml_round_trips_full_theme() {
        let original = Theme::classic_dark();
        let serialized = toml::to_string(&original).unwrap();
        let parsed = Theme::from_toml(&serialized).unwrap();
        assert_eq!(parsed, original);
    }

    #[test]
    fn theme_from_toml_rejects_malformed_color() {
        let bad = r##"
[ui]
background = "#ZZZZZZ"
"##;
        let err = Theme::from_toml(bad).unwrap_err();
        assert!(matches!(err, ConfigError::Toml(_)));
    }

    #[test]
    fn classic_dark_has_distinct_high_contrast_colors() {
        let theme = Theme::classic_dark();
        assert_eq!(theme.name, "classic-dark");
        assert_ne!(theme.ui.background, theme.ui.foreground);
        assert_ne!(theme.ui.cursor_bg, theme.ui.cursor_fg);
        assert_ne!(theme.ui.search_match_bg, theme.ui.search_match_fg);
        assert_ne!(theme.syntax.keyword, theme.syntax.string);
        assert_ne!(theme.syntax.function, theme.syntax.string);
        assert_ne!(theme.syntax.comment, theme.ui.background);
    }

    #[test]
    fn macos_presets_resolve_and_report_luminance_correctly() {
        let dark = Theme::macos_dark();
        let light = Theme::macos_light();

        assert_eq!(dark.name, "macos-dark");
        assert!(!dark.is_light());
        assert_eq!(light.name, "macos-light");
        assert!(light.is_light());

        assert_eq!(Theme::by_name("macos-dark"), Some(dark.clone()));
        assert_eq!(Theme::by_name("macos-light"), Some(light.clone()));
        assert_eq!(Theme::by_name("classic-dark"), Some(Theme::classic_dark()));
        assert_eq!(Theme::by_name("unknown-theme"), None);
    }
}
