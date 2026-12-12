//! Local `SKILL.md` browser tab, source filtering, active skill pinning, and Markdown preview
//! sheet for the Vimrs AI Team panel.
//!
//! Discovers local skills from workspace and user directories via [`vimrs_agents::SkillRegistry`]
//! without blocking the UI thread on idle frames (0% idle CPU).

use std::path::PathBuf;

use egui::{Color32, CornerRadius, Margin, RichText, Stroke, Vec2};
use vimrs_agents::{Skill, SkillRegistry, SkillScope};

use crate::agents_panel::ai_team_modals::show_modal_backdrop;
use crate::agents_panel::{AiTeamAction, AiTeamController, AiTeamOverlay, AiTeamTab};
use crate::icons;
use crate::markdown::{render_markdown, MarkdownAction};
use crate::ui_theme::{
    card_frame, elevated_frame, icon_button, pill_badge, removable_pill, with_alpha, AiPalette,
};

/// Source filter pill selected in the Local Skills tab.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SkillSourceFilter {
    /// Show skills from all discovered roots.
    #[default]
    All,
    /// Show workspace-local skills (`.agents/skills`, `.claude/skills`, etc.).
    Workspace,
    /// Show user-global skills (`~/.agents/skills`, `~/.claude/skills`, etc.).
    User,
    /// Show skills located under `claude` directories.
    Claude,
    /// Show skills located under `gemini` directories.
    Gemini,
    /// Show skills located under `codex` directories.
    Codex,
    /// Show skills located under `opencode` directories.
    OpenCode,
}

impl SkillSourceFilter {
    /// All standard filter pills in display order.
    pub const ALL: [Self; 7] = [
        Self::All,
        Self::Workspace,
        Self::User,
        Self::Claude,
        Self::Gemini,
        Self::Codex,
        Self::OpenCode,
    ];

    /// Short display label for the filter pill.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Workspace => "Workspace",
            Self::User => "User",
            Self::Claude => "Claude",
            Self::Gemini => "Gemini",
            Self::Codex => "Codex",
            Self::OpenCode => "OpenCode",
        }
    }

    /// Returns `true` if `skill` matches this source filter.
    #[must_use]
    pub fn matches(self, skill: &Skill) -> bool {
        let src = skill.meta.source_label.to_ascii_lowercase();
        match self {
            Self::All => true,
            Self::Workspace => skill.meta.scope == SkillScope::Workspace,
            Self::User => skill.meta.scope == SkillScope::User,
            Self::Claude => src.contains("claude"),
            Self::Gemini => src.contains("gemini"),
            Self::Codex => src.contains("codex"),
            Self::OpenCode => src.contains("opencode"),
        }
    }
}

/// UI state for the Local Skills browser tab and `SKILL.md` preview sheet.
#[derive(Clone, Debug, Default)]
pub struct SkillsUiState {
    /// Case-insensitive search query matching skill name, description, or source.
    pub search_query: String,
    /// Active source filter pill.
    pub filter: SkillSourceFilter,
    /// Canonical names of skills currently pinned/active for prompt injection.
    pub pinned_skills: Vec<String>,
    /// Canonical skill name currently opened in the `SKILL.md` preview modal.
    pub preview_skill_name: Option<String>,
    /// Optional target teammate handle selected for direct skill invocation (`None` = Auto).
    pub run_target_agent: Option<String>,
    /// Optional argument input when running a skill directly from the preview modal.
    pub preview_run_args: String,
    /// Whether non-fatal discovery warnings are expanded.
    pub warnings_expanded: bool,
}

impl SkillsUiState {
    /// Returns `true` if `skill_name` (case-insensitive) is currently pinned.
    #[must_use]
    pub fn is_pinned(&self, skill_name: &str) -> bool {
        self.pinned_skills
            .iter()
            .any(|s| s.eq_ignore_ascii_case(skill_name))
    }

    /// Toggles pin/active status for `skill_name`, returning the new active state.
    pub fn toggle_pin(&mut self, skill_name: &str) -> bool {
        if let Some(pos) = self
            .pinned_skills
            .iter()
            .position(|s| s.eq_ignore_ascii_case(skill_name))
        {
            self.pinned_skills.remove(pos);
            false
        } else {
            self.pinned_skills.push(skill_name.to_string());
            true
        }
    }

    /// Removes a pinned skill by case-insensitive name.
    pub fn unpin(&mut self, skill_name: &str) {
        self.pinned_skills
            .retain(|s| !s.eq_ignore_ascii_case(skill_name));
    }

    /// Retains only pinned skills that still exist in `registry` after a reload.
    pub fn prune_missing(&mut self, registry: &SkillRegistry) {
        self.pinned_skills
            .retain(|name| registry.get(name).is_some());
        if let Some(preview) = &self.preview_skill_name {
            if registry.get(preview).is_none() {
                self.preview_skill_name = None;
            }
        }
    }
}

/// Filters and ranks skills from `registry` by `search_query` and `filter`.
#[must_use]
pub fn filtered_skills<'a>(
    registry: &'a SkillRegistry,
    search_query: &str,
    filter: SkillSourceFilter,
) -> Vec<&'a Skill> {
    let base: Vec<&Skill> = if search_query.trim().is_empty() {
        registry.list().iter().collect()
    } else {
        registry.search(search_query)
    };
    base.into_iter()
        .filter(|skill| filter.matches(skill))
        .collect()
}

/// Renders the Local Skills browser tab inside the AI Team drawer or inspector column.
pub(crate) fn show_skills_tab(
    ctrl: &mut AiTeamController,
    ctx: &egui::Context,
    ui: &mut egui::Ui,
    palette: &AiPalette,
) -> Option<AiTeamAction> {
    let mut action: Option<AiTeamAction> = None;

    // Header bar: count badge + Reload button
    ui.horizontal(|ui| {
        let (icon_rect, _) = ui.allocate_exact_size(Vec2::splat(16.0), egui::Sense::hover());
        icons::paint_skill_icon(ui.painter(), icon_rect, palette.accent_fg);

        ui.label(
            RichText::new("Local Skills")
                .strong()
                .size(13.5)
                .color(palette.text_primary),
        );
        let count_text = format!("{}", ctrl.skills.len());
        pill_badge(ui, &count_text, palette.accent_soft, palette.accent_fg);

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let reload_resp = icon_button(
                ui,
                palette,
                false,
                "Reload SKILL.md directories",
                icons::paint_refresh_icon,
            );
            if reload_resp.clicked() {
                let total = ctrl.reload_skills();
                ctrl.set_status_notice(format!("Reloaded {total} local skills"));
            }
        });
    });

    ui.add_space(6.0);

    // Search box
    egui::Frame::NONE
        .fill(palette.composer_bg)
        .stroke(Stroke::new(1.0_f32, palette.border))
        .corner_radius(CornerRadius::same(7))
        .inner_margin(Margin::symmetric(8, 5))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                let (s_rect, _) = ui.allocate_exact_size(Vec2::splat(14.0), egui::Sense::hover());
                icons::paint_search_icon(ui.painter(), s_rect, palette.text_muted);

                let te = egui::TextEdit::singleline(&mut ctrl.skills_ui.search_query)
                    .hint_text("Search local skills (/name or description)...")
                    .frame(false)
                    .desired_width(ui.available_width() - 24.0);
                ui.add(te);

                if !ctrl.skills_ui.search_query.is_empty()
                    && icon_button(ui, palette, false, "Clear search", icons::paint_close_icon)
                        .clicked()
                {
                    ctrl.skills_ui.search_query.clear();
                }
            });
        });

    ui.add_space(6.0);

    // Source filter pills
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);
        for filter in SkillSourceFilter::ALL {
            // Always show All / Workspace / User; show provider-specific filters when matching skills exist
            // or when currently selected.
            let count = ctrl
                .skills
                .list()
                .iter()
                .filter(|s| filter.matches(s))
                .count();
            let always_show = matches!(
                filter,
                SkillSourceFilter::All | SkillSourceFilter::Workspace | SkillSourceFilter::User
            );
            if !always_show && count == 0 && ctrl.skills_ui.filter != filter {
                continue;
            }
            let selected = ctrl.skills_ui.filter == filter;
            let fill = if selected {
                palette.pill_active_bg
            } else {
                palette.pill_bg
            };
            let fg = if selected {
                palette.accent_fg
            } else {
                palette.text_secondary
            };
            let label = if filter == SkillSourceFilter::All || count > 0 {
                format!("{} ({})", filter.label(), count)
            } else {
                filter.label().to_string()
            };
            let resp = egui::Button::new(RichText::new(label).size(11.0).color(fg))
                .fill(fill)
                .stroke(Stroke::new(
                    1.0_f32,
                    if selected {
                        with_alpha(palette.accent, 140)
                    } else {
                        palette.border
                    },
                ))
                .corner_radius(CornerRadius::same(11));
            if ui.add(resp).clicked() {
                ctrl.skills_ui.filter = filter;
            }
        }
    });

    // Active / Pinned summary strip
    if !ctrl.skills_ui.pinned_skills.is_empty() {
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);
            ui.label(
                RichText::new("Active:")
                    .size(11.0)
                    .strong()
                    .color(palette.text_secondary),
            );
            let pinned_snapshot = ctrl.skills_ui.pinned_skills.clone();
            for name in pinned_snapshot {
                let pill_label = format!("/{name}");
                if removable_pill(ui, &pill_label, palette.accent, palette) {
                    ctrl.skills_ui.unpin(&name);
                }
            }
        });
    }

    // Target agent picker for direct 1-click skill invocation
    let member_names: Vec<String> = ctrl.team.members.iter().map(|m| m.name.clone()).collect();
    if !member_names.is_empty() {
        ui.add_space(6.0);
        show_run_target_picker(
            ui,
            &member_names,
            &mut ctrl.skills_ui.run_target_agent,
            palette,
        );
    }

    ui.add_space(6.0);

    // Collect owned view data to avoid borrow conflicts while mutating ctrl
    let matching: Vec<(String, String, Option<String>, String, SkillScope, PathBuf)> =
        filtered_skills(
            &ctrl.skills,
            &ctrl.skills_ui.search_query,
            ctrl.skills_ui.filter,
        )
        .into_iter()
        .map(|s| {
            (
                s.meta.name.clone(),
                s.meta.description.clone(),
                s.meta.argument_hint.clone(),
                s.meta.source_label.clone(),
                s.meta.scope,
                s.meta.skill_file.clone(),
            )
        })
        .collect();

    let mut skill_to_run: Option<String> = None;

    egui::ScrollArea::vertical()
        .id_salt("ai_team_skills_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            if matching.is_empty() {
                card_frame(palette).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.vertical_centered(|ui| {
                        ui.add_space(8.0);
                        ui.label(
                            RichText::new("No matching local skills")
                                .strong()
                                .size(13.0)
                                .color(palette.text_primary),
                        );
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(
                                "Place SKILL.md folders in .agents/skills/ or ~/.agents/skills/ and click Reload.",
                            )
                            .size(11.5)
                            .color(palette.text_muted),
                        );
                        ui.add_space(8.0);
                    });
                });
            } else {
                for (name, desc, arg_hint, source_label, scope, skill_file) in matching {
                    let is_pinned = ctrl.skills_ui.is_pinned(&name);
                    let border_color = if is_pinned {
                        with_alpha(palette.accent, 170)
                    } else {
                        palette.border
                    };
                    egui::Frame::NONE
                        .fill(palette.card_bg)
                        .stroke(Stroke::new(1.0_f32, border_color))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::same(9))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());

                            // Top row: skill icon + /name + source badge
                            ui.horizontal_wrapped(|ui| {
                                let (ic_rect, _) = ui
                                    .allocate_exact_size(Vec2::splat(13.0), egui::Sense::hover());
                                icons::paint_skill_icon(
                                    ui.painter(),
                                    ic_rect,
                                    if is_pinned {
                                        palette.accent
                                    } else {
                                        palette.text_secondary
                                    },
                                );
                                ui.label(
                                    RichText::new(format!("/{name}"))
                                        .strong()
                                        .size(12.5)
                                        .color(palette.text_primary),
                                );
                                if let Some(hint) = &arg_hint {
                                    ui.label(
                                        RichText::new(hint)
                                            .monospace()
                                            .size(10.5)
                                            .color(palette.text_muted),
                                    );
                                }
                                let (badge_fill, badge_fg) = match scope {
                                    SkillScope::Workspace => (
                                        with_alpha(palette.success, 32),
                                        palette.success,
                                    ),
                                    SkillScope::User | SkillScope::Custom => {
                                        (palette.pill_bg, palette.text_muted)
                                    }
                                };
                                pill_badge(ui, &source_label, badge_fill, badge_fg);
                            });

                            if !desc.is_empty() {
                                ui.add_space(3.0);
                                let preview_desc: String = if desc.chars().count() > 140 {
                                    let truncated: String = desc.chars().take(137).collect();
                                    format!("{truncated}...")
                                } else {
                                    desc
                                };
                                ui.label(
                                    RichText::new(preview_desc)
                                        .size(11.5)
                                        .color(palette.text_secondary),
                                );
                            }

                            ui.add_space(6.0);

                            // Action row: Run on Target, Use in Chat, Pin/Active, Preview, Open File
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = Vec2::new(5.0, 4.0);
                                let run_label = match &ctrl.skills_ui.run_target_agent {
                                    Some(agent) => format!("Run @{agent}"),
                                    None => "Run".to_string(),
                                };
                                if ui
                                    .add(
                                        egui::Button::new(
                                            RichText::new(run_label)
                                                .strong()
                                                .size(11.0)
                                                .color(palette.accent_text),
                                        )
                                        .fill(palette.accent)
                                        .corner_radius(CornerRadius::same(6)),
                                    )
                                    .on_hover_text(
                                        "Invoke this skill immediately on the selected target agent",
                                    )
                                    .clicked()
                                {
                                    skill_to_run = Some(name.clone());
                                }

                                let pin_label = if is_pinned { "Active" } else { "Pin" };
                                let pin_fill = if is_pinned {
                                    palette.accent_soft
                                } else {
                                    palette.pill_bg
                                };
                                let pin_fg = if is_pinned {
                                    palette.accent_fg
                                } else {
                                    palette.text_primary
                                };
                                if ui
                                    .add(
                                        egui::Button::new(
                                            RichText::new(pin_label).size(11.0).color(pin_fg),
                                        )
                                        .fill(pin_fill)
                                        .stroke(Stroke::new(
                                            1.0_f32,
                                            if is_pinned {
                                                with_alpha(palette.accent, 140)
                                            } else {
                                                palette.border
                                            },
                                        ))
                                        .corner_radius(CornerRadius::same(6)),
                                    )
                                    .on_hover_text(
                                        "Pin skill to automatically inject into AI Team prompts",
                                    )
                                    .clicked()
                                {
                                    let now_pinned = ctrl.skills_ui.toggle_pin(&name);
                                    let status = if now_pinned {
                                        format!("Pinned /{name} for active prompts")
                                    } else {
                                        format!("Unpinned /{name}")
                                    };
                                    ctrl.set_status_notice(status);
                                }

                                if ui
                                    .add(
                                        egui::Button::new(
                                            RichText::new("Use")
                                                .size(11.0)
                                                .color(palette.accent_fg),
                                        )
                                        .fill(palette.accent_soft)
                                        .stroke(Stroke::new(1.0_f32, with_alpha(palette.accent, 90)))
                                        .corner_radius(CornerRadius::same(6)),
                                    )
                                    .on_hover_text(
                                        "Insert /skill into chat composer (preserves existing @agent prefix)",
                                    )
                                    .clicked()
                                {
                                    ctrl.insert_skill_into_composer(&name);
                                    ctrl.active_tab = AiTeamTab::Chat;
                                }

                                if ui
                                    .add(
                                        egui::Button::new(
                                            RichText::new("Preview")
                                                .size(11.0)
                                                .color(palette.text_secondary),
                                        )
                                        .fill(palette.pill_bg)
                                        .stroke(Stroke::new(1.0_f32, palette.border))
                                        .corner_radius(CornerRadius::same(6)),
                                    )
                                    .on_hover_text("Preview SKILL.md instructions")
                                    .clicked()
                                {
                                    ctrl.skills_ui.preview_skill_name = Some(name.clone());
                                    ctrl.skills_ui.preview_run_args.clear();
                                    ctrl.overlay = AiTeamOverlay::SkillPreview;
                                }

                                if ui
                                    .add(
                                        egui::Button::new(
                                            RichText::new("Open")
                                                .size(11.0)
                                                .color(palette.text_muted),
                                        )
                                        .fill(Color32::TRANSPARENT)
                                        .stroke(Stroke::new(1.0_f32, palette.border))
                                        .corner_radius(CornerRadius::same(6)),
                                    )
                                    .on_hover_text(format!("Open {}", skill_file.display()))
                                    .clicked()
                                {
                                    action = Some(AiTeamAction::OpenFile(skill_file));
                                }
                            });
                        });
                    ui.add_space(6.0);
                }
            }

            // Scanned roots & non-fatal warnings footer
            if !ctrl.skills.scanned_roots().is_empty() || !ctrl.skills.warnings().is_empty() {
                ui.add_space(4.0);
                let roots_count = ctrl.skills.scanned_roots().len();
                let warn_count = ctrl.skills.warnings().len();
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("Scanned {roots_count} directories"))
                            .size(10.5)
                            .color(palette.text_muted),
                    );
                    if warn_count > 0 {
                        let toggle_label = if ctrl.skills_ui.warnings_expanded {
                            format!("Hide {warn_count} warnings")
                        } else {
                            format!("{warn_count} warnings")
                        };
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new(toggle_label)
                                        .size(10.5)
                                        .color(palette.warning),
                                )
                                .fill(Color32::TRANSPARENT)
                                .stroke(Stroke::NONE),
                            )
                            .clicked()
                        {
                            ctrl.skills_ui.warnings_expanded = !ctrl.skills_ui.warnings_expanded;
                        }
                    }
                });
                if ctrl.skills_ui.warnings_expanded {
                    for warn in ctrl.skills.warnings() {
                        ui.label(RichText::new(warn).size(10.5).color(palette.warning));
                    }
                }
            }
        });

    if let Some(skill_name) = skill_to_run {
        let target = ctrl.skills_ui.run_target_agent.clone();
        ctrl.invoke_skill_on_agent(&skill_name, target.as_deref(), "", ctx);
    }

    action
}

fn show_run_target_picker(
    ui: &mut egui::Ui,
    member_names: &[String],
    selected_target: &mut Option<String>,
    palette: &AiPalette,
) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);
        ui.label(
            RichText::new("Run on:")
                .size(10.5)
                .strong()
                .color(palette.text_muted),
        );

        let auto_selected = selected_target.is_none();
        if ui
            .add(
                egui::Button::new(RichText::new("Auto").size(10.5).color(if auto_selected {
                    palette.accent_fg
                } else {
                    palette.text_secondary
                }))
                .fill(if auto_selected {
                    palette.pill_active_bg
                } else {
                    palette.pill_bg
                })
                .stroke(Stroke::new(
                    1.0_f32,
                    if auto_selected {
                        with_alpha(palette.accent, 140)
                    } else {
                        palette.border
                    },
                ))
                .corner_radius(CornerRadius::same(10)),
            )
            .on_hover_text("Route skill using team mode defaults")
            .clicked()
        {
            *selected_target = None;
        }

        for name in member_names {
            let is_sel = selected_target
                .as_deref()
                .is_some_and(|t| t.eq_ignore_ascii_case(name));
            if ui
                .add(
                    egui::Button::new(RichText::new(format!("@{name}")).size(10.5).color(
                        if is_sel {
                            palette.accent_fg
                        } else {
                            palette.text_secondary
                        },
                    ))
                    .fill(if is_sel {
                        palette.pill_active_bg
                    } else {
                        palette.pill_bg
                    })
                    .stroke(Stroke::new(
                        1.0_f32,
                        if is_sel {
                            with_alpha(palette.accent, 140)
                        } else {
                            palette.border
                        },
                    ))
                    .corner_radius(CornerRadius::same(10)),
                )
                .on_hover_text(format!("Run skills directly on @{name}"))
                .clicked()
            {
                *selected_target = Some(name.clone());
            }
        }
    });
}

/// Renders the `SKILL.md` Markdown preview modal sheet when `overlay == AiTeamOverlay::SkillPreview`.
pub(crate) fn show_skill_preview_modal(
    ctrl: &mut AiTeamController,
    ctx: &egui::Context,
    palette: &AiPalette,
) -> Option<AiTeamAction> {
    let skill_name = ctrl.skills_ui.preview_skill_name.clone()?;
    let Some(skill) = ctrl.skills.get(&skill_name).cloned() else {
        ctrl.overlay = AiTeamOverlay::None;
        ctrl.skills_ui.preview_skill_name = None;
        return None;
    };

    let mut action: Option<AiTeamAction> = None;
    let mut close_requested = show_modal_backdrop(ctx, "ai_team_skill_preview", palette);
    let mut run_requested = false;
    let is_pinned = ctrl.skills_ui.is_pinned(&skill.meta.name);
    let rendered_body = skill.rendered_body();
    let member_names: Vec<String> = ctrl.team.members.iter().map(|m| m.name.clone()).collect();

    egui::Window::new("Skill Preview")
        .id(egui::Id::new("ai_team_skill_preview_modal"))
        .order(egui::Order::Foreground)
        .title_bar(false)
        .collapsible(false)
        .resizable(true)
        .default_size(Vec2::new(620.0, 560.0))
        .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
        .frame(elevated_frame(palette))
        .show(ctx, |ui| {
            // Header
            ui.horizontal(|ui| {
                let (ic_rect, _) = ui.allocate_exact_size(Vec2::splat(18.0), egui::Sense::hover());
                icons::paint_skill_icon(ui.painter(), ic_rect, palette.accent_fg);

                ui.label(
                    RichText::new(format!("/{}", skill.meta.name))
                        .strong()
                        .size(16.0)
                        .color(palette.text_primary),
                );
                if let Some(ver) = &skill.meta.version {
                    pill_badge(ui, ver, palette.pill_bg, palette.text_secondary);
                }
                pill_badge(
                    ui,
                    &skill.meta.source_label,
                    palette.accent_soft,
                    palette.accent_fg,
                );

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if icon_button(ui, palette, false, "Close (Esc)", icons::paint_close_icon)
                        .clicked()
                    {
                        close_requested = true;
                    }
                });
            });

            if !skill.meta.description.is_empty() {
                ui.add_space(4.0);
                ui.label(
                    RichText::new(&skill.meta.description)
                        .size(12.0)
                        .color(palette.text_secondary),
                );
            }

            ui.add_space(4.0);
            ui.label(
                RichText::new(skill.meta.skill_file.display().to_string())
                    .monospace()
                    .size(10.5)
                    .color(palette.text_muted),
            );

            ui.add_space(8.0);
            if !member_names.is_empty() {
                show_run_target_picker(
                    ui,
                    &member_names,
                    &mut ctrl.skills_ui.run_target_agent,
                    palette,
                );
                ui.add_space(6.0);
            }

            // Optional arguments input + Run / Pin / Use / Open actions
            ui.horizontal(|ui| {
                let arg_hint = skill
                    .meta
                    .argument_hint
                    .as_deref()
                    .unwrap_or("Optional arguments...");
                ui.add(
                    egui::TextEdit::singleline(&mut ctrl.skills_ui.preview_run_args)
                        .hint_text(arg_hint)
                        .desired_width(230.0),
                );
                let run_label = match &ctrl.skills_ui.run_target_agent {
                    Some(agent) => format!("Run on @{agent}"),
                    None => "Run Skill".to_string(),
                };
                if ui
                    .add(
                        egui::Button::new(
                            RichText::new(run_label)
                                .strong()
                                .size(11.5)
                                .color(palette.accent_text),
                        )
                        .fill(palette.accent)
                        .corner_radius(CornerRadius::same(6)),
                    )
                    .clicked()
                {
                    run_requested = true;
                }
            });

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let pin_label = if is_pinned {
                    "Pinned (Active)"
                } else {
                    "Pin for Prompts"
                };
                if ui
                    .add(
                        egui::Button::new(RichText::new(pin_label).size(11.5).color(
                            if is_pinned {
                                palette.accent_text
                            } else {
                                palette.text_primary
                            },
                        ))
                        .fill(if is_pinned {
                            palette.accent
                        } else {
                            palette.pill_bg
                        })
                        .stroke(Stroke::new(1.0_f32, palette.border))
                        .corner_radius(CornerRadius::same(6)),
                    )
                    .clicked()
                {
                    ctrl.skills_ui.toggle_pin(&skill.meta.name);
                }

                if ui
                    .add(
                        egui::Button::new(
                            RichText::new("Use in Chat")
                                .size(11.5)
                                .color(palette.accent_fg),
                        )
                        .fill(palette.accent_soft)
                        .stroke(Stroke::new(1.0_f32, with_alpha(palette.accent, 110)))
                        .corner_radius(CornerRadius::same(6)),
                    )
                    .clicked()
                {
                    ctrl.insert_skill_into_composer(&skill.meta.name);
                    ctrl.active_tab = AiTeamTab::Chat;
                    close_requested = true;
                }

                if ui
                    .add(
                        egui::Button::new(
                            RichText::new("Open SKILL.md")
                                .size(11.5)
                                .color(palette.text_secondary),
                        )
                        .fill(palette.pill_bg)
                        .stroke(Stroke::new(1.0_f32, palette.border))
                        .corner_radius(CornerRadius::same(6)),
                    )
                    .clicked()
                {
                    action = Some(AiTeamAction::OpenFile(skill.meta.skill_file.clone()));
                    close_requested = true;
                }
            });

            ui.add_space(8.0);
            ui.separator();
            ui.add_space(6.0);

            egui::ScrollArea::vertical()
                .id_salt("ai_team_skill_preview_body")
                .max_height(340.0)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    if let Some(md_act) = render_markdown(
                        ui,
                        ("skill_preview", &skill.meta.name),
                        &rendered_body,
                        palette,
                    ) {
                        match md_act {
                            MarkdownAction::Copy(code) => {
                                ctx.copy_text(code);
                                ctrl.set_status_notice(
                                    "Copied code block to clipboard".to_string(),
                                );
                            }
                            MarkdownAction::InsertCode(code) => {
                                action = Some(AiTeamAction::InsertCode(code));
                                close_requested = true;
                            }
                        }
                    }
                });
        });

    if run_requested {
        let target = ctrl.skills_ui.run_target_agent.clone();
        let args = std::mem::take(&mut ctrl.skills_ui.preview_run_args);
        ctrl.invoke_skill_on_agent(&skill.meta.name, target.as_deref(), &args, ctx);
        return action;
    }

    if close_requested {
        ctrl.overlay = AiTeamOverlay::None;
        ctrl.skills_ui.preview_skill_name = None;
    }

    action
}
