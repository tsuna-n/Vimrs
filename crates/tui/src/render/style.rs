//! Theme color conversion, WCAG contrast helpers, and semantic highlight styling for `ratatui`.

use ratatui::style::{Color as RColor, Modifier, Style};
use vimrs::config::{Color, Theme};
use vimrs::modal::Mode;
use vimrs::syntax::HighlightGroup;
use vimrs::Editor;

/// Converts a toolkit-agnostic Vimrs [`Color`] into a 24-bit [`ratatui::style::Color::Rgb`].
#[must_use]
pub(super) const fn to_color(color: Color) -> RColor {
    RColor::Rgb(color.r, color.g, color.b)
}

/// Linearly blends two opaque RGB colors by `t` in `0.0..=1.0`.
#[must_use]
pub(super) fn blend_rgb(a: Color, b: Color, t: f32) -> Color {
    let t = t.clamp(0.0, 1.0);
    let inv = 1.0 - t;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let r = (f32::from(a.r) * inv + f32::from(b.r) * t).round() as u8;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let g = (f32::from(a.g) * inv + f32::from(b.g) * t).round() as u8;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let bl = (f32::from(a.b) * inv + f32::from(b.b) * t).round() as u8;
    Color::rgb(r, g, bl)
}

fn srgb_to_linear(channel: u8) -> f32 {
    let c = f32::from(channel) / 255.0;
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

fn relative_luminance(c: Color) -> f32 {
    0.2126 * srgb_to_linear(c.r) + 0.7152 * srgb_to_linear(c.g) + 0.0722 * srgb_to_linear(c.b)
}

/// Computes the WCAG 2.1 contrast ratio (`1.0..=21.0`) between two opaque sRGB [`Color`]s.
#[must_use]
pub(super) fn wcag_contrast_ratio(fg: Color, bg: Color) -> f32 {
    let l1 = relative_luminance(fg);
    let l2 = relative_luminance(bg);
    let (hi, lo) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
    (hi + 0.05) / (lo + 0.05)
}

/// Returns the theme badge background color for the given modal [`Mode`].
#[must_use]
pub(super) const fn mode_badge_color(mode: Mode, theme: &Theme) -> Color {
    match mode {
        Mode::Normal | Mode::OperatorPending(_) => theme.ui.statusline_mode_normal,
        Mode::Insert => theme.ui.statusline_mode_insert,
        Mode::Visual(_) => theme.ui.statusline_mode_visual,
        Mode::CommandLine(_) => theme.ui.statusline_mode_command,
        Mode::Replace => theme.ui.statusline_mode_replace,
    }
}

/// Picks a high-contrast dark or light foreground color for text rendered over `bg`.
#[must_use]
pub(super) fn contrasting_fg(bg: Color) -> RColor {
    let dark = Color::rgb(0x1C, 0x1C, 0x1E);
    let light = Color::rgb(0xFF, 0xFF, 0xFF);
    if wcag_contrast_ratio(dark, bg) >= wcag_contrast_ratio(light, bg) {
        to_color(dark)
    } else {
        to_color(light)
    }
}

/// Ensures muted metadata text meets WCAG AA (`>= 4.5:1`) contrast over `bg`.
#[must_use]
pub(super) fn readable_muted(muted: Color, bg: Color, is_light: bool) -> RColor {
    let target = if is_light {
        Color::rgb(0x1C, 0x1C, 0x1E)
    } else {
        Color::rgb(0xD8, 0xDC, 0xE6)
    };
    for step in 0..=24_u8 {
        let candidate = blend_rgb(muted, target, f32::from(step) / 24.0);
        if wcag_contrast_ratio(candidate, bg) >= 4.5 {
            return to_color(candidate);
        }
    }
    to_color(target)
}

/// Ensures accent foreground text meets WCAG AA (`>= 4.5:1`) contrast over `bg`.
#[must_use]
pub(super) fn readable_accent(accent: Color, bg: Color, is_light: bool) -> RColor {
    let target = if is_light {
        Color::rgb(0x0B, 0x16, 0x2C)
    } else {
        Color::rgb(0xFF, 0xFF, 0xFF)
    };
    for step in 0..=24_u8 {
        let candidate = blend_rgb(accent, target, f32::from(step) / 24.0);
        if wcag_contrast_ratio(candidate, bg) >= 4.6 {
            return to_color(candidate);
        }
    }
    contrasting_fg(bg)
}

/// Ensures primary foreground text `fg` meets WCAG AA (`>= 4.5:1`) over `bg`.
#[must_use]
pub(super) fn readable_fg(fg: Color, bg: Color) -> RColor {
    if wcag_contrast_ratio(fg, bg) >= 4.5 {
        to_color(fg)
    } else {
        contrasting_fg(bg)
    }
}

/// Returns a subtle elevated surface RGB color for floating overlays based on light/dark theme.
#[must_use]
pub(super) fn overlay_surface_rgb(theme: &Theme) -> Color {
    let bg = theme.ui.background;
    if theme.is_light() {
        Color::rgb(
            bg.r.saturating_sub(4),
            bg.g.saturating_sub(4),
            bg.b.saturating_sub(2),
        )
    } else {
        Color::rgb(
            bg.r.saturating_add(10),
            bg.g.saturating_add(10),
            bg.b.saturating_add(14),
        )
    }
}

/// Returns a subtle elevated surface color for floating overlays based on light/dark theme.
#[must_use]
pub(super) fn overlay_surface_bg(theme: &Theme) -> RColor {
    to_color(overlay_surface_rgb(theme))
}

/// Returns a slightly recessed input-well surface RGB color for overlay search bars.
#[must_use]
pub(super) fn overlay_input_rgb(theme: &Theme) -> Color {
    let surface = overlay_surface_rgb(theme);
    if theme.is_light() {
        Color::rgb(0xFF, 0xFF, 0xFF)
    } else {
        blend_rgb(surface, Color::rgb(0x00, 0x00, 0x00), 0.25)
    }
}

/// Returns a subtly accent-tinted header surface RGB color for the active split pane.
#[must_use]
pub(super) fn active_pane_header_rgb(theme: &Theme) -> Color {
    let base = theme.ui.statusline_bg;
    let accent = theme.ui.split_border_active;
    blend_rgb(base, accent, if theme.is_light() { 0.14 } else { 0.18 })
}

/// Dims an existing terminal cell color toward a subtle modal backdrop scrim.
#[must_use]
pub(super) fn dim_color(color: RColor, theme: &Theme) -> RColor {
    let RColor::Rgb(r, g, b) = color else {
        return color;
    };
    let scrim = if theme.is_light() {
        Color::rgb(0x9A, 0x9E, 0xA8)
    } else {
        Color::rgb(0x0A, 0x0B, 0x0F)
    };
    to_color(blend_rgb(
        Color::rgb(r, g, b),
        scrim,
        if theme.is_light() { 0.28 } else { 0.48 },
    ))
}

/// Maps a syntax [`HighlightGroup`] to a foreground color and semantic text modifier.
#[must_use]
pub(super) fn highlight_style(editor: &Editor, group: HighlightGroup) -> Style {
    let fg = to_color(editor.color_for_highlight(group));
    let style = Style::default().fg(fg);
    match group {
        HighlightGroup::Comment | HighlightGroup::Emphasis => style.add_modifier(Modifier::ITALIC),
        HighlightGroup::Heading | HighlightGroup::Strong => style.add_modifier(Modifier::BOLD),
        HighlightGroup::Link => style.add_modifier(Modifier::UNDERLINED),
        _ => style,
    }
}
