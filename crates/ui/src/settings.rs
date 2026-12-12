//! Interactive macOS-style Settings sheet synced live with Neovim `:set`, `config.toml`,
//! and Vimrs AI Code Assist / AI Team preferences.
//!
//! Painted directly with `egui::Painter` primitives for zero persistent widget overhead.

use egui::{Color32, CornerRadius, FontId, Pos2, Rect, Stroke, StrokeKind, Vec2};
use vimrs::config::{EditorConfig, Theme};

use crate::grid::snap_rect_to_pixels;
use crate::icons::{
    paint_ai_team_icon, paint_close_icon, paint_refresh_icon, paint_shield_icon, paint_skill_icon,
    paint_sparkle_icon,
};
use crate::ui_theme::{blend_color, with_alpha, AiPalette};

/// Active tab inside the 2-tab Settings sheet header (`Editor` · `AI & Assist`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SettingsTab {
    /// Core editor appearance, Neovim `:set` toggles, and typography steppers.
    #[default]
    Editor,
    /// Inline ghost text, Copilot LSP, local CLI Code Assist provider, AI Team, and skills.
    AiAssist,
}

impl SettingsTab {
    /// Toggles between [`SettingsTab::Editor`] and [`SettingsTab::AiAssist`] (used by keyboard
    /// tab navigation inside the Settings sheet).
    #[must_use]
    pub const fn toggle(self) -> Self {
        match self {
            Self::Editor => Self::AiAssist,
            Self::AiAssist => Self::Editor,
        }
    }
}

/// Snapshot of AI & Code Assist preferences displayed in the `AI & Assist` Settings tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AiSettingsState {
    /// Enable inline ghost-text previews (Copilot LSP or local CLI fallback).
    pub inline_ghost_text: bool,
    /// Enable GitHub Copilot language server (`:set copilot`).
    pub copilot_lsp: bool,
    /// Preferred local CLI provider binary name (`None` = automatic priority selection).
    pub local_cli_provider: Option<String>,
    /// Installed & Safe-Mode-ready local CLI provider binary names (e.g. `["agy", "opencode"]`).
    pub available_providers: Vec<String>,
    /// Installed & policy-allowed CLI providers missing a required API key env var (e.g. `["claude"]`).
    pub needs_api_key_providers: Vec<String>,
    /// Show the subtle floating `AI Ctrl+K` chip on multi-line selections.
    pub selection_quick_chip: bool,
    /// Automatically connect offline agents when sending a message in AI Team.
    pub ai_team_auto_connect: bool,
    /// Number of local skills currently loaded from `~/.agents/skills` and workspace.
    pub loaded_skills_count: usize,
}

impl Default for AiSettingsState {
    fn default() -> Self {
        Self {
            inline_ghost_text: true,
            copilot_lsp: true,
            local_cli_provider: None,
            available_providers: Vec::new(),
            needs_api_key_providers: Vec::new(),
            selection_quick_chip: true,
            ai_team_auto_connect: true,
            loaded_skills_count: 0,
        }
    }
}

impl AiSettingsState {
    /// Builds an [`AiSettingsState`] synchronized with persisted [`EditorConfig`] AI fields.
    #[must_use]
    pub fn from_editor_config(editor_cfg: &EditorConfig) -> Self {
        Self {
            inline_ghost_text: editor_cfg.ai_inline_ghost_text,
            copilot_lsp: editor_cfg.copilot_enabled,
            local_cli_provider: editor_cfg.ai_local_cli_provider.clone(),
            selection_quick_chip: editor_cfg.ai_selection_quick_chip,
            ai_team_auto_connect: editor_cfg.ai_team_auto_connect,
            ..Self::default()
        }
    }
}

/// Action emitted by [`paint_settings_panel`] (core editor settings).
#[derive(Clone, Debug, PartialEq)]
pub enum SettingsAction {
    /// No control clicked.
    None,
    /// Dismiss the Settings sheet.
    Close,
    /// Apply a built-in theme preset (`"macos-dark"`, `"macos-light"`, `"classic-dark"`).
    SelectTheme(String),
    /// Switch directly to the Extensions panel to browse VS Code themes.
    OpenExtensions,
    /// Toggle `:set vim` (Standard beginner coding mode vs Neovim modal mode).
    ToggleVimMode,
    /// Toggle `:set autopairs` (auto-closing brackets/quotes & smart Enter indent).
    ToggleAutoPairs,
    /// Toggle `:set autotag` (HTML Auto-Tag, Emmet, CSS & Tailwind autocomplete).
    ToggleAutoTag,
    /// Toggle `:set copilot` (GitHub Copilot inline AI suggestions).
    ToggleCopilot,
    /// Toggle `:set autocomplete` (symbol/keyword/snippet completion popup).
    ToggleAutocomplete,
    /// Toggle `:set number`.
    ToggleNumber,
    /// Toggle `:set relativenumber`.
    ToggleRelativeNumber,
    /// Toggle `:set wrap`.
    ToggleWrap,
    /// Toggle `:set expandtab`.
    ToggleExpandTab,
    /// Toggle `:set cursorline`.
    ToggleCursorLine,
    /// Toggle `:set ignorecase`.
    ToggleIgnoreCase,
    /// Toggle `:set smartcase`.
    ToggleSmartCase,
    /// Toggle `:set thailangmap` (Thai Kedmanee Normal/Visual mapping).
    ToggleThaiLangmap,
    /// Toggle `:set hujk` (`h/u/j/k` navigation + `l` Undo + `<Space>` leader).
    ToggleHujkNav,
    /// Adjust `:set tabstop=N`.
    SetTabStop(usize),
    /// Adjust `:set scrolloff=N`.
    SetScrollOff(usize),
    /// Adjust `:set fontsize=N`.
    SetFontSize(f32),
    /// Open `~/.config/vimrs/config.toml` directly in a buffer (`:config`).
    EditConfigFile,
    /// Reload `~/.config/vimrs/config.toml` (`:source`).
    ReloadConfig,
    /// Save current settings and active theme to `~/.config/vimrs/config.toml` (`:saveconfig`).
    SaveConfig,
}

/// AI & Code Assist settings action emitted by [`paint_settings_panel_tabbed`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AiSettingsAction {
    /// Switch the active Settings header tab (`Editor` vs `AI & Assist`).
    SelectTab(SettingsTab),
    /// Toggle inline ghost-text suggestions.
    ToggleInlineGhostText,
    /// Toggle GitHub Copilot LSP (`:set copilot`).
    ToggleCopilotLsp,
    /// Select the preferred local Safe-Mode CLI provider (`None` = Auto).
    SelectLocalCliProvider(Option<String>),
    /// Toggle the subtle floating `AI Ctrl+K` chip on multi-line selections.
    ToggleSelectionQuickChip,
    /// Toggle automatic ACP connection when posting in AI Team.
    ToggleAiTeamAutoConnect,
    /// Reload local `SKILL.md` skills from disk.
    ReloadLocalSkills,
    /// Close Settings and launch the `Ctrl+K` AI Code Assist palette.
    OpenCodeAssist,
    /// Close Settings and open the AI Team panel.
    OpenAiTeam,
    /// Close Settings and open the AI Team Accounts & Safe Mode sheet.
    OpenAccountsSafety,
}

/// Visual inputs and pointer state passed to [`paint_settings_panel_tabbed`].
#[derive(Clone, Copy, Debug)]
pub struct SettingsView<'a> {
    /// Active editor configuration snapshot.
    pub editor_cfg: &'a EditorConfig,
    /// Active Vimrs color theme.
    pub theme: &'a Theme,
    /// Currently selected tab (`Editor` or `AI & Assist`).
    pub active_tab: SettingsTab,
    /// Snapshot of AI & Code Assist settings rendered in the `AI & Assist` tab.
    pub ai_state: &'a AiSettingsState,
    /// Current pointer hover position, if inside the window.
    pub hover_pos: Option<Pos2>,
    /// Primary (left) click position on this frame, if pressed.
    pub primary_click: Option<Pos2>,
}

struct SheetPaintCtx<'a> {
    painter: &'a egui::Painter,
    card_rect: Rect,
    palette: &'a AiPalette,
    ppp: f32,
    hover_pos: Option<Pos2>,
    primary_click: Option<Pos2>,
}

/// Paints the centered macOS Settings sheet synchronized with Neovim `:set` options
/// (backward-compatible entrypoint defaulting to the `Editor` tab).
#[must_use]
pub fn paint_settings_panel(
    painter: &egui::Painter,
    viewport_rect: Rect,
    editor_cfg: &EditorConfig,
    theme: &Theme,
    hover_pos: Option<Pos2>,
    primary_click: Option<Pos2>,
) -> (SettingsAction, bool) {
    let ai_state = AiSettingsState::from_editor_config(editor_cfg);
    let view = SettingsView {
        editor_cfg,
        theme,
        active_tab: SettingsTab::Editor,
        ai_state: &ai_state,
        hover_pos,
        primary_click,
    };
    let (action, _ai_action, hovering) = paint_settings_panel_tabbed(painter, viewport_rect, &view);
    (action, hovering)
}

/// Paints the centered 2-tab (`Editor` · `AI & Assist`) macOS Settings sheet inside the
/// `540×640` card, returning `(editor_action, ai_action, hovering_clickable)`.
#[must_use]
pub fn paint_settings_panel_tabbed(
    painter: &egui::Painter,
    viewport_rect: Rect,
    view: &SettingsView<'_>,
) -> (SettingsAction, Option<AiSettingsAction>, bool) {
    let editor_cfg = view.editor_cfg;
    let theme = view.theme;
    let active_tab = view.active_tab;
    let ai_state = view.ai_state;
    let hover_pos = view.hover_pos;
    let primary_click = view.primary_click;
    let palette = AiPalette::from_theme(theme);
    let ppp = painter.pixels_per_point().max(1.0);
    let is_light = theme.is_light();

    let backdrop = if is_light {
        Color32::from_rgba_unmultiplied(0x00, 0x00, 0x00, 0x26)
    } else {
        Color32::from_rgba_unmultiplied(0x00, 0x00, 0x00, 0x66)
    };
    painter.rect_filled(viewport_rect, CornerRadius::ZERO, backdrop);

    let card_w = 540.0_f32.min((viewport_rect.width() - 32.0).max(320.0));
    let card_h = 640.0_f32.min((viewport_rect.height() - 20.0).max(320.0));
    let card_rect = snap_rect_to_pixels(
        Rect::from_center_size(viewport_rect.center(), Vec2::new(card_w, card_h)),
        ppp,
    );

    for (expand, alpha) in [(10.0, 14_u8), (5.0, 22_u8), (2.0, 28_u8)] {
        painter.rect_filled(
            card_rect
                .expand(expand)
                .translate(Vec2::new(0.0, expand * 0.45)),
            CornerRadius::same(14),
            Color32::from_rgba_unmultiplied(0, 0, 0, alpha),
        );
    }

    let card_bg = palette.elevated_bg;
    let sub_bg = palette.card_bg;
    let hover_bg = palette.hover_bg;
    let border = palette.border;
    let fg = palette.text_primary;
    let muted = palette.text_muted;
    let accent = palette.accent;

    painter.rect_filled(card_rect, CornerRadius::same(12), card_bg);
    painter.rect_stroke(
        card_rect,
        CornerRadius::same(12),
        Stroke::new(1.0 / ppp, palette.border_strong),
        StrokeKind::Inside,
    );

    let mut action = SettingsAction::None;
    let mut ai_action: Option<AiSettingsAction> = None;
    let mut hovering_clickable = false;

    // 1. Header with compact 2-tab segmented control (`Editor` · `AI & Assist`).
    let header_y = card_rect.min.y + 23.0;
    painter.text(
        Pos2::new(card_rect.min.x + 18.0, header_y),
        egui::Align2::LEFT_CENTER,
        "Settings",
        FontId::proportional(15.0),
        fg,
    );

    let tab_track_w = 196.0;
    let tab_track_h = 26.0;
    let tab_track = snap_rect_to_pixels(
        Rect::from_center_size(
            Pos2::new(card_rect.center().x, header_y),
            Vec2::new(tab_track_w, tab_track_h),
        ),
        ppp,
    );
    let track_bg = palette.pill_bg;
    painter.rect_filled(tab_track, CornerRadius::same(8), track_bg);
    painter.rect_stroke(
        tab_track,
        CornerRadius::same(8),
        Stroke::new(1.0 / ppp, border),
        StrokeKind::Inside,
    );

    let half_w = (tab_track.width() - 4.0) * 0.5;
    let tabs = [
        (SettingsTab::Editor, "Editor", 0.0),
        (SettingsTab::AiAssist, "AI & Assist", 1.0),
    ];
    for (tab_id, tab_label, idx) in tabs {
        let seg_rect = snap_rect_to_pixels(
            Rect::from_min_size(
                Pos2::new(tab_track.min.x + 2.0 + idx * half_w, tab_track.min.y + 2.0),
                Vec2::new(half_w, tab_track_h - 4.0),
            ),
            ppp,
        );
        let selected = active_tab == tab_id;
        let hov = hover_pos.is_some_and(|p| seg_rect.contains(p));
        if selected {
            let active_fill = if is_light {
                Color32::WHITE
            } else {
                palette.surface_bg
            };
            painter.rect_filled(seg_rect, CornerRadius::same(6), active_fill);
            painter.rect_stroke(
                seg_rect,
                CornerRadius::same(6),
                Stroke::new(1.0 / ppp, border),
                StrokeKind::Inside,
            );
        } else if hov {
            painter.rect_filled(seg_rect, CornerRadius::same(6), hover_bg);
        }

        if tab_id == SettingsTab::AiAssist {
            let icon_rect = Rect::from_center_size(
                Pos2::new(seg_rect.min.x + 14.0, seg_rect.center().y),
                Vec2::splat(11.0),
            );
            paint_sparkle_icon(
                painter,
                icon_rect,
                if selected { palette.accent_fg } else { muted },
            );
            painter.text(
                Pos2::new(seg_rect.center().x + 6.0, seg_rect.center().y),
                egui::Align2::CENTER_CENTER,
                tab_label,
                FontId::proportional(11.5),
                if selected { fg } else { muted },
            );
        } else {
            painter.text(
                seg_rect.center(),
                egui::Align2::CENTER_CENTER,
                tab_label,
                FontId::proportional(11.5),
                if selected { fg } else { muted },
            );
        }

        if hov {
            hovering_clickable = true;
        }
        if primary_click.is_some_and(|p| seg_rect.contains(p)) && !selected {
            ai_action = Some(AiSettingsAction::SelectTab(tab_id));
        }
    }

    let close_rect = Rect::from_center_size(
        Pos2::new(card_rect.max.x - 22.0, header_y),
        Vec2::splat(22.0),
    );
    if hover_pos.is_some_and(|p| close_rect.contains(p)) {
        painter.rect_filled(close_rect, CornerRadius::same(6), hover_bg);
        hovering_clickable = true;
    }
    paint_close_icon(painter, close_rect, muted);
    if primary_click.is_some_and(|p| close_rect.contains(p) || !card_rect.contains(p)) {
        return (SettingsAction::Close, None, hovering_clickable);
    }

    painter.hline(
        (card_rect.min.x + 16.0)..=(card_rect.max.x - 16.0),
        card_rect.min.y + 44.0,
        Stroke::new(1.0 / ppp, border),
    );

    // 2. Tab body (strictly clipped above footer so short viewports never bleed over buttons).
    let footer_top = card_rect.max.y - 50.0;
    let body_clip = Rect::from_min_max(
        Pos2::new(card_rect.min.x, card_rect.min.y + 45.0),
        Pos2::new(
            card_rect.max.x,
            (footer_top - 2.0).max(card_rect.min.y + 45.0),
        ),
    );
    let body_painter = painter.with_clip_rect(body_clip);
    let body_ctx = SheetPaintCtx {
        painter: &body_painter,
        card_rect,
        palette: &palette,
        ppp,
        hover_pos: hover_pos.filter(|p| body_clip.contains(*p)),
        primary_click: primary_click.filter(|p| body_clip.contains(*p)),
    };
    match active_tab {
        SettingsTab::Editor => {
            let (ed_act, ed_hov) = paint_editor_tab_body(&body_ctx, editor_cfg, theme);
            if ed_act != SettingsAction::None {
                action = ed_act;
            }
            hovering_clickable |= ed_hov;
        }
        SettingsTab::AiAssist => {
            let (tab_ai_act, tab_hov) = paint_ai_assist_tab_body(&body_ctx, ai_state);
            if tab_ai_act.is_some() {
                ai_action = tab_ai_act;
            }
            hovering_clickable |= tab_hov;
        }
    }

    // 3. Bottom config.toml action bar (shared across both tabs).
    painter.hline(
        (card_rect.min.x + 16.0)..=(card_rect.max.x - 16.0),
        footer_top,
        Stroke::new(1.0 / ppp, border),
    );

    let btn_y = footer_top + 11.0;
    let edit_btn = snap_rect_to_pixels(
        Rect::from_min_size(
            Pos2::new(card_rect.min.x + 20.0, btn_y),
            Vec2::new(132.0, 28.0),
        ),
        ppp,
    );
    let reload_btn = snap_rect_to_pixels(
        Rect::from_min_size(
            Pos2::new(edit_btn.max.x + 8.0, btn_y),
            Vec2::new(82.0, 28.0),
        ),
        ppp,
    );
    let save_btn = snap_rect_to_pixels(
        Rect::from_min_size(
            Pos2::new(card_rect.max.x - 156.0, btn_y),
            Vec2::new(136.0, 28.0),
        ),
        ppp,
    );

    for (rect, label, is_primary, btn_act) in [
        (
            edit_btn,
            "Edit config.toml",
            false,
            SettingsAction::EditConfigFile,
        ),
        (reload_btn, "Reload", false, SettingsAction::ReloadConfig),
        (
            save_btn,
            "Save as Default",
            true,
            SettingsAction::SaveConfig,
        ),
    ] {
        let hov = hover_pos.is_some_and(|p| rect.contains(p));
        let bg = if is_primary {
            if hov {
                accent.linear_multiply(1.1)
            } else {
                accent
            }
        } else if hov {
            hover_bg
        } else {
            sub_bg
        };
        painter.rect_filled(rect, CornerRadius::same(7), bg);
        if !is_primary {
            painter.rect_stroke(
                rect,
                CornerRadius::same(7),
                Stroke::new(1.0 / ppp, border),
                StrokeKind::Inside,
            );
        }
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            label,
            FontId::proportional(12.0),
            if is_primary { palette.accent_text } else { fg },
        );
        if hov {
            hovering_clickable = true;
        }
        if primary_click.is_some_and(|p| rect.contains(p)) {
            action = btn_act;
        }
    }

    (action, ai_action, hovering_clickable)
}

fn paint_editor_tab_body(
    sctx: &SheetPaintCtx<'_>,
    editor_cfg: &EditorConfig,
    theme: &Theme,
) -> (SettingsAction, bool) {
    let painter = sctx.painter;
    let card_rect = sctx.card_rect;
    let palette = sctx.palette;
    let ppp = sctx.ppp;
    let hover_pos = sctx.hover_pos;
    let primary_click = sctx.primary_click;
    let mut action = SettingsAction::None;
    let mut hovering_clickable = false;

    let card_bg = palette.elevated_bg;
    let sub_bg = palette.card_bg;
    let hover_bg = palette.hover_bg;
    let border = palette.border;
    let fg = palette.text_primary;
    let muted = palette.text_muted;
    let accent = palette.accent;

    // 1. Theme preset row + link to VS Code Extensions.
    let mut y = card_rect.min.y + 56.0;
    painter.text(
        Pos2::new(card_rect.min.x + 20.0, y + 6.0),
        egui::Align2::LEFT_CENTER,
        format!("APPEARANCE  ·  active: {}", theme.name),
        FontId::proportional(10.5),
        muted,
    );
    y += 22.0;

    let presets = [
        ("macos-dark", "macOS Dark"),
        ("macos-light", "macOS Light"),
        ("classic-dark", "Classic"),
    ];
    let mut px = card_rect.min.x + 20.0;
    for (id, label) in presets {
        let active = theme.name.eq_ignore_ascii_case(id);
        let btn_rect = snap_rect_to_pixels(
            Rect::from_min_size(Pos2::new(px, y), Vec2::new(98.0, 26.0)),
            ppp,
        );
        let hov = hover_pos.is_some_and(|p| btn_rect.contains(p));
        let bg = if active {
            accent
        } else if hov {
            hover_bg
        } else {
            sub_bg
        };
        painter.rect_filled(btn_rect, CornerRadius::same(6), bg);
        if !active {
            painter.rect_stroke(
                btn_rect,
                CornerRadius::same(6),
                Stroke::new(1.0 / ppp, border),
                StrokeKind::Inside,
            );
        }
        painter.text(
            btn_rect.center(),
            egui::Align2::CENTER_CENTER,
            label,
            FontId::proportional(11.5),
            if active { palette.accent_text } else { fg },
        );
        if hov {
            hovering_clickable = true;
        }
        if primary_click.is_some_and(|p| btn_rect.contains(p)) {
            action = SettingsAction::SelectTheme(id.to_owned());
        }
        px += 104.0;
    }

    let ext_btn_w = (card_rect.max.x - 20.0 - px).max(110.0);
    let ext_btn = snap_rect_to_pixels(
        Rect::from_min_size(Pos2::new(px, y), Vec2::new(ext_btn_w, 26.0)),
        ppp,
    );
    let ext_hov = hover_pos.is_some_and(|p| ext_btn.contains(p));
    painter.rect_filled(
        ext_btn,
        CornerRadius::same(6),
        with_alpha(accent, if ext_hov { 0x36 } else { 0x1E }),
    );
    painter.text(
        ext_btn.center(),
        egui::Align2::CENTER_CENTER,
        "VS Code Themes...",
        FontId::proportional(11.5),
        accent,
    );
    if ext_hov {
        hovering_clickable = true;
    }
    if primary_click.is_some_and(|p| ext_btn.contains(p)) {
        action = SettingsAction::OpenExtensions;
    }

    y += 40.0;

    // 2. Boolean Neovim `:set` toggles inside a grouped macOS rounded box.
    painter.text(
        Pos2::new(card_rect.min.x + 20.0, y + 2.0),
        egui::Align2::LEFT_CENTER,
        "EDITOR OPTIONS  (NVIM :set)",
        FontId::proportional(10.5),
        muted,
    );
    y += 16.0;

    let toggles = [
        (
            "Vim Modal Mode (Off = Beginner Standard)",
            ":set vim",
            editor_cfg.vim_mode,
            SettingsAction::ToggleVimMode,
        ),
        (
            "Auto-Close Brackets & Smart Indent",
            ":set autopairs",
            editor_cfg.auto_pairs,
            SettingsAction::ToggleAutoPairs,
        ),
        (
            "HTML Auto-Tag + Tailwind IntelliSense",
            ":set autotag",
            editor_cfg.auto_tag,
            SettingsAction::ToggleAutoTag,
        ),
        (
            "Symbol & Snippet Autocomplete",
            ":set autocomplete",
            editor_cfg.autocomplete,
            SettingsAction::ToggleAutocomplete,
        ),
        (
            "GitHub Copilot AI Assistant",
            ":set copilot",
            editor_cfg.copilot_enabled,
            SettingsAction::ToggleCopilot,
        ),
        (
            "Line Numbers",
            ":set nu",
            editor_cfg.number,
            SettingsAction::ToggleNumber,
        ),
        (
            "Relative Line Numbers",
            ":set rnu",
            editor_cfg.relativenumber,
            SettingsAction::ToggleRelativeNumber,
        ),
        (
            "Soft Word Wrap",
            ":set wrap",
            editor_cfg.wrap,
            SettingsAction::ToggleWrap,
        ),
        (
            "Expand Tabs to Spaces",
            ":set et",
            editor_cfg.expandtab,
            SettingsAction::ToggleExpandTab,
        ),
        (
            "Highlight Cursor Line",
            ":set cul",
            editor_cfg.cursorline,
            SettingsAction::ToggleCursorLine,
        ),
        (
            "Case-Insensitive + SmartCase",
            ":set ic scs",
            editor_cfg.ignorecase,
            SettingsAction::ToggleIgnoreCase,
        ),
        (
            "Thai Kedmanee Langmap (Vim)",
            ":set thai",
            editor_cfg.thai_langmap,
            SettingsAction::ToggleThaiLangmap,
        ),
        (
            "h/u/j/k Nav + Space Leader (Vim)",
            ":set hujk",
            editor_cfg.hujk_navigation,
            SettingsAction::ToggleHujkNav,
        ),
    ];

    let row_h = 25.0;
    let group_rect = snap_rect_to_pixels(
        Rect::from_min_size(
            Pos2::new(card_rect.min.x + 20.0, y),
            Vec2::new(card_rect.width() - 40.0, row_h * toggles.len() as f32),
        ),
        ppp,
    );
    painter.rect_filled(group_rect, CornerRadius::same(8), sub_bg);
    painter.rect_stroke(
        group_rect,
        CornerRadius::same(8),
        Stroke::new(1.0 / ppp, border),
        StrokeKind::Inside,
    );

    for (idx, (label, vim_cmd, enabled, toggle_action)) in toggles.into_iter().enumerate() {
        let ry = group_rect.min.y + idx as f32 * row_h;
        let row_rect = Rect::from_min_size(
            Pos2::new(group_rect.min.x, ry),
            Vec2::new(group_rect.width(), row_h),
        );
        if idx > 0 {
            painter.hline(
                (group_rect.min.x + 12.0)..=(group_rect.max.x - 12.0),
                ry,
                Stroke::new(1.0 / ppp, border.linear_multiply(0.6)),
            );
        }

        let cy = row_rect.center().y;
        painter.text(
            Pos2::new(row_rect.min.x + 12.0, cy),
            egui::Align2::LEFT_CENTER,
            label,
            FontId::proportional(12.5),
            fg,
        );
        painter.text(
            Pos2::new(row_rect.max.x - 66.0, cy),
            egui::Align2::RIGHT_CENTER,
            vim_cmd,
            FontId::monospace(11.0),
            muted,
        );

        let sw_hov = paint_pill_switch(sctx, Pos2::new(row_rect.max.x - 30.0, cy), enabled);
        if sw_hov {
            hovering_clickable = true;
        }
        if primary_click.is_some_and(|p| row_rect.contains(p)) {
            action = toggle_action;
        }
    }

    y = group_rect.max.y + 12.0;

    // 3. Numeric Steppers row (Font Size, Tabstop, Scrolloff).
    let steppers = [
        (
            "Font",
            format!("{} pt", editor_cfg.font_size.round()),
            SettingsAction::SetFontSize((editor_cfg.font_size - 1.0).max(8.0)),
            SettingsAction::SetFontSize((editor_cfg.font_size + 1.0).min(36.0)),
        ),
        (
            "Tabstop",
            editor_cfg.tabstop.to_string(),
            SettingsAction::SetTabStop(editor_cfg.tabstop.saturating_sub(1).max(1)),
            SettingsAction::SetTabStop((editor_cfg.tabstop + 1).min(16)),
        ),
        (
            "Scrolloff",
            editor_cfg.scrolloff.to_string(),
            SettingsAction::SetScrollOff(editor_cfg.scrolloff.saturating_sub(1)),
            SettingsAction::SetScrollOff((editor_cfg.scrolloff + 1).min(30)),
        ),
    ];

    let step_gap = 8.0;
    let step_w = (card_rect.width() - 40.0 - step_gap * 2.0) / 3.0;
    for (idx, (label, val_str, dec_action, inc_action)) in steppers.into_iter().enumerate() {
        let sx = card_rect.min.x + 20.0 + idx as f32 * (step_w + step_gap);
        let box_rect = snap_rect_to_pixels(
            Rect::from_min_size(Pos2::new(sx, y), Vec2::new(step_w, 46.0)),
            ppp,
        );
        painter.rect_filled(box_rect, CornerRadius::same(8), sub_bg);
        painter.rect_stroke(
            box_rect,
            CornerRadius::same(8),
            Stroke::new(1.0 / ppp, border),
            StrokeKind::Inside,
        );
        painter.text(
            Pos2::new(box_rect.min.x + 10.0, box_rect.min.y + 13.0),
            egui::Align2::LEFT_CENTER,
            label,
            FontId::proportional(10.5),
            muted,
        );
        painter.text(
            Pos2::new(box_rect.min.x + 10.0, box_rect.min.y + 32.0),
            egui::Align2::LEFT_CENTER,
            val_str,
            FontId::monospace(12.5),
            fg,
        );

        let dec_rect = Rect::from_min_size(
            Pos2::new(box_rect.max.x - 52.0, box_rect.min.y + 18.0),
            Vec2::new(22.0, 22.0),
        );
        let inc_rect = Rect::from_min_size(
            Pos2::new(box_rect.max.x - 27.0, box_rect.min.y + 18.0),
            Vec2::new(22.0, 22.0),
        );
        for (btn_rect, sym, btn_act) in [(dec_rect, "−", dec_action), (inc_rect, "+", inc_action)]
        {
            let hov = hover_pos.is_some_and(|p| btn_rect.contains(p));
            painter.rect_filled(
                btn_rect,
                CornerRadius::same(5),
                if hov { hover_bg } else { card_bg },
            );
            painter.rect_stroke(
                btn_rect,
                CornerRadius::same(5),
                Stroke::new(1.0 / ppp, border),
                StrokeKind::Inside,
            );
            painter.text(
                btn_rect.center(),
                egui::Align2::CENTER_CENTER,
                sym,
                FontId::proportional(13.0),
                fg,
            );
            if hov {
                hovering_clickable = true;
            }
            if primary_click.is_some_and(|p| btn_rect.contains(p)) {
                action = btn_act;
            }
        }
    }

    (action, hovering_clickable)
}

fn paint_ai_assist_tab_body(
    sctx: &SheetPaintCtx<'_>,
    ai_state: &AiSettingsState,
) -> (Option<AiSettingsAction>, bool) {
    let painter = sctx.painter;
    let card_rect = sctx.card_rect;
    let palette = sctx.palette;
    let ppp = sctx.ppp;
    let hover_pos = sctx.hover_pos;
    let primary_click = sctx.primary_click;
    let mut ai_action: Option<AiSettingsAction> = None;
    let mut hovering_clickable = false;

    let sub_bg = palette.card_bg;
    let hover_bg = palette.hover_bg;
    let border = palette.border;
    let fg = palette.text_primary;
    let muted = palette.text_muted;
    let accent = palette.accent;
    let content_x = card_rect.min.x + 20.0;
    let content_w = card_rect.width() - 40.0;

    // 1. Inline Ghost Text, Copilot LSP, Selection Quick Chip.
    // Vertical rhythm is calibrated so the entire AI & Assist tab — including all 3 bottom
    // quick-launch buttons — fits cleanly above the footer even on 800×600 viewports (`card_h = 580`).
    let mut y = card_rect.min.y + 54.0;
    painter.text(
        Pos2::new(content_x, y + 4.0),
        egui::Align2::LEFT_CENTER,
        "INLINE COMPLETION & CODE ASSIST",
        FontId::proportional(10.5),
        muted,
    );
    y += 16.0;

    let assist_rows = [
        (
            "Inline Ghost Text",
            "Multi-line ghost previews (Tab / Alt+→)",
            ai_state.inline_ghost_text,
            AiSettingsAction::ToggleInlineGhostText,
        ),
        (
            "GitHub Copilot LSP",
            "Official copilot-language-server (:set copilot)",
            ai_state.copilot_lsp,
            AiSettingsAction::ToggleCopilotLsp,
        ),
        (
            "Selection Quick Chip",
            "Floating AI (Ctrl+K) chip on multi-line selections",
            ai_state.selection_quick_chip,
            AiSettingsAction::ToggleSelectionQuickChip,
        ),
    ];

    let row_h = 36.0;
    let group1 = snap_rect_to_pixels(
        Rect::from_min_size(Pos2::new(content_x, y), Vec2::new(content_w, row_h * 3.0)),
        ppp,
    );
    painter.rect_filled(group1, CornerRadius::same(8), sub_bg);
    painter.rect_stroke(
        group1,
        CornerRadius::same(8),
        Stroke::new(1.0 / ppp, border),
        StrokeKind::Inside,
    );

    for (idx, (title, desc, enabled, act)) in assist_rows.into_iter().enumerate() {
        let ry = group1.min.y + idx as f32 * row_h;
        let row_rect =
            Rect::from_min_size(Pos2::new(group1.min.x, ry), Vec2::new(content_w, row_h));
        if idx > 0 {
            painter.hline(
                (group1.min.x + 12.0)..=(group1.max.x - 12.0),
                ry,
                Stroke::new(1.0 / ppp, border.linear_multiply(0.6)),
            );
        }
        painter.text(
            Pos2::new(row_rect.min.x + 12.0, ry + 12.0),
            egui::Align2::LEFT_CENTER,
            title,
            FontId::proportional(12.5),
            fg,
        );
        painter.text(
            Pos2::new(row_rect.min.x + 12.0, ry + 25.5),
            egui::Align2::LEFT_CENTER,
            desc,
            FontId::proportional(10.5),
            muted,
        );

        let sw_hov = paint_pill_switch(
            sctx,
            Pos2::new(row_rect.max.x - 30.0, row_rect.center().y),
            enabled,
        );
        if sw_hov {
            hovering_clickable = true;
        }
        if primary_click.is_some_and(|p| row_rect.contains(p)) {
            ai_action = Some(act);
        }
    }

    y = group1.max.y + 12.0;

    // 2. Local CLI Assist Provider selector (`Auto`, `agy`, `codex`, `opencode`, `claude`).
    painter.text(
        Pos2::new(content_x, y + 4.0),
        egui::Align2::LEFT_CENTER,
        "LOCAL CLI ASSIST PROVIDER  (SAFE MODE ACP)",
        FontId::proportional(10.5),
        muted,
    );
    y += 16.0;

    let prov_card = snap_rect_to_pixels(
        Rect::from_min_size(Pos2::new(content_x, y), Vec2::new(content_w, 68.0)),
        ppp,
    );
    painter.rect_filled(prov_card, CornerRadius::same(8), sub_bg);
    painter.rect_stroke(
        prov_card,
        CornerRadius::same(8),
        Stroke::new(1.0 / ppp, border),
        StrokeKind::Inside,
    );

    let providers: [(Option<&str>, &str); 5] = [
        (None, "Auto"),
        (Some("agy"), "agy"),
        (Some("codex"), "codex"),
        (Some("opencode"), "opencode"),
        (Some("claude"), "claude"),
    ];
    let pill_gap = 6.0;
    let pill_w = (content_w - 24.0 - pill_gap * 4.0) / 5.0;
    let pill_y = prov_card.min.y + 10.0;
    for (idx, (prov_opt, label)) in providers.into_iter().enumerate() {
        let px = prov_card.min.x + 12.0 + idx as f32 * (pill_w + pill_gap);
        let pill_rect = snap_rect_to_pixels(
            Rect::from_min_size(Pos2::new(px, pill_y), Vec2::new(pill_w, 26.0)),
            ppp,
        );
        let selected = match (&ai_state.local_cli_provider, prov_opt) {
            (None, None) => true,
            (Some(cur), Some(target)) => cur.eq_ignore_ascii_case(target),
            _ => false,
        };
        let installed = prov_opt.is_none_or(|name| {
            ai_state
                .available_providers
                .iter()
                .any(|p| p.eq_ignore_ascii_case(name))
        });
        let needs_key = prov_opt.is_some_and(|name| {
            ai_state
                .needs_api_key_providers
                .iter()
                .any(|p| p.eq_ignore_ascii_case(name))
        });
        let hov = hover_pos.is_some_and(|p| pill_rect.contains(p));
        let bg = if selected {
            accent
        } else if hov {
            hover_bg
        } else if needs_key {
            blend_color(
                sub_bg,
                palette.warning,
                if palette.is_light { 0.12 } else { 0.16 },
            )
        } else {
            palette.pill_bg
        };
        painter.rect_filled(pill_rect, CornerRadius::same(6), bg);
        if !selected {
            painter.rect_stroke(
                pill_rect,
                CornerRadius::same(6),
                Stroke::new(
                    1.0 / ppp,
                    if needs_key {
                        with_alpha(palette.warning, 0x99)
                    } else {
                        border
                    },
                ),
                StrokeKind::Inside,
            );
        }
        let text_col = if selected {
            palette.accent_text
        } else if needs_key {
            palette.warning
        } else if installed {
            fg
        } else {
            muted
        };
        painter.text(
            pill_rect.center(),
            egui::Align2::CENTER_CENTER,
            label,
            FontId::proportional(11.5),
            text_col,
        );
        if hov {
            hovering_clickable = true;
        }
        if primary_click.is_some_and(|p| pill_rect.contains(p)) {
            ai_action = Some(AiSettingsAction::SelectLocalCliProvider(
                prov_opt.map(str::to_owned),
            ));
        }
    }

    let detected_note = match (
        ai_state.available_providers.is_empty(),
        ai_state.needs_api_key_providers.is_empty(),
    ) {
        (true, true) => String::from(
            "Auto selects the best ready official CLI on PATH (agy, codex, opencode, claude).",
        ),
        (true, false) => format!(
            "Needs API Key: {} (set env var or install another official CLI)",
            ai_state.needs_api_key_providers.join(", ")
        ),
        (false, true) => format!("Ready on PATH: {}", ai_state.available_providers.join(", ")),
        (false, false) => format!(
            "Ready: {}  ·  Needs API Key: {}",
            ai_state.available_providers.join(", "),
            ai_state.needs_api_key_providers.join(", ")
        ),
    };
    let note_clip = Rect::from_min_max(
        Pos2::new(prov_card.min.x + 10.0, prov_card.min.y + 40.0),
        Pos2::new(prov_card.max.x - 10.0, prov_card.max.y - 2.0),
    );
    painter.with_clip_rect(note_clip).text(
        Pos2::new(prov_card.min.x + 12.0, prov_card.min.y + 52.0),
        egui::Align2::LEFT_CENTER,
        detected_note,
        FontId::proportional(10.5),
        if ai_state.available_providers.is_empty() && !ai_state.needs_api_key_providers.is_empty() {
            palette.warning
        } else {
            muted
        },
    );

    y = prov_card.max.y + 12.0;

    // 3. AI Team Auto-Connect & Reload Local Skills.
    painter.text(
        Pos2::new(content_x, y + 4.0),
        egui::Align2::LEFT_CENTER,
        "AI TEAM & LOCAL SKILLS",
        FontId::proportional(10.5),
        muted,
    );
    y += 16.0;

    let team_card = snap_rect_to_pixels(
        Rect::from_min_size(Pos2::new(content_x, y), Vec2::new(content_w, 80.0)),
        ppp,
    );
    painter.rect_filled(team_card, CornerRadius::same(8), sub_bg);
    painter.rect_stroke(
        team_card,
        CornerRadius::same(8),
        Stroke::new(1.0 / ppp, border),
        StrokeKind::Inside,
    );

    // Row 1: AI Team Auto-Connect toggle.
    let auto_row = Rect::from_min_size(team_card.min, Vec2::new(content_w, 38.0));
    painter.text(
        Pos2::new(auto_row.min.x + 12.0, auto_row.min.y + 13.0),
        egui::Align2::LEFT_CENTER,
        "AI Team Auto-Connect",
        FontId::proportional(12.5),
        fg,
    );
    painter.text(
        Pos2::new(auto_row.min.x + 12.0, auto_row.min.y + 26.5),
        egui::Align2::LEFT_CENTER,
        "Automatically connect offline teammates on first message",
        FontId::proportional(10.5),
        muted,
    );
    let sw_hov = paint_pill_switch(
        sctx,
        Pos2::new(auto_row.max.x - 30.0, auto_row.center().y),
        ai_state.ai_team_auto_connect,
    );
    if sw_hov {
        hovering_clickable = true;
    }
    if primary_click.is_some_and(|p| auto_row.contains(p)) {
        ai_action = Some(AiSettingsAction::ToggleAiTeamAutoConnect);
    }

    painter.hline(
        (team_card.min.x + 12.0)..=(team_card.max.x - 12.0),
        team_card.min.y + 38.0,
        Stroke::new(1.0 / ppp, border.linear_multiply(0.6)),
    );

    // Row 2: Local Skills status + Reload button (text clipped cleanly before Reload button).
    let skill_row = Rect::from_min_size(
        Pos2::new(team_card.min.x, team_card.min.y + 38.0),
        Vec2::new(content_w, 42.0),
    );
    let reload_w = 116.0_f32.min((content_w * 0.34).max(96.0));
    let reload_skills_rect = snap_rect_to_pixels(
        Rect::from_center_size(
            Pos2::new(
                skill_row.max.x - reload_w * 0.5 - 12.0,
                skill_row.center().y,
            ),
            Vec2::new(reload_w, 26.0),
        ),
        ppp,
    );
    let skill_icon_rect = Rect::from_center_size(
        Pos2::new(skill_row.min.x + 20.0, skill_row.center().y),
        Vec2::splat(16.0),
    );
    paint_skill_icon(painter, skill_icon_rect, accent);
    let skill_text_clip = Rect::from_min_max(
        Pos2::new(skill_row.min.x + 34.0, skill_row.min.y),
        Pos2::new(
            (reload_skills_rect.min.x - 8.0).max(skill_row.min.x + 40.0),
            skill_row.max.y,
        ),
    );
    let skill_text_painter = painter.with_clip_rect(skill_text_clip);
    skill_text_painter.text(
        Pos2::new(skill_row.min.x + 36.0, skill_row.min.y + 14.0),
        egui::Align2::LEFT_CENTER,
        format!("Local Skills  ({} loaded)", ai_state.loaded_skills_count),
        FontId::proportional(12.5),
        fg,
    );
    skill_text_painter.text(
        Pos2::new(skill_row.min.x + 36.0, skill_row.min.y + 29.0),
        egui::Align2::LEFT_CENTER,
        "From ~/.agents/skills, ~/.gemini & workspace",
        FontId::proportional(10.5),
        muted,
    );

    let reload_hov = hover_pos.is_some_and(|p| reload_skills_rect.contains(p));
    painter.rect_filled(
        reload_skills_rect,
        CornerRadius::same(6),
        if reload_hov {
            hover_bg
        } else {
            palette.pill_bg
        },
    );
    painter.rect_stroke(
        reload_skills_rect,
        CornerRadius::same(6),
        Stroke::new(1.0 / ppp, border),
        StrokeKind::Inside,
    );
    let ref_icon_rect = Rect::from_center_size(
        Pos2::new(
            reload_skills_rect.min.x + 15.0,
            reload_skills_rect.center().y,
        ),
        Vec2::splat(13.0),
    );
    paint_refresh_icon(painter, ref_icon_rect, fg);
    painter.text(
        Pos2::new(
            reload_skills_rect.min.x + 26.0,
            reload_skills_rect.center().y,
        ),
        egui::Align2::LEFT_CENTER,
        "Reload Skills",
        FontId::proportional(11.5),
        fg,
    );
    if reload_hov {
        hovering_clickable = true;
    }
    if primary_click.is_some_and(|p| reload_skills_rect.contains(p)) {
        ai_action = Some(AiSettingsAction::ReloadLocalSkills);
    }

    y = team_card.max.y + 12.0;

    // 4. Compact AI Shortcuts card (responsive 2-column spacing, never collides with buttons).
    painter.text(
        Pos2::new(content_x, y + 4.0),
        egui::Align2::LEFT_CENTER,
        "AI KEYBOARD SHORTCUTS & QUICK LAUNCH",
        FontId::proportional(10.5),
        muted,
    );
    y += 16.0;

    let shortcut_card = snap_rect_to_pixels(
        Rect::from_min_size(Pos2::new(content_x, y), Vec2::new(content_w, 58.0)),
        ppp,
    );
    painter.rect_filled(shortcut_card, CornerRadius::same(8), sub_bg);
    painter.rect_stroke(
        shortcut_card,
        CornerRadius::same(8),
        Stroke::new(1.0 / ppp, border),
        StrokeKind::Inside,
    );

    let pairs = [
        ("Ctrl+K", "Code Assist"),
        ("Ctrl+Shift+A", "AI Team"),
        ("Ctrl+Shift+L", "Send Selection"),
        ("Tab / Alt+→", "Accept Ghost"),
    ];
    let col_w = ((content_w - 24.0) * 0.5).max(110.0);
    let key_col_w = (col_w * 0.44).clamp(72.0, 96.0);
    for (idx, (keys, label)) in pairs.into_iter().enumerate() {
        let col = (idx % 2) as f32;
        let row = (idx / 2) as f32;
        let sx = shortcut_card.min.x + 12.0 + col * col_w;
        let sy = shortcut_card.min.y + 17.0 + row * 24.0;
        let cell_clip = Rect::from_min_max(
            Pos2::new(sx, sy - 11.0),
            Pos2::new((sx + col_w - 6.0).min(shortcut_card.max.x - 8.0), sy + 11.0),
        );
        let cell_painter = painter.with_clip_rect(cell_clip);
        cell_painter.text(
            Pos2::new(sx, sy),
            egui::Align2::LEFT_CENTER,
            keys,
            FontId::monospace(10.5),
            palette.accent_fg,
        );
        cell_painter.text(
            Pos2::new(sx + key_col_w, sy),
            egui::Align2::LEFT_CENTER,
            label,
            FontId::proportional(11.0),
            palette.text_secondary,
        );
    }

    // 5. Quick Launch row: Open AI Team, Accounts & Safe Mode, Code Assist (Ctrl+K).
    let quick_y = shortcut_card.max.y + 10.0;
    let quick_gap = 8.0;
    let quick_w = ((content_w - quick_gap * 2.0) / 3.0).max(80.0);
    let quick_h = 30.0;
    type QuickIconFn = fn(&egui::Painter, Rect, Color32);
    let quick_buttons: [(&str, QuickIconFn, bool, AiSettingsAction); 3] = [
        (
            "Open AI Team",
            paint_ai_team_icon,
            false,
            AiSettingsAction::OpenAiTeam,
        ),
        (
            "Safe Mode",
            paint_shield_icon,
            false,
            AiSettingsAction::OpenAccountsSafety,
        ),
        (
            "Try Ctrl+K",
            paint_sparkle_icon,
            true,
            AiSettingsAction::OpenCodeAssist,
        ),
    ];

    for (idx, (label, icon_fn, accent_style, act)) in quick_buttons.into_iter().enumerate() {
        let bx = content_x + idx as f32 * (quick_w + quick_gap);
        let btn_rect = snap_rect_to_pixels(
            Rect::from_min_size(Pos2::new(bx, quick_y), Vec2::new(quick_w, quick_h)),
            ppp,
        );
        let hov = hover_pos.is_some_and(|p| btn_rect.contains(p));
        let fill = if accent_style {
            if hov {
                palette.pill_active_bg
            } else {
                palette.accent_soft
            }
        } else if hov {
            hover_bg
        } else {
            palette.pill_bg
        };
        let label_col = if accent_style { palette.accent_fg } else { fg };
        painter.rect_filled(btn_rect, CornerRadius::same(7), fill);
        painter.rect_stroke(
            btn_rect,
            CornerRadius::same(7),
            Stroke::new(
                1.0 / ppp,
                if accent_style {
                    with_alpha(accent, 0x60)
                } else {
                    border
                },
            ),
            StrokeKind::Inside,
        );
        let icon_rect = Rect::from_center_size(
            Pos2::new(btn_rect.min.x + 16.0, btn_rect.center().y),
            Vec2::splat(13.0),
        );
        icon_fn(painter, icon_rect, label_col);
        painter.text(
            Pos2::new(btn_rect.center().x + 7.0, btn_rect.center().y),
            egui::Align2::CENTER_CENTER,
            label,
            FontId::proportional(11.5),
            label_col,
        );
        if hov {
            hovering_clickable = true;
        }
        if primary_click.is_some_and(|p| btn_rect.contains(p)) {
            ai_action = Some(act);
        }
    }

    (ai_action, hovering_clickable)
}

fn paint_pill_switch(sctx: &SheetPaintCtx<'_>, center: Pos2, enabled: bool) -> bool {
    let sw_rect = snap_rect_to_pixels(
        Rect::from_center_size(center, Vec2::new(34.0, 18.0)),
        sctx.ppp,
    );
    let sw_hovered = sctx
        .hover_pos
        .is_some_and(|p| sw_rect.expand(4.0).contains(p));
    let sw_bg = if enabled {
        sctx.palette.accent
    } else {
        sctx.palette.border_strong
    };
    sctx.painter
        .rect_filled(sw_rect, CornerRadius::same(9), sw_bg);
    let knob_x = if enabled {
        sw_rect.max.x - 9.0
    } else {
        sw_rect.min.x + 9.0
    };
    sctx.painter
        .circle_filled(Pos2::new(knob_x, center.y), 6.8, Color32::WHITE);
    sw_hovered
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_panel_renders_and_closes_on_outside_click() {
        let ctx = egui::Context::default();
        let cfg = EditorConfig::default();
        let theme = Theme::macos_dark();
        let mut act = SettingsAction::None;
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            let painter = ctx.layer_painter(egui::LayerId::background());
            let vp = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0));
            let (a, _) =
                paint_settings_panel(&painter, vp, &cfg, &theme, None, Some(Pos2::new(4.0, 4.0)));
            act = a;
        });
        assert_eq!(act, SettingsAction::Close);
    }

    #[test]
    fn settings_two_tabs_render_and_dispatch_ai_actions_in_dark_and_light() {
        let cfg = EditorConfig::default();
        let ai_state = AiSettingsState {
            available_providers: vec![String::from("agy"), String::from("opencode")],
            loaded_skills_count: 12,
            ..AiSettingsState::from_editor_config(&cfg)
        };
        let vp = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0));
        // Card is 540x640 centered at (640, 400) -> min=(370, 80), max=(910, 720).
        let card_min = Pos2::new(370.0, 80.0);

        for theme in [Theme::macos_dark(), Theme::macos_light()] {
            let ctx = egui::Context::default();

            // 1. Clicking AI & Assist header tab switches to AiAssist.
            let mut switched_to_ai = None;
            let ai_tab_click = Pos2::new(640.0 + 45.0, card_min.y + 23.0);
            let out_editor = ctx.run(egui::RawInput::default(), |ctx| {
                let painter = ctx.layer_painter(egui::LayerId::background());
                let view = SettingsView {
                    editor_cfg: &cfg,
                    theme: &theme,
                    active_tab: SettingsTab::Editor,
                    ai_state: &ai_state,
                    hover_pos: Some(ai_tab_click),
                    primary_click: Some(ai_tab_click),
                };
                let (_, ai_act, _) = paint_settings_panel_tabbed(&painter, vp, &view);
                switched_to_ai = ai_act;
            });
            assert!(!out_editor.shapes.is_empty());
            assert_eq!(
                switched_to_ai,
                Some(AiSettingsAction::SelectTab(SettingsTab::AiAssist))
            );

            // 2. Rendering AI & Assist tab and clicking Reload Skills + Provider + Toggle + Quick Launch.
            let mut reload_act = None;
            let mut ghost_act = None;
            let mut provider_act = None;
            let mut open_team_act = None;
            let mut safe_mode_act = None;
            let mut assist_act = None;
            let out_ai = ctx.run(egui::RawInput::default(), |ctx| {
                let painter = ctx.layer_painter(egui::LayerId::background());
                let click_ai = |pos: Pos2| {
                    let view = SettingsView {
                        editor_cfg: &cfg,
                        theme: &theme,
                        active_tab: SettingsTab::AiAssist,
                        ai_state: &ai_state,
                        hover_pos: Some(pos),
                        primary_click: Some(pos),
                    };
                    paint_settings_panel_tabbed(&painter, vp, &view).1
                };
                ghost_act = click_ai(Pos2::new(card_min.x + 120.0, card_min.y + 88.0));
                provider_act = click_ai(Pos2::new(card_min.x + 165.0, card_min.y + 229.0));
                reload_act = click_ai(Pos2::new(card_min.x + 540.0 - 90.0, card_min.y + 361.0));
                open_team_act = click_ai(Pos2::new(card_min.x + 80.0, card_min.y + 493.0));
                safe_mode_act = click_ai(Pos2::new(card_min.x + 270.0, card_min.y + 493.0));
                assist_act = click_ai(Pos2::new(card_min.x + 455.0, card_min.y + 493.0));
            });
            assert!(!out_ai.shapes.is_empty());
            assert_eq!(ghost_act, Some(AiSettingsAction::ToggleInlineGhostText));
            assert_eq!(
                provider_act,
                Some(AiSettingsAction::SelectLocalCliProvider(Some(
                    String::from("agy")
                )))
            );
            assert_eq!(reload_act, Some(AiSettingsAction::ReloadLocalSkills));
            assert_eq!(open_team_act, Some(AiSettingsAction::OpenAiTeam));
            assert_eq!(safe_mode_act, Some(AiSettingsAction::OpenAccountsSafety));
            assert_eq!(assist_act, Some(AiSettingsAction::OpenCodeAssist));

            // 2b. Compact 800×600 viewport (`card_h = 580`): all 3 bottom quick-launch buttons
            //     stay completely above the footer bar (zero clipping).
            let compact_vp = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0));
            let compact_card_min = Pos2::new((800.0 - 540.0) * 0.5, (600.0 - 580.0) * 0.5);
            let mut compact_assist = None;
            let _ = ctx.run(egui::RawInput::default(), |ctx| {
                let painter = ctx.layer_painter(egui::LayerId::background());
                let click = Pos2::new(compact_card_min.x + 455.0, compact_card_min.y + 493.0);
                let view = SettingsView {
                    editor_cfg: &cfg,
                    theme: &theme,
                    active_tab: SettingsTab::AiAssist,
                    ai_state: &ai_state,
                    hover_pos: Some(click),
                    primary_click: Some(click),
                };
                compact_assist = paint_settings_panel_tabbed(&painter, compact_vp, &view).1;
            });
            assert_eq!(compact_assist, Some(AiSettingsAction::OpenCodeAssist));

            // 3. Narrow & short viewport clips body cleanly without panicking.
            let small_vp = Rect::from_min_size(Pos2::ZERO, Vec2::new(360.0, 420.0));
            let small_out = ctx.run(egui::RawInput::default(), |ctx| {
                let painter = ctx.layer_painter(egui::LayerId::background());
                let view = SettingsView {
                    editor_cfg: &cfg,
                    theme: &theme,
                    active_tab: SettingsTab::AiAssist,
                    ai_state: &ai_state,
                    hover_pos: None,
                    primary_click: None,
                };
                let _ = paint_settings_panel_tabbed(&painter, small_vp, &view);
            });
            assert!(!small_out.shapes.is_empty());
        }
    }

    #[test]
    fn settings_tab_toggle_and_from_editor_config_preserve_ai_prefs() {
        assert_eq!(SettingsTab::Editor.toggle(), SettingsTab::AiAssist);
        assert_eq!(SettingsTab::AiAssist.toggle(), SettingsTab::Editor);

        let cfg = EditorConfig {
            copilot_enabled: true,
            ai_inline_ghost_text: false,
            ai_local_cli_provider: Some(String::from("codex")),
            ai_selection_quick_chip: false,
            ai_team_auto_connect: false,
            ..EditorConfig::default()
        };
        let state = AiSettingsState::from_editor_config(&cfg);
        assert!(!state.inline_ghost_text);
        assert!(state.copilot_lsp);
        assert_eq!(state.local_cli_provider.as_deref(), Some("codex"));
        assert!(!state.selection_quick_chip);
        assert!(!state.ai_team_auto_connect);
    }
}
