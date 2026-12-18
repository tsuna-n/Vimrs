//! Lazy-loaded, low-RAM collapsible workspace file explorer sidebar.
//!
//! Reads only the root directory and explicitly expanded folders on demand—never recursively
//! indexing the filesystem—so memory footprint remains a few kilobytes even in huge repositories.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use egui::{CornerRadius, FontId, Pos2, Rect, Stroke, Vec2};
use tokio::sync::mpsc;
use vimrs::config::Theme;

use crate::grid::{snap_rect_to_pixels, snap_to_pixel};
use crate::icons::{
    file_extension_accent, paint_chevron_icon, paint_file_icon, paint_folder_icon, paint_plus_icon,
    paint_refresh_icon,
};
use crate::ui_theme::{truncate_text_to_width, with_alpha, AiPalette};
use crate::worker_pool::UiWorkerPool;

const SIDEBAR_WORKER_CAP: usize = 8;

/// Default width of the collapsible sidebar in logical pixels.
pub const SIDEBAR_WIDTH: f32 = 224.0;
/// Height of the sidebar header strip in logical pixels.
const HEADER_HEIGHT: f32 = 30.0;
/// Height of each file/folder row in logical pixels.
const ROW_HEIGHT: f32 = 25.0;
/// Maximum entries loaded per expanded directory to protect RAM on huge folders.
const MAX_ENTRIES_PER_DIR: usize = 256;

/// Directories omitted from the sidebar tree by default to stay fast and focused.
const IGNORED_DIRS: &[&str] = &[".git", "target", "node_modules", ".DS_Store", "__pycache__"];

/// A single visible row inside the flattened sidebar tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SidebarRow {
    /// Full path on disk.
    pub path: PathBuf,
    /// Display basename.
    pub name: String,
    /// Nesting depth (`0` for root children).
    pub depth: usize,
    /// Whether this entry is a directory.
    pub is_dir: bool,
    /// Whether this directory is currently expanded.
    pub expanded: bool,
}

/// Action emitted when the user interacts with [`FileSidebar`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SidebarAction {
    /// No action taken.
    None,
    /// Open the clicked file path in the active editor window.
    OpenFile(PathBuf),
    /// Create a new untitled buffer tab from the sidebar header `+` button.
    NewFile,
}

/// Stateful, lazy-loaded file explorer sidebar backed by the shared [`UiWorkerPool`] so
/// directory reads never block UI frames.
#[derive(Debug)]
pub struct FileSidebar {
    root: PathBuf,
    expanded_dirs: HashSet<PathBuf>,
    rows: Vec<SidebarRow>,
    scroll_offset: f32,
    loaded: bool,
    loading: bool,
    generation: u64,
    worker_pool: Option<Arc<UiWorkerPool>>,
    wake_ctx: Option<egui::Context>,
    tx: mpsc::Sender<(u64, Vec<SidebarRow>)>,
    rx: mpsc::Receiver<(u64, Vec<SidebarRow>)>,
}

impl FileSidebar {
    /// Creates a new [`FileSidebar`] rooted at `root` without eagerly reading disk.
    #[must_use]
    pub fn new(root: PathBuf) -> Self {
        let (tx, rx) = mpsc::channel(SIDEBAR_WORKER_CAP);
        Self {
            root,
            expanded_dirs: HashSet::new(),
            rows: Vec::new(),
            scroll_offset: 0.0,
            loaded: false,
            loading: false,
            generation: 0,
            worker_pool: None,
            wake_ctx: None,
            tx,
            rx,
        }
    }

    /// Binds the shared bounded [`UiWorkerPool`] so directory traversals execute off the UI thread.
    pub fn set_worker_pool(&mut self, pool: Arc<UiWorkerPool>, wake: egui::Context) {
        self.worker_pool = Some(pool);
        self.wake_ctx = Some(wake);
    }

    /// Drains any completed background directory snapshot into [`FileSidebar::rows`].
    pub fn poll_worker(&mut self) {
        while let Ok((gen, next_rows)) = self.rx.try_recv() {
            if gen == self.generation {
                self.rows = next_rows;
                self.loaded = true;
                self.loading = false;
            }
        }
    }

    /// Returns the root directory path displayed by this sidebar.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Ensures the visible row list has been scheduled/loaded at least once (lazy init).
    pub fn ensure_loaded(&mut self) {
        self.poll_worker();
        if !self.loaded && !self.loading {
            self.refresh();
        }
    }

    /// Re-reads the root directory and any currently expanded subdirectories asynchronously when
    /// a worker pool is attached (never blocking the UI frame loop).
    pub fn refresh(&mut self) {
        if let Some(pool) = self.worker_pool.as_ref() {
            self.generation = self.generation.saturating_add(1);
            let gen = self.generation;
            let root = self.root.clone();
            let expanded = self.expanded_dirs.clone();
            let tx = self.tx.clone();
            let wake = self.wake_ctx.clone();
            self.loading = true;
            pool.spawn_blocking_io(move || {
                let mut rows = Vec::new();
                collect_dir_entries(&root, 0, &expanded, &mut rows);
                let _ = tx.try_send((gen, rows));
                if let Some(ctx) = wake {
                    ctx.request_repaint();
                }
            });
            return;
        }

        // Synchronous fallback only for headless unit tests without a worker pool.
        self.rows.clear();
        let root = self.root.clone();
        collect_dir_entries(&root, 0, &self.expanded_dirs, &mut self.rows);
        self.loaded = true;
        self.loading = false;
    }

    /// Scrolls the sidebar vertically by `delta_px` (positive scrolls down).
    pub fn scroll_by(&mut self, delta_px: f32, viewport_height: f32) {
        let content_h = self.rows.len() as f32 * ROW_HEIGHT + 12.0;
        let max_scroll = (content_h - viewport_height).max(0.0);
        self.scroll_offset = (self.scroll_offset + delta_px).clamp(0.0, max_scroll);
    }

    /// Releases cached directory rows when the sidebar is closed to minimize idle RAM.
    pub fn clear_cache(&mut self) {
        self.rows.clear();
        self.rows.shrink_to_fit();
        self.loaded = false;
        self.loading = false;
        self.generation = self.generation.saturating_add(1);
    }

    /// Paints the workspace file explorer sidebar inside `rect` and handles folder/file clicks.
    #[must_use]
    pub fn paint(
        &mut self,
        painter: &egui::Painter,
        rect: Rect,
        active_file: Option<&Path>,
        theme: &Theme,
        hover_pos: Option<Pos2>,
        primary_click: Option<Pos2>,
    ) -> (SidebarAction, bool) {
        self.ensure_loaded();

        let painter = painter.with_clip_rect(rect);
        let ppp = painter.pixels_per_point().max(1.0);
        let is_light = theme.is_light();
        let palette = AiPalette::from_theme(theme);

        let bg = palette.surface_bg;
        let border = palette.border;
        let fg = palette.text_primary;
        let secondary_fg = palette.text_secondary;
        let muted_fg = palette.text_muted;
        let accent = palette.accent;
        let accent_fg = palette.accent_fg;
        let hover_bg = palette.hover_bg;
        let active_bg = palette.pill_active_bg;

        // 1. Background and right 1px hairline border.
        painter.rect_filled(rect, CornerRadius::ZERO, bg);
        let right_x = snap_to_pixel(rect.max.x - 1.0 / ppp, ppp);
        painter.vline(right_x, rect.y_range(), Stroke::new(1.0 / ppp, border));

        let mut action = SidebarAction::None;
        let mut hovering_clickable = false;

        // 2. Compact workspace header with Refresh + New File buttons and hairline divider.
        let header_rect = Rect::from_min_size(rect.min, Vec2::new(rect.width(), HEADER_HEIGHT));
        let root_title = self
            .root
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("WORKSPACE")
            .to_ascii_uppercase();
        let header_font = FontId::proportional(10.5);
        let header_title = truncate_text_to_width(
            &painter,
            &root_title,
            &header_font,
            (header_rect.width() - 66.0).max(40.0),
        );
        painter.text(
            Pos2::new(header_rect.min.x + 12.0, header_rect.center().y),
            egui::Align2::LEFT_CENTER,
            header_title,
            header_font,
            muted_fg,
        );
        let new_btn = snap_rect_to_pixels(
            Rect::from_center_size(
                Pos2::new(header_rect.max.x - 16.0, header_rect.center().y),
                Vec2::splat(22.0),
            ),
            ppp,
        );
        let new_hov = hover_pos.is_some_and(|p| new_btn.contains(p));
        if new_hov {
            painter.rect_filled(new_btn, CornerRadius::same(4), hover_bg);
            hovering_clickable = true;
        }
        paint_plus_icon(&painter, new_btn, if new_hov { fg } else { muted_fg });
        if primary_click.is_some_and(|p| new_btn.contains(p)) {
            action = SidebarAction::NewFile;
        }

        let refresh_btn = snap_rect_to_pixels(
            Rect::from_center_size(
                Pos2::new(new_btn.min.x - 14.0, header_rect.center().y),
                Vec2::splat(22.0),
            ),
            ppp,
        );
        let refresh_hov = hover_pos.is_some_and(|p| refresh_btn.contains(p));
        if refresh_hov {
            painter.rect_filled(refresh_btn, CornerRadius::same(4), hover_bg);
            hovering_clickable = true;
        }
        paint_refresh_icon(
            &painter,
            refresh_btn.shrink(2.0),
            if refresh_hov { fg } else { muted_fg },
        );
        let trigger_refresh = primary_click.is_some_and(|p| refresh_btn.contains(p));

        let header_sep_y = snap_to_pixel(header_rect.max.y - 1.0 / ppp, ppp);
        painter.hline(
            (rect.min.x + 8.0)..=(rect.max.x - 9.0),
            header_sep_y,
            Stroke::new(1.0 / ppp, with_alpha(border, 0xB0)),
        );

        // 3. Scrollable list area with explicit loading & empty states.
        let list_rect = Rect::from_min_max(
            Pos2::new(rect.min.x, header_rect.max.y),
            Pos2::new(rect.max.x - 1.0, rect.max.y),
        );
        let list_painter = painter.with_clip_rect(list_rect);

        if self.rows.is_empty() {
            let cy = list_rect.min.y + (list_rect.height() * 0.28).clamp(28.0, 72.0);
            let (title, hint) = if self.loading {
                ("Loading workspace…", "Reading project files")
            } else {
                ("Empty folder", "Click + above to create a file")
            };
            list_painter.text(
                Pos2::new(list_rect.center().x, cy),
                egui::Align2::CENTER_CENTER,
                title,
                FontId::proportional(12.0),
                secondary_fg,
            );
            list_painter.text(
                Pos2::new(list_rect.center().x, cy + 18.0),
                egui::Align2::CENTER_CENTER,
                hint,
                FontId::proportional(11.0),
                muted_fg,
            );
            return (action, hovering_clickable);
        }

        let row_font = FontId::proportional(12.5);

        let mut toggle_dir: Option<PathBuf> = None;

        // Clamp scroll offset in case rows shrank.
        let content_h = self.rows.len() as f32 * ROW_HEIGHT + 12.0;
        let max_scroll = (content_h - list_rect.height()).max(0.0);
        self.scroll_offset = self.scroll_offset.clamp(0.0, max_scroll);

        // Compute strictly visible index window so large directories paint in O(visible_rows).
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let first_idx = (self.scroll_offset / ROW_HEIGHT).floor().max(0.0) as usize;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let visible_count = (list_rect.height() / ROW_HEIGHT).ceil().max(1.0) as usize + 1;
        let end_idx = (first_idx + visible_count).min(self.rows.len());
        let guide_stroke = Stroke::new(1.0 / ppp, with_alpha(border, 0xAA));

        for (idx, row) in self.rows[first_idx..end_idx].iter().enumerate() {
            let abs_idx = first_idx + idx;
            let row_y = list_rect.min.y + 4.0 + abs_idx as f32 * ROW_HEIGHT - self.scroll_offset;
            let row_rect = snap_rect_to_pixels(
                Rect::from_min_size(
                    Pos2::new(list_rect.min.x + 6.0, row_y),
                    Vec2::new((list_rect.width() - 12.0).max(0.0), ROW_HEIGHT - 2.0),
                ),
                ppp,
            );

            let is_selected = active_file.is_some_and(|p| p == row.path);
            let is_hovered =
                hover_pos.is_some_and(|p| list_rect.contains(p) && row_rect.contains(p));

            if is_selected {
                list_painter.rect_filled(row_rect, CornerRadius::same(4), active_bg);
                let rail_rect = snap_rect_to_pixels(
                    Rect::from_min_size(
                        Pos2::new(row_rect.min.x, row_rect.min.y + 3.0),
                        Vec2::new(2.5, (row_rect.height() - 6.0).max(4.0)),
                    ),
                    ppp,
                );
                list_painter.rect_filled(rail_rect, CornerRadius::same(1), accent);
            } else if is_hovered {
                list_painter.rect_filled(row_rect, CornerRadius::same(4), hover_bg);
            }

            // Subtle vertical tree indent guides for nested entries.
            for level in 0..row.depth.min(8) {
                let gx = snap_to_pixel(row_rect.min.x + 11.0 + level as f32 * 14.0, ppp);
                list_painter.vline(gx, row_rect.min.y..=row_rect.max.y, guide_stroke);
            }

            let indent = 8.0 + (row.depth.min(8) as f32) * 14.0;
            let center_y = row_rect.center().y;
            let mut x = row_rect.min.x + indent;

            if row.is_dir {
                paint_chevron_icon(
                    &list_painter,
                    Pos2::new(x + 3.0, center_y),
                    row.expanded,
                    if is_hovered { fg } else { muted_fg },
                );
                x += 12.0;
                paint_folder_icon(
                    &list_painter,
                    Pos2::new(x + 5.0, center_y),
                    if is_selected { accent_fg } else { muted_fg },
                );
                x += 16.0;
            } else {
                x += 10.0;
                let file_icon_color = if is_selected {
                    accent_fg
                } else {
                    file_extension_accent(&row.name, is_light).unwrap_or(muted_fg)
                };
                paint_file_icon(
                    &list_painter,
                    Pos2::new(x + 4.0, center_y),
                    file_icon_color,
                );
                x += 15.0;
            }

            let text_color = if is_selected {
                accent_fg
            } else if row.is_dir {
                fg
            } else {
                secondary_fg
            };

            let label_clip = Rect::from_min_max(
                Pos2::new(x, row_rect.min.y),
                Pos2::new((row_rect.max.x - 6.0).max(x), row_rect.max.y),
            );
            let label_painter = list_painter.with_clip_rect(label_clip);
            let display_name =
                truncate_text_to_width(&label_painter, &row.name, &row_font, label_clip.width());
            let galley = label_painter.layout_no_wrap(display_name, row_font.clone(), text_color);
            label_painter.galley(
                Pos2::new(x, center_y - galley.size().y * 0.5),
                galley,
                text_color,
            );

            if is_hovered {
                hovering_clickable = true;
            }
            if primary_click.is_some_and(|p| list_rect.contains(p) && row_rect.contains(p)) {
                if row.is_dir {
                    toggle_dir = Some(row.path.clone());
                } else {
                    action = SidebarAction::OpenFile(row.path.clone());
                }
            }
        }

        if let Some(dir_path) = toggle_dir {
            if !self.expanded_dirs.remove(&dir_path) {
                self.expanded_dirs.insert(dir_path);
            }
            self.refresh();
        } else if trigger_refresh {
            self.refresh();
        }

        (action, hovering_clickable)
    }
}

fn collect_dir_entries(
    dir: &Path,
    depth: usize,
    expanded_dirs: &HashSet<PathBuf>,
    out_rows: &mut Vec<SidebarRow>,
) {
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<(bool, String, PathBuf)> = Vec::new();
    for entry in read_dir.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if IGNORED_DIRS.contains(&name.as_str()) {
            continue;
        }
        let path = entry.path();
        let is_dir = entry.file_type().is_ok_and(|ft| ft.is_dir());
        entries.push((is_dir, name, path));
        if entries.len() >= MAX_ENTRIES_PER_DIR {
            break;
        }
    }

    // Folders first, then case-insensitive alphabetical order (Finder style).
    entries.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.to_ascii_lowercase().cmp(&b.1.to_ascii_lowercase()))
    });

    for (is_dir, name, path) in entries {
        let expanded = is_dir && expanded_dirs.contains(&path);
        out_rows.push(SidebarRow {
            path: path.clone(),
            name,
            depth,
            is_dir,
            expanded,
        });
        if expanded && depth < 6 {
            collect_dir_entries(&path, depth + 1, expanded_dirs, out_rows);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sidebar_loads_lazily_and_clears_cache_cleanly() {
        let mut sidebar =
            FileSidebar::new(std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        assert!(!sidebar.loaded);
        assert!(sidebar.rows.is_empty());

        sidebar.ensure_loaded();
        assert!(sidebar.loaded);

        sidebar.clear_cache();
        assert!(!sidebar.loaded);
        assert!(sidebar.rows.is_empty());
    }

    #[test]
    fn sidebar_renders_empty_state_and_active_file_in_dark_and_light() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let empty_dir = dir.path().join("empty");
        std::fs::create_dir_all(&empty_dir).expect("create empty dir");

        let ctx = egui::Context::default();
        for theme in [Theme::macos_dark(), Theme::macos_light()] {
            let mut empty_sidebar = FileSidebar::new(empty_dir.clone());
            let out_empty = ctx.run(egui::RawInput::default(), |ctx| {
                let painter = ctx.layer_painter(egui::LayerId::background());
                let rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(SIDEBAR_WIDTH, 420.0));
                let (act, _) = empty_sidebar.paint(&painter, rect, None, &theme, None, None);
                assert_eq!(act, SidebarAction::None);
            });
            assert!(!out_empty.shapes.is_empty());

            let sample_file = dir
                .path()
                .join("very_long_component_filename_for_truncation.rs");
            std::fs::write(&sample_file, "fn main() {}\n").expect("write file");
            let mut populated = FileSidebar::new(dir.path().to_path_buf());
            let out_pop = ctx.run(egui::RawInput::default(), |ctx| {
                let painter = ctx.layer_painter(egui::LayerId::background());
                let rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(SIDEBAR_WIDTH, 420.0));
                let (act, _) = populated.paint(
                    &painter,
                    rect,
                    Some(sample_file.as_path()),
                    &theme,
                    Some(Pos2::new(24.0, 42.0)),
                    None,
                );
                assert_eq!(act, SidebarAction::None);
            });
            assert!(!out_pop.shapes.is_empty());
        }
    }
}
