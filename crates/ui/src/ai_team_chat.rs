//! Rich AI Team chat stream, collapsible tool diff cards, permission banners, live streaming
//! renderer, and bottom-anchored multiline composer with keyboard-navigable `@` / `/`
//! autocomplete.

use std::time::Duration;

use egui::{Color32, CornerRadius, Margin, Pos2, Rect, RichText, Stroke, Vec2};
use vimrs_agents::{
    active_slash_token, autocomplete_slash, PermissionDecision, SkillRegistry, SlashCompletionKind,
    TeamMember,
};

use crate::agents_panel::ai_team_view::show_quick_start_card;
use crate::agents_panel::{
    compute_mention_candidates, parse_hex_color32, split_leading_mentions, AiTeamAction,
    AiTeamController, AiTeamTab, ComposerTarget, MemberRuntimeStatus, MentionCandidate,
    TimelineKind,
};
use crate::icons;
use crate::markdown::{render_diff_block_with_id, render_markdown, DiffViewLine, MarkdownAction};
use crate::ui_theme::{
    card_frame, contrasting_text_color, elevated_frame, icon_button, keycap_chip,
    member_text_color, pill_badge, removable_pill, status_dot, truncate_text_to_width, with_alpha,
    AiPalette,
};

/// Single owned suggestion item shown in the `/` slash command & local skill autocomplete popover.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlashPopupItem {
    /// Command or skill token without leading `/` (e.g. `"mode"`, `"at-commit"`).
    pub command: String,
    /// Concise description displayed beside the command.
    pub description: String,
    /// Optional argument usage hint.
    pub argument_hint: Option<String>,
    /// Source badge label (`"built-in"`, `".agents/skills"`, etc.).
    pub source_label: String,
    /// Whether this entry is a built-in command or a local `SKILL.md` skill.
    pub kind: SlashCompletionKind,
}

/// Active composer autocomplete popup payload (`/` slash commands/skills or `@` mentions).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ComposerPopupKind {
    /// Slash-command and local-skill autocomplete at start of composer input.
    Slash {
        /// Byte offset of the leading `/` in the composer text.
        replace_start: usize,
        /// Matching built-in commands and discovered skills.
        items: Vec<SlashPopupItem>,
    },
    /// `@` mention autocomplete preserving both English handles and Thai role aliases.
    Mention {
        /// Byte offset of `@` in the composer text.
        replace_start: usize,
        /// Matching team members and `@all` / `@ทุกคน`.
        items: Vec<MentionCandidate>,
    },
}

impl ComposerPopupKind {
    /// Total number of selectable candidates in this popup.
    #[must_use]
    pub fn len(&self) -> usize {
        match self {
            Self::Slash { items, .. } => items.len(),
            Self::Mention { items, .. } => items.len(),
        }
    }

    /// Returns `true` if the popup has zero candidates.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Ephemeral UI state for composer autocomplete keyboard navigation.
#[derive(Clone, Debug, Default)]
pub struct ComposerAutocompleteState {
    /// Highlighted candidate index inside the active popup.
    pub selected_idx: usize,
    /// Last composer text where the user explicitly pressed `Esc` to dismiss the popup.
    pub dismissed_text: Option<String>,
}

/// Computes the active composer autocomplete popup (`/` commands/skills or `@` mentions).
///
/// Triggers `/` autocomplete both at the start of the composer (built-in commands + local
/// skills) and immediately after leading `@mention` prefixes (e.g. `@codex /at-review`,
/// filtering to local skills so targeted invocation is seamless).
#[must_use]
pub fn compute_composer_popup(
    composer_text: &str,
    members: &[&TeamMember],
    registry: &SkillRegistry,
) -> Option<ComposerPopupKind> {
    // 1. Slash completion at start of input OR after leading `@mention ` prefix(es)
    //    via the shared backend `active_slash_token` helper.
    if let Some((slash_offset, after_slash, after_mentions)) = active_slash_token(composer_text) {
        let matches: Vec<SlashPopupItem> = autocomplete_slash(after_slash, registry)
            .into_iter()
            .filter(|c| !after_mentions || c.kind == SlashCompletionKind::Skill)
            .take(12)
            .map(|c| SlashPopupItem {
                command: c.command,
                description: c.description,
                argument_hint: c.argument_hint,
                source_label: c.source_label,
                kind: c.kind,
            })
            .collect();
        if !matches.is_empty() {
            return Some(ComposerPopupKind::Slash {
                replace_start: slash_offset,
                items: matches,
            });
        }
    }

    // 2. `@` mention completion (English names + Thai roles + `@all` / `@ทุกคน`).
    if let Some((at_idx, candidates)) = compute_mention_candidates(composer_text, members) {
        return Some(ComposerPopupKind::Mention {
            replace_start: at_idx,
            items: candidates.into_iter().take(12).collect(),
        });
    }

    None
}

/// Applies the selected candidate at `idx` into `composer_text`.
///
/// Returns `true` if a candidate was inserted.
pub fn apply_popup_selection(
    composer_text: &mut String,
    popup: &ComposerPopupKind,
    idx: usize,
) -> bool {
    match popup {
        ComposerPopupKind::Slash {
            replace_start,
            items,
        } => {
            let Some(item) = items.get(idx) else {
                return false;
            };
            composer_text.truncate(*replace_start);
            composer_text.push('/');
            composer_text.push_str(&item.command);
            composer_text.push(' ');
            true
        }
        ComposerPopupKind::Mention {
            replace_start,
            items,
        } => {
            let Some(item) = items.get(idx) else {
                return false;
            };
            composer_text.truncate(*replace_start);
            composer_text.push('@');
            composer_text.push_str(&item.insert_token);
            composer_text.push(' ');
            true
        }
    }
}

/// Renders the Chat tab: channel/presence bar, message stream (or Quick-Start onboarding),
/// pinned permission banners, and bottom-anchored multiline composer.
pub(crate) fn show_chat_tab(
    ctrl: &mut AiTeamController,
    ctx: &egui::Context,
    ui: &mut egui::Ui,
    palette: &AiPalette,
    show_channel_pills: bool,
) -> Option<AiTeamAction> {
    let mut action: Option<AiTeamAction> = None;

    // 1. Compact channel strip & agent presence bar
    if show_channel_pills {
        show_channel_and_presence_strip(ctrl, ctx, ui, palette);
        ui.add_space(4.0);
    } else {
        show_presence_only_strip(ctrl, ctx, ui, palette);
        ui.add_space(4.0);
    }

    // 2. Reserve bottom area via TopBottomPanel::bottom inside this UI container so permissions
    //    and composer NEVER get pushed off-screen.
    let composer_action = egui::TopBottomPanel::bottom("ai_team_composer_bottom_panel")
        .frame(egui::Frame::NONE)
        .show_separator_line(false)
        .show_inside(ui, |ui| {
            show_permission_banners(ctrl, ui, palette);
            show_bottom_composer(ctrl, ctx, ui, palette)
        })
        .inner;
    if composer_action.is_some() {
        action = composer_action;
    }

    // 3. Central scrollable message stream (or Quick-Start card when empty)
    let stream_action = egui::CentralPanel::default()
        .frame(egui::Frame::NONE)
        .show_inside(ui, |ui| show_message_stream(ctrl, ctx, ui, palette))
        .inner;
    if stream_action.is_some() {
        action = stream_action;
    }

    action
}

fn show_channel_and_presence_strip(
    ctrl: &mut AiTeamController,
    ctx: &egui::Context,
    ui: &mut egui::Ui,
    palette: &AiPalette,
) {
    let channels: Vec<String> = ctrl
        .team
        .channels
        .iter()
        .map(|c| c.normalized_name().to_string())
        .collect();
    let active_ch = ctrl.active_channel.clone();

    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);
        for ch in channels {
            let selected = ch.eq_ignore_ascii_case(&active_ch);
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
            if ui
                .add(
                    egui::Button::new(RichText::new(format!("#{ch}")).size(11.0).color(fg))
                        .fill(fill)
                        .stroke(Stroke::new(
                            1.0_f32,
                            if selected {
                                with_alpha(palette.accent, 120)
                            } else {
                                palette.border
                            },
                        ))
                        .corner_radius(CornerRadius::same(10)),
                )
                .clicked()
            {
                ctrl.select_channel(&ch);
            }
        }
    });

    ui.add_space(3.0);
    show_presence_only_strip(ctrl, ctx, ui, palette);
}

fn show_presence_only_strip(
    ctrl: &mut AiTeamController,
    ctx: &egui::Context,
    ui: &mut egui::Ui,
    palette: &AiPalette,
) {
    let member_snapshots: Vec<(String, MemberRuntimeStatus, bool)> = ctrl
        .team
        .members
        .iter()
        .map(|m| {
            let st = ctrl
                .member_status
                .get(&m.name.to_lowercase())
                .cloned()
                .unwrap_or(MemberRuntimeStatus::Disconnected);
            let installed = ctrl.is_member_cli_installed(m);
            (m.name.clone(), st, installed)
        })
        .collect();

    let has_disconnected_ready = member_snapshots
        .iter()
        .any(|(_, st, installed)| *installed && matches!(st, MemberRuntimeStatus::Disconnected));

    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(6.0, 3.0);
        for (name, st, installed) in &member_snapshots {
            let (dot_color, pulsing, status_word) = match st {
                MemberRuntimeStatus::Connected => (palette.success, false, "Ready"),
                MemberRuntimeStatus::Thinking => (palette.accent, true, "Thinking"),
                MemberRuntimeStatus::Connecting => (palette.warning, true, "Connecting"),
                MemberRuntimeStatus::BlockedByPolicy => (palette.danger, false, "Blocked"),
                MemberRuntimeStatus::Error(_) => (palette.danger, false, "Error"),
                MemberRuntimeStatus::Disconnected => (
                    if *installed {
                        palette.text_muted
                    } else {
                        palette.warning
                    },
                    false,
                    if *installed { "Idle" } else { "Missing CLI" },
                ),
            };

            egui::Frame::NONE
                .fill(palette.pill_bg)
                .stroke(Stroke::new(1.0_f32, palette.border))
                .corner_radius(CornerRadius::same(10))
                .inner_margin(Margin::symmetric(6, 2))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        status_dot(ui, dot_color, pulsing);
                        ui.label(
                            RichText::new(name)
                                .size(10.5)
                                .strong()
                                .color(palette.text_primary),
                        );
                        ui.label(
                            RichText::new(status_word)
                                .size(10.0)
                                .color(palette.text_muted),
                        );
                    });
                });
        }

        if has_disconnected_ready
            && ui
                .add(
                    egui::Button::new(
                        RichText::new("Connect All")
                            .size(10.5)
                            .strong()
                            .color(palette.accent_fg),
                    )
                    .fill(palette.accent_soft)
                    .stroke(Stroke::new(1.0_f32, with_alpha(palette.accent, 110)))
                    .corner_radius(CornerRadius::same(10)),
                )
                .on_hover_text("Connect all installed, policy-allowed agents via ACP")
                .clicked()
        {
            ctrl.connect_all_members(ctx);
        }

        let has_messages = ctrl
            .timelines
            .get(&ctrl.active_channel.to_lowercase())
            .is_some_and(|d| !d.is_empty());
        if has_messages
            && ui
                .add(
                    egui::Button::new(RichText::new("Clear").size(10.5).color(palette.text_muted))
                        .fill(palette.pill_bg)
                        .stroke(Stroke::new(1.0_f32, palette.border))
                        .corner_radius(CornerRadius::same(10)),
                )
                .on_hover_text("Clear messages in the active channel (/clear)")
                .clicked()
        {
            ctrl.clear_active_channel();
        }
    });
}

fn show_permission_banners(ctrl: &mut AiTeamController, ui: &mut egui::Ui, palette: &AiPalette) {
    if ctrl.pending_permissions.is_empty() {
        return;
    }

    let cards_view: Vec<(u64, String, String, String, String, Option<String>)> = ctrl
        .pending_permissions
        .iter()
        .map(|c| {
            (
                c.id,
                c.agent_name.clone(),
                c.tool_title.clone(),
                c.detail_preview.clone(),
                c.working_dir.display().to_string(),
                c.shell_command.clone(),
            )
        })
        .collect();

    let mut decisions: Vec<(u64, PermissionDecision)> = Vec::new();

    for (id, agent_name, tool_title, detail_preview, working_dir, shell_command) in cards_view {
        let is_shell = shell_command.is_some();
        let accent = if is_shell {
            palette.danger
        } else {
            palette.warning
        };
        egui::Frame::NONE
            .fill(with_alpha(accent, if palette.is_light { 22 } else { 28 }))
            .stroke(Stroke::new(1.0_f32, with_alpha(accent, 175)))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::same(8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    let (sh_rect, _) =
                        ui.allocate_exact_size(Vec2::splat(14.0), egui::Sense::hover());
                    icons::paint_shield_icon(ui.painter(), sh_rect, accent);
                    let heading = if is_shell {
                        format!("Confirm Shell Command — {agent_name}")
                    } else {
                        format!("Permission: {agent_name}")
                    };
                    ui.label(
                        RichText::new(heading)
                            .strong()
                            .size(11.5)
                            .color(palette.text_primary),
                    );
                });
                if let Some(cmd) = shell_command {
                    ui.add_space(2.0);
                    egui::Frame::NONE
                        .fill(with_alpha(
                            palette.elevated_bg,
                            if palette.is_light { 210 } else { 190 },
                        ))
                        .stroke(Stroke::new(1.0_f32, palette.border))
                        .corner_radius(CornerRadius::same(6))
                        .inner_margin(Margin::symmetric(8, 6))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(
                                RichText::new(format!("cwd: {working_dir}"))
                                    .monospace()
                                    .size(10.5)
                                    .color(palette.text_muted),
                            );
                            ui.label(
                                RichText::new(format!("$ {cmd}"))
                                    .monospace()
                                    .strong()
                                    .size(11.0)
                                    .color(palette.text_primary),
                            );
                        });
                    if !detail_preview.is_empty() {
                        ui.label(
                            RichText::new(format!("Reason: {detail_preview}"))
                                .size(10.5)
                                .color(palette.text_secondary),
                        );
                    }
                } else {
                    ui.label(
                        RichText::new(&tool_title)
                            .size(11.5)
                            .color(palette.text_secondary),
                    );
                    if !detail_preview.is_empty() {
                        ui.label(
                            RichText::new(&detail_preview)
                                .monospace()
                                .size(10.5)
                                .color(palette.text_muted),
                        );
                    }
                }
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    let approve_label = if is_shell { "Approve & Run" } else { "Allow" };
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new(approve_label)
                                    .size(11.0)
                                    .strong()
                                    .color(contrasting_text_color(palette.success)),
                            )
                            .fill(palette.success)
                            .corner_radius(CornerRadius::same(6)),
                        )
                        .clicked()
                    {
                        decisions.push((id, PermissionDecision::Allow));
                    }
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new("Deny")
                                    .size(11.0)
                                    .strong()
                                    .color(contrasting_text_color(palette.danger)),
                            )
                            .fill(palette.danger)
                            .corner_radius(CornerRadius::same(6)),
                        )
                        .clicked()
                    {
                        decisions.push((id, PermissionDecision::Deny));
                    }
                });
            });
        ui.add_space(4.0);
    }

    for (id, dec) in decisions {
        ctrl.respond_permission(id, dec);
    }
}

fn show_message_stream(
    ctrl: &mut AiTeamController,
    ctx: &egui::Context,
    ui: &mut egui::Ui,
    palette: &AiPalette,
) -> Option<AiTeamAction> {
    let mut action: Option<AiTeamAction> = None;
    let ch_key = ctrl.active_channel.to_lowercase();
    let evicted = ctrl.evicted_counts.get(&ch_key).copied().unwrap_or(0);
    let is_empty_timeline = ctrl
        .timelines
        .get(&ch_key)
        .is_none_or(std::collections::VecDeque::is_empty);
    let has_active_streams = ctrl
        .streaming_buffers
        .iter()
        .any(|((ch, _), text)| ch == &ch_key && !text.is_empty());

    // Repaint smoothly ONLY while streaming or running (0% idle CPU when idle!).
    if has_active_streams || ctrl.is_running {
        ctx.request_repaint_after(Duration::from_millis(60));
    }

    let mut toggle_card_idx: Option<usize> = None;
    let mut pending_notice: Option<String> = None;
    let mut quick_start_rendered = false;

    egui::ScrollArea::vertical()
        .id_salt(("ai_team_chat_stream", &ch_key))
        .stick_to_bottom(true)
        .auto_shrink([false, false])
        .show(ui, |ui| {
            let stream_w = ui.available_width();
            ui.set_width(stream_w);
            ui.set_max_width(stream_w);

            if is_empty_timeline && !has_active_streams && !ctrl.is_running {
                show_quick_start_card(ctrl, ctx, ui, palette);
                quick_start_rendered = true;
                return;
            }

            if evicted > 0 {
                ui.horizontal(|ui| {
                    pill_badge(
                        ui,
                        &format!("{evicted} older messages archived to JSONL"),
                        palette.pill_bg,
                        palette.text_muted,
                    );
                });
                ui.add_space(6.0);
            }

            if let Some(entries) = ctrl.timelines.get(&ch_key) {
                for (idx, entry) in entries.iter().enumerate() {
                    let resolved_color = entry.author_color.resolve(palette);
                    let is_user = entry.author_role == "ผู้ใช้"
                        || entry.author_role.eq_ignore_ascii_case("user")
                        || entry.author_label == "คุณ"
                        || entry.author_label.eq_ignore_ascii_case("you");
                    let is_system = entry.author_role.is_empty()
                        && (entry.author_label.contains("Safe Mode")
                            || entry.author_label.eq_ignore_ascii_case("system")
                            || entry.author_label.eq_ignore_ascii_case("skill"));

                    match &entry.kind {
                        TimelineKind::Message { text, depth, round } => {
                            if is_system {
                                show_system_pill(ui, &entry.author_label, text, palette);
                            } else {
                                let (bg, border) = if is_user {
                                    (palette.accent_soft, with_alpha(palette.accent, 110))
                                } else {
                                    (palette.card_bg, palette.border)
                                };
                                egui::Frame::NONE
                                    .fill(bg)
                                    .stroke(Stroke::new(1.0_f32, border))
                                    .corner_radius(CornerRadius::same(9))
                                    .inner_margin(Margin::same(9))
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());

                                        // Author header + right-aligned Copy message button
                                        ui.horizontal(|ui| {
                                            ui.spacing_mut().item_spacing.x = 5.0;
                                            paint_avatar_badge(
                                                ui,
                                                &entry.author_label,
                                                resolved_color,
                                            );
                                            ui.label(
                                                RichText::new(&entry.author_label)
                                                    .strong()
                                                    .size(12.0)
                                                    .color(if is_user {
                                                        palette.accent_fg
                                                    } else {
                                                        palette.text_primary
                                                    }),
                                            );
                                            if !entry.author_role.is_empty() && !is_user {
                                                pill_badge(
                                                    ui,
                                                    &entry.author_role,
                                                    palette.pill_bg,
                                                    palette.text_muted,
                                                );
                                            }
                                            if *depth > 0 {
                                                pill_badge(
                                                    ui,
                                                    &format!("Depth {depth}"),
                                                    palette.pill_bg,
                                                    palette.text_muted,
                                                );
                                            }
                                            if let Some(r) = round {
                                                pill_badge(
                                                    ui,
                                                    &format!("Round {r}"),
                                                    palette.accent_soft,
                                                    palette.accent_fg,
                                                );
                                            }
                                            ui.with_layout(
                                                egui::Layout::right_to_left(egui::Align::Center),
                                                |ui| {
                                                    if icon_button(
                                                        ui,
                                                        palette,
                                                        false,
                                                        "Copy message",
                                                        icons::paint_copy_icon,
                                                    )
                                                    .clicked()
                                                    {
                                                        ctx.copy_text(text.clone());
                                                        pending_notice = Some(
                                                            "Copied message to clipboard"
                                                                .to_owned(),
                                                        );
                                                    }
                                                },
                                            );
                                        });

                                        ui.add_space(4.0);

                                        if let Some(md_act) =
                                            render_markdown(ui, ("msg", entry.id), text, palette)
                                        {
                                            match md_act {
                                                MarkdownAction::Copy(code) => {
                                                    ctx.copy_text(code);
                                                    pending_notice = Some(
                                                        "Copied code block to clipboard".to_owned(),
                                                    );
                                                }
                                                MarkdownAction::InsertCode(code) => {
                                                    action = Some(AiTeamAction::InsertCode(code));
                                                }
                                            }
                                        }
                                    });
                            }
                        }
                        TimelineKind::ToolCard(card) => {
                            let card_action = show_tool_diff_card(
                                ui,
                                entry.id,
                                &entry.author_label,
                                resolved_color,
                                card,
                                palette,
                                || {
                                    toggle_card_idx = Some(idx);
                                },
                            );
                            if card_action.is_some() {
                                action = card_action;
                            }
                        }
                    }
                    ui.add_space(6.0);
                }
            }

            // Live streaming message cards (RoomEvent::TurnChunk) without per-frame String clones.
            for ((ch, agent_name), text) in &ctrl.streaming_buffers {
                if ch != &ch_key || text.is_empty() {
                    continue;
                }
                let agent_color = ctrl
                    .team
                    .find_member(agent_name)
                    .and_then(|m| parse_hex_color32(&m.color))
                    .map_or(palette.accent_fg, |c| {
                        member_text_color(c, palette.is_light)
                    });
                egui::Frame::NONE
                    .fill(palette.card_bg)
                    .stroke(Stroke::new(1.0_f32, with_alpha(palette.accent, 140)))
                    .corner_radius(CornerRadius::same(9))
                    .inner_margin(Margin::same(9))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            status_dot(ui, agent_color, true);
                            ui.label(
                                RichText::new(agent_name)
                                    .strong()
                                    .size(12.0)
                                    .color(palette.text_primary),
                            );
                            pill_badge(ui, "Streaming...", palette.accent_soft, palette.accent_fg);
                        });
                        ui.add_space(4.0);
                        if let Some(md_act) =
                            render_markdown(ui, ("stream", agent_name), text, palette)
                        {
                            match md_act {
                                MarkdownAction::Copy(code) => {
                                    ctx.copy_text(code);
                                    pending_notice =
                                        Some("Copied code block to clipboard".to_owned());
                                }
                                MarkdownAction::InsertCode(code) => {
                                    action = Some(AiTeamAction::InsertCode(code));
                                }
                            }
                        }
                    });
                ui.add_space(6.0);
            }

            // Thinking strip when running but no chunks have arrived yet
            if ctrl.is_running && !has_active_streams {
                ui.horizontal(|ui| {
                    status_dot(ui, palette.accent, true);
                    ui.label(
                        RichText::new("Agents are thinking...")
                            .size(11.5)
                            .color(palette.text_secondary),
                    );
                });
                ui.add_space(4.0);
            }
        });

    if !quick_start_rendered {
        if let Some(notice) = pending_notice {
            ctrl.set_status_notice(notice);
        }
        if let Some(idx) = toggle_card_idx {
            if let Some(entry) = ctrl
                .timelines
                .get_mut(&ch_key)
                .and_then(|d| d.get_mut(idx))
            {
                if let TimelineKind::ToolCard(card) = &mut entry.kind {
                    card.expanded = !card.expanded;
                }
            }
        }
    }

    action
}

fn show_system_pill(ui: &mut egui::Ui, author: &str, text: &str, palette: &AiPalette) {
    let is_skill = author.eq_ignore_ascii_case("skill") || text.starts_with("Invoked skill");
    egui::Frame::NONE
        .fill(if is_skill {
            palette.accent_soft
        } else {
            palette.pill_bg
        })
        .stroke(Stroke::new(
            1.0_f32,
            if is_skill {
                with_alpha(palette.accent, 90)
            } else {
                palette.border
            },
        ))
        .corner_radius(CornerRadius::same(7))
        .inner_margin(Margin::symmetric(8, 5))
        .show(ui, |ui| {
            let stream_w = ui.available_width();
            ui.set_width(stream_w);
            ui.set_max_width(stream_w);
            ui.horizontal_wrapped(|ui| {
                let (ic_rect, _) = ui.allocate_exact_size(Vec2::splat(13.0), egui::Sense::hover());
                if is_skill {
                    icons::paint_skill_icon(ui.painter(), ic_rect, palette.accent_fg);
                } else {
                    icons::paint_shield_icon(ui.painter(), ic_rect, palette.text_muted);
                }
                ui.label(RichText::new(text).size(11.0).color(if is_skill {
                    palette.accent_fg
                } else {
                    palette.text_secondary
                }));
            });
        });
}

fn show_tool_diff_card(
    ui: &mut egui::Ui,
    entry_id: u64,
    agent_label: &str,
    agent_color: Color32,
    card: &crate::agents_panel::ToolDiffCard,
    palette: &AiPalette,
    mut on_toggle: impl FnMut(),
) -> Option<AiTeamAction> {
    let mut action: Option<AiTeamAction> = None;

    card_frame(palette).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal_wrapped(|ui| {
            let (chev_rect, chev_resp) =
                ui.allocate_exact_size(Vec2::splat(16.0), egui::Sense::click());
            icons::paint_chevron_icon(
                ui.painter(),
                chev_rect.center(),
                card.expanded,
                palette.text_secondary,
            );
            if chev_resp.clicked() {
                on_toggle();
            }

            status_dot(ui, agent_color, false);
            ui.label(
                RichText::new(agent_label)
                    .strong()
                    .size(11.0)
                    .color(palette.text_secondary),
            );

            if ui
                .add(
                    egui::Button::new(
                        RichText::new(&card.title)
                            .strong()
                            .size(11.5)
                            .color(palette.text_primary),
                    )
                    .fill(Color32::TRANSPARENT)
                    .stroke(Stroke::NONE),
                )
                .clicked()
            {
                on_toggle();
            }

            let status_color = if card.status.to_ascii_lowercase().contains("fail")
                || card.status.to_ascii_lowercase().contains("err")
            {
                palette.danger
            } else if card.status.to_ascii_lowercase().contains("comp") {
                palette.success
            } else {
                palette.warning
            };
            pill_badge(ui, &card.status, with_alpha(status_color, 30), status_color);

            if let Some(path) = card.resolved_path.as_ref() {
                if ui
                    .add(
                        egui::Button::new(
                            RichText::new("Open").size(10.5).color(palette.accent_fg),
                        )
                        .fill(palette.accent_soft)
                        .stroke(Stroke::NONE)
                        .corner_radius(CornerRadius::same(5)),
                    )
                    .on_hover_text(path.display().to_string())
                    .clicked()
                {
                    action = Some(AiTeamAction::OpenFile(path.clone()));
                }
            }
        });

        if card.expanded && !card.lines.is_empty() {
            ui.add_space(6.0);
            let diff_lines: Vec<DiffViewLine<'_>> = card
                .lines
                .iter()
                .map(|l| DiffViewLine::parse_unified(l))
                .collect();
            render_diff_block_with_id(ui, ("tool_diff", entry_id, &card.id), palette, &diff_lines);
        }
    });

    action
}

fn show_bottom_composer(
    ctrl: &mut AiTeamController,
    ctx: &egui::Context,
    ui: &mut egui::Ui,
    palette: &AiPalette,
) -> Option<AiTeamAction> {
    let composer_id = egui::Id::new("ai_team_multiline_composer");
    let has_focus = ctx.memory(|m| m.has_focus(composer_id));

    // Compute active `@` / `/` popup candidates
    let popup = {
        let members = ctrl.team.members_in_channel(&ctrl.active_channel);
        let dismissed = ctrl.composer_autocomplete.dismissed_text.as_deref()
            == Some(ctrl.composer_text.as_str());
        if dismissed {
            None
        } else {
            compute_composer_popup(&ctrl.composer_text, &members, &ctrl.skills)
        }
    };

    if let Some(ref p) = popup {
        if ctrl.composer_autocomplete.selected_idx >= p.len() {
            ctrl.composer_autocomplete.selected_idx = 0;
        }
    } else {
        ctrl.composer_autocomplete.selected_idx = 0;
    }

    // Intercept keyboard BEFORE TextEdit consumes Enter/Tab/Up/Down/Esc.
    let mut should_submit = false;
    let mut accept_popup_idx: Option<usize> = None;

    if has_focus {
        if let Some(ref p) = popup {
            let count = p.len();
            if count > 0 {
                if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown)) {
                    ctrl.composer_autocomplete.selected_idx =
                        (ctrl.composer_autocomplete.selected_idx + 1) % count;
                }
                if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp)) {
                    ctrl.composer_autocomplete.selected_idx =
                        (ctrl.composer_autocomplete.selected_idx + count - 1) % count;
                }
                if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Tab))
                    || ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter))
                {
                    accept_popup_idx = Some(ctrl.composer_autocomplete.selected_idx);
                }
                if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
                    ctrl.composer_autocomplete.dismissed_text = Some(ctrl.composer_text.clone());
                }
            }
        } else if ctx.input_mut(|i| {
            i.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
                || i.consume_key(egui::Modifiers::CTRL, egui::Key::Enter)
                || i.consume_key(egui::Modifiers::COMMAND, egui::Key::Enter)
        }) {
            should_submit = true;
        }
    }

    if let (Some(idx), Some(ref p)) = (accept_popup_idx, &popup) {
        if apply_popup_selection(&mut ctrl.composer_text, p, idx) {
            ctrl.composer_autocomplete.selected_idx = 0;
            ctrl.composer_autocomplete.dismissed_text = None;
            ctrl.focus_composer_next_frame = true;
        }
    }

    // 1. Autocomplete popover rendered cleanly above the composer
    if let Some(ref p) = popup {
        if accept_popup_idx.is_none() {
            if let Some(clicked_idx) =
                show_autocomplete_popover(ui, p, ctrl.composer_autocomplete.selected_idx, palette)
            {
                if apply_popup_selection(&mut ctrl.composer_text, p, clicked_idx) {
                    ctrl.composer_autocomplete.selected_idx = 0;
                    ctrl.composer_autocomplete.dismissed_text = None;
                    ctrl.focus_composer_next_frame = true;
                }
            }
            ui.add_space(4.0);
        }
    }

    // 2. Active pills row (pinned skills + attached editor CodeContext)
    let has_pills = !ctrl.skills_ui.pinned_skills.is_empty() || ctrl.attached_context.is_some();
    if has_pills {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);
            let pinned_snapshot = ctrl.skills_ui.pinned_skills.clone();
            for skill_name in pinned_snapshot {
                if removable_pill(ui, &format!("/{skill_name}"), palette.accent, palette) {
                    ctrl.skills_ui.unpin(&skill_name);
                }
            }
            if let Some(ctx_label) = ctrl.attached_context.as_ref().map(format_context_pill) {
                if removable_pill(ui, &ctx_label, palette.success, palette) {
                    ctrl.attached_context = None;
                }
            }
        });
        ui.add_space(4.0);
    }

    // 3. Composer card (multiline TextEdit + action footer)
    let composer_stroke = if has_focus {
        Stroke::new(1.5_f32, palette.accent)
    } else {
        Stroke::new(1.0_f32, palette.border_strong)
    };
    egui::Frame::NONE
        .fill(palette.composer_bg)
        .stroke(composer_stroke)
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(10, 8))
        .show(ui, |ui| {
            let stream_w = ui.available_width();
            ui.set_width(stream_w);
            ui.set_max_width(stream_w);

            let hint = match ctrl.team.mode {
                vimrs_agents::TeamMode::Chat => {
                    "Message @agent or @all, or type / for skills & commands (Enter to send)..."
                }
                _ => "Ask your AI team, or type / for local skills & commands (Enter to send)...",
            };

            let te_resp = egui::ScrollArea::vertical()
                .id_salt("ai_team_composer_text_scroll")
                .max_height(110.0)
                .show(ui, |ui| {
                    ui.add(
                        egui::TextEdit::multiline(&mut ctrl.composer_text)
                            .id(composer_id)
                            .hint_text(hint)
                            .frame(false)
                            .desired_rows(2)
                            .desired_width(ui.available_width())
                            .lock_focus(true),
                    )
                })
                .inner;

            if ctrl.focus_composer_next_frame {
                te_resp.request_focus();
                ctrl.focus_composer_next_frame = false;
            }
            if te_resp.changed() {
                ctrl.composer_autocomplete.dismissed_text = None;
            }

            ui.add_space(4.0);

            // Inline composer toolbar
            let mut target_pill_rect: Option<Rect> = None;
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0;

                // Quick target-agent pill (`Auto` / `All` / `@<agent>`)
                let (target_label, target_is_explicit) = match &ctrl.composer_target {
                    ComposerTarget::Auto => ("To: Auto".to_string(), false),
                    ComposerTarget::All => ("To: All".to_string(), true),
                    ComposerTarget::Agent(name) => (format!("To: @{name}"), true),
                };
                let target_fg = if target_is_explicit || ctrl.target_menu_open {
                    palette.accent_fg
                } else {
                    palette.text_secondary
                };
                let target_galley = ui.painter().layout_no_wrap(
                    target_label,
                    egui::FontId::proportional(11.0),
                    target_fg,
                );
                let pill_size = Vec2::new(target_galley.size().x + 22.0, 22.0);
                let (t_rect, t_resp) = ui.allocate_exact_size(pill_size, egui::Sense::click());
                if ui.is_rect_visible(t_rect) {
                    let painter = ui.painter();
                    let fill = if target_is_explicit || ctrl.target_menu_open {
                        palette.accent_soft
                    } else if t_resp.hovered() {
                        palette.hover_bg
                    } else {
                        palette.pill_bg
                    };
                    let stroke_col = if target_is_explicit || ctrl.target_menu_open {
                        with_alpha(palette.accent, 130)
                    } else {
                        palette.border
                    };
                    painter.rect_filled(t_rect, CornerRadius::same(6), fill);
                    painter.rect_stroke(
                        t_rect,
                        CornerRadius::same(6),
                        Stroke::new(1.0_f32, stroke_col),
                        egui::StrokeKind::Inside,
                    );
                    painter.galley(
                        Pos2::new(
                            t_rect.min.x + 7.0,
                            t_rect.center().y - target_galley.size().y * 0.5,
                        ),
                        target_galley,
                        target_fg,
                    );
                    icons::paint_chevron_icon(
                        painter,
                        Pos2::new(t_rect.max.x - 8.5, t_rect.center().y),
                        true,
                        target_fg,
                    );
                }
                if t_resp.hovered() {
                    ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                target_pill_rect = Some(t_rect);
                if t_resp
                    .on_hover_text("Pick default target agent (Auto / All / @agent)")
                    .clicked()
                {
                    ctrl.target_menu_open = !ctrl.target_menu_open;
                }

                if ui
                    .add(
                        egui::Button::new(
                            RichText::new("@")
                                .strong()
                                .size(11.5)
                                .color(palette.text_secondary),
                        )
                        .fill(palette.pill_bg)
                        .stroke(Stroke::new(1.0_f32, palette.border))
                        .corner_radius(CornerRadius::same(6)),
                    )
                    .on_hover_text("Mention an agent (@name, @role, @all, @ทุกคน)")
                    .clicked()
                {
                    if !ctrl.composer_text.is_empty() && !ctrl.composer_text.ends_with(' ') {
                        ctrl.composer_text.push(' ');
                    }
                    ctrl.composer_text.push('@');
                    ctrl.composer_autocomplete.dismissed_text = None;
                    ctrl.focus_composer_next_frame = true;
                }

                if ui
                    .add(
                        egui::Button::new(
                            RichText::new("/ Skills")
                                .size(11.0)
                                .color(palette.text_secondary),
                        )
                        .fill(palette.pill_bg)
                        .stroke(Stroke::new(1.0_f32, palette.border))
                        .corner_radius(CornerRadius::same(6)),
                    )
                    .on_hover_text("Invoke a local SKILL.md skill or slash command")
                    .clicked()
                {
                    let (mentions_prefix, rem) = split_leading_mentions(&ctrl.composer_text);
                    if rem.trim().is_empty() {
                        if mentions_prefix.trim().is_empty() {
                            ctrl.composer_text = "/".to_string();
                        } else {
                            ctrl.composer_text = format!("{} /", mentions_prefix.trim_end());
                        }
                        ctrl.composer_autocomplete.dismissed_text = None;
                        ctrl.focus_composer_next_frame = true;
                    } else {
                        ctrl.active_tab = AiTeamTab::Skills;
                    }
                }

                // Hide the shortcut hint chip on narrow drawer widths so `Send` never clips off
                // the right edge.
                if ui.available_width() >= 155.0 {
                    keycap_chip(ui, "Shift+Enter", palette);
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let can_send = !ctrl.composer_text.trim().is_empty() && !ctrl.is_running;
                    let send_fill = if can_send {
                        palette.accent
                    } else {
                        palette.pill_bg
                    };
                    let send_fg = if can_send {
                        palette.accent_text
                    } else {
                        palette.text_muted
                    };
                    let send_btn = ui
                        .add_enabled(
                            can_send,
                            egui::Button::new(
                                RichText::new("Send").strong().size(11.5).color(send_fg),
                            )
                            .fill(send_fill)
                            .corner_radius(CornerRadius::same(7)),
                        )
                        .on_hover_text("Send message (Enter / Ctrl+Enter)");
                    if send_btn.clicked() {
                        should_submit = true;
                    }

                    if ctrl.is_running
                        && icon_button(
                            ui,
                            palette,
                            true,
                            "Stop All active agents (/stop)",
                            icons::paint_stop_icon,
                        )
                        .clicked()
                    {
                        ctrl.stop_all();
                    }
                });
            });

            if ctrl.target_menu_open {
                if let Some(anchor_rect) = target_pill_rect {
                    show_target_agent_popover(ctrl, ctx, anchor_rect, palette);
                }
            }
        });

    if should_submit {
        ctrl.submit_composer(ctx);
        ctrl.focus_composer_next_frame = true;
    }

    None
}

fn show_autocomplete_popover(
    ui: &mut egui::Ui,
    popup: &ComposerPopupKind,
    selected_idx: usize,
    palette: &AiPalette,
) -> Option<usize> {
    let mut clicked: Option<usize> = None;

    elevated_frame(palette).show(ui, |ui| {
        ui.set_width(ui.available_width());
        let header_title = match popup {
            ComposerPopupKind::Slash { .. } => "Commands & Local Skills (Up/Down, Tab/Enter)",
            ComposerPopupKind::Mention { .. } => "Mention Teammate (Up/Down, Tab/Enter)",
        };
        ui.label(
            RichText::new(header_title)
                .size(10.5)
                .strong()
                .color(palette.text_muted),
        );
        ui.add_space(3.0);

        egui::ScrollArea::vertical()
            .id_salt("ai_team_autocomplete_popover_scroll")
            .max_height(180.0)
            .show(ui, |ui| match popup {
                ComposerPopupKind::Slash { items, .. } => {
                    for (idx, item) in items.iter().enumerate() {
                        let is_sel = idx == selected_idx;
                        let row_fill = if is_sel {
                            palette.pill_active_bg
                        } else {
                            Color32::TRANSPARENT
                        };
                        let row_resp = egui::Frame::NONE
                            .fill(row_fill)
                            .corner_radius(CornerRadius::same(6))
                            .inner_margin(Margin::symmetric(6, 4))
                            .show(ui, |ui| {
                                let row_w = ui.available_width();
                                ui.set_width(row_w);
                                ui.set_max_width(row_w);
                                let source_w = ui
                                    .painter()
                                    .layout_no_wrap(
                                        item.source_label.clone(),
                                        egui::FontId::proportional(11.0),
                                        palette.text_muted,
                                    )
                                    .size()
                                    .x
                                    + 14.0
                                    + 10.0;
                                ui.horizontal(|ui| {
                                    let row_right = ui.cursor().min.x + row_w;
                                    let (ic_rect, _) = ui.allocate_exact_size(
                                        Vec2::splat(12.0),
                                        egui::Sense::hover(),
                                    );
                                    if item.kind == SlashCompletionKind::Skill {
                                        icons::paint_skill_icon(
                                            ui.painter(),
                                            ic_rect,
                                            palette.accent_fg,
                                        );
                                    } else {
                                        icons::paint_sparkle_icon(
                                            ui.painter(),
                                            ic_rect,
                                            palette.text_secondary,
                                        );
                                    }
                                    ui.label(
                                        RichText::new(format!("/{}", item.command))
                                            .strong()
                                            .size(11.5)
                                            .color(if is_sel {
                                                palette.accent_fg
                                            } else {
                                                palette.text_primary
                                            }),
                                    );
                                    if let Some(hint) = &item.argument_hint {
                                        let rem_w =
                                            (row_right - ui.cursor().min.x - source_w - 6.0)
                                                .max(0.0);
                                        if rem_w >= 26.0 {
                                            let hint_font = egui::FontId::monospace(10.0);
                                            let truncated = truncate_text_to_width(
                                                ui.painter(),
                                                hint,
                                                &hint_font,
                                                rem_w,
                                            );
                                            ui.label(
                                                RichText::new(truncated)
                                                    .monospace()
                                                    .size(10.0)
                                                    .color(palette.text_muted),
                                            );
                                        }
                                    }
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            pill_badge(
                                                ui,
                                                &item.source_label,
                                                palette.pill_bg,
                                                palette.text_muted,
                                            );
                                        },
                                    );
                                });
                                if !item.description.is_empty() {
                                    let short_desc: String =
                                        item.description.chars().take(90).collect();
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(short_desc)
                                                .size(10.5)
                                                .color(palette.text_secondary),
                                        )
                                        .wrap(),
                                    );
                                }
                            })
                            .response
                            .interact(egui::Sense::click());
                        if row_resp.clicked() {
                            clicked = Some(idx);
                        }
                    }
                }
                ComposerPopupKind::Mention { items, .. } => {
                    for (idx, item) in items.iter().enumerate() {
                        let is_sel = idx == selected_idx;
                        let row_fill = if is_sel {
                            palette.pill_active_bg
                        } else {
                            Color32::TRANSPARENT
                        };
                        let row_resp = egui::Frame::NONE
                            .fill(row_fill)
                            .corner_radius(CornerRadius::same(6))
                            .inner_margin(Margin::symmetric(6, 4))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    status_dot(ui, item.color.resolve(palette), false);
                                    ui.label(
                                        RichText::new(format!("@{}", item.insert_token))
                                            .strong()
                                            .size(11.5)
                                            .color(if is_sel {
                                                palette.accent_fg
                                            } else {
                                                palette.text_primary
                                            }),
                                    );
                                    ui.label(
                                        RichText::new(&item.description)
                                            .size(10.5)
                                            .color(palette.text_muted),
                                    );
                                });
                            })
                            .response
                            .interact(egui::Sense::click());
                        if row_resp.clicked() {
                            clicked = Some(idx);
                        }
                    }
                }
            });
    });

    clicked
}

fn paint_avatar_badge(ui: &mut egui::Ui, name: &str, color: Color32) {
    let size = Vec2::splat(18.0);
    let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let painter = ui.painter();
    painter.circle_filled(rect.center(), 9.0, with_alpha(color, 44));
    painter.circle_stroke(
        rect.center(),
        8.5,
        Stroke::new(1.0_f32, with_alpha(color, 170)),
    );
    let initial: String = name
        .chars()
        .next()
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_else(|| "A".to_string());
    painter.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        initial,
        egui::FontId::proportional(10.0),
        color,
    );
}

fn show_target_agent_popover(
    ctrl: &mut AiTeamController,
    ctx: &egui::Context,
    anchor: Rect,
    palette: &AiPalette,
) {
    let members: Vec<(String, String)> = ctrl
        .team
        .members_in_channel(&ctrl.active_channel)
        .into_iter()
        .map(|m| (m.name.clone(), m.role.clone()))
        .collect();
    let est_h = (members.len() as f32 + 2.0) * 26.0 + 28.0;
    let screen = ctx.screen_rect();
    let pos = Pos2::new(
        anchor.min.x.clamp(
            screen.min.x + 8.0,
            (screen.max.x - 210.0).max(screen.min.x + 8.0),
        ),
        (anchor.min.y - est_h - 6.0).max(screen.min.y + 8.0),
    );
    let mut chosen: Option<ComposerTarget> = None;

    let area_resp = egui::Area::new(egui::Id::new("ai_team_composer_target_popover"))
        .order(egui::Order::Foreground)
        .fixed_pos(pos)
        .show(ctx, |ui| {
            elevated_frame(palette).show(ui, |ui| {
                ui.set_min_width(196.0);
                ui.label(
                    RichText::new("TARGET AGENT")
                        .size(10.0)
                        .strong()
                        .color(palette.text_muted),
                );
                ui.add_space(3.0);

                if target_row(
                    ui,
                    "Auto (Mode default)",
                    ctrl.composer_target == ComposerTarget::Auto,
                    palette,
                ) {
                    chosen = Some(ComposerTarget::Auto);
                }
                if target_row(
                    ui,
                    "All (@all)",
                    ctrl.composer_target == ComposerTarget::All,
                    palette,
                ) {
                    chosen = Some(ComposerTarget::All);
                }
                for (name, role) in &members {
                    let selected = matches!(&ctrl.composer_target, ComposerTarget::Agent(cur) if cur.eq_ignore_ascii_case(name));
                    let label = format!("@{name} · {role}");
                    if target_row(ui, &label, selected, palette) {
                        chosen = Some(ComposerTarget::Agent(name.clone()));
                    }
                }
            });
        });

    if let Some(next) = chosen {
        ctrl.composer_target = next;
        ctrl.target_menu_open = false;
        ctrl.focus_composer_next_frame = true;
        return;
    }

    let clicked_outside = ctx.input(|i| {
        if i.pointer.primary_pressed() {
            if let Some(p) = i.pointer.interact_pos() {
                return !area_resp.response.rect.contains(p) && !anchor.contains(p);
            }
        }
        false
    });
    if clicked_outside {
        ctrl.target_menu_open = false;
    }
}

fn target_row(ui: &mut egui::Ui, label: &str, selected: bool, palette: &AiPalette) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(190.0, 24.0), egui::Sense::click());
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        if selected {
            painter.rect_filled(rect, CornerRadius::same(6), palette.pill_active_bg);
            let ck = Rect::from_center_size(
                Pos2::new(rect.min.x + 11.0, rect.center().y),
                Vec2::splat(11.0),
            );
            icons::paint_check_icon(painter, ck, palette.accent_fg);
        } else if resp.hovered() {
            painter.rect_filled(rect, CornerRadius::same(6), palette.hover_bg);
        }
        painter.text(
            Pos2::new(rect.min.x + 22.0, rect.center().y),
            egui::Align2::LEFT_CENTER,
            label,
            egui::FontId::proportional(11.5),
            if selected {
                palette.accent_fg
            } else {
                palette.text_primary
            },
        );
    }
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp.clicked()
}

fn format_context_pill(ctx: &vimrs_agents::CodeContext) -> String {
    let file_name = ctx
        .file_path
        .as_ref()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .unwrap_or("buffer");
    match ctx.selection_range {
        Some((start, end)) => format!("{file_name}:{}-{}", start + 1, end + 1),
        None => format!("{file_name}:L{}", ctx.cursor_line + 1),
    }
}
