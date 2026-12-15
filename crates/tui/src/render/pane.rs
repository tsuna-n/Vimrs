//! Editor window pane renderer (pane header, gutter, syntax highlighting, selections,
//! search matches, matching brackets, wrapping, horizontal scrolling, and cursor).

use std::borrow::Cow;

use ratatui::buffer::Buffer as RatatuiBuffer;
use ratatui::layout::{Position as RPos, Rect};
use ratatui::style::{Modifier, Style};
use vimrs::core::grapheme::next_grapheme_boundary;
use vimrs::core::{Position as BufPos, Selection, SelectionKind};
use vimrs::ex::SearchMatch;
use vimrs::syntax::{HighlightGroup, Span};
use vimrs::Editor;

use super::layout::{format_line_number, PaneSlot};
use super::sanitize::{
    fill_row, put_grapheme, sanitize_buffer_grapheme, terminal_grapheme_width,
    write_sanitized_truncated,
};
use super::style::{
    active_pane_header_rgb, highlight_style, readable_accent, readable_muted, to_color,
};

/// Maximum UTF-8 bytes materialized for a single buffer line in the TUI renderer.
const MAX_RENDER_LINE_BYTES: usize = 16 * 1024;

/// A single positioned grapheme cell on a logical buffer line.
#[derive(Clone, Debug)]
struct GraphemeCell<'a> {
    grapheme_idx: usize,
    text: Cow<'a, str>,
    visual_col: usize,
    width: usize,
    is_tab: bool,
}

/// A grapheme cell positioned within a single visual screen row (wrapped or unwrapped).
#[derive(Clone, Debug)]
struct VisualCell<'a> {
    grapheme_idx: usize,
    text: Cow<'a, str>,
    /// 0-based display column relative to `text_rect.x`.
    row_col: usize,
    /// Visual cell width on screen.
    width: usize,
    /// Original 0-based visual column on the logical buffer line.
    logical_vcol: usize,
    is_tab: bool,
}

/// Line-local visual selection descriptor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LineSelection {
    None,
    FullLine,
    GraphemeRange {
        start_col: usize,
        end_col_inclusive: Option<usize>,
        include_eol: bool,
    },
    VisualColRange {
        start_vcol: usize,
        end_vcol_inclusive: usize,
    },
}

impl LineSelection {
    fn from_selection(
        line_idx: usize,
        selection: Selection,
        block_vcol_bounds: Option<(usize, usize)>,
    ) -> Self {
        let norm = selection.normalized_range();
        match selection.kind {
            SelectionKind::Line => {
                if line_idx >= norm.start.line && line_idx <= norm.end.line {
                    Self::FullLine
                } else {
                    Self::None
                }
            }
            SelectionKind::Char => {
                if line_idx < norm.start.line || line_idx > norm.end.line {
                    Self::None
                } else if norm.start.line == norm.end.line {
                    Self::GraphemeRange {
                        start_col: norm.start.col_grapheme,
                        end_col_inclusive: Some(norm.end.col_grapheme),
                        include_eol: false,
                    }
                } else if line_idx == norm.start.line {
                    Self::GraphemeRange {
                        start_col: norm.start.col_grapheme,
                        end_col_inclusive: None,
                        include_eol: true,
                    }
                } else if line_idx == norm.end.line {
                    Self::GraphemeRange {
                        start_col: 0,
                        end_col_inclusive: Some(norm.end.col_grapheme),
                        include_eol: false,
                    }
                } else {
                    Self::GraphemeRange {
                        start_col: 0,
                        end_col_inclusive: None,
                        include_eol: true,
                    }
                }
            }
            SelectionKind::Block => {
                let min_line = selection.anchor.line.min(selection.head.line);
                let max_line = selection.anchor.line.max(selection.head.line);
                if line_idx < min_line || line_idx > max_line {
                    Self::None
                } else {
                    let (start_vcol, end_vcol_inclusive) = block_vcol_bounds.unwrap_or_else(|| {
                        (
                            selection
                                .anchor
                                .col_grapheme
                                .min(selection.head.col_grapheme),
                            selection
                                .anchor
                                .col_grapheme
                                .max(selection.head.col_grapheme),
                        )
                    });
                    Self::VisualColRange {
                        start_vcol,
                        end_vcol_inclusive,
                    }
                }
            }
        }
    }

    const fn contains_cell(self, grapheme_idx: usize, logical_vcol: usize, width: usize) -> bool {
        match self {
            Self::None => false,
            Self::FullLine => true,
            Self::GraphemeRange {
                start_col,
                end_col_inclusive,
                ..
            } => {
                if grapheme_idx < start_col {
                    return false;
                }
                match end_col_inclusive {
                    Some(end) => grapheme_idx <= end,
                    None => true,
                }
            }
            Self::VisualColRange {
                start_vcol,
                end_vcol_inclusive,
            } => {
                let effective_w = if width == 0 { 1 } else { width };
                let cell_end = logical_vcol.saturating_add(effective_w);
                logical_vcol <= end_vcol_inclusive && cell_end > start_vcol
            }
        }
    }

    const fn highlights_eol(self) -> bool {
        matches!(
            self,
            Self::FullLine
                | Self::GraphemeRange {
                    include_eol: true,
                    ..
                }
        )
    }
}

/// Renders a single editor window pane into `buf` and returns the screen cursor position
/// if `slot.is_active` and the cursor falls inside the visible text viewport.
#[must_use]
pub(super) fn draw_pane(
    buf: &mut RatatuiBuffer,
    slot: &PaneSlot,
    editor: &mut Editor,
) -> Option<RPos> {
    let window_id = slot.window_id;
    let spans = editor.highlights_for_window(window_id);
    let search_matches = editor.search_matches_for_window(window_id);
    let matching_brackets = if slot.is_active {
        editor.matching_bracket_for_window(window_id)
    } else {
        None
    };
    let selection = if slot.is_active {
        editor.visual_selection()
    } else {
        None
    };

    let ui = editor.theme().ui;
    let cfg = editor.config().editor.clone();
    let base_style = Style::default()
        .fg(to_color(ui.foreground))
        .bg(to_color(ui.background));

    // Clear full pane background.
    for y in slot.pane_rect.y..slot.pane_rect.bottom() {
        fill_row(buf, y, slot.pane_rect.x, slot.pane_rect.right(), base_style);
    }

    let window = editor.windows().iter().find(|w| w.id == window_id)?.clone();
    let buffer = editor.buffer(window.buffer_id)?;

    // Optional multi-split pane header bar.
    if let Some(hdr) = slot.header_rect {
        draw_pane_header(buf, hdr, buffer, &window, slot.is_active, editor);
    }

    let visible_rows = usize::from(slot.text_rect.height);
    let visible_cols = usize::from(slot.text_rect.width);
    if visible_rows == 0 || visible_cols == 0 {
        return None;
    }

    let total_lines = buffer.len_lines().max(1);
    let tabstop = cfg.tabstop.max(1);
    let start_line = window.scroll_line;

    // Precompute block-selection visual column bounds once.
    let block_vcol_bounds = selection.and_then(|sel| {
        if sel.kind == SelectionKind::Block {
            let a = buffer.visual_col(sel.anchor, tabstop);
            let h = buffer.visual_col(sel.head, tabstop);
            Some((a.min(h), a.max(h)))
        } else {
            None
        }
    });

    let span_buckets = bucket_syntax_spans(&spans, start_line, visible_rows, |group| {
        highlight_style(editor, group)
    });
    let match_buckets = bucket_search_matches(&search_matches, start_line, visible_rows);

    let default_fg = to_color(ui.foreground);
    let default_bg = to_color(ui.background);
    let current_line_bg = to_color(ui.current_line_bg);
    let gutter_bg = to_color(ui.gutter_bg);
    let gutter_fg = to_color(ui.gutter_fg);
    let gutter_active_fg = to_color(ui.gutter_active_fg);
    let selection_bg = to_color(ui.selection_bg);
    let search_bg = to_color(ui.search_match_bg);
    let search_fg = to_color(ui.search_match_fg);

    let mut cursor_screen_pos: Option<RPos> = None;
    let mut visual_row = 0usize;
    let mut line_idx = start_line;

    while visual_row < visible_rows && line_idx < total_lines {
        let bucket_idx = line_idx.saturating_sub(start_line);
        let line_spans = span_buckets.get(bucket_idx).map_or(&[][..], Vec::as_slice);
        let line_matches = match_buckets.get(bucket_idx).map_or(&[][..], Vec::as_slice);

        let line_bytes = buffer.rope().line(line_idx).len_bytes();
        let line_text: Cow<'_, str> = if line_bytes <= MAX_RENDER_LINE_BYTES {
            buffer
                .borrow_line_without_newline(line_idx)
                .unwrap_or(Cow::Borrowed(""))
        } else {
            Cow::Owned(
                buffer
                    .line_byte_window(line_idx, 0, MAX_RENDER_LINE_BYTES)
                    .unwrap_or_default(),
            )
        };

        let max_vcol = if cfg.wrap {
            None
        } else {
            Some(
                window
                    .scroll_col
                    .saturating_add(visible_cols)
                    .saturating_add(4),
            )
        };
        let cells = collect_line_cells(&line_text, tabstop, max_vcol);
        let is_cursor_line = line_idx == window.cursor.pos.line;
        let line_sel = selection.map_or(LineSelection::None, |sel| {
            LineSelection::from_selection(line_idx, sel, block_vcol_bounds)
        });

        let visual_rows_for_line: Vec<Vec<VisualCell<'_>>> = if cfg.wrap {
            wrap_line_cells(&cells, visible_cols)
        } else {
            vec![slice_unwrapped_cells(
                &cells,
                window.scroll_col,
                visible_cols,
            )]
        };

        let last_subrow_idx = visual_rows_for_line.len().saturating_sub(1);
        let mut cursor_found_on_line = false;

        for (subrow_idx, row_cells) in visual_rows_for_line.iter().enumerate() {
            if visual_row >= visible_rows {
                break;
            }
            let screen_y = slot
                .text_rect
                .y
                .saturating_add(u16::try_from(visual_row).unwrap_or(u16::MAX));
            let highlight_cur_line = cfg.cursorline && slot.is_active && is_cursor_line;

            // 1. Gutter column (line number on first subrow, blank on wrapped continuations).
            if slot.gutter_rect.width > 0 {
                let g_bg = if highlight_cur_line {
                    current_line_bg
                } else {
                    gutter_bg
                };
                let g_base = Style::default().fg(gutter_fg).bg(g_bg);
                fill_row(
                    buf,
                    screen_y,
                    slot.gutter_rect.x,
                    slot.gutter_rect.right(),
                    g_base,
                );
                if subrow_idx == 0 {
                    if let Some((num, is_cur)) = format_line_number(
                        line_idx,
                        window.cursor.pos.line,
                        cfg.number,
                        cfg.relativenumber,
                    ) {
                        let g_style = if is_cur && slot.is_active {
                            Style::default()
                                .fg(gutter_active_fg)
                                .bg(g_bg)
                                .add_modifier(Modifier::BOLD)
                        } else {
                            g_base
                        };
                        draw_gutter_number(buf, slot.gutter_rect, screen_y, num, g_style);
                    }
                }
            }

            // 2. Row background (current-line highlight or full-line visual selection).
            let row_bg = if line_sel == LineSelection::FullLine {
                selection_bg
            } else if highlight_cur_line {
                current_line_bg
            } else {
                default_bg
            };
            let row_base = Style::default().fg(default_fg).bg(row_bg);
            fill_row(
                buf,
                screen_y,
                slot.text_rect.x,
                slot.text_rect.right(),
                row_base,
            );

            // 3. Paint visible grapheme cells with syntax, bracket, selection, and search layers.
            let mut max_painted_col = 0usize;
            for cell in row_cells {
                let cell_x = slot
                    .text_rect
                    .x
                    .saturating_add(u16::try_from(cell.row_col).unwrap_or(u16::MAX));
                if cell_x >= slot.text_rect.right() {
                    break;
                }

                let mut style =
                    syntax_style_at(line_spans, cell.grapheme_idx, default_fg).bg(row_bg);

                if let Some((b1, b2)) = matching_brackets {
                    let pos = BufPos::new(line_idx, cell.grapheme_idx);
                    if pos == b1 || pos == b2 {
                        style = style
                            .bg(selection_bg)
                            .add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
                    }
                }

                if line_sel.contains_cell(cell.grapheme_idx, cell.logical_vcol, cell.width) {
                    style = style.bg(selection_bg);
                }

                if is_in_search_match(line_matches, cell.grapheme_idx) {
                    style = style.fg(search_fg).bg(search_bg);
                }

                if cell.is_tab {
                    let tab_end = cell_x
                        .saturating_add(u16::try_from(cell.width).unwrap_or(0))
                        .min(slot.text_rect.right());
                    fill_row(buf, screen_y, cell_x, tab_end, style);
                    max_painted_col = max_painted_col.max(cell.row_col.saturating_add(cell.width));
                } else if put_grapheme(
                    buf,
                    cell_x,
                    screen_y,
                    slot.text_rect.right(),
                    cell.text.as_ref(),
                    style,
                )
                .is_some()
                {
                    max_painted_col = max_painted_col.max(cell.row_col.saturating_add(cell.width));
                }

                // Track active cursor landing on this grapheme.
                if slot.is_active
                    && is_cursor_line
                    && !cursor_found_on_line
                    && cell.grapheme_idx == window.cursor.pos.col_grapheme
                {
                    cursor_screen_pos = Some(RPos::new(cell_x, screen_y));
                    cursor_found_on_line = true;
                }
            }

            // Highlight trailing EOL cell on multi-line characterwise selections.
            if subrow_idx == last_subrow_idx
                && line_sel.highlights_eol()
                && line_sel != LineSelection::FullLine
            {
                let eol_x = slot
                    .text_rect
                    .x
                    .saturating_add(u16::try_from(max_painted_col).unwrap_or(u16::MAX));
                if eol_x < slot.text_rect.right() {
                    if let Some(cell) = buf.cell_mut((eol_x, screen_y)) {
                        cell.set_symbol(" ")
                            .set_style(Style::default().fg(default_fg).bg(selection_bg));
                    }
                }
            }

            // Track active cursor when positioned at EOL / empty line (e.g. Insert mode or empty line).
            if slot.is_active
                && is_cursor_line
                && !cursor_found_on_line
                && subrow_idx == last_subrow_idx
            {
                let line_len_vcol = cells
                    .last()
                    .map_or(0, |c| c.visual_col.saturating_add(c.width));
                let cursor_col_opt = if cfg.wrap {
                    let last_col = row_cells
                        .last()
                        .map_or(0, |c| c.row_col.saturating_add(c.width));
                    Some(last_col.min(visible_cols.saturating_sub(1)))
                } else if line_len_vcol >= window.scroll_col {
                    let rel = line_len_vcol.saturating_sub(window.scroll_col);
                    if rel < visible_cols {
                        Some(rel)
                    } else {
                        None
                    }
                } else {
                    None
                };

                if let Some(rel_col) = cursor_col_opt {
                    let cx = slot
                        .text_rect
                        .x
                        .saturating_add(u16::try_from(rel_col).unwrap_or(0));
                    if cx < slot.text_rect.right() {
                        cursor_screen_pos = Some(RPos::new(cx, screen_y));
                        cursor_found_on_line = true;
                    }
                }
            }

            visual_row += 1;
        }

        line_idx += 1;
    }

    // 4. Fill remaining rows below EOF with Vim-style `~` markers.
    let tilde_style = Style::default().fg(gutter_fg).bg(default_bg);
    let gutter_empty = Style::default().fg(gutter_fg).bg(gutter_bg);
    while visual_row < visible_rows {
        let screen_y = slot
            .text_rect
            .y
            .saturating_add(u16::try_from(visual_row).unwrap_or(u16::MAX));
        if slot.gutter_rect.width > 0 {
            fill_row(
                buf,
                screen_y,
                slot.gutter_rect.x,
                slot.gutter_rect.right(),
                gutter_empty,
            );
        }
        fill_row(
            buf,
            screen_y,
            slot.text_rect.x,
            slot.text_rect.right(),
            base_style,
        );
        if let Some(cell) = buf.cell_mut((slot.text_rect.x, screen_y)) {
            cell.set_symbol("~").set_style(tilde_style);
        }
        visual_row += 1;
    }

    cursor_screen_pos
}

/// Paints a compact 1-row pane header bar when multiple split windows are open.
fn draw_pane_header(
    buf: &mut RatatuiBuffer,
    rect: Rect,
    buffer: &vimrs::core::Buffer,
    window: &vimrs::Window,
    is_active: bool,
    editor: &Editor,
) {
    let theme = editor.theme();
    let ui = theme.ui;
    let is_light = theme.is_light();
    let bg_rgb = if is_active {
        active_pane_header_rgb(theme)
    } else {
        ui.statusline_bg
    };
    let bg = to_color(bg_rgb);
    let fg = if is_active {
        readable_accent(ui.split_border_active, bg_rgb, is_light)
    } else {
        readable_muted(ui.gutter_fg, bg_rgb, is_light)
    };
    let style = if is_active {
        Style::default().fg(fg).bg(bg).add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(fg).bg(bg)
    };
    fill_row(buf, rect.y, rect.x, rect.right(), style);

    let name = buffer.path().and_then(|p| p.file_name()).map_or_else(
        || String::from("[No Name]"),
        |n| n.to_string_lossy().into_owned(),
    );
    let marker = if is_active { "▸ " } else { "  " };
    let dirty = if buffer.is_dirty() { " [+]" } else { "" };
    let pos = format!(
        " ({}:{})",
        window.cursor.pos.line.saturating_add(1),
        window.cursor.pos.col_grapheme.saturating_add(1)
    );
    let title = format!("{marker}{name}{dirty}{pos}");
    let _ = write_sanitized_truncated(buf, rect.y, rect.x, rect.right(), &title, style);
}

/// Right-aligns a decimal line number inside `gutter_rect` with 1 trailing space when space allows.
fn draw_gutter_number(
    buf: &mut RatatuiBuffer,
    gutter_rect: Rect,
    y: u16,
    number: usize,
    style: Style,
) {
    let text = number.to_string();
    let len = u16::try_from(text.len()).unwrap_or(u16::MAX);
    let right_pad = u16::from(gutter_rect.width > len);
    let x_start = gutter_rect
        .right()
        .saturating_sub(right_pad)
        .saturating_sub(len)
        .max(gutter_rect.x);
    let mut cx = x_start;
    for byte in text.as_bytes() {
        if cx >= gutter_rect.right() {
            break;
        }
        if let Some(cell) = buf.cell_mut((cx, y)) {
            let s = [*byte];
            if let Ok(ch) = std::str::from_utf8(&s) {
                cell.set_symbol(ch).set_style(style);
            }
        }
        cx = cx.saturating_add(1);
    }
}

/// Splits a logical line into sanitized grapheme cells with expanded tabs and display widths.
fn collect_line_cells<'a>(
    line: &'a str,
    tabstop: usize,
    max_visual_col: Option<usize>,
) -> Vec<GraphemeCell<'a>> {
    let ts = tabstop.max(1);
    let mut cells = Vec::new();
    let mut byte_idx = 0usize;
    let mut grapheme_idx = 0usize;
    let mut vcol = 0usize;

    while byte_idx < line.len() {
        if let Some(limit) = max_visual_col {
            if vcol >= limit {
                break;
            }
        }
        let next_idx = next_grapheme_boundary(line, byte_idx);
        if next_idx <= byte_idx || next_idx > line.len() {
            break;
        }
        let raw = &line[byte_idx..next_idx];
        let is_tab = raw == "\t";
        let (text, width) = if is_tab {
            (Cow::Borrowed("\t"), ts - (vcol % ts))
        } else {
            let clean = sanitize_buffer_grapheme(raw);
            let w = terminal_grapheme_width(clean.as_ref());
            (clean, w)
        };

        cells.push(GraphemeCell {
            grapheme_idx,
            text,
            visual_col: vcol,
            width,
            is_tab,
        });

        vcol = vcol.saturating_add(width);
        grapheme_idx += 1;
        byte_idx = next_idx;
    }

    cells
}

/// Soft-wraps a line's grapheme cells into visual rows of at most `wrap_cols` display cells.
fn wrap_line_cells<'a>(cells: &[GraphemeCell<'a>], wrap_cols: usize) -> Vec<Vec<VisualCell<'a>>> {
    let max_cols = wrap_cols.max(1);
    let mut rows: Vec<Vec<VisualCell<'a>>> = vec![Vec::new()];
    let mut row_col = 0usize;

    for cell in cells {
        let cell_w = cell.width;
        if row_col > 0 && row_col.saturating_add(cell_w) > max_cols {
            rows.push(Vec::new());
            row_col = 0;
        }
        if let Some(current_row) = rows.last_mut() {
            current_row.push(VisualCell {
                grapheme_idx: cell.grapheme_idx,
                text: cell.text.clone(),
                row_col,
                width: cell_w,
                logical_vcol: cell.visual_col,
                is_tab: cell.is_tab,
            });
        }
        row_col = row_col.saturating_add(cell_w);
    }

    rows
}

/// Slices unwrapped grapheme cells to `[scroll_col .. scroll_col + visible_cols)`.
fn slice_unwrapped_cells<'a>(
    cells: &[GraphemeCell<'a>],
    scroll_col: usize,
    visible_cols: usize,
) -> Vec<VisualCell<'a>> {
    let end_col = scroll_col.saturating_add(visible_cols);
    let mut row = Vec::new();
    for cell in cells {
        let cell_end = cell.visual_col.saturating_add(cell.width.max(1));
        if cell_end <= scroll_col {
            continue;
        }
        if cell.visual_col >= end_col {
            break;
        }
        if cell.visual_col < scroll_col {
            // Wide glyph or tab straddles the left scroll boundary: render blank continuation cells.
            let remaining = cell_end.saturating_sub(scroll_col).min(visible_cols);
            row.push(VisualCell {
                grapheme_idx: cell.grapheme_idx,
                text: Cow::Borrowed(" "),
                row_col: 0,
                width: remaining,
                logical_vcol: cell.visual_col,
                is_tab: true,
            });
            continue;
        }
        row.push(VisualCell {
            grapheme_idx: cell.grapheme_idx,
            text: cell.text.clone(),
            row_col: cell.visual_col.saturating_sub(scroll_col),
            width: cell.width,
            logical_vcol: cell.visual_col,
            is_tab: cell.is_tab,
        });
    }
    row
}

/// Buckets syntax [`Span`]s per visible line into `(start_col, end_col, Style)` entries.
fn bucket_syntax_spans(
    spans: &[Span],
    start_line: usize,
    visible_rows: usize,
    style_fn: impl Fn(HighlightGroup) -> Style,
) -> Vec<Vec<(usize, usize, Style)>> {
    let mut buckets: Vec<Vec<(usize, usize, Style)>> = vec![Vec::new(); visible_rows];
    if visible_rows == 0 {
        return buckets;
    }
    let end_line_excl = start_line.saturating_add(visible_rows);

    for span in spans {
        let norm = span.range.normalized();
        if norm.is_empty() {
            continue;
        }
        let style = style_fn(span.group);
        let first = norm.start.line.max(start_line);
        let last = norm.end.line.min(end_line_excl.saturating_sub(1));
        if first > last {
            continue;
        }
        for line_idx in first..=last {
            if line_idx == norm.end.line && norm.end.col_grapheme == 0 {
                continue;
            }
            let col_start = if line_idx == norm.start.line {
                norm.start.col_grapheme
            } else {
                0
            };
            let col_end = if line_idx == norm.end.line {
                norm.end.col_grapheme
            } else {
                usize::MAX
            };
            if col_start < col_end {
                if let Some(bucket) = buckets.get_mut(line_idx.saturating_sub(start_line)) {
                    bucket.push((col_start, col_end, style));
                }
            }
        }
    }

    buckets
}

/// Buckets [`SearchMatch`]es per visible line into `(start_col, end_col)` entries.
fn bucket_search_matches(
    matches: &[SearchMatch],
    start_line: usize,
    visible_rows: usize,
) -> Vec<Vec<(usize, usize)>> {
    let mut buckets: Vec<Vec<(usize, usize)>> = vec![Vec::new(); visible_rows];
    if visible_rows == 0 {
        return buckets;
    }
    let end_line_excl = start_line.saturating_add(visible_rows);

    for m in matches {
        let norm = m.range.normalized();
        if norm.is_empty() {
            continue;
        }
        let first = norm.start.line.max(start_line);
        let last = norm.end.line.min(end_line_excl.saturating_sub(1));
        if first > last {
            continue;
        }
        for line_idx in first..=last {
            if line_idx == norm.end.line && norm.end.col_grapheme == 0 {
                continue;
            }
            let col_start = if line_idx == norm.start.line {
                norm.start.col_grapheme
            } else {
                0
            };
            let col_end = if line_idx == norm.end.line {
                norm.end.col_grapheme
            } else {
                usize::MAX
            };
            if col_start < col_end {
                if let Some(bucket) = buckets.get_mut(line_idx.saturating_sub(start_line)) {
                    bucket.push((col_start, col_end));
                }
            }
        }
    }

    buckets
}

fn syntax_style_at(
    spans: &[(usize, usize, Style)],
    grapheme_idx: usize,
    default_fg: ratatui::style::Color,
) -> Style {
    let mut style = Style::default().fg(default_fg);
    for &(start, end, span_style) in spans {
        if grapheme_idx >= start && grapheme_idx < end {
            style = span_style;
        }
    }
    style
}

fn is_in_search_match(matches: &[(usize, usize)], grapheme_idx: usize) -> bool {
    matches
        .iter()
        .any(|&(start, end)| grapheme_idx >= start && grapheme_idx < end)
}
