//! Top-level `eframe::App` driving [`vimrs::Editor`] with a macOS-inspired, low-RAM UI.

use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use lru::LruCache;
use tokio::sync::mpsc;
use vimrs::config::{find_installed_theme_by_name, Config, Theme};
use vimrs::core::{BufferId, Position, Transaction};
use vimrs::ex::{
    read_file_streaming, write_rope_encoded_atomic, ExError, LoadedRopeFile, SearchMatch,
    SubstituteResult, DEFAULT_MAX_OPEN_BYTES,
};
use vimrs::modal::{KeyCode, KeyEvent, Mode};
use vimrs::syntax::{LanguageId, Span};
use vimrs::web_assist::CompletionItem;
use vimrs::{AsyncIoRequest, Editor, SearchJumpMode, UiPanelRequest, WindowId, WindowRect};
use vimrs_agents::{
    atomic_write_text_file, AgentTelemetrySnapshot, DiagnosticSeverity, LspDiagnosticEntry,
    OfficialProvider, StagedDiffStore, StopController,
};

use crate::agents_panel::ai_team_view::compute_docked_drawer_width;
use crate::agents_panel::{AiTeamAction, AiTeamController, AiTeamOverlay};
use crate::autocomplete::paint_autocomplete_popup;
use crate::clipboard::SystemClipboard;
use crate::cmdline::paint_spotlight_cmdline;
use crate::code_assist::{
    build_code_context_from_editor, paint_selection_chip, CodeAssistAction, CodeAssistController,
};
use crate::copilot::{CopilotClient, CopilotStatus, CopilotSuggestion};
use crate::extensions::{ExtensionsAction, ExtensionsPanel};
use crate::grid::{
    buffer_pos_at_screen_cell, paint_multiline_ghost_text, paint_window_with_spans,
    scroll_line_from_pointer_y, scrollbar_thumb_rect, snap_rect_to_pixels, snap_to_pixel,
    to_color32, GridMetrics, WindowLayout,
};
use crate::icons::{
    paint_ai_team_icon, paint_copy_icon, paint_insert_icon, paint_search_icon, paint_send_icon,
    paint_settings_icon, paint_skill_icon, paint_sparkle_icon,
};
use crate::inline_diff::{paint_inline_diff_overlay, InlineDiffAction, InlineDiffRenderArgs};
use crate::input::extract_key_events;
use crate::overlay::paint_help_overlay;
use crate::runcode::spawn_runcode_async;
use crate::settings::{
    paint_settings_panel_tabbed, AiSettingsAction, AiSettingsState, SettingsAction, SettingsTab,
    SettingsView,
};
use crate::sidebar::{FileSidebar, SidebarAction, SIDEBAR_WIDTH};
use crate::statusline::{
    paint_statusline_with_ai, AiAssistStatus, StatusBarAction, StatusBarAiAction, StatusLineView,
};
use crate::syntax_worker::SyntaxWorker;
use crate::telemetry::{paint_live_telemetry_bar, TelemetryBarAction};
use crate::topbar::{paint_topbar, TabItem, TopBarAction, TopBarInput, TOPBAR_HEIGHT};
use crate::ui_theme::{apply_egui_theme_visuals, with_alpha, AiPalette};
use crate::watcher::FileWatcher;
use crate::worker_pool::UiWorkerPool;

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

/// Debounce interval before firing a local-CLI inline completion fallback after typing.
const LOCAL_INLINE_DEBOUNCE: Duration = Duration::from_millis(650);

/// Width of the floating macOS-styled editor context menu in logical pixels.
const CONTEXT_MENU_WIDTH: f32 = 244.0;

/// Row height inside the floating editor context menu in logical pixels.
const CONTEXT_MENU_ROW_H: f32 = 28.0;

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
        let top_h =
            snap_to_pixel(TOPBAR_HEIGHT, pixels_per_point).min(total_rect.height().max(0.0) * 0.4);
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
        tracing::debug!(
            font_path = path,
            bytes = meta.len(),
            "skipping oversized font to save RAM"
        );
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    if is_valid_sfnt_font(&bytes) {
        tracing::debug!(
            font_path = path,
            bytes = bytes.len(),
            "loaded compact system font"
        );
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

/// Bounded LRU window highlight cache capacity.
const HIGHLIGHT_CACHE_CAP: usize = 64;

/// Bounded background editor I/O / compute completion channel capacity.
const IO_CHANNEL_CAP: usize = 64;

/// Cache entry preventing redundant tree-sitter highlight queries on idle/hover frames.
#[derive(Clone, Debug)]
struct CachedHighlights {
    buffer_id: BufferId,
    version: u64,
    scroll_line: usize,
    visible_rows: usize,
    spans: Arc<Vec<Span>>,
}

/// Completed background task results delivered to [`VimrsApp`] on the UI thread.
enum EditorIoOutcome {
    WriteComplete {
        buffer_id: BufferId,
        saved_version: u64,
        dest: PathBuf,
        mark_saved_on_copy: bool,
        close_window_after: Option<bool>,
        runcode_args: Option<Vec<String>>,
        result: Result<(usize, Option<Config>), String>,
    },
    OpenComplete {
        path: PathBuf,
        force_reload: bool,
        result: Result<Option<LoadedRopeFile>, ExError>,
    },
    ExternalReload {
        path: PathBuf,
        result: Result<Option<LoadedRopeFile>, ExError>,
    },
    ConfigSaved {
        open_after: bool,
        result: Result<(PathBuf, Option<LoadedRopeFile>), String>,
    },
    ConfigReloaded(Result<Option<(PathBuf, Config)>, String>),
    ThemeLoaded {
        name: String,
        theme: Option<Theme>,
    },
    SearchComplete {
        generation: u64,
        buffer_id: BufferId,
        version: u64,
        jump_mode: SearchJumpMode,
        result: Result<Option<SearchMatch>, ExError>,
    },
    SubstituteComplete {
        buffer_id: BufferId,
        version: u64,
        result: Result<(Transaction, SubstituteResult), ExError>,
    },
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
    OpenCodeAssist,
    ToggleAiTeam,
    SendToAiTeam,
    TriggerInlineAssist,
    AcceptDiffHunk,
    RejectDiffHunk,
    AcceptAllDiffs,
    RejectAllDiffs,
    NextDiffHunk,
    PrevDiffHunk,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ActiveModal {
    #[default]
    None,
    Help,
    Extensions,
    Settings,
}

/// Action emitted by the right-click editor context menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EditorContextAction {
    None,
    Close,
    OpenCodeAssist,
    SendToAiTeam,
    ToggleAiTeam,
    OpenLocalSkills,
    OpenAiSettings,
    TriggerInlineAssist,
    Copy,
    Paste,
    OpenCommandPalette,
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
                egui::Key::K if primary_mod && !modifiers.alt && !modifiers.shift => {
                    Some(GuiShortcut::OpenCodeAssist)
                }
                egui::Key::A if primary_mod && modifiers.shift && !modifiers.alt => {
                    Some(GuiShortcut::ToggleAiTeam)
                }
                egui::Key::L if primary_mod && modifiers.shift && !modifiers.alt => {
                    Some(GuiShortcut::SendToAiTeam)
                }
                egui::Key::Backslash if modifiers.alt && !primary_mod && !modifiers.shift => {
                    Some(GuiShortcut::TriggerInlineAssist)
                }
                egui::Key::Y if modifiers.alt && !primary_mod && !modifiers.shift => {
                    Some(GuiShortcut::AcceptDiffHunk)
                }
                egui::Key::N if modifiers.alt && !primary_mod && !modifiers.shift => {
                    Some(GuiShortcut::RejectDiffHunk)
                }
                egui::Key::Y if primary_mod && modifiers.shift && !modifiers.alt => {
                    Some(GuiShortcut::AcceptAllDiffs)
                }
                egui::Key::N if primary_mod && modifiers.shift && !modifiers.alt => {
                    Some(GuiShortcut::RejectAllDiffs)
                }
                egui::Key::N if modifiers.alt && modifiers.shift && !primary_mod => {
                    Some(GuiShortcut::RejectAllDiffs)
                }
                egui::Key::Y if modifiers.alt && modifiers.shift && !primary_mod => {
                    Some(GuiShortcut::AcceptAllDiffs)
                }
                egui::Key::CloseBracket if modifiers.alt && !primary_mod && !modifiers.shift => {
                    Some(GuiShortcut::NextDiffHunk)
                }
                egui::Key::OpenBracket if modifiers.alt && !primary_mod && !modifiers.shift => {
                    Some(GuiShortcut::PrevDiffHunk)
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
                egui::Key::N if !vim_mode && primary_mod && !modifiers.shift && !modifiers.alt => {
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

/// Computes the editor split-pane rectangle after reserving horizontal space for a docked right
/// AI Team drawer so editor panes reflow cleanly side-by-side without overlap, using the exact
/// same `MIN_EDITOR_WIDTH = 240.0` geometry clamping as [`compute_docked_drawer_width`].
fn compute_editor_splits_rect(
    workspace_rect: egui::Rect,
    drawer_width: f32,
    pixels_per_point: f32,
) -> egui::Rect {
    if drawer_width <= 0.0 {
        return workspace_rect;
    }
    let clamped_w = compute_docked_drawer_width(drawer_width, workspace_rect.width());
    let editor_max_x = snap_to_pixel(
        (workspace_rect.max.x - clamped_w).max(workspace_rect.min.x),
        pixels_per_point,
    );
    if editor_max_x <= workspace_rect.min.x + 40.0 {
        workspace_rect
    } else {
        egui::Rect::from_min_max(
            workspace_rect.min,
            egui::Pos2::new(editor_max_x, workspace_rect.max.y),
        )
    }
}

/// Mirrors [`crate::code_assist::paint_selection_chip`] geometry so editor click routing can
/// preserve the active selection when the user clicks the floating `AI Ctrl+K` chip.
fn selection_chip_bounds(
    painter: &egui::Painter,
    editor_rect: egui::Rect,
    selection_anchor: egui::Pos2,
    pixels_per_point: f32,
) -> egui::Rect {
    let label_galley = painter.layout_no_wrap(
        String::from("AI"),
        egui::FontId::proportional(11.0),
        egui::Color32::WHITE,
    );
    let key_galley = painter.layout_no_wrap(
        String::from("Ctrl+K"),
        egui::FontId::monospace(10.0),
        egui::Color32::WHITE,
    );
    let chip_h = 24.0;
    let chip_w = 18.0 + label_galley.size().x + 8.0 + key_galley.size().x + 14.0;
    let min_x = editor_rect.min.x + 8.0;
    let max_x = (editor_rect.max.x - 8.0 - chip_w).max(min_x);
    let min_y = editor_rect.min.y + 8.0;
    let max_y = (editor_rect.max.y - 8.0 - chip_h).max(min_y);
    let pos = egui::Pos2::new(
        (selection_anchor.x + 6.0).clamp(min_x, max_x),
        (selection_anchor.y - chip_h - 6.0).clamp(min_y, max_y),
    );
    snap_rect_to_pixels(
        egui::Rect::from_min_size(pos, egui::Vec2::new(chip_w, chip_h)),
        pixels_per_point,
    )
}

fn editor_context_menu_rect(
    anchor: egui::Pos2,
    viewport: egui::Rect,
    pixels_per_point: f32,
) -> egui::Rect {
    let w = CONTEXT_MENU_WIDTH.min((viewport.width() - 16.0).max(180.0));
    let h = (9.0 * CONTEXT_MENU_ROW_H + 9.0 + 12.0).min((viewport.height() - 16.0).max(160.0));
    let min_x = viewport.min.x + 8.0;
    let max_x = (viewport.max.x - 8.0 - w).max(min_x);
    let min_y = viewport.min.y + 8.0;
    let max_y = (viewport.max.y - 8.0 - h).max(min_y);
    let x = anchor.x.clamp(min_x, max_x);
    let y = anchor.y.clamp(min_y, max_y);
    snap_rect_to_pixels(
        egui::Rect::from_min_size(egui::Pos2::new(x, y), egui::Vec2::new(w, h)),
        pixels_per_point,
    )
}

type IconPaintFn = fn(&egui::Painter, egui::Rect, egui::Color32);

/// Paints the macOS-styled right-click editor context menu exposing AI Assist, AI Team, Local
/// Skills, AI Settings, and core edit actions with vector icons (zero emojis).
fn paint_editor_context_menu(
    painter: &egui::Painter,
    viewport: egui::Rect,
    anchor: egui::Pos2,
    theme: &Theme,
    hover_pos: Option<egui::Pos2>,
    primary_click: Option<egui::Pos2>,
) -> (EditorContextAction, bool) {
    let palette = AiPalette::from_theme(theme);
    let ppp = painter.pixels_per_point().max(1.0);
    let menu_rect = editor_context_menu_rect(anchor, viewport, ppp);

    for (expand, alpha) in [(6.0, 14_u8), (3.0, 22_u8), (1.0, 30_u8)] {
        painter.rect_filled(
            menu_rect
                .expand(expand)
                .translate(egui::Vec2::new(0.0, expand * 0.4)),
            egui::CornerRadius::same(10),
            with_alpha(palette.shadow_color, alpha),
        );
    }
    painter.rect_filled(menu_rect, egui::CornerRadius::same(9), palette.elevated_bg);
    painter.rect_stroke(
        menu_rect,
        egui::CornerRadius::same(9),
        egui::Stroke::new(1.0 / ppp, palette.border_strong),
        egui::StrokeKind::Inside,
    );

    let ai_rows: [(&str, &str, IconPaintFn, EditorContextAction, bool); 6] = [
        (
            "AI Code Assist...",
            "Ctrl+K",
            paint_sparkle_icon,
            EditorContextAction::OpenCodeAssist,
            true,
        ),
        (
            "Send to AI Team",
            "Ctrl+Shift+L",
            paint_send_icon,
            EditorContextAction::SendToAiTeam,
            false,
        ),
        (
            "AI Team Panel",
            "Ctrl+Shift+A",
            paint_ai_team_icon,
            EditorContextAction::ToggleAiTeam,
            false,
        ),
        (
            "Local Skills Browser",
            ":Skills",
            paint_skill_icon,
            EditorContextAction::OpenLocalSkills,
            false,
        ),
        (
            "AI & Assist Settings...",
            "Ctrl+,",
            paint_settings_icon,
            EditorContextAction::OpenAiSettings,
            false,
        ),
        (
            "Trigger Inline AI",
            "Alt+\\",
            paint_sparkle_icon,
            EditorContextAction::TriggerInlineAssist,
            false,
        ),
    ];

    let edit_rows: [(&str, &str, IconPaintFn, EditorContextAction, bool); 3] = [
        (
            "Copy",
            "Ctrl+C",
            paint_copy_icon,
            EditorContextAction::Copy,
            false,
        ),
        (
            "Paste",
            "Ctrl+V",
            paint_insert_icon,
            EditorContextAction::Paste,
            false,
        ),
        (
            "Command Palette",
            "Ctrl+Shift+P",
            paint_search_icon,
            EditorContextAction::OpenCommandPalette,
            false,
        ),
    ];

    let mut action = EditorContextAction::None;
    let mut hovering = false;
    let mut y = menu_rect.min.y + 6.0;
    let label_font = egui::FontId::proportional(12.0);
    let key_font = egui::FontId::monospace(10.0);

    let mut paint_row = |y_pos: f32,
                         label: &str,
                         shortcut: &str,
                         icon_fn: IconPaintFn,
                         row_act: EditorContextAction,
                         highlight_accent: bool| {
        let row_rect = snap_rect_to_pixels(
            egui::Rect::from_min_size(
                egui::Pos2::new(menu_rect.min.x + 5.0, y_pos),
                egui::Vec2::new(menu_rect.width() - 10.0, CONTEXT_MENU_ROW_H),
            ),
            ppp,
        );
        let row_hov = hover_pos.is_some_and(|p| row_rect.contains(p));
        if row_hov {
            hovering = true;
            painter.rect_filled(row_rect, egui::CornerRadius::same(6), palette.hover_bg);
        }
        let icon_col = if highlight_accent || row_hov {
            palette.accent_fg
        } else {
            palette.text_secondary
        };
        let text_col = if highlight_accent {
            palette.accent_fg
        } else {
            palette.text_primary
        };
        let icon_rect = egui::Rect::from_center_size(
            egui::Pos2::new(row_rect.min.x + 14.0, row_rect.center().y),
            egui::Vec2::splat(14.0),
        );
        icon_fn(painter, icon_rect, icon_col);
        painter.text(
            egui::Pos2::new(row_rect.min.x + 28.0, row_rect.center().y),
            egui::Align2::LEFT_CENTER,
            label,
            label_font.clone(),
            text_col,
        );
        painter.text(
            egui::Pos2::new(row_rect.max.x - 8.0, row_rect.center().y),
            egui::Align2::RIGHT_CENTER,
            shortcut,
            key_font.clone(),
            palette.text_muted,
        );
        if primary_click.is_some_and(|p| row_rect.contains(p)) {
            action = row_act;
        }
    };

    for (label, shortcut, icon_fn, row_act, accent) in ai_rows {
        paint_row(y, label, shortcut, icon_fn, row_act, accent);
        y += CONTEXT_MENU_ROW_H;
    }

    let sep_y = snap_to_pixel(y + 4.0, ppp);
    painter.hline(
        (menu_rect.min.x + 10.0)..=(menu_rect.max.x - 10.0),
        sep_y,
        egui::Stroke::new(1.0 / ppp, palette.border),
    );
    y += 9.0;

    for (label, shortcut, icon_fn, row_act, accent) in edit_rows {
        paint_row(y, label, shortcut, icon_fn, row_act, accent);
        y += CONTEXT_MENU_ROW_H;
    }

    if action == EditorContextAction::None && primary_click.is_some_and(|p| !menu_rect.contains(p))
    {
        action = EditorContextAction::Close;
    }

    (action, hovering)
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
    workspace_root: PathBuf,
    watcher: Option<FileWatcher>,
    watched_paths: Vec<PathBuf>,
    known_buffers: HashMap<BufferId, Option<PathBuf>>,
    last_title: String,
    last_egui_visuals_theme: Option<String>,
    worker_pool: Option<Arc<UiWorkerPool>>,
    syntax_worker: Option<SyntaxWorker>,
    sidebar_pool_bound: bool,
    io_tx: mpsc::Sender<EditorIoOutcome>,
    io_rx: mpsc::Receiver<EditorIoOutcome>,
    runcode_tx: mpsc::Sender<Result<String, String>>,
    runcode_rx: mpsc::Receiver<Result<String, String>>,
    search_generation: Arc<AtomicU64>,
    sidebar: FileSidebar,
    sidebar_open: bool,
    active_modal: ActiveModal,
    settings_tab: SettingsTab,
    ai_settings: AiSettingsState,
    extensions: ExtensionsPanel,
    copilot: CopilotClient,
    code_assist: CodeAssistController,
    ai_team: AiTeamController,
    staged_diffs: Arc<RwLock<StagedDiffStore>>,
    single_agent_stop: Arc<StopController>,
    local_inline_suggestion: Option<CopilotSuggestion>,
    local_inline_pending: Option<(BufferId, u64, Position, Instant)>,
    local_inline_requested_key: Option<(BufferId, u64, Position)>,
    last_cursor_anchor: egui::Pos2,
    editor_context_menu: Option<egui::Pos2>,
    completions: Vec<CompletionItem>,
    completion_idx: usize,
    completion_dismissed: Option<(BufferId, u64, Position)>,
    /// Cache key `(buffer, version, cursor, mode)` of the last computed completion list.
    completions_key: Option<(BufferId, u64, Position, Mode)>,
    is_maximized: bool,
    dragging_scrollbar: Option<WindowId>,
    dragging_selection: Option<(WindowId, Position)>,
    metrics_cache: Option<(u32, u32, GridMetrics)>,
    highlight_cache: LruCache<WindowId, CachedHighlights>,
}

impl VimrsApp {
    /// Creates a new [`VimrsApp`] wrapping an already-initialized [`Editor`].
    #[must_use]
    pub fn new(mut editor: Editor) -> Self {
        let workspace_root = editor
            .buffers()
            .iter()
            .find_map(|b| b.path().and_then(|p| p.parent()).map(PathBuf::from))
            .filter(|p| !p.as_os_str().is_empty())
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."));

        // Route all heavy Editor file I/O, search, substitute, config, and theme operations to UiWorkerPool.
        editor.set_async_io_deferred(true);

        let worker_pool = UiWorkerPool::new().ok().map(Arc::new);
        let syntax_worker = worker_pool.as_ref().map(|p| SyntaxWorker::new(Arc::clone(p)));
        let (io_tx, io_rx) = mpsc::channel(IO_CHANNEL_CAP);
        let (runcode_tx, runcode_rx) = mpsc::channel(16);

        let security_policy = editor.config().security_policy();
        let enterprise_config = editor.config().enterprise.clone();
        let staged_diffs = Arc::new(RwLock::new(StagedDiffStore::new()));
        let single_agent_stop = Arc::new(StopController::new());

        let mut ai_team = if let Some(pool) = &worker_pool {
            AiTeamController::new_with_pool(workspace_root.clone(), Arc::clone(pool))
        } else {
            AiTeamController::new(workspace_root.clone())
        };
        ai_team.set_docked(editor.config().editor.ai_drawer_docked);
        ai_team.set_drawer_width(editor.config().editor.ai_drawer_width);
        ai_team.set_auto_connect(editor.config().editor.ai_team_auto_connect);
        ai_team.set_security_and_enterprise(security_policy.clone(), enterprise_config);
        ai_team.set_staged_diffs(Arc::clone(&staged_diffs));
        ai_team.set_stop_controller(Arc::clone(&single_agent_stop));

        let mut code_assist = CodeAssistController::with_compliance(
            Some(workspace_root.clone()),
            ai_team.compliance_guard(),
        );
        code_assist.set_security_policy(Some(workspace_root.clone()), security_policy.clone());
        if let Some(pool) = &worker_pool {
            code_assist.set_worker_pool(Arc::clone(pool));
        }

        let mut extensions = ExtensionsPanel::new();
        if let Some(pool) = &worker_pool {
            extensions.set_worker_pool(Arc::clone(pool));
        }

        let mut copilot = CopilotClient::new();
        copilot.set_security_policy(Some(workspace_root.clone()), security_policy);
        if let Some(pool) = &worker_pool {
            copilot.set_worker_pool(Arc::clone(pool));
        }

        let mut ai_settings = AiSettingsState::from_editor_config(&editor.config().editor);
        code_assist.set_preferred_provider_name(ai_settings.local_cli_provider.as_deref());
        ai_settings.available_providers = code_assist.ready_provider_names();
        ai_settings.needs_api_key_providers = code_assist
            .detected_providers()
            .iter()
            .filter(|d| d.needs_api_key())
            .map(|d| d.provider.binary_name().to_owned())
            .collect();
        ai_settings.loaded_skills_count = ai_team
            .skill_registry()
            .len()
            .max(code_assist.skills_count());

        let known_buffers = editor
            .buffers()
            .iter()
            .map(|b| (b.id(), b.path().map(PathBuf::from)))
            .collect();
        let hl_cap = NonZeroUsize::new(HIGHLIGHT_CACHE_CAP).unwrap_or(NonZeroUsize::MIN);

        Self {
            editor,
            workspace_root: workspace_root.clone(),
            watcher: None,
            watched_paths: Vec::new(),
            known_buffers,
            last_title: String::new(),
            last_egui_visuals_theme: None,
            worker_pool,
            syntax_worker,
            sidebar_pool_bound: false,
            io_tx,
            io_rx,
            runcode_tx,
            runcode_rx,
            search_generation: Arc::new(AtomicU64::new(0)),
            sidebar: FileSidebar::new(workspace_root),
            sidebar_open: true,
            active_modal: ActiveModal::None,
            settings_tab: SettingsTab::Editor,
            ai_settings,
            extensions,
            copilot,
            code_assist,
            ai_team,
            staged_diffs,
            single_agent_stop,
            local_inline_suggestion: None,
            local_inline_pending: None,
            local_inline_requested_key: None,
            last_cursor_anchor: egui::Pos2::new(140.0, 120.0),
            editor_context_menu: None,
            completions: Vec::new(),
            completion_idx: 0,
            completion_dismissed: None,
            completions_key: None,
            is_maximized: false,
            dragging_scrollbar: None,
            dragging_selection: None,
            metrics_cache: None,
            highlight_cache: LruCache::new(hl_cap),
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
        let startup_workspace = files
            .first()
            .and_then(|p| if p.is_dir() { Some(p.clone()) } else { p.parent().map(Path::to_path_buf) })
            .or_else(|| std::env::current_dir().ok());
        let mut config = Config::load_layered(startup_workspace.as_deref());
        let has_user_or_project_config = Config::default_path().is_some_and(|p| p.exists())
            || startup_workspace
                .as_deref()
                .and_then(Config::discover_project_config)
                .is_some();
        if has_user_or_project_config {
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

    fn spans_for_window(
        &mut self,
        win_id: WindowId,
        visible_rows: usize,
        ctx: &egui::Context,
    ) -> Arc<Vec<Span>> {
        let meta = self
            .editor
            .windows()
            .iter()
            .find(|w| w.id == win_id)
            .and_then(|w| {
                let buf = self.editor.buffer(w.buffer_id)?;
                Some((w.buffer_id, buf.version(), w.scroll_line))
            });
        let Some((buffer_id, version, scroll_line)) = meta else {
            return Arc::new(Vec::new());
        };

        if let Some(cached) = self.highlight_cache.get(&win_id) {
            if cached.buffer_id == buffer_id
                && cached.version == version
                && cached.scroll_line == scroll_line
                && cached.visible_rows == visible_rows
            {
                return Arc::clone(&cached.spans);
            }
        }

        // Fast non-blocking check (PlainText, lexical languages, oversized files, synced trees).
        if let Some(spans) = self.editor.highlights_for_window_cached_only(win_id) {
            let arc = Arc::new(spans);
            self.highlight_cache.put(
                win_id,
                CachedHighlights {
                    buffer_id,
                    version,
                    scroll_line,
                    visible_rows,
                    spans: Arc::clone(&arc),
                },
            );
            return arc;
        }

        // Schedule off-thread debounced Tree-sitter parse + return instant visible-rows lexical fallback.
        if let (Some(sw), Some(buf)) = (self.syntax_worker.as_mut(), self.editor.buffer(buffer_id))
        {
            let lang = buf
                .path()
                .map_or(LanguageId::PlainText, LanguageId::from_path);
            sw.schedule(win_id, buf, lang, scroll_line, visible_rows, ctx);
        }

        let provisional = Arc::new(self.editor.visible_lexical_fallback(win_id));
        self.highlight_cache.put(
            win_id,
            CachedHighlights {
                buffer_id,
                version,
                scroll_line,
                visible_rows,
                spans: Arc::clone(&provisional),
            },
        );
        provisional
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
        if next != ActiveModal::None {
            self.editor_context_menu = None;
            self.ai_team.drawer_focused = false;
            self.ai_team.team_switcher_open = false;
            self.ai_team.menu_open = false;
        }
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
            SettingsAction::ToggleAutocomplete => self.editor.toggle_autocomplete(),
            SettingsAction::ToggleCopilot => {
                self.editor.toggle_copilot();
                self.ai_settings.copilot_lsp = self.editor.config().editor.copilot_enabled;
                if !self.ai_settings.copilot_lsp {
                    self.copilot.dismiss();
                }
            }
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
                if self.editor.reload_config() {
                    self.apply_ai_prefs_from_editor_config();
                }
            }
            SettingsAction::SaveConfig => {
                self.sync_ai_prefs_to_editor_config();
                let _ = self.editor.save_config();
            }
        }
    }

    fn sync_ai_prefs_to_editor_config(&mut self) {
        let drawer_w = self.ai_team.preferred_drawer_width();
        let drawer_docked = self.ai_team.is_docked();
        let cfg = self.editor.editor_config_mut();
        cfg.ai_drawer_width = drawer_w;
        cfg.ai_drawer_docked = drawer_docked;
        cfg.ai_inline_ghost_text = self.ai_settings.inline_ghost_text;
        cfg.ai_local_cli_provider = self.ai_settings.local_cli_provider.clone();
        cfg.ai_selection_quick_chip = self.ai_settings.selection_quick_chip;
        cfg.ai_team_auto_connect = self.ai_settings.ai_team_auto_connect;
    }

    fn apply_ai_prefs_from_editor_config(&mut self) {
        let ed_cfg = self.editor.config().editor.clone();
        let security_policy = self.editor.config().security_policy();
        let enterprise_config = self.editor.config().enterprise.clone();
        self.ai_team.set_docked(ed_cfg.ai_drawer_docked);
        self.ai_team.set_drawer_width(ed_cfg.ai_drawer_width);
        self.ai_team.set_auto_connect(ed_cfg.ai_team_auto_connect);
        self.ai_team
            .set_security_and_enterprise(security_policy.clone(), enterprise_config);
        self.code_assist
            .set_security_policy(Some(self.workspace_root.clone()), security_policy.clone());
        self.copilot
            .set_security_policy(Some(self.workspace_root.clone()), security_policy);
        self.ai_settings.inline_ghost_text = ed_cfg.ai_inline_ghost_text;
        self.ai_settings.copilot_lsp = ed_cfg.copilot_enabled;
        self.ai_settings.local_cli_provider = ed_cfg.ai_local_cli_provider.clone();
        self.ai_settings.selection_quick_chip = ed_cfg.ai_selection_quick_chip;
        self.ai_settings.ai_team_auto_connect = ed_cfg.ai_team_auto_connect;
        self.code_assist
            .set_preferred_provider_name(ed_cfg.ai_local_cli_provider.as_deref());
        if !self.ai_settings.inline_ghost_text {
            self.clear_all_inline_suggestions();
        }
    }

    fn sync_ai_settings_snapshot(&mut self) {
        self.ai_settings.copilot_lsp = self.editor.config().editor.copilot_enabled;
        self.ai_settings.available_providers = self.code_assist.ready_provider_names();
        self.ai_settings.needs_api_key_providers = self
            .code_assist
            .detected_providers()
            .iter()
            .filter(|d| d.needs_api_key())
            .map(|d| d.provider.binary_name().to_owned())
            .collect();
        self.ai_settings.loaded_skills_count = self
            .ai_team
            .skill_registry()
            .len()
            .max(self.code_assist.skills_count());
    }

    fn apply_ai_settings_action(&mut self, act: AiSettingsAction, ctx: &egui::Context) {
        match act {
            AiSettingsAction::SelectTab(tab) => {
                self.settings_tab = tab;
            }
            AiSettingsAction::ToggleInlineGhostText => {
                self.toggle_inline_assist();
            }
            AiSettingsAction::ToggleCopilotLsp => {
                self.editor.toggle_copilot();
                self.ai_settings.copilot_lsp = self.editor.config().editor.copilot_enabled;
                if !self.ai_settings.copilot_lsp {
                    self.copilot.dismiss();
                }
            }
            AiSettingsAction::SelectLocalCliProvider(provider_opt) => {
                self.ai_settings.local_cli_provider = provider_opt.clone();
                self.code_assist
                    .set_preferred_provider_name(provider_opt.as_deref());
                self.cancel_local_inline();
                self.sync_ai_prefs_to_editor_config();
                match provider_opt {
                    Some(name) => self
                        .editor
                        .notify_info(format!("Local CLI Assist provider: {name}")),
                    None => self.editor.notify_info("Local CLI Assist provider: Auto"),
                }
            }
            AiSettingsAction::ToggleSelectionQuickChip => {
                self.ai_settings.selection_quick_chip = !self.ai_settings.selection_quick_chip;
                self.sync_ai_prefs_to_editor_config();
                let state = if self.ai_settings.selection_quick_chip {
                    "On"
                } else {
                    "Off"
                };
                self.editor
                    .notify_info(format!("Selection Quick Chip: {state}"));
            }
            AiSettingsAction::ToggleAiTeamAutoConnect => {
                self.ai_settings.ai_team_auto_connect = !self.ai_settings.ai_team_auto_connect;
                self.ai_team
                    .set_auto_connect(self.ai_settings.ai_team_auto_connect);
                self.sync_ai_prefs_to_editor_config();
                let state = if self.ai_settings.ai_team_auto_connect {
                    "On"
                } else {
                    "Off"
                };
                self.editor
                    .notify_info(format!("AI Team Auto-Connect: {state}"));
            }
            AiSettingsAction::ReloadLocalSkills => {
                let root = self.workspace_root.clone();
                let team_count = self.ai_team.reload_skills();
                let assist_count = self.code_assist.reload_skills(Some(&root));
                let total = team_count.max(assist_count);
                self.ai_settings.loaded_skills_count = total;
                self.editor
                    .notify_info(format!("Reloaded {total} local skill(s)"));
            }
            AiSettingsAction::OpenCodeAssist => {
                self.set_modal(ActiveModal::None, ctx);
                self.open_code_assist(self.last_cursor_anchor, ctx);
            }
            AiSettingsAction::OpenAiTeam => {
                self.set_modal(ActiveModal::None, ctx);
                if !self.ai_team.workspace_open {
                    self.ai_team.toggle();
                } else {
                    self.ai_team.drawer_focused = true;
                }
            }
            AiSettingsAction::OpenAccountsSafety => {
                self.set_modal(ActiveModal::None, ctx);
                self.ai_team.overlay = AiTeamOverlay::AccountsSafety;
            }
        }
    }

    fn open_ai_settings(&mut self, ctx: &egui::Context) {
        self.editor_context_menu = None;
        self.code_assist.close();
        self.settings_tab = SettingsTab::AiAssist;
        self.sync_ai_settings_snapshot();
        self.set_modal(ActiveModal::Settings, ctx);
    }

    fn toggle_inline_assist(&mut self) {
        self.ai_settings.inline_ghost_text = !self.ai_settings.inline_ghost_text;
        self.sync_ai_prefs_to_editor_config();
        if self.ai_settings.inline_ghost_text {
            self.editor.notify_info("Inline AI Assist: On");
        } else {
            self.clear_all_inline_suggestions();
            self.editor.notify_info("Inline AI Assist: Off");
        }
    }

    fn open_code_assist(&mut self, anchor: egui::Pos2, ctx: &egui::Context) {
        self.set_modal(ActiveModal::None, ctx);
        self.editor_context_menu = None;
        self.ai_team.menu_open = false;
        self.ai_team.drawer_focused = false;
        self.ai_team.team_switcher_open = false;
        if self.ai_team.is_expanded() {
            self.ai_team.set_docked(true);
        }
        self.completions.clear();
        self.clear_all_inline_suggestions();
        self.code_assist.open_from_editor(&self.editor, anchor);
    }

    fn send_editor_context_to_ai_team(&mut self) {
        self.editor_context_menu = None;
        let code_ctx = build_code_context_from_editor(&self.editor);
        self.ai_team.open_with_context(code_ctx);
    }

    fn apply_code_assist_action(&mut self, action: CodeAssistAction, ctx: &egui::Context) {
        match action {
            CodeAssistAction::ApplyReplace { range, text } => {
                self.clear_all_inline_suggestions();
                match self.editor.replace_range(range, &text) {
                    Ok(_) => self
                        .editor
                        .notify_info("Applied AI edit (Ctrl+Z / u to undo)"),
                    Err(err) => self.editor.notify_error(format!("AI edit failed: {err}")),
                }
            }
            CodeAssistAction::InsertBelow { line, text } => {
                self.clear_all_inline_suggestions();
                match self.editor.insert_below_line(line, &text) {
                    Ok(_) => self
                        .editor
                        .notify_info("Inserted AI code below line (Ctrl+Z / u to undo)"),
                    Err(err) => self.editor.notify_error(format!("AI insert failed: {err}")),
                }
            }
            CodeAssistAction::Copy(text) => {
                ctx.copy_text(text.clone());
                self.editor.copy_text_to_clipboard(&text);
            }
            CodeAssistAction::SendToAiTeam(code_ctx, summary) => {
                self.ai_team.open_with_context(code_ctx);
                if !summary.trim().is_empty() {
                    self.ai_team.composer_text = summary;
                    if self.ai_settings.ai_team_auto_connect {
                        self.ai_team.submit_composer(ctx);
                    }
                } else if self.ai_settings.ai_team_auto_connect {
                    self.ai_team.connect_all_members(ctx);
                }
            }
        }
    }

    fn apply_ai_team_action(&mut self, action: AiTeamAction, ctx: &egui::Context) {
        match action {
            AiTeamAction::InsertCode(code) => {
                self.clear_all_inline_suggestions();
                self.editor.insert_text_at_cursor(&code);
                self.editor
                    .notify_info("Inserted code from AI Team (Ctrl+Z / u to undo)");
            }
            AiTeamAction::OpenFile(path) => match self.editor.open_file(&path) {
                Ok(_) => {
                    self.ai_team.drawer_focused = false;
                    if self.ai_team.is_expanded() {
                        self.ai_team.set_docked(true);
                    }
                }
                Err(err) => self.editor.notify_error(format!("Open file failed: {err}")),
            },
            AiTeamAction::OpenCodeAssist => {
                self.open_code_assist(self.last_cursor_anchor, ctx);
            }
            AiTeamAction::OpenSettings => {
                self.open_ai_settings(ctx);
            }
            AiTeamAction::SendSelectionToTeam => {
                self.send_editor_context_to_ai_team();
            }
        }
    }

    fn apply_editor_context_action(&mut self, act: EditorContextAction, ctx: &egui::Context) {
        match act {
            EditorContextAction::None => {}
            EditorContextAction::Close => {
                self.editor_context_menu = None;
            }
            EditorContextAction::OpenCodeAssist => {
                let anchor = self.editor_context_menu.unwrap_or(self.last_cursor_anchor);
                self.open_code_assist(anchor, ctx);
            }
            EditorContextAction::SendToAiTeam => {
                self.send_editor_context_to_ai_team();
            }
            EditorContextAction::ToggleAiTeam => {
                self.editor_context_menu = None;
                self.ai_team.toggle();
            }
            EditorContextAction::OpenLocalSkills => {
                self.editor_context_menu = None;
                self.ai_team.open_skills_tab();
            }
            EditorContextAction::OpenAiSettings => {
                self.open_ai_settings(ctx);
            }
            EditorContextAction::TriggerInlineAssist => {
                self.editor_context_menu = None;
                self.trigger_inline_assist(ctx);
            }
            EditorContextAction::Copy => {
                self.editor_context_menu = None;
                self.editor.copy_selection();
            }
            EditorContextAction::Paste => {
                self.editor_context_menu = None;
                self.editor.paste_clipboard();
            }
            EditorContextAction::OpenCommandPalette => {
                self.editor_context_menu = None;
                self.editor.open_command_prompt();
            }
        }
    }

    fn cancel_local_inline(&mut self) {
        self.code_assist.cancel_inline();
        self.local_inline_suggestion = None;
        self.local_inline_pending = None;
    }

    fn clear_all_inline_suggestions(&mut self) {
        self.copilot.dismiss();
        self.cancel_local_inline();
    }

    fn is_copilot_ready_or_busy(&self) -> bool {
        self.editor.config().editor.copilot_enabled
            && matches!(
                self.copilot.status(),
                CopilotStatus::Ready(_) | CopilotStatus::Thinking | CopilotStatus::Starting
            )
    }

    fn active_inline_suggestion(
        &self,
        buffer_id: BufferId,
        version: u64,
        cursor: Position,
    ) -> Option<&CopilotSuggestion> {
        if !self.ai_settings.inline_ghost_text {
            return None;
        }
        if self.editor.config().editor.copilot_enabled {
            if let Some(sug) = self.copilot.active_suggestion(buffer_id, version, cursor) {
                return Some(sug);
            }
        }
        self.local_inline_suggestion
            .as_ref()
            .filter(|s| s.buffer_id == buffer_id && s.version == version && s.cursor == cursor)
    }

    fn accept_inline_next_word(
        &mut self,
        buffer_id: BufferId,
        version: u64,
        cursor: Position,
    ) -> bool {
        if self.editor.config().editor.copilot_enabled
            && self
                .copilot
                .active_suggestion(buffer_id, version, cursor)
                .is_some()
        {
            if let Some(chunk) = self.copilot.accept_next_word() {
                self.editor.insert_text_at_cursor(&chunk);
                let new_buf = self.editor.active_buffer();
                let new_pos = self.editor.active_window().cursor.pos;
                self.copilot
                    .reanchor_suggestion(new_buf.id(), new_buf.version(), new_pos);
                return true;
            }
        }

        let matches_local = self.local_inline_suggestion.as_ref().is_some_and(|s| {
            s.buffer_id == buffer_id && s.version == version && s.cursor == cursor
        });
        if matches_local {
            let chunk = self
                .local_inline_suggestion
                .as_mut()
                .and_then(CopilotSuggestion::take_next_word);
            if let Some(word) = chunk {
                if self
                    .local_inline_suggestion
                    .as_ref()
                    .is_some_and(|s| s.insert_text.is_empty())
                {
                    self.local_inline_suggestion = None;
                }
                self.editor.insert_text_at_cursor(&word);
                let new_buf = self.editor.active_buffer();
                let new_pos = self.editor.active_window().cursor.pos;
                if let Some(rem) = self.local_inline_suggestion.as_mut() {
                    if rem.buffer_id == new_buf.id() {
                        rem.version = new_buf.version();
                        rem.cursor = new_pos;
                    }
                }
                self.local_inline_requested_key = Some((new_buf.id(), new_buf.version(), new_pos));
                return true;
            }
        }

        false
    }

    fn poll_local_inline_result(&mut self) {
        let Some(result) = self.code_assist.poll_inline_result() else {
            return;
        };
        if !self.ai_settings.inline_ghost_text || self.code_assist.is_open() {
            return;
        }
        let buf = self.editor.active_buffer();
        let cur_state = (
            buf.id(),
            buf.version(),
            self.editor.active_window().cursor.pos,
        );
        if self.local_inline_requested_key == Some(cur_state) {
            self.local_inline_suggestion = CopilotSuggestion::from_insert_text(
                cur_state.0,
                cur_state.1,
                cur_state.2,
                result.insert_text,
            );
        }
    }

    fn trigger_local_inline_now(&mut self, ctx: &egui::Context) -> bool {
        if !self.ai_settings.inline_ghost_text
            || self.code_assist.is_open()
            || self.code_assist.active_provider().is_none()
        {
            return false;
        }
        let buf = self.editor.active_buffer();
        let cur_state = (
            buf.id(),
            buf.version(),
            self.editor.active_window().cursor.pos,
        );
        self.local_inline_pending = None;
        self.local_inline_suggestion = None;
        self.local_inline_requested_key = Some(cur_state);
        let code_ctx = build_code_context_from_editor(&self.editor);
        if self
            .code_assist
            .request_inline(code_ctx, Some(ctx))
            .is_some()
        {
            ctx.request_repaint_after(Duration::from_millis(50));
            true
        } else {
            false
        }
    }

    fn trigger_inline_assist(&mut self, ctx: &egui::Context) {
        if !self.ai_settings.inline_ghost_text {
            self.editor
                .notify_info("Inline AI Assist is disabled (enable in Settings -> AI & Assist)");
            return;
        }
        if self.is_copilot_ready_or_busy() {
            let lang = self.editor.active_language();
            let ts = self.editor.config().editor.tabstop;
            let et = self.editor.config().editor.expandtab;
            let cpos = self.editor.active_window().cursor.pos;
            let buf = self.editor.active_buffer();
            self.copilot.schedule_if_needed(buf, cpos, lang, ts, et, ctx);
        } else if !self.trigger_local_inline_now(ctx) {
            self.editor.notify_info(
                "No inline AI provider available (install Copilot LSP or an official local CLI)",
            );
        }
    }

    fn advance_local_inline_fallback(
        &mut self,
        cur_state: (BufferId, u64, Position),
        buffer_edited: bool,
        can_suggest_ai: bool,
        ctx: &egui::Context,
    ) {
        // Drop stale local suggestion whenever buffer/cursor moves away from its anchor.
        if self
            .local_inline_suggestion
            .as_ref()
            .is_some_and(|s| (s.buffer_id, s.version, s.cursor) != cur_state)
        {
            self.local_inline_suggestion = None;
        }

        let copilot_ready = self.is_copilot_ready_or_busy();
        let fallback_eligible =
            can_suggest_ai && !copilot_ready && self.code_assist.active_provider().is_some();

        if !fallback_eligible {
            if self.local_inline_pending.is_some() || self.code_assist.is_inline_thinking() {
                self.cancel_local_inline();
            }
            return;
        }

        // Cancel in-flight request if the cursor or buffer changed since it was dispatched.
        if self.code_assist.is_inline_thinking()
            && self.local_inline_requested_key != Some(cur_state)
        {
            self.code_assist.cancel_inline();
        }

        if buffer_edited {
            self.code_assist.cancel_inline();
            self.local_inline_suggestion = None;
            let ready_at = Instant::now() + LOCAL_INLINE_DEBOUNCE;
            self.local_inline_pending = Some((cur_state.0, cur_state.1, cur_state.2, ready_at));
            ctx.request_repaint_after(LOCAL_INLINE_DEBOUNCE);
            return;
        }

        if let Some((bid, bver, cpos, ready_at)) = self.local_inline_pending {
            if (bid, bver, cpos) != cur_state {
                self.local_inline_pending = None;
                return;
            }
            let now = Instant::now();
            if now >= ready_at {
                let _ = self.trigger_local_inline_now(ctx);
            } else {
                ctx.request_repaint_after(ready_at.saturating_duration_since(now));
            }
        }
    }

    fn multiline_selection_anchor(
        &self,
        layouts: &[(WindowId, WindowLayout)],
        metrics: GridMetrics,
    ) -> Option<egui::Pos2> {
        if !self.ai_settings.selection_quick_chip {
            return None;
        }
        let range = self.editor.selected_range()?;
        let start_line = range.start.line;
        let end_line = if range.end.col_grapheme == 0 && range.end.line > range.start.line {
            range.end.line.saturating_sub(1)
        } else {
            range.end.line
        };
        if end_line <= start_line {
            return None;
        }
        let active_id = self.editor.active_window_id();
        let (_, layout) = layouts.iter().find(|(id, _)| *id == active_id)?;
        let win = self.editor.active_window();
        let vis_end = win.scroll_line.saturating_add(layout.visible_rows);
        if end_line < win.scroll_line || start_line >= vis_end {
            return None;
        }
        let vis_line = start_line.max(win.scroll_line);
        let row = vis_line.saturating_sub(win.scroll_line);
        let col = if vis_line == start_line {
            range.start.col_grapheme.saturating_sub(win.scroll_col)
        } else {
            0
        };
        Some(egui::Pos2::new(
            layout.text_rect.min.x + col as f32 * metrics.cell_width,
            layout.text_rect.min.y + row as f32 * metrics.cell_height,
        ))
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
            GuiShortcut::OpenCommandPalette => {
                self.ai_team.drawer_focused = false;
                ctx.memory_mut(|m| {
                    if let Some(id) = m.focused() {
                        m.surrender_focus(id);
                    }
                });
                self.editor.open_command_prompt();
            }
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
            GuiShortcut::OpenCodeAssist => {
                if self.code_assist.is_open() {
                    self.code_assist.close();
                } else {
                    self.open_code_assist(self.last_cursor_anchor, ctx);
                }
            }
            GuiShortcut::ToggleAiTeam => {
                self.editor_context_menu = None;
                self.ai_team.toggle();
            }
            GuiShortcut::SendToAiTeam => {
                self.send_editor_context_to_ai_team();
            }
            GuiShortcut::TriggerInlineAssist => {
                self.trigger_inline_assist(ctx);
            }
            GuiShortcut::AcceptDiffHunk => {
                self.accept_active_buffer_hunk_near_cursor(ctx);
            }
            GuiShortcut::RejectDiffHunk => {
                self.reject_active_buffer_hunk_near_cursor();
            }
            GuiShortcut::AcceptAllDiffs => {
                self.accept_all_staged_diffs(ctx);
            }
            GuiShortcut::RejectAllDiffs => {
                let has_staged = !self
                    .staged_diffs
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .is_empty();
                if has_staged {
                    self.reject_all_staged_diffs();
                } else {
                    let _ = self.editor.new_scratch_buffer();
                }
            }
            GuiShortcut::NextDiffHunk => {
                self.jump_staged_hunk(true);
            }
            GuiShortcut::PrevDiffHunk => {
                self.jump_staged_hunk(false);
            }
        }
    }

    fn is_any_agent_task_active(&self) -> bool {
        self.ai_team.is_task_running() || self.code_assist.is_busy()
    }

    fn live_telemetry_snapshot(&self) -> AgentTelemetrySnapshot {
        self.ai_team.live_telemetry()
    }

    fn abort_active_agent_task(&mut self) {
        self.single_agent_stop.stop_all();
        self.ai_team.stop_all();
        self.code_assist.cancel_inline();
        if self.code_assist.is_busy() {
            self.code_assist.close();
        }
        self.editor.notify_info("Aborted active AI agent task");
    }

    fn persist_approved_file_atomic(&mut self, path: PathBuf, content: String, ctx: &egui::Context) {
        if let Some(w) = &mut self.watcher {
            w.mark_internal_write(&path);
        }
        if let Some(pool) = &self.worker_pool {
            let wake = ctx.clone();
            let repo_map = self.ai_team.repo_map();
            let ws_root = self.workspace_root.clone();
            let policy = self.editor.config().security_policy();
            pool.spawn_blocking_io_supervised("atomic-diff-commit", move || {
                match atomic_write_text_file(&path, &content) {
                    Ok(()) => {
                        let _ = repo_map.on_file_modified(&ws_root, &path, None, &policy);
                    }
                    Err(err) => {
                        tracing::error!(path = %path.display(), error = %err, "atomic diff commit failed");
                    }
                }
                wake.request_repaint();
            });
        } else if let Err(err) = atomic_write_text_file(&path, &content) {
            self.editor
                .notify_error(format!("Failed to write accepted diff: {err}"));
        } else {
            self.ai_team.notify_file_modified(path);
        }
    }

    fn accept_staged_hunk(&mut self, path: &Path, hunk_id: u64, ctx: &egui::Context) {
        let outcome = {
            let mut store = self
                .staged_diffs
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            store.accept_hunk(path, hunk_id)
        };
        match outcome {
            Ok(res) => {
                if let Some(committed) = res.committed_text {
                    let _ = self.editor.replace_buffer_text_by_path(&res.path, &committed);
                    if res.remaining_hunks == 0 {
                        self.persist_approved_file_atomic(res.path.clone(), committed, ctx);
                        self.editor.notify_info(format!(
                            "Accepted final hunk in {} (saved atomically)",
                            res.display_path
                        ));
                    } else {
                        self.editor.notify_info(format!(
                            "Accepted hunk in {} ({} remaining)",
                            res.display_path, res.remaining_hunks
                        ));
                    }
                }
            }
            Err(err) => self.editor.notify_error(err.to_string()),
        }
    }

    fn reject_staged_hunk(&mut self, path: &Path, hunk_id: u64) {
        let outcome = {
            let mut store = self
                .staged_diffs
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            store.reject_hunk(path, hunk_id)
        };
        match outcome {
            Ok(res) => {
                self.editor.notify_info(format!(
                    "Rejected hunk in {} ({} remaining)",
                    res.display_path, res.remaining_hunks
                ));
            }
            Err(err) => self.editor.notify_error(err.to_string()),
        }
    }

    fn accept_active_buffer_hunk_near_cursor(&mut self, ctx: &egui::Context) {
        let Some(path) = self.editor.active_buffer().path().map(Path::to_path_buf) else {
            return;
        };
        let cursor_line = self.editor.active_window().cursor.pos.line;
        let target = {
            let store = self
                .staged_diffs
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            store
                .get(&path)
                .and_then(|f| f.hunk_near_line(cursor_line).map(|h| (f.path.clone(), h.id)))
        };
        if let Some((file_path, hunk_id)) = target {
            self.accept_staged_hunk(&file_path, hunk_id, ctx);
        }
    }

    fn reject_active_buffer_hunk_near_cursor(&mut self) {
        let Some(path) = self.editor.active_buffer().path().map(Path::to_path_buf) else {
            return;
        };
        let cursor_line = self.editor.active_window().cursor.pos.line;
        let target = {
            let store = self
                .staged_diffs
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            store
                .get(&path)
                .and_then(|f| f.hunk_near_line(cursor_line).map(|h| (f.path.clone(), h.id)))
        };
        if let Some((file_path, hunk_id)) = target {
            self.reject_staged_hunk(&file_path, hunk_id);
        }
    }

    fn accept_all_staged_diffs(&mut self, ctx: &egui::Context) {
        let approved = {
            let mut store = self
                .staged_diffs
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            store.accept_all_files()
        };
        if approved.is_empty() {
            return;
        }
        let count = approved.len();
        for edit in approved {
            let _ = self
                .editor
                .replace_buffer_text_by_path(&edit.path, &edit.content);
            self.persist_approved_file_atomic(edit.path, edit.content, ctx);
        }
        self.editor.notify_info(format!(
            "Accepted all staged diffs ({count} file{}) atomically",
            if count == 1 { "" } else { "s" }
        ));
    }

    fn reject_all_staged_diffs(&mut self) {
        let count = {
            let mut store = self
                .staged_diffs
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            store.reject_all_files()
        };
        if count > 0 {
            self.editor.notify_info(format!(
                "Rejected and rolled back all staged diffs ({count} file{})",
                if count == 1 { "" } else { "s" }
            ));
        }
    }

    fn jump_staged_hunk(&mut self, forward: bool) {
        let Some(path) = self.editor.active_buffer().path().map(Path::to_path_buf) else {
            return;
        };
        let cursor_line = self.editor.active_window().cursor.pos.line;
        let next_line = {
            let store = self
                .staged_diffs
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            store.get(&path).and_then(|file| {
                if file.hunks.is_empty() {
                    return None;
                }
                if forward {
                    file.hunks
                        .iter()
                        .find(|h| h.old_start_line > cursor_line)
                        .or_else(|| file.hunks.first())
                        .map(|h| h.old_start_line)
                } else {
                    file.hunks
                        .iter()
                        .rev()
                        .find(|h| h.old_start_line < cursor_line)
                        .or_else(|| file.hunks.last())
                        .map(|h| h.old_start_line)
                }
            })
        };
        if let Some(line) = next_line {
            let win_id = self.editor.active_window_id();
            self.editor.set_cursor_in_window(win_id, Position::new(line, 0));
        }
    }

    fn sync_watched_buffers(&mut self) {
        let current_buffers: HashMap<BufferId, Option<PathBuf>> = self
            .editor
            .buffers()
            .iter()
            .map(|b| (b.id(), b.path().map(PathBuf::from)))
            .collect();

        // Notify Copilot (textDocument/didClose), AI Team LSP diagnostics cache, and SyntaxWorker when buffers close.
        for (old_id, old_path) in &self.known_buffers {
            if !current_buffers.contains_key(old_id) {
                self.copilot.close_buffer(*old_id, old_path.as_deref());
                if let Some(path) = old_path.as_deref() {
                    self.ai_team.clear_lsp_diagnostics(path);
                }
                if let Some(sw) = &mut self.syntax_worker {
                    sw.invalidate_buffer(*old_id);
                }
            }
        }
        self.known_buffers = current_buffers;

        let Some(watcher) = self.watcher.as_mut() else {
            return;
        };
        let buffer_paths: Vec<PathBuf> = self
            .known_buffers
            .values()
            .filter_map(Clone::clone)
            .collect();
        let open_set: HashSet<&PathBuf> = buffer_paths.iter().collect();

        self.watched_paths.retain(|p| open_set.contains(p));
        watcher.prune_to_open_paths(&buffer_paths);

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

    fn poll_file_watcher(&mut self, ctx: &egui::Context) {
        self.sync_watched_buffers();
        let changed_paths = match self.watcher.as_mut() {
            Some(watcher) => watcher.drain_changed_paths(),
            None => return,
        };
        if changed_paths.is_empty() {
            return;
        }
        for path in changed_paths {
            // Incrementally refresh or evict `path` inside WorkspaceRepoMap off the UI thread
            // (`notify_file_modified` checks `path.exists()` inside the worker and evicts removed paths).
            self.ai_team.notify_file_modified(path.clone());

            let is_clean_open = self.editor.buffers().iter().any(|b| {
                !b.is_dirty()
                    && b.path().is_some_and(|p| {
                        p == path
                            || p.canonicalize()
                                .ok()
                                .zip(path.canonicalize().ok())
                                .is_some_and(|(a, b)| a == b)
                    })
            });
            if !is_clean_open {
                continue;
            }
            if let Some(pool) = &self.worker_pool {
                let tx = self.io_tx.clone();
                let wake = ctx.clone();
                let reload_path = path.clone();
                pool.spawn_blocking_io(move || {
                    if !reload_path.exists() {
                        return;
                    }
                    let result = read_file_streaming(&reload_path, DEFAULT_MAX_OPEN_BYTES).map(Some);
                    let _ = tx.try_send(EditorIoOutcome::ExternalReload {
                        path: reload_path,
                        result,
                    });
                    wake.request_repaint();
                });
            } else if path.exists() {
                if let Err(err) = self.editor.reload_file_if_clean(&path) {
                    tracing::warn!(
                        path = %path.display(),
                        error = %err,
                        "failed to reload externally modified file"
                    );
                }
            }
        }
    }

    fn poll_background_io(&mut self, ctx: &egui::Context) {
        self.sidebar.poll_worker();

        if let Some(pool) = &self.worker_pool {
            for failure in pool.drain_failures() {
                self.editor.notify_error(format!(
                    "Background task '{}' recovered from error: {}",
                    failure.task_name, failure.message
                ));
            }
        }

        if let Some(sw) = &mut self.syntax_worker {
            for res in sw.poll() {
                let still_matching = self.editor.windows().iter().any(|w| {
                    w.id == res.window_id
                        && w.buffer_id == res.buffer_id
                        && w.scroll_line == res.scroll_line
                        && self
                            .editor
                            .buffer(res.buffer_id)
                            .is_some_and(|b| b.version() == res.version)
                });
                if still_matching {
                    self.highlight_cache.put(
                        res.window_id,
                        CachedHighlights {
                            buffer_id: res.buffer_id,
                            version: res.version,
                            scroll_line: res.scroll_line,
                            visible_rows: res.visible_rows,
                            spans: res.spans,
                        },
                    );
                }
            }
        }

        while let Ok(outcome) = self.io_rx.try_recv() {
            match outcome {
                EditorIoOutcome::WriteComplete {
                    buffer_id,
                    saved_version,
                    dest,
                    mark_saved_on_copy,
                    close_window_after,
                    runcode_args,
                    result,
                } => {
                    if result.is_ok() {
                        if let Some(w) = &mut self.watcher {
                            w.mark_internal_write(&dest);
                        }
                        self.ai_team.notify_file_modified(dest.clone());
                    }
                    let config_reloaded = result
                        .as_ref()
                        .is_ok_and(|(_, cfg_opt)| cfg_opt.is_some());
                    self.editor.complete_async_write(
                        buffer_id,
                        saved_version,
                        dest,
                        mark_saved_on_copy,
                        close_window_after,
                        runcode_args,
                        result,
                    );
                    if config_reloaded {
                        self.apply_ai_prefs_from_editor_config();
                    }
                    if let UiPanelRequest::Runcode(args) = self.editor.take_ui_request() {
                        self.execute_runcode(&args, ctx);
                    }
                    self.sync_watched_buffers();
                }
                EditorIoOutcome::OpenComplete {
                    path,
                    force_reload,
                    result,
                } => {
                    self.editor.complete_async_open(&path, force_reload, result);
                    self.sync_watched_buffers();
                }
                EditorIoOutcome::ExternalReload { path, result } => {
                    if let Ok(Some(loaded)) = result {
                        let _ = self.editor.complete_async_reload_if_clean(&path, loaded);
                    }
                }
                EditorIoOutcome::ConfigSaved { open_after, result } => match result {
                    Ok((path, loaded_opt)) => {
                        if open_after {
                            self.editor
                                .complete_async_open(&path, false, Ok(loaded_opt));
                            self.editor
                                .notify_info(format!("Editing {} (:w auto-reloads)", path.display()));
                            self.sync_watched_buffers();
                        } else {
                            self.editor
                                .notify_info(format!("Config saved to {}", path.display()));
                        }
                    }
                    Err(err) => self.editor.notify_error(format!("Config failed: {err}")),
                },
                EditorIoOutcome::ConfigReloaded(result) => {
                    self.editor.complete_async_config_reload(result);
                    self.apply_ai_prefs_from_editor_config();
                }
                EditorIoOutcome::ThemeLoaded { name, theme } => {
                    self.editor.complete_async_theme(&name, theme);
                }
                EditorIoOutcome::SearchComplete {
                    generation,
                    buffer_id,
                    version,
                    jump_mode,
                    result,
                } => {
                    if generation == self.search_generation.load(Ordering::Acquire) {
                        match result {
                            Ok(matched) => self.editor.complete_async_search(
                                buffer_id, version, jump_mode, matched, None,
                            ),
                            Err(err) => self.editor.complete_async_search(
                                buffer_id,
                                version,
                                jump_mode,
                                None,
                                Some(err.to_string()),
                            ),
                        }
                    }
                }
                EditorIoOutcome::SubstituteComplete {
                    buffer_id,
                    version,
                    result,
                } => {
                    self.editor
                        .complete_async_substitute(buffer_id, version, result);
                }
            }
        }

        while let Ok(res) = self.runcode_rx.try_recv() {
            match res {
                Ok(msg) => self.editor.notify_info(msg),
                Err(err) => self.editor.notify_error(err),
            }
        }

        let assist_changed = self.code_assist.poll_background();
        let team_skills_changed = self.ai_team.take_skills_dirty();
        if assist_changed || team_skills_changed {
            self.sync_ai_settings_snapshot();
        }
    }

    fn dispatch_async_io_requests(&mut self, ctx: &egui::Context) {
        let requests = self.editor.take_async_io_requests();
        if requests.is_empty() {
            return;
        }
        let Some(pool) = &self.worker_pool else {
            return;
        };

        for req in requests {
            match req {
                AsyncIoRequest::WriteBuffer {
                    buffer_id,
                    path,
                    rope,
                    encoding,
                    line_ending,
                    trailing_newline,
                    saved_version,
                    mark_saved_on_copy,
                    close_window_after,
                    runcode_args,
                } => {
                    if let Some(w) = &mut self.watcher {
                        w.mark_internal_write(&path);
                    }
                    let tx = self.io_tx.clone();
                    let wake = ctx.clone();
                    let workspace_for_cfg = self.workspace_root.clone();
                    pool.spawn_blocking_io_supervised("atomic-buffer-write", move || {
                        let res = write_rope_encoded_atomic(
                            &path,
                            &rope,
                            encoding,
                            line_ending,
                            trailing_newline,
                        )
                        .map(|()| {
                            let lines = rope.len_lines().max(1);
                            let is_user_cfg = Config::default_path().is_some_and(|p| p == path);
                            let is_project_cfg = path
                                .file_name()
                                .and_then(|n| n.to_str())
                                .is_some_and(|n| n.eq_ignore_ascii_case("config.toml"))
                                && path
                                    .parent()
                                    .and_then(Path::file_name)
                                    .and_then(|n| n.to_str())
                                    .is_some_and(|n| n.eq_ignore_ascii_case(".vimrs"));
                            let reloaded = if is_user_cfg || is_project_cfg {
                                let user_path = Config::default_path();
                                let user_existing = user_path.as_deref().filter(|p| p.exists());
                                let project_path = if is_project_cfg {
                                    Some(path.clone())
                                } else {
                                    Config::discover_project_config(&workspace_for_cfg)
                                };
                                Config::load_layered_from_paths(
                                    user_existing,
                                    project_path.as_deref(),
                                )
                                .ok()
                                .map(|mut cfg| {
                                    cfg.theme = cfg.resolved_theme();
                                    cfg
                                })
                            } else {
                                None
                            };
                            (lines, reloaded)
                        })
                        .map_err(|err| err.to_string());
                        let _ = tx.try_send(EditorIoOutcome::WriteComplete {
                            buffer_id,
                            saved_version,
                            dest: path,
                            mark_saved_on_copy,
                            close_window_after,
                            runcode_args,
                            result: res,
                        });
                        wake.request_repaint();
                    });
                }
                AsyncIoRequest::OpenFile { path, force_reload } => {
                    let tx = self.io_tx.clone();
                    let wake = ctx.clone();
                    pool.spawn_blocking_io(move || {
                        let result = read_file_streaming(&path, DEFAULT_MAX_OPEN_BYTES).map(Some);
                        let _ = tx.try_send(EditorIoOutcome::OpenComplete {
                            path,
                            force_reload,
                            result,
                        });
                        wake.request_repaint();
                    });
                }
                AsyncIoRequest::SaveConfig { config, open_after } => {
                    let tx = self.io_tx.clone();
                    let wake = ctx.clone();
                    pool.spawn_blocking_io(move || {
                        let result = (|| -> Result<(PathBuf, Option<LoadedRopeFile>), String> {
                            let Some(path) = Config::default_path() else {
                                return Err("Config path unavailable".to_owned());
                            };
                            if !open_after || !path.exists() {
                                config.save_to_path(&path).map_err(|e| e.to_string())?;
                            }
                            let loaded = if open_after {
                                Some(
                                    read_file_streaming(&path, DEFAULT_MAX_OPEN_BYTES)
                                        .map_err(|e| e.to_string())?,
                                )
                            } else {
                                None
                            };
                            Ok((path, loaded))
                        })();
                        let _ = tx.try_send(EditorIoOutcome::ConfigSaved { open_after, result });
                        wake.request_repaint();
                    });
                }
                AsyncIoRequest::ReloadConfig => {
                    let tx = self.io_tx.clone();
                    let wake = ctx.clone();
                    let workspace_for_cfg = self.workspace_root.clone();
                    pool.spawn_blocking_io_supervised("reload-config", move || {
                        let res = (|| -> Result<Option<(PathBuf, Config)>, String> {
                            let user_path = Config::default_path();
                            let user_existing = user_path.as_deref().filter(|p| p.exists());
                            let project_path = Config::discover_project_config(&workspace_for_cfg);
                            if user_existing.is_none() && project_path.is_none() {
                                return Ok(None);
                            }
                            let mut loaded = Config::load_layered_from_paths(
                                user_existing,
                                project_path.as_deref(),
                            )
                            .map_err(|e| e.to_string())?;
                            loaded.theme = loaded.resolved_theme();
                            let display_path = project_path
                                .or(user_path)
                                .unwrap_or_else(|| PathBuf::from("config.toml"));
                            Ok(Some((display_path, loaded)))
                        })();
                        let _ = tx.try_send(EditorIoOutcome::ConfigReloaded(res));
                        wake.request_repaint();
                    });
                }
                AsyncIoRequest::LoadColorscheme { name } => {
                    let tx = self.io_tx.clone();
                    let wake = ctx.clone();
                    pool.spawn_blocking_io(move || {
                        let mut dirs = Vec::new();
                        if let Some(d) = Config::extensions_dir() {
                            dirs.push(d);
                        }
                        if let Some(d) = Config::vscode_extensions_dir() {
                            dirs.push(d);
                        }
                        let theme = find_installed_theme_by_name(&dirs, &name);
                        let _ = tx.try_send(EditorIoOutcome::ThemeLoaded { name, theme });
                        wake.request_repaint();
                    });
                }
                AsyncIoRequest::SearchBuffer {
                    buffer_id,
                    version,
                    rope,
                    pattern,
                    direction,
                    from,
                    reverse,
                    count,
                    jump_mode,
                } => {
                    let gen = self.search_generation.fetch_add(1, Ordering::AcqRel) + 1;
                    let shared_gen = Arc::clone(&self.search_generation);
                    let tx = self.io_tx.clone();
                    let wake = ctx.clone();
                    pool.spawn_blocking_compute(move || {
                        if gen != shared_gen.load(Ordering::Acquire) {
                            return;
                        }
                        let result = Editor::compute_search_on_rope(
                            buffer_id, rope, &pattern, direction, from, reverse, count,
                        );
                        if gen != shared_gen.load(Ordering::Acquire) {
                            return;
                        }
                        let _ = tx.try_send(EditorIoOutcome::SearchComplete {
                            generation: gen,
                            buffer_id,
                            version,
                            jump_mode,
                            result,
                        });
                        wake.request_repaint();
                    });
                }
                AsyncIoRequest::SubstituteBuffer {
                    buffer_id,
                    version,
                    rope,
                    current_line,
                    range,
                    pattern,
                    replacement,
                    flags,
                } => {
                    let tx = self.io_tx.clone();
                    let wake = ctx.clone();
                    pool.spawn_blocking_compute(move || {
                        let result = Editor::compute_substitute_on_rope(
                            buffer_id,
                            rope,
                            current_line,
                            range,
                            &pattern,
                            &replacement,
                            flags,
                        );
                        let _ = tx.try_send(EditorIoOutcome::SubstituteComplete {
                            buffer_id,
                            version,
                            result,
                        });
                        wake.request_repaint();
                    });
                }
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
        let stale: Vec<WindowId> = self
            .highlight_cache
            .iter()
            .map(|(id, _)| *id)
            .filter(|id| !layouts.iter().any(|(wid, _)| wid == id))
            .collect();
        for id in stale {
            self.highlight_cache.pop(&id);
        }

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

    fn execute_runcode(&mut self, args: &[String], ctx: &egui::Context) {
        let Some(path) = self.editor.active_buffer().path().map(PathBuf::from) else {
            self.editor
                .notify_error("Runcode: open or save a named source file first");
            return;
        };
        if let Some(pool) = &self.worker_pool {
            spawn_runcode_async(
                pool,
                path,
                args.to_vec(),
                self.runcode_tx.clone(),
                ctx.clone(),
            );
        } else {
            self.editor
                .notify_error("Runcode: shared worker pool unavailable");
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

    /// Runs a single GUI frame update against `ctx` (invoked by `eframe::App::update` and
    /// testable directly in headless `egui::Context` tests).
    fn update_ui(&mut self, ctx: &egui::Context) {
        if !self.sidebar_pool_bound {
            if let Some(pool) = &self.worker_pool {
                pool.set_wake_context(ctx.clone());
                self.sidebar.set_worker_pool(Arc::clone(pool), ctx.clone());
                self.sidebar_pool_bound = true;
            }
        }

        // 1. Drain external filesystem notifications, async I/O/syntax/sidebar/extension jobs,
        //    Copilot LSP, and local-CLI inline completion fallback results.
        self.poll_file_watcher(ctx);
        self.poll_background_io(ctx);
        let bg_ext_action = self.extensions.poll_worker();
        self.apply_extensions_action(bg_ext_action, ctx);

        if self.last_egui_visuals_theme.as_deref() != Some(self.editor.theme().name.as_str()) {
            apply_egui_theme_visuals(ctx, self.editor.theme());
            self.last_egui_visuals_theme = Some(self.editor.theme().name.clone());
        }

        let copilot_should_run =
            self.ai_settings.inline_ghost_text && self.editor.config().editor.copilot_enabled;
        self.copilot.sync_enabled(copilot_should_run, ctx);
        self.copilot
            .poll_with_buffer(Some(self.editor.active_buffer()));
        for (diag_path, diags) in self.copilot.drain_diagnostics() {
            let bridged: Vec<LspDiagnosticEntry> = diags
                .iter()
                .map(|d| LspDiagnosticEntry {
                    line: d.range.start.line.saturating_add(1),
                    col: d.range.start.col_grapheme.saturating_add(1),
                    severity: DiagnosticSeverity::Error,
                    message: d.message.clone(),
                })
                .collect();
            self.ai_team.sync_lsp_diagnostics(diag_path.clone(), bridged);
            self.editor.diagnostics_mut().set_for_path(diag_path, diags);
        }
        self.poll_local_inline_result();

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
                let pre_editor_splits_rect = compute_editor_splits_rect(
                    chrome.splits_rect,
                    self.ai_team.drawer_width(),
                    ppp,
                );

                // 2. Sync viewport metrics before handling pointer/keyboard events.
                let pre_layouts =
                    self.compute_window_layouts(pre_editor_splits_rect, metrics, ppp);

                // 3. Collect normalized GUI shortcuts, raw events, Vim KeyEvents, and pointer events.
                let current_mode = self.editor.mode();
                let is_vim_mode = self.editor.is_vim_mode();
                let cmdline_active = self.editor.cmdline().active;
                let (
                    gui_shortcuts,
                    remaining_events,
                    key_events,
                    standard_clipboard,
                    primary_click,
                    secondary_click,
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
                                egui::Event::Cut => {
                                    standard_clipboard.push(Some(String::from("\0CUT")))
                                }
                                egui::Event::Paste(text) => {
                                    standard_clipboard.push(Some(text.clone()))
                                }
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
                    let mut secondary_click = None;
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
                                button: egui::PointerButton::Secondary,
                                pressed: true,
                                ..
                            } => secondary_click = Some(pos),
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
                        secondary_click,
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
                if !primary_down || self.code_assist.is_open() {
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

                // 6. Apply high-level GUI shortcuts (when Code Assist is already open, only
                //    `Ctrl+K` toggles it so typing inside Code Assist never leaks to editor).
                let code_assist_was_open = self.code_assist.is_open();
                for sc in gui_shortcuts {
                    if !code_assist_was_open || sc == GuiShortcut::OpenCodeAssist {
                        self.apply_gui_shortcut(sc, ctx);
                    }
                }

                let modal_open = self.active_modal != ActiveModal::None;
                let code_assist_captures_input = self.code_assist.captures_keyboard();

                // Prevent editor mouse-down from clearing selection when clicking the floating
                // `AI Ctrl+K` selection quick chip.
                let clicked_selection_chip = !modal_open
                    && !code_assist_captures_input
                    && !self.editor.cmdline().active
                    && self.editor_context_menu.is_none()
                    && primary_click.is_some_and(|p| {
                        self.multiline_selection_anchor(&pre_layouts, metrics)
                            .is_some_and(|anchor| {
                                selection_chip_bounds(
                                    ui.painter(),
                                    pre_editor_splits_rect,
                                    anchor,
                                    ppp,
                                )
                                .contains(p)
                            })
                    });

                // Prevent context-menu clicks (or outside-dismiss clicks) from leaking to editor
                // (context menu is clamped strictly to `pre_editor_splits_rect` so it never slips
                // behind the docked right AI Team drawer).
                let clicked_context_menu = self.editor_context_menu.is_some_and(|anchor| {
                    let menu_rect = editor_context_menu_rect(anchor, pre_editor_splits_rect, ppp);
                    primary_click.is_some_and(|p| menu_rect.contains(p))
                });
                let dismissed_context_menu_click =
                    self.editor_context_menu.is_some() && primary_click.is_some() && !clicked_context_menu;
                if dismissed_context_menu_click {
                    self.editor_context_menu = None;
                }
                let context_menu_blocks_editor =
                    self.editor_context_menu.is_some() || dismissed_context_menu_click;

                // Clicking back inside the code editor while the docked AI Team drawer is open
                // immediately returns focus to the editor on the very first click.
                if !modal_open
                    && !code_assist_captures_input
                    && !context_menu_blocks_editor
                    && self.ai_team.is_docked()
                    && self.ai_team.workspace_open
                    && matches!(self.ai_team.overlay, AiTeamOverlay::None)
                    && primary_click.is_some_and(|p| pre_editor_splits_rect.contains(p))
                {
                    self.ai_team.drawer_focused = false;
                    self.ai_team.team_switcher_open = false;
                    self.ai_team.menu_open = false;
                }

                let ai_captures_input = self.ai_team.captures_keyboard();

                // 7. Apply mouse wheel, double-click word select, context-menu right-click,
                //    and editor-canvas clicks.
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
                } else if !code_assist_captures_input
                    && !ai_captures_input
                    && !self.ai_team.menu_open
                    && !context_menu_blocks_editor
                    && edge_resize.is_none()
                {
                    if let Some(pos) = secondary_click {
                        if pre_editor_splits_rect.contains(pos) {
                            self.editor_context_menu = Some(pos);
                        }
                    }
                    if !clicked_selection_chip {
                        if let Some(pos) = double_click {
                            if pre_editor_splits_rect.contains(pos) {
                                if let Some((win_id, target)) =
                                    self.buffer_pos_at_pointer(pos, &pre_layouts, metrics)
                                {
                                    self.editor.select_word_at(win_id, target);
                                    self.dragging_selection = None;
                                }
                            }
                        } else if let Some(pos) = primary_click {
                            if pre_editor_splits_rect.contains(pos) {
                                self.handle_mouse_click(pos, &pre_layouts, metrics, ppp);
                            }
                        }
                    }
                    let wheel_over_editor_or_sidebar = hover_pos.is_none_or(|p| {
                        pre_editor_splits_rect.contains(p)
                            || chrome.sidebar_rect.is_some_and(|sb| sb.contains(p))
                    });
                    if wheel_over_editor_or_sidebar {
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
                }

                // 8. Route keyboard & Standard clipboard events with strict priority:
                //    Code Assist -> Active Modal -> Context Menu -> AI Team -> Editor.
                let prev_buf_id = self.editor.active_buffer().id();
                let prev_buf_version = self.editor.active_buffer().version();

                if code_assist_captures_input {
                    // Handled exclusively by `self.code_assist.show(...)` below (`Esc`,
                    // `Ctrl+Enter`, `1`–`6`, prompt `TextEdit`); never leaks into editor or AI Team.
                } else if self.active_modal != ActiveModal::None {
                    match self.active_modal {
                        ActiveModal::Extensions => {
                            if self.extensions.handle_key_events(&remaining_events, ctx) {
                                self.set_modal(ActiveModal::None, ctx);
                            }
                        }
                        ActiveModal::Help => {
                            if key_events.iter().any(|k| k.code == KeyCode::Escape) {
                                self.set_modal(ActiveModal::None, ctx);
                            }
                        }
                        ActiveModal::Settings => {
                            for key in &key_events {
                                match key.code {
                                    KeyCode::Escape => {
                                        self.set_modal(ActiveModal::None, ctx);
                                        break;
                                    }
                                    KeyCode::Tab | KeyCode::Left | KeyCode::Right
                                        if !key.modifiers.ctrl && !key.modifiers.alt =>
                                    {
                                        self.settings_tab = self.settings_tab.toggle();
                                    }
                                    KeyCode::Char('1')
                                        if !key.modifiers.ctrl && !key.modifiers.alt =>
                                    {
                                        self.settings_tab = SettingsTab::Editor;
                                    }
                                    KeyCode::Char('2')
                                        if !key.modifiers.ctrl && !key.modifiers.alt =>
                                    {
                                        self.settings_tab = SettingsTab::AiAssist;
                                    }
                                    _ => {}
                                }
                            }
                        }
                        ActiveModal::None => {}
                    }
                } else if self.editor_context_menu.is_some() {
                    if key_events.iter().any(|k| k.code == KeyCode::Escape) {
                        self.editor_context_menu = None;
                    }
                } else if ai_captures_input {
                    if key_events.iter().any(|k| k.code == KeyCode::Escape) {
                        let had_autocomplete = self.ai_team.has_active_composer_autocomplete();
                        if self.ai_team.dismiss_top_layer() && had_autocomplete {
                            ctx.input_mut(|i| {
                                i.consume_key(egui::Modifiers::NONE, egui::Key::Escape);
                            });
                        }
                    }
                } else {
                    match self.active_modal {
                        ActiveModal::Extensions | ActiveModal::Help | ActiveModal::Settings => {}
                        ActiveModal::None => {
                            for clip_ev in standard_clipboard {
                                match clip_ev {
                                    None => self.editor.copy_selection(),
                                    Some(s) if s == "\0CUT" => self.editor.cut_selection(),
                                    Some(_) => self.editor.paste_clipboard(),
                                }
                            }
                            for key in key_events {
                                // Instant Ctrl+C / Esc cancellation when an AI agent loop is running.
                                if self.is_any_agent_task_active() && !self.editor.cmdline().active {
                                    let is_ctrl_c = key.modifiers.ctrl
                                        && !key.modifiers.alt
                                        && !key.modifiers.shift
                                        && key.code == KeyCode::Char('c');
                                    let is_plain_esc = key.code == KeyCode::Escape
                                        && !key.modifiers.ctrl
                                        && !key.modifiers.alt
                                        && self.completions.is_empty();
                                    if is_ctrl_c || is_plain_esc {
                                        self.abort_active_agent_task();
                                        continue;
                                    }
                                }

                                // 8a. Handle active HTML/CSS/Tailwind autocomplete popup navigation/accept.
                                if !self.completions.is_empty() && !self.editor.cmdline().active {
                                    match key.code {
                                        KeyCode::Down
                                            if !key.modifiers.ctrl && !key.modifiers.alt =>
                                        {
                                            self.completion_idx =
                                                (self.completion_idx + 1) % self.completions.len();
                                            continue;
                                        }
                                        KeyCode::Up
                                            if !key.modifiers.ctrl && !key.modifiers.alt =>
                                        {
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
                                                self.clear_all_inline_suggestions();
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

                                // 8b. Handle active AI inline ghost text (Copilot LSP or local CLI
                                //     fallback): `Tab`/`Alt+L` full accept, `Alt+→` word accept,
                                //     `Esc` dismiss.
                                if !self.editor.cmdline().active {
                                    let buf = self.editor.active_buffer();
                                    let bid = buf.id();
                                    let bver = buf.version();
                                    let cur = self.editor.active_window().cursor.pos;
                                    let active_ghost = self
                                        .active_inline_suggestion(bid, bver, cur)
                                        .cloned();
                                    if let Some(sug) = active_ghost {
                                        let accept_tab = key.code == KeyCode::Tab
                                            && !key.modifiers.ctrl
                                            && !key.modifiers.alt
                                            && !key.modifiers.shift;
                                        let accept_alt_l = key.modifiers.alt
                                            && !key.modifiers.ctrl
                                            && key.code == KeyCode::Char('l');
                                        let accept_word = key.modifiers.alt
                                            && !key.modifiers.ctrl
                                            && key.code == KeyCode::Right;
                                        if accept_tab || accept_alt_l {
                                            self.clear_all_inline_suggestions();
                                            self.editor.insert_text_at_cursor(&sug.insert_text);
                                            continue;
                                        }
                                        if accept_word
                                            && self.accept_inline_next_word(bid, bver, cur)
                                        {
                                            continue;
                                        }
                                        if key.code == KeyCode::Escape {
                                            self.clear_all_inline_suggestions();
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

                            // Refresh symbol/Web autocomplete & schedule inline AI suggestions.
                            let buf = self.editor.active_buffer();
                            let cur_state =
                                (buf.id(), buf.version(), self.editor.active_window().cursor.pos);
                            let buffer_edited =
                                cur_state.0 == prev_buf_id && cur_state.1 != prev_buf_version;
                            let completion_key = (
                                cur_state.0,
                                cur_state.1,
                                cur_state.2,
                                self.editor.mode(),
                            );
                            if self.completion_dismissed == Some(cur_state) {
                                self.completions.clear();
                                self.completions_key = Some(completion_key);
                            } else {
                                self.completion_dismissed = None;
                                if self.completions_key != Some(completion_key) {
                                    let next_items = self.editor.code_completions();
                                    if next_items.len() != self.completions.len()
                                        || next_items.first().map(|i| &i.label)
                                            != self.completions.first().map(|i| &i.label)
                                    {
                                        self.completion_idx = 0;
                                    }
                                    self.completions = next_items;
                                    self.completions_key = Some(completion_key);
                                }
                            }

                            let can_suggest_ai = self.ai_settings.inline_ghost_text
                                && !self.code_assist.is_open()
                                && !self.editor.cmdline().active
                                && self.completions.is_empty()
                                && (!self.editor.is_vim_mode()
                                    || matches!(self.editor.mode(), Mode::Insert));
                            if can_suggest_ai && self.editor.config().editor.copilot_enabled {
                                let lang = self.editor.active_language();
                                let ts = self.editor.config().editor.tabstop;
                                let et = self.editor.config().editor.expandtab;
                                let buf = self.editor.active_buffer();
                                self.copilot.schedule_if_needed(
                                    buf,
                                    cur_state.2,
                                    lang,
                                    ts,
                                    et,
                                    ctx,
                                );
                            }
                            self.advance_local_inline_fallback(
                                cur_state,
                                buffer_edited,
                                can_suggest_ai,
                                ctx,
                            );
                        }
                    }
                }

                // Honor Ex-command panel/action triggers (`:ext`, `:settings`, `:Agents`,
                // `:AgentStop`, `:Assist`, `:Skills`, `:Runcode`).
                match self.editor.take_ui_request() {
                    UiPanelRequest::None => {}
                    UiPanelRequest::OpenExtensions => self.set_modal(ActiveModal::Extensions, ctx),
                    UiPanelRequest::OpenSettings => {
                        self.sync_ai_settings_snapshot();
                        self.set_modal(ActiveModal::Settings, ctx);
                    }
                    UiPanelRequest::OpenAgents => self.ai_team.toggle_workspace(),
                    UiPanelRequest::AgentStop => self.ai_team.stop_all(),
                    UiPanelRequest::OpenCodeAssist => {
                        self.open_code_assist(self.last_cursor_anchor, ctx);
                    }
                    UiPanelRequest::OpenSkills => {
                        self.editor_context_menu = None;
                        self.ai_team.open_skills_tab();
                    }
                    UiPanelRequest::Runcode(args) => self.execute_runcode(&args, ctx),
                }

                if self.editor.should_quit() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    return;
                }

                // 9. Recompute metrics & layout after input (handles splits, font zoom, sidebar
                //    toggle, and docked AI Team drawer reflow).
                let font_size = self.editor.config().editor.font_size.max(8.0);
                let metrics = self.cached_metrics(ctx, font_size, ppp);
                let chrome = MacChromeLayout::compute(panel_rect, self.sidebar_open, ppp);
                let workspace_rect = chrome.splits_rect;
                let editor_splits_rect =
                    compute_editor_splits_rect(workspace_rect, self.ai_team.drawer_width(), ppp);
                let layouts = self.compute_window_layouts(editor_splits_rect, metrics, ppp);

                let painter = ui.painter();
                let mut cursor_icon = egui::CursorIcon::Default;
                let mut active_tooltip: Option<&'static str> = None;
                let modal_open = self.active_modal != ActiveModal::None;
                let overlay_blocks_chrome = modal_open || self.code_assist.is_open();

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
                        primary_click: if overlay_blocks_chrome || edge_resize.is_some() {
                            None
                        } else {
                            primary_click
                        },
                        secondary_click: if overlay_blocks_chrome || edge_resize.is_some() {
                            None
                        } else {
                            secondary_click
                        },
                        middle_click: if overlay_blocks_chrome {
                            None
                        } else {
                            middle_click
                        },
                        double_click: if overlay_blocks_chrome {
                            None
                        } else {
                            double_click
                        },
                        primary_pressed_pos: if overlay_blocks_chrome || edge_resize.is_some() {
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
                        code_assist_open: self.code_assist.is_open(),
                        ai_team_open: self.ai_team.is_any_ui_open(),
                        ai_team_running: self.ai_team.is_running,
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
                        if self.ai_team.is_expanded() {
                            self.ai_team.set_docked(true);
                        }
                        self.ai_team.drawer_focused = false;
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
                            self.execute_runcode(&args, ctx);
                        }
                    }
                    TopBarAction::ToggleTheme => self.toggle_theme(),
                    TopBarAction::ToggleExtensions => {
                        self.toggle_modal(ActiveModal::Extensions, ctx);
                    }
                    TopBarAction::ToggleSettings => {
                        self.sync_ai_settings_snapshot();
                        self.toggle_modal(ActiveModal::Settings, ctx);
                    }
                    TopBarAction::ToggleHelp => {
                        self.toggle_modal(ActiveModal::Help, ctx);
                    }
                    TopBarAction::OpenCodeAssist => {
                        if self.code_assist.is_open() {
                            self.code_assist.close();
                        } else {
                            self.open_code_assist(self.last_cursor_anchor, ctx);
                        }
                    }
                    TopBarAction::ToggleAiTeamDrawer => {
                        self.editor_context_menu = None;
                        self.ai_team.toggle();
                    }
                    TopBarAction::ToggleAiTeamMenu => {
                        self.editor_context_menu = None;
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
                        if overlay_blocks_chrome || edge_resize.is_some() {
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
                                tracing::warn!(
                                    path = %path.display(),
                                    error = %err,
                                    "failed to open sidebar file"
                                );
                            }
                        }
                        SidebarAction::NewFile => {
                            let _ = self.editor.new_scratch_buffer();
                        }
                    }
                }

                // 12. Paint all split editor panes using cached syntax spans (ZERO TextEdit!),
                //     followed by staged inline diff overlays for any modified files.
                let active_id = self.editor.active_window_id();
                let mut active_cursor_rect: Option<egui::Rect> = None;
                let mut inline_diff_action = InlineDiffAction::None;
                let task_active = self.is_any_agent_task_active();
                let (total_staged_files, total_staged_hunks) = {
                    let store = self
                        .staged_diffs
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    (store.staged_file_count(), store.total_pending_hunks())
                };
                let diff_click = if overlay_blocks_chrome || edge_resize.is_some() {
                    None
                } else {
                    primary_click
                };

                for &(win_id, layout) in &layouts {
                    let is_active = win_id == active_id;
                    let spans = self.spans_for_window(win_id, layout.visible_rows, ctx);
                    let cur = paint_window_with_spans(
                        painter,
                        layout.window_rect,
                        &mut self.editor,
                        win_id,
                        is_active,
                        metrics,
                        &spans,
                        hover_pos,
                    );
                    if is_active {
                        active_cursor_rect = cur;
                    }

                    if total_staged_hunks > 0 {
                        let win_meta = self.editor.windows().iter().find(|w| w.id == win_id).and_then(|w| {
                            let buf = self.editor.buffer(w.buffer_id)?;
                            let path = buf.path()?.to_path_buf();
                            Some((path, w.scroll_line, w.cursor.pos.line))
                        });
                        if let Some((buf_path, scroll_line, cursor_line)) = win_meta {
                            let staged_opt = {
                                let store = self
                                    .staged_diffs
                                    .read()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                store.get_arc(&buf_path)
                            };
                            if let Some(staged) = staged_opt {
                                let diff_resp = paint_inline_diff_overlay(
                                    painter,
                                    &InlineDiffRenderArgs {
                                        window_rect: layout.window_rect,
                                        gutter_width: layout.gutter_rect.width(),
                                        scroll_line,
                                        visible_rows: layout.visible_rows,
                                        row_height: metrics.cell_height,
                                        font_size,
                                        cursor_line,
                                        theme: self.editor.theme(),
                                        staged: staged.as_ref(),
                                        total_staged_files,
                                        total_staged_hunks,
                                        task_active,
                                        hover_pos,
                                        primary_click: diff_click,
                                    },
                                );
                                if diff_resp.hovering_clickable {
                                    cursor_icon = egui::CursorIcon::PointingHand;
                                }
                                if diff_resp.action != InlineDiffAction::None {
                                    inline_diff_action = diff_resp.action;
                                }
                            }
                        }
                    }
                }

                match inline_diff_action {
                    InlineDiffAction::None => {}
                    InlineDiffAction::AcceptHunk { path, hunk_id } => {
                        self.accept_staged_hunk(&path, hunk_id, ctx);
                    }
                    InlineDiffAction::RejectHunk { path, hunk_id } => {
                        self.reject_staged_hunk(&path, hunk_id);
                    }
                    InlineDiffAction::AcceptAll => self.accept_all_staged_diffs(ctx),
                    InlineDiffAction::RejectAll => self.reject_all_staged_diffs(),
                    InlineDiffAction::AbortTask => self.abort_active_agent_task(),
                }

                self.last_cursor_anchor = active_cursor_rect.map_or_else(
                    || {
                        egui::Pos2::new(
                            editor_splits_rect.min.x + 80.0,
                            editor_splits_rect.min.y + 48.0,
                        )
                    },
                    |r| egui::Pos2::new(r.min.x, r.max.y),
                );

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

                // 12b. Paint HTML/CSS/Tailwind autocomplete popup OR AI inline ghost text
                //      (GitHub Copilot LSP or local-CLI fallback).
                if self.active_modal == ActiveModal::None
                    && !self.code_assist.is_open()
                    && !self.editor.cmdline().active
                {
                    if let Some(cur_rect) = active_cursor_rect {
                        if !self.completions.is_empty() {
                            let (clicked_idx, ac_hov) = paint_autocomplete_popup(
                                painter,
                                editor_splits_rect,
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
                                    self.clear_all_inline_suggestions();
                                }
                            }
                        } else {
                            let buf = self.editor.active_buffer();
                            let cpos = self.editor.active_window().cursor.pos;
                            if let Some(sug) =
                                self.active_inline_suggestion(buf.id(), buf.version(), cpos)
                            {
                                let preview_lines = sug.ghost_preview_lines();
                                paint_multiline_ghost_text(
                                    painter,
                                    editor_splits_rect,
                                    cur_rect,
                                    &preview_lines,
                                    font_size,
                                    self.editor.theme(),
                                );
                            }
                        }
                    }

                    // 12c. Paint subtle floating `AI Ctrl+K` selection quick chip when enabled
                    //      in settings and a multi-line selection is visible.
                    if self.editor_context_menu.is_none() && self.completions.is_empty() {
                        if let Some(sel_anchor) =
                            self.multiline_selection_anchor(&layouts, metrics)
                        {
                            let chip_click = if ai_captures_input || edge_resize.is_some() {
                                None
                            } else {
                                primary_click
                            };
                            let (chip_clicked, chip_hov) = paint_selection_chip(
                                painter,
                                editor_splits_rect,
                                sel_anchor,
                                self.editor.theme(),
                                hover_pos,
                                chip_click,
                            );
                            if chip_hov {
                                cursor_icon = egui::CursorIcon::PointingHand;
                            }
                            if chip_clicked {
                                self.open_code_assist(sel_anchor, ctx);
                            }
                        }
                    }
                }

                // 12d. Lightweight Live Telemetry Bar (real-time step/tool/token pill + instant Abort).
                let telemetry_snap = self.live_telemetry_snapshot();
                let telemetry_click = if overlay_blocks_chrome || edge_resize.is_some() {
                    None
                } else {
                    primary_click
                };
                let telemetry_resp = paint_live_telemetry_bar(
                    painter,
                    editor_splits_rect,
                    &telemetry_snap,
                    self.editor.theme(),
                    hover_pos,
                    telemetry_click,
                );
                if telemetry_resp.hovering_clickable {
                    cursor_icon = egui::CursorIcon::PointingHand;
                }
                match telemetry_resp.action {
                    TelemetryBarAction::None => {}
                    TelemetryBarAction::AbortTask => self.abort_active_agent_task(),
                    TelemetryBarAction::AcceptAll => self.accept_all_staged_diffs(ctx),
                    TelemetryBarAction::RejectAll => self.reject_all_staged_diffs(),
                }

                // 13. Paint slim macOS status bar with unified AI Assist pill (left-click opens
                //     Code Assist `Ctrl+K`, right-click toggles inline AI assist).
                let status = self.editor.status();
                let cfg_ed = &self.editor.config().editor;
                let copilot_ready = self.ai_settings.inline_ghost_text
                    && cfg_ed.copilot_enabled
                    && matches!(self.copilot.status(), CopilotStatus::Ready(_));
                let copilot_thinking = self.ai_settings.inline_ghost_text
                    && cfg_ed.copilot_enabled
                    && matches!(
                        self.copilot.status(),
                        CopilotStatus::Thinking | CopilotStatus::Starting
                    );
                let thinking = copilot_thinking || self.code_assist.is_busy();
                let local_provider =
                    if self.ai_settings.inline_ghost_text || self.code_assist.is_busy() {
                        self.code_assist
                            .active_provider()
                            .map(OfficialProvider::binary_name)
                    } else {
                        None
                    };
                let ai_status =
                    AiAssistStatus::from_parts(copilot_ready, local_provider, thinking);
                let status_primary_click = if overlay_blocks_chrome || edge_resize.is_some() {
                    None
                } else {
                    primary_click
                };
                let status_secondary_click = if overlay_blocks_chrome || edge_resize.is_some() {
                    None
                } else {
                    secondary_click
                };
                let status_view = StatusLineView {
                    status: &status,
                    theme: self.editor.theme(),
                    font_size,
                    wrap_enabled: cfg_ed.wrap,
                    vim_mode: cfg_ed.vim_mode,
                    tabstop: cfg_ed.tabstop,
                    expandtab: cfg_ed.expandtab,
                    hover_pos,
                    primary_click: status_primary_click,
                    secondary_click: status_secondary_click,
                };
                let sb_resp = paint_statusline_with_ai(
                    painter,
                    chrome.statusline_rect,
                    &status_view,
                    ai_status,
                );
                if sb_resp.hovering_clickable {
                    cursor_icon = egui::CursorIcon::PointingHand;
                }
                if sb_resp.tooltip.is_some() {
                    active_tooltip = sb_resp.tooltip;
                }
                match sb_resp.action {
                    StatusBarAction::None => {}
                    StatusBarAction::ToggleWrap => self.editor.toggle_wrap(),
                    StatusBarAction::ToggleVimMode => self.editor.toggle_vim_mode(),
                    StatusBarAction::ToggleCopilot => {
                        self.editor.toggle_copilot();
                        self.ai_settings.copilot_lsp = self.editor.config().editor.copilot_enabled;
                    }
                    StatusBarAction::OpenCommand => self.editor.open_command_prompt(),
                }
                if let Some(ai_act) = sb_resp.ai_action {
                    match ai_act {
                        StatusBarAiAction::OpenCodeAssist => {
                            self.open_code_assist(self.last_cursor_anchor, ctx);
                        }
                        StatusBarAiAction::ToggleInlineAssist => {
                            self.toggle_inline_assist();
                        }
                    }
                }

                // 14. Paint macOS Spotlight-style command/search pill or floating status toast.
                let cmdline_cursor_rect = paint_spotlight_cmdline(
                    painter,
                    editor_splits_rect,
                    self.editor.cmdline(),
                    &status,
                    self.editor.theme(),
                    font_size,
                );

                // 15a. Poll streaming events and render floating `Ctrl+K` Code Assist palette
                //      BEFORE `ai_team.show(...)` so Code Assist strictly wins keyboard focus
                //      (Esc / Enter / 1–6 / TextEdit) while painting at `Order::Foreground`.
                let ai_theme = self.editor.theme().clone();
                let assist_bounds = if editor_splits_rect.width() < 360.0 {
                    workspace_rect
                } else {
                    editor_splits_rect
                };
                if let Some(assist_act) = self.code_assist.show(ctx, &ai_theme, assist_bounds) {
                    self.apply_code_assist_action(assist_act, ctx);
                }
                self.poll_local_inline_result();

                // 15b. Render docked right AI Team drawer / expanded workspace, Local Skills tab,
                //      top dropdown menu, and AI Team modal sheets (`Order::Middle`).
                if let Some(ai_team_act) = self.ai_team.show(
                    ctx,
                    workspace_rect,
                    top_resp.ai_team_btn_rect,
                    &ai_theme,
                ) {
                    self.apply_ai_team_action(ai_team_act, ctx);
                }

                // 15c. Optional floating macOS modal sheets (Shortcuts, Extensions, or 2-tab
                //      Settings) and editor right-click context menu rendered inside
                //      `Order::Foreground` `egui::Area`s so they ALWAYS paint above the docked or
                //      expanded AI Team drawer and eat pointer clicks without click-through.
                match self.active_modal {
                    ActiveModal::Help => {
                        let theme_snapshot = self.editor.theme().clone();
                        let mut dismissed = false;
                        egui::Area::new(egui::Id::new("vimrs_active_modal_layer"))
                            .order(egui::Order::Foreground)
                            .fixed_pos(panel_rect.min)
                            .interactable(true)
                            .show(ctx, |ui| {
                                let _ = ui.allocate_exact_size(
                                    panel_rect.size(),
                                    egui::Sense::click_and_drag(),
                                );
                                dismissed = paint_help_overlay(
                                    ui.painter(),
                                    panel_rect,
                                    &theme_snapshot,
                                    hover_pos,
                                    primary_click,
                                );
                            });
                        if dismissed {
                            self.set_modal(ActiveModal::None, ctx);
                        }
                    }
                    ActiveModal::Extensions => {
                        let theme_snapshot = self.editor.theme().clone();
                        let mut ext_act = ExtensionsAction::None;
                        let mut ext_hov = false;
                        egui::Area::new(egui::Id::new("vimrs_active_modal_layer"))
                            .order(egui::Order::Foreground)
                            .fixed_pos(panel_rect.min)
                            .interactable(true)
                            .show(ctx, |ui| {
                                let _ = ui.allocate_exact_size(
                                    panel_rect.size(),
                                    egui::Sense::click_and_drag(),
                                );
                                let (a, h) = self.extensions.paint(
                                    ui.painter(),
                                    panel_rect,
                                    &theme_snapshot,
                                    hover_pos,
                                    primary_click,
                                    ctx,
                                );
                                ext_act = a;
                                ext_hov = h;
                            });
                        if ext_hov {
                            cursor_icon = egui::CursorIcon::PointingHand;
                        }
                        self.apply_extensions_action(ext_act, ctx);
                    }
                    ActiveModal::Settings => {
                        self.sync_ai_settings_snapshot();
                        let cfg_snapshot = self.editor.config().editor.clone();
                        let theme_snapshot = self.editor.theme().clone();
                        let active_tab = self.settings_tab;
                        let ai_snapshot = self.ai_settings.clone();
                        let mut set_act = SettingsAction::None;
                        let mut ai_set_act = None;
                        let mut set_hov = false;
                        egui::Area::new(egui::Id::new("vimrs_active_modal_layer"))
                            .order(egui::Order::Foreground)
                            .fixed_pos(panel_rect.min)
                            .interactable(true)
                            .show(ctx, |ui| {
                                let _ = ui.allocate_exact_size(
                                    panel_rect.size(),
                                    egui::Sense::click_and_drag(),
                                );
                                let view = SettingsView {
                                    editor_cfg: &cfg_snapshot,
                                    theme: &theme_snapshot,
                                    active_tab,
                                    ai_state: &ai_snapshot,
                                    hover_pos,
                                    primary_click,
                                };
                                let (sa, aa, hov) =
                                    paint_settings_panel_tabbed(ui.painter(), panel_rect, &view);
                                set_act = sa;
                                ai_set_act = aa;
                                set_hov = hov;
                            });
                        if set_hov {
                            cursor_icon = egui::CursorIcon::PointingHand;
                        }
                        self.apply_settings_action(set_act, ctx);
                        if let Some(ai_act) = ai_set_act {
                            self.apply_ai_settings_action(ai_act, ctx);
                        }
                    }
                    ActiveModal::None => {
                        if let Some(menu_anchor) = self.editor_context_menu {
                            let theme_snapshot = self.editor.theme().clone();
                            let menu_rect =
                                editor_context_menu_rect(menu_anchor, editor_splits_rect, ppp);
                            let mut ctx_act = EditorContextAction::None;
                            let mut ctx_hov = false;
                            egui::Area::new(egui::Id::new("vimrs_editor_context_menu"))
                                .order(egui::Order::Foreground)
                                .fixed_pos(menu_rect.min)
                                .interactable(true)
                                .show(ctx, |ui| {
                                    let _ = ui.allocate_exact_size(
                                        menu_rect.size(),
                                        egui::Sense::click_and_drag(),
                                    );
                                    let (a, h) = paint_editor_context_menu(
                                        ui.painter(),
                                        editor_splits_rect,
                                        menu_anchor,
                                        &theme_snapshot,
                                        hover_pos,
                                        primary_click,
                                    );
                                    ctx_act = a;
                                    ctx_hov = h;
                                });
                            if ctx_hov {
                                cursor_icon = egui::CursorIcon::PointingHand;
                            }
                            self.apply_editor_context_action(ctx_act, ctx);
                        } else if let (Some(tip), Some(pos)) = (active_tooltip, hover_pos) {
                            let tip_painter = ctx.layer_painter(egui::LayerId::new(
                                egui::Order::Tooltip,
                                egui::Id::new("vimrs_tooltip_layer"),
                            ));
                            paint_tooltip_pill(
                                &tip_painter,
                                panel_rect,
                                pos,
                                tip,
                                self.editor.theme(),
                            );
                        }
                    }
                }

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
                    (editor_splits_rect, cmd_cur)
                } else {
                    let cur = active_cursor_rect.unwrap_or_else(|| {
                        egui::Rect::from_min_size(
                            editor_splits_rect.min,
                            egui::Vec2::new(metrics.cell_width, metrics.cell_height),
                        )
                    });
                    (editor_splits_rect, cur)
                };
                if let Some(dir) = edge_resize {
                    cursor_icon = resize_cursor_icon(dir);
                } else if self.active_modal == ActiveModal::None
                    && !self.code_assist.is_open()
                    && self.editor_context_menu.is_none()
                    && cursor_icon == egui::CursorIcon::Default
                    && hover_pos.is_some_and(|p| editor_splits_rect.contains(p))
                {
                    cursor_icon = egui::CursorIcon::Text;
                }
                ctx.output_mut(|out| {
                    out.ime = Some(egui::output::IMEOutput {
                        rect: ime_rect,
                        cursor_rect: ime_cursor,
                    });
                    if cursor_icon != egui::CursorIcon::Default {
                        out.cursor_icon = cursor_icon;
                    }
                });

                // 18. Update native window title when active file or dirty flag changes.
                let dirty_suffix = if status.is_dirty { " ●" } else { "" };
                let title = format!("Vimrs — {}{dirty_suffix}", status.file_name);
                if title != self.last_title {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
                    self.last_title = title;
                }
            });

        // Dispatch any async file I/O, search, substitute, config, or theme jobs queued during
        // this frame onto the bounded UiWorkerPool without blocking the UI loop.
        self.dispatch_async_io_requests(ctx);
        // Note: ZERO unconditional `request_repaint_after` timer!
        // `FileWatcher::with_wake` wakes egui purely on real OS filesystem events, and
        // Code Assist / local inline fallback request repaints ONLY while actively busy/debouncing,
        // keeping idle CPU strictly at 0%.
    }
}

impl eframe::App for VimrsApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.update_ui(ctx);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.copilot.stop();
        self.ai_team.shutdown_on_exit();
        if let Some(sw) = &mut self.syntax_worker {
            sw.stop();
        }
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

    #[test]
    fn extract_gui_shortcuts_recognizes_ai_shortcuts_and_suppresses_text() {
        let ctrl = egui::Modifiers {
            ctrl: true,
            ..egui::Modifiers::NONE
        };
        let ctrl_shift = egui::Modifiers {
            ctrl: true,
            shift: true,
            ..egui::Modifiers::NONE
        };
        let alt = egui::Modifiers {
            alt: true,
            ..egui::Modifiers::NONE
        };
        let events = vec![
            egui::Event::Key {
                key: egui::Key::K,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: ctrl,
            },
            egui::Event::Text(String::from("k")),
            egui::Event::Key {
                key: egui::Key::A,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: ctrl_shift,
            },
            egui::Event::Key {
                key: egui::Key::L,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: ctrl_shift,
            },
            egui::Event::Key {
                key: egui::Key::Backslash,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: alt,
            },
        ];

        let (shortcuts, remaining) = extract_gui_shortcuts(&events, true);
        assert_eq!(
            shortcuts,
            vec![
                GuiShortcut::OpenCodeAssist,
                GuiShortcut::ToggleAiTeam,
                GuiShortcut::SendToAiTeam,
                GuiShortcut::TriggerInlineAssist,
            ]
        );
        assert!(remaining.is_empty());
    }

    #[test]
    fn compute_editor_splits_rect_reflows_cleanly_for_docked_drawer() {
        let workspace =
            egui::Rect::from_min_max(egui::Pos2::new(220.0, 38.0), egui::Pos2::new(1280.0, 774.0));
        let closed = compute_editor_splits_rect(workspace, 0.0, 1.0);
        assert_eq!(closed, workspace);

        let docked = compute_editor_splits_rect(workspace, 440.0, 1.0);
        assert_eq!(docked.min, workspace.min);
        assert_eq!(docked.max.y, workspace.max.y);
        assert_eq!(docked.max.x, workspace.max.x - 440.0);
    }

    #[test]
    fn code_assist_actions_apply_replace_insert_copy_and_send_to_ai_team() {
        let ctx = egui::Context::default();
        let mut app = VimrsApp::new(Editor::with_text(
            "fn sub(a: i32, b: i32) -> i32 {\n    a - b\n}",
        ));
        app.ai_settings.ai_team_auto_connect = false;

        // 1. ApplyReplace + single-step Undo.
        let range = vimrs::core::Range::new(Position::new(1, 0), Position::new(1, 9));
        app.apply_code_assist_action(
            CodeAssistAction::ApplyReplace {
                range,
                text: String::from("    a + b"),
            },
            &ctx,
        );
        assert_eq!(
            app.editor.active_buffer().text(),
            "fn sub(a: i32, b: i32) -> i32 {\n    a + b\n}"
        );
        app.editor.undo_active();
        assert_eq!(
            app.editor.active_buffer().text(),
            "fn sub(a: i32, b: i32) -> i32 {\n    a - b\n}"
        );

        // 2. InsertBelow + single-step Undo.
        app.apply_code_assist_action(
            CodeAssistAction::InsertBelow {
                line: 2,
                text: String::from("// generated"),
            },
            &ctx,
        );
        assert_eq!(
            app.editor.active_buffer().text(),
            "fn sub(a: i32, b: i32) -> i32 {\n    a - b\n}\n// generated"
        );
        app.editor.undo_active();
        assert_eq!(
            app.editor.active_buffer().text(),
            "fn sub(a: i32, b: i32) -> i32 {\n    a - b\n}"
        );

        // 3. Copy round-trip via editor clipboard.
        app.apply_code_assist_action(CodeAssistAction::Copy(String::from("copied_snippet")), &ctx);
        app.editor.paste_clipboard();
        assert!(app.editor.active_buffer().text().contains("copied_snippet"));

        // 4. SendToAiTeam opens AI Team drawer and attaches CodeContext + summary.
        let code_ctx = build_code_context_from_editor(&app.editor);
        app.apply_code_assist_action(
            CodeAssistAction::SendToAiTeam(code_ctx.clone(), String::from("Please review")),
            &ctx,
        );
        assert!(app.ai_team.workspace_open);
        assert_eq!(app.ai_team.attached_context, Some(code_ctx));
        assert_eq!(app.ai_team.composer_text, "Please review");
    }

    #[test]
    fn ai_settings_actions_wire_all_eight_variants() {
        let ctx = egui::Context::default();
        let mut app = VimrsApp::new(Editor::with_text("let a = 1;\n"));

        app.apply_ai_settings_action(AiSettingsAction::SelectTab(SettingsTab::AiAssist), &ctx);
        assert_eq!(app.settings_tab, SettingsTab::AiAssist);

        let before_inline = app.ai_settings.inline_ghost_text;
        app.apply_ai_settings_action(AiSettingsAction::ToggleInlineGhostText, &ctx);
        assert_eq!(app.ai_settings.inline_ghost_text, !before_inline);

        let before_cop = app.editor.config().editor.copilot_enabled;
        app.apply_ai_settings_action(AiSettingsAction::ToggleCopilotLsp, &ctx);
        assert_eq!(app.editor.config().editor.copilot_enabled, !before_cop);
        assert_eq!(app.ai_settings.copilot_lsp, !before_cop);

        app.apply_ai_settings_action(
            AiSettingsAction::SelectLocalCliProvider(Some(String::from("opencode"))),
            &ctx,
        );
        assert_eq!(
            app.ai_settings.local_cli_provider.as_deref(),
            Some("opencode")
        );
        assert_eq!(
            app.code_assist.active_provider(),
            Some(OfficialProvider::OpenCode)
        );

        let before_chip = app.ai_settings.selection_quick_chip;
        app.apply_ai_settings_action(AiSettingsAction::ToggleSelectionQuickChip, &ctx);
        assert_eq!(app.ai_settings.selection_quick_chip, !before_chip);

        let before_auto = app.ai_settings.ai_team_auto_connect;
        app.apply_ai_settings_action(AiSettingsAction::ToggleAiTeamAutoConnect, &ctx);
        assert_eq!(app.ai_settings.ai_team_auto_connect, !before_auto);

        app.apply_ai_settings_action(AiSettingsAction::ReloadLocalSkills, &ctx);
        assert_eq!(
            app.ai_settings.loaded_skills_count,
            app.ai_team
                .skill_registry()
                .len()
                .max(app.code_assist.skills_count())
        );

        app.active_modal = ActiveModal::Settings;
        app.apply_ai_settings_action(AiSettingsAction::OpenCodeAssist, &ctx);
        assert_eq!(app.active_modal, ActiveModal::None);
        assert!(app.code_assist.is_open());
    }

    #[test]
    fn local_inline_ghost_text_accepts_next_word_and_clears_cleanly() {
        let mut cfg = Config::default();
        cfg.editor.vim_mode = false;
        let mut editor = Editor::new(cfg);
        editor.insert_text_at_cursor("let ");
        let mut app = VimrsApp::new(editor);
        let bid = app.editor.active_buffer().id();
        let bver = app.editor.active_buffer().version();
        let cur = app.editor.active_window().cursor.pos;
        assert_eq!(cur, Position::new(0, 4));
        app.local_inline_suggestion =
            CopilotSuggestion::from_insert_text(bid, bver, cur, String::from("answer = 42;"));

        assert!(app.active_inline_suggestion(bid, bver, cur).is_some());
        assert!(app.accept_inline_next_word(bid, bver, cur));
        assert_eq!(app.editor.active_buffer().text(), "let answer");

        let new_ver = app.editor.active_buffer().version();
        let new_cur = app.editor.active_window().cursor.pos;
        let rem = app
            .active_inline_suggestion(bid, new_ver, new_cur)
            .expect("remaining local inline suggestion re-anchored");
        assert_eq!(rem.insert_text, " = 42;");

        app.clear_all_inline_suggestions();
        assert!(app
            .active_inline_suggestion(bid, new_ver, new_cur)
            .is_none());
    }

    #[test]
    fn editor_context_menu_renders_in_dark_and_light_and_emits_open_code_assist() {
        let viewport = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::new(1280.0, 800.0));
        let anchor = egui::Pos2::new(200.0, 180.0);
        for theme in [Theme::macos_dark(), Theme::macos_light()] {
            let ctx = egui::Context::default();
            let mut got_action = EditorContextAction::None;
            let _ = ctx.run(egui::RawInput::default(), |ctx| {
                let painter = ctx.layer_painter(egui::LayerId::background());
                let rect = editor_context_menu_rect(anchor, viewport, 1.0);
                let first_row_click = egui::Pos2::new(rect.center().x, rect.min.y + 18.0);
                let (act, hov) = paint_editor_context_menu(
                    &painter,
                    viewport,
                    anchor,
                    &theme,
                    Some(first_row_click),
                    Some(first_row_click),
                );
                assert!(hov);
                got_action = act;
            });
            assert_eq!(got_action, EditorContextAction::OpenCodeAssist);
        }
    }

    #[test]
    fn headless_frame_ctrl_k_captures_keys_esc_closes_and_idle_keeps_zero_repaint() {
        let ctx = egui::Context::default();
        let mut cfg = Config::default();
        cfg.editor.vim_mode = false;
        cfg.editor.copilot_enabled = false;
        let mut editor = Editor::new(cfg);
        editor.insert_text_at_cursor("line one\nline two\nline three");
        let mut app = VimrsApp::new(editor);
        let screen_rect =
            egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::new(1280.0, 800.0));

        // 1. Initial idle frames settle (egui 0.31 layout-settle passes + initial background
        //    sidebar directory scan) and then request zero continuous repaints (0% idle CPU).
        let raw_idle = |t: f64| egui::RawInput {
            screen_rect: Some(screen_rect),
            time: Some(t),
            ..Default::default()
        };
        let mut t = 0.0_f64;
        let mut repaint_delay = Duration::ZERO;
        for step in 0..40 {
            let out = ctx.run(raw_idle(t), |ctx| app.update_ui(ctx));
            repaint_delay = out
                .viewport_output
                .get(&egui::ViewportId::ROOT)
                .map(|v| v.repaint_delay)
                .unwrap_or(Duration::MAX);
            if step >= 3 && repaint_delay == Duration::MAX {
                break;
            }
            t += 0.05;
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(repaint_delay, Duration::MAX);
        let follow_up_idle = ctx.run(raw_idle(t + 0.1), |ctx| app.update_ui(ctx));
        assert_eq!(
            follow_up_idle
                .viewport_output
                .get(&egui::ViewportId::ROOT)
                .map(|v| v.repaint_delay)
                .unwrap_or(Duration::MAX),
            Duration::MAX
        );
        assert!(!app.code_assist.is_open());

        // 2. Press Ctrl+K -> Code Assist palette opens.
        let mut open_input = raw_idle(0.4);
        open_input.events.push(egui::Event::Key {
            key: egui::Key::K,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers {
                ctrl: true,
                ..egui::Modifiers::NONE
            },
        });
        let _ = ctx.run(open_input, |ctx| app.update_ui(ctx));
        assert!(app.code_assist.is_open());

        // 3. Typing while Code Assist is open MUST NOT leak into editor buffer.
        let before_text = app.editor.active_buffer().text();
        let mut type_input = raw_idle(0.5);
        type_input
            .events
            .push(egui::Event::Text(String::from("refactor this")));
        let _ = ctx.run(type_input, |ctx| app.update_ui(ctx));
        assert_eq!(app.editor.active_buffer().text(), before_text);
        assert!(app.code_assist.is_open());

        // 4. Escape closes Code Assist cleanly.
        let mut esc_input = raw_idle(0.6);
        esc_input.events.push(egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        let _ = ctx.run(esc_input, |ctx| app.update_ui(ctx));
        assert!(!app.code_assist.is_open());
    }

    #[test]
    fn clicking_selection_quick_chip_opens_code_assist_without_clearing_selection() {
        let ctx = egui::Context::default();
        let mut cfg = Config::default();
        cfg.editor.vim_mode = true;
        cfg.editor.copilot_enabled = false;
        let mut editor = Editor::new(cfg);
        editor.insert_text_at_cursor("fn alpha() {}\nfn beta() {}\nfn gamma() {}\n");
        editor.handle_keys("<Esc>ggVj").expect("select 2 lines");
        let expected_sel = editor
            .selected_text_and_range()
            .expect("multi-line selection active");
        assert!(expected_sel.1.end.line > expected_sel.1.start.line);

        let mut app = VimrsApp::new(editor);
        let screen_rect =
            egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::new(1280.0, 800.0));
        let raw_idle = || egui::RawInput {
            screen_rect: Some(screen_rect),
            ..Default::default()
        };

        // Frame 1: measure layout and compute exact selection chip center.
        let mut chip_center = None;
        let _ = ctx.run(raw_idle(), |ctx| {
            app.update_ui(ctx);
            let ppp = ctx.pixels_per_point().max(1.0);
            let font_size = app.editor.config().editor.font_size.max(8.0);
            let metrics = app.cached_metrics(ctx, font_size, ppp);
            let chrome = MacChromeLayout::compute(screen_rect, app.sidebar_open, ppp);
            let layouts = app.compute_window_layouts(chrome.splits_rect, metrics, ppp);
            if let Some(anchor) = app.multiline_selection_anchor(&layouts, metrics) {
                let painter = ctx.layer_painter(egui::LayerId::background());
                let rect = selection_chip_bounds(&painter, chrome.splits_rect, anchor, ppp);
                chip_center = Some(rect.center());
            }
        });
        let click_pos = chip_center.expect("selection chip bounds computed");

        // Frame 2: primary-click the chip -> opens Code Assist AND preserves editor selection!
        let mut click_input = raw_idle();
        click_input.events.push(egui::Event::PointerButton {
            pos: click_pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        });
        let _ = ctx.run(click_input, |ctx| app.update_ui(ctx));
        assert!(app.code_assist.is_open());
        assert_eq!(app.editor.selected_text_and_range(), Some(expected_sel));
    }

    #[test]
    fn settings_modal_renders_above_docked_ai_team_and_switches_tabs_via_keyboard() {
        let ctx = egui::Context::default();
        let mut cfg = Config::default();
        cfg.editor.copilot_enabled = false;
        let mut app = VimrsApp::new(Editor::new(cfg));
        let screen_rect =
            egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::new(1280.0, 800.0));
        let raw_idle = || egui::RawInput {
            screen_rect: Some(screen_rect),
            ..Default::default()
        };

        // Open docked AI Team drawer (occupies x = 840..1280) and Settings modal (x = 370..910).
        app.ai_team.toggle();
        assert!(app.ai_team.workspace_open);
        assert!(app.ai_team.drawer_focused);

        app.set_modal(ActiveModal::Settings, &ctx);
        assert!(!app.ai_team.drawer_focused);
        assert_eq!(app.settings_tab, SettingsTab::Editor);

        // Press Tab -> switches to AI & Assist tab even while AI Team drawer is open.
        let mut tab_input = raw_idle();
        tab_input.events.push(egui::Event::Key {
            key: egui::Key::Tab,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        let _ = ctx.run(tab_input, |ctx| app.update_ui(ctx));
        assert_eq!(app.settings_tab, SettingsTab::AiAssist);

        // Click Close button on rightmost side of Settings card (x=888, y=103 — directly over
        // docked AI Team drawer x=840..1280): Foreground modal receives click and closes cleanly.
        let mut close_input = raw_idle();
        close_input.events.push(egui::Event::PointerButton {
            pos: egui::Pos2::new(888.0, 103.0),
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        });
        let _ = ctx.run(close_input, |ctx| app.update_ui(ctx));
        assert_eq!(app.active_modal, ActiveModal::None);
    }

    #[test]
    fn open_code_assist_clears_ai_team_focus_and_docks_expanded_workspace() {
        let ctx = egui::Context::default();
        let mut cfg = Config::default();
        cfg.editor.copilot_enabled = false;
        let mut app = VimrsApp::new(Editor::new(cfg));
        let screen_rect =
            egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::new(1280.0, 800.0));
        let raw_idle = || egui::RawInput {
            screen_rect: Some(screen_rect),
            ..Default::default()
        };

        // Expand AI Team workspace with focus active.
        app.ai_team.toggle();
        app.ai_team.set_docked(false);
        app.ai_team.team_switcher_open = true;
        assert!(app.ai_team.is_expanded());
        assert!(app.ai_team.drawer_focused);

        // Open Code Assist -> clears AI Team focus/switcher and docks expanded workspace.
        app.open_code_assist(egui::Pos2::new(200.0, 140.0), &ctx);
        assert!(app.code_assist.is_open());
        assert!(app.ai_team.is_docked());
        assert!(!app.ai_team.drawer_focused);
        assert!(!app.ai_team.team_switcher_open);

        // Frame 1 renders Code Assist BEFORE AI Team; Frame 2 Esc closes Code Assist cleanly.
        let _ = ctx.run(raw_idle(), |ctx| app.update_ui(ctx));
        assert!(app.code_assist.is_open());

        let mut esc_input = raw_idle();
        esc_input.events.push(egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        let _ = ctx.run(esc_input, |ctx| app.update_ui(ctx));
        assert!(!app.code_assist.is_open());
    }

    #[test]
    fn ai_settings_open_team_safe_mode_and_config_sync_work() {
        let ctx = egui::Context::default();
        let mut cfg = Config::default();
        cfg.editor.ai_drawer_width = 510.0;
        cfg.editor.ai_drawer_docked = false;
        cfg.editor.ai_inline_ghost_text = false;
        cfg.editor.ai_local_cli_provider = Some(String::from("codex"));
        cfg.editor.ai_selection_quick_chip = false;
        cfg.editor.ai_team_auto_connect = false;

        let mut app = VimrsApp::new(Editor::new(cfg));
        assert!((app.ai_team.drawer_width_px - 510.0).abs() < f32::EPSILON);
        assert!(!app.ai_team.is_docked());
        assert!(!app.ai_settings.inline_ghost_text);
        assert_eq!(
            app.code_assist.active_provider(),
            Some(OfficialProvider::Codex)
        );
        assert!(!app.ai_settings.selection_quick_chip);
        assert!(!app.ai_settings.ai_team_auto_connect);

        // Open AI Team from AI Settings tab.
        app.active_modal = ActiveModal::Settings;
        app.apply_ai_settings_action(AiSettingsAction::OpenAiTeam, &ctx);
        assert_eq!(app.active_modal, ActiveModal::None);
        assert!(app.ai_team.workspace_open);

        // Open Accounts & Safe Mode from AI Settings tab.
        app.active_modal = ActiveModal::Settings;
        app.apply_ai_settings_action(AiSettingsAction::OpenAccountsSafety, &ctx);
        assert_eq!(app.active_modal, ActiveModal::None);
        assert!(matches!(app.ai_team.overlay, AiTeamOverlay::AccountsSafety));

        // Toggling prefs syncs back into EditorConfig for `:saveconfig`.
        app.apply_ai_settings_action(AiSettingsAction::ToggleSelectionQuickChip, &ctx);
        assert!(app.editor.config().editor.ai_selection_quick_chip);

        // Auto-connect toggles both AiSettingsState and AiTeamController.
        assert!(!app.ai_team.auto_connect());
        app.apply_ai_settings_action(AiSettingsAction::ToggleAiTeamAutoConnect, &ctx);
        assert!(app.ai_team.auto_connect());
        assert!(app.editor.config().editor.ai_team_auto_connect);

        // AiTeamAction host hooks wire OpenCodeAssist, OpenSettings (AiAssist tab), and SendSelectionToTeam.
        app.apply_ai_team_action(AiTeamAction::OpenSettings, &ctx);
        assert_eq!(app.active_modal, ActiveModal::Settings);
        assert_eq!(app.settings_tab, SettingsTab::AiAssist);

        app.apply_ai_team_action(AiTeamAction::OpenCodeAssist, &ctx);
        assert_eq!(app.active_modal, ActiveModal::None);
        assert!(app.code_assist.is_open());

        app.code_assist.close();
        app.apply_ai_team_action(AiTeamAction::SendSelectionToTeam, &ctx);
        assert!(app.ai_team.workspace_open);
        assert!(app.ai_team.attached_context.is_some());

        // Narrow workspace preserves MIN_EDITOR_WIDTH = 240.0 side-by-side with docked drawer.
        let narrow = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::new(500.0, 600.0));
        let splits = compute_editor_splits_rect(narrow, 440.0, 1.0);
        assert!(splits.width() >= 240.0);

        // Ctrl+Shift+P (OpenCommandPalette) clears AI Team drawer focus so `:` wins keyboard.
        app.ai_team.workspace_open = true;
        app.ai_team.drawer_focused = true;
        app.apply_gui_shortcut(GuiShortcut::OpenCommandPalette, &ctx);
        assert!(!app.ai_team.drawer_focused);
        assert!(app.editor.cmdline().active);
    }

    #[test]
    fn staged_inline_diff_accept_reject_and_rollback_preserve_disk_and_undo() {
        use vimrs::config::SecurityPolicy;
        use vimrs_agents::PatchBlock;

        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("demo.rs");
        let original = "fn one() -> i32 {\n    1\n}\n\nfn two() -> i32 {\n    2\n}\n";
        std::fs::write(&file, original).expect("seed demo.rs");

        let mut editor = Editor::new(Config::default());
        editor.open_file(&file).expect("open demo.rs");
        let mut app = VimrsApp::new(editor);
        // Disable worker pool so atomic disk commit runs synchronously and deterministically in test.
        app.worker_pool = None;

        // 1. Stage 2 hunks strictly in memory — disk and open buffer stay untouched.
        {
            let mut store = app.staged_diffs.write().expect("lock staged");
            let stage_res = store
                .stage_patch(
                    dir.path(),
                    "demo.rs",
                    &[
                        PatchBlock {
                            search: "fn one() -> i32 {\n    1\n}".to_owned(),
                            replace: "fn one() -> i32 {\n    10\n}".to_owned(),
                            replace_all: false,
                        },
                        PatchBlock {
                            search: "fn two() -> i32 {\n    2\n}".to_owned(),
                            replace: "fn two() -> i32 {\n    20\n}".to_owned(),
                            replace_all: false,
                        },
                    ],
                    None,
                    &SecurityPolicy::default(),
                )
                .expect("stage patch");
            assert_eq!(stage_res.pending_hunks, 2);
        }
        assert_eq!(std::fs::read_to_string(&file).expect("read disk"), original);
        assert_eq!(app.editor.active_buffer().text(), original.trim_end_matches('\n'));

        // Render a headless frame with staged hunks + live telemetry bar visible.
        let ctx = egui::Context::default();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            app.update_ui(ctx);
        });

        // 2. Accept Hunk #1 via Alt+Y shortcut (cursor is on line 0 -> hunk 1).
        app.apply_gui_shortcut(GuiShortcut::AcceptDiffHunk, &ctx);
        assert!(app.editor.active_buffer().text().contains("    10\n"));
        assert!(app.editor.active_buffer().text().contains("    2\n"));
        assert_eq!(
            app.staged_diffs.read().expect("lock").total_pending_hunks(),
            1
        );

        // 3. Reject remaining Hunk #2 via Alt+N — rolls back hunk #2 cleanly with zero writes.
        app.apply_gui_shortcut(GuiShortcut::RejectDiffHunk, &ctx);
        assert!(app.staged_diffs.read().expect("lock").is_empty());
        assert!(app.editor.active_buffer().text().contains("    2\n"));
        assert_eq!(std::fs::read_to_string(&file).expect("disk untouched"), original);

        // 4. Re-stage and verify Ctrl+Shift+N (RejectAll) rolls back cleanly, then Ctrl+Shift+Y (AcceptAll) writes atomically.
        {
            let mut store = app.staged_diffs.write().expect("lock");
            store
                .stage_patch(
                    dir.path(),
                    "demo.rs",
                    &[PatchBlock {
                        search: "    1\n".to_owned(),
                        replace: "    99\n".to_owned(),
                        replace_all: false,
                    }],
                    None,
                    &SecurityPolicy::default(),
                )
                .expect("restage");
        }
        app.apply_gui_shortcut(GuiShortcut::RejectAllDiffs, &ctx);
        assert!(app.staged_diffs.read().expect("lock").is_empty());
        assert_eq!(std::fs::read_to_string(&file).expect("disk still untouched"), original);

        {
            let mut store = app.staged_diffs.write().expect("lock");
            store
                .stage_patch(
                    dir.path(),
                    "demo.rs",
                    &[PatchBlock {
                        search: "    1\n".to_owned(),
                        replace: "    99\n".to_owned(),
                        replace_all: false,
                    }],
                    None,
                    &SecurityPolicy::default(),
                )
                .expect("restage for accept all");
        }
        app.apply_gui_shortcut(GuiShortcut::AcceptAllDiffs, &ctx);
        assert!(app.staged_diffs.read().expect("lock").is_empty());
        assert!(std::fs::read_to_string(&file)
            .expect("read committed disk")
            .contains("    99\n"));
    }

    #[test]
    fn vimrs_app_shares_single_agent_stop_with_ai_team_controller() {
        let editor = Editor::new(Config::default());
        let mut app = VimrsApp::new(editor);
        assert!(
            Arc::ptr_eq(&app.single_agent_stop, &app.ai_team.stop_controller()),
            "VimrsApp.single_agent_stop must be shared with AiTeamController"
        );
        let sig = app.ai_team.stop_controller().signal();
        assert!(!sig.is_stopped());
        app.abort_active_agent_task();
        assert!(sig.is_stopped());
        assert!(app.single_agent_stop.is_stopped());
    }
}
