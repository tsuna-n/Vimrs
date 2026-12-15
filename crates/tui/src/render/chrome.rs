//! Bottom statusline and command-line / message prompt renderer.

use ratatui::buffer::Buffer;
use ratatui::layout::{Position as RPos, Rect};
use ratatui::style::{Modifier, Style};
use unicode_segmentation::UnicodeSegmentation;
use vimrs::modal::Mode;
use vimrs::{Editor, StatusInfo};

use super::sanitize::{
    fill_row, put_grapheme, sanitize_inline, sanitized_display_width, terminal_grapheme_width,
    write_sanitized_clipped, write_sanitized_truncated,
};
use super::style::{contrasting_fg, mode_badge_color, readable_accent, readable_muted, to_color};

/// Formats the Neovim-style scroll percentage indicator (`"All"`, `"Top"`, `"Bot"`, or `"{n}%"`).
#[must_use]
pub(super) fn format_scroll_percent(line: usize, total_lines: usize) -> String {
    let total = total_lines.max(1);
    let current = line.clamp(1, total);
    if total <= 1 {
        String::from("All")
    } else if current == 1 {
        String::from("Top")
    } else if current >= total {
        String::from("Bot")
    } else {
        let pct = current.saturating_mul(100) / total;
        format!("{pct}%")
    }
}

/// Paints the 1-row bottom statusline (mode badge, filename, dirty marker, pending keys,
/// filetype, indent/wrap hints, and cursor line:col / scroll percent).
pub(super) fn draw_statusline(buf: &mut Buffer, area: Rect, editor: &Editor, status: &StatusInfo) {
    if area.width == 0 || area.height == 0 {
        return;
    }

    let theme = editor.theme();
    let ui = theme.ui;
    let is_light = theme.is_light();
    let cfg = &editor.config().editor;
    let bg = to_color(ui.statusline_bg);
    let fg = to_color(ui.statusline_fg);
    let accent = readable_accent(ui.split_border_active, ui.statusline_bg, is_light);
    let muted = readable_muted(ui.gutter_fg, ui.statusline_bg, is_light);

    let base_style = Style::default().fg(fg).bg(bg);
    fill_row(buf, area.y, area.x, area.right(), base_style);

    // 1. Left: mode badge.
    let (badge_bg_raw, mode_label) = if cfg.vim_mode || matches!(status.mode, Mode::CommandLine(_))
    {
        (
            mode_badge_color(status.mode, theme),
            status.mode.display_name(),
        )
    } else {
        (ui.statusline_mode_normal, "STANDARD")
    };
    let badge_style = Style::default()
        .fg(contrasting_fg(badge_bg_raw))
        .bg(to_color(badge_bg_raw))
        .add_modifier(Modifier::BOLD);
    let badge_text = format!(" {mode_label} ");
    let after_badge =
        write_sanitized_clipped(buf, area.y, area.x, area.right(), &badge_text, badge_style);

    // 2. Right-aligned metadata segments (highest priority first from right to left).
    let mut right_x = area.right();
    let min_left_guard = after_badge.saturating_add(1);

    let total = status.total_lines.max(1);
    let pct = format_scroll_percent(status.line, total);
    let pos_text = format!(" {}:{} / {} {} ", status.line, status.col, total, pct);
    let pos_w = u16::try_from(sanitized_display_width(&pos_text)).unwrap_or(u16::MAX);
    if right_x.saturating_sub(pos_w) >= min_left_guard {
        right_x = right_x.saturating_sub(pos_w);
        let _ = write_sanitized_clipped(buf, area.y, right_x, area.right(), &pos_text, base_style);
    }

    // Filetype segment.
    let ft_text = format!(" {} │", status.filetype);
    let ft_w = u16::try_from(sanitized_display_width(&ft_text)).unwrap_or(u16::MAX);
    if right_x.saturating_sub(ft_w) > min_left_guard.saturating_add(6) {
        right_x = right_x.saturating_sub(ft_w);
        let _ = write_sanitized_clipped(
            buf,
            area.y,
            right_x,
            right_x.saturating_add(ft_w),
            &ft_text,
            Style::default().fg(fg).bg(bg),
        );
    }

    // Indent / wrap metadata when wide enough.
    let indent_text = if cfg.wrap {
        if cfg.expandtab {
            format!(" Wrap · Spaces:{} │", cfg.tabstop)
        } else {
            format!(" Wrap · Tabs:{} │", cfg.tabstop)
        }
    } else if cfg.expandtab {
        format!(" Spaces:{} │", cfg.tabstop)
    } else {
        format!(" Tabs:{} │", cfg.tabstop)
    };
    let indent_w = u16::try_from(sanitized_display_width(&indent_text)).unwrap_or(u16::MAX);
    if right_x.saturating_sub(indent_w) > min_left_guard.saturating_add(16) {
        right_x = right_x.saturating_sub(indent_w);
        let _ = write_sanitized_clipped(
            buf,
            area.y,
            right_x,
            right_x.saturating_add(indent_w),
            &indent_text,
            Style::default().fg(muted).bg(bg),
        );
    }

    // Subtle `F1 Help` discoverability cue on wide terminals so shortcuts are always findable.
    if area.width >= 96 {
        let help_text = " F1 Help │";
        let help_w = u16::try_from(sanitized_display_width(help_text)).unwrap_or(u16::MAX);
        if right_x.saturating_sub(help_w) > min_left_guard.saturating_add(24) {
            right_x = right_x.saturating_sub(help_w);
            let _ = write_sanitized_clipped(
                buf,
                area.y,
                right_x,
                right_x.saturating_add(help_w),
                help_text,
                Style::default().fg(muted).bg(bg),
            );
        }
    }

    // Pending modal keys (e.g. `d2`, `<Space>f`).
    if !status.pending_keys.is_empty() {
        let pending_text = format!(" {} │", status.pending_keys);
        let pending_w = u16::try_from(sanitized_display_width(&pending_text)).unwrap_or(u16::MAX);
        if right_x.saturating_sub(pending_w) > min_left_guard.saturating_add(4) {
            right_x = right_x.saturating_sub(pending_w);
            let _ = write_sanitized_clipped(
                buf,
                area.y,
                right_x,
                right_x.saturating_add(pending_w),
                &pending_text,
                Style::default()
                    .fg(accent)
                    .bg(bg)
                    .add_modifier(Modifier::BOLD),
            );
        }
    }

    // 3. Middle-left: sanitized filename + `[+]` dirty marker.
    let file_start = after_badge.saturating_add(1);
    let file_end = right_x.saturating_sub(1);
    if file_start < file_end {
        if status.is_dirty {
            let dirty_tag = " [+]";
            let dirty_w = 4u16;
            if file_end.saturating_sub(file_start) > dirty_w {
                let name_end = file_end.saturating_sub(dirty_w);
                let after_name = write_sanitized_truncated(
                    buf,
                    area.y,
                    file_start,
                    name_end,
                    &status.file_name,
                    base_style,
                );
                let dirty_style = Style::default()
                    .fg(accent)
                    .bg(bg)
                    .add_modifier(Modifier::BOLD);
                let _ = write_sanitized_clipped(
                    buf,
                    area.y,
                    after_name,
                    file_end,
                    dirty_tag,
                    dirty_style,
                );
            } else {
                let _ = write_sanitized_truncated(
                    buf,
                    area.y,
                    file_start,
                    file_end,
                    &status.file_name,
                    base_style,
                );
            }
        } else {
            let _ = write_sanitized_truncated(
                buf,
                area.y,
                file_start,
                file_end,
                &status.file_name,
                base_style,
            );
        }
    }
}

/// Paints the 1-row bottom command-line prompt (`:`, `/`, `?`) or latest status/error message.
///
/// Returns the terminal cursor position when `editor.cmdline().active` is `true`.
#[must_use]
pub(super) fn draw_cmdline(
    buf: &mut Buffer,
    area: Rect,
    editor: &Editor,
    status: &StatusInfo,
) -> Option<RPos> {
    if area.width == 0 || area.height == 0 {
        return None;
    }

    let theme = editor.theme();
    let ui = theme.ui;
    let bg = to_color(ui.cmdline_bg);
    let fg = to_color(ui.cmdline_fg);
    let error_fg = to_color(ui.error_fg);
    let accent = readable_accent(ui.split_border_active, ui.cmdline_bg, theme.is_light());

    let base_style = Style::default().fg(fg).bg(bg);
    fill_row(buf, area.y, area.x, area.right(), base_style);

    let cmdline = editor.cmdline();
    if cmdline.active {
        let prefix_char = if cmdline.prefix == '\0' {
            ':'
        } else {
            cmdline.prefix
        };
        let mut prefix_buf = [0u8; 4];
        let prefix_str = prefix_char.encode_utf8(&mut prefix_buf);
        let prefix_clean = sanitize_inline(prefix_str);

        // Build per-grapheme sanitized pieces and compute exact visual cursor column.
        let mut pieces: Vec<(String, usize)> = Vec::new();
        let mut cursor_vcol_in_text = 0usize;
        let mut running_vcol = 0usize;

        for (idx, raw_g) in cmdline.text.graphemes(true).enumerate() {
            if idx == cmdline.cursor_col {
                cursor_vcol_in_text = running_vcol;
            }
            let clean_g = sanitize_inline(raw_g).into_owned();
            let w: usize = clean_g.graphemes(true).map(terminal_grapheme_width).sum();
            running_vcol = running_vcol.saturating_add(w);
            pieces.push((clean_g, w));
        }
        if cmdline.cursor_col >= pieces.len() {
            cursor_vcol_in_text = running_vcol;
        }

        // Write leading prompt character at `area.x`.
        let prefix_style = Style::default()
            .fg(accent)
            .bg(bg)
            .add_modifier(Modifier::BOLD);
        let text_x_start = write_sanitized_clipped(
            buf,
            area.y,
            area.x,
            area.right(),
            prefix_clean.as_ref(),
            prefix_style,
        );

        let text_cols = usize::from(area.right().saturating_sub(text_x_start));
        if text_cols == 0 {
            return Some(RPos::new(area.x, area.y));
        }

        // Horizontally scroll command text so the cursor always stays inside `area`.
        let scroll_vcol = if cursor_vcol_in_text >= text_cols {
            cursor_vcol_in_text.saturating_sub(text_cols.saturating_sub(1))
        } else {
            0
        };

        let mut cur_vcol = 0usize;
        let mut screen_x = text_x_start;
        for (clean_piece, piece_w) in &pieces {
            let piece_end = cur_vcol.saturating_add(*piece_w);
            if piece_end <= scroll_vcol {
                cur_vcol = piece_end;
                continue;
            }
            if cur_vcol < scroll_vcol {
                // Piece straddles left scroll edge: advance blank cells for remaining width.
                let rem = piece_end.saturating_sub(scroll_vcol);
                let rem_u16 = u16::try_from(rem).unwrap_or(0);
                screen_x = screen_x.saturating_add(rem_u16).min(area.right());
                cur_vcol = piece_end;
                continue;
            }
            for g in clean_piece.graphemes(true) {
                let Some(next_x) = put_grapheme(buf, screen_x, area.y, area.right(), g, base_style)
                else {
                    break;
                };
                screen_x = next_x;
            }
            cur_vcol = piece_end;
            if screen_x >= area.right() {
                break;
            }
        }

        let rel_cursor = cursor_vcol_in_text
            .saturating_sub(scroll_vcol)
            .min(text_cols.saturating_sub(1));
        let cursor_x = text_x_start
            .saturating_add(u16::try_from(rel_cursor).unwrap_or(0))
            .min(area.right().saturating_sub(1));
        return Some(RPos::new(cursor_x, area.y));
    }

    // Inactive command line: display latest status or error message (with non-color `! ` error prefix).
    if let Some(msg) = status.message.as_deref() {
        if !msg.is_empty() {
            if status.is_error_message {
                let err_style = Style::default()
                    .fg(error_fg)
                    .bg(bg)
                    .add_modifier(Modifier::BOLD);
                let formatted = if msg.starts_with('!') {
                    msg.to_owned()
                } else {
                    format!("! {msg}")
                };
                let _ = write_sanitized_truncated(
                    buf,
                    area.y,
                    area.x,
                    area.right(),
                    &formatted,
                    err_style,
                );
            } else {
                let _ =
                    write_sanitized_truncated(buf, area.y, area.x, area.right(), msg, base_style);
            }
        }
    }

    None
}
