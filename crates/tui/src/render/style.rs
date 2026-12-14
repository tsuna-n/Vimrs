//! Theme color conversion and semantic highlight styling for `ratatui`.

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
    let luminance = 0.299 * f32::from(bg.r) + 0.587 * f32::from(bg.g) + 0.114 * f32::from(bg.b);
    if luminance >= 145.0 {
        RColor::Rgb(0x1C, 0x1C, 0x1E)
    } else {
        RColor::Rgb(0xFF, 0xFF, 0xFF)
    }
}

/// Returns a subtle elevated surface color for floating overlays based on light/dark theme.
#[must_use]
pub(super) fn overlay_surface_bg(theme: &Theme) -> RColor {
    let bg = theme.ui.background;
    if theme.is_light() {
        RColor::Rgb(
            bg.r.saturating_sub(4),
            bg.g.saturating_sub(4),
            bg.b.saturating_sub(2),
        )
    } else {
        RColor::Rgb(
            bg.r.saturating_add(10),
            bg.g.saturating_add(10),
            bg.b.saturating_add(14),
        )
    }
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
