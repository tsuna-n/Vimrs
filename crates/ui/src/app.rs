//! Top-level `eframe::App` driving [`vimrs::Editor`] with a macOS-inspired, low-RAM UI.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use vimrs::config::{Config, Theme};
use vimrs::core::{BufferId, Position};
use vimrs::modal::{KeyCode, KeyEvent, Mode};
use vimrs::syntax::Span;
use vimrs::web_assist::CompletionItem;
use vimrs::{Editor, UiPanelRequest, WindowId, WindowRect};

use crate::agents_panel::{AiTeamController, AiTeamOverlay};
use crate::autocomplete::paint_autocomplete_popup;
use crate::clipboard::SystemClipboard;
use crate::cmdline::paint_spotlight_cmdline;
use crate::copilot::{CopilotClient, CopilotStatus};
use crate::extensions::{ExtensionsAction, ExtensionsPanel};
use crate::grid::{
    buffer_pos_at_screen_cell, paint_inline_ghost_text, paint_window_with_spans,
    scroll_line_from_pointer_y, scrollbar_thumb_rect, snap_rect_to_pixels, snap_to_pixel,
    to_color32, GridMetrics, WindowLayout,
};
use crate::input::extract_key_events;
use crate::overlay::paint_help_overlay;
use crate::runcode::run_file_in_kitty;
use crate::settings::{paint_settings_panel, SettingsAction};
use crate::sidebar::{FileSidebar, SidebarAction, SIDEBAR_WIDTH};
use crate::statusline::{paint_statusline_interactive, StatusBarAction};
use crate::topbar::{paint_topbar, TabItem, TopBarAction, TopBarInput, TOPBAR_HEIGHT};
use crate::watcher::FileWatcher;

/// Default initial window width in logical pixels.
const DEFAULT_WINDOW_WIDTH: f32 = 1280.0;

/// Default initial window height in logical pixels.
const DEFAULT_WINDOW_HEIGHT: f32 = 800.0;

/// Minimum window dimensions in logical pixels.
const MIN_WINDOW_SIZE: [f32; 2] = [480.0, 320.0];

/// Slim macOS status bar height in logical pixels.
const STATUSBAR_HEIGHT: f32 = 26.0;

/// Outer resize border thickness in logical pixels for the borderless macOS-style window.
const RESIZE_EDGE_PX: f32 = 5.0;

/// Maximum per-font file size (2 MiB) to keep RAM usage low and skip huge emoji/CJK megafonts.
const MAX_FONT_BYTES: u64 = 2 * 1024 * 1024;

/// Candidate system monospace fonts (checked in order; gracefully skipped if absent).
const MONOSPACE_FONT_CANDIDATES: &[&str] = &[
    // Linux
    "/usr/share/fonts/TTF/JetBrainsMono-Regular.ttf",
    "/usr/share/fonts/truetype/jetbrains-mono/JetBrainsMono-Regular.ttf",
    "/usr/share/fonts/jetbrains-mono/JetBrainsMono-Regular.ttf",
    "/usr/share/fonts/TTF/FiraCode-Regular.ttf",
    "/usr/share/fonts/truetype/firacode/FiraCode-Regular.ttf",
    "/usr/share/fonts/TTF/DejaVuSansMono.ttf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
    "/usr/share/fonts/dejavu-sans-mono-fonts/DejaVuSansMono.ttf",
    "/usr/share/fonts/noto/NotoSansMono-Regular.ttf",
    "/usr/share/fonts/truetype/noto/NotoSansMono-Regular.ttf",
    "/usr/share/fonts/truetype/liberation/LiberationMono-Regular.ttf",
    "/usr/share/fonts/liberation-mono/LiberationMono-Regular.ttf",
    "/usr/share/fonts/truetype/ubuntu/UbuntuMono-R.ttf",
    // macOS
    "/System/Library/Fonts/SFNSMono.ttf",
    "/Library/Fonts/SF-Mono-Regular.otf",
    "/System/Library/Fonts/Supplemental/Courier New.ttf",
    // Windows
    r"C:\Windows\Fonts\CascadiaMono.ttf",
    r"C:\Windows\Fonts\consola.ttf",
];

/// Candidate compact proportional UI fonts for crisp macOS-style tabs, sidebar, and status bar.
const UI_SANS_FONT_CANDIDATES: &[&str] = &[
    // macOS
    "/System/Library/Fonts/SFNS.ttf",
    "/Library/Fonts/SF-Pro-Text-Regular.otf",
    // Linux
    "/usr/share/fonts/TTF/Inter-Regular.ttf",
    "/usr/share/fonts/inter/Inter-Regular.ttf",
    "/usr/share/fonts/cantarell/Cantarell-Regular.otf",
    "/usr/share/fonts/noto/NotoSans-Regular.ttf",
    "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
    "/usr/share/fonts/TTF/DejaVuSans.ttf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
    // Windows
    r"C:\Windows\Fonts\segoeui.ttf",
];

/// Candidate Thai script fallback fonts so Thai combining vowels/tone marks render crisply.
const THAI_FONT_CANDIDATES: &[&str] = &[
    "/usr/share/fonts/noto/NotoSansThai-Regular.ttf",
    "/usr/share/fonts/truetype/noto/NotoSansThai-Regular.ttf",
    "/usr/share/fonts/google-noto/NotoSansThai-Regular.ttf",
    "/usr/share/fonts/truetype/tlwg/TlwgMono.ttf",
    "/usr/share/fonts/tlwg/TlwgMono.ttf",
    "/usr/share/fonts/truetype/tlwg/Loma.ttf",
    "/usr/share/fonts/truetype/tlwg/Garuda.ttf",
    "/usr/share/fonts/gnu-free/FreeSerif.otf",
    r"C:\Windows\Fonts\LeelawUI.ttf",
    r"C:\Windows\Fonts\tahoma.ttf",
];

/// Relative paths checked under `~/.local/share/fonts` (or `$XDG_DATA_HOME/fonts`) for Thai fonts.
const USER_THAI_FONT_REL_PATHS: &[&str] = &[
    "IBMPlexSansThai/IBMPlexSansThai-Regular.ttf",
    "IBMPlexSansThai-Regular.ttf",
    "NotoSansThai/NotoSansThai-Regular.ttf",
    "NotoSansThai-Regular.ttf",
    "Sarabun/Sarabun-Regular.ttf",
    "Sarabun-Regular.ttf",
];

/// Candidate compact symbol fallback fonts (skipping multi-megabyte bitmap emoji blobs).
const UNICODE_FALLBACK_CANDIDATES: &[&str] = &[
    "/usr/share/fonts/noto/NotoSansSymbols2-Regular.ttf",
    "/usr/share/fonts/truetype/noto/NotoSansSymbols2-Regular.ttf",
    "/usr/share/fonts/TTF/DejaVuSans.ttf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
    r"C:\Windows\Fonts\seguisym.ttf",
];

/// Computed vertical bands for the classic 3-band layout (kept public for compatibility/tests).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ChromeLayout {
    /// Bounding rectangle for the split window canvas.
    pub splits_rect: egui::Rect,
    /// Bounding rectangle for the statusline.
    pub statusline_rect: egui::Rect,
    /// Bounding rectangle for the bottom command line / message area.
    pub cmdline_rect: egui::Rect,
}

impl ChromeLayout {
    /// Splits `total_rect` vertically into the splits canvas, statusline, and command line.
    #[must_use]
    pub fn compute(total_rect: egui::Rect, bar_height: f32, pixels_per_point: f32) -> Self {
        let clamped_bar = snap_to_pixel(bar_height.max(0.0), pixels_per_point)
            .min(total_rect.height().max(0.0) * 0.5);

        let cmdline_top = snap_to_pixel(
            (total_rect.max.y - clamped_bar).max(total_rect.min.y),
            pixels_per_point,
        );
        let status_top = snap_to_pixel(
            (cmdline_top - clamped_bar).max(total_rect.min.y),
            pixels_per_point,
        );

        let splits_rect = egui::Rect::from_min_max(
            total_rect.min,
            egui::Pos2::new(total_rect.max.x, status_top),
        );
        let statusline_rect = egui::Rect::from_min_max(
            egui::Pos2::new(total_rect.min.x, status_top),
            egui::Pos2::new(total_rect.max.x, cmdline_top),
        );
        let cmdline_rect = egui::Rect::from_min_max(
            egui::Pos2::new(total_rect.min.x, cmdline_top),
            total_rect.max,
        );

        Self {
            splits_rect,
            statusline_rect,
            cmdline_rect,
        }
    }
}

/// Computed macOS-style layout bands: unified topbar, optional sidebar, split canvas, and slim footer.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MacChromeLayout {
    /// Top unified macOS titlebar, tabs, and toolbar strip.
    pub topbar_rect: egui::Rect,
    /// Optional left file-explorer sidebar rectangle (`None` when collapsed).
    pub sidebar_rect: Option<egui::Rect>,
    /// Main editor split-pane canvas rectangle.
    pub splits_rect: egui::Rect,
    /// Bottom slim macOS status bar rectangle.
    pub statusline_rect: egui::Rect,
}

impl MacChromeLayout {
    /// Partitions `total_rect` into unified topbar, optional sidebar, splits canvas, and status bar.
    #[must_use]
    pub fn compute(total_rect: egui::Rect, sidebar_open: bool, pixels_per_point: f32) -> Self {
        let top_h = snap_to_pixel(TOPBAR_HEIGHT, pixels_per_point)
            .min(total_rect.height().max(0.0) * 0.4);
        let status_h = snap_to_pixel(STATUSBAR_HEIGHT, pixels_per_point)
            .min((total_rect.height() - top_h).max(0.0) * 0.4);

        let content_top = snap_to_pixel(total_rect.min.y + top_h, pixels_per_point);
        let status_top = snap_to_pixel(
            (total_rect.max.y - status_h).max(content_top),
            pixels_per_point,
        );

        let topbar_rect = egui::Rect::from_min_max(
            total_rect.min,
            egui::Pos2::new(total_rect.max.x, content_top),
        );
        let statusline_rect = egui::Rect::from_min_max(
            egui::Pos2::new(total_rect.min.x, status_top),
            total_rect.max,
        );

        let (sidebar_rect, splits_min_x) = if sidebar_open && total_rect.width() > 380.0 {
            let sb_w = snap_to_pixel(
                SIDEBAR_WIDTH.min(total_rect.width() * 0.35),
                pixels_per_point,
            );
            let sb_max_x = snap_to_pixel(total_rect.min.x + sb_w, pixels_per_point);
            let sb = egui::Rect::from_min_max(
                egui::Pos2::new(total_rect.min.x, content_top),
                egui::Pos2::new(sb_max_x, status_top),
            );
            (Some(sb), sb_max_x)
        } else {
            (None, total_rect.min.x)
        };

        let splits_rect = egui::Rect::from_min_max(
            egui::Pos2::new(splits_min_x, content_top),
            egui::Pos2::new(total_rect.max.x, status_top),
        );

        Self {
            topbar_rect,
            sidebar_rect,
            splits_rect,
            statusline_rect,
        }
    }
}

/// Converts an `egui::MouseWheelUnit` vertical delta into signed scroll lines
/// (positive scrolls down, negative scrolls up).
#[must_use]
pub fn wheel_delta_to_lines(
    unit: egui::MouseWheelUnit,
    delta_y: f32,
    cell_height: f32,
    viewport_lines: usize,
) -> isize {
    if !delta_y.is_finite() || delta_y == 0.0 {
        return 0;
    }
    let raw = match unit {
        egui::MouseWheelUnit::Line => -delta_y * 3.0,
        egui::MouseWheelUnit::Point => -delta_y / cell_height.max(1.0),
        egui::MouseWheelUnit::Page => -delta_y * (viewport_lines.max(1) as f32),
    };
    #[allow(clippy::cast_possible_truncation)]
    let rounded = raw.round() as isize;
    if rounded == 0 {
        if raw > 0.0 {
            1
        } else {
            -1
        }
    } else {
        rounded
    }
}

/// Synthesizes Vim key events for clipboard events intercepted by `egui-winit` on Linux/Windows.
#[must_use]
pub fn synthesize_clipboard_events(
    events: &[egui::Event],
    modifiers: egui::Modifiers,
    mode: Mode,
) -> Vec<KeyEvent> {
    let mut out = Vec::new();
    let is_non_mac_ctrl = modifiers.ctrl && !modifiers.mac_cmd;

    for ev in events {
        match ev {
            egui::Event::Paste(text) => {
                if is_non_mac_ctrl && !matches!(mode, Mode::Insert | Mode::CommandLine(_)) {
                    out.push(KeyEvent::ctrl('v'));
                } else if matches!(mode, Mode::Insert | Mode::CommandLine(_)) {
                    for ch in text.chars() {
                        if ch == '\n' {
                            if matches!(mode, Mode::Insert) {
                                out.push(KeyEvent::enter());
                            }
                        } else if !ch.is_control() {
                            out.push(KeyEvent::char(ch));
                        }
                    }
                }
            }
            egui::Event::Copy if is_non_mac_ctrl => {
                out.push(KeyEvent::ctrl('c'));
            }
            egui::Event::Cut if is_non_mac_ctrl => {
                out.push(KeyEvent::ctrl('x'));
            }
            _ => {}
        }
    }

    out
}

/// Validates that `bytes` starts with a supported TrueType / OpenType SFNT header
/// (`0x00010000`, `OTTO`, or `true`) so malformed files or TTC collections never crash font loading.
#[must_use]
pub fn is_valid_sfnt_font(bytes: &[u8]) -> bool {
    if bytes.len() < 12 {
        return false;
    }
    matches!(&bytes[..4], [0x00, 0x01, 0x00, 0x00] | b"OTTO" | b"true")
}

/// Installs compact system monospace, proportional UI, and Thai/Unicode fallback fonts into `ctx`
/// while pruning redundant built-in font blobs to keep RAM usage minimal.
pub fn configure_fonts(ctx: &egui::Context, preferred_family: &str) {
    let mut fonts = egui::FontDefinitions::default();
    let mut loaded_mono = false;
    let mut loaded_sans = false;

    // 1. Compact system monospace font for the editor grid.
    if let Some(mono_bytes) = load_preferred_monospace(preferred_family) {
        let name = String::from("vimrs-system-mono");
        fonts.font_data.insert(
            name.clone(),
            Arc::new(egui::FontData::from_owned(mono_bytes)),
        );
        if let Some(family) = fonts.families.get_mut(&egui::FontFamily::Monospace) {
            family.insert(0, name);
        }
        loaded_mono = true;
    }

    // 2. Compact system proportional UI font for crisp macOS tabs, sidebar, and labels.
    if let Some(sans_bytes) = load_first_valid_font(UI_SANS_FONT_CANDIDATES) {
        let name = String::from("vimrs-ui-sans");
        fonts.font_data.insert(
            name.clone(),
            Arc::new(egui::FontData::from_owned(sans_bytes)),
        );
        if let Some(family) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
            family.insert(0, name);
        }
        loaded_sans = true;
    }

    // 3. Compact Thai fallback font for combining vowels and tone marks.
    if let Some(thai_bytes) = load_thai_fallback_font() {
        let name = String::from("vimrs-thai-fallback");
        fonts.font_data.insert(
            name.clone(),
            Arc::new(egui::FontData::from_owned(thai_bytes)),
        );
        if let Some(family) = fonts.families.get_mut(&egui::FontFamily::Monospace) {
            family.push(name.clone());
        }
        if let Some(family) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
            family.push(name);
        }
    }

    // 4. Compact symbol fallback (only if not already covered by DejaVuSans UI font).
    if !loaded_sans {
        if let Some(unicode_bytes) = load_first_valid_font(UNICODE_FALLBACK_CANDIDATES) {
            let name = String::from("vimrs-unicode-fallback");
            fonts.font_data.insert(
                name.clone(),
                Arc::new(egui::FontData::from_owned(unicode_bytes)),
            );
            if let Some(family) = fonts.families.get_mut(&egui::FontFamily::Monospace) {
                family.push(name.clone());
            }
            if let Some(family) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
                family.push(name);
            }
        }
    }

    // 5. Low-RAM pruning: remove redundant bundled font blobs once replaced by system fonts.
    if loaded_mono {
        prune_font(&mut fonts, "Hack");
    }
    if loaded_sans {
        prune_font(&mut fonts, "Ubuntu-Light");
    }

    ctx.set_fonts(fonts);
}

fn prune_font(fonts: &mut egui::FontDefinitions, font_name: &str) {
    fonts.font_data.remove(font_name);
    for list in fonts.families.values_mut() {
        list.retain(|entry| entry != font_name);
    }
}

fn load_preferred_monospace(preferred_family: &str) -> Option<Vec<u8>> {
    let trimmed = preferred_family.trim();
    if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("monospace") {
        let needle: String = trimmed
            .chars()
            .filter(|c| !c.is_whitespace() && *c != '-' && *c != '_')
            .flat_map(char::to_lowercase)
            .collect();
        if !needle.is_empty() {
            for &path in MONOSPACE_FONT_CANDIDATES {
                let hay: String = path
                    .chars()
                    .filter(|c| !c.is_whitespace() && *c != '-' && *c != '_')
                    .flat_map(char::to_lowercase)
                    .collect();
                if hay.contains(&needle) {
                    if let Some(bytes) = read_valid_font(path) {
                        return Some(bytes);
                    }
                }
            }
        }
    }
    load_first_valid_font(MONOSPACE_FONT_CANDIDATES)
}

fn load_thai_fallback_font() -> Option<Vec<u8>> {
    if let Some(user_fonts_dir) = user_fonts_directory() {
        for rel in USER_THAI_FONT_REL_PATHS {
            let full = user_fonts_dir.join(rel);
            if let Some(path_str) = full.to_str() {
                if let Some(bytes) = read_valid_font(path_str) {
                    return Some(bytes);
                }
            }
        }
    }
    load_first_valid_font(THAI_FONT_CANDIDATES)
}

fn user_fonts_directory() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME") {
        if !xdg.is_empty() {
            return Some(PathBuf::from(xdg).join("fonts"));
        }
    }
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(|h| PathBuf::from(h).join(".local").join("share").join("fonts"))
}

fn load_first_valid_font(candidates: &[&str]) -> Option<Vec<u8>> {
    candidates.iter().find_map(|&path| read_valid_font(path))
}

fn read_valid_font(path: &str) -> Option<Vec<u8>> {
    let meta = std::fs::metadata(path).ok()?;
    if meta.len() > MAX_FONT_BYTES {
        tracing::debug!(font_path = path, bytes = meta.len(), "skipping oversized font to save RAM");
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    if is_valid_sfnt_font(&bytes) {
        tracing::debug!(font_path = path, bytes = bytes.len(), "loaded compact system font");
        Some(bytes)
    } else {
        None
    }
}

fn to_egui_rect(wr: WindowRect) -> egui::Rect {
    egui::Rect::from_min_size(
        egui::Pos2::new(wr.x, wr.y),
        egui::Vec2::new(wr.width.max(0.0), wr.height.max(0.0)),
    )
}

/// Cache entry preventing redundant tree-sitter highlight queries on idle/hover frames.
#[derive(Clone, Debug)]
struct CachedHighlights {
    buffer_id: BufferId,
    version: u64,
    scroll_line: usize,
    visible_rows: usize,
    spans: Vec<Span>,
}

/// High-level GUI shortcut intercepted before forwarding remaining keys to Vim modal engine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GuiShortcut {
    Save,
    ToggleHelp,
    ToggleSidebar,
    ToggleTheme,
    ToggleExtensions,
    ToggleSettings,
    ToggleVimMode,
    OpenCommandPalette,
    OpenSearch,
    ToggleComment,
    NewBuffer,
    CloseBuffer,
    ZoomIn,
    ZoomOut,
    ZoomReset,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ActiveModal {
    #[default]
    None,
    Help,
    Extensions,
    Settings,
}

fn extract_gui_shortcuts(
    events: &[egui::Event],
    vim_mode: bool,
) -> (Vec<GuiShortcut>, Vec<egui::Event>) {
    let mut shortcuts = Vec::new();
    let mut passthrough = Vec::with_capacity(events.len());
    let mut suppress_text_this_frame = false;

    for ev in events {
        if let egui::Event::Key {
            key,
            pressed: true,
            modifiers,
            ..
        } = ev
        {
            let primary_mod = modifiers.ctrl || modifiers.mac_cmd;
            let shortcut = match *key {
                egui::Key::F1 => Some(GuiShortcut::ToggleHelp),
                egui::Key::F2 => Some(GuiShortcut::ToggleSidebar),
                egui::Key::S if primary_mod && !modifiers.alt && !modifiers.shift => {
                    Some(GuiShortcut::Save)
                }
                egui::Key::F if !vim_mode && primary_mod && !modifiers.alt && !modifiers.shift => {
                    Some(GuiShortcut::OpenSearch)
                }
                egui::Key::Slash if primary_mod && !modifiers.alt => {
                    Some(GuiShortcut::ToggleComment)
                }
                egui::Key::P if primary_mod && modifiers.shift && !modifiers.alt => {
                    Some(GuiShortcut::OpenCommandPalette)
                }
                egui::Key::V if primary_mod && modifiers.shift && !modifiers.alt => {
                    Some(GuiShortcut::ToggleVimMode)
                }
                egui::Key::Comma if primary_mod && !modifiers.alt && !modifiers.shift => {
                    Some(GuiShortcut::ToggleSettings)
                }
                egui::Key::X if primary_mod && modifiers.shift && !modifiers.alt => {
                    Some(GuiShortcut::ToggleExtensions)
                }
                egui::Key::E if primary_mod && modifiers.shift && !modifiers.alt => {
                    Some(GuiShortcut::ToggleSidebar)
                }
                egui::Key::T if primary_mod && modifiers.shift && !modifiers.alt => {
                    Some(GuiShortcut::ToggleTheme)
                }
                egui::Key::N if primary_mod && modifiers.shift && !modifiers.alt => {
                    Some(GuiShortcut::NewBuffer)
                }
                egui::Key::W if primary_mod && modifiers.shift && !modifiers.alt => {
                    Some(GuiShortcut::CloseBuffer)
                }
                egui::Key::Plus | egui::Key::Equals if primary_mod && !modifiers.alt => {
                    Some(GuiShortcut::ZoomIn)
                }
                egui::Key::Minus if primary_mod && !modifiers.alt => Some(GuiShortcut::ZoomOut),
                egui::Key::Num0 if primary_mod && !modifiers.alt => Some(GuiShortcut::ZoomReset),
                _ => None,
            };

            if let Some(sc) = shortcut {
                shortcuts.push(sc);
                suppress_text_this_frame = true;
                continue;
            }
        }
        if suppress_text_this_frame && matches!(ev, egui::Event::Text(_)) {
            continue;
        }
        passthrough.push(ev.clone());
    }

    (shortcuts, passthrough)
}

fn resize_direction_at_edge(rect: egui::Rect, pos: egui::Pos2) -> Option<egui::ResizeDirection> {
    let left = pos.x <= rect.min.x + RESIZE_EDGE_PX;
    let right = pos.x >= rect.max.x - RESIZE_EDGE_PX;
    let top = pos.y <= rect.min.y + RESIZE_EDGE_PX;
    let bottom = pos.y >= rect.max.y - RESIZE_EDGE_PX;

    match (left, right, top, bottom) {
        (true, _, true, _) => Some(egui::ResizeDirection::NorthWest),
        (_, true, true, _) => Some(egui::ResizeDirection::NorthEast),
        (true, _, _, true) => Some(egui::ResizeDirection::SouthWest),
        (_, true, _, true) => Some(egui::ResizeDirection::SouthEast),
        (true, _, _, _) => Some(egui::ResizeDirection::West),
        (_, true, _, _) => Some(egui::ResizeDirection::East),
        (_, _, true, _) => Some(egui::ResizeDirection::North),
        (_, _, _, true) => Some(egui::ResizeDirection::South),
        _ => None,
    }
}

fn resize_cursor_icon(dir: egui::ResizeDirection) -> egui::CursorIcon {
    match dir {
        egui::ResizeDirection::North | egui::ResizeDirection::South => {
            egui::CursorIcon::ResizeVertical
        }
        egui::ResizeDirection::East | egui::ResizeDirection::West => {
            egui::CursorIcon::ResizeHorizontal
        }
        egui::ResizeDirection::NorthWest | egui::ResizeDirection::SouthEast => {
            egui::CursorIcon::ResizeNwSe
        }
        egui::ResizeDirection::NorthEast | egui::ResizeDirection::SouthWest => {
            egui::CursorIcon::ResizeNeSw
        }
    }
}

fn paint_tooltip_pill(
    painter: &egui::Painter,
    viewport: egui::Rect,
    anchor: egui::Pos2,
    text: &str,
    theme: &Theme,
) {
    let ppp = painter.pixels_per_point().max(1.0);
    let is_light = theme.is_light();
    let bg = if is_light {
        egui::Color32::from_rgb(0xFC, 0xFC, 0xFE)
    } else {
        egui::Color32::from_rgb(0x2E, 0x2F, 0x38)
    };
    let fg = to_color32(theme.ui.foreground);
    let border = to_color32(theme.ui.split_border);

    let galley = painter.layout_no_wrap(text.to_owned(), egui::FontId::proportional(11.5), fg);
    let w = galley.size().x + 14.0;
    let h = galley.size().y + 8.0;
    let x = (anchor.x - w * 0.5).clamp(viewport.min.x + 8.0, (viewport.max.x - w - 8.0).max(8.0));
    let y = (anchor.y + 18.0).min((viewport.max.y - h - 8.0).max(8.0));
    let rect = snap_rect_to_pixels(
        egui::Rect::from_min_size(egui::Pos2::new(x, y), egui::Vec2::new(w, h)),
        ppp,
    );

    painter.rect_filled(
        rect.expand(2.0).translate(egui::Vec2::new(0.0, 2.0)),
        egui::CornerRadius::same(7),
        egui::Color32::from_rgba_unmultiplied(0, 0, 0, 28),
    );
    painter.rect_filled(rect, egui::CornerRadius::same(6), bg);
    painter.rect_stroke(
        rect,
        egui::CornerRadius::same(6),
        egui::Stroke::new(1.0 / ppp, border),
        egui::StrokeKind::Inside,
    );
    painter.galley(
        egui::Pos2::new(rect.min.x + 7.0, rect.center().y - galley.size().y * 0.5),
        galley,
        fg,
    );
}

/// Native desktop GUI application state wrapping the headless [`Editor`].
pub struct VimrsApp {
    editor: Editor,
    watcher: Option<FileWatcher>,
    watched_paths: Vec<PathBuf>,
    last_title: String,
    sidebar: FileSidebar,
    sidebar_open: bool,
    active_modal: ActiveModal,
    extensions: ExtensionsPanel,
    copilot: CopilotClient,
    ai_team: AiTeamController,
    completions: Vec<CompletionItem>,
    completion_idx: usize,
    completion_dismissed: Option<(BufferId, u64, Position)>,
    is_maximized: bool,
    dragging_scrollbar: Option<WindowId>,
    dragging_selection: Option<(WindowId, Position)>,
    metrics_cache: Option<(u32, u32, GridMetrics)>,
    highlight_cache: HashMap<WindowId, CachedHighlights>,
}

impl VimrsApp {
    /// Creates a new [`VimrsApp`] wrapping an already-initialized [`Editor`].
    #[must_use]
    pub fn new(editor: Editor) -> Self {
        let workspace_root = editor
            .buffers()
            .iter()
            .find_map(|b| b.path().and_then(|p| p.parent()).map(PathBuf::from))
            .filter(|p| !p.as_os_str().is_empty())
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."));

        Self {
            editor,
            watcher: None,
            watched_paths: Vec::new(),
            last_title: String::new(),
            sidebar: FileSidebar::new(workspace_root.clone()),
            sidebar_open: true,
            active_modal: ActiveModal::None,
            extensions: ExtensionsPanel::new(),
            copilot: CopilotClient::new(),
            ai_team: AiTeamController::new(workspace_root),
            completions: Vec::new(),
            completion_idx: 0,
            completion_dismissed: None,
            is_maximized: false,
            dragging_scrollbar: None,
            dragging_selection: None,
            metrics_cache: None,
            highlight_cache: HashMap::new(),
        }
    }

    /// Attaches a [`FileWatcher`] to detect external modifications on open buffers.
    #[must_use]
    pub fn with_watcher(mut self, watcher: FileWatcher) -> Self {
        self.watcher = Some(watcher);
        self
    }

    /// Launches the native `eframe` desktop window and optionally opens initial `files`.
    ///
    /// # Errors
    ///
    /// Returns an error if window creation or event-loop startup fails.
    pub fn run(files: Vec<PathBuf>) -> Result<()> {
        let mut config = Config::load_default();
        let has_user_config = Config::default_path().is_some_and(|p| p.exists());
        if has_user_config {
            config.theme = config.resolved_theme();
        } else {
            // Default GUI look: beginner-friendly macOS Dark coding editor out of the box.
            config.theme = Theme::macos_dark();
            config.editor.theme = String::from("macos-dark");
            config.editor.vim_mode = false;
            config.editor.auto_pairs = true;
            config.editor.auto_tag = true;
            config.editor.copilot_enabled = true;
            config.editor.ignorecase = true;
            config.editor.smartcase = true;
        }

        let preferred_font = config.editor.font_family.clone();
        let mut editor = Editor::new(config).with_clipboard(Box::new(SystemClipboard::new()));

        for path in &files {
            if let Err(err) = editor.open_file(path) {
                tracing::warn!(
                    path = %path.display(),
                    error = %err,
                    "failed to open initial CLI file"
                );
            }
        }

        if let Ok(keys) = std::env::var("VIMRS_STARTUP_KEYS") {
            if !keys.is_empty() {
                if let Err(err) = editor.handle_keys(&keys) {
                    tracing::warn!(error = %err, "failed to execute VIMRS_STARTUP_KEYS");
                }
            }
        }

        // Low-RAM framebuffer configuration: disable unused depth/stencil/MSAA GPU buffers and
        // persistence overhead so RSS stays lean.
        let native_options = eframe::NativeOptions {
            viewport: egui::ViewportBuilder::default()
                .with_title("Vimrs")
                .with_decorations(false)
                .with_inner_size([DEFAULT_WINDOW_WIDTH, DEFAULT_WINDOW_HEIGHT])
                .with_min_inner_size(MIN_WINDOW_SIZE),
            depth_buffer: 0,
            stencil_buffer: 0,
            multisampling: 0,
            persist_window: false,
            ..Default::default()
        };

        eframe::run_native(
            "Vimrs",
            native_options,
            Box::new(move |cc| {
                configure_fonts(&cc.egui_ctx, &preferred_font);
                let wake_ctx = cc.egui_ctx.clone();
                let watcher = match FileWatcher::with_wake(move || wake_ctx.request_repaint()) {
                    Ok(w) => Some(w),
                    Err(err) => {
                        tracing::warn!(
                            error = %err,
                            "filesystem watcher unavailable; continuing without auto-reload"
                        );
                        None
                    }
                };

                let mut app = Self::new(editor);
                if let Some(w) = watcher {
                    app = app.with_watcher(w);
                }
                app.sync_watched_buffers();
                Ok(Box::new(app))
            }),
        )
        .map_err(|err| anyhow::anyhow!("eframe native window failed: {err}"))
    }

    /// Returns a shared reference to the underlying headless [`Editor`].
    #[must_use]
    pub const fn editor(&self) -> &Editor {
        &self.editor
    }

    fn cached_metrics(&mut self, ctx: &egui::Context, font_size: f32, ppp: f32) -> GridMetrics {
        let key = (font_size.to_bits(), ppp.to_bits());
        if let Some((f, p, m)) = self.metrics_cache {
            if (f, p) == key {
                return m;
            }
        }
        let m = GridMetrics::measure(ctx, font_size);
        self.metrics_cache = Some((key.0, key.1, m));
        m
    }

    fn spans_for_window(&mut self, win_id: WindowId, visible_rows: usize) -> Vec<Span> {
        let meta = self.editor.windows().iter().find(|w| w.id == win_id).and_then(|w| {
            let buf = self.editor.buffer(w.buffer_id)?;
            Some((w.buffer_id, buf.version(), w.scroll_line))
        });
        let Some((buffer_id, version, scroll_line)) = meta else {
            return Vec::new();
        };

        if let Some(cached) = self.highlight_cache.get(&win_id) {
            if cached.buffer_id == buffer_id
                && cached.version == version
                && cached.scroll_line == scroll_line
                && cached.visible_rows == visible_rows
            {
                return cached.spans.clone();
            }
        }

        let spans = self.editor.highlights_for_window(win_id);
        self.highlight_cache.insert(
            win_id,
            CachedHighlights {
                buffer_id,
                version,
                scroll_line,
                visible_rows,
                spans: spans.clone(),
            },
        );
        spans
    }

    fn toggle_theme(&mut self) {
        let next = if self.editor.theme().is_light() {
            Theme::macos_dark()
        } else {
            Theme::macos_light()
        };
        self.editor.set_theme(next);
    }

    fn toggle_sidebar(&mut self) {
        self.sidebar_open = !self.sidebar_open;
        if !self.sidebar_open {
            self.sidebar.clear_cache();
        }
    }

    fn set_modal(&mut self, next: ActiveModal, ctx: &egui::Context) {
        if self.active_modal == ActiveModal::Extensions && next != ActiveModal::Extensions {
            self.extensions.on_close();
        }
        self.active_modal = next;
        if next == ActiveModal::Extensions {
            self.extensions.on_open(ctx);
        }
    }

    fn toggle_modal(&mut self, target: ActiveModal, ctx: &egui::Context) {
        if self.active_modal == target {
            self.set_modal(ActiveModal::None, ctx);
        } else {
            self.set_modal(target, ctx);
        }
    }

    fn apply_extensions_action(&mut self, act: ExtensionsAction, ctx: &egui::Context) {
        match act {
            ExtensionsAction::None => {}
            ExtensionsAction::Close => self.set_modal(ActiveModal::None, ctx),
            ExtensionsAction::ApplyTheme(theme) => {
                let name = theme.name.clone();
                self.editor.set_theme(theme);
                self.editor.notify_info(format!("Theme: {name}"));
            }
            ExtensionsAction::NotifyInfo(msg) => self.editor.notify_info(msg),
            ExtensionsAction::NotifyError(msg) => self.editor.notify_error(msg),
        }
    }

    fn apply_settings_action(&mut self, act: SettingsAction, ctx: &egui::Context) {
        match act {
            SettingsAction::None => {}
            SettingsAction::Close => self.set_modal(ActiveModal::None, ctx),
            SettingsAction::SelectTheme(name) => {
                if let Some(theme) = Theme::by_name(&name) {
                    self.editor.set_theme(theme);
                }
            }
            SettingsAction::OpenExtensions => self.set_modal(ActiveModal::Extensions, ctx),
            SettingsAction::ToggleVimMode => self.editor.toggle_vim_mode(),
            SettingsAction::ToggleAutoPairs => self.editor.toggle_auto_pairs(),
            SettingsAction::ToggleAutoTag => self.editor.toggle_auto_tag(),
            SettingsAction::ToggleCopilot => self.editor.toggle_copilot(),
            SettingsAction::ToggleNumber => self.editor.toggle_line_numbers(),
            SettingsAction::ToggleRelativeNumber => self.editor.toggle_relative_numbers(),
            SettingsAction::ToggleWrap => self.editor.toggle_wrap(),
            SettingsAction::ToggleExpandTab => self.editor.toggle_expandtab(),
            SettingsAction::ToggleCursorLine => self.editor.toggle_cursorline(),
            SettingsAction::ToggleIgnoreCase => self.editor.toggle_ignorecase(),
            SettingsAction::ToggleSmartCase => self.editor.toggle_smartcase(),
            SettingsAction::ToggleThaiLangmap => self.editor.toggle_thai_langmap(),
            SettingsAction::ToggleHujkNav => self.editor.toggle_hujk_navigation(),
            SettingsAction::SetTabStop(ts) => self.editor.set_tabstop(ts),
            SettingsAction::SetScrollOff(so) => self.editor.set_scrolloff(so),
            SettingsAction::SetFontSize(fs) => self.editor.set_font_size(fs),
            SettingsAction::EditConfigFile => {
                self.set_modal(ActiveModal::None, ctx);
                self.editor.open_config_file();
            }
            SettingsAction::ReloadConfig => {
                let _ = self.editor.reload_config();
            }
            SettingsAction::SaveConfig => {
                let _ = self.editor.save_config();
            }
        }
    }

    fn save_or_prompt(&mut self) {
        if self.editor.active_buffer().path().is_some() {
            let _ = self.editor.save_active_buffer();
        } else {
            self.editor.open_save_as_prompt();
        }
    }

    fn apply_gui_shortcut(&mut self, shortcut: GuiShortcut, ctx: &egui::Context) {
        match shortcut {
            GuiShortcut::Save => self.save_or_prompt(),
            GuiShortcut::ToggleHelp => self.toggle_modal(ActiveModal::Help, ctx),
            GuiShortcut::ToggleExtensions => self.toggle_modal(ActiveModal::Extensions, ctx),
            GuiShortcut::ToggleSettings => self.toggle_modal(ActiveModal::Settings, ctx),
            GuiShortcut::ToggleVimMode => self.editor.toggle_vim_mode(),
            GuiShortcut::OpenCommandPalette => self.editor.open_command_prompt(),
            GuiShortcut::OpenSearch => self.editor.open_search_prompt(),
            GuiShortcut::ToggleComment => self.editor.toggle_line_comment(),
            GuiShortcut::ToggleSidebar => {
                self.toggle_sidebar();
            }
            GuiShortcut::ToggleTheme => {
                self.toggle_theme();
            }
            GuiShortcut::NewBuffer => {
                let _ = self.editor.new_scratch_buffer();
            }
            GuiShortcut::CloseBuffer => {
                let active_buf = self.editor.active_window().buffer_id;
                let _ = self.editor.close_buffer(active_buf, false);
            }
            GuiShortcut::ZoomIn => {
                let next = self.editor.config().editor.font_size + 1.0;
                self.editor.set_font_size(next);
            }
            GuiShortcut::ZoomOut => {
                let next = self.editor.config().editor.font_size - 1.0;
                self.editor.set_font_size(next);
            }
            GuiShortcut::ZoomReset => {
                self.editor.set_font_size(14.0);
            }
        }
    }

    fn sync_watched_buffers(&mut self) {
        let Some(watcher) = self.watcher.as_mut() else {
            return;
        };
        let buffer_paths: Vec<PathBuf> = self
            .editor
            .buffers()
            .iter()
            .filter_map(|buf| buf.path().map(PathBuf::from))
            .collect();

        for path in buffer_paths {
            if !self.watched_paths.contains(&path) {
                if let Err(err) = watcher.watch(&path) {
                    tracing::warn!(
                        path = %path.display(),
                        error = %err,
                        "failed to watch buffer path"
                    );
                } else {
                    self.watched_paths.push(path);
                }
            }
        }
    }

    fn poll_file_watcher(&mut self) {
        self.sync_watched_buffers();
        let changed_paths = match self.watcher.as_mut() {
            Some(watcher) => watcher.drain_changed_paths(),
            None => return,
        };
        for path in changed_paths {
            if let Err(err) = self.editor.reload_file_if_clean(&path) {
                tracing::warn!(
                    path = %path.display(),
                    error = %err,
                    "failed to reload externally modified file"
                );
            }
        }
    }

    fn compute_window_layouts(
        &mut self,
        splits_rect: egui::Rect,
        metrics: GridMetrics,
        ppp: f32,
    ) -> Vec<(WindowId, WindowLayout)> {
        let win_rects = self.editor.split_layout().layout_rects(
            splits_rect.min.x,
            splits_rect.min.y,
            splits_rect.width(),
            splits_rect.height(),
        );
        let number = self.editor.config().editor.number;
        let relativenumber = self.editor.config().editor.relativenumber;

        let mut layouts = Vec::with_capacity(win_rects.len());
        for wr in win_rects {
            let total_lines = self
                .editor
                .windows()
                .iter()
                .find(|w| w.id == wr.window_id)
                .and_then(|w| self.editor.buffer(w.buffer_id))
                .map_or(1, |b| b.len_lines().max(1));
            let layout = WindowLayout::compute(
                to_egui_rect(wr),
                total_lines,
                number,
                relativenumber,
                metrics,
                ppp,
            );
            self.editor
                .set_window_viewport(wr.window_id, layout.visible_rows, layout.visible_cols);
            layouts.push((wr.window_id, layout));
        }

        // Prune stale cache entries if split windows were closed.
        self.highlight_cache
            .retain(|id, _| layouts.iter().any(|(wid, _)| wid == id));

        layouts
    }

    fn buffer_pos_at_pointer(
        &self,
        pos: egui::Pos2,
        layouts: &[(WindowId, WindowLayout)],
        metrics: GridMetrics,
    ) -> Option<(WindowId, Position)> {
        let &(window_id, layout) = layouts
            .iter()
            .find(|(_, layout)| layout.window_rect.contains(pos))?;
        let cell = layout.screen_cell_at(pos, metrics)?;
        let editor_config = &self.editor.config().editor;
        let allow_eol = !editor_config.vim_mode || matches!(self.editor.mode(), Mode::Insert);
        let win = self.editor.windows().iter().find(|w| w.id == window_id)?;
        let buf = self.editor.buffer(win.buffer_id)?;
        let target = buffer_pos_at_screen_cell(buf, win, layout, cell, editor_config, allow_eol);
        Some((window_id, target))
    }

    fn handle_mouse_click(
        &mut self,
        pos: egui::Pos2,
        layouts: &[(WindowId, WindowLayout)],
        metrics: GridMetrics,
        ppp: f32,
    ) {
        let Some(&(window_id, layout)) = layouts
            .iter()
            .find(|(_, layout)| layout.window_rect.contains(pos))
        else {
            return;
        };

        // Check if click landed on the macOS overlay scrollbar track/thumb.
        if let Some(win) = self.editor.windows().iter().find(|w| w.id == window_id) {
            if let Some(buf) = self.editor.buffer(win.buffer_id) {
                let total_lines = buf.len_lines().max(1);
                if let Some(thumb) = scrollbar_thumb_rect(
                    layout.window_rect,
                    win.scroll_line,
                    layout.visible_rows,
                    total_lines,
                    ppp,
                ) {
                    if pos.x >= thumb.min.x - 4.0 {
                        let target_line =
                            scroll_line_from_pointer_y(layout.window_rect, pos.y, total_lines);
                        self.editor.set_window_scroll_line(window_id, target_line);
                        self.dragging_scrollbar = Some(window_id);
                        return;
                    }
                }
            }
        }

        if let Some((win_id, target)) = self.buffer_pos_at_pointer(pos, layouts, metrics) {
            self.editor.begin_mouse_selection(win_id, target);
            self.dragging_selection = Some((win_id, target));
        } else {
            self.editor.focus_window(window_id);
        }
    }

    fn execute_runcode(&mut self, args: &[String]) {
        let Some(path) = self.editor.active_buffer().path().map(PathBuf::from) else {
            self.editor
                .notify_error("Runcode: open or save a named source file first");
            return;
        };
        match run_file_in_kitty(&path, args) {
            Ok(msg) => self.editor.notify_info(msg),
            Err(err) => self.editor.notify_error(err),
        }
    }

    fn handle_mouse_wheel(
        &mut self,
        wheel: (egui::MouseWheelUnit, egui::Vec2, bool),
        hover_pos: Option<egui::Pos2>,
        sidebar_rect: Option<egui::Rect>,
        layouts: &[(WindowId, WindowLayout)],
        metrics: GridMetrics,
    ) {
        let (unit, delta, shift_held) = wheel;
        if let (Some(sb_rect), Some(pos)) = (sidebar_rect, hover_pos) {
            if sb_rect.contains(pos) {
                let px = match unit {
                    egui::MouseWheelUnit::Line => -delta.y * 36.0,
                    egui::MouseWheelUnit::Point => -delta.y,
                    egui::MouseWheelUnit::Page => -delta.y * sb_rect.height(),
                };
                self.sidebar.scroll_by(px, sb_rect.height());
                return;
            }
        }

        let target = hover_pos
            .and_then(|pos| {
                layouts
                    .iter()
                    .find(|(_, layout)| layout.window_rect.contains(pos))
                    .copied()
            })
            .or_else(|| {
                let active = self.editor.active_window_id();
                layouts.iter().find(|(id, _)| *id == active).copied()
            });

        let Some((window_id, layout)) = target else {
            return;
        };

        // Hold Shift while scrolling (or horizontal trackpad swipe) to scroll horizontally.
        if shift_held && delta.y != 0.0 {
            let delta_cols =
                wheel_delta_to_lines(unit, delta.y, metrics.cell_width, layout.visible_cols) * 2;
            if delta_cols != 0 {
                self.editor.scroll_window_horizontal(window_id, delta_cols);
            }
            return;
        }
        if delta.x != 0.0 {
            let delta_cols =
                wheel_delta_to_lines(unit, delta.x, metrics.cell_width, layout.visible_cols);
            if delta_cols != 0 {
                self.editor.scroll_window_horizontal(window_id, delta_cols);
            }
        }

        let delta_lines =
            wheel_delta_to_lines(unit, delta.y, metrics.cell_height, layout.visible_rows);
        if delta_lines != 0 {
            self.editor.scroll_window(window_id, delta_lines);
        }
    }

    fn build_tab_items(&self) -> Vec<TabItem> {
        let active_buf_id = self.editor.active_window().buffer_id;
        self.editor
            .buffers()
            .iter()
            .map(|buf| {
                let title = buf
                    .path()
                    .and_then(|p| p.file_name())
                    .and_then(|s| s.to_str())
                    .filter(|s| !s.is_empty())
                    .map_or_else(|| String::from("Untitled"), str::to_owned);
                TabItem {
                    id: buf.id(),
                    title,
                    is_active: buf.id() == active_buf_id,
                    is_dirty: buf.is_dirty(),
                }
            })
            .collect()
    }
}

impl eframe::App for VimrsApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // 1. Drain external filesystem notifications, background extension jobs, and Copilot LSP.
        self.poll_file_watcher();
        let bg_ext_action = self.extensions.poll_worker();
        self.apply_extensions_action(bg_ext_action, ctx);
        self.copilot
            .sync_enabled(self.editor.config().editor.copilot_enabled, ctx);
        self.copilot.poll();

        let theme_bg = to_color32(self.editor.theme().ui.background);
        let panel_frame = egui::Frame::NONE.fill(theme_bg);

        egui::CentralPanel::default()
            .frame(panel_frame)
            .show(ctx, |ui| {
                let panel_rect = ui.max_rect();
                let ppp = ctx.pixels_per_point().max(1.0);
                let font_size = self.editor.config().editor.font_size.max(8.0);
                let metrics = self.cached_metrics(ctx, font_size, ppp);
                let chrome = MacChromeLayout::compute(panel_rect, self.sidebar_open, ppp);

                // 2. Sync viewport metrics before handling pointer/keyboard events.
                let pre_layouts = self.compute_window_layouts(chrome.splits_rect, metrics, ppp);

                // 3. Collect normalized GUI shortcuts, raw events (for modal search), Vim KeyEvents, and pointer events.
                let current_mode = self.editor.mode();
                let is_vim_mode = self.editor.is_vim_mode();
                let cmdline_active = self.editor.cmdline().active;
                let (
                    gui_shortcuts,
                    remaining_events,
                    key_events,
                    standard_clipboard,
                    primary_click,
                    middle_click,
                    double_click,
                    primary_down,
                    primary_pressed_pos,
                    wheel_events,
                    hover_pos,
                    window_focused,
                ) = ctx.input(|input| {
                    let (shortcuts, remaining_events) =
                        extract_gui_shortcuts(&input.events, is_vim_mode);
                    let mut keys = extract_key_events(&remaining_events);
                    let mut standard_clipboard: Vec<Option<String>> = Vec::new();

                    if !is_vim_mode && !cmdline_active {
                        for ev in &remaining_events {
                            match ev {
                                egui::Event::Copy => standard_clipboard.push(None),
                                egui::Event::Cut => standard_clipboard.push(Some(String::from("\0CUT"))),
                                egui::Event::Paste(text) => standard_clipboard.push(Some(text.clone())),
                                _ => {}
                            }
                        }
                    } else {
                        keys.extend(synthesize_clipboard_events(
                            &remaining_events,
                            input.modifiers,
                            current_mode,
                        ));
                    }

                    let mut primary_click = None;
                    let mut middle_click = None;
                    let mut wheel_events = Vec::new();
                    for ev in &input.events {
                        match *ev {
                            egui::Event::PointerButton {
                                pos,
                                button: egui::PointerButton::Primary,
                                pressed: true,
                                ..
                            } => primary_click = Some(pos),
                            egui::Event::PointerButton {
                                pos,
                                button: egui::PointerButton::Middle,
                                pressed: true,
                                ..
                            } => middle_click = Some(pos),
                            egui::Event::MouseWheel {
                                unit,
                                delta,
                                modifiers,
                            } => {
                                wheel_events.push((unit, delta, modifiers.shift));
                            }
                            _ => {}
                        }
                    }

                    let double_click = if input
                        .pointer
                        .button_double_clicked(egui::PointerButton::Primary)
                    {
                        input.pointer.interact_pos()
                    } else {
                        None
                    };
                    let primary_down = input.pointer.primary_down();
                    let primary_pressed_pos = if input.pointer.primary_pressed() {
                        input.pointer.interact_pos()
                    } else {
                        None
                    };

                    (
                        shortcuts,
                        remaining_events,
                        keys,
                        standard_clipboard,
                        primary_click,
                        middle_click,
                        double_click,
                        primary_down,
                        primary_pressed_pos,
                        wheel_events,
                        input.pointer.hover_pos(),
                        input.focused,
                    )
                });

                // 4. Outer-edge borderless window resize handles (for floating WMs).
                let edge_resize = if self.is_maximized {
                    None
                } else {
                    hover_pos.and_then(|p| resize_direction_at_edge(panel_rect, p))
                };
                if let (Some(dir), Some(_)) = (edge_resize, primary_pressed_pos) {
                    ctx.send_viewport_cmd(egui::ViewportCommand::BeginResize(dir));
                }

                // 5. Handle active macOS overlay scrollbar dragging & mouse drag-to-select.
                if !primary_down {
                    self.dragging_scrollbar = None;
                    self.dragging_selection = None;
                } else if let (Some(win_id), Some(pos)) = (self.dragging_scrollbar, hover_pos) {
                    if let Some((_, layout)) = pre_layouts.iter().find(|(id, _)| *id == win_id) {
                        let total_lines = self
                            .editor
                            .windows()
                            .iter()
                            .find(|w| w.id == win_id)
                            .and_then(|w| self.editor.buffer(w.buffer_id))
                            .map_or(1, |b| b.len_lines().max(1));
                        let target =
                            scroll_line_from_pointer_y(layout.window_rect, pos.y, total_lines);
                        self.editor.set_window_scroll_line(win_id, target);
                    }
                } else if let (Some((drag_win, anchor)), Some(pos)) =
                    (self.dragging_selection, hover_pos)
                {
                    if let Some((hit_win, head)) =
                        self.buffer_pos_at_pointer(pos, &pre_layouts, metrics)
                    {
                        if hit_win == drag_win {
                            self.editor.extend_mouse_selection(drag_win, anchor, head);
                        }
                    }
                }

                // 6. Apply high-level GUI shortcuts.
                for sc in gui_shortcuts {
                    self.apply_gui_shortcut(sc, ctx);
                }

                let modal_open = self.active_modal != ActiveModal::None;
                let ai_captures_input = self.ai_team.captures_keyboard();

                // Close AI Team dropdown if user clicks outside it.
                if self.ai_team.menu_open
                    && primary_click.is_some()
                    && !matches!(self.ai_team.overlay, AiTeamOverlay::NewTeamWizard)
                {
                    // Handled seamlessly when clicking topbar or editor below.
                }

                // 7. Apply mouse wheel, double-click word select, and editor-canvas clicks.
                if modal_open {
                    if self.active_modal == ActiveModal::Extensions {
                        for (unit, delta, _) in wheel_events {
                            let px = match unit {
                                egui::MouseWheelUnit::Line => -delta.y * 42.0,
                                egui::MouseWheelUnit::Point => -delta.y,
                                egui::MouseWheelUnit::Page => -delta.y * 320.0,
                            };
                            self.extensions.scroll_by(px);
                        }
                    }
                } else if !ai_captures_input && edge_resize.is_none() {
                    if let Some(pos) = double_click {
                        if chrome.splits_rect.contains(pos) {
                            if let Some((win_id, target)) =
                                self.buffer_pos_at_pointer(pos, &pre_layouts, metrics)
                            {
                                self.editor.select_word_at(win_id, target);
                                self.dragging_selection = None;
                            }
                        }
                    } else if let Some(pos) = primary_click {
                        if chrome.splits_rect.contains(pos) {
                            self.handle_mouse_click(pos, &pre_layouts, metrics, ppp);
                        }
                    }
                    for wheel in wheel_events {
                        self.handle_mouse_wheel(
                            wheel,
                            hover_pos,
                            chrome.sidebar_rect,
                            &pre_layouts,
                            metrics,
                        );
                    }
                }

                // 8. Route keyboard & Standard clipboard events to active modal, AI Team, or Editor.
                if ai_captures_input {
                    if key_events.iter().any(|k| k.code == KeyCode::Escape) {
                        if !matches!(self.ai_team.overlay, AiTeamOverlay::None) {
                            self.ai_team.overlay = AiTeamOverlay::None;
                        } else if self.ai_team.menu_open {
                            self.ai_team.menu_open = false;
                        }
                    }
                } else {
                    match self.active_modal {
                    ActiveModal::Extensions => {
                        if self.extensions.handle_key_events(&remaining_events, ctx) {
                            self.set_modal(ActiveModal::None, ctx);
                        }
                    }
                    ActiveModal::Help | ActiveModal::Settings => {
                        if key_events.iter().any(|k| k.code == KeyCode::Escape) {
                            self.set_modal(ActiveModal::None, ctx);
                        }
                    }
                    ActiveModal::None => {
                        for clip_ev in standard_clipboard {
                            match clip_ev {
                                None => self.editor.copy_selection(),
                                Some(s) if s == "\0CUT" => self.editor.cut_selection(),
                                Some(_) => self.editor.paste_clipboard(),
                            }
                        }
                        for key in key_events {
                            // 8a. Handle active HTML/CSS/Tailwind autocomplete popup navigation/accept.
                            if !self.completions.is_empty() && !self.editor.cmdline().active {
                                match key.code {
                                    KeyCode::Down if !key.modifiers.ctrl && !key.modifiers.alt => {
                                        self.completion_idx =
                                            (self.completion_idx + 1) % self.completions.len();
                                        continue;
                                    }
                                    KeyCode::Up if !key.modifiers.ctrl && !key.modifiers.alt => {
                                        self.completion_idx = if self.completion_idx == 0 {
                                            self.completions.len() - 1
                                        } else {
                                            self.completion_idx - 1
                                        };
                                        continue;
                                    }
                                    KeyCode::Tab | KeyCode::Enter
                                        if !key.modifiers.ctrl
                                            && !key.modifiers.alt
                                            && !key.modifiers.shift =>
                                    {
                                        if let Some(item) =
                                            self.completions.get(self.completion_idx).cloned()
                                        {
                                            self.editor.apply_completion(&item);
                                            self.completions.clear();
                                            self.completion_idx = 0;
                                            self.copilot.dismiss();
                                            continue;
                                        }
                                    }
                                    KeyCode::Escape => {
                                        let buf = self.editor.active_buffer();
                                        let cur = self.editor.active_window().cursor.pos;
                                        self.completion_dismissed =
                                            Some((buf.id(), buf.version(), cur));
                                        self.completions.clear();
                                        continue;
                                    }
                                    _ => {}
                                }
                            }

                            // 8b. Handle active GitHub Copilot inline ghost text (`Tab` or `Alt+L` accept, `Esc` dismiss).
                            if !self.editor.cmdline().active {
                                let buf = self.editor.active_buffer();
                                let cur = self.editor.active_window().cursor.pos;
                                let active_copilot = self
                                    .copilot
                                    .active_suggestion(buf.id(), buf.version(), cur)
                                    .cloned();
                                if let Some(sug) = active_copilot {
                                    let accept_tab = key.code == KeyCode::Tab
                                        && !key.modifiers.ctrl
                                        && !key.modifiers.alt
                                        && !key.modifiers.shift;
                                    let accept_alt_l = key.modifiers.alt
                                        && !key.modifiers.ctrl
                                        && key.code == KeyCode::Char('l');
                                    if accept_tab || accept_alt_l {
                                        self.copilot.dismiss();
                                        self.editor.insert_text_at_cursor(&sug.insert_text);
                                        continue;
                                    }
                                    if key.code == KeyCode::Escape {
                                        self.copilot.dismiss();
                                        if !self.editor.is_vim_mode() {
                                            continue;
                                        }
                                    }
                                }
                            }

                            if let Err(err) = self.editor.handle_key(key) {
                                tracing::warn!(error = %err, "editor.handle_key returned error");
                            }
                            if self.editor.should_quit() {
                                break;
                            }
                        }

                        // Refresh HTML/CSS/Tailwind autocomplete & schedule debounced Copilot query.
                        let buf = self.editor.active_buffer();
                        let cur_state =
                            (buf.id(), buf.version(), self.editor.active_window().cursor.pos);
                        if self.completion_dismissed == Some(cur_state) {
                            self.completions.clear();
                        } else {
                            self.completion_dismissed = None;
                            let next_items = self.editor.web_completions();
                            if next_items.len() != self.completions.len()
                                || next_items.first().map(|i| &i.label)
                                    != self.completions.first().map(|i| &i.label)
                            {
                                self.completion_idx = 0;
                            }
                            self.completions = next_items;
                        }

                        let can_suggest_ai = self.editor.config().editor.copilot_enabled
                            && !self.editor.cmdline().active
                            && self.completions.is_empty()
                            && (!self.editor.is_vim_mode()
                                || matches!(self.editor.mode(), Mode::Insert));
                        if can_suggest_ai {
                            let lang = self.editor.active_language();
                            let ts = self.editor.config().editor.tabstop;
                            let et = self.editor.config().editor.expandtab;
                            let path_opt = buf.path().map(PathBuf::from);
                            let (bid, bver, cpos) = cur_state;
                            self.copilot.schedule_if_needed(
                                bid,
                                bver,
                                cpos,
                                path_opt.as_deref(),
                                lang,
                                || self.editor.active_buffer().text(),
                                ts,
                                et,
                                ctx,
                            );
                        }
                    }
                }
                }

                // Honor Ex-command panel/action triggers (`:ext`, `:settings`, `:Agents`, `:AgentStop`, `:Runcode`).
                match self.editor.take_ui_request() {
                    UiPanelRequest::None => {}
                    UiPanelRequest::OpenExtensions => self.set_modal(ActiveModal::Extensions, ctx),
                    UiPanelRequest::OpenSettings => self.set_modal(ActiveModal::Settings, ctx),
                    UiPanelRequest::OpenAgents => self.ai_team.toggle_workspace(),
                    UiPanelRequest::AgentStop => self.ai_team.stop_all(),
                    UiPanelRequest::Runcode(args) => self.execute_runcode(&args),
                }

                if self.editor.should_quit() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    return;
                }

                // 9. Recompute metrics & layout after input (handles splits, font zoom, sidebar toggle).
                let font_size = self.editor.config().editor.font_size.max(8.0);
                let metrics = self.cached_metrics(ctx, font_size, ppp);
                let chrome = MacChromeLayout::compute(panel_rect, self.sidebar_open, ppp);
                let layouts = self.compute_window_layouts(chrome.splits_rect, metrics, ppp);

                let painter = ui.painter();
                let mut cursor_icon = egui::CursorIcon::Default;
                let mut active_tooltip: Option<&'static str> = None;
                let modal_open = self.active_modal != ActiveModal::None;

                // 10. Paint unified macOS top titlebar, tabs, and action toolbar.
                let tabs = self.build_tab_items();
                let active_dirty = self.editor.active_buffer().is_dirty();
                let top_resp = paint_topbar(
                    painter,
                    chrome.topbar_rect,
                    &tabs,
                    self.editor.theme(),
                    TopBarInput {
                        hover_pos,
                        primary_click: if modal_open || edge_resize.is_some() {
                            None
                        } else {
                            primary_click
                        },
                        middle_click: if modal_open { None } else { middle_click },
                        double_click: if modal_open { None } else { double_click },
                        primary_pressed_pos: if modal_open || edge_resize.is_some() {
                            None
                        } else {
                            primary_pressed_pos
                        },
                        window_focused,
                        sidebar_open: self.sidebar_open,
                        active_dirty,
                        help_open: self.active_modal == ActiveModal::Help,
                        extensions_open: self.active_modal == ActiveModal::Extensions,
                        settings_open: self.active_modal == ActiveModal::Settings,
                        ai_team_open: self.ai_team.is_any_ui_open(),
                        pending_permissions: self.ai_team.pending_permission_count(),
                    },
                );
                if top_resp.hovering_clickable {
                    cursor_icon = egui::CursorIcon::PointingHand;
                }
                if top_resp.tooltip.is_some() {
                    active_tooltip = top_resp.tooltip;
                }
                match top_resp.action {
                    TopBarAction::None => {}
                    TopBarAction::CloseWindow => {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                    TopBarAction::MinimizeWindow => {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                    }
                    TopBarAction::ToggleMaximize => {
                        self.is_maximized = !self.is_maximized;
                        ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(self.is_maximized));
                    }
                    TopBarAction::StartDrag => {
                        ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                    }
                    TopBarAction::ToggleSidebar => self.toggle_sidebar(),
                    TopBarAction::FocusBuffer(id) => {
                        self.ai_team.workspace_open = false;
                        self.ai_team.menu_open = false;
                        self.editor.focus_buffer(id);
                    }
                    TopBarAction::CloseBuffer(id) => {
                        let _ = self.editor.close_buffer(id, false);
                    }
                    TopBarAction::NewBuffer => {
                        let _ = self.editor.new_scratch_buffer();
                    }
                    TopBarAction::OpenSearch => self.editor.open_search_prompt(),
                    TopBarAction::SplitVertical => self.editor.split_vertical(),
                    TopBarAction::Save => self.save_or_prompt(),
                    TopBarAction::Runcode => {
                        self.editor.trigger_runcode(Vec::new());
                        if let UiPanelRequest::Runcode(args) = self.editor.take_ui_request() {
                            self.execute_runcode(&args);
                        }
                    }
                    TopBarAction::ToggleTheme => self.toggle_theme(),
                    TopBarAction::ToggleExtensions => {
                        self.toggle_modal(ActiveModal::Extensions, ctx);
                    }
                    TopBarAction::ToggleSettings => {
                        self.toggle_modal(ActiveModal::Settings, ctx);
                    }
                    TopBarAction::ToggleHelp => {
                        self.toggle_modal(ActiveModal::Help, ctx);
                    }
                    TopBarAction::ToggleAiTeamMenu => {
                        self.ai_team.menu_open = !self.ai_team.menu_open;
                    }
                }

                // 11. Paint optional lazy-loaded macOS file explorer sidebar.
                if let Some(sb_rect) = chrome.sidebar_rect {
                    let active_file_path = self.editor.active_buffer().path().map(PathBuf::from);
                    let theme_ref = self.editor.theme().clone();
                    let (sb_action, sb_hover) = self.sidebar.paint(
                        painter,
                        sb_rect,
                        active_file_path.as_deref(),
                        &theme_ref,
                        hover_pos,
                        if modal_open || edge_resize.is_some() {
                            None
                        } else {
                            primary_click
                        },
                    );
                    if sb_hover {
                        cursor_icon = egui::CursorIcon::PointingHand;
                    }
                    match sb_action {
                        SidebarAction::None => {}
                        SidebarAction::OpenFile(path) => {
                            if let Err(err) = self.editor.open_file(&path) {
                                tracing::warn!(path = %path.display(), error = %err, "failed to open sidebar file");
                            }
                        }
                        SidebarAction::NewFile => {
                            let _ = self.editor.new_scratch_buffer();
                        }
                    }
                }

                // 12. Paint all split editor panes using cached syntax spans (ZERO TextEdit!).
                let active_id = self.editor.active_window_id();
                let mut active_cursor_rect: Option<egui::Rect> = None;

                for &(win_id, layout) in &layouts {
                    let is_active = win_id == active_id;
                    let spans = self.spans_for_window(win_id, layout.visible_rows);
                    let cur = paint_window_with_spans(
                        painter,
                        layout.window_rect,
                        &self.editor,
                        win_id,
                        is_active,
                        metrics,
                        &spans,
                        hover_pos,
                    );
                    if is_active {
                        active_cursor_rect = cur;
                    }
                }

                // Paint crisp 1px split hairlines + subtle macOS active-pane top accent line.
                if layouts.len() > 1 {
                    let inactive_border = to_color32(self.editor.theme().ui.split_border);
                    let active_border = to_color32(self.editor.theme().ui.split_border_active);
                    let mut active_pane_rect = None;

                    for &(win_id, layout) in &layouts {
                        let r = snap_rect_to_pixels(layout.window_rect, ppp);
                        if win_id == active_id {
                            active_pane_rect = Some(r);
                        }
                        painter.rect_stroke(
                            r,
                            egui::CornerRadius::ZERO,
                            egui::Stroke::new(1.0_f32 / ppp, inactive_border),
                            egui::StrokeKind::Inside,
                        );
                    }

                    if let Some(r) = active_pane_rect {
                        let top_y = snap_to_pixel(r.min.y + 1.0, ppp);
                        painter.hline(
                            r.x_range(),
                            top_y,
                            egui::Stroke::new(2.0_f32, active_border),
                        );
                    }
                }

                // 12b. Paint GitHub Copilot inline ghost text OR HTML/CSS/Tailwind autocomplete popup.
                if self.active_modal == ActiveModal::None && !self.editor.cmdline().active {
                    if let Some(cur_rect) = active_cursor_rect {
                        if !self.completions.is_empty() {
                            let (clicked_idx, ac_hov) = paint_autocomplete_popup(
                                painter,
                                chrome.splits_rect,
                                cur_rect,
                                &self.completions,
                                self.completion_idx,
                                self.editor.theme(),
                                hover_pos,
                                primary_click,
                            );
                            if ac_hov {
                                cursor_icon = egui::CursorIcon::PointingHand;
                            }
                            if let Some(idx) = clicked_idx {
                                if let Some(item) = self.completions.get(idx).cloned() {
                                    self.editor.apply_completion(&item);
                                    self.completions.clear();
                                    self.completion_idx = 0;
                                }
                            }
                        } else {
                            let buf = self.editor.active_buffer();
                            let cpos = self.editor.active_window().cursor.pos;
                            if let Some(sug) = self.copilot.active_suggestion(buf.id(), buf.version(), cpos) {
                                paint_inline_ghost_text(
                                    painter,
                                    chrome.splits_rect,
                                    cur_rect,
                                    &sug.first_line_preview,
                                    sug.extra_lines,
                                    font_size,
                                    self.editor.theme(),
                                );
                            }
                        }
                    }
                }

                // 13. Paint slim macOS status bar with interactive Mode, Copilot & Wrap pills.
                let status = self.editor.status();
                let cfg_ed = &self.editor.config().editor;
                let copilot_label = self.copilot.status().badge_label();
                let copilot_active = matches!(
                    self.copilot.status(),
                    CopilotStatus::Ready(_) | CopilotStatus::Thinking | CopilotStatus::Starting
                );
                let (sb_status_action, sb_status_hover) = paint_statusline_interactive(
                    painter,
                    chrome.statusline_rect,
                    &status,
                    self.editor.theme(),
                    font_size,
                    cfg_ed.wrap,
                    cfg_ed.vim_mode,
                    cfg_ed.tabstop,
                    cfg_ed.expandtab,
                    copilot_label,
                    copilot_active,
                    hover_pos,
                    if modal_open || edge_resize.is_some() {
                        None
                    } else {
                        primary_click
                    },
                );
                if sb_status_hover {
                    cursor_icon = egui::CursorIcon::PointingHand;
                }
                match sb_status_action {
                    StatusBarAction::None => {}
                    StatusBarAction::ToggleWrap => self.editor.toggle_wrap(),
                    StatusBarAction::ToggleVimMode => self.editor.toggle_vim_mode(),
                    StatusBarAction::ToggleCopilot => self.editor.toggle_copilot(),
                    StatusBarAction::OpenCommand => self.editor.open_command_prompt(),
                }

                // 14. Paint macOS Spotlight-style command/search pill or floating status toast.
                let cmdline_cursor_rect = paint_spotlight_cmdline(
                    painter,
                    chrome.splits_rect,
                    self.editor.cmdline(),
                    &status,
                    self.editor.theme(),
                    font_size,
                );

                // 15. Optional floating macOS modal sheets (Shortcuts, Extensions, or Settings).
                match self.active_modal {
                    ActiveModal::Help => {
                        let dismissed = paint_help_overlay(
                            painter,
                            panel_rect,
                            self.editor.theme(),
                            hover_pos,
                            primary_click,
                        );
                        if dismissed {
                            self.set_modal(ActiveModal::None, ctx);
                        }
                    }
                    ActiveModal::Extensions => {
                        let theme_snapshot = self.editor.theme().clone();
                        let (ext_act, ext_hov) = self.extensions.paint(
                            painter,
                            panel_rect,
                            &theme_snapshot,
                            hover_pos,
                            primary_click,
                            ctx,
                        );
                        if ext_hov {
                            cursor_icon = egui::CursorIcon::PointingHand;
                        }
                        self.apply_extensions_action(ext_act, ctx);
                    }
                    ActiveModal::Settings => {
                        let cfg_snapshot = self.editor.config().editor.clone();
                        let theme_snapshot = self.editor.theme().clone();
                        let (set_act, set_hov) = paint_settings_panel(
                            painter,
                            panel_rect,
                            &cfg_snapshot,
                            &theme_snapshot,
                            hover_pos,
                            primary_click,
                        );
                        if set_hov {
                            cursor_icon = egui::CursorIcon::PointingHand;
                        }
                        self.apply_settings_action(set_act, ctx);
                    }
                    ActiveModal::None => {
                        if let (Some(tip), Some(pos)) = (active_tooltip, hover_pos) {
                            paint_tooltip_pill(painter, panel_rect, pos, tip, self.editor.theme());
                        }
                    }
                }

                // 15b. Render Thai "🤖 ทีม AI" menu, 3-step Wizard, and 3-column AI Team Workspace.
                let ai_theme = self.editor.theme().clone();
                self.ai_team
                    .show(ctx, chrome.splits_rect, top_resp.ai_team_btn_rect, &ai_theme);

                // 16. Outer window 1px macOS frame hairline so borderless window looks crisp.
                let outer_border = to_color32(self.editor.theme().ui.split_border);
                painter.rect_stroke(
                    panel_rect,
                    egui::CornerRadius::ZERO,
                    egui::Stroke::new(1.0_f32 / ppp, outer_border),
                    egui::StrokeKind::Inside,
                );

                // 17. Anchor OS IME popups and set contextual mouse cursor icon.
                let (ime_rect, ime_cursor) = if let Some(cmd_cur) = cmdline_cursor_rect {
                    (chrome.splits_rect, cmd_cur)
                } else {
                    let cur = active_cursor_rect.unwrap_or_else(|| {
                        egui::Rect::from_min_size(
                            chrome.splits_rect.min,
                            egui::Vec2::new(metrics.cell_width, metrics.cell_height),
                        )
                    });
                    (chrome.splits_rect, cur)
                };
                if let Some(dir) = edge_resize {
                    cursor_icon = resize_cursor_icon(dir);
                } else if self.active_modal == ActiveModal::None
                    && cursor_icon == egui::CursorIcon::Default
                    && hover_pos.is_some_and(|p| chrome.splits_rect.contains(p))
                {
                    cursor_icon = egui::CursorIcon::Text;
                }
                ctx.output_mut(|out| {
                    out.ime = Some(egui::output::IMEOutput {
                        rect: ime_rect,
                        cursor_rect: ime_cursor,
                    });
                    out.cursor_icon = cursor_icon;
                });

                // 18. Update native window title when active file or dirty flag changes.
                let dirty_suffix = if status.is_dirty { " ●" } else { "" };
                let title = format!("Vimrs — {}{dirty_suffix}", status.file_name);
                if title != self.last_title {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
                    self.last_title = title;
                }
            });
        // Note: ZERO unconditional `request_repaint_after` timer!
        // `FileWatcher::with_wake` wakes egui purely on real OS filesystem events, keeping
        // idle CPU at 0% and preventing idle frame allocations.
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chrome_layout_partitions_screen_cleanly_without_overlap() {
        let total = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::new(1280.0, 800.0));
        let layout = ChromeLayout::compute(total, 24.0, 2.0);

        assert_eq!(layout.splits_rect.min, egui::Pos2::ZERO);
        assert_eq!(layout.splits_rect.max.y, layout.statusline_rect.min.y);
        assert_eq!(layout.statusline_rect.max.y, layout.cmdline_rect.min.y);
        assert_eq!(layout.cmdline_rect.max.y, 800.0);
        assert_eq!(layout.statusline_rect.height(), 24.0);
        assert_eq!(layout.cmdline_rect.height(), 24.0);
        assert_eq!(layout.splits_rect.height(), 752.0);
    }

    #[test]
    fn mac_chrome_layout_partitions_topbar_sidebar_canvas_and_statusbar() {
        let total = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::new(1280.0, 800.0));
        let closed = MacChromeLayout::compute(total, false, 2.0);
        assert!(closed.sidebar_rect.is_none());
        assert_eq!(closed.topbar_rect.height(), TOPBAR_HEIGHT);
        assert_eq!(closed.statusline_rect.height(), STATUSBAR_HEIGHT);
        assert_eq!(closed.splits_rect.min.y, closed.topbar_rect.max.y);
        assert_eq!(closed.splits_rect.max.y, closed.statusline_rect.min.y);

        let open = MacChromeLayout::compute(total, true, 2.0);
        let sb = open.sidebar_rect.expect("sidebar should be visible");
        assert_eq!(sb.width(), SIDEBAR_WIDTH);
        assert_eq!(sb.max.x, open.splits_rect.min.x);
        assert_eq!(sb.min.y, open.topbar_rect.max.y);
        assert_eq!(sb.max.y, open.statusline_rect.min.y);
    }

    #[test]
    fn wheel_delta_converts_lines_points_and_pages_with_correct_sign() {
        assert_eq!(
            wheel_delta_to_lines(egui::MouseWheelUnit::Line, -1.0, 20.0, 40),
            3
        );
        assert_eq!(
            wheel_delta_to_lines(egui::MouseWheelUnit::Line, 1.0, 20.0, 40),
            -3
        );
        assert_eq!(
            wheel_delta_to_lines(egui::MouseWheelUnit::Point, -40.0, 20.0, 40),
            2
        );
        assert_eq!(
            wheel_delta_to_lines(egui::MouseWheelUnit::Page, -1.0, 20.0, 30),
            30
        );
        assert_eq!(
            wheel_delta_to_lines(egui::MouseWheelUnit::Line, 0.0, 20.0, 40),
            0
        );
    }

    #[test]
    fn sfnt_header_validation_accepts_ttf_otf_and_rejects_invalid() {
        let ttf = [0x00, 0x01, 0x00, 0x00, 0, 0, 0, 0, 0, 0, 0, 0];
        let otf = *b"OTTO\0\0\0\0\0\0\0\0";
        let apple = *b"true\0\0\0\0\0\0\0\0";
        let ttc = *b"ttcf\0\0\0\0\0\0\0\0";
        let garbage = *b"not a font!!";

        assert!(is_valid_sfnt_font(&ttf));
        assert!(is_valid_sfnt_font(&otf));
        assert!(is_valid_sfnt_font(&apple));
        assert!(!is_valid_sfnt_font(&ttc));
        assert!(!is_valid_sfnt_font(&garbage));
        assert!(!is_valid_sfnt_font(&[0, 1, 0, 0]));
    }

    #[test]
    fn synthesize_clipboard_events_preserves_ctrl_v_block_in_normal_and_paste_in_insert() {
        let linux_ctrl = egui::Modifiers {
            ctrl: true,
            command: true,
            ..egui::Modifiers::NONE
        };
        let events = vec![egui::Event::Paste(String::from("hi\nbye"))];

        assert_eq!(
            synthesize_clipboard_events(&events, linux_ctrl, Mode::Normal),
            vec![KeyEvent::ctrl('v')]
        );

        assert_eq!(
            synthesize_clipboard_events(&events, egui::Modifiers::MAC_CMD, Mode::Insert),
            vec![
                KeyEvent::char('h'),
                KeyEvent::char('i'),
                KeyEvent::enter(),
                KeyEvent::char('b'),
                KeyEvent::char('y'),
                KeyEvent::char('e'),
            ]
        );
    }

    #[test]
    fn configure_fonts_succeeds_safely_in_headless_context() {
        let ctx = egui::Context::default();
        configure_fonts(&ctx, "JetBrains Mono");
        configure_fonts(&ctx, "NonExistentFontFamily12345");
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            let m = GridMetrics::measure(ctx, 14.0);
            assert!(m.cell_width > 0.0);
            assert!(m.cell_height > 0.0);
        });
    }
}
