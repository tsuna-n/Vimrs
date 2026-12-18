//! VS Code / Open VSX Extension Manager panel.
//!
//! Queries the public Open VSX Registry (`https://open-vsx.org`) asynchronously via
//! [`crate::worker_pool::UiWorkerPool`] (`reqwest`) and unpacks `.vsix` packages on the
//! bounded Tokio pool over bounded `tokio::sync::mpsc` channels (never blocking UI frames).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use egui::{CornerRadius, FontId, Pos2, Rect, Stroke, StrokeKind, Vec2};
use serde_json::Value;
use tokio::sync::mpsc::{self, Receiver, Sender};
use vimrs::config::{
    load_vscode_theme_file, scan_extensions_dir, Config, InstalledExtension, Theme,
};

use crate::grid::{snap_rect_to_pixels, snap_to_pixel};
use crate::icons::{paint_close_icon, paint_search_icon};
use crate::ui_theme::{blend_color, truncate_text_to_width, with_alpha, AiPalette};
use crate::worker_pool::UiWorkerPool;

const EXT_WORKER_CHANNEL_CAP: usize = 32;
const MAX_VSIX_DOWNLOAD_BYTES: usize = 32 * 1024 * 1024;

/// Active tab inside the Extensions panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExtensionsTab {
    /// Browse and install from Open VSX (VS Code compatible registry).
    Marketplace,
    /// Manage extensions installed in `~/.config/vimrs/extensions`.
    Installed,
    /// Discover themes directly from local `~/.vscode/extensions`.
    VsCodeLocal,
}

/// Single search result returned by Open VSX.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MarketplaceEntry {
    /// Canonical `namespace.name` ID.
    pub id: String,
    /// Publisher namespace.
    pub namespace: String,
    /// Package slug name.
    pub name: String,
    /// Human-readable display title.
    pub display_name: String,
    /// Short summary description.
    pub description: String,
    /// Latest version string.
    pub version: String,
    /// Total download count from Open VSX.
    pub download_count: u64,
    /// Direct `.vsix` archive download URL.
    pub download_url: String,
    /// Whether this item belongs to the Themes category.
    pub is_theme: bool,
}

type InstallResultTuple = (PathBuf, Vec<InstalledExtension>, Option<(String, Theme)>);

/// Background worker response delivered asynchronously to the UI thread.
#[derive(Debug)]
enum WorkerMessage {
    SearchFinished {
        result: Result<Vec<MarketplaceEntry>, String>,
    },
    InstallFinished {
        id: String,
        result: Result<InstallResultTuple, String>,
    },
    InstalledRefreshed(Vec<InstalledExtension>),
    VsCodeLocalRefreshed(Vec<InstalledExtension>),
    UninstallFinished {
        id: String,
        result: Result<Vec<InstalledExtension>, String>,
    },
    ThemeLoaded(Result<Theme, String>),
}

/// Action returned to [`crate::VimrsApp`] when the user interacts with [`ExtensionsPanel`].
#[derive(Debug)]
pub enum ExtensionsAction {
    /// No external action needed.
    None,
    /// Close the Extensions panel.
    Close,
    /// Apply a loaded VS Code [`Theme`] live to the editor.
    ApplyTheme(Theme),
    /// Show an info status message.
    NotifyInfo(String),
    /// Show an error status message.
    NotifyError(String),
}

/// Stateful VS Code / Open VSX Extensions drawer & background downloader.
pub struct ExtensionsPanel {
    tab: ExtensionsTab,
    search_query: String,
    themes_only: bool,
    searching: bool,
    installing_ids: HashSet<String>,
    marketplace_results: Vec<MarketplaceEntry>,
    installed: Vec<InstalledExtension>,
    vscode_local: Vec<InstalledExtension>,
    status_banner: Option<(String, bool)>,
    scroll_offset: f32,
    initial_fetch_done: bool,
    worker_pool: Option<Arc<UiWorkerPool>>,
    tx: Sender<WorkerMessage>,
    rx: Receiver<WorkerMessage>,
}

impl Default for ExtensionsPanel {
    fn default() -> Self {
        Self::new()
    }
}

impl ExtensionsPanel {
    /// Creates a new idle [`ExtensionsPanel`] without allocating network/disk state upfront.
    #[must_use]
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel(EXT_WORKER_CHANNEL_CAP);
        Self {
            tab: ExtensionsTab::Marketplace,
            search_query: String::new(),
            themes_only: true,
            searching: false,
            installing_ids: HashSet::new(),
            marketplace_results: Vec::new(),
            installed: Vec::new(),
            vscode_local: Vec::new(),
            status_banner: None,
            scroll_offset: 0.0,
            initial_fetch_done: false,
            worker_pool: None,
            tx,
            rx,
        }
    }

    /// Binds the shared bounded [`UiWorkerPool`] so HTTP search, `.vsix` downloads, unzip,
    /// directory scans, and theme parsing run off the UI thread.
    pub fn set_worker_pool(&mut self, pool: Arc<UiWorkerPool>) {
        self.worker_pool = Some(pool);
    }

    /// Prepares the panel when opened: refreshes local installed list and triggers initial
    /// curated Open VSX theme fetch on first open.
    pub fn on_open(&mut self, ctx: &egui::Context) {
        self.refresh_installed_async(Some(ctx));
        if !self.initial_fetch_done {
            self.initial_fetch_done = true;
            self.trigger_search(ctx);
        }
    }

    /// Releases cached marketplace/VS Code scan vectors when closed to keep idle RAM tiny.
    pub fn on_close(&mut self) {
        self.vscode_local.clear();
        self.vscode_local.shrink_to_fit();
    }

    /// Re-scans `~/.config/vimrs/extensions` asynchronously when a worker pool is attached.
    pub fn refresh_installed(&mut self) {
        self.refresh_installed_async(None);
    }

    fn refresh_installed_async(&mut self, ctx: Option<&egui::Context>) {
        if let Some(pool) = self.worker_pool.as_ref() {
            let tx = self.tx.clone();
            let wake = ctx.cloned();
            pool.spawn_blocking_io(move || {
                let items = Config::extensions_dir()
                    .map(|dir| scan_extensions_dir(&dir, false))
                    .unwrap_or_default();
                let _ = tx.try_send(WorkerMessage::InstalledRefreshed(items));
                if let Some(w) = wake {
                    w.request_repaint();
                }
            });
            return;
        }
        self.installed = Config::extensions_dir()
            .map(|dir| scan_extensions_dir(&dir, false))
            .unwrap_or_default();
    }

    /// Scans `~/.vscode/extensions` for locally installed VS Code theme extensions.
    pub fn refresh_vscode_local(&mut self) {
        self.refresh_vscode_local_async(None);
    }

    fn refresh_vscode_local_async(&mut self, ctx: Option<&egui::Context>) {
        if let Some(pool) = self.worker_pool.as_ref() {
            let tx = self.tx.clone();
            let wake = ctx.cloned();
            pool.spawn_blocking_io(move || {
                let items = Config::vscode_extensions_dir()
                    .map(|dir| scan_extensions_dir(&dir, true))
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|e| !e.themes.is_empty())
                    .collect();
                let _ = tx.try_send(WorkerMessage::VsCodeLocalRefreshed(items));
                if let Some(w) = wake {
                    w.request_repaint();
                }
            });
            return;
        }
        self.vscode_local = Config::vscode_extensions_dir()
            .map(|dir| scan_extensions_dir(&dir, true))
            .unwrap_or_default()
            .into_iter()
            .filter(|e| !e.themes.is_empty())
            .collect();
    }

    /// Returns all currently installed extensions (used by Settings theme picker).
    #[must_use]
    pub fn installed_extensions(&self) -> &[InstalledExtension] {
        &self.installed
    }

    /// Handles text typing / Backspace / Enter while the Extensions panel is open.
    /// Returns `true` if `Esc` was pressed to dismiss the panel.
    pub fn handle_key_events(&mut self, events: &[egui::Event], ctx: &egui::Context) -> bool {
        for ev in events {
            match ev {
                egui::Event::Key {
                    key: egui::Key::Escape,
                    pressed: true,
                    ..
                } => return true,
                egui::Event::Key {
                    key: egui::Key::Enter,
                    pressed: true,
                    ..
                } => {
                    if self.tab == ExtensionsTab::Marketplace {
                        self.trigger_search(ctx);
                    }
                }
                egui::Event::Key {
                    key: egui::Key::Backspace,
                    pressed: true,
                    ..
                } => {
                    if self.tab == ExtensionsTab::Marketplace {
                        self.search_query.pop();
                    }
                }
                egui::Event::Text(text)
                | egui::Event::Ime(egui::ImeEvent::Commit(text))
                | egui::Event::Paste(text)
                    if self.tab == ExtensionsTab::Marketplace =>
                {
                    for ch in text.chars() {
                        if !ch.is_control() && self.search_query.len() < 80 {
                            self.search_query.push(ch);
                        }
                    }
                }
                _ => {}
            }
        }
        false
    }

    /// Applies vertical mouse-wheel scrolling inside the panel list.
    pub fn scroll_by(&mut self, delta_px: f32) {
        self.scroll_offset = (self.scroll_offset + delta_px).max(0.0);
    }

    /// Drains completed background search/install jobs and updates local state.
    pub fn poll_worker(&mut self) -> ExtensionsAction {
        let mut action = ExtensionsAction::None;
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                WorkerMessage::SearchFinished { result } => {
                    self.searching = false;
                    match result {
                        Ok(entries) => {
                            self.marketplace_results = entries;
                            self.scroll_offset = 0.0;
                            self.status_banner = None;
                        }
                        Err(err) => {
                            self.status_banner = Some((err, true));
                        }
                    }
                }
                WorkerMessage::InstalledRefreshed(items) => {
                    self.installed = items;
                }
                WorkerMessage::VsCodeLocalRefreshed(items) => {
                    self.vscode_local = items;
                }
                WorkerMessage::UninstallFinished { id, result } => match result {
                    Ok(items) => {
                        self.installed = items;
                        let msg = format!("Uninstalled {id}");
                        self.status_banner = Some((msg.clone(), false));
                        action = ExtensionsAction::NotifyInfo(msg);
                    }
                    Err(msg) => {
                        self.status_banner = Some((msg.clone(), true));
                        action = ExtensionsAction::NotifyError(msg);
                    }
                },
                WorkerMessage::ThemeLoaded(res) => match res {
                    Ok(loaded) => {
                        self.status_banner =
                            Some((format!("Applied theme \"{}\"", loaded.name), false));
                        action = ExtensionsAction::ApplyTheme(loaded);
                    }
                    Err(msg) => {
                        self.status_banner = Some((msg.clone(), true));
                        action = ExtensionsAction::NotifyError(msg);
                    }
                },
                WorkerMessage::InstallFinished { id, result } => {
                    self.installing_ids.remove(&id);
                    match result {
                        Ok((_dest, items, first_theme)) => {
                            self.installed = items;
                            if let Some((ext_display, theme)) = first_theme {
                                let msg = format!(
                                    "Installed {} & applied \"{}\"",
                                    ext_display, theme.name
                                );
                                self.status_banner = Some((msg, false));
                                action = ExtensionsAction::ApplyTheme(theme);
                            } else {
                                let msg = format!("Installed {id} into ~/.config/vimrs/extensions");
                                self.status_banner = Some((msg.clone(), false));
                                action = ExtensionsAction::NotifyInfo(msg);
                            }
                        }
                        Err(err) => {
                            self.status_banner = Some((err.clone(), true));
                            action = ExtensionsAction::NotifyError(err);
                        }
                    }
                }
            }
        }
        action
    }

    fn trigger_search(&mut self, ctx: &egui::Context) {
        let Some(pool) = self.worker_pool.as_ref() else {
            self.status_banner = Some(("Background HTTP worker unavailable".to_owned(), true));
            return;
        };
        let query = if self.search_query.trim().is_empty() {
            String::from("theme")
        } else {
            self.search_query.trim().to_owned()
        };
        let themes_only = self.themes_only;
        let tx = self.tx.clone();
        let wake = ctx.clone();
        let http = pool.http_client().clone();
        self.searching = true;
        self.status_banner = Some(("Searching Open VSX Registry...".to_owned(), false));

        pool.spawn_http(async move {
            let result = fetch_open_vsx_async(&http, &query, themes_only).await;
            let _ = tx.send(WorkerMessage::SearchFinished { result }).await;
            wake.request_repaint();
        });
    }

    fn trigger_install(&mut self, entry: &MarketplaceEntry, ctx: &egui::Context) {
        if self.installing_ids.contains(&entry.id) {
            return;
        }
        let Some(pool) = self.worker_pool.as_ref() else {
            self.status_banner = Some(("Background HTTP worker unavailable".to_owned(), true));
            return;
        };
        let Some(ext_dir) = Config::extensions_dir() else {
            self.status_banner = Some(("Could not resolve extensions directory".to_owned(), true));
            return;
        };
        let id = entry.id.clone();
        let url = entry.download_url.clone();
        let tx = self.tx.clone();
        let wake = ctx.clone();
        let http = pool.http_client().clone();
        self.installing_ids.insert(id.clone());
        self.status_banner = Some((format!("Downloading {}...", entry.display_name), false));

        pool.spawn_http(async move {
            let result = download_and_extract_vsix_async(&http, &id, &url, &ext_dir).await;
            let _ = tx.send(WorkerMessage::InstallFinished { id, result }).await;
            wake.request_repaint();
        });
    }

    fn uninstall_extension(&mut self, id: &str, ctx: &egui::Context) -> ExtensionsAction {
        let Some(ext) = self
            .installed
            .iter()
            .find(|e| e.id == id && !e.from_vscode_dir)
        else {
            return ExtensionsAction::None;
        };
        let dir = ext.install_dir.clone();
        if let Some(pool) = self.worker_pool.as_ref() {
            let ext_id = id.to_owned();
            let tx = self.tx.clone();
            let wake = ctx.clone();
            self.status_banner = Some((format!("Removing {ext_id}..."), false));
            pool.spawn_blocking_io(move || {
                let res = match std::fs::remove_dir_all(&dir) {
                    Ok(()) => Ok(Config::extensions_dir()
                        .map(|d| scan_extensions_dir(&d, false))
                        .unwrap_or_default()),
                    Err(err) => Err(format!("Failed to uninstall {ext_id}: {err}")),
                };
                let _ = tx.try_send(WorkerMessage::UninstallFinished {
                    id: ext_id,
                    result: res,
                });
                wake.request_repaint();
            });
            return ExtensionsAction::None;
        }

        match std::fs::remove_dir_all(&dir) {
            Ok(()) => {
                self.refresh_installed();
                let msg = format!("Uninstalled {id}");
                self.status_banner = Some((msg.clone(), false));
                ExtensionsAction::NotifyInfo(msg)
            }
            Err(err) => {
                let msg = format!("Failed to uninstall {id}: {err}");
                self.status_banner = Some((msg.clone(), true));
                ExtensionsAction::NotifyError(msg)
            }
        }
    }

    /// Paints the Extensions & VS Code Themes dialog centered inside `viewport_rect`.
    #[must_use]
    pub fn paint(
        &mut self,
        painter: &egui::Painter,
        viewport_rect: Rect,
        theme: &Theme,
        hover_pos: Option<Pos2>,
        primary_click: Option<Pos2>,
        ctx: &egui::Context,
    ) -> (ExtensionsAction, bool) {
        let mut action = self.poll_worker();
        let mut hovering_clickable = false;

        let ppp = painter.pixels_per_point().max(1.0);
        let palette = AiPalette::from_theme(theme);
        let is_light = palette.is_light;

        // Dim backdrop.
        painter.rect_filled(viewport_rect, CornerRadius::ZERO, palette.shadow_color);

        let card_w = 640.0_f32.min((viewport_rect.width() - 32.0).max(360.0));
        let card_h = 520.0_f32.min((viewport_rect.height() - 36.0).max(300.0));
        let card_rect = snap_rect_to_pixels(
            Rect::from_center_size(viewport_rect.center(), Vec2::new(card_w, card_h)),
            ppp,
        );

        // Crisp dialog shadow.
        for (expand, alpha) in [(6.0, 14_u8), (3.0, 22_u8)] {
            painter.rect_filled(
                card_rect
                    .expand(expand)
                    .translate(Vec2::new(0.0, expand * 0.45)),
                CornerRadius::same(10),
                with_alpha(palette.shadow_color, alpha),
            );
        }

        let card_bg = palette.elevated_bg;
        let sub_bg = palette.card_bg;
        let hover_bg = palette.hover_bg;
        let border = palette.border;
        let fg = palette.text_primary;
        let secondary_fg = palette.text_secondary;
        let muted = palette.text_muted;
        let accent = palette.accent;
        let accent_fg = palette.accent_fg;
        let accent_text = palette.accent_text;
        let success_col = palette.success;
        let error_col = palette.danger;

        painter.rect_filled(card_rect, CornerRadius::same(8), card_bg);
        painter.rect_stroke(
            card_rect,
            CornerRadius::same(8),
            Stroke::new(1.0 / ppp, palette.border_strong),
            StrokeKind::Inside,
        );

        // 1. Header + Segmented Tabs + Close button.
        let header_y = card_rect.min.y + 24.0;
        painter.text(
            Pos2::new(card_rect.min.x + 18.0, header_y),
            egui::Align2::LEFT_CENTER,
            "Extensions",
            FontId::proportional(15.0),
            fg,
        );
        painter.text(
            Pos2::new(card_rect.min.x + 102.0, header_y + 0.5),
            egui::Align2::LEFT_CENTER,
            "Open VSX · VS Code .vsix",
            FontId::proportional(11.5),
            muted,
        );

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
            return (ExtensionsAction::Close, hovering_clickable);
        }

        // Segmented tab control.
        let seg_y = card_rect.min.y + 48.0;
        let seg_rect = snap_rect_to_pixels(
            Rect::from_min_size(
                Pos2::new(card_rect.min.x + 18.0, seg_y),
                Vec2::new(348.0_f32.min(card_rect.width() - 36.0), 28.0),
            ),
            ppp,
        );
        painter.rect_filled(seg_rect, CornerRadius::same(7), sub_bg);
        let tabs = [
            (ExtensionsTab::Marketplace, "Marketplace"),
            (ExtensionsTab::Installed, "Installed"),
            (ExtensionsTab::VsCodeLocal, "VS Code Local"),
        ];
        let seg_w = seg_rect.width() / 3.0;
        for (idx, (tab_kind, label)) in tabs.into_iter().enumerate() {
            let item_rect = snap_rect_to_pixels(
                Rect::from_min_size(
                    Pos2::new(
                        seg_rect.min.x + idx as f32 * seg_w + 2.0,
                        seg_rect.min.y + 2.0,
                    ),
                    Vec2::new(seg_w - 4.0, seg_rect.height() - 4.0),
                ),
                ppp,
            );
            let active = self.tab == tab_kind;
            let hovered = hover_pos.is_some_and(|p| item_rect.contains(p));
            if active {
                painter.rect_filled(item_rect, CornerRadius::same(6), card_bg);
                painter.rect_stroke(
                    item_rect,
                    CornerRadius::same(6),
                    Stroke::new(1.0 / ppp, border),
                    StrokeKind::Inside,
                );
            } else if hovered {
                painter.rect_filled(item_rect, CornerRadius::same(6), hover_bg);
            }
            painter.text(
                item_rect.center(),
                egui::Align2::CENTER_CENTER,
                label,
                FontId::proportional(12.0),
                if active { fg } else { muted },
            );
            if hovered {
                hovering_clickable = true;
            }
            if primary_click.is_some_and(|p| item_rect.contains(p)) {
                self.tab = tab_kind;
                self.scroll_offset = 0.0;
                match tab_kind {
                    ExtensionsTab::Installed => self.refresh_installed_async(Some(ctx)),
                    ExtensionsTab::VsCodeLocal => self.refresh_vscode_local_async(Some(ctx)),
                    ExtensionsTab::Marketplace => {}
                }
            }
        }

        // Right-side "Themes only" filter pill when on Marketplace tab.
        if self.tab == ExtensionsTab::Marketplace {
            let pill_rect = snap_rect_to_pixels(
                Rect::from_min_size(
                    Pos2::new(card_rect.max.x - 122.0, seg_y + 2.0),
                    Vec2::new(104.0, 24.0),
                ),
                ppp,
            );
            let hovered = hover_pos.is_some_and(|p| pill_rect.contains(p));
            let pill_bg = if self.themes_only {
                palette.accent_soft
            } else if hovered {
                hover_bg
            } else {
                palette.pill_bg
            };
            painter.rect_filled(pill_rect, CornerRadius::same(6), pill_bg);
            painter.rect_stroke(
                pill_rect,
                CornerRadius::same(6),
                Stroke::new(
                    1.0 / ppp,
                    if self.themes_only {
                        with_alpha(accent, 0x66)
                    } else {
                        border
                    },
                ),
                StrokeKind::Inside,
            );
            painter.text(
                pill_rect.center(),
                egui::Align2::CENTER_CENTER,
                if self.themes_only {
                    "Themes Ready"
                } else {
                    "All Packages"
                },
                FontId::proportional(11.5),
                if self.themes_only { accent_fg } else { muted },
            );
            if hovered {
                hovering_clickable = true;
            }
            if primary_click.is_some_and(|p| pill_rect.contains(p)) {
                self.themes_only = !self.themes_only;
                self.trigger_search(ctx);
            }
        }

        // 2. Search bar (on Marketplace tab).
        let mut list_top = seg_rect.max.y + 12.0;
        if self.tab == ExtensionsTab::Marketplace {
            let search_rect = snap_rect_to_pixels(
                Rect::from_min_size(
                    Pos2::new(card_rect.min.x + 18.0, list_top),
                    Vec2::new(card_rect.width() - 116.0, 32.0),
                ),
                ppp,
            );
            painter.rect_filled(search_rect, CornerRadius::same(8), sub_bg);
            painter.rect_stroke(
                search_rect,
                CornerRadius::same(8),
                Stroke::new(1.0 / ppp, accent.linear_multiply(0.65)),
                StrokeKind::Inside,
            );
            let icon_rect =
                Rect::from_min_size(search_rect.min + Vec2::new(6.0, 4.0), Vec2::splat(24.0));
            paint_search_icon(painter, icon_rect, muted);

            let display_str = if self.search_query.is_empty() {
                "Type to search Open VSX (e.g. tokyo night, catppuccin, dracula) + Enter"
            } else {
                self.search_query.as_str()
            };
            let text_col = if self.search_query.is_empty() {
                muted
            } else {
                fg
            };
            let clip = painter.with_clip_rect(search_rect.shrink2(Vec2::new(32.0, 0.0)));
            let galley =
                clip.layout_no_wrap(display_str.to_owned(), FontId::proportional(12.5), text_col);
            let text_pos = Pos2::new(
                search_rect.min.x + 32.0,
                search_rect.center().y - galley.size().y * 0.5,
            );
            let text_w = galley.size().x;
            clip.galley(text_pos, galley, text_col);
            if !self.search_query.is_empty() {
                let cx = snap_to_pixel(text_pos.x + text_w + 1.5, ppp);
                painter.rect_filled(
                    Rect::from_min_size(
                        Pos2::new(cx, search_rect.center().y - 7.5),
                        Vec2::new(1.8, 15.0),
                    ),
                    CornerRadius::same(1),
                    accent,
                );
            }

            // Search action button.
            let go_rect = snap_rect_to_pixels(
                Rect::from_min_size(
                    Pos2::new(search_rect.max.x + 8.0, list_top),
                    Vec2::new(72.0, 32.0),
                ),
                ppp,
            );
            let go_hovered = hover_pos.is_some_and(|p| go_rect.contains(p));
            painter.rect_filled(
                go_rect,
                CornerRadius::same(8),
                if go_hovered {
                    accent.linear_multiply(1.1)
                } else {
                    accent
                },
            );
            painter.text(
                go_rect.center(),
                egui::Align2::CENTER_CENTER,
                if self.searching { "..." } else { "Search" },
                FontId::proportional(12.0),
                accent_text,
            );
            if go_hovered {
                hovering_clickable = true;
            }
            if primary_click.is_some_and(|p| go_rect.contains(p)) && !self.searching {
                self.trigger_search(ctx);
            }

            list_top = search_rect.max.y + 10.0;
        }

        // Optional status banner + honest low-RAM compatibility note.
        let footer_h = 28.0;
        let list_rect = Rect::from_min_max(
            Pos2::new(card_rect.min.x + 16.0, list_top),
            Pos2::new(card_rect.max.x - 16.0, card_rect.max.y - footer_h - 6.0),
        );

        let list_painter = painter.with_clip_rect(list_rect);
        let mut install_request: Option<MarketplaceEntry> = None;
        let mut uninstall_request: Option<String> = None;
        let mut apply_theme_request: Option<(PathBuf, String, String)> = None;

        match self.tab {
            ExtensionsTab::Marketplace => {
                if self.marketplace_results.is_empty() {
                    let msg = if self.searching {
                        "Loading extensions from open-vsx.org..."
                    } else {
                        "No results found. Try 'tokyo night', 'catppuccin', 'dracula', or 'nord'."
                    };
                    list_painter.text(
                        list_rect.center(),
                        egui::Align2::CENTER_CENTER,
                        msg,
                        FontId::proportional(12.5),
                        muted,
                    );
                } else {
                    let row_h = 66.0;
                    let max_scroll = (self.marketplace_results.len() as f32 * row_h
                        - list_rect.height())
                    .max(0.0);
                    self.scroll_offset = self.scroll_offset.clamp(0.0, max_scroll);

                    for (idx, entry) in self.marketplace_results.iter().enumerate() {
                        let y = list_rect.min.y + idx as f32 * row_h - self.scroll_offset;
                        if y + row_h < list_rect.min.y || y > list_rect.max.y {
                            continue;
                        }
                        let row_rect = snap_rect_to_pixels(
                            Rect::from_min_size(
                                Pos2::new(list_rect.min.x, y),
                                Vec2::new(list_rect.width(), row_h - 6.0),
                            ),
                            ppp,
                        );
                        let row_hovered = hover_pos
                            .is_some_and(|p| list_rect.contains(p) && row_rect.contains(p));
                        list_painter.rect_filled(
                            row_rect,
                            CornerRadius::same(8),
                            if row_hovered {
                                blend_color(sub_bg, hover_bg, 0.45)
                            } else {
                                sub_bg
                            },
                        );
                        list_painter.rect_stroke(
                            row_rect,
                            CornerRadius::same(8),
                            Stroke::new(
                                1.0 / ppp,
                                if row_hovered {
                                    palette.border_strong
                                } else {
                                    border
                                },
                            ),
                            StrokeKind::Inside,
                        );

                        // Title + version + publisher (ellipsis-truncated safely before button).
                        let text_max_w = (row_rect.width() - 118.0).max(80.0);
                        let title_font = FontId::proportional(13.0);
                        let title_text = truncate_text_to_width(
                            &list_painter,
                            &entry.display_name,
                            &title_font,
                            text_max_w,
                        );
                        list_painter.text(
                            Pos2::new(row_rect.min.x + 12.0, row_rect.min.y + 18.0),
                            egui::Align2::LEFT_CENTER,
                            title_text,
                            title_font,
                            fg,
                        );
                        let meta_line = format!(
                            "{}  ·  v{}  ·  {} downloads",
                            entry.id,
                            entry.version,
                            format_downloads(entry.download_count)
                        );
                        let meta_font = FontId::proportional(11.0);
                        let meta_text = truncate_text_to_width(
                            &list_painter,
                            &meta_line,
                            &meta_font,
                            text_max_w,
                        );
                        list_painter.text(
                            Pos2::new(row_rect.min.x + 12.0, row_rect.min.y + 34.0),
                            egui::Align2::LEFT_CENTER,
                            meta_text,
                            meta_font.clone(),
                            muted,
                        );
                        if !entry.description.is_empty() {
                            let desc_text = truncate_text_to_width(
                                &list_painter,
                                &entry.description,
                                &meta_font,
                                text_max_w,
                            );
                            list_painter.text(
                                Pos2::new(row_rect.min.x + 12.0, row_rect.min.y + 49.0),
                                egui::Align2::LEFT_CENTER,
                                desc_text,
                                meta_font,
                                secondary_fg,
                            );
                        }

                        // Action button (Install / Installing / Installed).
                        let already_installed = self.installed.iter().any(|e| e.id == entry.id);
                        let is_installing = self.installing_ids.contains(&entry.id);
                        let btn_rect = snap_rect_to_pixels(
                            Rect::from_min_size(
                                Pos2::new(row_rect.max.x - 94.0, row_rect.center().y - 13.0),
                                Vec2::new(82.0, 26.0),
                            ),
                            ppp,
                        );
                        let btn_hovered = hover_pos
                            .is_some_and(|p| list_rect.contains(p) && btn_rect.contains(p));
                        let (btn_label, btn_bg, btn_fg) = if is_installing {
                            ("Installing...", hover_bg, muted)
                        } else if already_installed {
                            (
                                "Installed",
                                blend_color(
                                    sub_bg,
                                    success_col,
                                    if is_light { 0.14 } else { 0.18 },
                                ),
                                success_col,
                            )
                        } else {
                            (
                                "Install",
                                if btn_hovered {
                                    accent.linear_multiply(1.1)
                                } else {
                                    accent
                                },
                                accent_text,
                            )
                        };
                        list_painter.rect_filled(btn_rect, CornerRadius::same(6), btn_bg);
                        list_painter.text(
                            btn_rect.center(),
                            egui::Align2::CENTER_CENTER,
                            btn_label,
                            FontId::proportional(11.5),
                            btn_fg,
                        );
                        if btn_hovered && !is_installing && !already_installed {
                            hovering_clickable = true;
                        }
                        if !already_installed
                            && !is_installing
                            && primary_click
                                .is_some_and(|p| list_rect.contains(p) && btn_rect.contains(p))
                        {
                            install_request = Some(entry.clone());
                        }
                    }
                }
            }
            ExtensionsTab::Installed | ExtensionsTab::VsCodeLocal => {
                let items: &[InstalledExtension] = if self.tab == ExtensionsTab::Installed {
                    &self.installed
                } else {
                    &self.vscode_local
                };
                if items.is_empty() {
                    let msg = if self.tab == ExtensionsTab::Installed {
                        "No extensions installed yet. Switch to Marketplace to install VS Code themes!"
                    } else {
                        "No VS Code theme extensions found in ~/.vscode/extensions."
                    };
                    list_painter.text(
                        list_rect.center(),
                        egui::Align2::CENTER_CENTER,
                        msg,
                        FontId::proportional(12.5),
                        muted,
                    );
                } else {
                    let row_h = 72.0;
                    let max_scroll = (items.len() as f32 * row_h - list_rect.height()).max(0.0);
                    self.scroll_offset = self.scroll_offset.clamp(0.0, max_scroll);

                    for (idx, ext) in items.iter().enumerate() {
                        let y = list_rect.min.y + idx as f32 * row_h - self.scroll_offset;
                        if y + row_h < list_rect.min.y || y > list_rect.max.y {
                            continue;
                        }
                        let row_rect = snap_rect_to_pixels(
                            Rect::from_min_size(
                                Pos2::new(list_rect.min.x, y),
                                Vec2::new(list_rect.width(), row_h - 6.0),
                            ),
                            ppp,
                        );
                        list_painter.rect_filled(row_rect, CornerRadius::same(8), sub_bg);
                        list_painter.rect_stroke(
                            row_rect,
                            CornerRadius::same(8),
                            Stroke::new(1.0 / ppp, border.linear_multiply(0.75)),
                            StrokeKind::Inside,
                        );

                        list_painter.text(
                            Pos2::new(row_rect.min.x + 12.0, row_rect.min.y + 17.0),
                            egui::Align2::LEFT_CENTER,
                            &ext.display_name,
                            FontId::proportional(13.0),
                            fg,
                        );
                        let has_native_web = matches!(
                            ext.id.as_str(),
                            "bradlc.vscode-tailwindcss"
                                | "formulahendry.auto-close-tag"
                                | "formulahendry.auto-rename-tag"
                                | "ecmel.vscode-html-css"
                        );
                        let badge = if !ext.themes.is_empty() {
                            format!(
                                "{} · v{} · {} theme(s)",
                                ext.id,
                                ext.version,
                                ext.themes.len()
                            )
                        } else if has_native_web {
                            format!(
                                "{} · v{} · Native Web/Tailwind/Auto-Tag Engine Active",
                                ext.id, ext.version
                            )
                        } else if ext.has_js_runtime {
                            format!(
                                "{} · v{} · VSIX (JS host disabled for low RAM)",
                                ext.id, ext.version
                            )
                        } else {
                            format!("{} · v{} · Declarative VSIX", ext.id, ext.version)
                        };
                        list_painter.text(
                            Pos2::new(row_rect.min.x + 12.0, row_rect.min.y + 33.0),
                            egui::Align2::LEFT_CENTER,
                            badge,
                            FontId::proportional(11.0),
                            muted,
                        );

                        // Theme apply chips (up to 3 clickable theme variants per extension).
                        let mut chip_x = row_rect.min.x + 12.0;
                        let chip_y = row_rect.min.y + 44.0;
                        let max_chip_x = row_rect.max.x - 92.0;
                        for t in ext.themes.iter().take(3) {
                            let chip_galley = list_painter.layout_no_wrap(
                                format!("Apply: {}", t.label),
                                FontId::proportional(11.0),
                                accent_fg,
                            );
                            let cw = (chip_galley.size().x + 12.0).min(170.0);
                            if chip_x + cw > max_chip_x {
                                break;
                            }
                            let chip_rect = snap_rect_to_pixels(
                                Rect::from_min_size(Pos2::new(chip_x, chip_y), Vec2::new(cw, 19.0)),
                                ppp,
                            );
                            let chip_hovered = hover_pos
                                .is_some_and(|p| list_rect.contains(p) && chip_rect.contains(p));
                            let chip_bg = if chip_hovered {
                                palette.pill_active_bg
                            } else {
                                palette.accent_soft
                            };
                            list_painter.rect_filled(chip_rect, CornerRadius::same(5), chip_bg);
                            list_painter.rect_stroke(
                                chip_rect,
                                CornerRadius::same(5),
                                Stroke::new(1.0 / ppp, with_alpha(accent, 0x55)),
                                StrokeKind::Inside,
                            );
                            let chip_clip =
                                list_painter.with_clip_rect(chip_rect.shrink2(Vec2::new(5.0, 0.0)));
                            chip_clip.galley(
                                Pos2::new(
                                    chip_rect.min.x + 6.0,
                                    chip_rect.center().y - chip_galley.size().y * 0.5,
                                ),
                                chip_galley,
                                accent_fg,
                            );
                            if chip_hovered {
                                hovering_clickable = true;
                            }
                            if primary_click
                                .is_some_and(|p| list_rect.contains(p) && chip_rect.contains(p))
                            {
                                apply_theme_request =
                                    Some((t.path.clone(), t.label.clone(), t.ui_theme.clone()));
                            }
                            chip_x += cw + 6.0;
                        }

                        // Uninstall button for Vimrs-managed extensions.
                        if !ext.from_vscode_dir {
                            let rm_rect = snap_rect_to_pixels(
                                Rect::from_min_size(
                                    Pos2::new(row_rect.max.x - 84.0, row_rect.center().y - 12.0),
                                    Vec2::new(72.0, 24.0),
                                ),
                                ppp,
                            );
                            let rm_hovered = hover_pos
                                .is_some_and(|p| list_rect.contains(p) && rm_rect.contains(p));
                            list_painter.rect_filled(
                                rm_rect,
                                CornerRadius::same(6),
                                if rm_hovered {
                                    blend_color(
                                        sub_bg,
                                        error_col,
                                        if is_light { 0.14 } else { 0.22 },
                                    )
                                } else {
                                    palette.pill_bg
                                },
                            );
                            list_painter.text(
                                rm_rect.center(),
                                egui::Align2::CENTER_CENTER,
                                "Remove",
                                FontId::proportional(11.0),
                                if rm_hovered { error_col } else { muted },
                            );
                            if rm_hovered {
                                hovering_clickable = true;
                            }
                            if primary_click
                                .is_some_and(|p| list_rect.contains(p) && rm_rect.contains(p))
                            {
                                uninstall_request = Some(ext.id.clone());
                            }
                        }
                    }
                }
            }
        }

        // 3. Footer status / honest low-RAM explanation.
        let footer_y = card_rect.max.y - footer_h * 0.5;
        painter.hline(
            (card_rect.min.x + 16.0)..=(card_rect.max.x - 16.0),
            card_rect.max.y - footer_h,
            Stroke::new(1.0 / ppp, border),
        );
        let (footer_text, footer_col) = match &self.status_banner {
            Some((msg, is_err)) => (msg.as_str(), if *is_err { error_col } else { accent }),
            None => (
                "VS Code .vsix Themes apply live (:colo <name>). JS runtime extensions skipped to stay <25 MB RAM.",
                muted,
            ),
        };
        painter.text(
            Pos2::new(card_rect.min.x + 18.0, footer_y),
            egui::Align2::LEFT_CENTER,
            footer_text,
            FontId::proportional(11.0),
            footer_col,
        );

        // Execute deferred button actions outside borrows.
        if let Some(entry) = install_request {
            self.trigger_install(&entry, ctx);
        }
        if let Some(id) = uninstall_request {
            action = self.uninstall_extension(&id, ctx);
        }
        if let Some((path, label, ui_theme)) = apply_theme_request {
            if let Some(pool) = self.worker_pool.as_ref() {
                let tx = self.tx.clone();
                let wake = ctx.clone();
                self.status_banner = Some((format!("Loading theme \"{label}\"..."), false));
                pool.spawn_blocking_io(move || {
                    let res = load_vscode_theme_file(&path, Some(&label), Some(&ui_theme))
                        .map_err(|err| format!("Failed to load theme: {err}"));
                    let _ = tx.try_send(WorkerMessage::ThemeLoaded(res));
                    wake.request_repaint();
                });
            } else {
                match load_vscode_theme_file(&path, Some(&label), Some(&ui_theme)) {
                    Ok(loaded) => {
                        self.status_banner =
                            Some((format!("Applied theme \"{}\"", loaded.name), false));
                        action = ExtensionsAction::ApplyTheme(loaded);
                    }
                    Err(err) => {
                        let msg = format!("Failed to load theme: {err}");
                        self.status_banner = Some((msg.clone(), true));
                        action = ExtensionsAction::NotifyError(msg);
                    }
                }
            }
        }

        (action, hovering_clickable)
    }
}

fn format_downloads(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}K", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

fn percent_encode_query(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 2);
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(b));
        } else if b == b' ' {
            out.push('+');
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn is_safe_ext_id(id: &str) -> bool {
    !id.is_empty()
        && !id.contains("..")
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

async fn fetch_open_vsx_async(
    http: &reqwest::Client,
    query: &str,
    themes_only: bool,
) -> Result<Vec<MarketplaceEntry>, String> {
    let encoded = percent_encode_query(query);
    let url = if themes_only {
        format!("https://open-vsx.org/api/-/search?query={encoded}&category=Themes&size=20")
    } else {
        format!("https://open-vsx.org/api/-/search?query={encoded}&size=20")
    };

    let resp = http
        .get(&url)
        .send()
        .await
        .map_err(|err| format!("Open VSX request failed: {err}"))?;
    if !resp.status().is_success() {
        return Err(format!("Open VSX returned HTTP {}", resp.status()));
    }
    let json: Value = resp
        .json()
        .await
        .map_err(|err| format!("Invalid Open VSX JSON: {err}"))?;

    let Some(arr) = json.get("extensions").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };

    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(ns) = item.get("namespace").and_then(Value::as_str) else {
            continue;
        };
        let Some(name) = item.get("name").and_then(Value::as_str) else {
            continue;
        };
        let Some(download_url) = item
            .get("files")
            .and_then(|f| f.get("download"))
            .and_then(Value::as_str)
        else {
            continue;
        };
        let id = format!("{ns}.{name}");
        if !is_safe_ext_id(&id) || !download_url.starts_with("https://open-vsx.org/") {
            continue;
        }
        let display_name = item
            .get("displayName")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(name)
            .to_owned();
        let description = item
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let version = item
            .get("version")
            .and_then(Value::as_str)
            .unwrap_or("0.0.0")
            .to_owned();
        let download_count = item
            .get("downloadCount")
            .and_then(Value::as_u64)
            .unwrap_or(0);

        out.push(MarketplaceEntry {
            id,
            namespace: ns.to_owned(),
            name: name.to_owned(),
            display_name,
            description,
            version,
            download_count,
            download_url: download_url.to_owned(),
            is_theme: themes_only,
        });
    }

    Ok(out)
}

async fn download_and_extract_vsix_async(
    http: &reqwest::Client,
    id: &str,
    url: &str,
    ext_root: &Path,
) -> Result<(PathBuf, Vec<InstalledExtension>, Option<(String, Theme)>), String> {
    if !is_safe_ext_id(id) || !url.starts_with("https://open-vsx.org/") {
        return Err("Refused unsafe extension identifier or download URL".to_owned());
    }

    let resp = http
        .get(url)
        .send()
        .await
        .map_err(|err| format!("Download failed: {err}"))?;
    if !resp.status().is_success() {
        return Err(format!("Download failed: HTTP {}", resp.status()));
    }
    if let Some(len) = resp.content_length() {
        if len > MAX_VSIX_DOWNLOAD_BYTES as u64 {
            return Err("Download refused: .vsix archive exceeds 32 MiB safety limit".to_owned());
        }
    }
    let bytes = resp
        .bytes()
        .await
        .map_err(|err| format!("Download body read failed: {err}"))?;
    if bytes.len() > MAX_VSIX_DOWNLOAD_BYTES {
        return Err("Download refused: .vsix archive exceeds 32 MiB safety limit".to_owned());
    }

    let tmp_vsix = std::env::temp_dir().join(format!("vimrs-{}-{id}.vsix", std::process::id()));
    tokio::fs::create_dir_all(ext_root)
        .await
        .map_err(|err| format!("Cannot create extensions dir: {err}"))?;
    tokio::fs::write(&tmp_vsix, &bytes)
        .await
        .map_err(|err| format!("Failed to stage .vsix download: {err}"))?;

    let dest = ext_root.join(id);
    let _ = tokio::fs::remove_dir_all(&dest).await;
    if let Err(err) = tokio::fs::create_dir_all(&dest).await {
        let _ = tokio::fs::remove_file(&tmp_vsix).await;
        return Err(format!("Cannot create extension folder: {err}"));
    }

    let uz = tokio::process::Command::new("unzip")
        .arg("-oq")
        .arg(&tmp_vsix)
        .arg("-d")
        .arg(&dest)
        .output()
        .await;
    let _ = tokio::fs::remove_file(&tmp_vsix).await;

    let output = uz.map_err(|err| format!("unzip unavailable: {err}"))?;
    if !output.status.success() {
        let _ = tokio::fs::remove_dir_all(&dest).await;
        return Err(format!(
            "Failed to unpack .vsix: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }

    let ext_root_owned = ext_root.to_path_buf();
    let ext_id = id.to_owned();
    let (items, loaded_theme) = tokio::task::spawn_blocking(move || {
        let items = scan_extensions_dir(&ext_root_owned, false);
        let first_theme = items.iter().find(|e| e.id == ext_id).and_then(|ext| {
            let t = ext.themes.first()?;
            load_vscode_theme_file(&t.path, Some(&t.label), Some(&t.ui_theme))
                .ok()
                .map(|loaded| (ext.display_name.clone(), loaded))
        });
        (items, first_theme)
    })
    .await
    .map_err(|err| format!("Extension scan failed: {err}"))?;

    Ok((dest, items, loaded_theme))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_encoding_and_id_validation_handle_edge_cases() {
        assert_eq!(percent_encode_query("tokyo night"), "tokyo+night");
        assert_eq!(percent_encode_query("c++"), "c%2B%2B");
        assert!(is_safe_ext_id("enkia.tokyo-night"));
        assert!(!is_safe_ext_id("../evil"));
        assert!(!is_safe_ext_id("bad/path"));
        assert_eq!(format_downloads(182_318), "182.3K");
        assert_eq!(format_downloads(2_500_000), "2.5M");
    }
}
