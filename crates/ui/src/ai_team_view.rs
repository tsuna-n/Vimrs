//! Docked right drawer, expanded workspace shell, compact header, Quick-Start onboarding card,
//! Team Roster tab, and Tasks/Worktrees tab for the Vimrs AI Team panel.
//!
//! Styled strictly with [`crate::ui_theme::AiPalette`] and vector SF-Symbol icons from
//! [`crate::icons`] so both `macos-dark` and `macos-light` themes render crisply without emojis.

use egui::{Color32, CornerRadius, Margin, Pos2, Rect, RichText, Stroke, Vec2};
use vimrs_agents::{
    OfficialProvider, PauseReason, ProviderReadiness, SafetyLevel, TeamMode, TeamPresetId,
};

use crate::agents_panel::ai_team_chat::show_chat_tab;
use crate::agents_panel::skills_ui::show_skills_tab;
use crate::agents_panel::{
    parse_hex_color32, AiTeamAction, AiTeamController, AiTeamOverlay, AiTeamTab,
    MemberRuntimeStatus, NewTeamWizard, PlanItemStatus,
};
use crate::icons;
use crate::ui_theme::{
    card_frame, contrasting_text_color, elevated_frame, icon_button, member_text_color, pill_badge,
    section_header, segmented_tabs, status_dot, with_alpha, AiPalette,
};

/// Default width (in logical points) for the docked right AI Team drawer.
pub const DEFAULT_DRAWER_WIDTH: f32 = 440.0;
/// Minimum width (in logical points) when resizing the docked right drawer.
pub const MIN_DRAWER_WIDTH: f32 = 340.0;
/// Maximum width (in logical points) when resizing the docked right drawer.
pub const MAX_DRAWER_WIDTH: f32 = 720.0;
/// Minimum width (in logical points) reserved for the code editor beside a docked drawer.
pub const MIN_EDITOR_WIDTH: f32 = 240.0;

/// Computes the clamped docked drawer width so the editor retains at least [`MIN_EDITOR_WIDTH`]
/// whenever the window is wide enough, preventing the drawer from starving or overlapping 100%
/// of the editor viewport on narrow windows.
#[must_use]
pub fn compute_docked_drawer_width(preferred: f32, workspace_width: f32) -> f32 {
    if workspace_width <= 0.0 {
        return 0.0;
    }
    let avail_for_drawer = (workspace_width - MIN_EDITOR_WIDTH).max(0.0);
    let proportional_cap = (workspace_width * 0.65).min(MAX_DRAWER_WIDTH);
    let max_allowed = if avail_for_drawer >= 180.0 {
        proportional_cap.min(avail_for_drawer)
    } else {
        proportional_cap
            .min((workspace_width * 0.65).max(160.0))
            .min(workspace_width)
    };
    let min_allowed = MIN_DRAWER_WIDTH.min(max_allowed);
    preferred.clamp(min_allowed, max_allowed)
}

/// Renders the main AI Team panel either as a docked right drawer or an expanded workspace.
pub(crate) fn show_panel_shell(
    ctrl: &mut AiTeamController,
    ctx: &egui::Context,
    workspace_rect: Rect,
    palette: &AiPalette,
) -> Option<AiTeamAction> {
    let mut action: Option<AiTeamAction> = None;

    let panel_rect = if ctrl.is_docked() {
        let width = compute_docked_drawer_width(ctrl.drawer_width_px, workspace_rect.width());
        ctrl.rendered_drawer_width_px = Some(width);
        Rect::from_min_max(
            Pos2::new(
                (workspace_rect.max.x - width).max(workspace_rect.min.x),
                workspace_rect.min.y,
            ),
            workspace_rect.max,
        )
    } else {
        ctrl.rendered_drawer_width_px = None;
        workspace_rect
    };

    ctrl.last_panel_rect = Some(panel_rect);

    // Track drawer focus cleanly so docked side-by-side editing can click back into the editor.
    let pointer_pressed_pos = ctx.input(|i| {
        if i.pointer.primary_pressed() {
            i.pointer.interact_pos()
        } else {
            None
        }
    });
    if let Some(pos) = pointer_pressed_pos {
        if panel_rect.contains(pos) {
            ctrl.drawer_focused = true;
        } else if ctrl.is_docked() && matches!(ctrl.overlay, AiTeamOverlay::None) {
            ctrl.drawer_focused = false;
            ctrl.team_switcher_open = false;
            ctrl.target_menu_open = false;
        }
    }

    // Left-edge drag resize handle + subtle vertical drag-grip pill when docked.
    if ctrl.is_docked() {
        let handle_rect = Rect::from_min_max(
            Pos2::new(panel_rect.min.x - 4.0, panel_rect.min.y),
            Pos2::new(panel_rect.min.x + 4.0, panel_rect.max.y),
        );
        let handle_area = egui::Area::new(egui::Id::new("ai_team_drawer_resize_handle"))
            .order(egui::Order::Foreground)
            .fixed_pos(handle_rect.min)
            .show(ctx, |ui| {
                let (rect, resp) = ui.allocate_exact_size(handle_rect.size(), egui::Sense::drag());
                let active_edge = resp.hovered() || resp.dragged();
                if active_edge {
                    ctx.set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
                    ui.painter().vline(
                        rect.center().x,
                        rect.y_range(),
                        Stroke::new(2.0_f32, with_alpha(palette.accent, 190)),
                    );
                }
                let grip_color = if active_edge {
                    palette.accent
                } else {
                    with_alpha(palette.text_muted, 115)
                };
                let grip_rect = Rect::from_center_size(rect.center(), Vec2::new(6.0, 32.0));
                icons::paint_drag_grip(ui.painter(), grip_rect, grip_color);
                if resp.dragged() {
                    let delta_x = resp.drag_delta().x;
                    let max_drag = (workspace_rect.width() - MIN_EDITOR_WIDTH)
                        .clamp(MIN_DRAWER_WIDTH, MAX_DRAWER_WIDTH);
                    ctrl.drawer_width_px = (ctrl.drawer_width_px - delta_x)
                        .clamp(MIN_DRAWER_WIDTH.min(max_drag), max_drag);
                }
            });
        let _ = handle_area;
    }

    let shell_stroke = if ctrl.drawer_focused && ctrl.is_docked() {
        Stroke::new(1.5_f32, palette.accent)
    } else {
        Stroke::new(1.0_f32, palette.border_strong)
    };

    egui::Area::new(egui::Id::new("ai_team_main_shell"))
        .order(egui::Order::Middle)
        .fixed_pos(panel_rect.min)
        .show(ctx, |ui| {
            ui.set_min_size(panel_rect.size());
            ui.set_max_size(panel_rect.size());

            egui::Frame::NONE
                .fill(palette.surface_bg)
                .stroke(shell_stroke)
                .shadow(if ctrl.is_docked() {
                    egui::Shadow {
                        offset: [-4, 0],
                        blur: 14,
                        spread: 0,
                        color: palette.shadow_color,
                    }
                } else {
                    egui::Shadow::NONE
                })
                .inner_margin(Margin::same(0))
                .show(ui, |ui| {
                    ui.set_min_size(panel_rect.size());
                    ui.set_max_size(panel_rect.size());

                    // 1. Compact Header (36px)
                    let header_resp = egui::TopBottomPanel::top("ai_team_compact_header")
                        .frame(
                            egui::Frame::NONE
                                .fill(palette.elevated_bg)
                                .inner_margin(Margin::symmetric(10, 6)),
                        )
                        .show_separator_line(true)
                        .show_inside(ui, |ui| show_compact_header(ctrl, ctx, ui, palette));
                    let _ = header_resp;

                    // Optional transient status toast bar
                    if let Some(notice) = ctrl.status_notice.clone() {
                        egui::TopBottomPanel::top("ai_team_status_toast")
                            .frame(
                                egui::Frame::NONE
                                    .fill(palette.accent_soft)
                                    .inner_margin(Margin::symmetric(10, 4)),
                            )
                            .show_separator_line(true)
                            .show_inside(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new(&notice).size(11.0).color(palette.accent_fg),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if icon_button(
                                                ui,
                                                palette,
                                                false,
                                                "Dismiss",
                                                icons::paint_close_icon,
                                            )
                                            .clicked()
                                            {
                                                ctrl.status_notice = None;
                                            }
                                        },
                                    );
                                });
                            });
                    }

                    // 2. Adaptive Body: 3-column layout when expanded & >= 960px, tabbed layout otherwise.
                    let wide_expanded = !ctrl.is_docked() && panel_rect.width() >= 960.0;
                    if wide_expanded {
                        let body_act = show_expanded_three_column_body(ctrl, ctx, ui, palette);
                        if body_act.is_some() {
                            action = body_act;
                        }
                    } else {
                        // Sub-navigation segmented tabs: Chat · Team · Skills · Tasks
                        egui::TopBottomPanel::top("ai_team_sub_nav_tabs")
                            .frame(
                                egui::Frame::NONE
                                    .fill(palette.surface_bg)
                                    .inner_margin(Margin::symmetric(10, 6)),
                            )
                            .show_separator_line(true)
                            .show_inside(ui, |ui| {
                                show_sub_nav_tabs(ctrl, ui, palette);
                            });

                        let tab_act = egui::CentralPanel::default()
                            .frame(
                                egui::Frame::NONE
                                    .fill(palette.surface_bg)
                                    .inner_margin(Margin::symmetric(10, 8)),
                            )
                            .show_inside(ui, |ui| match ctrl.active_tab {
                                AiTeamTab::Chat => show_chat_tab(ctrl, ctx, ui, palette, true),
                                AiTeamTab::Team => {
                                    show_team_tab(ctrl, ctx, ui, palette);
                                    None
                                }
                                AiTeamTab::Skills => show_skills_tab(ctrl, ctx, ui, palette),
                                AiTeamTab::Tasks => {
                                    show_tasks_tab(ctrl, ui, palette);
                                    None
                                }
                            })
                            .inner;
                        if tab_act.is_some() {
                            action = tab_act;
                        }
                    }
                });
        });

    // Team Switcher Popover (anchored under header switcher button)
    if ctrl.team_switcher_open {
        show_team_switcher_popover(ctrl, ctx, panel_rect, palette);
    }

    action
}

fn show_compact_header(
    ctrl: &mut AiTeamController,
    ctx: &egui::Context,
    ui: &mut egui::Ui,
    palette: &AiPalette,
) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;

        // Team icon + switcher button with crisp vector chevron
        let (ic_rect, _) = ui.allocate_exact_size(Vec2::splat(16.0), egui::Sense::hover());
        icons::paint_ai_team_icon(ui.painter(), ic_rect, palette.accent_fg);

        let name_galley = ui.painter().layout_no_wrap(
            ctrl.team.name.clone(),
            egui::FontId::proportional(12.5),
            palette.text_primary,
        );
        let btn_size = Vec2::new((name_galley.size().x + 28.0).clamp(72.0, 190.0), 24.0);
        let (sw_rect, sw_resp) = ui.allocate_exact_size(btn_size, egui::Sense::click());
        if ui.is_rect_visible(sw_rect) {
            let fill = if ctrl.team_switcher_open {
                palette.pill_active_bg
            } else if sw_resp.hovered() {
                palette.hover_bg
            } else {
                palette.pill_bg
            };
            let border = if ctrl.team_switcher_open {
                with_alpha(palette.accent, 140)
            } else {
                palette.border
            };
            let painter = ui.painter();
            painter.rect_filled(sw_rect, CornerRadius::same(7), fill);
            painter.rect_stroke(
                sw_rect,
                CornerRadius::same(7),
                Stroke::new(1.0_f32, border),
                egui::StrokeKind::Inside,
            );
            let text_clip = painter.with_clip_rect(Rect::from_min_max(
                Pos2::new(sw_rect.min.x + 8.0, sw_rect.min.y),
                Pos2::new(sw_rect.max.x - 18.0, sw_rect.max.y),
            ));
            let text_color = if ctrl.team_switcher_open {
                palette.accent_fg
            } else {
                palette.text_primary
            };
            text_clip.galley(
                Pos2::new(
                    sw_rect.min.x + 8.0,
                    sw_rect.center().y - name_galley.size().y * 0.5,
                ),
                name_galley,
                text_color,
            );
            icons::paint_chevron_icon(
                painter,
                Pos2::new(sw_rect.max.x - 10.0, sw_rect.center().y),
                true,
                if ctrl.team_switcher_open {
                    palette.accent_fg
                } else {
                    palette.text_secondary
                },
            );
        }
        if sw_resp.hovered() {
            ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        ctrl.team_switcher_anchor = Some(sw_rect);
        let switcher_resp =
            sw_resp.on_hover_text("Switch team, apply quick-start preset, or create new team");
        if switcher_resp.clicked() {
            ctrl.team_switcher_open = !ctrl.team_switcher_open;
            if ctrl.team_switcher_open {
                ctrl.refresh_discovered_teams();
            }
        }

        // Right-aligned controls: Close, Menu, Expand/Dock, Stop
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 4.0;

            if icon_button(ui, palette, false, "Close AI Team", icons::paint_close_icon).clicked() {
                ctrl.workspace_open = false;
                ctrl.drawer_focused = false;
                ctrl.rendered_drawer_width_px = None;
                ctrl.team_switcher_open = false;
                ctrl.target_menu_open = false;
            }

            let menu_btn_resp = icon_button(
                ui,
                palette,
                ctrl.menu_open,
                "AI Team menu, Code Assist & Safe Mode",
                icons::paint_settings_icon,
            );
            if menu_btn_resp.clicked() {
                ctrl.menu_open = !ctrl.menu_open;
                ctrl.header_menu_anchor = if ctrl.menu_open {
                    Some(menu_btn_resp.rect)
                } else {
                    None
                };
            }

            let expand_tip = if ctrl.is_docked() {
                "Expand to full workspace"
            } else {
                "Dock as right drawer"
            };
            let expand_resp = if ctrl.is_docked() {
                icon_button(ui, palette, false, expand_tip, icons::paint_expand_icon)
            } else {
                icon_button(ui, palette, true, expand_tip, icons::paint_collapse_icon)
            };
            if expand_resp.clicked() {
                let next_docked = !ctrl.is_docked();
                ctrl.set_docked(next_docked);
            }

            // Stop button (red when active)
            if ctrl.is_running {
                let stop_btn = ui
                    .add(
                        egui::Button::new(
                            RichText::new("Stop")
                                .strong()
                                .size(11.0)
                                .color(contrasting_text_color(palette.danger)),
                        )
                        .fill(palette.danger)
                        .corner_radius(CornerRadius::same(6)),
                    )
                    .on_hover_text("Stop All active agent turns (/stop)");
                if stop_btn.clicked() {
                    ctrl.stop_all();
                }
            }
        });
    });

    ui.add_space(4.0);

    // Compact Mode segmented control row
    ui.horizontal(|ui| {
        let mut mode = ctrl.team.mode;
        let items = [
            (TeamMode::Chat, "Chat"),
            (TeamMode::Lead, "Lead"),
            (TeamMode::Debate, "Debate"),
            (TeamMode::Parallel, "Parallel"),
            (TeamMode::StructuredPipeline, "Pipeline"),
        ];
        if segmented_tabs(ui, palette, &mut mode, &items) {
            ctrl.set_team_mode(mode);
        }

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let connected_count = ctrl.connected_member_count();
            let total_count = ctrl.team.members.len();
            let (badge_fill, badge_fg) = if connected_count > 0 {
                (with_alpha(palette.success, 28), palette.success)
            } else {
                (palette.pill_bg, palette.text_muted)
            };
            pill_badge(
                ui,
                &format!("{connected_count}/{total_count} online"),
                badge_fill,
                badge_fg,
            );
            let _ = ctx;
        });
    });
}

fn show_sub_nav_tabs(ctrl: &mut AiTeamController, ui: &mut egui::Ui, palette: &AiPalette) {
    let mut tab = ctrl.active_tab;
    let items = [
        (AiTeamTab::Chat, "Chat"),
        (AiTeamTab::Team, "Team"),
        (AiTeamTab::Skills, "Skills"),
        (AiTeamTab::Tasks, "Tasks"),
    ];
    ui.horizontal(|ui| {
        if segmented_tabs(ui, palette, &mut tab, &items) {
            ctrl.active_tab = tab;
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if !ctrl.skills_ui.pinned_skills.is_empty() {
                pill_badge(
                    ui,
                    &format!("{} active", ctrl.skills_ui.pinned_skills.len()),
                    palette.accent_soft,
                    palette.accent_fg,
                );
            }
            if ctrl.has_pending_permission() {
                pill_badge(
                    ui,
                    &format!("{} perm", ctrl.pending_permission_count()),
                    with_alpha(palette.warning, 35),
                    palette.warning,
                );
            }
        });
    });
}

fn show_expanded_three_column_body(
    ctrl: &mut AiTeamController,
    ctx: &egui::Context,
    ui: &mut egui::Ui,
    palette: &AiPalette,
) -> Option<AiTeamAction> {
    let mut action: Option<AiTeamAction> = None;

    // Left 220px: Channels + Quick Roster + Pinned Skills
    egui::SidePanel::left("ai_team_expanded_left_col")
        .exact_width(220.0)
        .resizable(false)
        .frame(
            egui::Frame::NONE
                .fill(palette.elevated_bg)
                .inner_margin(Margin::same(10)),
        )
        .show_inside(ui, |ui| {
            section_header(ui, "Channels", None, palette);
            ui.add_space(4.0);
            let channels: Vec<(String, String)> = ctrl
                .team
                .channels
                .iter()
                .map(|c| (c.normalized_name().to_string(), c.description.clone()))
                .collect();
            let active_ch = ctrl.active_channel.clone();
            for (ch, desc) in channels {
                let selected = ch.eq_ignore_ascii_case(&active_ch);
                let resp = ui
                    .add(
                        egui::Button::new(RichText::new(format!("#{ch}")).size(12.0).color(
                            if selected {
                                palette.accent_fg
                            } else {
                                palette.text_primary
                            },
                        ))
                        .min_size(Vec2::new(ui.available_width(), 24.0))
                        .fill(if selected {
                            palette.pill_active_bg
                        } else {
                            Color32::TRANSPARENT
                        })
                        .stroke(Stroke::NONE)
                        .corner_radius(CornerRadius::same(6)),
                    )
                    .on_hover_text(desc);
                if resp.clicked() {
                    ctrl.select_channel(&ch);
                }
            }

            ui.add_space(10.0);
            ui.separator();
            ui.add_space(8.0);

            section_header(ui, "Teammates", None, palette);
            ui.add_space(4.0);
            let members: Vec<(String, String, Color32, MemberRuntimeStatus)> = ctrl
                .team
                .members
                .iter()
                .map(|m| {
                    let st = ctrl
                        .member_status
                        .get(&m.name.to_lowercase())
                        .cloned()
                        .unwrap_or(MemberRuntimeStatus::Disconnected);
                    (
                        m.name.clone(),
                        m.role.clone(),
                        parse_hex_color32(&m.color).map_or(palette.accent_fg, |c| {
                            member_text_color(c, palette.is_light)
                        }),
                        st,
                    )
                })
                .collect();

            for (name, role, color, st) in members {
                let (dot_color, pulsing) = status_dot_style(&st, palette);
                ui.horizontal(|ui| {
                    status_dot(ui, dot_color, pulsing);
                    ui.label(RichText::new(&name).strong().size(11.5).color(color));
                    ui.label(RichText::new(&role).size(10.5).color(palette.text_muted));
                });
                ui.add_space(2.0);
            }

            ui.add_space(8.0);
            if ui
                .add(
                    egui::Button::new(
                        RichText::new("Connect All")
                            .size(11.5)
                            .strong()
                            .color(palette.accent_fg),
                    )
                    .min_size(Vec2::new(ui.available_width(), 26.0))
                    .fill(palette.accent_soft)
                    .stroke(Stroke::new(1.0_f32, with_alpha(palette.accent, 110)))
                    .corner_radius(CornerRadius::same(7)),
                )
                .clicked()
            {
                ctrl.connect_all_members(ctx);
            }
        });

    // Right 300px: Inspector tabs (Team · Skills · Tasks)
    let right_act = egui::SidePanel::right("ai_team_expanded_right_col")
        .exact_width(300.0)
        .resizable(false)
        .frame(
            egui::Frame::NONE
                .fill(palette.elevated_bg)
                .inner_margin(Margin::same(10)),
        )
        .show_inside(ui, |ui| {
            let mut inspector_tab = match ctrl.active_tab {
                AiTeamTab::Chat => AiTeamTab::Skills,
                other => other,
            };
            let items = [
                (AiTeamTab::Team, "Team"),
                (AiTeamTab::Skills, "Skills"),
                (AiTeamTab::Tasks, "Tasks"),
            ];
            if segmented_tabs(ui, palette, &mut inspector_tab, &items) {
                ctrl.active_tab = inspector_tab;
            }
            ui.add_space(8.0);
            match inspector_tab {
                AiTeamTab::Team => {
                    show_team_tab(ctrl, ctx, ui, palette);
                    None
                }
                AiTeamTab::Skills | AiTeamTab::Chat => show_skills_tab(ctrl, ctx, ui, palette),
                AiTeamTab::Tasks => {
                    show_tasks_tab(ctrl, ui, palette);
                    None
                }
            }
        })
        .inner;
    if right_act.is_some() {
        action = right_act;
    }

    // Center: Chat stream + bottom composer
    let center_act = egui::CentralPanel::default()
        .frame(
            egui::Frame::NONE
                .fill(palette.surface_bg)
                .inner_margin(Margin::same(10)),
        )
        .show_inside(ui, |ui| show_chat_tab(ctrl, ctx, ui, palette, false))
        .inner;
    if center_act.is_some() {
        action = center_act;
    }

    action
}

/// Renders the Quick-Start onboarding card shown when the active channel has no messages yet.
pub(crate) fn show_quick_start_card(
    ctrl: &mut AiTeamController,
    ctx: &egui::Context,
    ui: &mut egui::Ui,
    palette: &AiPalette,
) {
    let card_inner_w = (ui.available_width() - 24.0).max(160.0);
    card_frame(palette).show(ui, |ui| {
        ui.set_width(card_inner_w);
        ui.set_max_width(card_inner_w);

        // Hero header
        ui.horizontal(|ui| {
            let (sp_rect, _) = ui.allocate_exact_size(Vec2::splat(18.0), egui::Sense::hover());
            icons::paint_sparkle_icon(ui.painter(), sp_rect, palette.accent);
            ui.label(
                RichText::new("AI Team Quick Start")
                    .strong()
                    .size(14.5)
                    .color(palette.text_primary),
            );
        });
        ui.add_space(3.0);
        ui.add(
            egui::Label::new(
                RichText::new(
                    "Pick a 1-click preset built from your locally installed CLIs, or start typing below to auto-connect.",
                )
                .size(11.5)
                .color(palette.text_secondary),
            )
            .wrap(),
        );

        ui.add_space(8.0);

        // Detected Local CLIs row
        ui.label(
            RichText::new("DETECTED LOCAL CLIS")
                .size(10.0)
                .strong()
                .color(palette.text_muted),
        );
        ui.add_space(4.0);
        let detected_snapshot = ctrl.detected_providers.clone();
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(6.0, 5.0);
            for det in &detected_snapshot {
                let (dot_color, badge_color) = match det.readiness() {
                    ProviderReadiness::Ready => (palette.success, palette.success),
                    ProviderReadiness::NeedsApiKey => (palette.warning, palette.warning),
                    ProviderReadiness::PolicyBlocked => (palette.danger, palette.danger),
                    ProviderReadiness::NotInstalled => (palette.text_muted, palette.text_muted),
                };
                let badge_text = det.status_label();
                let hover_note = det
                    .readiness_reason()
                    .unwrap_or_else(|| det.policy_note.clone());
                egui::Frame::NONE
                    .fill(palette.pill_bg)
                    .stroke(Stroke::new(1.0_f32, palette.border))
                    .corner_radius(CornerRadius::same(7))
                    .inner_margin(Margin::symmetric(7, 4))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            status_dot(ui, dot_color, false);
                            ui.label(
                                RichText::new(det.provider.binary_name())
                                    .strong()
                                    .size(11.0)
                                    .color(palette.text_primary),
                            );
                            ui.label(RichText::new(badge_text).size(10.0).color(badge_color));
                        });
                    })
                    .response
                    .on_hover_text(hover_note);
            }
        });

        ui.add_space(10.0);

        // 1-Click Presets
        ui.label(
            RichText::new("1-CLICK PRESETS")
                .size(10.0)
                .strong()
                .color(palette.text_muted),
        );
        ui.add_space(4.0);

        let quick_presets = [
            TeamPresetId::SmartAuto,
            TeamPresetId::QuickSolo,
            TeamPresetId::BugfixReview,
            TeamPresetId::ParallelBrainstorm,
        ];
        let mut chosen_preset: Option<TeamPresetId> = None;

        for preset in quick_presets {
            let is_current = ctrl.team.name == preset.slug();
            let frame_fill = if is_current {
                palette.accent_soft
            } else {
                palette.elevated_bg
            };
            let frame_border = if is_current {
                with_alpha(palette.accent, 140)
            } else {
                palette.border
            };

            let preset_inner_w = (card_inner_w - 18.0).max(140.0);
            let resp = egui::Frame::NONE
                .fill(frame_fill)
                .stroke(Stroke::new(1.0_f32, frame_border))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::symmetric(9, 7))
                .show(ui, |ui| {
                    ui.set_width(preset_inner_w);
                    ui.set_max_width(preset_inner_w);
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(preset.title())
                                .strong()
                                .size(12.0)
                                .color(palette.text_primary),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            pill_badge(
                                ui,
                                preset.default_mode().as_str(),
                                palette.pill_bg,
                                palette.text_muted,
                            );
                        });
                    });
                    ui.add(
                        egui::Label::new(
                            RichText::new(preset.subtitle())
                                .size(11.0)
                                .color(palette.text_secondary),
                        )
                        .wrap(),
                    );
                })
                .response
                .interact(egui::Sense::click());
            if resp.clicked() {
                chosen_preset = Some(preset);
            }
            ui.add_space(4.0);
        }

        if let Some(preset) = chosen_preset {
            ctrl.apply_quick_start_preset(preset, Some(ctx));
        }

        ui.add_space(6.0);

        // Bottom actions row
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
            if ui
                .add(
                    egui::Button::new(
                        RichText::new("Connect All")
                            .strong()
                            .size(11.5)
                            .color(palette.accent_text),
                    )
                    .fill(palette.accent)
                    .corner_radius(CornerRadius::same(7)),
                )
                .clicked()
            {
                ctrl.connect_all_members(ctx);
            }

            if ui
                .add(
                    egui::Button::new(
                        RichText::new("Custom Wizard")
                            .size(11.5)
                            .color(palette.text_primary),
                    )
                    .fill(palette.pill_bg)
                    .stroke(Stroke::new(1.0_f32, palette.border))
                    .corner_radius(CornerRadius::same(7)),
                )
                .clicked()
            {
                ctrl.wizard = NewTeamWizard::default();
                ctrl.overlay = AiTeamOverlay::NewTeamWizard;
            }

            if ui
                .add(
                    egui::Button::new(
                        RichText::new(format!("Local Skills ({})", ctrl.skills.len()))
                            .size(11.5)
                            .color(palette.accent_fg),
                    )
                    .fill(palette.accent_soft)
                    .stroke(Stroke::new(1.0_f32, with_alpha(palette.accent, 100)))
                    .corner_radius(CornerRadius::same(7)),
                )
                .clicked()
            {
                ctrl.active_tab = AiTeamTab::Skills;
            }
        });
    });
}

fn show_team_tab(
    ctrl: &mut AiTeamController,
    ctx: &egui::Context,
    ui: &mut egui::Ui,
    palette: &AiPalette,
) {
    ui.horizontal(|ui| {
        ui.label(
            RichText::new("Team Roster")
                .strong()
                .size(13.5)
                .color(palette.text_primary),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            if icon_button(
                ui,
                palette,
                false,
                "Re-scan installed local CLIs on PATH",
                icons::paint_refresh_icon,
            )
            .clicked()
            {
                ctrl.refresh_detected_providers();
                let ready = ctrl
                    .detected_providers
                    .iter()
                    .filter(|d| d.is_ready_for_orchestration())
                    .count();
                ctrl.set_status_notice(format!("Re-scanned CLIs: {ready} ready on PATH"));
            }

            if ui
                .add(
                    egui::Button::new(
                        RichText::new("Save Team")
                            .size(11.0)
                            .color(palette.text_primary),
                    )
                    .fill(palette.pill_bg)
                    .stroke(Stroke::new(1.0_f32, palette.border))
                    .corner_radius(CornerRadius::same(6)),
                )
                .on_hover_text("Save current team to .agents/teams/<name>.toml")
                .clicked()
            {
                ctrl.save_current_team();
            }
        });
    });

    ui.add_space(4.0);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
        if ui
            .add(
                egui::Button::new(
                    RichText::new("Connect All")
                        .strong()
                        .size(11.0)
                        .color(palette.accent_text),
                )
                .fill(palette.accent)
                .corner_radius(CornerRadius::same(6)),
            )
            .clicked()
        {
            ctrl.connect_all_members(ctx);
        }

        if ui
            .add(
                egui::Button::new(
                    RichText::new("+ Add Teammate")
                        .size(11.0)
                        .color(palette.accent_fg),
                )
                .fill(palette.accent_soft)
                .stroke(Stroke::new(1.0_f32, with_alpha(palette.accent, 100)))
                .corner_radius(CornerRadius::same(6)),
            )
            .clicked()
        {
            ctrl.overlay = AiTeamOverlay::AddTeammate;
        }
    });

    ui.add_space(6.0);

    egui::ScrollArea::vertical()
        .id_salt("ai_team_roster_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            struct RosterCardView {
                name: String,
                role: String,
                cmd: String,
                auth: String,
                color: Color32,
                is_lead: bool,
                installed: bool,
                status: MemberRuntimeStatus,
                wt_branch: Option<String>,
            }
            let total_members = ctrl.team.members.len();
            let member_cards: Vec<RosterCardView> = ctrl
                .team
                .members
                .iter()
                .map(|m| {
                    let status = ctrl
                        .member_status
                        .get(&m.name.to_lowercase())
                        .cloned()
                        .unwrap_or(MemberRuntimeStatus::Disconnected);
                    let installed = ctrl.is_member_cli_installed(m);
                    let wt_branch = ctrl
                        .active_worktrees
                        .get(&m.name.to_lowercase())
                        .map(|w| w.branch.clone());
                    let color = parse_hex_color32(&m.color).map_or(palette.accent_fg, |c| {
                        member_text_color(c, palette.is_light)
                    });
                    RosterCardView {
                        name: m.name.clone(),
                        role: m.role.clone(),
                        cmd: m.command.clone(),
                        auth: m.auth.to_string(),
                        color,
                        is_lead: m.is_lead,
                        installed,
                        status,
                        wt_branch,
                    }
                })
                .collect();

            let mut connect_target: Option<String> = None;
            let mut disconnect_target: Option<String> = None;
            let mut mention_target: Option<String> = None;
            let mut remove_target: Option<String> = None;

            for RosterCardView {
                name,
                role,
                cmd,
                auth,
                color,
                is_lead,
                installed,
                status: st,
                wt_branch,
            } in member_cards
            {
                let (dot_color, pulsing) = status_dot_style(&st, palette);
                card_frame(palette).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        status_dot(ui, dot_color, pulsing);
                        ui.label(
                            RichText::new(format!("@{name}"))
                                .strong()
                                .size(12.5)
                                .color(color),
                        );
                        if is_lead {
                            pill_badge(ui, "Lead", palette.accent_soft, palette.accent_fg);
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let (cli_fill, cli_fg, cli_text) = if installed {
                                (
                                    with_alpha(palette.success, 28),
                                    palette.success,
                                    "CLI Ready",
                                )
                            } else {
                                (
                                    with_alpha(palette.warning, 30),
                                    palette.warning,
                                    "Missing CLI",
                                )
                            };
                            pill_badge(ui, cli_text, cli_fill, cli_fg);
                        });
                    });

                    ui.add_space(2.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(&role)
                                .size(11.5)
                                .color(palette.text_secondary),
                        );
                        ui.label(
                            RichText::new(format!("({cmd} · {auth})"))
                                .monospace()
                                .size(10.5)
                                .color(palette.text_muted),
                        );
                    });

                    if let Some(branch) = wt_branch {
                        ui.add_space(2.0);
                        pill_badge(
                            ui,
                            &format!("worktree: {branch}"),
                            palette.pill_bg,
                            palette.text_muted,
                        );
                    }

                    if let MemberRuntimeStatus::Error(err) = &st {
                        ui.add_space(3.0);
                        ui.label(RichText::new(err).size(10.5).color(palette.danger));
                    }

                    ui.add_space(6.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(5.0, 4.0);
                        let status_text = match &st {
                            MemberRuntimeStatus::Disconnected => "Disconnected",
                            MemberRuntimeStatus::Connecting => "Connecting...",
                            MemberRuntimeStatus::Connected => "Connected via ACP",
                            MemberRuntimeStatus::Thinking => "Generating response...",
                            MemberRuntimeStatus::BlockedByPolicy => "Blocked by Safe Mode",
                            MemberRuntimeStatus::Error(_) => "Connection error",
                        };
                        ui.label(
                            RichText::new(status_text)
                                .size(11.0)
                                .color(palette.text_muted),
                        );

                        let is_online = matches!(
                            st,
                            MemberRuntimeStatus::Connected | MemberRuntimeStatus::Thinking
                        );
                        let can_connect = !matches!(
                            st,
                            MemberRuntimeStatus::BlockedByPolicy | MemberRuntimeStatus::Connecting
                        );

                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new("@ Mention")
                                        .size(10.5)
                                        .color(palette.text_primary),
                                )
                                .fill(palette.pill_bg)
                                .stroke(Stroke::new(1.0_f32, palette.border))
                                .corner_radius(CornerRadius::same(6)),
                            )
                            .on_hover_text(format!("Mention @{name} in Chat composer"))
                            .clicked()
                        {
                            mention_target = Some(name.clone());
                        }

                        if is_online {
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new("Disconnect")
                                            .size(10.5)
                                            .color(palette.warning),
                                    )
                                    .fill(with_alpha(palette.warning, 26))
                                    .stroke(Stroke::new(1.0_f32, with_alpha(palette.warning, 110)))
                                    .corner_radius(CornerRadius::same(6)),
                                )
                                .on_hover_text(format!("Disconnect @{name} ACP session"))
                                .clicked()
                            {
                                disconnect_target = Some(name.clone());
                            }
                        } else {
                            let btn_label = if matches!(st, MemberRuntimeStatus::Connecting) {
                                "Connecting"
                            } else {
                                "Connect"
                            };
                            if ui
                                .add_enabled(
                                    can_connect,
                                    egui::Button::new(
                                        RichText::new(btn_label)
                                            .size(10.5)
                                            .color(palette.accent_fg),
                                    )
                                    .fill(palette.accent_soft)
                                    .stroke(Stroke::new(1.0_f32, with_alpha(palette.accent, 100)))
                                    .corner_radius(CornerRadius::same(6)),
                                )
                                .clicked()
                            {
                                connect_target = Some(name.clone());
                            }
                        }

                        if ui
                            .add_enabled(
                                total_members > 1,
                                egui::Button::new(RichText::new("Remove").size(10.5).color(
                                    if total_members > 1 {
                                        palette.danger
                                    } else {
                                        palette.text_muted
                                    },
                                ))
                                .fill(Color32::TRANSPARENT)
                                .stroke(Stroke::new(
                                    1.0_f32,
                                    if total_members > 1 {
                                        with_alpha(palette.danger, 95)
                                    } else {
                                        palette.border
                                    },
                                ))
                                .corner_radius(CornerRadius::same(6)),
                            )
                            .on_hover_text(if total_members > 1 {
                                "Remove teammate from this team"
                            } else {
                                "A team must keep at least one teammate"
                            })
                            .clicked()
                        {
                            remove_target = Some(name.clone());
                        }
                    });
                });
                ui.add_space(6.0);
            }

            if let Some(target) = connect_target {
                ctrl.connect_member(&target, ctx);
            }
            if let Some(target) = disconnect_target {
                ctrl.disconnect_member(&target);
            }
            if let Some(target) = mention_target {
                ctrl.insert_mention_into_composer(&target);
            }
            if let Some(target) = remove_target {
                ctrl.remove_member(&target);
            }

            // Safe Mode & RateGuard Quota Card
            ui.add_space(4.0);
            show_safe_mode_quota_card(ctrl, ui, palette);
        });
}

fn show_safe_mode_quota_card(ctrl: &mut AiTeamController, ui: &mut egui::Ui, palette: &AiPalette) {
    let limits = ctrl.default_rate_limits();
    let provider_for_snap = ctrl
        .team
        .members
        .first()
        .and_then(|m| m.provider)
        .unwrap_or(OfficialProvider::Agy);
    let snap = ctrl
        .compliance
        .rate_guard()
        .snapshot(provider_for_snap, &limits);

    card_frame(palette).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            let (sh_rect, _) = ui.allocate_exact_size(Vec2::splat(15.0), egui::Sense::hover());
            icons::paint_shield_icon(ui.painter(), sh_rect, palette.success);
            ui.label(
                RichText::new("Safe Mode & RateGuard")
                    .strong()
                    .size(12.5)
                    .color(palette.text_primary),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let safety_label = match ctrl.team.safety {
                    SafetyLevel::Strict => "Strict",
                    SafetyLevel::Standard => "Standard",
                    SafetyLevel::Cautious => "Cautious",
                };
                pill_badge(
                    ui,
                    safety_label,
                    with_alpha(palette.success, 28),
                    palette.success,
                );
            });
        });

        ui.add_space(6.0);

        let daily_ratio = if snap.daily_round_budget > 0 {
            (snap.daily_rounds_used as f32 / snap.daily_round_budget as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Daily rounds")
                    .size(11.0)
                    .color(palette.text_secondary),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    RichText::new(format!(
                        "{} / {}",
                        snap.daily_rounds_used, snap.daily_round_budget
                    ))
                    .monospace()
                    .size(10.5)
                    .color(palette.text_muted),
                );
            });
        });
        paint_progress_bar(ui, daily_ratio, palette.accent, palette);

        ui.add_space(5.0);
        let cp_ratio = if snap.human_checkpoint_every > 0 {
            (snap.rounds_since_checkpoint as f32 / snap.human_checkpoint_every as f32)
                .clamp(0.0, 1.0)
        } else {
            0.0
        };
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Next human checkpoint")
                    .size(11.0)
                    .color(palette.text_secondary),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    RichText::new(format!(
                        "{} / {}",
                        snap.rounds_since_checkpoint, snap.human_checkpoint_every
                    ))
                    .monospace()
                    .size(10.5)
                    .color(palette.text_muted),
                );
            });
        });
        paint_progress_bar(ui, cp_ratio, palette.success, palette);

        if snap.paused {
            ui.add_space(4.0);
            let reason = match snap.pause_reason {
                Some(PauseReason::Manual) => "Paused by user",
                Some(PauseReason::IdleAutoPause) => "Paused after 30m idle",
                None => "Paused",
            };
            pill_badge(ui, reason, with_alpha(palette.warning, 35), palette.warning);
        }

        ui.add_space(8.0);
        ui.horizontal(|ui| {
            let pause_label = if snap.paused { "Resume" } else { "Pause" };
            if ui
                .add(
                    egui::Button::new(
                        RichText::new(pause_label)
                            .size(11.0)
                            .color(palette.text_primary),
                    )
                    .fill(palette.pill_bg)
                    .stroke(Stroke::new(1.0_f32, palette.border))
                    .corner_radius(CornerRadius::same(6)),
                )
                .clicked()
            {
                ctrl.toggle_pause();
            }

            if ui
                .add(
                    egui::Button::new(
                        RichText::new("Accounts & Policies")
                            .size(11.0)
                            .color(palette.accent_fg),
                    )
                    .fill(palette.accent_soft)
                    .stroke(Stroke::new(1.0_f32, with_alpha(palette.accent, 100)))
                    .corner_radius(CornerRadius::same(6)),
                )
                .clicked()
            {
                ctrl.overlay = AiTeamOverlay::AccountsSafety;
            }
        });
    });
}

fn show_tasks_tab(ctrl: &mut AiTeamController, ui: &mut egui::Ui, palette: &AiPalette) {
    egui::ScrollArea::vertical()
        .id_salt("ai_team_tasks_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            // 1. Plan & Tasks
            let total = ctrl.plan_items.len();
            let completed = ctrl
                .plan_items
                .iter()
                .filter(|p| p.status == PlanItemStatus::Completed)
                .count();
            let subtitle = if total > 0 {
                Some(format!("{completed}/{total} completed"))
            } else {
                None
            };
            section_header(ui, "Plan & Tasks", subtitle.as_deref(), palette);
            ui.add_space(4.0);

            if total > 0 {
                paint_progress_bar(ui, completed as f32 / total as f32, palette.success, palette);
                ui.add_space(6.0);
                card_frame(palette).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    for item in &ctrl.plan_items {
                        ui.horizontal(|ui| {
                            let is_done = item.status == PlanItemStatus::Completed;
                            let is_active = item.status == PlanItemStatus::InProgress;
                            if is_done {
                                let (ck, _) = ui.allocate_exact_size(
                                    Vec2::splat(13.0),
                                    egui::Sense::hover(),
                                );
                                icons::paint_check_icon(ui.painter(), ck, palette.success);
                            } else {
                                status_dot(
                                    ui,
                                    if is_active {
                                        palette.accent
                                    } else {
                                        palette.text_muted
                                    },
                                    is_active,
                                );
                            }
                            ui.label(
                                RichText::new(&item.content)
                                    .size(11.5)
                                    .color(if is_done {
                                        palette.text_muted
                                    } else {
                                        palette.text_primary
                                    }),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    pill_badge(
                                        ui,
                                        &item.agent,
                                        palette.pill_bg,
                                        palette.text_muted,
                                    );
                                },
                            );
                        });
                        ui.add_space(3.0);
                    }
                });
            } else {
                card_frame(palette).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(
                        RichText::new("No active plan tasks yet. Agent plans appear here automatically during ACP runs.")
                            .size(11.5)
                            .color(palette.text_muted),
                    );
                });
            }

            ui.add_space(10.0);

            // 2. MCP File Claims
            section_header(ui, "MCP File Claims", None, palette);
            ui.add_space(4.0);
            let claims = ctrl
                .mcp_hub
                .as_ref()
                .map(|hub| hub.all_file_claims())
                .unwrap_or_default();
            card_frame(palette).show(ui, |ui| {
                ui.set_width(ui.available_width());
                if claims.is_empty() {
                    ui.label(
                        RichText::new("No files currently claimed by agents.")
                            .size(11.5)
                            .color(palette.text_muted),
                    );
                } else {
                    for (path, owner) in claims {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(&path)
                                    .monospace()
                                    .size(11.0)
                                    .color(palette.text_primary),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    pill_badge(ui, &owner, palette.accent_soft, palette.accent_fg);
                                },
                            );
                        });
                    }
                }
            });

            ui.add_space(10.0);

            // 3. Git Worktrees
            section_header(ui, "Git Worktree Isolation", None, palette);
            ui.add_space(4.0);
            let mut worktree_changed = false;
            card_frame(palette).show(ui, |ui| {
                ui.set_width(ui.available_width());
                if ui
                    .checkbox(
                        &mut ctrl.team.worktree_per_agent,
                        "Isolate each agent in its own Git worktree on connect",
                    )
                    .changed()
                {
                    worktree_changed = true;
                }
                if !ctrl.active_worktrees.is_empty() {
                    ui.add_space(6.0);
                    for (agent, wt) in &ctrl.active_worktrees {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(agent)
                                    .strong()
                                    .size(11.0)
                                    .color(palette.text_primary),
                            );
                            pill_badge(ui, &wt.branch, palette.pill_bg, palette.text_secondary);
                        });
                    }
                }
            });
            if worktree_changed {
                if let Some(hub) = &ctrl.mcp_hub {
                    hub.set_team(ctrl.team.clone());
                }
                ctrl.save_current_team();
            }
        });
}

fn show_team_switcher_popover(
    ctrl: &mut AiTeamController,
    ctx: &egui::Context,
    panel_rect: Rect,
    palette: &AiPalette,
) {
    let pos = ctrl.team_switcher_anchor.map_or_else(
        || Pos2::new(panel_rect.min.x + 10.0, panel_rect.min.y + 38.0),
        |r| Pos2::new(r.min.x, r.max.y + 4.0),
    );
    let mut close_popover = false;
    let mut preset_to_apply: Option<TeamPresetId> = None;
    let mut team_path_to_load: Option<std::path::PathBuf> = None;
    let active_team_name = ctrl.team.name.clone();

    let area_resp = egui::Area::new(egui::Id::new("ai_team_switcher_popover"))
        .order(egui::Order::Foreground)
        .fixed_pos(pos)
        .show(ctx, |ui| {
            elevated_frame(palette).show(ui, |ui| {
                ui.set_min_width(252.0);
                ui.label(
                    RichText::new("QUICK PRESETS")
                        .size(10.0)
                        .strong()
                        .color(palette.text_muted),
                );
                ui.add_space(4.0);
                for preset in TeamPresetId::ALL {
                    let is_active = active_team_name.eq_ignore_ascii_case(preset.slug());
                    if switcher_item_row(
                        ui,
                        preset.title(),
                        Some(preset.default_mode().as_str()),
                        is_active,
                        palette,
                    ) {
                        preset_to_apply = Some(preset);
                        close_popover = true;
                    }
                }

                if !ctrl.discovered_teams.is_empty() {
                    ui.add_space(6.0);
                    ui.separator();
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new("SAVED TEAMS")
                            .size(10.0)
                            .strong()
                            .color(palette.text_muted),
                    );
                    ui.add_space(3.0);
                    for path in &ctrl.discovered_teams {
                        let name = path.file_stem().and_then(|s| s.to_str()).unwrap_or("team");
                        let is_active = active_team_name.eq_ignore_ascii_case(name);
                        if switcher_item_row(ui, name, None, is_active, palette) {
                            team_path_to_load = Some(path.clone());
                            close_popover = true;
                        }
                    }
                }

                ui.add_space(6.0);
                ui.separator();
                ui.add_space(4.0);
                if ui
                    .add(
                        egui::Button::new(
                            RichText::new("+ New Custom Team")
                                .strong()
                                .size(11.5)
                                .color(palette.accent_fg),
                        )
                        .min_size(Vec2::new(240.0, 26.0))
                        .fill(palette.accent_soft)
                        .stroke(Stroke::NONE)
                        .corner_radius(CornerRadius::same(6)),
                    )
                    .clicked()
                {
                    ctrl.wizard = NewTeamWizard::default();
                    ctrl.overlay = AiTeamOverlay::NewTeamWizard;
                    close_popover = true;
                }
            });
        });

    // Close on outside click in BOTH docked and expanded modes (ignoring clicks on trigger button).
    let clicked_outside = ctx.input(|i| {
        if i.pointer.primary_pressed() {
            if let Some(click_pos) = i.pointer.interact_pos() {
                let in_popover = area_resp.response.rect.contains(click_pos);
                let in_trigger = ctrl
                    .team_switcher_anchor
                    .is_some_and(|r| r.contains(click_pos));
                return !in_popover && !in_trigger;
            }
        }
        false
    });
    if clicked_outside {
        close_popover = true;
    }

    if let Some(preset) = preset_to_apply {
        ctrl.apply_quick_start_preset(preset, Some(ctx));
    }
    if let Some(path) = team_path_to_load {
        ctrl.load_team_from_path(&path);
    }
    if close_popover {
        ctrl.team_switcher_open = false;
    }
}

fn switcher_item_row(
    ui: &mut egui::Ui,
    label: &str,
    badge: Option<&str>,
    is_active: bool,
    palette: &AiPalette,
) -> bool {
    let desired = Vec2::new(240.0, 24.0);
    let (rect, resp) = ui.allocate_exact_size(desired, egui::Sense::click());
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        if is_active {
            painter.rect_filled(rect, CornerRadius::same(6), palette.pill_active_bg);
        } else if resp.hovered() {
            painter.rect_filled(rect, CornerRadius::same(6), palette.hover_bg);
        }
        if is_active {
            let ck_rect = Rect::from_center_size(
                Pos2::new(rect.min.x + 11.0, rect.center().y),
                Vec2::splat(12.0),
            );
            icons::paint_check_icon(painter, ck_rect, palette.accent_fg);
        }
        let fg = if is_active {
            palette.accent_fg
        } else {
            palette.text_primary
        };
        painter.text(
            Pos2::new(rect.min.x + 24.0, rect.center().y),
            egui::Align2::LEFT_CENTER,
            label,
            egui::FontId::proportional(11.5),
            fg,
        );
        if let Some(b) = badge {
            painter.text(
                Pos2::new(rect.max.x - 8.0, rect.center().y),
                egui::Align2::RIGHT_CENTER,
                b,
                egui::FontId::monospace(10.0),
                if is_active {
                    palette.accent_fg
                } else {
                    palette.text_muted
                },
            );
        }
    }
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp.clicked()
}

fn status_dot_style(status: &MemberRuntimeStatus, palette: &AiPalette) -> (Color32, bool) {
    match status {
        MemberRuntimeStatus::Connected => (palette.success, false),
        MemberRuntimeStatus::Thinking => (palette.accent, true),
        MemberRuntimeStatus::Connecting => (palette.warning, true),
        MemberRuntimeStatus::BlockedByPolicy | MemberRuntimeStatus::Error(_) => {
            (palette.danger, false)
        }
        MemberRuntimeStatus::Disconnected => (palette.text_muted, false),
    }
}

fn paint_progress_bar(ui: &mut egui::Ui, ratio: f32, fill: Color32, palette: &AiPalette) {
    let width = ui.available_width().max(40.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 6.0), egui::Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(3), palette.pill_bg);
    let filled_w = (rect.width() * ratio.clamp(0.0, 1.0)).max(0.0);
    if filled_w > 0.5 {
        let filled = Rect::from_min_size(rect.min, Vec2::new(filled_w, rect.height()));
        painter.rect_filled(filled, CornerRadius::same(3), fill);
    }
}
