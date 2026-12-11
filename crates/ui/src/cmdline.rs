//! Bottom command-line / incremental search bar and status message painter.

use vimrs::config::Theme;
use vimrs::{CommandLineState, StatusInfo};

/// Paints the bottom command-line prompt (`:`, `/`, `?`) or latest status/error message inside `rect`.
pub fn paint_cmdline(
    painter: &egui::Painter,
    rect: egui::Rect,
    cmdline: &CommandLineState,
    status: &StatusInfo,
    theme: &Theme,
    font_size: f32,
) {
    let _ = (painter, rect, cmdline, status, theme, font_size);
    todo!("Phase 1 (UI): implement cmdline::paint_cmdline")
}
