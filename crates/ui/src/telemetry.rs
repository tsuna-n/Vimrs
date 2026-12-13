//! Lightweight floating Live Telemetry Bar displaying real-time AI loop progress
//! (`Step 3/12 • Patching src/main.rs • 1.4k tok`) and instant `Ctrl+C` / `Esc` cancellation.
//!
//! Renders **zero** draw calls when idle with no staged diffs (0% idle overhead).

use egui::{Align2, CornerRadius, FontId, Pos2, Rect, Stroke, StrokeKind, Vec2};
use vimrs::config::Theme;
use vimrs_agents::AgentTelemetrySnapshot;

use crate::grid::snap_rect_to_pixels;
use crate::ui_theme::{contrasting_text_color, with_alpha, AiPalette};

/// Action emitted when clicking a control inside the Live Telemetry Bar.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TelemetryBarAction {
    /// No click occurred.
    #[default]
    None,
    /// Abort the active AI agent task immediately (`Ctrl+C` / `Esc`).
    AbortTask,
    /// Accept all staged inline diffs (`Ctrl+Shift+Y`).
    AcceptAll,
    /// Reject and roll back all staged inline diffs (`Ctrl+Shift+N`).
    RejectAll,
}

/// Output returned by [`paint_live_telemetry_bar`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TelemetryBarResponse {
    /// Action triggered by a click on the telemetry bar.
    pub action: TelemetryBarAction,
    /// `true` when pointer hovers an interactive control on the telemetry bar.
    pub hovering_clickable: bool,
    /// `true` if a primary click fell within the telemetry bar capsule.
    pub consumed_click: bool,
}

/// Paints the lightweight Live Telemetry Bar anchored bottom-right inside `editor_splits_rect`
/// whenever an agent task is running or staged diffs await review.
#[must_use]
pub fn paint_live_telemetry_bar(
    painter: &egui::Painter,
    editor_splits_rect: Rect,
    snapshot: &AgentTelemetrySnapshot,
    theme: &Theme,
    hover_pos: Option<Pos2>,
    primary_click: Option<Pos2>,
) -> TelemetryBarResponse {
    let mut resp = TelemetryBarResponse::default();
    if !snapshot.active && snapshot.staged_hunks == 0 {
        return resp;
    }
    if editor_splits_rect.width() < 200.0 || editor_splits_rect.height() < 60.0 {
        return resp;
    }

    let label = snapshot.format_bar_label();
    if label.is_empty() {
        return resp;
    }

    let palette = AiPalette::from_theme(theme);
    let ppp = painter.ctx().pixels_per_point();
    let font = FontId::proportional(11.0);
    let galley = painter.layout_no_wrap(label, font.clone(), palette.text_primary);
    let text_w = galley.size().x;

    let action_width = if snapshot.active {
        86.0 // "Abort Ctrl+C"
    } else {
        152.0 // "Accept All" + "Reject All"
    };
    let bar_h = 26.0;
    let bar_w = (26.0 + text_w + 14.0 + action_width + 8.0)
        .min((editor_splits_rect.width() - 20.0).max(180.0));
    let bar_rect = snap_rect_to_pixels(
        Rect::from_min_size(
            Pos2::new(
                editor_splits_rect.max.x - bar_w - 12.0,
                editor_splits_rect.max.y - bar_h - 10.0,
            ),
            Vec2::new(bar_w, bar_h),
        ),
        ppp,
    );

    if primary_click.is_some_and(|p| bar_rect.contains(p)) {
        resp.consumed_click = true;
    }

    let dot_color = if snapshot.diagnostics_count > 0 {
        palette.warning
    } else if snapshot.active {
        palette.accent
    } else {
        palette.success
    };

    painter.rect_filled(
        bar_rect,
        CornerRadius::same(13),
        with_alpha(palette.elevated_bg, 244),
    );
    painter.rect_stroke(
        bar_rect,
        CornerRadius::same(13),
        Stroke::new(1.0_f32, with_alpha(dot_color, 180)),
        StrokeKind::Inside,
    );

    // Status indicator dot + formatted telemetry text.
    painter.circle_filled(
        Pos2::new(bar_rect.min.x + 13.0, bar_rect.center().y),
        4.0,
        dot_color,
    );
    painter.galley(
        Pos2::new(
            bar_rect.min.x + 24.0,
            bar_rect.center().y - galley.size().y * 0.5,
        ),
        galley,
        palette.text_primary,
    );

    if snapshot.active {
        let abort_rect = Rect::from_min_size(
            Pos2::new(bar_rect.max.x - 88.0, bar_rect.min.y + 4.0),
            Vec2::new(82.0, 18.0),
        );
        let hovered = hover_pos.is_some_and(|p| abort_rect.contains(p));
        if hovered {
            resp.hovering_clickable = true;
        }
        painter.rect_filled(
            abort_rect,
            CornerRadius::same(9),
            if hovered {
                palette.danger
            } else {
                with_alpha(palette.danger, 210)
            },
        );
        painter.text(
            abort_rect.center(),
            Align2::CENTER_CENTER,
            "Abort Ctrl+C",
            FontId::proportional(10.0),
            contrasting_text_color(palette.danger),
        );
        if primary_click.is_some_and(|p| abort_rect.contains(p)) {
            resp.action = TelemetryBarAction::AbortTask;
        }
    } else {
        let rej_rect = Rect::from_min_size(
            Pos2::new(bar_rect.max.x - 74.0, bar_rect.min.y + 4.0),
            Vec2::new(68.0, 18.0),
        );
        let acc_rect = Rect::from_min_size(
            Pos2::new(rej_rect.min.x - 76.0, bar_rect.min.y + 4.0),
            Vec2::new(72.0, 18.0),
        );

        let acc_hov = hover_pos.is_some_and(|p| acc_rect.contains(p));
        let rej_hov = hover_pos.is_some_and(|p| rej_rect.contains(p));
        if acc_hov || rej_hov {
            resp.hovering_clickable = true;
        }

        painter.rect_filled(
            acc_rect,
            CornerRadius::same(9),
            if acc_hov {
                palette.success
            } else {
                with_alpha(palette.success, 210)
            },
        );
        painter.text(
            acc_rect.center(),
            Align2::CENTER_CENTER,
            "Accept All",
            FontId::proportional(10.0),
            contrasting_text_color(palette.success),
        );

        painter.rect_filled(
            rej_rect,
            CornerRadius::same(9),
            if rej_hov {
                palette.danger
            } else {
                with_alpha(palette.danger, 210)
            },
        );
        painter.text(
            rej_rect.center(),
            Align2::CENTER_CENTER,
            "Reject All",
            FontId::proportional(10.0),
            contrasting_text_color(palette.danger),
        );

        if primary_click.is_some_and(|p| acc_rect.contains(p)) {
            resp.action = TelemetryBarAction::AcceptAll;
        } else if primary_click.is_some_and(|p| rej_rect.contains(p)) {
            resp.action = TelemetryBarAction::RejectAll;
        }
    }

    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn telemetry_bar_renders_active_progress_and_handles_abort_click() {
        let snap = AgentTelemetrySnapshot {
            active: true,
            step: 3,
            max_steps: 12,
            active_tool: Some("Patching src/main.rs".to_owned()),
            prompt_tokens: 1_000,
            completion_tokens: 400,
            staged_files: 1,
            staged_hunks: 2,
            diagnostics_count: 0,
            cancelled: false,
        };
        assert_eq!(
            snap.format_bar_label(),
            "Step 3/12 • Patching src/main.rs • 1.4k tok"
        );

        let ctx = egui::Context::default();
        let theme = Theme::macos_dark();
        let rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 500.0));
        let abort_center = Pos2::new(rect.max.x - 12.0 - 47.0, rect.max.y - 10.0 - 13.0);

        let mut action = TelemetryBarAction::None;
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let idle = paint_live_telemetry_bar(
                    ui.painter(),
                    rect,
                    &AgentTelemetrySnapshot::default(),
                    &theme,
                    None,
                    None,
                );
                assert_eq!(idle.action, TelemetryBarAction::None);
                assert!(!idle.consumed_click);

                let active_resp = paint_live_telemetry_bar(
                    ui.painter(),
                    rect,
                    &snap,
                    &theme,
                    Some(abort_center),
                    Some(abort_center),
                );
                action = active_resp.action;
                assert!(active_resp.hovering_clickable);
                assert!(active_resp.consumed_click);
            });
        });

        assert_eq!(action, TelemetryBarAction::AbortTask);
    }
}
