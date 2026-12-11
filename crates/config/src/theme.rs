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
        let _ = hex;
        todo!("Phase 1 (SYNTAX+CONFIG): implement Color::from_hex")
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
                function: Color::rgb(0xB8, 0xBB, 0x26),
                type_name: Color::rgb(0xFA, 0xBD, 0x2F),
                string: Color::rgb(0xB8, 0xBB, 0x26),
                number: Color::rgb(0xD3, 0x86, 0x9B),
                boolean: Color::rgb(0xD3, 0x86, 0x9B),
                constant: Color::rgb(0xD3, 0x86, 0x9B),
                variable: Color::rgb(0xEB, 0xDB, 0xB2),
                operator: Color::rgb(0xFE, 0x80, 0x19),
                punctuation: Color::rgb(0xA8, 0x99, 0x84),
                attribute: Color::rgb(0x8E, 0xC0, 0x7C),
                macro_name: Color::rgb(0x8E, 0xC0, 0x7C),
                property: Color::rgb(0x83, 0xA5, 0x98),
                escape: Color::rgb(0xFE, 0x80, 0x19),
                label: Color::rgb(0xFE, 0x80, 0x19),
                heading: Color::rgb(0xB8, 0xBB, 0x26),
                emphasis: Color::rgb(0xD3, 0x86, 0x9B),
                strong: Color::rgb(0xFE, 0x80, 0x19),
                link: Color::rgb(0x83, 0xA5, 0x98),
                code: Color::rgb(0x8E, 0xC0, 0x7C),
            },
        }
    }

    /// Parses a [`Theme`] from a TOML string (merging omitted fields with [`Theme::classic_dark`]).
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::Toml`] if the TOML is invalid or contains malformed colors.
    pub fn from_toml(toml_str: &str) -> Result<Self, ConfigError> {
        let _ = toml_str;
        todo!("Phase 1 (SYNTAX+CONFIG): implement Theme::from_toml")
    }
}
