//! Inline staged diff buffer overlay and per-hunk review controls for Vimrs.
//!
//! Renders pending [`vimrs_agents::DiffHunk`]s directly inside the active editor viewport:
//! - Translucent red deletion washes + left gutter markers on lines slated for removal
//! - Inline green proposed addition previews anchored immediately below each hunk
//! - Clickable per-hunk **Accept (Alt+Y)** / **Reject (Alt+N)** pills
//! - Slim top-of-pane **Inline Diff Review Bar** with **Accept All (Ctrl+Shift+Y)**,
//!   **Reject All (Ctrl+Shift+N)**, and **Abort (Esc)** controls.

use std::path::PathBuf;

use egui::{Align2, Color32, CornerRadius, FontId, Pos2, Rect, Stroke, StrokeKind, Vec2};
use vimrs::config::Theme;
use vimrs_agents::StagedFileDiff;

use crate::grid::{snap_rect_to_pixels, snap_to_pixel};
use crate::ui_theme::{contrasting_text_color, with_alpha, AiPalette};

/// Maximum proposed addition lines previewed inline per hunk so large diffs stay readable.
const MAX_INLINE_PREVIEW_LINES: usize = 6;
/// Height of the top-of-pane review bar when staged hunks are visible.
const REVIEW_BAR_HEIGHT: f32 = 28.0;

/// User action emitted by [`paint_inline_diff_overlay`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum InlineDiffAction {
    /// No inline diff button was clicked on this frame.
    #[default]
    None,
    /// Accept a single staged hunk (`Alt+Y` or hunk Accept pill).
    AcceptHunk {
        /// File containing the hunk.
        path: PathBuf,
        /// Target hunk ID.
        hunk_id: u64,
    },
    /// Reject and roll back a single staged hunk (`Alt+N` or hunk Reject pill).
    RejectHunk {
        /// File containing the hunk.
        path: PathBuf,
        /// Target hunk ID.
        hunk_id: u64,
    },
    /// Accept all staged hunks across all modified files (`Ctrl+Shift+Y`).
    AcceptAll,
    /// Reject and roll back all staged hunks across all files (`Ctrl+Shift+N`).
    RejectAll,
    /// Abort the currently running agent task (`Ctrl+C` / `Esc`).
    AbortTask,
}

/// Geometry and state inputs for [`paint_inline_diff_overlay`].
pub struct InlineDiffRenderArgs<'a> {
    /// Outer viewport rectangle of the editor window pane.
    pub window_rect: Rect,
    /// Width of the line-number gutter in logical pixels.
    pub gutter_width: f32,
    /// Top visible 0-based buffer line in the window.
    pub scroll_line: usize,
    /// Number of visible text rows in the window.
    pub visible_rows: usize,
    /// Pixel height of a single monospace grid row.
    pub row_height: f32,
    /// Editor monospace font size.
    pub font_size: f32,
    /// Current 0-based cursor line in the active window.
    pub cursor_line: usize,
    /// Active Vimrs theme.
    pub theme: &'a Theme,
    /// Staged diff metadata for the buffer displayed in this window.
    pub staged: &'a StagedFileDiff,
    /// Total staged files across the workspace.
    pub total_staged_files: usize,
    /// Total pending hunks across the workspace.
    pub total_staged_hunks: usize,
    /// `true` when an AI agent loop is actively running.
    pub task_active: bool,
    /// Current pointer hover position, if any.
    pub hover_pos: Option<Pos2>,
    /// Primary mouse click position on this frame, if pressed.
    pub primary_click: Option<Pos2>,
}

/// Output from [`paint_inline_diff_overlay`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InlineDiffRenderResponse {
    /// Interactive review action clicked on this frame.
    pub action: InlineDiffAction,
    /// `true` if the pointer is hovering an interactive diff button.
    pub hovering_clickable: bool,
    /// `true` if the primary click landed inside the review bar or a hunk pill.
    pub consumed_click: bool,
}

/// Paints inline staged diff hunks and the slim review toolbar inside `args.window_rect`.
#[must_use]
pub fn paint_inline_diff_overlay(
    painter: &egui::Painter,
    args: &InlineDiffRenderArgs<'_>,
) -> InlineDiffRenderResponse {
    let mut resp = InlineDiffRenderResponse::default();
    if args.staged.hunks.is_empty() || args.window_rect.width() < 120.0 {
        return resp;
    }

    let palette = AiPalette::from_theme(args.theme);
    let ppp = painter.ctx().pixels_per_point();
    let clip_painter = painter.with_clip_rect(args.window_rect);
    let text_left = snap_to_pixel(args.window_rect.min.x + args.gutter_width, ppp);
    let content_right = args.window_rect.max.x - 6.0;
    let vis_end = args.scroll_line.saturating_add(args.visible_rows);

    let active_hunk_id = args.staged.hunk_near_line(args.cursor_line).map(|h| h.id);

    // 1. Paint per-hunk inline red deletion bands and green addition preview cards.
    for hunk in &args.staged.hunks {
        let hunk_end = hunk.old_end_line().max(hunk.old_start_line.saturating_add(1));
        if hunk_end < args.scroll_line || hunk.old_start_line > vis_end {
            continue;
        }
        let is_focused = active_hunk_id == Some(hunk.id);

        // Highlight baseline lines slated for removal/replacement in soft red.
        if hunk.old_line_count > 0 {
            let start_vis = hunk.old_start_line.max(args.scroll_line);
            let end_vis = hunk.old_end_line().min(vis_end);
            if end_vis > start_vis {
                let y0 = args.window_rect.min.y
                    + (start_vis.saturating_sub(args.scroll_line) as f32) * args.row_height;
                let y1 = args.window_rect.min.y
                    + (end_vis.saturating_sub(args.scroll_line) as f32) * args.row_height;
                let del_rect = snap_rect_to_pixels(
                    Rect::from_min_max(Pos2::new(text_left, y0), Pos2::new(content_right, y1)),
                    ppp,
                );
                clip_painter.rect_filled(
                    del_rect,
                    CornerRadius::ZERO,
                    with_alpha(palette.danger, if palette.is_light { 34 } else { 42 }),
                );
                clip_painter.rect_filled(
                    Rect::from_min_max(
                        Pos2::new(text_left, y0),
                        Pos2::new(text_left + 3.0, y1),
                    ),
                    CornerRadius::ZERO,
                    palette.danger,
                );
                for row in start_vis..end_vis {
                    let row_y = args.window_rect.min.y
                        + (row.saturating_sub(args.scroll_line) as f32) * args.row_height
                        + args.row_height * 0.5;
                    clip_painter.text(
                        Pos2::new(text_left + 6.0, row_y),
                        Align2::LEFT_CENTER,
                        "-",
                        FontId::monospace((args.font_size - 1.0).max(10.0)),
                        palette.diff_del_fg,
                    );
                }
            }
        }

        // Paint inline green addition card + clickable Accept/Reject pills right at the hunk anchor.
        let anchor_row = hunk
            .old_end_line()
            .clamp(args.scroll_line, vis_end.saturating_sub(1));
        let card_top = snap_to_pixel(
            args.window_rect.min.y
                + (anchor_row.saturating_sub(args.scroll_line) as f32) * args.row_height
                + 2.0,
            ppp,
        );
        let preview_count = hunk.added_lines.len().min(MAX_INLINE_PREVIEW_LINES);
        let extra_omitted = hunk.added_lines.len().saturating_sub(preview_count);
        let preview_line_h = (args.row_height * 0.88).max(15.0);
        let header_h = 22.0;
        let body_rows = preview_count + usize::from(extra_omitted > 0);
        let card_h = header_h + (body_rows as f32) * preview_line_h + 6.0;
        let card_w = (content_right - text_left - 8.0).clamp(200.0, 640.0);
        let card_y = card_top.min((args.window_rect.max.y - card_h - 8.0).max(args.window_rect.min.y + REVIEW_BAR_HEIGHT + 4.0));
        let card_rect = snap_rect_to_pixels(
            Rect::from_min_size(Pos2::new(text_left + 6.0, card_y), Vec2::new(card_w, card_h)),
            ppp,
        );

        let border_col = if is_focused {
            palette.success
        } else {
            with_alpha(palette.success, 145)
        };
        let fill_col = if palette.is_light {
            with_alpha(palette.diff_add_bg, 238)
        } else {
            with_alpha(palette.elevated_bg, 238)
        };

        clip_painter.rect_filled(card_rect, CornerRadius::same(6), fill_col);
        clip_painter.rect_filled(
            Rect::from_min_max(
                card_rect.min,
                Pos2::new(card_rect.min.x + 3.0, card_rect.max.y),
            ),
            CornerRadius::same(2),
            palette.success,
        );
        clip_painter.rect_stroke(
            card_rect,
            CornerRadius::same(6),
            Stroke::new(if is_focused { 1.25_f32 } else { 1.0_f32 }, border_col),
            StrokeKind::Inside,
        );

        // Hunk header text + clickable Accept / Reject pills.
        let header_mid_y = card_rect.min.y + header_h * 0.5;
        let header_label = format!(
            "{}  (-{} / +{})",
            hunk.unified_header(),
            hunk.old_line_count,
            hunk.new_line_count
        );
        clip_painter.text(
            Pos2::new(card_rect.min.x + 10.0, header_mid_y),
            Align2::LEFT_CENTER,
            header_label,
            FontId::monospace(10.5),
            palette.text_muted,
        );

        let rej_btn = Rect::from_min_size(
            Pos2::new(card_rect.max.x - 94.0, card_rect.min.y + 3.0),
            Vec2::new(88.0, 17.0),
        );
        let acc_btn = Rect::from_min_size(
            Pos2::new(rej_btn.min.x - 96.0, card_rect.min.y + 3.0),
            Vec2::new(90.0, 17.0),
        );
        if paint_pill_button(
            &clip_painter,
            acc_btn,
            "Accept Alt+Y",
            palette.success,
            contrasting_text_color(palette.success),
            args.hover_pos,
            args.primary_click,
            &mut resp.hovering_clickable,
        ) {
            resp.action = InlineDiffAction::AcceptHunk {
                path: args.staged.path.clone(),
                hunk_id: hunk.id,
            };
            resp.consumed_click = true;
        }
        if paint_pill_button(
            &clip_painter,
            rej_btn,
            "Reject Alt+N",
            palette.danger,
            contrasting_text_color(palette.danger),
            args.hover_pos,
            args.primary_click,
            &mut resp.hovering_clickable,
        ) {
            resp.action = InlineDiffAction::RejectHunk {
                path: args.staged.path.clone(),
                hunk_id: hunk.id,
            };
            resp.consumed_click = true;
        }

        // Render green `+` added lines inside the inline preview card.
        let mut line_y = card_rect.min.y + header_h + 2.0;
        let code_font = FontId::monospace((args.font_size - 1.0).max(10.5));
        for added in hunk.added_lines.iter().take(preview_count) {
            let trimmed = added.trim_end_matches(['\r', '\n']);
            let clipped: String = trimmed.chars().take(92).collect();
            clip_painter.text(
                Pos2::new(card_rect.min.x + 10.0, line_y + preview_line_h * 0.5),
                Align2::LEFT_CENTER,
                format!("+ {clipped}"),
                code_font.clone(),
                palette.diff_add_fg,
            );
            line_y += preview_line_h;
        }
        if extra_omitted > 0 {
            clip_painter.text(
                Pos2::new(card_rect.min.x + 10.0, line_y + preview_line_h * 0.5),
                Align2::LEFT_CENTER,
                format!("... (+{extra_omitted} more line(s))"),
                FontId::proportional(10.0),
                palette.text_muted,
            );
        }
    }

    // 2. Paint slim floating Inline Diff Review Bar pinned at the top-right of the editor pane.
    let bar_w = (args.window_rect.width() - 24.0).clamp(280.0, 560.0);
    let bar_rect = snap_rect_to_pixels(
        Rect::from_min_size(
            Pos2::new(args.window_rect.max.x - bar_w - 10.0, args.window_rect.min.y + 6.0),
            Vec2::new(bar_w, REVIEW_BAR_HEIGHT),
        ),
        ppp,
    );
    if args.primary_click.is_some_and(|p| bar_rect.contains(p)) {
        resp.consumed_click = true;
    }

    clip_painter.rect_filled(
        bar_rect,
        CornerRadius::same(7),
        with_alpha(palette.elevated_bg, 245),
    );
    clip_painter.rect_stroke(
        bar_rect,
        CornerRadius::same(7),
        Stroke::new(1.0_f32, palette.border_strong),
        StrokeKind::Inside,
    );

    let summary = if args.total_staged_files > 1 {
        format!(
            "{} hunk(s) • {} files staged",
            args.total_staged_hunks, args.total_staged_files
        )
    } else {
        format!(
            "{} staged hunk(s) in {}",
            args.staged.hunks.len(),
            args.staged.display_path
        )
    };
    clip_painter.text(
        Pos2::new(bar_rect.min.x + 10.0, bar_rect.center().y),
        Align2::LEFT_CENTER,
        summary,
        FontId::proportional(11.0),
        palette.text_primary,
    );

    let mut cursor_x = bar_rect.max.x - 6.0;
    if args.task_active {
        let abort_rect = Rect::from_min_size(
            Pos2::new(cursor_x - 64.0, bar_rect.min.y + 5.0),
            Vec2::new(64.0, 18.0),
        );
        if paint_pill_button(
            &clip_painter,
            abort_rect,
            "Abort Esc",
            palette.warning,
            contrasting_text_color(palette.warning),
            args.hover_pos,
            args.primary_click,
            &mut resp.hovering_clickable,
        ) {
            resp.action = InlineDiffAction::AbortTask;
            resp.consumed_click = true;
        }
        cursor_x = abort_rect.min.x - 6.0;
    }

    let reject_all_rect = Rect::from_min_size(
        Pos2::new(cursor_x - 74.0, bar_rect.min.y + 5.0),
        Vec2::new(74.0, 18.0),
    );
    if paint_pill_button(
        &clip_painter,
        reject_all_rect,
        "Reject All",
        palette.danger,
        contrasting_text_color(palette.danger),
        args.hover_pos,
        args.primary_click,
        &mut resp.hovering_clickable,
    ) {
        resp.action = InlineDiffAction::RejectAll;
        resp.consumed_click = true;
    }
    cursor_x = reject_all_rect.min.x - 6.0;

    let accept_all_rect = Rect::from_min_size(
        Pos2::new(cursor_x - 76.0, bar_rect.min.y + 5.0),
        Vec2::new(76.0, 18.0),
    );
    if paint_pill_button(
        &clip_painter,
        accept_all_rect,
        "Accept All",
        palette.success,
        contrasting_text_color(palette.success),
        args.hover_pos,
        args.primary_click,
        &mut resp.hovering_clickable,
    ) {
        resp.action = InlineDiffAction::AcceptAll;
        resp.consumed_click = true;
    }

    resp
}

#[allow(clippy::too_many_arguments)]
fn paint_pill_button(
    painter: &egui::Painter,
    rect: Rect,
    label: &str,
    fill: Color32,
    fg: Color32,
    hover_pos: Option<Pos2>,
    primary_click: Option<Pos2>,
    hovering_clickable: &mut bool,
) -> bool {
    let hovered = hover_pos.is_some_and(|p| rect.contains(p));
    if hovered {
        *hovering_clickable = true;
    }
    let bg = if hovered { fill } else { with_alpha(fill, 215) };
    painter.rect_filled(rect, CornerRadius::same(4), bg);
    painter.text(
        rect.center(),
        Align2::CENTER_CENTER,
        label,
        FontId::proportional(10.0),
        fg,
    );
    primary_click.is_some_and(|p| rect.contains(p))
}

#[cfg(test)]
mod tests {
    use vimrs::config::SecurityPolicy;
    use vimrs_agents::{PatchBlock, StagedDiffStore};

    use super::*;

    #[test]
    fn inline_diff_overlay_paints_and_handles_accept_all_click() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("main.rs");
        std::fs::write(&file, "fn main() {\n    println!(\"old\");\n}\n").expect("seed");

        let mut store = StagedDiffStore::new();
        store
            .stage_patch(
                dir.path(),
                "main.rs",
                &[PatchBlock {
                    search: "println!(\"old\");".to_owned(),
                    replace: "println!(\"new\");".to_owned(),
                    replace_all: false,
                }],
                None,
                &SecurityPolicy::default(),
            )
            .expect("stage");
        let staged = store.get(&file).expect("staged entry").clone();

        let ctx = egui::Context::default();
        let theme = Theme::macos_dark();
        let win_rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 500.0));
        // Compute Accept All button center to verify interactive hit-testing.
        let bar_w = (win_rect.width() - 24.0).clamp(280.0, 560.0);
        let bar_max_x = win_rect.max.x - 10.0;
        let accept_all_center = Pos2::new(bar_max_x - 6.0 - 74.0 - 6.0 - 38.0, 6.0 + 14.0);
        let _ = bar_w;

        let mut observed = InlineDiffAction::None;
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let r = paint_inline_diff_overlay(
                    ui.painter(),
                    &InlineDiffRenderArgs {
                        window_rect: win_rect,
                        gutter_width: 48.0,
                        scroll_line: 0,
                        visible_rows: 30,
                        row_height: 20.0,
                        font_size: 14.0,
                        cursor_line: 1,
                        theme: &theme,
                        staged: &staged,
                        total_staged_files: 1,
                        total_staged_hunks: 1,
                        task_active: false,
                        hover_pos: Some(accept_all_center),
                        primary_click: Some(accept_all_center),
                    },
                );
                observed = r.action;
                assert!(r.hovering_clickable);
                assert!(r.consumed_click);
            });
        });

        assert_eq!(observed, InlineDiffAction::AcceptAll);
    }
}
