//! Zero-dependency Markdown, fenced code block, and unified diff renderer for `egui::Ui`.
//!
//! Used by both the AI Team chat timeline and the AI Code Assist preview palette so
//! responses render with clean typography, copyable/insertable code blocks, and
//! color-coded diffs without adding external crate dependencies.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};

use egui::text::LayoutJob;
use egui::{Color32, CornerRadius, FontFamily, FontId, Margin, Stroke, TextFormat, Vec2};
use lru::LruCache;

use crate::icons::{paint_copy_icon, paint_insert_icon};
use crate::ui_theme::{icon_button, with_alpha, AiPalette};

/// Bounded LRU capacity for parsed Markdown AST blocks cached across UI frames.
const MARKDOWN_AST_CACHE_CAP: usize = 256;

type MarkdownAstLru = LruCache<(u64, u64), Arc<Vec<MarkdownBlock>>>;

#[derive(Clone)]
struct MarkdownAstCache {
    inner: Arc<Mutex<MarkdownAstLru>>,
}

impl MarkdownAstCache {
    fn for_ctx(ctx: &egui::Context) -> Self {
        let id = egui::Id::new("vimrs_markdown_ast_cache_v1");
        ctx.data_mut(|d| {
            if let Some(existing) = d.get_temp::<Self>(id) {
                return existing;
            }
            let cap = NonZeroUsize::new(MARKDOWN_AST_CACHE_CAP).unwrap_or(NonZeroUsize::MIN);
            let fresh = Self {
                inner: Arc::new(Mutex::new(LruCache::new(cap))),
            };
            d.insert_temp(id, fresh.clone());
            fresh
        })
    }
}

fn hash_str_with_len(text: &str) -> u64 {
    let mut h = DefaultHasher::new();
    text.len().hash(&mut h);
    text.hash(&mut h);
    h.finish()
}

/// Parses Markdown content with a bounded 256-entry `LruCache<(salt_hash, text_hash), Arc<Vec<MarkdownBlock>>>`
/// stored in `ctx` so 60ms streaming ticks reuse cached AST blocks in O(1).
#[must_use]
pub fn parse_markdown_cached(
    ctx: &egui::Context,
    salt_hash: u64,
    text: &str,
) -> Arc<Vec<MarkdownBlock>> {
    let text_hash = hash_str_with_len(text);
    let key = (salt_hash, text_hash);
    let cache = MarkdownAstCache::for_ctx(ctx);
    if let Ok(mut guard) = cache.inner.lock() {
        if let Some(hit) = guard.get(&key) {
            return Arc::clone(hit);
        }
    }
    let parsed = Arc::new(parse_markdown(text));
    if let Ok(mut guard) = cache.inner.lock() {
        guard.put(key, Arc::clone(&parsed));
    }
    parsed
}

/// Interactive action emitted from a rendered Markdown code block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MarkdownAction {
    /// Copy the fenced code block's raw text to the system clipboard.
    Copy(String),
    /// Insert the fenced code block's raw text into the active editor buffer at the cursor.
    InsertCode(String),
}

/// Block-level element parsed from a Markdown string.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MarkdownBlock {
    /// ATX heading (`#`, `##`, `###`, `####`).
    Heading {
        /// Heading level (`1..=4`).
        level: u8,
        /// Inline text content of the heading.
        text: String,
    },
    /// Standard wrapped paragraph with inline formatting.
    Paragraph(String),
    /// Unordered list item (`- `, `* `, `+ `).
    BulletItem(String),
    /// Ordered list item (`1. `, `2. `, ...).
    NumberedItem {
        /// Original numeric marker (e.g. `"1."`).
        number: String,
        /// Item body text.
        text: String,
    },
    /// Blockquote (`> ...`).
    BlockQuote(String),
    /// Thematic horizontal divider (`---`, `***`, `___`).
    HorizontalRule,
    /// Fenced code block (```` ```lang ... ``` ````), including unclosed streaming fences.
    CodeBlock {
        /// Optional language tag after the opening fence (may be empty).
        language: String,
        /// Raw code body.
        code: String,
    },
}

/// Inline styled span within a Markdown paragraph, heading, or list item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InlineSpan {
    /// Unstyled plain text.
    Plain(String),
    /// Strong / bold emphasis (`**text**` or `__text__`).
    Bold(String),
    /// Italic emphasis (`*text*`).
    Italic(String),
    /// Inline monospace code span (`` `code` ``).
    Code(String),
}

/// A single line rendered in a unified diff card.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiffViewLine<'a> {
    /// Diff marker: `'+'` (added), `'-'` (removed), `' '` (context), or `'@'` (file/hunk header).
    pub kind: char,
    /// Line text without the leading diff marker (or raw header text for `'@'`).
    pub text: &'a str,
}

impl<'a> DiffViewLine<'a> {
    /// Creates a [`DiffViewLine`] from an explicit `(kind, text)` pair.
    #[must_use]
    pub const fn new(kind: char, text: &'a str) -> Self {
        Self { kind, text }
    }

    /// Parses a raw unified diff line (e.g. `"+added"`, `"-removed"`, `"--- path"`, `"@@ ... @@"`).
    #[must_use]
    pub fn parse_unified(raw: &'a str) -> Self {
        if raw.starts_with("--- ") || raw.starts_with("+++ ") || raw.starts_with("@@ ") {
            Self {
                kind: '@',
                text: raw,
            }
        } else if let Some(rest) = raw.strip_prefix('+') {
            Self {
                kind: '+',
                text: rest,
            }
        } else if let Some(rest) = raw.strip_prefix('-') {
            Self {
                kind: '-',
                text: rest,
            }
        } else if let Some(rest) = raw.strip_prefix(' ') {
            Self {
                kind: ' ',
                text: rest,
            }
        } else {
            Self {
                kind: ' ',
                text: raw,
            }
        }
    }
}

/// Parses a Markdown document into [`MarkdownBlock`]s.
///
/// Gracefully handles unclosed fenced code blocks so live streaming agent chunks render
/// immediately without flickering.
#[must_use]
pub fn parse_markdown(input: &str) -> Vec<MarkdownBlock> {
    let mut blocks = Vec::new();
    let mut paragraph_lines: Vec<&str> = Vec::new();
    let mut quote_lines: Vec<&str> = Vec::new();
    let mut in_fence = false;
    let mut fence_lang = String::new();
    let mut fence_lines: Vec<&str> = Vec::new();

    let flush_paragraph = |lines: &mut Vec<&str>, out: &mut Vec<MarkdownBlock>| {
        if !lines.is_empty() {
            out.push(MarkdownBlock::Paragraph(lines.join("\n")));
            lines.clear();
        }
    };
    let flush_quote = |lines: &mut Vec<&str>, out: &mut Vec<MarkdownBlock>| {
        if !lines.is_empty() {
            out.push(MarkdownBlock::BlockQuote(lines.join("\n")));
            lines.clear();
        }
    };

    for raw_line in input.lines() {
        let trimmed = raw_line.trim();

        if in_fence {
            if trimmed.starts_with("```") {
                blocks.push(MarkdownBlock::CodeBlock {
                    language: std::mem::take(&mut fence_lang),
                    code: fence_lines.join("\n"),
                });
                fence_lines.clear();
                in_fence = false;
            } else {
                fence_lines.push(raw_line);
            }
            continue;
        }

        if let Some(after_ticks) = trimmed.strip_prefix("```") {
            flush_paragraph(&mut paragraph_lines, &mut blocks);
            flush_quote(&mut quote_lines, &mut blocks);
            in_fence = true;
            fence_lang = after_ticks.trim().to_owned();
            fence_lines.clear();
            continue;
        }

        if trimmed.is_empty() {
            flush_paragraph(&mut paragraph_lines, &mut blocks);
            flush_quote(&mut quote_lines, &mut blocks);
            continue;
        }

        if is_horizontal_rule(trimmed) {
            flush_paragraph(&mut paragraph_lines, &mut blocks);
            flush_quote(&mut quote_lines, &mut blocks);
            blocks.push(MarkdownBlock::HorizontalRule);
            continue;
        }

        if let Some((level, text)) = parse_heading(trimmed) {
            flush_paragraph(&mut paragraph_lines, &mut blocks);
            flush_quote(&mut quote_lines, &mut blocks);
            blocks.push(MarkdownBlock::Heading {
                level,
                text: text.to_owned(),
            });
            continue;
        }

        if let Some(quoted) = trimmed.strip_prefix('>') {
            flush_paragraph(&mut paragraph_lines, &mut blocks);
            quote_lines.push(quoted.trim_start());
            continue;
        }

        flush_quote(&mut quote_lines, &mut blocks);

        if let Some(item) = parse_bullet_item(trimmed) {
            flush_paragraph(&mut paragraph_lines, &mut blocks);
            blocks.push(MarkdownBlock::BulletItem(item.to_owned()));
            continue;
        }

        if let Some((number, item)) = parse_numbered_item(trimmed) {
            flush_paragraph(&mut paragraph_lines, &mut blocks);
            blocks.push(MarkdownBlock::NumberedItem {
                number: number.to_owned(),
                text: item.to_owned(),
            });
            continue;
        }

        paragraph_lines.push(raw_line);
    }

    if in_fence {
        blocks.push(MarkdownBlock::CodeBlock {
            language: fence_lang,
            code: fence_lines.join("\n"),
        });
    } else {
        flush_paragraph(&mut paragraph_lines, &mut blocks);
        flush_quote(&mut quote_lines, &mut blocks);
    }

    blocks
}

/// Parses inline Markdown spans (`` `code` ``, `**bold**`, `*italic*`) from a single text run.
#[must_use]
pub fn parse_inline_spans(input: &str) -> Vec<InlineSpan> {
    let mut spans = Vec::new();
    let mut plain = String::new();
    let bytes = input.as_bytes();
    let mut i = 0;

    let flush_plain = |buf: &mut String, out: &mut Vec<InlineSpan>| {
        if !buf.is_empty() {
            out.push(InlineSpan::Plain(std::mem::take(buf)));
        }
    };

    while i < bytes.len() {
        let rest = &input[i..];

        // 1. Inline code span: `...`
        if let Some(after_tick) = rest.strip_prefix('`') {
            if let Some(close_rel) = after_tick.find('`') {
                if close_rel > 0 {
                    flush_plain(&mut plain, &mut spans);
                    let content = &after_tick[..close_rel];
                    spans.push(InlineSpan::Code(content.to_owned()));
                    i += close_rel + 2;
                    continue;
                }
            }
        }

        // 2. Bold emphasis: **...** or __...__
        if let Some(after_stars) = rest.strip_prefix("**") {
            if let Some(close_rel) = after_stars.find("**") {
                if close_rel > 0 {
                    flush_plain(&mut plain, &mut spans);
                    let content = &after_stars[..close_rel];
                    spans.push(InlineSpan::Bold(content.to_owned()));
                    i += close_rel + 4;
                    continue;
                }
            }
        }
        if let Some(after_under) = rest.strip_prefix("__") {
            let prev_is_word = plain.chars().next_back().is_some_and(char::is_alphanumeric);
            if !prev_is_word && !after_under.starts_with(' ') {
                if let Some(close_rel) = after_under.find("__") {
                    if close_rel > 0 {
                        let content = &after_under[..close_rel];
                        let after_close = &after_under[close_rel + 2..];
                        let next_is_word = after_close
                            .chars()
                            .next()
                            .is_some_and(char::is_alphanumeric);
                        if !content.ends_with(' ') && !next_is_word {
                            flush_plain(&mut plain, &mut spans);
                            spans.push(InlineSpan::Bold(content.to_owned()));
                            i += close_rel + 4;
                            continue;
                        }
                    }
                }
            }
        }

        // 3. Italic emphasis: *...* (single asterisk, not followed by space)
        if rest.starts_with('*') && !rest.starts_with("**") && !rest.starts_with("* ") {
            if let Some(close_rel) = rest[1..].find('*') {
                if close_rel > 0 {
                    let content = &rest[1..1 + close_rel];
                    if !content.ends_with(' ') {
                        flush_plain(&mut plain, &mut spans);
                        spans.push(InlineSpan::Italic(content.to_owned()));
                        i += close_rel + 2;
                        continue;
                    }
                }
            }
        }

        // Advance one UTF-8 scalar cleanly.
        if let Some(ch) = rest.chars().next() {
            plain.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }

    flush_plain(&mut plain, &mut spans);
    spans
}

/// Builds a wrapped [`LayoutJob`] for inline Markdown text using [`AiPalette`] styling.
#[must_use]
pub fn build_inline_layout_job(
    text: &str,
    font_size: f32,
    palette: &AiPalette,
    base_color: Color32,
    emphasize_all: bool,
) -> LayoutJob {
    let mut job = LayoutJob::default();
    let base_fmt = TextFormat {
        font_id: FontId::new(font_size, FontFamily::Proportional),
        color: base_color,
        ..Default::default()
    };
    let bold_color = if emphasize_all {
        palette.text_primary
    } else if palette.is_light {
        Color32::from_rgb(0x11, 0x11, 0x14)
    } else {
        Color32::WHITE
    };
    let bold_fmt = TextFormat {
        font_id: FontId::new(font_size, FontFamily::Proportional),
        color: bold_color,
        underline: Stroke::NONE,
        ..Default::default()
    };
    let italic_fmt = TextFormat {
        font_id: FontId::new(font_size, FontFamily::Proportional),
        color: palette.text_secondary,
        italics: true,
        ..Default::default()
    };
    let code_fmt = TextFormat {
        font_id: FontId::new((font_size - 0.5).max(10.0), FontFamily::Monospace),
        color: palette.accent_fg,
        background: palette.code_bg,
        ..Default::default()
    };

    for span in parse_inline_spans(text) {
        match span {
            InlineSpan::Plain(s) => job.append(&s, 0.0, base_fmt.clone()),
            InlineSpan::Bold(s) => job.append(&s, 0.0, bold_fmt.clone()),
            InlineSpan::Italic(s) => job.append(&s, 0.0, italic_fmt.clone()),
            InlineSpan::Code(s) => job.append(&format!(" {s} "), 0.0, code_fmt.clone()),
        }
    }

    job
}

/// Renders Markdown content inside `ui`, returning any [`MarkdownAction`] triggered by
/// a fenced code block's **Copy** or **Insert** buttons.
pub fn render_markdown(
    ui: &mut egui::Ui,
    id_salt: impl Hash,
    text: &str,
    palette: &AiPalette,
) -> Option<MarkdownAction> {
    let mut salt_hasher = DefaultHasher::new();
    id_salt.hash(&mut salt_hasher);
    let salt_hash = salt_hasher.finish();
    let blocks = parse_markdown_cached(ui.ctx(), salt_hash, text);
    let mut action: Option<MarkdownAction> = None;

    ui.push_id(salt_hash, |ui| {
        ui.spacing_mut().item_spacing.y = 5.0;

        for (idx, block) in blocks.iter().enumerate() {
            match block {
                MarkdownBlock::Heading { level, text } => {
                    let size = match level {
                        1 => 16.0,
                        2 => 14.2,
                        3 => 13.0,
                        _ => 12.2,
                    };
                    if idx > 0 {
                        ui.add_space(3.0);
                    }
                    let job =
                        build_inline_layout_job(text, size, palette, palette.text_primary, true);
                    ui.label(job);
                    if *level == 1 {
                        let (line_rect, _) = ui.allocate_exact_size(
                            Vec2::new(ui.available_width().max(24.0), 1.0),
                            egui::Sense::hover(),
                        );
                        ui.painter().hline(
                            line_rect.x_range(),
                            line_rect.center().y,
                            Stroke::new(1.0_f32, palette.border),
                        );
                    }
                }
                MarkdownBlock::Paragraph(text) => {
                    let job =
                        build_inline_layout_job(text, 12.5, palette, palette.text_primary, false);
                    ui.label(job);
                }
                MarkdownBlock::BulletItem(text) => {
                    ui.horizontal_top(|ui| {
                        ui.add_space(4.0);
                        ui.label(egui::RichText::new("•").size(12.5).color(palette.accent));
                        let job = build_inline_layout_job(
                            text,
                            12.5,
                            palette,
                            palette.text_primary,
                            false,
                        );
                        ui.label(job);
                    });
                }
                MarkdownBlock::NumberedItem { number, text } => {
                    ui.horizontal_top(|ui| {
                        ui.add_space(4.0);
                        ui.label(
                            egui::RichText::new(number)
                                .monospace()
                                .size(11.5)
                                .color(palette.text_muted),
                        );
                        let job = build_inline_layout_job(
                            text,
                            12.5,
                            palette,
                            palette.text_primary,
                            false,
                        );
                        ui.label(job);
                    });
                }
                MarkdownBlock::BlockQuote(text) => {
                    egui::Frame::NONE
                        .fill(with_alpha(
                            palette.accent,
                            if palette.is_light { 0x10 } else { 0x18 },
                        ))
                        .corner_radius(CornerRadius::same(6))
                        .inner_margin(Margin {
                            left: 10,
                            right: 10,
                            top: 6,
                            bottom: 6,
                        })
                        .show(ui, |ui| {
                            let job = build_inline_layout_job(
                                text,
                                12.0,
                                palette,
                                palette.text_secondary,
                                false,
                            );
                            let resp = ui.label(job);
                            ui.painter().vline(
                                resp.rect.min.x - 6.0,
                                resp.rect.y_range(),
                                Stroke::new(2.5_f32, palette.accent),
                            );
                        });
                }
                MarkdownBlock::HorizontalRule => {
                    ui.add_space(2.0);
                    let (rect, _) = ui.allocate_exact_size(
                        Vec2::new(ui.available_width().max(24.0), 1.0),
                        egui::Sense::hover(),
                    );
                    ui.painter().hline(
                        rect.x_range(),
                        rect.center().y,
                        Stroke::new(1.0_f32, palette.border),
                    );
                    ui.add_space(2.0);
                }
                MarkdownBlock::CodeBlock { language, code } => {
                    if language.eq_ignore_ascii_case("diff")
                        || language.eq_ignore_ascii_case("patch")
                    {
                        let diff_lines: Vec<DiffViewLine<'_>> =
                            code.lines().map(DiffViewLine::parse_unified).collect();
                        render_diff_block_with_id(ui, ("md_diff_block", idx), palette, &diff_lines);
                    } else if let Some(act) = render_code_block(ui, idx, language, code, palette) {
                        action = Some(act);
                    }
                }
            }
        }
    });

    action
}

fn render_code_block(
    ui: &mut egui::Ui,
    block_idx: usize,
    language: &str,
    code: &str,
    palette: &AiPalette,
) -> Option<MarkdownAction> {
    let mut action = None;
    let lang_label = if language.is_empty() {
        "code"
    } else {
        language
    };

    egui::Frame::NONE
        .fill(palette.code_bg)
        .stroke(Stroke::new(1.0_f32, palette.border))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::ZERO)
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());

            // Header bar with language badge + Copy / Insert action buttons.
            egui::Frame::NONE
                .fill(palette.code_header_bg)
                .corner_radius(CornerRadius {
                    nw: 8,
                    ne: 8,
                    sw: 0,
                    se: 0,
                })
                .inner_margin(Margin::symmetric(10, 4))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new(lang_label)
                                .monospace()
                                .size(10.5)
                                .color(palette.text_muted),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            if icon_button(
                                ui,
                                palette,
                                false,
                                "Insert at Cursor",
                                paint_insert_icon,
                            )
                            .clicked()
                            {
                                action = Some(MarkdownAction::InsertCode(code.to_owned()));
                            }
                            if icon_button(ui, palette, false, "Copy Code", paint_copy_icon)
                                .clicked()
                            {
                                action = Some(MarkdownAction::Copy(code.to_owned()));
                            }
                        });
                    });
                });

            // Code body inside horizontal ScrollArea so wide lines never break layout.
            egui::Frame::NONE
                .inner_margin(Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    egui::ScrollArea::horizontal()
                        .id_salt(("md_code_block", block_idx))
                        .show(ui, |ui| {
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(code)
                                        .monospace()
                                        .size(11.8)
                                        .color(palette.text_primary),
                                )
                                .extend(),
                            );
                        });
                });
        });

    action
}

/// Renders a unified diff block from [`DiffViewLine`] slices with color-coded `+` / `-`
/// row washes and horizontal scrolling for long lines.
///
/// Uses a content hash as its default scroll-area ID salt so equal-length diff blocks with
/// distinct contents do not collide. Prefer [`render_diff_block_with_id`] when rendering
/// multiple cards that may contain identical diff lines in the same container.
pub fn render_diff_block(ui: &mut egui::Ui, palette: &AiPalette, lines: &[DiffViewLine<'_>]) {
    let mut hasher = DefaultHasher::new();
    lines.len().hash(&mut hasher);
    for line in lines {
        line.kind.hash(&mut hasher);
        line.text.hash(&mut hasher);
    }
    render_diff_block_with_id(ui, ("diff_block", hasher.finish()), palette, lines);
}

/// Renders a unified diff block with an explicit caller-provided `id_salt` so multiple
/// diff blocks in the same panel never collide on scroll state.
pub fn render_diff_block_with_id(
    ui: &mut egui::Ui,
    id_salt: impl Hash,
    palette: &AiPalette,
    lines: &[DiffViewLine<'_>],
) {
    if lines.is_empty() {
        return;
    }

    egui::Frame::NONE
        .fill(palette.code_bg)
        .stroke(Stroke::new(1.0_f32, palette.border))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::symmetric(0, 4))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            egui::ScrollArea::horizontal()
                .id_salt(id_salt)
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    for line in lines {
                        let (row_bg, gutter_fg, text_fg, prefix) = match line.kind {
                            '+' => (
                                palette.diff_add_bg,
                                palette.diff_add_fg,
                                palette.diff_add_fg,
                                "+ ",
                            ),
                            '-' => (
                                palette.diff_del_bg,
                                palette.diff_del_fg,
                                palette.diff_del_fg,
                                "- ",
                            ),
                            '@' => (
                                with_alpha(
                                    palette.accent,
                                    if palette.is_light { 0x14 } else { 0x1E },
                                ),
                                palette.accent_fg,
                                palette.accent_fg,
                                "",
                            ),
                            _ => (
                                Color32::TRANSPARENT,
                                palette.text_muted,
                                palette.text_secondary,
                                "  ",
                            ),
                        };

                        egui::Frame::NONE
                            .fill(row_bg)
                            .inner_margin(Margin::symmetric(8, 1))
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 0.0;
                                    if !prefix.is_empty() {
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(prefix)
                                                    .monospace()
                                                    .size(11.5)
                                                    .color(gutter_fg),
                                            )
                                            .extend(),
                                        );
                                    }
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(line.text)
                                                .monospace()
                                                .size(11.5)
                                                .color(text_fg),
                                        )
                                        .extend(),
                                    );
                                });
                            });
                    }
                });
        });
}

/// Convenience wrapper for [`render_diff_block`] accepting `(kind, text)` pairs directly.
pub fn render_diff_pairs(ui: &mut egui::Ui, palette: &AiPalette, lines: &[(char, &str)]) {
    let converted: Vec<DiffViewLine<'_>> = lines
        .iter()
        .map(|&(kind, text)| DiffViewLine::new(kind, text))
        .collect();
    render_diff_block(ui, palette, &converted);
}

fn is_horizontal_rule(trimmed: &str) -> bool {
    if trimmed.len() < 3 {
        return false;
    }
    let first = trimmed.as_bytes()[0];
    if !matches!(first, b'-' | b'*' | b'_') {
        return false;
    }
    let mut count = 0usize;
    for b in trimmed.bytes() {
        if b == first {
            count += 1;
        } else if b != b' ' {
            return false;
        }
    }
    count >= 3
}

fn parse_heading(trimmed: &str) -> Option<(u8, &str)> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if !(1..=4).contains(&hashes) {
        return None;
    }
    let rest = &trimmed[hashes..];
    if !rest.starts_with(' ') {
        return None;
    }
    let level = u8::try_from(hashes).ok()?;
    Some((level, rest.trim()))
}

fn parse_bullet_item(trimmed: &str) -> Option<&str> {
    trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))
        .or_else(|| trimmed.strip_prefix("+ "))
        .map(str::trim_start)
}

fn parse_numbered_item(trimmed: &str) -> Option<(&str, &str)> {
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 || digits > 4 {
        return None;
    }
    let after = &trimmed[digits..];
    let rest = after.strip_prefix(". ")?;
    Some((&trimmed[..=digits], rest.trim_start()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use vimrs::config::Theme;

    #[test]
    fn parses_headings_lists_quotes_hr_and_fenced_code_blocks() {
        let md = "\
# Title
## Subtitle
Paragraph with **bold**, *italic*, and `inline`.

- First bullet
* Second bullet
1. Step one
2. Step two

> Quoted note
---
```rust
fn add(a: i32, b: i32) -> i32 {
    a + b
}
```
";
        let blocks = parse_markdown(md);
        assert_eq!(
            blocks,
            vec![
                MarkdownBlock::Heading {
                    level: 1,
                    text: String::from("Title"),
                },
                MarkdownBlock::Heading {
                    level: 2,
                    text: String::from("Subtitle"),
                },
                MarkdownBlock::Paragraph(String::from(
                    "Paragraph with **bold**, *italic*, and `inline`."
                )),
                MarkdownBlock::BulletItem(String::from("First bullet")),
                MarkdownBlock::BulletItem(String::from("Second bullet")),
                MarkdownBlock::NumberedItem {
                    number: String::from("1."),
                    text: String::from("Step one"),
                },
                MarkdownBlock::NumberedItem {
                    number: String::from("2."),
                    text: String::from("Step two"),
                },
                MarkdownBlock::BlockQuote(String::from("Quoted note")),
                MarkdownBlock::HorizontalRule,
                MarkdownBlock::CodeBlock {
                    language: String::from("rust"),
                    code: String::from("fn add(a: i32, b: i32) -> i32 {\n    a + b\n}"),
                },
            ]
        );
    }

    #[test]
    fn handles_unclosed_streaming_code_fence_gracefully() {
        let streaming = "Streaming:\n```python\ndef hello():\n    return 42";
        let blocks = parse_markdown(streaming);
        assert_eq!(blocks.len(), 2);
        assert_eq!(
            blocks[1],
            MarkdownBlock::CodeBlock {
                language: String::from("python"),
                code: String::from("def hello():\n    return 42"),
            }
        );
    }

    #[test]
    fn parses_inline_bold_italic_code_and_unicode_cleanly() {
        let spans = parse_inline_spans("สวัสดี **ทีม** และ `cargo test` *เร็วมาก*!");
        assert_eq!(
            spans,
            vec![
                InlineSpan::Plain(String::from("สวัสดี ")),
                InlineSpan::Bold(String::from("ทีม")),
                InlineSpan::Plain(String::from(" และ ")),
                InlineSpan::Code(String::from("cargo test")),
                InlineSpan::Plain(String::from(" ")),
                InlineSpan::Italic(String::from("เร็วมาก")),
                InlineSpan::Plain(String::from("!")),
            ]
        );
    }

    #[test]
    fn diff_view_line_parses_unified_markers() {
        assert_eq!(
            DiffViewLine::parse_unified("--- src/main.rs"),
            DiffViewLine::new('@', "--- src/main.rs")
        );
        assert_eq!(
            DiffViewLine::parse_unified("+let x = 1;"),
            DiffViewLine::new('+', "let x = 1;")
        );
        assert_eq!(
            DiffViewLine::parse_unified("-let x = 0;"),
            DiffViewLine::new('-', "let x = 0;")
        );
        assert_eq!(
            DiffViewLine::parse_unified(" fn main() {}"),
            DiffViewLine::new(' ', "fn main() {}")
        );
    }

    #[test]
    fn markdown_and_diff_render_headlessly_in_dark_and_light() {
        let sample = "# Summary\nFixed **bug** in `grid.rs`.\n- Clean layout\n> Safe Mode active\n```rust\nprintln!(\"hi\");\n```";
        let diff = [
            ('@', "@@ -1,2 +1,2 @@"),
            (' ', "fn run() {"),
            ('-', "    old();"),
            ('+', "    new();"),
        ];

        for theme in [Theme::macos_dark(), Theme::macos_light()] {
            let ctx = egui::Context::default();
            let palette = AiPalette::from_theme(&theme);
            let output = ctx.run(egui::RawInput::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let act = render_markdown(ui, "test_md", sample, &palette);
                    assert!(act.is_none());
                    render_diff_pairs(ui, &palette, &diff);
                });
            });
            assert!(!output.shapes.is_empty());
        }
    }

    #[test]
    fn supports_h4_headings_double_underscore_bold_and_diff_fences() {
        let md = "#### Deep Section\nUse __strong text__ and keep foo__bar__baz intact.\n```diff\n-old()\n+new()\n```";
        let blocks = parse_markdown(md);
        assert_eq!(
            blocks[0],
            MarkdownBlock::Heading {
                level: 4,
                text: String::from("Deep Section"),
            }
        );
        let spans = parse_inline_spans("Use __strong text__ and keep foo__bar__baz intact.");
        assert_eq!(
            spans,
            vec![
                InlineSpan::Plain(String::from("Use ")),
                InlineSpan::Bold(String::from("strong text")),
                InlineSpan::Plain(String::from(" and keep foo__bar__baz intact.")),
            ]
        );

        let ctx = egui::Context::default();
        let palette = AiPalette::from_theme(&Theme::macos_light());
        let output = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let act = render_markdown(ui, "h4_diff_test", md, &palette);
                assert!(act.is_none());
                let diff_a = [DiffViewLine::new('-', "a"), DiffViewLine::new('+', "b")];
                let diff_b = [DiffViewLine::new('-', "c"), DiffViewLine::new('+', "d")];
                render_diff_block_with_id(ui, "diff_1", &palette, &diff_a);
                render_diff_block_with_id(ui, "diff_2", &palette, &diff_b);
            });
        });
        assert!(!output.shapes.is_empty());
    }

    #[test]
    fn blockquote_vertical_bar_stays_bounded_to_label_height() {
        let ctx = egui::Context::default();
        let palette = AiPalette::from_theme(&Theme::macos_dark());
        let raw_input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::Vec2::new(600.0, 900.0),
            )),
            ..Default::default()
        };
        let output = ctx.run(raw_input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let _ = render_markdown(ui, "bq_bound", "> Single line quote", &palette);
            });
        });
        // Verify no vertical line segment spans anywhere near the 900px viewport height.
        for clipped in &output.shapes {
            if let egui::Shape::LineSegment { points, .. } = &clipped.shape {
                let dy = (points[1].y - points[0].y).abs();
                assert!(
                    dy < 100.0,
                    "blockquote accent bar overflowed vertically: dy={dy}"
                );
            }
        }
    }
}
