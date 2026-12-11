//! Top-level `eframe::App` driving [`vimrs::Editor`].

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use vimrs::config::Config;
use vimrs::modal::{KeyEvent, Mode};
use vimrs::{Editor, WindowId, WindowRect};

use crate::clipboard::SystemClipboard;
use crate::cmdline::paint_cmdline_and_cursor_rect;
use crate::grid::{
    buffer_pos_at_screen_cell, paint_window_and_cursor_rect, snap_rect_to_pixels, snap_to_pixel,
    to_color32, GridMetrics, WindowLayout,
};
use crate::input::extract_key_events;
use crate::statusline::paint_statusline;
use crate::watcher::FileWatcher;

/// Default initial window width in logical pixels.
const DEFAULT_WINDOW_WIDTH: f32 = 1280.0;

/// Default initial window height in logical pixels.
const DEFAULT_WINDOW_HEIGHT: f32 = 800.0;

/// Minimum window dimensions in logical pixels.
const MIN_WINDOW_SIZE: [f32; 2] = [400.0, 300.0];

/// Idle poll interval used to pick up external filesystem modifications.
const WATCHER_POLL_INTERVAL: Duration = Duration::from_millis(250);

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

/// Candidate general Unicode / symbol / emoji fallback fonts.
const UNICODE_FALLBACK_CANDIDATES: &[&str] = &[
    "/usr/share/fonts/noto/NotoEmoji-Regular.ttf",
    "/usr/share/fonts/truetype/noto/NotoEmoji-Regular.ttf",
    "/usr/share/fonts/noto/NotoSansSymbols2-Regular.ttf",
    "/usr/share/fonts/truetype/noto/NotoSansSymbols2-Regular.ttf",
    "/usr/share/fonts/TTF/DejaVuSans.ttf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
    "/usr/share/fonts/noto/NotoSans-Regular.ttf",
    "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
    r"C:\Windows\Fonts\seguisym.ttf",
];

/// Computed vertical bands for the split canvas, statusline, and bottom command line.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ChromeLayout {
    /// Bounding rectangle for the split window canvas.
    pub splits_rect: egui::Rect,
    /// Bounding rectangle for the Neovim-style statusline.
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
///
/// On Linux and Windows, `egui-winit` converts `Ctrl-v` into `Event::Paste`, `Ctrl-c` into
/// `Event::Copy`, and `Ctrl-x` into `Event::Cut` without emitting `Event::Key`. In Normal and
/// Visual modes, `Ctrl-v` must enter Visual Block mode rather than paste.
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

/// Installs system monospace and Thai/Unicode fallback fonts into `ctx`, falling back
/// safely to `egui`'s built-in fonts if none of the candidate files exist.
pub fn configure_fonts(ctx: &egui::Context, preferred_family: &str) {
    let mut fonts = egui::FontDefinitions::default();

    // 1. Optional preferred or system monospace font at front of Monospace family.
    if let Some(mono_bytes) = load_preferred_monospace(preferred_family) {
        let name = String::from("vimrs-system-mono");
        fonts.font_data.insert(
            name.clone(),
            Arc::new(egui::FontData::from_owned(mono_bytes)),
        );
        if let Some(family) = fonts.families.get_mut(&egui::FontFamily::Monospace) {
            family.insert(0, name);
        }
    }

    // 2. Thai fallback font appended after monospace so ASCII keeps strict monospace metrics
    //    while Thai combining vowels and tone marks render cleanly.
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

    // 3. Additional Unicode / symbol / emoji fallback font.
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

    ctx.set_fonts(fonts);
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
    let bytes = std::fs::read(path).ok()?;
    if is_valid_sfnt_font(&bytes) {
        tracing::debug!(font_path = path, "loaded system font");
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

/// Native desktop GUI application state wrapping the headless [`Editor`].
pub struct VimrsApp {
    editor: Editor,
    watcher: Option<FileWatcher>,
    watched_paths: Vec<PathBuf>,
    last_title: String,
}

impl VimrsApp {
    /// Creates a new [`VimrsApp`] wrapping an already-initialized [`Editor`].
    #[must_use]
    pub const fn new(editor: Editor) -> Self {
        Self {
            editor,
            watcher: None,
            watched_paths: Vec::new(),
            last_title: String::new(),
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
        let config = Config::load_default();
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

        let mut watcher = match FileWatcher::new() {
            Ok(w) => Some(w),
            Err(err) => {
                tracing::warn!(error = %err, "filesystem watcher unavailable; continuing without auto-reload");
                None
            }
        };

        let native_options = eframe::NativeOptions {
            viewport: egui::ViewportBuilder::default()
                .with_title("Vimrs")
                .with_inner_size([DEFAULT_WINDOW_WIDTH, DEFAULT_WINDOW_HEIGHT])
                .with_min_inner_size(MIN_WINDOW_SIZE),
            ..Default::default()
        };

        eframe::run_native(
            "Vimrs",
            native_options,
            Box::new(move |cc| {
                configure_fonts(&cc.egui_ctx, &preferred_font);
                let mut app = Self::new(editor);
                if let Some(w) = watcher.take() {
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

        layouts
    }

    fn handle_mouse_click(
        &mut self,
        pos: egui::Pos2,
        layouts: &[(WindowId, WindowLayout)],
        metrics: GridMetrics,
    ) {
        let Some(&(window_id, layout)) = layouts
            .iter()
            .find(|(_, layout)| layout.window_rect.contains(pos))
        else {
            return;
        };

        self.editor.focus_window(window_id);

        let Some(cell) = layout.screen_cell_at(pos, metrics) else {
            return;
        };

        let editor_config = self.editor.config().editor.clone();
        let allow_eol = matches!(self.editor.mode(), Mode::Insert);

        let target_pos = self
            .editor
            .windows()
            .iter()
            .find(|w| w.id == window_id)
            .cloned()
            .and_then(|win| {
                let buf = self.editor.buffer(win.buffer_id)?;
                Some(buffer_pos_at_screen_cell(
                    buf,
                    &win,
                    layout,
                    cell,
                    &editor_config,
                    allow_eol,
                ))
            });

        if let Some(target) = target_pos {
            self.editor.set_cursor_in_window(window_id, target);
        }
    }

    fn handle_mouse_wheel(
        &mut self,
        unit: egui::MouseWheelUnit,
        delta_y: f32,
        hover_pos: Option<egui::Pos2>,
        layouts: &[(WindowId, WindowLayout)],
        metrics: GridMetrics,
    ) {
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

        let delta_lines =
            wheel_delta_to_lines(unit, delta_y, metrics.cell_height, layout.visible_rows);
        if delta_lines != 0 {
            self.editor.scroll_window(window_id, delta_lines);
        }
    }
}

impl eframe::App for VimrsApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // 1. Drain any external filesystem notifications and reload clean buffers.
        self.poll_file_watcher();

        let theme_bg = to_color32(self.editor.theme().ui.background);
        let panel_frame = egui::Frame::NONE.fill(theme_bg);

        egui::CentralPanel::default()
            .frame(panel_frame)
            .show(ctx, |ui| {
                let panel_rect = ui.max_rect();
                let ppp = ctx.pixels_per_point().max(1.0);
                let font_size = self.editor.config().editor.font_size.max(8.0);
                let metrics = GridMetrics::measure(ctx, font_size);
                let bar_height = (metrics.cell_height * 1.2).max(font_size + 8.0);
                let chrome = ChromeLayout::compute(panel_rect, bar_height, ppp);

                // 2. Sync viewport metrics before handling mouse/key input.
                let pre_layouts = self.compute_window_layouts(chrome.splits_rect, metrics, ppp);

                // 3. Collect keyboard, mouse click, and scroll events from the current frame.
                let current_mode = self.editor.mode();
                let (key_events, clicks, wheel_events, hover_pos) = ctx.input(|input| {
                    let mut keys = extract_key_events(&input.events);
                    keys.extend(synthesize_clipboard_events(
                        &input.events,
                        input.modifiers,
                        current_mode,
                    ));
                    let mut clicks = Vec::new();
                    let mut wheels = Vec::new();
                    for ev in &input.events {
                        match *ev {
                            egui::Event::PointerButton {
                                pos,
                                button: egui::PointerButton::Primary,
                                pressed: true,
                                ..
                            } => clicks.push(pos),
                            egui::Event::MouseWheel { unit, delta, .. } => {
                                wheels.push((unit, delta.y));
                            }
                            _ => {}
                        }
                    }
                    (keys, clicks, wheels, input.pointer.hover_pos())
                });

                // 4. Apply mouse focus/cursor placement and wheel scrolling.
                for pos in clicks {
                    self.handle_mouse_click(pos, &pre_layouts, metrics);
                }
                for (unit, delta_y) in wheel_events {
                    self.handle_mouse_wheel(unit, delta_y, hover_pos, &pre_layouts, metrics);
                }

                // 5. Feed normalized KeyEvents into the headless modal Editor.
                for key in key_events {
                    if let Err(err) = self.editor.handle_key(key) {
                        tracing::warn!(error = %err, "editor.handle_key returned error");
                    }
                    if self.editor.should_quit() {
                        break;
                    }
                }

                // 6. Close the native window immediately when `:q` / `:wq` / `:q!` quits.
                if self.editor.should_quit() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    return;
                }

                // 7. Recompute metrics & split rects in case input opened/closed splits or
                //    changed options (e.g. `:set number`, `:set wrap`, font size).
                let font_size = self.editor.config().editor.font_size.max(8.0);
                let metrics = GridMetrics::measure(ctx, font_size);
                let bar_height = (metrics.cell_height * 1.2).max(font_size + 8.0);
                let chrome = ChromeLayout::compute(panel_rect, bar_height, ppp);
                let layouts = self.compute_window_layouts(chrome.splits_rect, metrics, ppp);

                // 8. Paint all split panes with custom `egui::Painter` primitives (ZERO TextEdit!).
                let painter = ui.painter();
                let active_id = self.editor.active_window_id();
                let mut active_cursor_rect: Option<egui::Rect> = None;

                for &(win_id, layout) in &layouts {
                    let is_active = win_id == active_id;
                    let cur = paint_window_and_cursor_rect(
                        painter,
                        layout.window_rect,
                        &mut self.editor,
                        win_id,
                        is_active,
                        metrics,
                    );
                    if is_active {
                        active_cursor_rect = cur;
                    }
                }

                // Paint crisp split borders when multiple panes are open.
                if layouts.len() > 1 {
                    let inactive_border = to_color32(self.editor.theme().ui.split_border);
                    let active_border = to_color32(self.editor.theme().ui.split_border_active);
                    let mut active_pane_rect = None;

                    for &(win_id, layout) in &layouts {
                        let r = snap_rect_to_pixels(layout.window_rect, ppp);
                        if win_id == active_id {
                            active_pane_rect = Some(r);
                        } else {
                            painter.rect_stroke(
                                r,
                                egui::CornerRadius::ZERO,
                                egui::Stroke::new(1.0_f32, inactive_border),
                                egui::StrokeKind::Inside,
                            );
                        }
                    }

                    if let Some(r) = active_pane_rect {
                        painter.rect_stroke(
                            r,
                            egui::CornerRadius::ZERO,
                            egui::Stroke::new(1.5_f32, active_border),
                            egui::StrokeKind::Inside,
                        );
                    }
                }

                // 9. Paint Neovim-style statusline and bottom command line.
                let status = self.editor.status();
                let cmdline = self.editor.cmdline().clone();
                let theme = self.editor.theme().clone();

                paint_statusline(painter, chrome.statusline_rect, &status, &theme, font_size);
                let cmdline_cursor_rect = paint_cmdline_and_cursor_rect(
                    painter,
                    chrome.cmdline_rect,
                    &cmdline,
                    &status,
                    &theme,
                    font_size,
                );

                // 10. Anchor OS IME popups at the active cursor so Thai/CJK/dead keys work cleanly.
                let (ime_rect, ime_cursor) = if let Some(cmd_cur) = cmdline_cursor_rect {
                    (chrome.cmdline_rect, cmd_cur)
                } else {
                    let cur = active_cursor_rect.unwrap_or_else(|| {
                        egui::Rect::from_min_size(
                            chrome.splits_rect.min,
                            egui::Vec2::new(metrics.cell_width, metrics.cell_height),
                        )
                    });
                    (chrome.splits_rect, cur)
                };
                ctx.output_mut(|out| {
                    out.ime = Some(egui::output::IMEOutput {
                        rect: ime_rect,
                        cursor_rect: ime_cursor,
                    });
                    if hover_pos.is_some_and(|p| chrome.splits_rect.contains(p)) {
                        out.cursor_icon = egui::CursorIcon::Text;
                    }
                });

                // 11. Update native window title when active file or dirty flag changes.
                let dirty_suffix = if status.is_dirty { " [+]" } else { "" };
                let title = format!("Vimrs — {}{dirty_suffix}", status.file_name);
                if title != self.last_title {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
                    self.last_title = title;
                }
            });

        // Wake periodically when watching external files so reloads happen even while idle.
        if self.watcher.is_some() {
            ctx.request_repaint_after(WATCHER_POLL_INTERVAL);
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
    fn wheel_delta_converts_lines_points_and_pages_with_correct_sign() {
        // Scrolling wheel down has negative delta_y in egui -> positive scroll_window lines.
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

        // Normal mode with Ctrl-v -> Visual Block shortcut, never executes "hi" as commands.
        assert_eq!(
            synthesize_clipboard_events(&events, linux_ctrl, Mode::Normal),
            vec![KeyEvent::ctrl('v')]
        );

        // Insert mode paste -> characters + Enter.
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
        // Verify context can still lay out monospace glyphs afterwards.
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            let m = GridMetrics::measure(ctx, 14.0);
            assert!(m.cell_width > 0.0);
            assert!(m.cell_height > 0.0);
        });
    }
}
