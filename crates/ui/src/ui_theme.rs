//! Cohesive macOS Sequoia design system and `egui` visual synchronization for Vimrs AI panels.
//!
//! Derives elevated surfaces, semantic status colors, diff tints, and native-feeling `egui`
//! widget visuals directly from Vimrs's active [`Theme`] (`macos-dark`, `macos-light`,
//! `classic-dark`, or any installed VS Code theme).

use std::time::Duration;

use egui::{Color32, CornerRadius, FontId, Margin, Pos2, Rect, Stroke, StrokeKind, Vec2};
use vimrs::config::Theme;

use crate::grid::to_color32;

/// Semantic color tokens derived from the active Vimrs [`Theme`] for Code Assist, Skills,
/// and UI overlay surfaces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AiPalette {
    /// Whether the active theme uses a light background surface.
    pub is_light: bool,
    /// Primary panel/drawer surface background.
    pub surface_bg: Color32,
    /// Card surface for agent status cards, message bubbles, and skill cards.
    pub card_bg: Color32,
    /// Elevated surface for floating modals, popovers, and autocomplete menus.
    pub elevated_bg: Color32,
    /// Well background for text inputs and the chat composer.
    pub composer_bg: Color32,
    /// Subtle hairline border separating panels and cards.
    pub border: Color32,
    /// Stronger border for hovered/focused controls and modals.
    pub border_strong: Color32,
    /// Primary high-contrast body text.
    pub text_primary: Color32,
    /// Secondary readable label text.
    pub text_secondary: Color32,
    /// Muted metadata, captions, timestamps, and hints.
    pub text_muted: Color32,
    /// Primary interactive accent color.
    pub accent: Color32,
    /// Soft translucent accent tint for active chips, focus rings, and selections.
    pub accent_soft: Color32,
    /// High-contrast accent foreground (WCAG AA >= 4.5:1) for text and icons over translucent
    /// `accent_soft`, `pill_active_bg`, and `elevated_bg` surfaces in both light and dark themes.
    pub accent_fg: Color32,
    /// High-contrast foreground text painted strictly over solid `accent` fills.
    pub accent_text: Color32,
    /// Semantic green (connected, compliant, completed, allowed).
    pub success: Color32,
    /// Semantic amber (rate-limited, pending approval, paused).
    pub warning: Color32,
    /// Semantic red (error, blocked, stop-all).
    pub danger: Color32,
    /// Background well for inline code chips and fenced code blocks.
    pub code_bg: Color32,
    /// Subtle header bar fill above fenced code blocks.
    pub code_header_bg: Color32,
    /// Soft green wash behind added (`+`) diff lines.
    pub diff_add_bg: Color32,
    /// Foreground text for added (`+`) diff lines.
    pub diff_add_fg: Color32,
    /// Soft red wash behind removed (`-`) diff lines.
    pub diff_del_bg: Color32,
    /// Foreground text for removed (`-`) diff lines.
    pub diff_del_fg: Color32,
    /// Default neutral pill/badge fill.
    pub pill_bg: Color32,
    /// Highlighted fill for active/selected pills and tabs.
    pub pill_active_bg: Color32,
    /// Subtle hover wash for interactive controls.
    pub hover_bg: Color32,
    /// Layered drop-shadow color tuned for dark vs. light themes.
    pub shadow_color: Color32,
}

impl AiPalette {
    /// Derives a complete, balanced [`AiPalette`] from Vimrs's active [`Theme`].
    #[must_use]
    pub fn from_theme(theme: &Theme) -> Self {
        let is_light = theme.is_light();
        let bg = to_color32(theme.ui.background);
        let chrome_bg = to_color32(theme.ui.statusline_bg);
        let fg = to_color32(theme.ui.foreground);
        let status_fg = to_color32(theme.ui.statusline_fg);
        let gutter_fg = to_color32(theme.ui.gutter_fg);
        let border = to_color32(theme.ui.split_border);
        let accent = to_color32(theme.ui.split_border_active);

        let surface_bg = if is_light {
            blend_color(bg, chrome_bg, 0.55)
        } else {
            blend_color(bg, chrome_bg, 0.35)
        };
        let card_bg = if is_light {
            Color32::WHITE
        } else {
            blend_color(surface_bg, Color32::WHITE, 0.045)
        };
        let elevated_bg = if is_light {
            blend_color(Color32::WHITE, chrome_bg, 0.12)
        } else {
            blend_color(surface_bg, Color32::WHITE, 0.085)
        };
        let composer_bg = if is_light {
            Color32::WHITE
        } else {
            blend_color(bg, Color32::BLACK, 0.14)
        };
        let border_strong = if is_light {
            blend_color(border, Color32::BLACK, 0.18)
        } else {
            blend_color(border, Color32::WHITE, 0.18)
        };

        let text_primary = fg;
        let text_secondary = blend_color(status_fg, fg, 0.35);
        let accent_text = contrasting_text_color(accent);

        let raw_success = if is_light {
            Color32::from_rgb(0x16, 0x8A, 0x3E)
        } else {
            Color32::from_rgb(0x30, 0xD1, 0x58)
        };
        let raw_warning = if is_light {
            Color32::from_rgb(0xC2, 0x6D, 0x05)
        } else {
            Color32::from_rgb(0xF5, 0x9E, 0x0B)
        };
        let raw_danger = to_color32(theme.ui.error_fg);

        let code_bg = if is_light {
            blend_color(chrome_bg, bg, 0.30)
        } else {
            blend_color(bg, Color32::BLACK, 0.22)
        };
        let code_header_bg = if is_light {
            blend_color(chrome_bg, border, 0.35)
        } else {
            blend_color(code_bg, Color32::WHITE, 0.055)
        };

        // Opaque surface tints via `blend_color` avoid `egui 0.31` `from_rgba_unmultiplied`
        // sRGB gamma-lift in `egui_glow` (which turned dark translucent fills muddy gray or
        // overly bright blue-on-blue).
        let diff_add_bg = if is_light {
            blend_color(card_bg, Color32::from_rgb(0x16, 0xA3, 0x4A), 0.11)
        } else {
            blend_color(code_bg, Color32::from_rgb(0x22, 0xC5, 0x5E), 0.14)
        };
        let diff_add_fg = if is_light {
            Color32::from_rgb(0x14, 0x6C, 0x33)
        } else {
            Color32::from_rgb(0x6E, 0xE7, 0x9B)
        };
        let diff_del_bg = if is_light {
            blend_color(card_bg, Color32::from_rgb(0xDC, 0x26, 0x26), 0.10)
        } else {
            blend_color(code_bg, Color32::from_rgb(0xEF, 0x44, 0x44), 0.15)
        };
        let diff_del_fg = if is_light {
            Color32::from_rgb(0xB9, 0x1C, 0x1C)
        } else {
            Color32::from_rgb(0xFC, 0xA5, 0xA5)
        };

        let pill_bg = if is_light {
            blend_color(surface_bg, Color32::BLACK, 0.055)
        } else {
            blend_color(surface_bg, Color32::WHITE, 0.075)
        };
        let hover_bg = if is_light {
            blend_color(surface_bg, Color32::BLACK, 0.10)
        } else {
            blend_color(surface_bg, Color32::WHITE, 0.12)
        };
        let accent_soft = if is_light {
            blend_color(card_bg, accent, 0.12)
        } else {
            blend_color(surface_bg, accent, 0.16)
        };
        let pill_active_bg = if is_light {
            blend_color(card_bg, accent, 0.17)
        } else {
            blend_color(surface_bg, accent, 0.22)
        };
        let interactive_surfaces = [
            surface_bg,
            card_bg,
            elevated_bg,
            pill_bg,
            accent_soft,
            pill_active_bg,
            hover_bg,
        ];
        let text_muted =
            ensure_muted_contrast(gutter_fg, &interactive_surfaces, is_light, text_secondary);
        let accent_fg =
            ensure_accent_fg_contrast(accent, &interactive_surfaces, is_light, text_primary);
        let feedback_surfaces = [surface_bg, card_bg, elevated_bg, pill_bg, hover_bg];
        let success =
            ensure_accent_fg_contrast(raw_success, &feedback_surfaces, is_light, text_primary);
        let warning =
            ensure_accent_fg_contrast(raw_warning, &feedback_surfaces, is_light, text_primary);
        let danger =
            ensure_accent_fg_contrast(raw_danger, &feedback_surfaces, is_light, text_primary);
        let shadow_color = if is_light {
            Color32::from_rgba_unmultiplied(0x00, 0x00, 0x00, 0x26)
        } else {
            Color32::from_rgba_unmultiplied(0x00, 0x00, 0x00, 0x66)
        };

        Self {
            is_light,
            surface_bg,
            card_bg,
            elevated_bg,
            composer_bg,
            border,
            border_strong,
            text_primary,
            text_secondary,
            text_muted,
            accent,
            accent_soft,
            accent_fg,
            accent_text,
            success,
            warning,
            danger,
            code_bg,
            code_header_bg,
            diff_add_bg,
            diff_add_fg,
            diff_del_bg,
            diff_del_fg,
            pill_bg,
            pill_active_bg,
            hover_bg,
            shadow_color,
        }
    }
}

/// Synchronizes `egui`'s global widget visuals and spacing to match Vimrs's active [`Theme`].
///
/// Call whenever the active theme changes (or on startup) so stock `egui` widgets (`ScrollArea`,
/// `TextEdit`, `Window`, `ComboBox`, `Button`, `SelectableLabel`, selection highlight, shadows)
/// blend seamlessly with Vimrs's macOS Sequoia chrome in both dark and light themes.
pub fn apply_egui_theme_visuals(ctx: &egui::Context, theme: &Theme) {
    let p = AiPalette::from_theme(theme);
    let mut visuals = if p.is_light {
        egui::Visuals::light()
    } else {
        egui::Visuals::dark()
    };

    visuals.panel_fill = p.surface_bg;
    visuals.window_fill = p.elevated_bg;
    visuals.window_stroke = Stroke::new(1.0_f32, p.border_strong);
    visuals.window_corner_radius = CornerRadius::same(12);
    visuals.window_shadow = egui::epaint::Shadow {
        offset: [0, 8],
        blur: 20,
        spread: 0,
        color: p.shadow_color,
    };
    visuals.popup_shadow = egui::epaint::Shadow {
        offset: [0, 4],
        blur: 12,
        spread: 0,
        color: p.shadow_color,
    };
    visuals.extreme_bg_color = p.composer_bg;
    visuals.faint_bg_color = p.card_bg;
    visuals.code_bg_color = p.code_bg;
    visuals.override_text_color = Some(p.text_primary);
    visuals.hyperlink_color = p.accent_fg;
    visuals.warn_fg_color = p.warning;
    visuals.error_fg_color = p.danger;
    visuals.selection = egui::style::Selection {
        bg_fill: p.accent_soft,
        stroke: Stroke::new(1.0_f32, p.accent),
    };

    visuals.widgets.noninteractive.bg_fill = p.surface_bg;
    visuals.widgets.noninteractive.weak_bg_fill = p.card_bg;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, p.border);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, p.text_primary);
    visuals.widgets.noninteractive.corner_radius = CornerRadius::same(6);

    visuals.widgets.inactive.bg_fill = p.pill_bg;
    visuals.widgets.inactive.weak_bg_fill = p.pill_bg;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, p.border);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, p.text_primary);
    visuals.widgets.inactive.corner_radius = CornerRadius::same(7);

    visuals.widgets.hovered.bg_fill = p.hover_bg;
    visuals.widgets.hovered.weak_bg_fill = p.hover_bg;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, p.border_strong);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, p.text_primary);
    visuals.widgets.hovered.corner_radius = CornerRadius::same(7);
    visuals.widgets.hovered.expansion = 0.0;

    visuals.widgets.active.bg_fill = p.pill_active_bg;
    visuals.widgets.active.weak_bg_fill = p.pill_active_bg;
    visuals.widgets.active.bg_stroke = Stroke::new(1.0_f32, p.accent);
    visuals.widgets.active.fg_stroke = Stroke::new(1.0_f32, p.text_primary);
    visuals.widgets.active.corner_radius = CornerRadius::same(7);
    visuals.widgets.active.expansion = 0.0;

    visuals.widgets.open.bg_fill = p.elevated_bg;
    visuals.widgets.open.weak_bg_fill = p.pill_active_bg;
    visuals.widgets.open.bg_stroke = Stroke::new(1.0_f32, p.accent);
    visuals.widgets.open.fg_stroke = Stroke::new(1.0_f32, p.text_primary);
    visuals.widgets.open.corner_radius = CornerRadius::same(7);

    ctx.style_mut(|style| {
        style.visuals = visuals;
        style.spacing.scroll = egui::style::ScrollStyle::floating();
        style.spacing.button_padding = Vec2::new(10.0, 4.5);
        style.spacing.item_spacing = Vec2::new(8.0, 6.0);
        style.interaction.tooltip_delay = 0.35;
    });
}

/// Returns a standard macOS-styled rounded card [`egui::Frame`] for messages, roster items,
/// and skill cards.
pub fn card_frame(palette: &AiPalette) -> egui::Frame {
    egui::Frame::NONE
        .fill(palette.card_bg)
        .stroke(Stroke::new(1.0_f32, palette.border))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(12, 10))
}

/// Returns an elevated floating [`egui::Frame`] with a soft drop shadow for popovers,
/// command palettes, and modal sheets.
pub fn elevated_frame(palette: &AiPalette) -> egui::Frame {
    egui::Frame::NONE
        .fill(palette.elevated_bg)
        .stroke(Stroke::new(1.0_f32, palette.border_strong))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::same(12))
        .shadow(egui::epaint::Shadow {
            offset: [0, 6],
            blur: 18,
            spread: 0,
            color: palette.shadow_color,
        })
}

/// Paints a compact rounded capsule badge (`label`) with custom `fill` and `text_color`.
pub fn pill_badge(
    ui: &mut egui::Ui,
    label: &str,
    fill: Color32,
    text_color: Color32,
) -> egui::Response {
    let font = FontId::proportional(11.0);
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font, text_color);
    let size = Vec2::new(galley.size().x + 14.0, (galley.size().y + 5.0).max(18.0));
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::hover());
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        painter.rect_filled(rect, CornerRadius::same(9), fill);
        let text_pos = Pos2::new(
            rect.center().x - galley.size().x * 0.5,
            rect.center().y - galley.size().y * 0.5,
        );
        painter.galley(text_pos, galley, text_color);
    }
    response
}

/// Paints a removable pill chip (e.g. active `/skill` or attached file badge).
///
/// Returns `true` if the user clicked the pill to remove it.
#[must_use]
pub fn removable_pill(
    ui: &mut egui::Ui,
    label: &str,
    accent: Color32,
    palette: &AiPalette,
) -> bool {
    let text = format!("{label}  ×");
    let font = FontId::proportional(11.0);
    let fg = member_text_color(accent, palette.is_light);
    let galley = ui.painter().layout_no_wrap(text, font, fg);
    let size = Vec2::new(galley.size().x + 14.0, (galley.size().y + 6.0).max(20.0));
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    if ui.is_rect_visible(rect) {
        let hovered = response.hovered();
        let base = if palette.is_light {
            palette.card_bg
        } else {
            palette.surface_bg
        };
        let bg = blend_color(
            base,
            accent,
            if hovered {
                if palette.is_light {
                    0.18
                } else {
                    0.24
                }
            } else if palette.is_light {
                0.12
            } else {
                0.16
            },
        );
        let painter = ui.painter();
        painter.rect_filled(rect, CornerRadius::same(10), bg);
        painter.rect_stroke(
            rect,
            CornerRadius::same(10),
            Stroke::new(
                1.0_f32,
                blend_color(base, accent, if hovered { 0.55 } else { 0.35 }),
            ),
            StrokeKind::Inside,
        );
        painter.galley(
            Pos2::new(
                rect.center().x - galley.size().x * 0.5,
                rect.center().y - galley.size().y * 0.5,
            ),
            galley,
            fg,
        );
    }
    if response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response.clicked()
}

/// Paints a status indicator dot with an optional subtle animated halo pulse.
///
/// Strictly preserves 0% idle CPU: `request_repaint_after` is scheduled **only** when
/// `pulsing` is `true` (e.g. an agent is actively thinking or streaming).
pub fn status_dot(ui: &mut egui::Ui, color: Color32, pulsing: bool) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(12.0), egui::Sense::hover());
    if ui.is_rect_visible(rect) {
        let center = rect.center();
        let painter = ui.painter();
        if pulsing {
            let t = ui.ctx().input(|i| i.time);
            #[allow(clippy::cast_possible_truncation)]
            let wave = ((t * 4.2).sin() * 0.5 + 0.5) as f32;
            let halo_radius = 3.8 + wave * 2.4;
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let halo_alpha = (110.0 * (1.0 - wave * 0.65)).clamp(20.0, 120.0) as u8;
            painter.circle_filled(center, halo_radius, with_alpha(color, halo_alpha));
            ui.ctx().request_repaint_after(Duration::from_millis(60));
        }
        painter.circle_filled(center, 3.5, color);
    }
    response
}

/// Renders a sleek macOS-style segmented tab control and updates `current` on click.
///
/// Returns `true` if the selected tab changed this frame.
pub fn segmented_tabs<T: Copy + PartialEq>(
    ui: &mut egui::Ui,
    palette: &AiPalette,
    current: &mut T,
    items: &[(T, &str)],
) -> bool {
    let mut changed = false;
    let track_bg = if palette.is_light {
        Color32::from_rgba_unmultiplied(0x00, 0x00, 0x00, 0x09)
    } else {
        Color32::from_rgba_unmultiplied(0x00, 0x00, 0x00, 0x2E)
    };
    egui::Frame::NONE
        .fill(track_bg)
        .stroke(Stroke::new(1.0_f32, palette.border))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::same(2))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                for &(value, label) in items {
                    let selected = *current == value;
                    let text_color = if selected {
                        palette.text_primary
                    } else {
                        palette.text_muted
                    };
                    let font = FontId::proportional(11.5);
                    let galley = ui
                        .painter()
                        .layout_no_wrap(label.to_owned(), font, text_color);
                    let size = Vec2::new(galley.size().x + 16.0, 22.0);
                    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click());
                    if ui.is_rect_visible(rect) {
                        let painter = ui.painter();
                        if selected {
                            let active_fill = if palette.is_light {
                                Color32::WHITE
                            } else {
                                palette.elevated_bg
                            };
                            painter.rect_filled(rect, CornerRadius::same(6), active_fill);
                            painter.rect_stroke(
                                rect,
                                CornerRadius::same(6),
                                Stroke::new(1.0_f32, palette.border),
                                StrokeKind::Inside,
                            );
                        } else if resp.hovered() {
                            painter.rect_filled(rect, CornerRadius::same(6), palette.hover_bg);
                        }
                        painter.galley(
                            Pos2::new(
                                rect.center().x - galley.size().x * 0.5,
                                rect.center().y - galley.size().y * 0.5,
                            ),
                            galley,
                            text_color,
                        );
                    }
                    if resp.hovered() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    if resp.clicked() && !selected {
                        *current = value;
                        changed = true;
                    }
                }
            });
        });
    changed
}

/// Renders an uppercase macOS section header with an optional right-aligned subtitle.
pub fn section_header(ui: &mut egui::Ui, title: &str, subtitle: Option<&str>, palette: &AiPalette) {
    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new(title.to_uppercase())
                .size(10.5)
                .strong()
                .color(palette.text_muted),
        );
        if let Some(sub) = subtitle {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    egui::RichText::new(sub)
                        .size(10.5)
                        .color(palette.text_muted),
                );
            });
        }
    });
}

/// Paints a crisp monospace keyboard shortcut keycap chip (e.g. `Ctrl+K`, `Tab`, `Esc`).
pub fn keycap_chip(ui: &mut egui::Ui, keys: &str, palette: &AiPalette) -> egui::Response {
    let font = FontId::monospace(10.5);
    let galley = ui
        .painter()
        .layout_no_wrap(keys.to_owned(), font, palette.text_secondary);
    let size = Vec2::new(galley.size().x + 10.0, (galley.size().y + 5.0).max(18.0));
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::hover());
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        painter.rect_filled(rect, CornerRadius::same(5), palette.pill_bg);
        painter.rect_stroke(
            rect,
            CornerRadius::same(5),
            Stroke::new(1.0_f32, palette.border),
            StrokeKind::Inside,
        );
        painter.galley(
            Pos2::new(
                rect.center().x - galley.size().x * 0.5,
                rect.center().y - galley.size().y * 0.5,
            ),
            galley,
            palette.text_secondary,
        );
    }
    response
}

/// Paints a square `26×26` macOS toolbar icon button using a custom vector icon closure
/// from [`crate::icons`].
pub fn icon_button(
    ui: &mut egui::Ui,
    palette: &AiPalette,
    active: bool,
    tooltip: &str,
    paint_icon: impl FnOnce(&egui::Painter, Rect, Color32),
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(26.0), egui::Sense::click());
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        if active {
            painter.rect_filled(rect, CornerRadius::same(6), palette.pill_active_bg);
            painter.rect_stroke(
                rect,
                CornerRadius::same(6),
                Stroke::new(1.0_f32, with_alpha(palette.accent, 0x88)),
                StrokeKind::Inside,
            );
        } else if response.hovered() {
            painter.rect_filled(rect, CornerRadius::same(6), palette.hover_bg);
        }
        let icon_color = if active {
            palette.accent_fg
        } else if response.hovered() {
            palette.text_primary
        } else {
            palette.text_secondary
        };
        paint_icon(painter, rect, icon_color);
    }
    if response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    if tooltip.is_empty() {
        response
    } else {
        response.on_hover_text(tooltip)
    }
}

/// Linearly blends opaque colors `a` and `b` by `t` in `0.0..=1.0`.
#[must_use]
pub fn blend_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let inv = 1.0 - t;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let r = (f32::from(a.r()) * inv + f32::from(b.r()) * t).round() as u8;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let g = (f32::from(a.g()) * inv + f32::from(b.g()) * t).round() as u8;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let bl = (f32::from(a.b()) * inv + f32::from(b.b()) * t).round() as u8;
    Color32::from_rgb(r, g, bl)
}

/// Returns a copy of `color` with unmultiplied alpha set to `alpha`.
#[must_use]
pub fn with_alpha(color: Color32, alpha: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), alpha)
}

/// Returns a crisp, WCAG-readable foreground color derived from an agent member's raw hex
/// badge color (`#38BDF8`, `#F59E0B`, `#10B981`, etc.) so names and avatar glyphs remain
/// legible on both white light-mode cards and dark elevated surfaces.
#[must_use]
pub fn member_text_color(raw: Color32, is_light: bool) -> Color32 {
    if is_light {
        let backdrop = Color32::WHITE;
        let dark_ink = Color32::from_rgb(0x14, 0x16, 0x1C);
        for step in 0..=24_u8 {
            let t = f32::from(step) / 24.0;
            let candidate = blend_color(raw, dark_ink, t);
            if wcag_contrast_ratio(candidate, backdrop) >= 4.5 {
                return candidate;
            }
        }
        dark_ink
    } else {
        let backdrop = Color32::from_rgb(0x28, 0x29, 0x30);
        for step in 0..=24_u8 {
            let t = f32::from(step) / 24.0;
            let candidate = blend_color(raw, Color32::WHITE, t);
            if wcag_contrast_ratio(candidate, backdrop) >= 4.5 {
                return candidate;
            }
        }
        Color32::WHITE
    }
}

/// Picks a high-contrast foreground color (white or near-black ink) for text painted over
/// a solid opaque background `bg` (such as primary `accent`, `success`, or `danger` buttons).
#[must_use]
pub fn contrasting_text_color(bg: Color32) -> Color32 {
    if perceived_luminance(bg) >= 150.0 {
        Color32::from_rgb(0x1C, 0x1C, 0x1E)
    } else {
        Color32::WHITE
    }
}

/// Computes the WCAG 2.1 contrast ratio (`1.0..=21.0`) between two opaque sRGB colors.
#[must_use]
pub fn wcag_contrast_ratio(fg: Color32, bg: Color32) -> f32 {
    let l1 = relative_luminance(fg);
    let l2 = relative_luminance(bg);
    let (hi, lo) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
    (hi + 0.05) / (lo + 0.05)
}

/// Truncates `text` cleanly on UTF-8 character boundaries with a trailing ellipsis (`…`) so its
/// rendered single-line width in `font` stays within `max_width` logical points.
#[must_use]
pub fn truncate_text_to_width(
    painter: &egui::Painter,
    text: &str,
    font: &FontId,
    max_width: f32,
) -> String {
    if max_width <= 0.0 || text.is_empty() {
        return String::new();
    }
    let full = painter.layout_no_wrap(text.to_owned(), font.clone(), Color32::WHITE);
    if full.size().x <= max_width {
        return text.to_owned();
    }
    let ellipsis_w = painter
        .layout_no_wrap(String::from("…"), font.clone(), Color32::WHITE)
        .size()
        .x;
    if max_width <= ellipsis_w {
        return String::from("…");
    }
    let chars: Vec<char> = text.chars().collect();
    let mut lo = 0_usize;
    let mut hi = chars.len();
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        let mut candidate: String = chars[..mid].iter().collect();
        candidate.push('…');
        let w = painter
            .layout_no_wrap(candidate, font.clone(), Color32::WHITE)
            .size()
            .x;
        if w <= max_width {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let mut out: String = chars[..lo].iter().collect();
    let trimmed = out.trim_end().len();
    out.truncate(trimmed);
    out.push('…');
    out
}

/// Alpha-composites translucent `fg` over opaque `bg`.
#[must_use]
pub fn composite_over(fg: Color32, bg: Color32) -> Color32 {
    let alpha = f32::from(fg.a()) / 255.0;
    blend_color(bg, fg, alpha)
}

fn srgb_to_linear(channel: u8) -> f32 {
    let c = f32::from(channel) / 255.0;
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

fn relative_luminance(c: Color32) -> f32 {
    0.2126 * srgb_to_linear(c.r()) + 0.7152 * srgb_to_linear(c.g()) + 0.0722 * srgb_to_linear(c.b())
}

fn ensure_accent_fg_contrast(
    accent: Color32,
    backgrounds: &[Color32],
    is_light: bool,
    fallback: Color32,
) -> Color32 {
    let target = if is_light {
        Color32::from_rgb(0x0B, 0x16, 0x2C)
    } else {
        Color32::WHITE
    };
    for step in 0..=24_u8 {
        let t = f32::from(step) / 24.0;
        let candidate = blend_color(accent, target, t);
        if backgrounds
            .iter()
            .all(|&bg| wcag_contrast_ratio(candidate, bg) >= 4.6)
        {
            return candidate;
        }
    }
    fallback
}

fn perceived_luminance(c: Color32) -> f32 {
    0.299 * f32::from(c.r()) + 0.587 * f32::from(c.g()) + 0.114 * f32::from(c.b())
}

fn ensure_muted_contrast(
    muted: Color32,
    backgrounds: &[Color32],
    is_light: bool,
    fallback: Color32,
) -> Color32 {
    let target = if is_light {
        Color32::from_rgb(0x1C, 0x1C, 0x1E)
    } else {
        Color32::from_rgb(0xD4, 0xD8, 0xE2)
    };
    for step in 0..=24_u8 {
        let t = f32::from(step) / 24.0;
        let candidate = blend_color(muted, target, t);
        if backgrounds
            .iter()
            .all(|&bg| wcag_contrast_ratio(candidate, bg) >= 4.5)
        {
            return candidate;
        }
    }
    fallback
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::icons::paint_sparkle_icon;

    #[test]
    fn palettes_adapt_cleanly_to_dark_light_and_classic_themes() {
        let dark = AiPalette::from_theme(&Theme::macos_dark());
        let light = AiPalette::from_theme(&Theme::macos_light());
        let classic = AiPalette::from_theme(&Theme::classic_dark());

        assert!(!dark.is_light);
        assert!(light.is_light);
        assert!(!classic.is_light);

        assert_ne!(dark.surface_bg, dark.text_primary);
        assert_ne!(light.surface_bg, light.text_primary);
        assert_ne!(classic.surface_bg, classic.text_primary);
        assert_ne!(dark.card_bg, light.card_bg);
        assert_ne!(dark.diff_add_fg, dark.diff_del_fg);
        assert_ne!(light.diff_add_fg, light.diff_del_fg);
    }

    #[test]
    fn visuals_sync_and_micro_widgets_render_headlessly_in_dark_and_light() {
        for theme in [
            Theme::macos_dark(),
            Theme::macos_light(),
            Theme::classic_dark(),
        ] {
            let ctx = egui::Context::default();
            apply_egui_theme_visuals(&ctx, &theme);
            let palette = AiPalette::from_theme(&theme);
            assert_eq!(ctx.style().visuals.dark_mode, !theme.is_light());
            assert_eq!(ctx.style().visuals.panel_fill, palette.surface_bg);

            let mut active_tab = 0_u8;
            let output = ctx.run(egui::RawInput::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    card_frame(&palette).show(ui, |ui| {
                        section_header(ui, "Agents", Some("2 ready"), &palette);
                        ui.horizontal(|ui| {
                            status_dot(ui, palette.success, false);
                            status_dot(ui, palette.warning, true);
                            pill_badge(ui, "Safe Mode", palette.accent_soft, palette.accent_fg);
                            let _ = removable_pill(ui, "/rust-review", palette.accent, &palette);
                            keycap_chip(ui, "Ctrl+K", &palette);
                            let _ =
                                icon_button(ui, &palette, true, "AI Assist", paint_sparkle_icon);
                        });
                        let _ = segmented_tabs(
                            ui,
                            &palette,
                            &mut active_tab,
                            &[(0, "Chat"), (1, "Team"), (2, "Skills")],
                        );
                    });
                    elevated_frame(&palette).show(ui, |ui| {
                        ui.label("Elevated popover");
                    });
                });
            });
            assert!(!output.shapes.is_empty());
        }
    }

    #[test]
    fn accent_fg_and_member_colors_meet_wcag_aa_in_light_and_dark_themes() {
        for theme in [
            Theme::macos_light(),
            Theme::macos_dark(),
            Theme::classic_dark(),
        ] {
            let p = AiPalette::from_theme(&theme);

            // Interactive pill & diff fills MUST be fully opaque (`a() == 255`) to avoid
            // `egui 0.31` `from_rgba_unmultiplied` gamma-lift in `egui_glow`.
            for (name, bg) in [
                ("pill_bg", p.pill_bg),
                ("pill_active_bg", p.pill_active_bg),
                ("accent_soft", p.accent_soft),
                ("hover_bg", p.hover_bg),
                ("diff_add_bg", p.diff_add_bg),
                ("diff_del_bg", p.diff_del_bg),
            ] {
                assert_eq!(
                    bg.a(),
                    255,
                    "{}: {name} must be opaque (a == 255)",
                    theme.name
                );
            }

            // `text_primary`, `text_muted`, and `accent_fg` must all meet WCAG AA (>= 4.5:1)
            // across every interactive pill/surface background in both light and dark themes.
            for (bg_name, bg) in [
                ("surface_bg", p.surface_bg),
                ("card_bg", p.card_bg),
                ("elevated_bg", p.elevated_bg),
                ("pill_bg", p.pill_bg),
                ("pill_active_bg", p.pill_active_bg),
                ("accent_soft", p.accent_soft),
                ("hover_bg", p.hover_bg),
            ] {
                assert!(
                    wcag_contrast_ratio(p.text_primary, bg) >= 4.5,
                    "{}: text_primary on {bg_name} below 4.5:1 ({:.2})",
                    theme.name,
                    wcag_contrast_ratio(p.text_primary, bg)
                );
                assert!(
                    wcag_contrast_ratio(p.text_muted, bg) >= 4.5,
                    "{}: text_muted on {bg_name} below 4.5:1 ({:.2})",
                    theme.name,
                    wcag_contrast_ratio(p.text_muted, bg)
                );
                assert!(
                    wcag_contrast_ratio(p.accent_fg, bg) >= 4.5,
                    "{}: accent_fg on {bg_name} below 4.5:1 ({:.2})",
                    theme.name,
                    wcag_contrast_ratio(p.accent_fg, bg)
                );
            }
            for (bg_name, bg) in [
                ("surface_bg", p.surface_bg),
                ("card_bg", p.card_bg),
                ("elevated_bg", p.elevated_bg),
                ("pill_bg", p.pill_bg),
                ("hover_bg", p.hover_bg),
            ] {
                for (tok_name, tok) in [
                    ("success", p.success),
                    ("warning", p.warning),
                    ("danger", p.danger),
                ] {
                    assert!(
                        wcag_contrast_ratio(tok, bg) >= 4.5,
                        "{}: {tok_name} on {bg_name} below 4.5:1 ({:.2})",
                        theme.name,
                        wcag_contrast_ratio(tok, bg)
                    );
                }
            }
            assert!(
                wcag_contrast_ratio(p.accent_text, p.accent) >= 3.5,
                "{}: accent_text on solid accent below 3.5:1",
                theme.name
            );
        }

        // Bright member hex colors must darken to WCAG AA >= 4.5:1 on white light-mode cards.
        for raw in [
            Color32::from_rgb(0x38, 0xBD, 0xF8),
            Color32::from_rgb(0xF5, 0x9E, 0x0B),
            Color32::from_rgb(0x10, 0xB9, 0x81),
            Color32::from_rgb(0xEC, 0x48, 0x99),
            Color32::from_rgb(0x63, 0x66, 0xF1),
        ] {
            let light_fg = member_text_color(raw, true);
            assert!(
                wcag_contrast_ratio(light_fg, Color32::WHITE) >= 4.5,
                "light member color {raw:?} -> {light_fg:?} below 4.5:1"
            );
            let dark_fg = member_text_color(raw, false);
            assert!(
                wcag_contrast_ratio(dark_fg, Color32::from_rgb(0x28, 0x29, 0x30)) >= 4.5,
                "dark member color {raw:?} -> {dark_fg:?} below 4.5:1"
            );
        }
    }
}
