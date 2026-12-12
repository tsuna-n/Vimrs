//! Styled modal sheets and topbar dropdown menu for the Vimrs AI Team panel:
//! 3-step New Team Wizard, Open Team, Add Teammate, and Accounts & Safe Mode.
//!
//! All sheets use [`crate::ui_theme::AiPalette`] and vector icons from [`crate::icons`]
//! so they render crisply in both `macos-dark` and `macos-light`.

use egui::{Color32, CornerRadius, Margin, Pos2, Rect, RichText, Stroke, Vec2};
use vimrs_agents::{OfficialProvider, ProviderReadiness, SafetyLevel, TeamConfig, TeamPresetId};

use crate::agents_panel::{
    evaluate_provider_auth_options, launch_login_in_terminal, AiTeamAction, AiTeamController,
    AiTeamOverlay, AiTeamTab, NewTeamWizard, WizardMemberDraft, WizardTemplate,
};
use crate::icons;
use crate::ui_theme::{
    blend_color, card_frame, contrasting_text_color, elevated_frame, icon_button, pill_badge,
    status_dot, with_alpha, AiPalette,
};

/// Paints a dimmed full-screen modal backdrop behind `Order::Foreground` modal sheets.
///
/// Returns `true` if the user clicked the backdrop outside the modal to dismiss it.
pub(crate) fn show_modal_backdrop(ctx: &egui::Context, id_salt: &str, palette: &AiPalette) -> bool {
    let screen = ctx.screen_rect();
    egui::Area::new(egui::Id::new((id_salt, "modal_backdrop")))
        .order(egui::Order::Middle)
        .fixed_pos(screen.min)
        .show(ctx, |ui| {
            let (rect, resp) = ui.allocate_exact_size(screen.size(), egui::Sense::click());
            ui.painter()
                .rect_filled(rect, CornerRadius::ZERO, palette.shadow_color);
            resp.clicked()
        })
        .inner
}

/// Renders the compact topbar / overflow menu popover with vector icons, shortcut hints,
/// viewport clamping, and outside-click close.
pub(crate) fn show_top_dropdown_menu(
    ctrl: &mut AiTeamController,
    ctx: &egui::Context,
    anchor: Rect,
    palette: &AiPalette,
) -> Option<AiTeamAction> {
    let mut action: Option<AiTeamAction> = None;
    let screen = ctx.screen_rect();
    let menu_w = 274.0_f32;
    let est_h = 410.0_f32;
    let clamped_x = (anchor.max.x - menu_w)
        .max(screen.min.x + 8.0)
        .min((screen.max.x - menu_w - 8.0).max(screen.min.x + 8.0));
    let clamped_y = (anchor.max.y + 4.0)
        .max(screen.min.y + 8.0)
        .min((screen.max.y - est_h - 8.0).max(screen.min.y + 8.0));
    let menu_pos = Pos2::new(clamped_x, clamped_y);
    let is_paused = ctrl
        .compliance
        .rate_guard()
        .snapshot(OfficialProvider::Agy, &ctrl.default_rate_limits())
        .paused;

    let area_resp = egui::Area::new(egui::Id::new("ai_team_top_menu"))
        .order(egui::Order::Foreground)
        .fixed_pos(menu_pos)
        .show(ctx, |ui| {
            elevated_frame(palette).show(ui, |ui| {
                ui.set_min_width(menu_w - 24.0);
                ui.spacing_mut().item_spacing = Vec2::new(6.0, 2.0);

                let open_label = if ctrl.workspace_open {
                    "Hide AI Team"
                } else {
                    "Open AI Team"
                };
                if menu_row(
                    ui,
                    open_label,
                    Some("Ctrl+Shift+A"),
                    palette.accent_fg,
                    palette,
                    icons::paint_ai_team_icon,
                ) {
                    ctrl.toggle();
                    ctrl.menu_open = false;
                }

                if menu_row(
                    ui,
                    "AI Code Assist",
                    Some("Ctrl+K"),
                    palette.text_primary,
                    palette,
                    icons::paint_sparkle_icon,
                ) {
                    action = Some(AiTeamAction::OpenCodeAssist);
                    ctrl.menu_open = false;
                }

                if menu_row(
                    ui,
                    "Send Selection",
                    Some("Ctrl+Shift+L"),
                    palette.text_primary,
                    palette,
                    icons::paint_send_icon,
                ) {
                    action = Some(AiTeamAction::SendSelectionToTeam);
                    ctrl.menu_open = false;
                }

                ui.separator();

                if menu_row(
                    ui,
                    "Connect All",
                    None,
                    palette.text_primary,
                    palette,
                    icons::paint_play_icon,
                ) {
                    ctrl.connect_all_members(ctx);
                    ctrl.menu_open = false;
                }

                if menu_row(
                    ui,
                    "Clear Channel",
                    Some("/clear"),
                    palette.text_primary,
                    palette,
                    icons::paint_close_icon,
                ) {
                    ctrl.clear_active_channel();
                    ctrl.menu_open = false;
                }

                if menu_row(
                    ui,
                    "Save Team",
                    None,
                    palette.text_primary,
                    palette,
                    |p, r, c| icons::paint_save_icon(p, r, c, None),
                ) {
                    ctrl.save_current_team();
                    ctrl.menu_open = false;
                }

                if menu_row(
                    ui,
                    "Local Skills",
                    Some(":Skills"),
                    palette.text_primary,
                    palette,
                    icons::paint_skill_icon,
                ) {
                    ctrl.open_skills_tab();
                    ctrl.menu_open = false;
                }

                ui.separator();

                if menu_row(
                    ui,
                    "New Team Wizard...",
                    None,
                    palette.text_primary,
                    palette,
                    icons::paint_plus_icon,
                ) {
                    ctrl.wizard = NewTeamWizard::default();
                    ctrl.overlay = AiTeamOverlay::NewTeamWizard;
                    ctrl.menu_open = false;
                }

                if menu_row(
                    ui,
                    "Open Saved Team...",
                    None,
                    palette.text_primary,
                    palette,
                    icons::paint_expand_icon,
                ) {
                    ctrl.refresh_discovered_teams();
                    ctrl.overlay = AiTeamOverlay::OpenTeam;
                    ctrl.menu_open = false;
                }

                if menu_row(
                    ui,
                    "Add Teammate...",
                    None,
                    palette.text_primary,
                    palette,
                    icons::paint_plus_icon,
                ) {
                    ctrl.overlay = AiTeamOverlay::AddTeammate;
                    ctrl.menu_open = false;
                }

                ui.separator();

                if menu_row(
                    ui,
                    "AI & Assist Settings",
                    Some("Ctrl+,"),
                    palette.text_primary,
                    palette,
                    icons::paint_settings_icon,
                ) {
                    action = Some(AiTeamAction::OpenSettings);
                    ctrl.menu_open = false;
                }

                if menu_row(
                    ui,
                    "Accounts & Safe Mode",
                    None,
                    palette.text_primary,
                    palette,
                    icons::paint_shield_icon,
                ) {
                    ctrl.overlay = AiTeamOverlay::AccountsSafety;
                    ctrl.menu_open = false;
                }

                ui.separator();

                let pause_label = if is_paused {
                    "Resume Safe Mode"
                } else {
                    "Pause AI Team"
                };
                if menu_row(
                    ui,
                    pause_label,
                    None,
                    palette.text_primary,
                    palette,
                    icons::paint_play_icon,
                ) {
                    ctrl.toggle_pause();
                    ctrl.menu_open = false;
                }

                if menu_row(
                    ui,
                    "Stop All Agents",
                    Some("/stop"),
                    palette.danger,
                    palette,
                    icons::paint_stop_icon,
                ) {
                    ctrl.stop_all();
                    ctrl.menu_open = false;
                }
            });
        });

    // Close menu on outside click (ignore click on the anchor button itself so toggle works).
    let clicked_outside = ctx.input(|i| {
        if i.pointer.primary_pressed() {
            if let Some(pos) = i.pointer.interact_pos() {
                return !area_resp.response.rect.contains(pos) && !anchor.contains(pos);
            }
        }
        false
    });
    if clicked_outside {
        ctrl.menu_open = false;
    }

    action
}

/// Renders the styled 3-step New Team Wizard modal sheet.
pub(crate) fn show_new_team_wizard(
    ctrl: &mut AiTeamController,
    ctx: &egui::Context,
    palette: &AiPalette,
) {
    let mut close = show_modal_backdrop(ctx, "ai_team_new_wizard", palette);
    let mut created_team: Option<TeamConfig> = None;

    egui::Window::new("New AI Team Wizard")
        .id(egui::Id::new("ai_team_new_wizard_modal"))
        .order(egui::Order::Foreground)
        .title_bar(false)
        .collapsible(false)
        .resizable(false)
        .default_width(600.0)
        .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
        .frame(elevated_frame(palette))
        .show(ctx, |ui| {
            ui.set_min_width(560.0);

            // Modal header
            ui.horizontal(|ui| {
                let (ic, _) = ui.allocate_exact_size(Vec2::splat(18.0), egui::Sense::hover());
                icons::paint_sparkle_icon(ui.painter(), ic, palette.accent_fg);
                ui.label(
                    RichText::new("New AI Team Wizard")
                        .strong()
                        .size(16.0)
                        .color(palette.text_primary),
                );
                pill_badge(
                    ui,
                    &format!("Step {} of 3", ctrl.wizard.step),
                    palette.accent_soft,
                    palette.accent_fg,
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if icon_button(ui, palette, false, "Close (Esc)", icons::paint_close_icon)
                        .clicked()
                    {
                        close = true;
                    }
                });
            });

            ui.add_space(6.0);
            ui.separator();
            ui.add_space(8.0);

            if let Some(err) = &ctrl.wizard.error_banner {
                egui::Frame::NONE
                    .fill(with_alpha(palette.danger, 28))
                    .stroke(Stroke::new(1.0_f32, palette.danger))
                    .corner_radius(CornerRadius::same(7))
                    .inner_margin(Margin::same(8))
                    .show(ui, |ui| {
                        ui.label(RichText::new(err).size(11.5).color(palette.danger));
                    });
                ui.add_space(6.0);
            }

            match ctrl.wizard.step {
                1 => show_wizard_step1(ctrl, ui, palette),
                2 => show_wizard_step2(ctrl, ui, palette),
                _ => show_wizard_step3(ctrl, ui, palette),
            }

            ui.add_space(10.0);
            ui.separator();
            ui.add_space(8.0);

            // Footer navigation buttons
            ui.horizontal(|ui| {
                if ctrl.wizard.step > 1
                    && ui
                        .add(
                            egui::Button::new(
                                RichText::new("Back").size(12.0).color(palette.text_primary),
                            )
                            .fill(palette.pill_bg)
                            .stroke(Stroke::new(1.0_f32, palette.border))
                            .corner_radius(CornerRadius::same(7)),
                        )
                        .clicked()
                {
                    ctrl.wizard.step = ctrl.wizard.step.saturating_sub(1);
                    ctrl.wizard.error_banner = None;
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ctrl.wizard.step < 3 {
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new("Next")
                                        .strong()
                                        .size(12.0)
                                        .color(palette.accent_text),
                                )
                                .fill(palette.accent)
                                .corner_radius(CornerRadius::same(7)),
                            )
                            .clicked()
                        {
                            ctrl.wizard.step = ctrl.wizard.step.saturating_add(1);
                            ctrl.wizard.error_banner = None;
                        }
                    } else if ui
                        .add(
                            egui::Button::new(
                                RichText::new("Create & Save Team")
                                    .strong()
                                    .size(12.0)
                                    .color(contrasting_text_color(palette.success)),
                            )
                            .fill(palette.success)
                            .corner_radius(CornerRadius::same(7)),
                        )
                        .clicked()
                    {
                        match ctrl.wizard.build_team(&ctrl.compliance) {
                            Ok(team) => created_team = Some(team),
                            Err(err) => ctrl.wizard.error_banner = Some(err),
                        }
                    }

                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new("Cancel")
                                    .size(12.0)
                                    .color(palette.text_secondary),
                            )
                            .fill(Color32::TRANSPARENT)
                            .stroke(Stroke::NONE),
                        )
                        .clicked()
                    {
                        close = true;
                    }
                });
            });
        });

    if let Some(team) = created_team {
        let save_res = team.save_to_workspace(&ctrl.workspace_root);
        let team_name = team.name.clone();
        ctrl.load_team(team);
        ctrl.refresh_discovered_teams();
        ctrl.workspace_open = true;
        ctrl.active_tab = AiTeamTab::Chat;
        ctrl.overlay = AiTeamOverlay::None;
        match save_res {
            Ok(_) => ctrl.set_status_notice(format!("Created & saved team '{team_name}'")),
            Err(err) => {
                ctrl.set_status_notice(format!("Loaded team '{team_name}' (save warning: {err})"))
            }
        }
    } else if close {
        ctrl.overlay = AiTeamOverlay::None;
    }
}

fn show_wizard_step1(ctrl: &mut AiTeamController, ui: &mut egui::Ui, palette: &AiPalette) {
    ui.label(
        RichText::new("1. Choose a workflow template")
            .strong()
            .size(13.0)
            .color(palette.text_primary),
    );
    ui.add_space(6.0);

    for tpl in WizardTemplate::ALL {
        let selected = ctrl.wizard.template == tpl;
        let resp = egui::Frame::NONE
            .fill(if selected {
                palette.accent_soft
            } else {
                palette.card_bg
            })
            .stroke(Stroke::new(
                1.0_f32,
                if selected {
                    palette.accent
                } else {
                    palette.border
                },
            ))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::same(8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(tpl.title())
                            .strong()
                            .size(12.0)
                            .color(palette.text_primary),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        pill_badge(
                            ui,
                            tpl.default_mode().as_str(),
                            palette.pill_bg,
                            palette.text_muted,
                        );
                    });
                });
                ui.label(
                    RichText::new(tpl.one_line_desc())
                        .size(11.0)
                        .color(palette.text_secondary),
                );
            })
            .response
            .interact(egui::Sense::click());
        if resp.clicked() {
            ctrl.wizard.select_template(tpl);
        }
        ui.add_space(4.0);
    }

    ui.add_space(6.0);
    ui.horizontal(|ui| {
        ui.label(
            RichText::new("Team slug:")
                .size(11.5)
                .color(palette.text_secondary),
        );
        ui.add(egui::TextEdit::singleline(&mut ctrl.wizard.team_name).desired_width(200.0));
    });
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        ui.label(
            RichText::new("Description:")
                .size(11.5)
                .color(palette.text_secondary),
        );
        ui.add(egui::TextEdit::singleline(&mut ctrl.wizard.description).desired_width(340.0));
    });
}

fn show_wizard_step2(ctrl: &mut AiTeamController, ui: &mut egui::Ui, palette: &AiPalette) {
    ui.label(
        RichText::new("2. Configure teammates & Safe Mode provider auth")
            .strong()
            .size(13.0)
            .color(palette.text_primary),
    );
    ui.add_space(6.0);

    // Member selector pills + Add / Remove controls
    let mut remove_selected = false;
    let can_remove = ctrl.wizard.members.len() > 1;
    ui.horizontal_wrapped(|ui| {
        for idx in 0..ctrl.wizard.members.len() {
            let sel = ctrl.wizard.selected_member_idx == idx;
            let name = ctrl.wizard.members[idx].name.clone();
            if ui
                .add(
                    egui::Button::new(RichText::new(format!("@{name}")).size(11.5).color(if sel {
                        palette.accent_fg
                    } else {
                        palette.text_primary
                    }))
                    .fill(if sel {
                        palette.pill_active_bg
                    } else {
                        palette.pill_bg
                    })
                    .stroke(Stroke::new(
                        1.0_f32,
                        if sel {
                            with_alpha(palette.accent, 140)
                        } else {
                            palette.border
                        },
                    ))
                    .corner_radius(CornerRadius::same(7)),
                )
                .clicked()
            {
                ctrl.wizard.selected_member_idx = idx;
            }
        }
        if ui
            .add(
                egui::Button::new(
                    RichText::new("+ Member")
                        .size(11.0)
                        .color(palette.accent_fg),
                )
                .fill(palette.accent_soft)
                .stroke(Stroke::new(1.0_f32, with_alpha(palette.accent, 100)))
                .corner_radius(CornerRadius::same(7)),
            )
            .clicked()
        {
            let next_num = ctrl.wizard.members.len() + 1;
            let default_prov = ctrl
                .detected_providers
                .iter()
                .find(|d| d.is_ready_for_orchestration())
                .map_or(OfficialProvider::Agy, |d| d.provider);
            ctrl.wizard.members.push(WizardMemberDraft::new(
                &format!("agent-{next_num}"),
                "Coder",
                default_prov,
                default_prov.default_safe_auth(),
                "#38BDF8",
                false,
            ));
            ctrl.wizard.selected_member_idx = ctrl.wizard.members.len().saturating_sub(1);
        }
        if ui
            .add_enabled(
                can_remove,
                egui::Button::new(RichText::new("Remove").size(11.0).color(if can_remove {
                    palette.danger
                } else {
                    palette.text_muted
                }))
                .fill(Color32::TRANSPARENT)
                .stroke(Stroke::new(
                    1.0_f32,
                    if can_remove {
                        with_alpha(palette.danger, 110)
                    } else {
                        palette.border
                    },
                ))
                .corner_radius(CornerRadius::same(7)),
            )
            .on_hover_text(if can_remove {
                "Remove selected teammate"
            } else {
                "A team must keep at least one teammate"
            })
            .clicked()
        {
            remove_selected = true;
        }
    });
    if remove_selected && ctrl.wizard.members.len() > 1 {
        let idx = ctrl
            .wizard
            .selected_member_idx
            .min(ctrl.wizard.members.len().saturating_sub(1));
        ctrl.wizard.members.remove(idx);
        ctrl.wizard.selected_member_idx = idx.min(ctrl.wizard.members.len().saturating_sub(1));
    }

    ui.add_space(6.0);

    let opts = evaluate_provider_auth_options(&ctrl.compliance);
    let installed_map: Vec<(OfficialProvider, bool)> = ctrl
        .detected_providers
        .iter()
        .map(|d| (d.provider, d.installed))
        .collect();

    if let Some(member) = ctrl.wizard.members.get_mut(ctrl.wizard.selected_member_idx) {
        card_frame(palette).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Handle:")
                        .size(11.5)
                        .color(palette.text_secondary),
                );
                ui.add(egui::TextEdit::singleline(&mut member.name).desired_width(130.0));
                ui.label(
                    RichText::new("Role:")
                        .size(11.5)
                        .color(palette.text_secondary),
                );
                ui.add(egui::TextEdit::singleline(&mut member.role).desired_width(140.0));
                ui.checkbox(&mut member.is_lead, "Lead");
            });

            ui.add_space(6.0);
            egui::ScrollArea::vertical()
                .id_salt("wizard_step2_provider_opts")
                .max_height(210.0)
                .show(ui, |ui| {
                    for opt in &opts {
                        let is_selected =
                            member.provider == opt.provider && member.auth == opt.auth;
                        let is_installed = installed_map
                            .iter()
                            .any(|(p, inst)| *p == opt.provider && *inst);
                        let dot_color = opt.badge.color(palette);

                        ui.add_enabled_ui(opt.enabled, |ui| {
                            let row = egui::Frame::NONE
                                .fill(if is_selected {
                                    palette.accent_soft
                                } else {
                                    palette.elevated_bg
                                })
                                .stroke(Stroke::new(
                                    1.0_f32,
                                    if is_selected {
                                        palette.accent
                                    } else {
                                        palette.border
                                    },
                                ))
                                .corner_radius(CornerRadius::same(7))
                                .inner_margin(Margin::symmetric(8, 5))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.horizontal(|ui| {
                                        status_dot(ui, dot_color, false);
                                        ui.label(
                                            RichText::new(opt.title)
                                                .strong()
                                                .size(11.5)
                                                .color(palette.text_primary),
                                        );
                                        if is_installed {
                                            pill_badge(
                                                ui,
                                                "installed",
                                                with_alpha(palette.success, 28),
                                                palette.success,
                                            );
                                        }
                                    });
                                    ui.label(
                                        RichText::new(opt.one_line_desc)
                                            .size(10.5)
                                            .color(palette.text_muted),
                                    );
                                })
                                .response
                                .interact(egui::Sense::click())
                                .on_hover_text(&opt.tooltip);
                            if row.clicked() && opt.enabled {
                                member.provider = opt.provider;
                                member.auth = opt.auth;
                            }
                        });
                        ui.add_space(3.0);
                    }
                });
        });
    }
}

fn show_wizard_step3(ctrl: &mut AiTeamController, ui: &mut egui::Ui, palette: &AiPalette) {
    ui.label(
        RichText::new("3. Safe Mode level & workspace isolation")
            .strong()
            .size(13.0)
            .color(palette.text_primary),
    );
    ui.add_space(6.0);

    for (level, title, desc) in [
        (
            SafetyLevel::Strict,
            "Strict Safe Mode",
            "Tighter loop/turn limits and frequent human checkpoints.",
        ),
        (
            SafetyLevel::Standard,
            "Standard Safe Mode (Recommended)",
            "Balanced rate limiting, official CLI verification, and 30m idle auto-pause.",
        ),
        (
            SafetyLevel::Cautious,
            "Cautious Safe Mode",
            "Exploratory mode with full mandatory ComplianceGuard and RateGuard active.",
        ),
    ] {
        let sel = ctrl.wizard.safety == level;
        let resp = egui::Frame::NONE
            .fill(if sel {
                palette.accent_soft
            } else {
                palette.card_bg
            })
            .stroke(Stroke::new(
                1.0_f32,
                if sel { palette.accent } else { palette.border },
            ))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::same(8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    RichText::new(title)
                        .strong()
                        .size(12.0)
                        .color(palette.text_primary),
                );
                ui.label(RichText::new(desc).size(11.0).color(palette.text_secondary));
            })
            .response
            .interact(egui::Sense::click());
        if resp.clicked() {
            ctrl.wizard.safety = level;
        }
        ui.add_space(4.0);
    }

    ui.add_space(6.0);
    ui.checkbox(
        &mut ctrl.wizard.worktree_per_agent,
        "Create isolated Git worktree per agent (optional)",
    );
}

/// Renders the Open Team sheet listing `.agents/teams/*.toml` files and Quick-Start presets.
pub(crate) fn show_open_team_modal(
    ctrl: &mut AiTeamController,
    ctx: &egui::Context,
    palette: &AiPalette,
) {
    let mut close = show_modal_backdrop(ctx, "ai_team_open_team", palette);
    let mut load_path: Option<std::path::PathBuf> = None;
    let mut apply_preset: Option<TeamPresetId> = None;
    let active_team_name = ctrl.team.name.clone();

    egui::Window::new("Open Team")
        .id(egui::Id::new("ai_team_open_team_modal"))
        .order(egui::Order::Foreground)
        .title_bar(false)
        .collapsible(false)
        .resizable(false)
        .default_width(500.0)
        .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
        .frame(elevated_frame(palette))
        .show(ctx, |ui| {
            ui.set_min_width(460.0);
            ui.horizontal(|ui| {
                let (ic, _) = ui.allocate_exact_size(Vec2::splat(16.0), egui::Sense::hover());
                icons::paint_ai_team_icon(ui.painter(), ic, palette.accent_fg);
                ui.label(
                    RichText::new("Open Team")
                        .strong()
                        .size(15.0)
                        .color(palette.text_primary),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if icon_button(ui, palette, false, "Close (Esc)", icons::paint_close_icon)
                        .clicked()
                    {
                        close = true;
                    }
                });
            });

            ui.add_space(6.0);
            ui.separator();
            ui.add_space(6.0);

            egui::ScrollArea::vertical()
                .id_salt("open_team_modal_scroll")
                .max_height(460.0)
                .show(ui, |ui| {
                    ui.label(
                        RichText::new("WORKSPACE TEAMS (.agents/teams/*.toml)")
                            .size(10.0)
                            .strong()
                            .color(palette.text_muted),
                    );
                    ui.add_space(4.0);
                    if ctrl.discovered_teams.is_empty() {
                        ui.label(
                            RichText::new("No saved team files found in this workspace yet.")
                                .size(11.5)
                                .color(palette.text_muted),
                        );
                    } else {
                        for path in &ctrl.discovered_teams {
                            let name = path.file_stem().and_then(|s| s.to_str()).unwrap_or("team");
                            let is_active = active_team_name.eq_ignore_ascii_case(name);
                            card_frame(palette).show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    if is_active {
                                        let (ck, _) = ui.allocate_exact_size(
                                            Vec2::splat(13.0),
                                            egui::Sense::hover(),
                                        );
                                        icons::paint_check_icon(
                                            ui.painter(),
                                            ck,
                                            palette.accent_fg,
                                        );
                                    }
                                    ui.label(
                                        RichText::new(name)
                                            .strong()
                                            .size(12.0)
                                            .color(palette.text_primary),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ui
                                                .add(
                                                    egui::Button::new(
                                                        RichText::new("Load")
                                                            .size(11.0)
                                                            .color(palette.accent_text),
                                                    )
                                                    .fill(palette.accent)
                                                    .corner_radius(CornerRadius::same(6)),
                                                )
                                                .clicked()
                                            {
                                                load_path = Some(path.clone());
                                                close = true;
                                            }
                                        },
                                    );
                                });
                            });
                            ui.add_space(4.0);
                        }
                    }

                    ui.add_space(8.0);
                    ui.label(
                        RichText::new("QUICK-START PRESETS (INSTALLED CLIS)")
                            .size(10.0)
                            .strong()
                            .color(palette.text_muted),
                    );
                    ui.add_space(4.0);
                    for preset in TeamPresetId::ALL {
                        let is_active = active_team_name.eq_ignore_ascii_case(preset.slug());
                        let fill = if is_active {
                            palette.accent_soft
                        } else {
                            palette.pill_bg
                        };
                        let border = if is_active {
                            with_alpha(palette.accent, 140)
                        } else {
                            palette.border
                        };
                        let resp = egui::Frame::NONE
                            .fill(fill)
                            .stroke(Stroke::new(1.0_f32, border))
                            .corner_radius(CornerRadius::same(7))
                            .inner_margin(Margin::symmetric(9, 6))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    if is_active {
                                        let (ck, _) = ui.allocate_exact_size(
                                            Vec2::splat(13.0),
                                            egui::Sense::hover(),
                                        );
                                        icons::paint_check_icon(
                                            ui.painter(),
                                            ck,
                                            palette.accent_fg,
                                        );
                                    }
                                    ui.label(
                                        RichText::new(preset.title()).strong().size(11.5).color(
                                            if is_active {
                                                palette.accent_fg
                                            } else {
                                                palette.text_primary
                                            },
                                        ),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            pill_badge(
                                                ui,
                                                preset.default_mode().as_str(),
                                                palette.pill_bg,
                                                palette.text_muted,
                                            );
                                        },
                                    );
                                });
                                ui.label(
                                    RichText::new(preset.subtitle())
                                        .size(10.5)
                                        .color(palette.text_secondary),
                                );
                            })
                            .response
                            .interact(egui::Sense::click());
                        if resp.clicked() {
                            apply_preset = Some(preset);
                            close = true;
                        }
                        ui.add_space(4.0);
                    }
                });
        });

    if let Some(path) = load_path {
        ctrl.load_team_from_path(&path);
        ctrl.workspace_open = true;
    } else if let Some(preset) = apply_preset {
        ctrl.apply_quick_start_preset(preset, Some(ctx));
        ctrl.workspace_open = true;
    }
    if close {
        ctrl.overlay = AiTeamOverlay::None;
    }
}

/// Renders the Add Teammate modal sheet.
pub(crate) fn show_add_teammate_modal(
    ctrl: &mut AiTeamController,
    ctx: &egui::Context,
    palette: &AiPalette,
) {
    let mut close = show_modal_backdrop(ctx, "ai_team_add_teammate", palette);
    let mut add_clicked = false;
    let opts = evaluate_provider_auth_options(&ctrl.compliance);

    egui::Window::new("Add Teammate")
        .id(egui::Id::new("ai_team_add_teammate_modal"))
        .order(egui::Order::Foreground)
        .title_bar(false)
        .collapsible(false)
        .resizable(false)
        .default_width(500.0)
        .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
        .frame(elevated_frame(palette))
        .show(ctx, |ui| {
            ui.set_min_width(460.0);
            ui.horizontal(|ui| {
                let (ic, _) = ui.allocate_exact_size(Vec2::splat(16.0), egui::Sense::hover());
                icons::paint_plus_icon(ui.painter(), ic, palette.accent_fg);
                ui.label(
                    RichText::new("Add Teammate")
                        .strong()
                        .size(15.0)
                        .color(palette.text_primary),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if icon_button(ui, palette, false, "Close (Esc)", icons::paint_close_icon)
                        .clicked()
                    {
                        close = true;
                    }
                });
            });

            ui.add_space(6.0);
            ui.separator();
            ui.add_space(6.0);

            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Handle:")
                        .size(11.5)
                        .color(palette.text_secondary),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut ctrl.add_member_draft.name)
                        .desired_width(140.0),
                );
                ui.label(
                    RichText::new("Role:")
                        .size(11.5)
                        .color(palette.text_secondary),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut ctrl.add_member_draft.role)
                        .desired_width(140.0),
                );
            });
            ui.add_space(4.0);
            ui.checkbox(&mut ctrl.add_member_draft.is_lead, "Assign as Team Lead");

            ui.add_space(6.0);
            egui::ScrollArea::vertical()
                .id_salt("add_teammate_provider_opts")
                .max_height(210.0)
                .show(ui, |ui| {
                    for opt in &opts {
                        let sel = ctrl.add_member_draft.provider == opt.provider
                            && ctrl.add_member_draft.auth == opt.auth;
                        let dot_color = opt.badge.color(palette);
                        ui.add_enabled_ui(opt.enabled, |ui| {
                            let row = egui::Frame::NONE
                                .fill(if sel {
                                    palette.accent_soft
                                } else {
                                    palette.card_bg
                                })
                                .stroke(Stroke::new(
                                    1.0_f32,
                                    if sel { palette.accent } else { palette.border },
                                ))
                                .corner_radius(CornerRadius::same(7))
                                .inner_margin(Margin::symmetric(8, 5))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.horizontal(|ui| {
                                        status_dot(ui, dot_color, false);
                                        ui.label(
                                            RichText::new(opt.title)
                                                .strong()
                                                .size(11.5)
                                                .color(palette.text_primary),
                                        );
                                    });
                                })
                                .response
                                .interact(egui::Sense::click())
                                .on_hover_text(&opt.tooltip);
                            if row.clicked() && opt.enabled {
                                ctrl.add_member_draft.provider = opt.provider;
                                ctrl.add_member_draft.auth = opt.auth;
                            }
                        });
                        ui.add_space(3.0);
                    }
                });

            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new("Add to Team")
                                    .strong()
                                    .size(12.0)
                                    .color(palette.accent_text),
                            )
                            .fill(palette.accent)
                            .corner_radius(CornerRadius::same(7)),
                        )
                        .clicked()
                    {
                        add_clicked = true;
                    }
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new("Cancel")
                                    .size(12.0)
                                    .color(palette.text_secondary),
                            )
                            .fill(Color32::TRANSPARENT)
                            .stroke(Stroke::NONE),
                        )
                        .clicked()
                    {
                        close = true;
                    }
                });
            });
        });

    if add_clicked {
        ctrl.commit_add_teammate();
        close = true;
    }
    if close {
        ctrl.overlay = AiTeamOverlay::None;
    }
}

/// Renders the Accounts & Safe Mode policy sheet.
pub(crate) fn show_accounts_safety_modal(
    ctrl: &mut AiTeamController,
    ctx: &egui::Context,
    palette: &AiPalette,
) {
    let mut close = show_modal_backdrop(ctx, "ai_team_accounts_safety", palette);
    let detected = ctrl.detected_providers.clone();

    egui::Window::new("Accounts & Safe Mode")
        .id(egui::Id::new("ai_team_accounts_safety_modal"))
        .order(egui::Order::Foreground)
        .title_bar(false)
        .collapsible(false)
        .resizable(false)
        .default_width(580.0)
        .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
        .frame(elevated_frame(palette))
        .show(ctx, |ui| {
            ui.set_min_width(540.0);
            ui.horizontal(|ui| {
                let (ic, _) = ui.allocate_exact_size(Vec2::splat(18.0), egui::Sense::hover());
                icons::paint_shield_icon(ui.painter(), ic, palette.success);
                ui.label(
                    RichText::new("Accounts & Safe Mode Compliance")
                        .strong()
                        .size(15.5)
                        .color(palette.text_primary),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if icon_button(ui, palette, false, "Close (Esc)", icons::paint_close_icon)
                        .clicked()
                    {
                        close = true;
                    }
                });
            });

            ui.add_space(6.0);
            let banner_tint = if palette.is_light { 0.10 } else { 0.14 };
            egui::Frame::NONE
                .fill(blend_color(
                    palette.elevated_bg,
                    palette.success,
                    banner_tint,
                ))
                .stroke(Stroke::new(1.0_f32, with_alpha(palette.success, 120)))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::same(8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(
                        RichText::new(
                            "Mandatory Safe Mode Active: Vimrs only launches verified official CLI binaries via ACP and NEVER reads, copies, stores, or logs OAuth tokens or credentials.",
                        )
                        .size(11.5)
                        .color(palette.text_primary),
                    );
                });

            ui.add_space(8.0);
            ui.label(
                RichText::new("OFFICIAL CLI PROVIDERS")
                    .size(10.0)
                    .strong()
                    .color(palette.text_muted),
            );
            ui.add_space(4.0);

            for det in &detected {
                card_frame(palette).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    let readiness = det.readiness();
                    let reason = det.readiness_reason();
                    ui.horizontal(|ui| {
                        let pill_tint = if palette.is_light { 0.12 } else { 0.16 };
                        let (dot_color, pill_fill, pill_fg) = match readiness {
                            ProviderReadiness::Ready => (
                                palette.success,
                                blend_color(palette.card_bg, palette.success, pill_tint),
                                palette.success,
                            ),
                            ProviderReadiness::NeedsApiKey => (
                                palette.warning,
                                blend_color(palette.card_bg, palette.warning, pill_tint),
                                palette.warning,
                            ),
                            ProviderReadiness::PolicyBlocked => (
                                palette.danger,
                                blend_color(palette.card_bg, palette.danger, pill_tint),
                                palette.danger,
                            ),
                            ProviderReadiness::NotInstalled => {
                                (palette.text_muted, palette.pill_bg, palette.text_muted)
                            }
                        };
                        status_dot(ui, dot_color, false);
                        ui.label(
                            RichText::new(det.provider.display_name())
                                .strong()
                                .size(12.0)
                                .color(palette.text_primary),
                        );
                        pill_badge(
                            ui,
                            det.provider.binary_name(),
                            palette.pill_bg,
                            palette.text_secondary,
                        );
                        let status_badge =
                            pill_badge(ui, det.status_label(), pill_fill, pill_fg);
                        if let Some(ref why) = reason {
                            status_badge.on_hover_text(why);
                        } else if let Some(ref bin_path) = det.binary_path {
                            status_badge.on_hover_text(bin_path.display().to_string());
                        }
                        if det.installed {
                            if let Some(ref version) = det.version {
                                let trimmed = version.trim();
                                if !trimmed.is_empty() {
                                    let short_ver: String = trimmed.chars().take(28).collect();
                                    pill_badge(
                                        ui,
                                        &short_ver,
                                        palette.pill_bg,
                                        palette.text_muted,
                                    )
                                    .on_hover_text(trimmed);
                                }
                            }
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new("Login in Terminal")
                                            .size(11.0)
                                            .color(palette.accent_fg),
                                    )
                                    .fill(palette.accent_soft)
                                    .stroke(Stroke::new(1.0_f32, with_alpha(palette.accent, 100)))
                                    .corner_radius(CornerRadius::same(6)),
                                )
                                .on_hover_text(det.login_command.command_line())
                                .clicked()
                            {
                                match launch_login_in_terminal(det.login_command) {
                                    Ok(msg) | Err(msg) => ctrl.set_status_notice(msg),
                                }
                            }
                        });
                    });
                    let note_text = reason.as_deref().unwrap_or(&det.policy_note);
                    ui.label(
                        RichText::new(note_text)
                            .size(10.5)
                            .color(if readiness == ProviderReadiness::NeedsApiKey {
                                palette.warning
                            } else {
                                palette.text_muted
                            }),
                    );
                });
                ui.add_space(4.0);
            }

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if ui
                    .add(
                        egui::Button::new(
                            RichText::new("Re-scan CLIs").size(11.5).color(palette.text_primary),
                        )
                        .fill(palette.pill_bg)
                        .stroke(Stroke::new(1.0_f32, palette.border))
                        .corner_radius(CornerRadius::same(6)),
                    )
                    .clicked()
                {
                    ctrl.refresh_detected_providers();
                }

                if ui
                    .add(
                        egui::Button::new(
                            RichText::new("Stop All")
                                .strong()
                                .size(11.5)
                                .color(contrasting_text_color(palette.danger)),
                        )
                        .fill(palette.danger)
                        .corner_radius(CornerRadius::same(6)),
                    )
                    .clicked()
                {
                    ctrl.stop_all();
                }
            });
        });

    if close {
        ctrl.overlay = AiTeamOverlay::None;
    }
}

fn menu_row(
    ui: &mut egui::Ui,
    label: &str,
    shortcut: Option<&str>,
    fg: Color32,
    palette: &AiPalette,
    paint_icon: impl FnOnce(&egui::Painter, Rect, Color32),
) -> bool {
    let desired = Vec2::new(ui.available_width().max(244.0), 26.0);
    let (rect, resp) = ui.allocate_exact_size(desired, egui::Sense::click());
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        if resp.hovered() {
            painter.rect_filled(rect, CornerRadius::same(6), palette.hover_bg);
        }
        let icon_rect = Rect::from_center_size(
            Pos2::new(rect.min.x + 14.0, rect.center().y),
            Vec2::splat(14.0),
        );
        paint_icon(painter, icon_rect, fg);
        painter.text(
            Pos2::new(rect.min.x + 30.0, rect.center().y),
            egui::Align2::LEFT_CENTER,
            label,
            egui::FontId::proportional(12.0),
            fg,
        );
        if let Some(hint) = shortcut {
            painter.text(
                Pos2::new(rect.max.x - 8.0, rect.center().y),
                egui::Align2::RIGHT_CENTER,
                hint,
                egui::FontId::monospace(10.0),
                palette.text_muted,
            );
        }
    }
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp.clicked()
}
