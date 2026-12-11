//! Statusline painter (mode badge, filename, dirty indicator, line:col, filetype, pending keys).

use vimrs::config::Theme;
use vimrs::StatusInfo;

/// Paints the Vimrs statusline inside `rect`.
pub fn paint_statusline(
    painter: &egui::Painter,
    rect: egui::Rect,
    status: &StatusInfo,
    theme: &Theme,
    font_size: f32,
) {
    let _ = (painter, rect, status, theme, font_size);
    todo!("Phase 1 (UI): implement statusline::paint_statusline")
}
