//! Floating scrollable modal overlay renderer for file picker, project search,
//! buffer switcher, code completion, command confirmation, and help panels.

use ratatui::buffer::Buffer;
use ratatui::layout::{Position as RPos, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Widget};
use unicode_segmentation::UnicodeSegmentation;
use vimrs::config::Theme;

use crate::Overlay;

use super::sanitize::{
    fill_row, put_grapheme, sanitize_inline, sanitized_display_width, terminal_grapheme_width,
    write_sanitized_clipped, write_sanitized_truncated,
};
use super::style::{
    dim_color, overlay_input_rgb, overlay_surface_bg, overlay_surface_rgb, readable_accent,
    readable_fg, readable_muted, to_color,
};

/// Computes the 0-based scroll offset for a list of `total` items inside `visible_rows`
/// such that `selected` (clamped) is always visible and smoothly centered when scrolling.
#[must_use]
pub(super) fn compute_scroll_offset(selected: usize, total: usize, visible_rows: usize) -> usize {
    if total == 0 || visible_rows == 0 || total <= visible_rows {
        return 0;
    }
    let clamped = selected.min(total.saturating_sub(1));
    let half = visible_rows / 2;
    if clamped < half {
        0
    } else {
        clamped
            .saturating_sub(half)
            .min(total.saturating_sub(visible_rows))
    }
}

/// Returns `true` when the overlay should display an interactive query input row.
#[must_use]
fn should_show_query_bar(overlay: &Overlay) -> bool {
    if !overlay.query.is_empty() {
        return true;
    }
    let lower = overlay.title.to_ascii_lowercase();
    lower.contains("find") || lower.contains("search") || lower.contains("filter")
}

/// Computes a centered floating modal rectangle inside `area`.
#[must_use]
fn modal_rect_for(area: Rect, overlay: &Overlay) -> Rect {
    if area.width <= 4 || area.height <= 4 {
        return area;
    }

    // Reserve bottom status/cmdline area when there is plenty of vertical room.
    let usable_h = if area.height >= 12 {
        area.height.saturating_sub(2)
    } else {
        area.height
    };

    let target_w = (area.width.saturating_mul(4) / 5)
        .max(area.width.min(44))
        .min(100)
        .min(area.width);

    let desired_rows = overlay.rows.len().clamp(3, 20);
    let extra_chrome = if should_show_query_bar(overlay) { 4 } else { 2 };
    let desired_h = u16::try_from(desired_rows.saturating_add(extra_chrome)).unwrap_or(24);
    let max_h = (usable_h.saturating_mul(4) / 5)
        .max(usable_h.min(8))
        .min(28)
        .min(usable_h);
    let target_h = desired_h.min(max_h).max(usable_h.min(5)).min(usable_h);

    let x = area
        .x
        .saturating_add(area.width.saturating_sub(target_w) / 2);
    let y = area.y.saturating_add(usable_h.saturating_sub(target_h) / 2);

    Rect::new(x, y, target_w, target_h)
}

/// Renders a floating modal `overlay` over `area` and returns the terminal cursor position
/// inside the query input bar when the overlay accepts search/filter text.
#[must_use]
pub(super) fn draw_overlay(
    buf: &mut Buffer,
    area: Rect,
    theme: &Theme,
    overlay: &Overlay,
) -> Option<RPos> {
    if area.width == 0 || area.height == 0 {
        return None;
    }

    let ui = theme.ui;
    let is_light = theme.is_light();
    let surface_rgb = overlay_surface_rgb(theme);
    let surface_bg = overlay_surface_bg(theme);
    let fg = readable_fg(ui.foreground, surface_rgb);
    let muted = readable_muted(ui.gutter_fg, surface_rgb, is_light);
    let accent = readable_accent(ui.split_border_active, surface_rgb, is_light);
    let sel_bg = to_color(ui.selection_bg);
    let sel_fg = readable_fg(ui.foreground, ui.selection_bg);
    let sel_accent = readable_accent(ui.split_border_active, ui.selection_bg, is_light);
    let border_dim = to_color(ui.split_border);

    let base_style = Style::default().fg(fg).bg(surface_bg);

    // Ultra-tiny terminal fallback (<= 3 cols or <= 3 rows): render compact inline bar safely.
    if area.width < 6 || area.height < 4 {
        Clear.render(area, buf);
        for y in area.y..area.bottom() {
            fill_row(buf, y, area.x, area.right(), base_style);
        }
        let header = if overlay.query.is_empty() {
            overlay.title.as_str()
        } else {
            overlay.query.as_str()
        };
        let _ = write_sanitized_truncated(
            buf,
            area.y,
            area.x,
            area.right(),
            header,
            Style::default()
                .fg(accent)
                .bg(surface_bg)
                .add_modifier(Modifier::BOLD),
        );
        if area.height >= 2 {
            if let Some(row) = overlay
                .rows
                .get(overlay.selected.min(overlay.rows.len().saturating_sub(1)))
            {
                let _ = write_sanitized_truncated(
                    buf,
                    area.y.saturating_add(1),
                    area.x,
                    area.right(),
                    row,
                    Style::default()
                        .fg(fg)
                        .bg(sel_bg)
                        .add_modifier(Modifier::BOLD),
                );
            }
        }
        return None;
    }

    let modal = modal_rect_for(area, overlay);

    // 0. Subtle scrim dim on underlying editor cells outside the modal so focus separates cleanly.
    dim_backdrop(buf, area, modal, theme);

    // 1. Erase underlying editor cells and paint modal surface background.
    Clear.render(modal, buf);
    for y in modal.y..modal.bottom() {
        fill_row(buf, y, modal.x, modal.right(), base_style);
    }

    // 2. Render rounded frame border with sanitized title + match count.
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(accent).bg(surface_bg))
        .style(base_style);
    let inner = block.inner(modal);
    block.render(modal, buf);

    // Draw top title cleanly (sanitized and width-clamped so it never breaks corners).
    let title_inner_x = modal.x.saturating_add(2);
    let title_inner_end = modal.right().saturating_sub(2);
    if title_inner_x < title_inner_end {
        let count_suffix = if overlay.rows.is_empty() {
            String::new()
        } else {
            let clamped = overlay.selected.min(overlay.rows.len().saturating_sub(1));
            format!(" ({}/{})", clamped.saturating_add(1), overlay.rows.len())
        };
        let title_clean = sanitize_inline(&overlay.title);
        let full_title = format!(" {title_clean}{count_suffix} ");
        let _ = write_sanitized_truncated(
            buf,
            modal.y,
            title_inner_x,
            title_inner_end,
            &full_title,
            Style::default()
                .fg(accent)
                .bg(surface_bg)
                .add_modifier(Modifier::BOLD),
        );
    }

    // Draw context-aware bottom footer keybinding hint when wide enough.
    let lower_title = overlay.title.to_ascii_lowercase();
    let footer_hint = if lower_title.contains("confirm") || lower_title.contains("run command") {
        " Enter Confirm · Esc Cancel "
    } else if !should_show_query_bar(overlay) && lower_title.contains("esc to close") {
        " ↑/↓ Scroll · Esc Close "
    } else {
        " ↑/↓ Move · Enter Select · Esc Close "
    };
    let footer_w = u16::try_from(sanitized_display_width(footer_hint)).unwrap_or(u16::MAX);
    if modal.width > footer_w.saturating_add(4) {
        let fx = modal.right().saturating_sub(2).saturating_sub(footer_w);
        let _ = write_sanitized_clipped(
            buf,
            modal.bottom().saturating_sub(1),
            fx,
            modal.right().saturating_sub(2),
            footer_hint,
            Style::default().fg(muted).bg(surface_bg),
        );
    }

    if inner.width == 0 || inner.height == 0 {
        return None;
    }

    // 3. Optional query input bar + separator row.
    let show_query = should_show_query_bar(overlay) && inner.height >= 2;
    let mut query_cursor: Option<RPos> = None;

    let list_area = if show_query {
        let query_row = Rect::new(inner.x, inner.y, inner.width, 1);
        query_cursor = draw_query_row(buf, query_row, &overlay.query, theme);

        if inner.height >= 3 {
            let sep_y = inner.y.saturating_add(1);
            let sep_style = Style::default().fg(border_dim).bg(surface_bg);
            for x in inner.x..inner.right() {
                if let Some(cell) = buf.cell_mut((x, sep_y)) {
                    cell.set_symbol("─").set_style(sep_style);
                }
            }
            Rect::new(
                inner.x,
                inner.y.saturating_add(2),
                inner.width,
                inner.height.saturating_sub(2),
            )
        } else {
            Rect::new(
                inner.x,
                inner.y.saturating_add(1),
                inner.width,
                inner.height.saturating_sub(1),
            )
        }
    } else {
        inner
    };

    if list_area.width == 0 || list_area.height == 0 {
        return query_cursor;
    }

    // 4. Scrollable rows list (or actionable empty state).
    let visible_rows = usize::from(list_area.height);
    if overlay.rows.is_empty() {
        let pad_x = list_area.x.saturating_add(1).min(list_area.right());
        let _ = write_sanitized_truncated(
            buf,
            list_area.y,
            pad_x,
            list_area.right(),
            "No items",
            Style::default()
                .fg(fg)
                .bg(surface_bg)
                .add_modifier(Modifier::BOLD),
        );
        if visible_rows >= 2 {
            let recovery = if show_query {
                "Try a different filter or press Esc to close"
            } else {
                "Press Esc to close"
            };
            let _ = write_sanitized_truncated(
                buf,
                list_area.y.saturating_add(1),
                pad_x,
                list_area.right(),
                recovery,
                Style::default()
                    .fg(muted)
                    .bg(surface_bg)
                    .add_modifier(Modifier::ITALIC),
            );
        }
        return query_cursor;
    }

    let total = overlay.rows.len();
    let clamped_selected = overlay.selected.min(total.saturating_sub(1));
    let scroll_offset = compute_scroll_offset(clamped_selected, total, visible_rows);

    let has_scrollbar = total > visible_rows && list_area.width >= 4;
    let content_end_x = if has_scrollbar {
        list_area.right().saturating_sub(1)
    } else {
        list_area.right()
    };

    for row_slot in 0..visible_rows {
        let row_idx = scroll_offset.saturating_add(row_slot);
        let Some(row_text) = overlay.rows.get(row_idx) else {
            break;
        };
        let y = list_area
            .y
            .saturating_add(u16::try_from(row_slot).unwrap_or(u16::MAX));
        let is_selected = row_idx == clamped_selected;

        if is_selected {
            let sel_style = Style::default()
                .fg(sel_fg)
                .bg(sel_bg)
                .add_modifier(Modifier::BOLD);
            fill_row(buf, y, list_area.x, content_end_x, sel_style);
            let marker_style = Style::default()
                .fg(sel_accent)
                .bg(sel_bg)
                .add_modifier(Modifier::BOLD);
            let after_marker =
                write_sanitized_clipped(buf, y, list_area.x, content_end_x, "▎▸ ", marker_style);
            let _ =
                write_sanitized_truncated(buf, y, after_marker, content_end_x, row_text, sel_style);
        } else {
            let after_pad =
                write_sanitized_clipped(buf, y, list_area.x, content_end_x, "   ", base_style);
            let _ =
                write_sanitized_truncated(buf, y, after_pad, content_end_x, row_text, base_style);
        }
    }

    // 5. Optional vertical scrollbar along the rightmost list column when overflowing.
    if has_scrollbar {
        let sb_x = list_area.right().saturating_sub(1);
        let track_style = Style::default().fg(border_dim).bg(surface_bg);
        let thumb_style = Style::default().fg(accent).bg(surface_bg);

        let thumb_h = ((visible_rows.saturating_mul(visible_rows)) / total).clamp(1, visible_rows);
        let max_scroll = total.saturating_sub(visible_rows).max(1);
        let max_thumb_pos = visible_rows.saturating_sub(thumb_h);
        let thumb_top = (scroll_offset.saturating_mul(max_thumb_pos)) / max_scroll;
        let thumb_bot = thumb_top.saturating_add(thumb_h);

        for row_slot in 0..visible_rows {
            let y = list_area
                .y
                .saturating_add(u16::try_from(row_slot).unwrap_or(u16::MAX));
            if let Some(cell) = buf.cell_mut((sb_x, y)) {
                if row_slot >= thumb_top && row_slot < thumb_bot {
                    cell.set_symbol("█").set_style(thumb_style);
                } else {
                    cell.set_symbol("│").set_style(track_style);
                }
            }
        }
    }

    query_cursor
}

/// Dims underlying cells outside `modal` to create clear modal/background visual separation.
fn dim_backdrop(buf: &mut Buffer, area: Rect, modal: Rect, theme: &Theme) {
    for y in area.y..area.bottom() {
        for x in area.x..area.right() {
            let inside_modal =
                x >= modal.x && x < modal.right() && y >= modal.y && y < modal.bottom();
            if inside_modal {
                continue;
            }
            if let Some(cell) = buf.cell_mut((x, y)) {
                cell.fg = dim_color(cell.fg, theme);
                cell.bg = dim_color(cell.bg, theme);
            }
        }
    }
}

/// Paints the overlay's `> query` prompt row inside a recessed input well with horizontal
/// scrolling and returns the cursor position immediately after the typed query.
fn draw_query_row(buf: &mut Buffer, row: Rect, query: &str, theme: &Theme) -> Option<RPos> {
    let ui = theme.ui;
    let is_light = theme.is_light();
    let input_rgb = overlay_input_rgb(theme);
    let input_bg = to_color(input_rgb);
    let accent = readable_accent(ui.split_border_active, input_rgb, is_light);
    let fg = readable_fg(ui.foreground, input_rgb);
    let muted = readable_muted(ui.gutter_fg, input_rgb, is_light);

    let prompt_style = Style::default()
        .fg(accent)
        .bg(input_bg)
        .add_modifier(Modifier::BOLD);
    let input_style = Style::default().fg(fg).bg(input_bg);
    fill_row(buf, row.y, row.x, row.right(), input_style);

    let input_start = write_sanitized_clipped(buf, row.y, row.x, row.right(), " > ", prompt_style);
    if input_start >= row.right() {
        return Some(RPos::new(row.x, row.y));
    }

    let clean_query = sanitize_inline(query);
    if clean_query.is_empty() {
        let _ = write_sanitized_truncated(
            buf,
            row.y,
            input_start,
            row.right(),
            "type to filter…",
            Style::default()
                .fg(muted)
                .bg(input_bg)
                .add_modifier(Modifier::ITALIC),
        );
        return Some(RPos::new(input_start, row.y));
    }

    let avail_cols = usize::from(row.right().saturating_sub(input_start));
    let graphemes: Vec<(&str, usize)> = clean_query
        .graphemes(true)
        .map(|g| (g, terminal_grapheme_width(g)))
        .collect();
    let total_w: usize = graphemes.iter().map(|(_, w)| *w).sum();

    // Scroll left edge so the end of the query + cursor always fit inside `row`.
    let scroll_vcol = if total_w >= avail_cols {
        total_w.saturating_sub(avail_cols.saturating_sub(1))
    } else {
        0
    };

    let mut cur_vcol = 0usize;
    let mut cx = input_start;
    for &(g, w) in &graphemes {
        let next_vcol = cur_vcol.saturating_add(w);
        if next_vcol <= scroll_vcol {
            cur_vcol = next_vcol;
            continue;
        }
        if cur_vcol < scroll_vcol {
            let rem = next_vcol.saturating_sub(scroll_vcol);
            cx = cx
                .saturating_add(u16::try_from(rem).unwrap_or(0))
                .min(row.right());
            cur_vcol = next_vcol;
            continue;
        }
        let Some(next_x) = put_grapheme(buf, cx, row.y, row.right(), g, input_style) else {
            break;
        };
        cx = next_x;
        cur_vcol = next_vcol;
    }

    let cursor_x = cx.min(row.right().saturating_sub(1));
    Some(RPos::new(cursor_x, row.y))
}
