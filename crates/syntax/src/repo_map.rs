//! Incremental Tree-sitter repository symbol map with bounded RAM usage.
//!
//! Extracts compact public/key symbol signatures (structs, traits, enums, functions, methods,
//! type aliases, constants, modules, and TOML/Markdown sections) while strictly avoiding storing
//! raw file contents or retained Tree-sitter syntax trees in memory.
//!
//! Zero dependency on `egui`.

use std::collections::HashSet;
use std::env;
use std::fmt;
use std::fs;
use std::num::NonZeroUsize;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use ignore::WalkBuilder;
use lru::LruCache;
use tree_sitter::{Node, ParseOptions, Parser, Point, Tree};

use crate::language::LanguageId;

/// Default maximum number of file summaries retained in [`RepoMap`]'s bounded LRU cache.
pub const DEFAULT_REPO_MAP_MAX_FILES: usize = 512;

/// Default maximum UTF-8 byte budget for [`RepoMap::render_compact`] and
/// [`RepoMap::render_for_files`].
pub const DEFAULT_REPO_MAP_MAX_BYTES: usize = 16 * 1024;

/// Maximum number of extracted symbol signatures retained per tracked file.
pub const MAX_SYMBOLS_PER_FILE: usize = 64;

/// Maximum source file size (`512 KiB`) eligible for symbol extraction.
const MAX_REPO_MAP_FILE_BYTES: usize = 512 * 1024;

/// Maximum length (in Unicode scalar values) for any single rendered symbol signature.
const MAX_SIGNATURE_CHARS: usize = 160;

/// Conservative mtime guard window (racy-mtime protection) before skipping disk hash verification.
const RACY_MTIME_WINDOW: Duration = Duration::from_secs(2);

/// Per-file Tree-sitter parse timeout guard so pathological inputs cannot stall workspace scans.
const REPO_MAP_PARSE_TIMEOUT: Duration = Duration::from_millis(250);

/// Maximum continuation lines joined when reconstructing multiline Python/re-export headers.
const MAX_MULTILINE_HEADER_LINES: usize = 16;

/// Semantic category of an extracted repository symbol signature.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SymbolKind {
    /// Struct or class declaration (`pub struct`, `class`, `struct`).
    Struct,
    /// Trait or interface declaration (`pub trait`, `interface`).
    Trait,
    /// Enum declaration (`pub enum`, `enum`).
    Enum,
    /// Free-standing function declaration (`pub fn`, `def`, `func`, `export function`).
    Function,
    /// Method declaration inside an `impl` block, `pub trait`, or class/receiver.
    Method,
    /// Type alias declaration (`pub type`, `type`, `typedef`).
    TypeAlias,
    /// Constant or static declaration (`pub const`, `pub static`, `export const`).
    Const,
    /// Module declaration (`pub mod`) or public re-export (`pub use`, `export { ... }`).
    Module,
    /// Structural section header (TOML `[table]`/`[[array]]` or Markdown ATX `# Heading`).
    Section,
}

/// Compact, single-line symbol signature extracted from a source file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SymbolSignature {
    /// Semantic kind of the symbol.
    pub kind: SymbolKind,
    /// 1-based starting line number in the source file.
    pub line: usize,
    /// Single-line signature (never containing function/item bodies), capped at 160 chars.
    pub signature: String,
}

/// Compact cached summary for a single tracked workspace file.
///
/// Stores only extracted signatures and metadata — never raw file text or ASTs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoFileSummary {
    /// Workspace-relative normalized path using `/` separators.
    pub rel_path: String,
    /// Detected source language of the file.
    pub language: LanguageId,
    /// Extracted public/key symbol signatures in source order.
    pub symbols: Vec<SymbolSignature>,
    /// Deterministic FNV-1a 64-bit hash of the source file content.
    pub content_hash: u64,
    /// Byte length of the source file when last parsed.
    pub byte_len: usize,
}

/// Diagnostic and memory-accounting statistics reported by [`RepoMap`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RepoMapStats {
    /// Number of files currently cached in the [`RepoMap`].
    pub tracked_files: usize,
    /// Total number of extracted [`SymbolSignature`] entries across all tracked files.
    pub total_symbols: usize,
    /// Cumulative number of full symbol-extraction parses performed since creation.
    pub parse_count: u64,
    /// Cumulative number of incremental cache hits (skipped re-parses).
    pub cache_hits: u64,
    /// Estimated heap + inline byte footprint of the cached [`RepoMap`] structures.
    pub estimated_bytes: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileFingerprint {
    mtime: Option<SystemTime>,
    len: u64,
}

#[derive(Clone, Debug)]
struct CachedFileEntry {
    summary: RepoFileSummary,
    fingerprint: Option<FileFingerprint>,
    indexed_at: Option<SystemTime>,
}

/// Lightweight fingerprint record for supported source files that parsed with zero public symbols,
/// preventing repeated re-parses without consuming symbol-cache LRU slots.
#[derive(Clone, Copy, Debug)]
struct EmptyFileEntry {
    content_hash: u64,
    byte_len: usize,
    fingerprint: Option<FileFingerprint>,
    indexed_at: Option<SystemTime>,
}

struct ScanCandidate {
    disk_path: PathBuf,
    rel_path: String,
    language: LanguageId,
    fingerprint: FileFingerprint,
}

/// Reusable single-scan Tree-sitter parser session with per-file timeout cancellation.
struct TsParserSession {
    parser: Option<Parser>,
    active_language: Option<LanguageId>,
}

impl TsParserSession {
    const fn new() -> Self {
        Self {
            parser: None,
            active_language: None,
        }
    }

    fn parse(&mut self, language: LanguageId, source: &str) -> Option<Tree> {
        let ts_lang = match language {
            LanguageId::Rust => tree_sitter_rust::LANGUAGE.into(),
            LanguageId::Toml => tree_sitter_toml_ng::LANGUAGE.into(),
            LanguageId::Markdown => tree_sitter_md::LANGUAGE.into(),
            _ => return None,
        };

        let parser = self.parser.get_or_insert_with(Parser::new);
        if self.active_language != Some(language) {
            if parser.set_language(&ts_lang).is_err() {
                self.active_language = None;
                return None;
            }
            self.active_language = Some(language);
        }

        let bytes = source.as_bytes();
        let started = Instant::now();
        let mut callback = |byte_offset: usize, _point: Point| -> &[u8] {
            bytes.get(byte_offset..).unwrap_or(&[])
        };
        let mut progress = |_state: &tree_sitter::ParseState| -> bool {
            started.elapsed() >= REPO_MAP_PARSE_TIMEOUT
        };
        let opts = ParseOptions::new().progress_callback(&mut progress);
        let tree = parser.parse_with_options(&mut callback, None, Some(opts));
        if tree.is_none() {
            parser.reset();
        }
        tree
    }
}

/// Incremental Tree-sitter repository symbol map backed by a bounded LRU cache.
///
/// Re-parses only files whose `(mtime, len)` / FNV-1a `content_hash` has changed, evicts deleted
/// or excluded files, never wastes symbol slots on empty/data files, and retains only compact
/// [`RepoFileSummary`] records to keep RAM minimal.
pub struct RepoMap {
    entries: LruCache<String, CachedFileEntry>,
    empty_files: LruCache<String, EmptyFileEntry>,
    parse_count: u64,
    cache_hits: u64,
}

impl fmt::Debug for RepoMap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let stats = self.stats();
        f.debug_struct("RepoMap")
            .field("capacity", &self.entries.cap().get())
            .field("tracked_files", &stats.tracked_files)
            .field("total_symbols", &stats.total_symbols)
            .field("parse_count", &stats.parse_count)
            .field("cache_hits", &stats.cache_hits)
            .field("estimated_bytes", &stats.estimated_bytes)
            .finish()
    }
}

impl Default for RepoMap {
    fn default() -> Self {
        Self::new(DEFAULT_REPO_MAP_MAX_FILES)
    }
}

impl RepoMap {
    /// Creates a new [`RepoMap`] retaining at most `max_files` file summaries (clamped to `>= 1`).
    #[must_use]
    pub fn new(max_files: usize) -> Self {
        let cap = NonZeroUsize::new(max_files.max(1)).unwrap_or(NonZeroUsize::MIN);
        let empty_cap = NonZeroUsize::new(
            max_files
                .saturating_mul(2)
                .clamp(32, DEFAULT_REPO_MAP_MAX_FILES.saturating_mul(2)),
        )
        .unwrap_or(NonZeroUsize::MIN);
        Self {
            entries: LruCache::new(cap),
            empty_files: LruCache::new(empty_cap),
            parse_count: 0,
            cache_hits: 0,
        }
    }

    /// Incrementally scans `workspace_root` using `ignore::WalkBuilder`, respecting `.gitignore`,
    /// `.ignore`, and `.git/info/exclude`, skipping `.git`/`target`/`node_modules`, binary files,
    /// non-symbol data files, and files larger than `512 KiB`.
    ///
    /// `is_excluded(path)` is invoked BEFORE opening or reading any file so callers can enforce
    /// security policies (e.g. blocking `.env` or secret key files). Files that no longer exist on
    /// disk (or became ignored/excluded) are evicted from the cache.
    ///
    /// When a workspace contains more symbol-bearing files than `max_files`, already-cached live
    /// entries are refreshed in place first and new files are only inserted into remaining free
    /// slots (prioritizing code files over TOML/Markdown docs) so repeated scans never thrash the
    /// LRU cache.
    pub fn scan_workspace<F>(&mut self, workspace_root: &Path, mut is_excluded: F) -> RepoMapStats
    where
        F: FnMut(&Path) -> bool,
    {
        let canonical_root = canonicalize_best_effort(workspace_root);
        let ws_clone = workspace_root.to_path_buf();
        let mut builder = WalkBuilder::new(workspace_root);
        builder
            .hidden(false)
            .git_ignore(true)
            .git_global(true)
            .git_exclude(true)
            .ignore(true)
            .parents(true)
            .require_git(false)
            .sort_by_file_path(Ord::cmp)
            .filter_entry(move |entry| {
                if entry.depth() == 0 {
                    return true;
                }
                if entry.file_type().is_some_and(|ft| ft.is_dir()) {
                    if let Some(name) = entry.file_name().to_str() {
                        if should_skip_walk_dir(name, entry.path(), &ws_clone) {
                            return false;
                        }
                    }
                }
                true
            });

        let cap = self.entries.cap().get();
        let max_new_candidates = cap.saturating_mul(8).clamp(1024, 16_384);
        let mut ts_parser = TsParserSession::new();
        let mut seen_cached: HashSet<String> = HashSet::with_capacity(self.entries.len());
        let mut seen_empty: HashSet<String> = HashSet::with_capacity(self.empty_files.len());
        let mut new_code_candidates: Vec<ScanCandidate> = Vec::new();
        let mut new_doc_candidates: Vec<ScanCandidate> = Vec::new();
        let mut excluded_dirs: Vec<PathBuf> = Vec::new();

        for dent_res in builder.build() {
            let Ok(dent) = dent_res else {
                continue;
            };
            if dent.depth() == 0 {
                continue;
            }
            let path = dent.path();
            let is_dir = dent.file_type().is_some_and(|ft| ft.is_dir());

            if excluded_dirs.iter().any(|dir| path.starts_with(dir)) {
                continue;
            }

            // Always consult caller's exclusion predicate BEFORE reading metadata or opening files.
            if is_excluded(path) {
                if is_dir {
                    excluded_dirs.push(path.to_path_buf());
                }
                continue;
            }

            if is_dir {
                continue;
            }

            let language = LanguageId::from_path(path);
            if !language_supports_symbols(language) {
                continue;
            }

            let rel_path =
                normalize_rel_path_with_root(workspace_root, Some(&canonical_root), path);
            let is_cached = self.entries.contains(&rel_path);
            let is_known_empty = !is_cached && self.empty_files.contains(&rel_path);

            if !is_cached && !is_known_empty {
                let target_len = if is_doc_section_language(language) {
                    new_doc_candidates.len()
                } else {
                    new_code_candidates.len()
                };
                if target_len >= max_new_candidates {
                    continue;
                }
            }

            let Ok(meta) = fs::metadata(path) else {
                continue;
            };
            if !meta.is_file() || meta.len() > MAX_REPO_MAP_FILE_BYTES as u64 {
                continue;
            }

            let fingerprint = FileFingerprint {
                mtime: meta.modified().ok(),
                len: meta.len(),
            };

            if is_cached {
                seen_cached.insert(rel_path.clone());
                if self.refresh_existing_disk_entry(
                    &mut ts_parser,
                    path,
                    &rel_path,
                    language,
                    fingerprint,
                ) == DiskUpdateOutcome::Empty
                {
                    seen_empty.insert(rel_path);
                }
                continue;
            }

            if let Some(empty_entry) = self.empty_files.peek(&rel_path) {
                seen_empty.insert(rel_path.clone());
                if is_fingerprint_trustworthy(
                    empty_entry.fingerprint,
                    fingerprint,
                    empty_entry.indexed_at,
                ) {
                    continue;
                }
            }

            let target_vec = if is_doc_section_language(language) {
                &mut new_doc_candidates
            } else {
                &mut new_code_candidates
            };
            if target_vec.len() < max_new_candidates {
                target_vec.push(ScanCandidate {
                    disk_path: path.to_path_buf(),
                    rel_path,
                    language,
                    fingerprint,
                });
            }
        }

        // Phase 2: Evict entries that were deleted from disk, newly ignored, or newly excluded.
        let stale_keys: Vec<String> = self
            .entries
            .iter()
            .map(|(k, _)| k.clone())
            .filter(|k| !seen_cached.contains(k))
            .collect();
        for key in stale_keys {
            self.entries.pop(&key);
        }

        let stale_empty_keys: Vec<String> = self
            .empty_files
            .iter()
            .map(|(k, _)| k.clone())
            .filter(|k| !seen_empty.contains(k))
            .collect();
        for key in stale_empty_keys {
            self.empty_files.pop(&key);
        }

        // Phase 3: Fill only remaining free slots without evicting any live cached file.
        if self.entries.len() < cap {
            for candidate in new_code_candidates.into_iter().chain(new_doc_candidates) {
                if self.entries.len() >= cap {
                    break;
                }
                let _ = self.update_disk_entry(
                    &mut ts_parser,
                    &candidate.disk_path,
                    &candidate.rel_path,
                    candidate.language,
                    candidate.fingerprint,
                );
            }
        }

        self.stats()
    }

    /// Incrementally updates the summary for `path` from in-memory `content`.
    ///
    /// Re-parses ONLY if the FNV-1a `content_hash` or `byte_len` changed; returns `true` if
    /// re-parsed and `false` on a cache hit (or if the file is binary, non-symbol data, or
    /// exceeds `512 KiB`). Files yielding zero symbols are not stored in the symbol cache so
    /// they never evict symbol-bearing source files.
    pub fn update_file_from_text(
        &mut self,
        workspace_root: &Path,
        path: &Path,
        content: &str,
    ) -> bool {
        let rel_path = normalize_rel_path(workspace_root, path);
        let language = LanguageId::from_path(path);
        if !language_supports_symbols(language)
            || content.len() > MAX_REPO_MAP_FILE_BYTES
            || content.as_bytes().contains(&0)
        {
            self.entries.pop(&rel_path);
            self.empty_files.pop(&rel_path);
            return false;
        }

        let content_hash = fnv1a_64(content.as_bytes());
        if let Some(existing) = self.entries.get_mut(&rel_path) {
            if existing.summary.content_hash == content_hash
                && existing.summary.byte_len == content.len()
            {
                self.cache_hits = self.cache_hits.saturating_add(1);
                return false;
            }
        }
        if let Some(empty_entry) = self.empty_files.get(&rel_path) {
            if empty_entry.content_hash == content_hash && empty_entry.byte_len == content.len() {
                return false;
            }
        }

        let mut ts_parser = TsParserSession::new();
        let parsed = extract_symbols_with_parser(&mut ts_parser, content, language);
        self.parse_count = self.parse_count.saturating_add(1);

        let Some(symbols) = parsed else {
            self.entries.pop(&rel_path);
            return true;
        };

        if symbols.is_empty() {
            self.entries.pop(&rel_path);
            self.empty_files.put(
                rel_path,
                EmptyFileEntry {
                    content_hash,
                    byte_len: content.len(),
                    fingerprint: None,
                    indexed_at: None,
                },
            );
            return true;
        }

        self.empty_files.pop(&rel_path);
        let entry = CachedFileEntry {
            summary: RepoFileSummary {
                rel_path: rel_path.clone(),
                language,
                symbols,
                content_hash,
                byte_len: content.len(),
            },
            // Clear disk fingerprint because in-memory edits may not match disk mtime yet.
            fingerprint: None,
            indexed_at: None,
        };
        self.entries.put(rel_path, entry);
        true
    }

    /// Incrementally updates the summary for `path` by inspecting disk metadata and reading only
    /// when modified.
    ///
    /// Returns `true` if the file was re-parsed, or `false` on cache hit / skipped / missing file
    /// (missing, binary, non-symbol data, or oversized files are evicted from the cache).
    pub fn update_file_from_disk(&mut self, workspace_root: &Path, path: &Path) -> bool {
        let disk_path = if path.is_relative() {
            let joined = workspace_root.join(path);
            if !joined.exists() && path.starts_with(workspace_root) && path.exists() {
                path.to_path_buf()
            } else {
                joined
            }
        } else {
            path.to_path_buf()
        };
        let rel_path = normalize_rel_path(workspace_root, &disk_path);
        let language = LanguageId::from_path(&disk_path);
        if !language_supports_symbols(language) {
            self.entries.pop(&rel_path);
            self.empty_files.pop(&rel_path);
            return false;
        }

        let Ok(meta) = fs::metadata(&disk_path) else {
            self.entries.pop(&rel_path);
            self.empty_files.pop(&rel_path);
            return false;
        };
        if !meta.is_file() || meta.len() > MAX_REPO_MAP_FILE_BYTES as u64 {
            self.entries.pop(&rel_path);
            self.empty_files.pop(&rel_path);
            return false;
        }

        let fingerprint = FileFingerprint {
            mtime: meta.modified().ok(),
            len: meta.len(),
        };

        let mut ts_parser = TsParserSession::new();
        let before_parses = self.parse_count;
        let outcome =
            self.update_disk_entry(&mut ts_parser, &disk_path, &rel_path, language, fingerprint);
        if outcome == DiskUpdateOutcome::Invalid {
            self.entries.pop(&rel_path);
            self.empty_files.pop(&rel_path);
            return false;
        }
        self.parse_count > before_parses
    }

    /// Removes `path` from the cache, returning `true` if an entry was present.
    pub fn remove_file(&mut self, workspace_root: &Path, path: &Path) -> bool {
        let rel_path = normalize_rel_path(workspace_root, path);
        self.empty_files.pop(&rel_path);
        self.entries.pop(&rel_path).is_some()
    }

    /// Looks up a cached [`RepoFileSummary`] by normalized workspace-relative path.
    #[must_use]
    pub fn get(&self, rel_path: &str) -> Option<&RepoFileSummary> {
        if let Some(entry) = self.entries.peek(rel_path) {
            return Some(&entry.summary);
        }
        if rel_path.contains('\\') || rel_path.starts_with("./") || rel_path.contains("/.") {
            let normalized = normalize_rel_str(rel_path);
            return self.entries.peek(&normalized).map(|entry| &entry.summary);
        }
        None
    }

    /// Returns current cache statistics, parse/hit counters, and estimated RAM footprint.
    #[must_use]
    pub fn stats(&self) -> RepoMapStats {
        let mut total_symbols = 0usize;
        let mut estimated_bytes = std::mem::size_of::<Self>();

        for (key, entry) in self.entries.iter() {
            let summary = &entry.summary;
            total_symbols = total_symbols.saturating_add(summary.symbols.len());

            estimated_bytes = estimated_bytes
                .saturating_add(std::mem::size_of::<String>())
                .saturating_add(key.len())
                .saturating_add(std::mem::size_of::<CachedFileEntry>())
                .saturating_add(summary.rel_path.len())
                .saturating_add(
                    summary
                        .symbols
                        .len()
                        .saturating_mul(std::mem::size_of::<SymbolSignature>()),
                );

            for sym in &summary.symbols {
                estimated_bytes = estimated_bytes.saturating_add(sym.signature.len());
            }
        }

        for (key, _) in self.empty_files.iter() {
            estimated_bytes = estimated_bytes
                .saturating_add(std::mem::size_of::<String>())
                .saturating_add(key.len())
                .saturating_add(std::mem::size_of::<EmptyFileEntry>());
        }

        RepoMapStats {
            tracked_files: self.entries.len(),
            total_symbols,
            parse_count: self.parse_count,
            cache_hits: self.cache_hits,
            estimated_bytes,
        }
    }

    /// Renders a deterministic, path-sorted compact outline of all tracked files that have
    /// extracted symbols, strictly bounded to `<= max_bytes` on a UTF-8 character boundary.
    #[must_use]
    pub fn render_compact(&self, max_bytes: usize) -> String {
        let mut summaries: Vec<&RepoFileSummary> = self
            .entries
            .iter()
            .map(|(_, entry)| &entry.summary)
            .collect();
        summaries.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
        render_entries(summaries.into_iter(), max_bytes)
    }

    /// Renders a compact outline for the requested `rel_paths` (preserving caller priority order
    /// while deduplicating repeated paths), strictly bounded to `<= max_bytes` on a UTF-8 boundary.
    #[must_use]
    pub fn render_for_files(&self, rel_paths: &[&str], max_bytes: usize) -> String {
        let mut seen = HashSet::new();
        let mut selected = Vec::with_capacity(rel_paths.len());
        for &path in rel_paths {
            if let Some(summary) = self.get(path) {
                if seen.insert(summary.rel_path.as_str()) {
                    selected.push(summary);
                }
            }
        }
        render_entries(selected.into_iter(), max_bytes)
    }

    /// Refreshes an already-cached entry in place during `scan_workspace`, popping it if it
    /// became unreadable, binary, oversized, or lost all public symbols.
    fn refresh_existing_disk_entry(
        &mut self,
        ts_parser: &mut TsParserSession,
        disk_path: &Path,
        rel_path: &str,
        language: LanguageId,
        fingerprint: FileFingerprint,
    ) -> DiskUpdateOutcome {
        let outcome = self.update_disk_entry(ts_parser, disk_path, rel_path, language, fingerprint);
        if outcome == DiskUpdateOutcome::Invalid {
            self.entries.pop(rel_path);
            self.empty_files.pop(rel_path);
        }
        outcome
    }

    /// Internal helper: refreshes or parses a single disk file using a reusable parser session.
    fn update_disk_entry(
        &mut self,
        ts_parser: &mut TsParserSession,
        disk_path: &Path,
        rel_path: &str,
        language: LanguageId,
        fingerprint: FileFingerprint,
    ) -> DiskUpdateOutcome {
        // Fast path: unchanged (mtime, len) strictly outside the racy-mtime window -> zero disk read.
        if let Some(existing) = self.entries.get(rel_path) {
            if is_fingerprint_trustworthy(existing.fingerprint, fingerprint, existing.indexed_at) {
                self.cache_hits = self.cache_hits.saturating_add(1);
                return DiskUpdateOutcome::Tracked;
            }
        } else if let Some(empty_entry) = self.empty_files.get(rel_path) {
            if is_fingerprint_trustworthy(
                empty_entry.fingerprint,
                fingerprint,
                empty_entry.indexed_at,
            ) {
                return DiskUpdateOutcome::Empty;
            }
        }

        let Ok(bytes) = fs::read(disk_path) else {
            return DiskUpdateOutcome::Invalid;
        };
        if bytes.len() > MAX_REPO_MAP_FILE_BYTES || bytes.contains(&0) {
            return DiskUpdateOutcome::Invalid;
        }
        let Ok(content) = String::from_utf8(bytes) else {
            return DiskUpdateOutcome::Invalid;
        };

        let content_hash = fnv1a_64(content.as_bytes());
        let now = Some(SystemTime::now());
        if let Some(existing) = self.entries.get_mut(rel_path) {
            if existing.summary.content_hash == content_hash
                && existing.summary.byte_len == content.len()
            {
                existing.fingerprint = Some(fingerprint);
                existing.indexed_at = now;
                self.cache_hits = self.cache_hits.saturating_add(1);
                return DiskUpdateOutcome::Tracked;
            }
        } else if let Some(empty_entry) = self.empty_files.get_mut(rel_path) {
            if empty_entry.content_hash == content_hash && empty_entry.byte_len == content.len() {
                empty_entry.fingerprint = Some(fingerprint);
                empty_entry.indexed_at = now;
                return DiskUpdateOutcome::Empty;
            }
        }

        let parsed = extract_symbols_with_parser(ts_parser, &content, language);
        self.parse_count = self.parse_count.saturating_add(1);

        let Some(symbols) = parsed else {
            self.entries.pop(rel_path);
            return DiskUpdateOutcome::Invalid;
        };

        let rel_owned = rel_path.to_owned();
        if symbols.is_empty() {
            self.entries.pop(rel_path);
            self.empty_files.put(
                rel_owned,
                EmptyFileEntry {
                    content_hash,
                    byte_len: content.len(),
                    fingerprint: Some(fingerprint),
                    indexed_at: now,
                },
            );
            return DiskUpdateOutcome::Empty;
        }

        self.empty_files.pop(rel_path);
        let entry = CachedFileEntry {
            summary: RepoFileSummary {
                rel_path: rel_owned.clone(),
                language,
                symbols,
                content_hash,
                byte_len: content.len(),
            },
            fingerprint: Some(fingerprint),
            indexed_at: now,
        };
        self.entries.put(rel_owned, entry);
        DiskUpdateOutcome::Tracked
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DiskUpdateOutcome {
    Tracked,
    Empty,
    Invalid,
}

const fn language_supports_symbols(language: LanguageId) -> bool {
    !matches!(
        language,
        LanguageId::Json
            | LanguageId::Html
            | LanguageId::Css
            | LanguageId::Yaml
            | LanguageId::PlainText
    )
}

const fn is_doc_section_language(language: LanguageId) -> bool {
    matches!(language, LanguageId::Toml | LanguageId::Markdown)
}

fn is_fingerprint_trustworthy(
    cached_fp: Option<FileFingerprint>,
    disk_fp: FileFingerprint,
    indexed_at: Option<SystemTime>,
) -> bool {
    let (Some(prev_fp), Some(prev_mtime), Some(disk_mtime), Some(indexed_at)) = (
        cached_fp,
        cached_fp.and_then(|fp| fp.mtime),
        disk_fp.mtime,
        indexed_at,
    ) else {
        return false;
    };
    if prev_fp.len != disk_fp.len || prev_mtime != disk_mtime {
        return false;
    }
    indexed_at
        .duration_since(disk_mtime)
        .is_ok_and(|age| age >= RACY_MTIME_WINDOW)
}

fn should_skip_walk_dir(name: &str, path: &Path, workspace_root: &Path) -> bool {
    if matches!(name, ".git" | "target" | "node_modules" | ".hg" | ".svn") {
        return true;
    }
    if let Ok(rel) = path.strip_prefix(workspace_root) {
        let rel_str = rel.to_string_lossy();
        if rel_str.starts_with(".agents/worktrees") || rel_str.starts_with(".agents\\worktrees") {
            return true;
        }
    }
    false
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    let mut has_root = false;
    for comp in path.components() {
        match comp {
            Component::Prefix(prefix) => {
                out.push(prefix.as_os_str());
                has_root = true;
            }
            Component::RootDir => {
                out.push(comp.as_os_str());
                has_root = true;
            }
            Component::CurDir => {}
            Component::Normal(part) => out.push(part),
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                } else if !has_root {
                    out.push(comp.as_os_str());
                }
            }
        }
    }
    out
}

fn canonicalize_best_effort(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    let abs = if path.is_absolute() {
        lexical_normalize(path)
    } else {
        match env::current_dir() {
            Ok(cwd) => lexical_normalize(&cwd.join(path)),
            Err(_) => lexical_normalize(path),
        }
    };
    let mut tail = Vec::new();
    let mut cursor = abs.as_path();
    loop {
        if let Ok(canon_ancestor) = fs::canonicalize(cursor) {
            let mut joined = canon_ancestor;
            for part in tail.into_iter().rev() {
                joined.push(part);
            }
            return lexical_normalize(&joined);
        }
        let Some(name) = cursor.file_name() else {
            return abs;
        };
        tail.push(name.to_os_string());
        let Some(parent) = cursor.parent() else {
            return abs;
        };
        cursor = parent;
    }
}

fn path_to_slash_string(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    let trimmed = raw.strip_prefix("./").unwrap_or(&raw);
    trimmed.to_owned()
}

fn normalize_rel_str(rel_path: &str) -> String {
    let replaced = rel_path.replace('\\', "/");
    let normalized = lexical_normalize(Path::new(&replaced));
    path_to_slash_string(&normalized)
}

fn normalize_rel_path(workspace_root: &Path, path: &Path) -> String {
    normalize_rel_path_with_root(workspace_root, None, path)
}

fn normalize_rel_path_with_root(
    workspace_root: &Path,
    canonical_root: Option<&Path>,
    path: &Path,
) -> String {
    let norm_path = lexical_normalize(path);

    if norm_path.is_relative() {
        if workspace_root.is_relative() {
            let norm_ws = lexical_normalize(workspace_root);
            if !norm_ws.as_os_str().is_empty() {
                if let Ok(stripped) = norm_path.strip_prefix(&norm_ws) {
                    return path_to_slash_string(stripped);
                }
            }
        }
        return path_to_slash_string(&norm_path);
    }

    if workspace_root.is_absolute() {
        let norm_ws = lexical_normalize(workspace_root);
        if let Ok(stripped) = norm_path.strip_prefix(&norm_ws) {
            return path_to_slash_string(stripped);
        }
    }

    let owned_canon;
    let canon_root = match canonical_root {
        Some(root) => root,
        None => {
            owned_canon = canonicalize_best_effort(workspace_root);
            &owned_canon
        }
    };

    if let Ok(stripped) = norm_path.strip_prefix(canon_root) {
        return path_to_slash_string(stripped);
    }

    let canon_path = canonicalize_best_effort(&norm_path);
    if let Ok(stripped) = canon_path.strip_prefix(canon_root) {
        return path_to_slash_string(stripped);
    }

    path_to_slash_string(&norm_path)
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0100_0000_01b3;
    let mut hash = OFFSET_BASIS;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

fn render_entries<'a>(
    entries: impl Iterator<Item = &'a RepoFileSummary>,
    max_bytes: usize,
) -> String {
    if max_bytes == 0 {
        return String::new();
    }

    let mut out = String::new();
    for summary in entries {
        if summary.symbols.is_empty() {
            continue;
        }

        let header = format!("{}:\n", summary.rel_path);
        let first_sym = &summary.symbols[0];
        let first_line = format!("  L{}: {}\n", first_sym.line, first_sym.signature);

        if out
            .len()
            .saturating_add(header.len())
            .saturating_add(first_line.len())
            > max_bytes
        {
            if out.is_empty() {
                let combined = format!("{header}{first_line}");
                let cut = floor_char_boundary(&combined, max_bytes);
                out.push_str(&combined[..cut]);
            }
            break;
        }

        out.push_str(&header);
        out.push_str(&first_line);

        for sym in &summary.symbols[1..] {
            let line = format!("  L{}: {}\n", sym.line, sym.signature);
            if out.len().saturating_add(line.len()) > max_bytes {
                return out;
            }
            out.push_str(&line);
        }
    }

    out
}

fn floor_char_boundary(s: &str, max_bytes: usize) -> usize {
    if max_bytes >= s.len() {
        return s.len();
    }
    let mut idx = max_bytes;
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn extract_symbols_with_parser(
    ts_parser: &mut TsParserSession,
    source: &str,
    language: LanguageId,
) -> Option<Vec<SymbolSignature>> {
    let mut symbols = match language {
        LanguageId::Rust => extract_rust_symbols(ts_parser, source)?,
        LanguageId::Toml => extract_toml_sections(ts_parser, source)?,
        LanguageId::Markdown => extract_markdown_headings(ts_parser, source)?,
        LanguageId::Python
        | LanguageId::JavaScript
        | LanguageId::TypeScript
        | LanguageId::C
        | LanguageId::Cpp
        | LanguageId::Go
        | LanguageId::Java
        | LanguageId::Lua
        | LanguageId::Shell
        | LanguageId::Sql => extract_line_based_symbols(source, language),
        LanguageId::Json
        | LanguageId::Html
        | LanguageId::Css
        | LanguageId::Yaml
        | LanguageId::PlainText => Vec::new(),
    };
    symbols.truncate(MAX_SYMBOLS_PER_FILE);
    symbols.shrink_to_fit();
    Some(symbols)
}

#[derive(Clone, Debug)]
enum RustScope {
    Module,
    InherentImpl(Option<String>),
    TraitImpl(Option<String>),
    Trait(Option<String>),
}

/// Iteratively walks a Rust Tree-sitter AST (zero recursion) extracting public items, `pub use`
/// re-exports, `pub` items inside inherent `impl` blocks, trait items inside `pub trait` blocks,
/// and all methods/types/consts inside `impl Trait for Type` blocks, stripping all bodies and
/// constant/static RHS initializers.
fn extract_rust_symbols(
    ts_parser: &mut TsParserSession,
    source: &str,
) -> Option<Vec<SymbolSignature>> {
    let tree = ts_parser.parse(LanguageId::Rust, source)?;

    let mut out = Vec::new();
    let mut stack: Vec<(Node<'_>, RustScope)> = vec![(tree.root_node(), RustScope::Module)];

    while let Some((node, scope)) = stack.pop() {
        if out.len() >= MAX_SYMBOLS_PER_FILE {
            break;
        }

        match node.kind() {
            "source_file" | "declaration_list" => {
                push_children_reversed(&mut stack, node, &scope);
            }
            "impl_item" => {
                if matches!(scope, RustScope::Module) {
                    if let Some(body) = node.child_by_field_name("body") {
                        let prefix = rust_impl_prefix(node, source);
                        let child_scope = if node.child_by_field_name("trait").is_some() {
                            RustScope::TraitImpl(prefix)
                        } else {
                            RustScope::InherentImpl(prefix)
                        };
                        stack.push((body, child_scope));
                    }
                }
            }
            "use_declaration" => {
                if matches!(scope, RustScope::Module) && has_rust_visibility(node) {
                    let sig = extract_rust_item_signature(node, source, false);
                    if !sig.is_empty() {
                        out.push(SymbolSignature {
                            kind: SymbolKind::Module,
                            line: node.start_position().row.saturating_add(1),
                            signature: sig,
                        });
                    }
                }
            }
            "mod_item" => {
                if matches!(scope, RustScope::Module) && has_rust_visibility(node) {
                    let sig = extract_rust_item_signature(node, source, true);
                    if !sig.is_empty() {
                        out.push(SymbolSignature {
                            kind: SymbolKind::Module,
                            line: node.start_position().row.saturating_add(1),
                            signature: sig,
                        });
                    }
                    if let Some(body) = node.child_by_field_name("body") {
                        stack.push((body, RustScope::Module));
                    }
                }
            }
            "trait_item" => {
                if matches!(scope, RustScope::Module) && has_rust_visibility(node) {
                    let sig = extract_rust_item_signature(node, source, true);
                    if !sig.is_empty() {
                        out.push(SymbolSignature {
                            kind: SymbolKind::Trait,
                            line: node.start_position().row.saturating_add(1),
                            signature: sig,
                        });
                    }
                    if let Some(body) = node.child_by_field_name("body") {
                        let prefix = rust_trait_prefix(node, source);
                        stack.push((body, RustScope::Trait(prefix)));
                    }
                }
            }
            "struct_item" => {
                if matches!(scope, RustScope::Module) && has_rust_visibility(node) {
                    let sig = extract_rust_struct_signature(node, source);
                    if !sig.is_empty() {
                        out.push(SymbolSignature {
                            kind: SymbolKind::Struct,
                            line: node.start_position().row.saturating_add(1),
                            signature: sig,
                        });
                    }
                }
            }
            "enum_item" => {
                if matches!(scope, RustScope::Module) && has_rust_visibility(node) {
                    let sig = extract_rust_item_signature(node, source, true);
                    if !sig.is_empty() {
                        out.push(SymbolSignature {
                            kind: SymbolKind::Enum,
                            line: node.start_position().row.saturating_add(1),
                            signature: sig,
                        });
                    }
                }
            }
            "function_item" => match &scope {
                RustScope::Module => {
                    if has_rust_visibility(node) {
                        let sig = extract_rust_item_signature(node, source, true);
                        if !sig.is_empty() {
                            out.push(SymbolSignature {
                                kind: SymbolKind::Function,
                                line: node.start_position().row.saturating_add(1),
                                signature: sig,
                            });
                        }
                    }
                }
                RustScope::InherentImpl(prefix) => {
                    if has_rust_visibility(node) {
                        let raw_sig = extract_rust_item_signature(node, source, true);
                        let sig = prepend_scope_prefix(prefix.as_deref(), &raw_sig);
                        if !sig.is_empty() {
                            out.push(SymbolSignature {
                                kind: SymbolKind::Method,
                                line: node.start_position().row.saturating_add(1),
                                signature: sig,
                            });
                        }
                    }
                }
                RustScope::TraitImpl(prefix) | RustScope::Trait(prefix) => {
                    // Trait impl methods and methods inside a `pub trait` never carry `pub`.
                    let raw_sig = extract_rust_item_signature(node, source, true);
                    let sig = prepend_scope_prefix(prefix.as_deref(), &raw_sig);
                    if !sig.is_empty() {
                        out.push(SymbolSignature {
                            kind: SymbolKind::Method,
                            line: node.start_position().row.saturating_add(1),
                            signature: sig,
                        });
                    }
                }
            },
            "function_signature_item" => {
                if let RustScope::Trait(prefix) = &scope {
                    let raw_sig = extract_rust_item_signature(node, source, false);
                    let sig = prepend_scope_prefix(prefix.as_deref(), &raw_sig);
                    if !sig.is_empty() {
                        out.push(SymbolSignature {
                            kind: SymbolKind::Method,
                            line: node.start_position().row.saturating_add(1),
                            signature: sig,
                        });
                    }
                }
            }
            "type_item" | "associated_type" => match &scope {
                RustScope::Module => {
                    if has_rust_visibility(node) {
                        let sig = extract_rust_item_signature(node, source, false);
                        if !sig.is_empty() {
                            out.push(SymbolSignature {
                                kind: SymbolKind::TypeAlias,
                                line: node.start_position().row.saturating_add(1),
                                signature: sig,
                            });
                        }
                    }
                }
                RustScope::InherentImpl(prefix) => {
                    if has_rust_visibility(node) {
                        let raw_sig = extract_rust_item_signature(node, source, false);
                        let sig = prepend_scope_prefix(prefix.as_deref(), &raw_sig);
                        if !sig.is_empty() {
                            out.push(SymbolSignature {
                                kind: SymbolKind::TypeAlias,
                                line: node.start_position().row.saturating_add(1),
                                signature: sig,
                            });
                        }
                    }
                }
                RustScope::TraitImpl(prefix) | RustScope::Trait(prefix) => {
                    let raw_sig = extract_rust_item_signature(node, source, false);
                    let sig = prepend_scope_prefix(prefix.as_deref(), &raw_sig);
                    if !sig.is_empty() {
                        out.push(SymbolSignature {
                            kind: SymbolKind::TypeAlias,
                            line: node.start_position().row.saturating_add(1),
                            signature: sig,
                        });
                    }
                }
            },
            "const_item" | "static_item" => match &scope {
                RustScope::Module => {
                    if has_rust_visibility(node) {
                        let sig = extract_rust_const_signature(node, source);
                        if !sig.is_empty() {
                            out.push(SymbolSignature {
                                kind: SymbolKind::Const,
                                line: node.start_position().row.saturating_add(1),
                                signature: sig,
                            });
                        }
                    }
                }
                RustScope::InherentImpl(prefix) => {
                    if has_rust_visibility(node) {
                        let raw_sig = extract_rust_const_signature(node, source);
                        let sig = prepend_scope_prefix(prefix.as_deref(), &raw_sig);
                        if !sig.is_empty() {
                            out.push(SymbolSignature {
                                kind: SymbolKind::Const,
                                line: node.start_position().row.saturating_add(1),
                                signature: sig,
                            });
                        }
                    }
                }
                RustScope::TraitImpl(prefix) | RustScope::Trait(prefix) => {
                    let raw_sig = extract_rust_const_signature(node, source);
                    let sig = prepend_scope_prefix(prefix.as_deref(), &raw_sig);
                    if !sig.is_empty() {
                        out.push(SymbolSignature {
                            kind: SymbolKind::Const,
                            line: node.start_position().row.saturating_add(1),
                            signature: sig,
                        });
                    }
                }
            },
            _ => {}
        }
    }

    Some(out)
}

fn push_children_reversed<'a>(
    stack: &mut Vec<(Node<'a>, RustScope)>,
    node: Node<'a>,
    scope: &RustScope,
) {
    let count = node.named_child_count();
    for idx in (0..count).rev() {
        if let Some(child) = node.named_child(idx) {
            stack.push((child, scope.clone()));
        }
    }
}

fn has_rust_visibility(node: Node<'_>) -> bool {
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        if child.kind() == "visibility_modifier" {
            return true;
        }
    }
    false
}

fn rust_impl_prefix(node: Node<'_>, source: &str) -> Option<String> {
    let ty_node = node.child_by_field_name("type")?;
    let ty_text = collapse_and_truncate_signature(safe_slice(
        source,
        ty_node.start_byte(),
        ty_node.end_byte(),
    ));
    if ty_text.is_empty() {
        return None;
    }
    if let Some(trait_node) = node.child_by_field_name("trait") {
        let trait_text = collapse_and_truncate_signature(safe_slice(
            source,
            trait_node.start_byte(),
            trait_node.end_byte(),
        ));
        if !trait_text.is_empty() {
            return Some(format!("impl {trait_text} for {ty_text}"));
        }
    }
    Some(format!("impl {ty_text}"))
}

fn rust_trait_prefix(node: Node<'_>, source: &str) -> Option<String> {
    let name_node = node.child_by_field_name("name")?;
    let name_text = collapse_and_truncate_signature(safe_slice(
        source,
        name_node.start_byte(),
        name_node.end_byte(),
    ));
    if name_text.is_empty() {
        None
    } else {
        Some(format!("trait {name_text}"))
    }
}

fn prepend_scope_prefix(prefix: Option<&str>, sig: &str) -> String {
    if sig.is_empty() {
        return String::new();
    }
    match prefix {
        Some(p) if !p.is_empty() => collapse_and_truncate_signature(&format!("{p}: {sig}")),
        _ => sig.to_owned(),
    }
}

fn extract_rust_struct_signature(node: Node<'_>, source: &str) -> String {
    let end = match node.child_by_field_name("body") {
        // Braced struct: stop before `{`.
        Some(body) if body.kind() == "field_declaration_list" => body.start_byte(),
        // Tuple or unit struct: keep signature up to `;`.
        _ => node.end_byte(),
    };
    let raw = safe_slice(source, node.start_byte(), end)
        .trim_end()
        .trim_end_matches(';')
        .trim_end_matches(',');
    collapse_and_truncate_signature(raw)
}

fn extract_rust_item_signature(node: Node<'_>, source: &str, strip_brace_body: bool) -> String {
    let end = if strip_brace_body {
        if let Some(body) = node.child_by_field_name("body") {
            body.start_byte()
        } else {
            // Fallback for partial/error AST nodes: cut at the first `{`.
            let full = safe_slice(source, node.start_byte(), node.end_byte());
            match full.find('{') {
                Some(rel_brace) => node.start_byte().saturating_add(rel_brace),
                None => node.end_byte(),
            }
        }
    } else {
        node.end_byte()
    };

    let raw = safe_slice(source, node.start_byte(), end)
        .trim_end()
        .trim_end_matches(';')
        .trim_end_matches(',');
    collapse_and_truncate_signature(raw)
}

fn extract_rust_const_signature(node: Node<'_>, source: &str) -> String {
    let raw = if let Some(ty_node) = node.child_by_field_name("type") {
        // Emit strictly `pub const NAME: Type` / `pub static NAME: Type`, never RHS values.
        safe_slice(source, node.start_byte(), ty_node.end_byte())
    } else if let Some(val_node) = node.child_by_field_name("value") {
        safe_slice(source, node.start_byte(), val_node.start_byte())
    } else {
        let full = safe_slice(source, node.start_byte(), node.end_byte());
        strip_top_level_assignment(full)
    };
    let trimmed = raw
        .trim_end()
        .trim_end_matches(';')
        .trim_end()
        .trim_end_matches('=');
    collapse_and_truncate_signature(trimmed)
}

fn strip_top_level_assignment(raw: &str) -> &str {
    let mut depth = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;

    for (idx, ch) in raw.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && (in_single || in_double) {
            escaped = true;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            continue;
        }
        if in_single || in_double {
            continue;
        }
        match ch {
            '(' | '[' | '{' | '<' => depth = depth.saturating_add(1),
            ')' | ']' | '}' | '>' => depth = depth.saturating_sub(1),
            '=' if depth == 0 => return raw[..idx].trim_end(),
            _ => {}
        }
    }
    raw
}

/// Iteratively walks a TOML Tree-sitter AST extracting `[table]` and `[[array_table]]` headers.
fn extract_toml_sections(
    ts_parser: &mut TsParserSession,
    source: &str,
) -> Option<Vec<SymbolSignature>> {
    let tree = ts_parser.parse(LanguageId::Toml, source)?;

    let mut out = Vec::new();
    let mut cursor = tree.root_node().walk();

    'walk: loop {
        let node = cursor.node();
        let kind = node.kind();
        let is_section = kind == "table" || kind == "table_array_element";
        if is_section {
            let raw = safe_slice(source, node.start_byte(), node.end_byte());
            let first_line = raw.lines().next().unwrap_or("");
            let header = trim_toml_header_line(first_line);
            let sig = collapse_and_truncate_signature(header);
            if !sig.is_empty() {
                out.push(SymbolSignature {
                    kind: SymbolKind::Section,
                    line: node.start_position().row.saturating_add(1),
                    signature: sig,
                });
                if out.len() >= MAX_SYMBOLS_PER_FILE {
                    break 'walk;
                }
            }
        }

        if !is_section && cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                break 'walk;
            }
        }
    }

    Some(out)
}

fn trim_toml_header_line(line: &str) -> &str {
    let trimmed = line.trim();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut last_close_bracket = None;

    for (idx, ch) in trimmed.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && in_double {
            escaped = true;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            continue;
        }
        if !in_single && !in_double {
            if ch == '#' {
                return trimmed[..idx].trim_end();
            }
            if ch == ']' {
                last_close_bracket = Some(idx + 1);
            }
        }
    }

    match last_close_bracket {
        Some(end) => trimmed[..end].trim_end(),
        None => trimmed,
    }
}

/// Iteratively walks a Markdown Tree-sitter AST extracting ATX headings (`# ...`).
fn extract_markdown_headings(
    ts_parser: &mut TsParserSession,
    source: &str,
) -> Option<Vec<SymbolSignature>> {
    let tree = ts_parser.parse(LanguageId::Markdown, source)?;

    let mut out = Vec::new();
    let mut cursor = tree.root_node().walk();

    'walk: loop {
        let node = cursor.node();
        let kind = node.kind();
        if kind == "atx_heading" {
            let raw = safe_slice(source, node.start_byte(), node.end_byte());
            let sig = collapse_and_truncate_signature(raw);
            if !sig.is_empty() {
                out.push(SymbolSignature {
                    kind: SymbolKind::Section,
                    line: node.start_position().row.saturating_add(1),
                    signature: sig,
                });
                if out.len() >= MAX_SYMBOLS_PER_FILE {
                    break 'walk;
                }
            }
        }

        let descend = matches!(kind, "document" | "section");
        if descend && cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                break 'walk;
            }
        }
    }

    Some(out)
}

/// Lightweight line-based signature extractor for non-Tree-sitter code languages
/// (JS/TS/Python/Go/C/C++/Java/Lua/Shell/SQL).
fn extract_line_based_symbols(source: &str, language: LanguageId) -> Vec<SymbolSignature> {
    let mut out = Vec::new();
    let lines: Vec<&str> = source.lines().collect();
    let mut in_block_comment = false;
    let mut py_triple_quote: Option<&'static str> = None;
    let mut py_skip_indent: Option<usize> = None;
    let mut idx = 0usize;

    while idx < lines.len() {
        if out.len() >= MAX_SYMBOLS_PER_FILE {
            break;
        }

        let raw_line = lines[idx];

        if language == LanguageId::Python {
            if py_triple_quote.is_some() {
                advance_python_triple_quote(raw_line, &mut py_triple_quote);
                idx += 1;
                continue;
            }
            let trimmed_start = raw_line.trim_start();
            if trimmed_start.is_empty() || trimmed_start.starts_with('#') {
                idx += 1;
                continue;
            }
            if starts_with_python_triple_quote(trimmed_start) {
                advance_python_triple_quote(raw_line, &mut py_triple_quote);
                idx += 1;
                continue;
            }

            let indent = leading_indent_width(raw_line);
            if let Some(skip_at) = py_skip_indent {
                if indent > skip_at {
                    advance_python_triple_quote(raw_line, &mut py_triple_quote);
                    idx += 1;
                    continue;
                }
                py_skip_indent = None;
            }

            let trimmed = trimmed_start.trim_end();
            match classify_python_line(trimmed, indent > 0) {
                PythonLineKind::Public(kind) => {
                    let (header, consumed) = collect_python_header(&lines, idx);
                    let sig = collapse_and_truncate_signature(&header);
                    if !sig.is_empty() {
                        out.push(SymbolSignature {
                            kind,
                            line: idx.saturating_add(1),
                            signature: sig,
                        });
                    }
                    idx = idx.saturating_add(consumed);
                }
                PythonLineKind::PrivateClass => {
                    py_skip_indent = Some(indent);
                    advance_python_triple_quote(raw_line, &mut py_triple_quote);
                    idx += 1;
                }
                PythonLineKind::Ignore => {
                    advance_python_triple_quote(raw_line, &mut py_triple_quote);
                    idx += 1;
                }
            }
            continue;
        }

        let cleaned_comment_line = if supports_c_block_comments(language) {
            strip_c_comments(raw_line, &mut in_block_comment, language)
        } else {
            raw_line.to_owned()
        };

        let trimmed = cleaned_comment_line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with("//")
            || trimmed.starts_with('#')
            || trimmed.starts_with("--")
        {
            idx += 1;
            continue;
        }

        let is_indented = raw_line.starts_with(' ') || raw_line.starts_with('\t');
        let Some(classification) = classify_code_line(trimmed, is_indented, language) else {
            idx += 1;
            continue;
        };

        let (raw_sig, consumed) = if classification.preserve_braces {
            collect_reexport_statement(&lines, idx, trimmed, &mut in_block_comment, language)
        } else {
            (strip_line_body(trimmed).to_owned(), 1)
        };

        let sig = collapse_and_truncate_signature(&raw_sig);
        if !sig.is_empty() {
            out.push(SymbolSignature {
                kind: classification.kind,
                line: idx.saturating_add(1),
                signature: sig,
            });
        }
        idx = idx.saturating_add(consumed);
    }

    out
}

#[derive(Clone, Copy, Debug)]
struct CodeLineClassification {
    kind: SymbolKind,
    preserve_braces: bool,
}

#[derive(Clone, Copy, Debug)]
enum PythonLineKind {
    Public(SymbolKind),
    PrivateClass,
    Ignore,
}

const fn supports_c_block_comments(language: LanguageId) -> bool {
    matches!(
        language,
        LanguageId::JavaScript
            | LanguageId::TypeScript
            | LanguageId::C
            | LanguageId::Cpp
            | LanguageId::Go
            | LanguageId::Java
            | LanguageId::Sql
    )
}

/// Strips `/* ... */` block comments (updating multiline state) and trailing `//` line comments
/// (except SQL) while preserving comment-like sequences inside string literals.
fn strip_c_comments(line: &str, in_block_comment: &mut bool, language: LanguageId) -> String {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0usize;
    let mut in_quote: Option<u8> = None;
    let mut escaped = false;

    while i < len {
        if *in_block_comment {
            if bytes[i] == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
                *in_block_comment = false;
                i += 2;
                out.push(' ');
            } else {
                i += 1;
            }
            continue;
        }

        let b = bytes[i];
        if let Some(q) = in_quote {
            if escaped {
                escaped = false;
            } else if b == b'\\' && !(q == b'`' && language == LanguageId::Go) {
                escaped = true;
            } else if b == q {
                in_quote = None;
            }
            if let Some(ch) = line[i..].chars().next() {
                out.push(ch);
                i += ch.len_utf8();
            } else {
                break;
            }
            continue;
        }

        if b == b'"' || b == b'\'' || b == b'`' {
            in_quote = Some(b);
            out.push(b as char);
            i += 1;
            continue;
        }

        if b == b'/' && i + 1 < len {
            if bytes[i + 1] == b'/' && language != LanguageId::Sql {
                break;
            }
            if bytes[i + 1] == b'*' {
                *in_block_comment = true;
                i += 2;
                continue;
            }
        }

        if let Some(ch) = line[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }

    out
}

fn starts_with_python_triple_quote(trimmed_start: &str) -> bool {
    let rest = trimmed_start.trim_start_matches(['r', 'R', 'f', 'F', 'b', 'B', 'u', 'U']);
    rest.starts_with("\"\"\"") || rest.starts_with("'''")
}

/// Scans `line` tracking Python triple-quoted string state (`"""` / `'''`), respecting escapes,
/// single-line strings, and `#` comments outside strings.
fn advance_python_triple_quote(line: &str, active: &mut Option<&'static str>) {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut in_single_quote: Option<u8> = None;

    while i < len {
        if let Some(delim) = *active {
            let db = delim.as_bytes()[0];
            if bytes[i] == b'\\' {
                i = i.saturating_add(2);
                continue;
            }
            if bytes[i] == db && i + 2 < len && bytes[i + 1] == db && bytes[i + 2] == db {
                *active = None;
                i += 3;
                continue;
            }
            i += 1;
            continue;
        }

        let b = bytes[i];
        if let Some(q) = in_single_quote {
            if b == b'\\' {
                i = i.saturating_add(2);
                continue;
            }
            if b == q {
                in_single_quote = None;
            }
            i += 1;
            continue;
        }

        if b == b'#' {
            break;
        }
        if (b == b'"' || b == b'\'') && i + 2 < len && bytes[i + 1] == b && bytes[i + 2] == b {
            *active = Some(if b == b'"' { "\"\"\"" } else { "'''" });
            i += 3;
            continue;
        }
        if b == b'"' || b == b'\'' {
            in_single_quote = Some(b);
        }
        i += 1;
    }
}

fn leading_indent_width(line: &str) -> usize {
    let mut width = 0usize;
    for ch in line.chars() {
        match ch {
            ' ' => width = width.saturating_add(1),
            '\t' => width = width.saturating_add(4),
            _ => break,
        }
    }
    width
}

fn extract_leading_ident(s: &str) -> &str {
    let s = s.trim_start();
    let end = s
        .char_indices()
        .find(|(_, ch)| !(ch.is_alphanumeric() || *ch == '_'))
        .map_or(s.len(), |(idx, _)| idx);
    &s[..end]
}

fn classify_python_line(trimmed: &str, is_indented: bool) -> PythonLineKind {
    if let Some(rest) = strip_keyword_prefix(trimmed, "class") {
        let name = extract_leading_ident(rest);
        if name.is_empty() {
            return PythonLineKind::Ignore;
        }
        if name.starts_with('_') {
            return PythonLineKind::PrivateClass;
        }
        return PythonLineKind::Public(SymbolKind::Struct);
    }

    let def_rest = if let Some(rest) = strip_keyword_prefix(trimmed, "def") {
        Some(rest)
    } else if let Some(after_async) = strip_keyword_prefix(trimmed, "async") {
        strip_keyword_prefix(after_async, "def")
    } else {
        None
    };

    if let Some(rest) = def_rest {
        let name = extract_leading_ident(rest);
        if name.is_empty() || name.starts_with('_') {
            return PythonLineKind::Ignore;
        }
        return PythonLineKind::Public(if is_indented {
            SymbolKind::Method
        } else {
            SymbolKind::Function
        });
    }

    PythonLineKind::Ignore
}

/// Collects a single-line or multiline Python `def`/`async def`/`class` header up to its
/// terminating top-level `:` (depth 0 outside strings and `#` comments), stripping any inline body.
fn collect_python_header(lines: &[&str], start_idx: usize) -> (String, usize) {
    let mut header = String::new();
    let mut depth = 0usize;
    let mut in_quote: Option<char> = None;
    let mut escaped = false;
    let mut consumed = 0usize;
    let mut found_header_colon = false;
    let max_idx = lines
        .len()
        .min(start_idx.saturating_add(MAX_MULTILINE_HEADER_LINES));

    for line in &lines[start_idx..max_idx] {
        consumed += 1;
        let part = line.trim();
        if !header.is_empty() && !part.is_empty() {
            header.push(' ');
        }
        for ch in part.chars() {
            if let Some(q) = in_quote {
                header.push(ch);
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == q {
                    in_quote = None;
                }
                continue;
            }
            if ch == '#' {
                break;
            }
            if ch == '"' || ch == '\'' {
                in_quote = Some(ch);
                header.push(ch);
                continue;
            }
            match ch {
                '(' | '[' | '{' => {
                    depth = depth.saturating_add(1);
                    header.push(ch);
                }
                ')' | ']' | '}' => {
                    depth = depth.saturating_sub(1);
                    header.push(ch);
                }
                ':' if depth == 0 => {
                    header.push(':');
                    found_header_colon = true;
                    break;
                }
                _ => header.push(ch),
            }
        }
        if found_header_colon {
            break;
        }
    }

    if found_header_colon {
        (header, consumed.max(1))
    } else {
        let first_line = lines.get(start_idx).copied().unwrap_or("").trim();
        (first_line.to_owned(), 1)
    }
}

fn collect_reexport_statement(
    lines: &[&str],
    start_idx: usize,
    first_trimmed: &str,
    in_block_comment: &mut bool,
    language: LanguageId,
) -> (String, usize) {
    let mut joined = first_trimmed.to_owned();
    let mut consumed = 1usize;

    if joined.contains('{') && !joined.contains('}') {
        let saved_comment_state = *in_block_comment;
        let mut found_end = false;
        let max_idx = lines
            .len()
            .min(start_idx.saturating_add(MAX_MULTILINE_HEADER_LINES));
        for next_line in &lines[start_idx + 1..max_idx] {
            consumed += 1;
            let cleaned = if supports_c_block_comments(language) {
                strip_c_comments(next_line, in_block_comment, language)
            } else {
                (*next_line).to_owned()
            };
            let part = cleaned.trim();
            if !part.is_empty() {
                joined.push(' ');
                joined.push_str(part);
            }
            if part.contains('}') || part.ends_with(';') {
                found_end = true;
                break;
            }
        }
        if !found_end {
            *in_block_comment = saved_comment_state;
            joined = first_trimmed.to_owned();
            consumed = 1;
        }
    }

    let trimmed = joined
        .trim_end()
        .trim_end_matches(';')
        .trim_end()
        .to_owned();
    (trimmed, consumed)
}

fn classify_code_line(
    trimmed: &str,
    is_indented: bool,
    language: LanguageId,
) -> Option<CodeLineClassification> {
    if matches!(language, LanguageId::JavaScript | LanguageId::TypeScript)
        && starts_with_keyword(trimmed, "export")
    {
        return classify_js_ts_export(trimmed);
    }

    if language == LanguageId::Go {
        return classify_go_line(trimmed, is_indented);
    }

    if starts_with_keyword(trimmed, "pub") {
        let rest = trimmed["pub".len()..].trim_start();
        let kind = if starts_with_keyword(rest, "struct") {
            SymbolKind::Struct
        } else if starts_with_keyword(rest, "trait") || starts_with_keyword(rest, "interface") {
            SymbolKind::Trait
        } else if starts_with_keyword(rest, "enum") {
            SymbolKind::Enum
        } else if starts_with_keyword(rest, "type") {
            SymbolKind::TypeAlias
        } else if starts_with_keyword(rest, "const") {
            SymbolKind::Const
        } else if starts_with_keyword(rest, "mod") || starts_with_keyword(rest, "use") {
            SymbolKind::Module
        } else if starts_with_keyword(rest, "fn") || starts_with_async_keyword(rest, "fn") {
            SymbolKind::Function
        } else {
            return None;
        };
        return Some(CodeLineClassification {
            kind,
            preserve_braces: starts_with_keyword(rest, "use"),
        });
    }

    if starts_with_keyword(trimmed, "fn")
        || starts_with_async_keyword(trimmed, "fn")
        || starts_with_keyword(trimmed, "function")
        || starts_with_async_keyword(trimmed, "function")
    {
        return Some(CodeLineClassification {
            kind: if is_indented {
                SymbolKind::Method
            } else {
                SymbolKind::Function
            },
            preserve_braces: false,
        });
    }

    if starts_with_keyword(trimmed, "class") || starts_with_keyword(trimmed, "struct") {
        return Some(CodeLineClassification {
            kind: SymbolKind::Struct,
            preserve_braces: false,
        });
    }

    if starts_with_keyword(trimmed, "interface") {
        return Some(CodeLineClassification {
            kind: SymbolKind::Trait,
            preserve_braces: false,
        });
    }

    if starts_with_keyword(trimmed, "enum") && !is_indented {
        return Some(CodeLineClassification {
            kind: SymbolKind::Enum,
            preserve_braces: false,
        });
    }

    if language == LanguageId::TypeScript && starts_with_keyword(trimmed, "type") && !is_indented {
        return Some(CodeLineClassification {
            kind: SymbolKind::TypeAlias,
            preserve_braces: false,
        });
    }

    if matches!(language, LanguageId::C | LanguageId::Cpp)
        && starts_with_keyword(trimmed, "typedef")
        && !is_indented
    {
        return Some(CodeLineClassification {
            kind: SymbolKind::TypeAlias,
            preserve_braces: false,
        });
    }

    if language == LanguageId::Java && starts_with_keyword(trimmed, "public") {
        if trimmed.contains(" class ") {
            return Some(CodeLineClassification {
                kind: SymbolKind::Struct,
                preserve_braces: false,
            });
        }
        if trimmed.contains(" interface ") {
            return Some(CodeLineClassification {
                kind: SymbolKind::Trait,
                preserve_braces: false,
            });
        }
        if trimmed.contains(" enum ") {
            return Some(CodeLineClassification {
                kind: SymbolKind::Enum,
                preserve_braces: false,
            });
        }
        if trimmed.contains('(') {
            return Some(CodeLineClassification {
                kind: if is_indented {
                    SymbolKind::Method
                } else {
                    SymbolKind::Function
                },
                preserve_braces: false,
            });
        }
    }

    None
}

fn classify_js_ts_export(trimmed: &str) -> Option<CodeLineClassification> {
    let mut rest = trimmed["export".len()..].trim_start();
    let mut is_default = false;

    if let Some(after_default) = strip_keyword_prefix(rest, "default") {
        is_default = true;
        rest = after_default;
    }
    if let Some(after_declare) = strip_keyword_prefix(rest, "declare") {
        rest = after_declare;
    }
    if let Some(after_abstract) = strip_keyword_prefix(rest, "abstract") {
        rest = after_abstract;
    }
    if let Some(after_async) = strip_keyword_prefix(rest, "async") {
        rest = after_async;
    }

    if starts_with_keyword(rest, "interface") {
        return Some(CodeLineClassification {
            kind: SymbolKind::Trait,
            preserve_braces: false,
        });
    }
    if starts_with_keyword(rest, "class") || starts_with_keyword(rest, "struct") {
        return Some(CodeLineClassification {
            kind: SymbolKind::Struct,
            preserve_braces: false,
        });
    }
    if starts_with_keyword(rest, "enum") {
        return Some(CodeLineClassification {
            kind: SymbolKind::Enum,
            preserve_braces: false,
        });
    }
    if let Some(after_const) = strip_keyword_prefix(rest, "const") {
        let kind = if starts_with_keyword(after_const, "enum") {
            SymbolKind::Enum
        } else {
            SymbolKind::Const
        };
        return Some(CodeLineClassification {
            kind,
            preserve_braces: false,
        });
    }
    if starts_with_keyword(rest, "let") || starts_with_keyword(rest, "var") {
        return Some(CodeLineClassification {
            kind: SymbolKind::Const,
            preserve_braces: false,
        });
    }
    if let Some(after_type) = strip_keyword_prefix(rest, "type") {
        return Some(CodeLineClassification {
            kind: SymbolKind::TypeAlias,
            preserve_braces: after_type.starts_with('{') || after_type.starts_with('*'),
        });
    }
    if starts_with_keyword(rest, "function") || starts_with_keyword(rest, "fn") {
        return Some(CodeLineClassification {
            kind: SymbolKind::Function,
            preserve_braces: false,
        });
    }
    if starts_with_keyword(rest, "namespace") || starts_with_keyword(rest, "module") {
        return Some(CodeLineClassification {
            kind: SymbolKind::Module,
            preserve_braces: false,
        });
    }
    if rest.starts_with('{') || rest.starts_with('*') {
        if is_default {
            // Skip anonymous `export default { ... }` object literals.
            return None;
        }
        return Some(CodeLineClassification {
            kind: SymbolKind::Module,
            preserve_braces: true,
        });
    }
    if is_default {
        let ident = extract_leading_ident(rest);
        if !ident.is_empty() {
            return Some(CodeLineClassification {
                kind: SymbolKind::Module,
                preserve_braces: false,
            });
        }
    }

    None
}

fn classify_go_line(trimmed: &str, is_indented: bool) -> Option<CodeLineClassification> {
    if is_indented {
        return None;
    }

    if let Some(rest) = strip_keyword_prefix(trimmed, "func") {
        if rest.starts_with('(') {
            let after_recv = skip_balanced_parens(rest)?.trim_start();
            let method_name = extract_leading_ident(after_recv);
            if is_go_exported_ident(method_name) {
                return Some(CodeLineClassification {
                    kind: SymbolKind::Method,
                    preserve_braces: false,
                });
            }
            return None;
        }
        let fn_name = extract_leading_ident(rest);
        if is_go_exported_ident(fn_name) {
            return Some(CodeLineClassification {
                kind: SymbolKind::Function,
                preserve_braces: false,
            });
        }
        return None;
    }

    if let Some(rest) = strip_keyword_prefix(trimmed, "type") {
        let type_name = extract_leading_ident(rest);
        if !is_go_exported_ident(type_name) {
            return None;
        }
        let mut after_name = rest[type_name.len()..].trim_start();
        if after_name.starts_with('[') {
            if let Some(after_params) = skip_balanced_brackets(after_name) {
                after_name = after_params.trim_start();
            }
        }
        let kind = if starts_with_go_type_keyword(after_name, "struct") {
            SymbolKind::Struct
        } else if starts_with_go_type_keyword(after_name, "interface") {
            SymbolKind::Trait
        } else {
            SymbolKind::TypeAlias
        };
        return Some(CodeLineClassification {
            kind,
            preserve_braces: false,
        });
    }

    None
}

fn is_go_exported_ident(ident: &str) -> bool {
    ident.chars().next().is_some_and(char::is_uppercase)
}

fn starts_with_go_type_keyword(s: &str, keyword: &str) -> bool {
    let Some(rest) = s.strip_prefix(keyword) else {
        return false;
    };
    rest.is_empty() || rest.starts_with(char::is_whitespace) || rest.starts_with('{')
}

fn skip_balanced_parens(s: &str) -> Option<&str> {
    skip_balanced_delims(s, '(', ')')
}

fn skip_balanced_brackets(s: &str) -> Option<&str> {
    skip_balanced_delims(s, '[', ']')
}

fn skip_balanced_delims(s: &str, open: char, close: char) -> Option<&str> {
    let mut depth = 0usize;
    for (idx, ch) in s.char_indices() {
        if ch == open {
            depth = depth.saturating_add(1);
        } else if ch == close {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return Some(&s[idx + ch.len_utf8()..]);
            }
        }
    }
    None
}

fn strip_keyword_prefix<'a>(line: &'a str, keyword: &str) -> Option<&'a str> {
    let rest = line.strip_prefix(keyword)?;
    if rest.starts_with(char::is_whitespace) {
        Some(rest.trim_start())
    } else if rest.starts_with('(') {
        Some(rest)
    } else {
        None
    }
}

fn starts_with_keyword(line: &str, keyword: &str) -> bool {
    let Some(rest) = line.strip_prefix(keyword) else {
        return false;
    };
    rest.starts_with(char::is_whitespace) || rest.starts_with('(') || rest.starts_with('{')
}

fn starts_with_async_keyword(line: &str, keyword: &str) -> bool {
    let Some(rest) = line.strip_prefix("async") else {
        return false;
    };
    if !rest.starts_with(char::is_whitespace) {
        return false;
    }
    starts_with_keyword(rest.trim_start(), keyword)
}

fn strip_line_body(trimmed: &str) -> &str {
    let mut in_quote: Option<char> = None;
    let mut escaped = false;
    for (idx, ch) in trimmed.char_indices() {
        if let Some(q) = in_quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == q {
                in_quote = None;
            }
            continue;
        }
        if ch == '"' || ch == '\'' || ch == '`' {
            in_quote = Some(ch);
            continue;
        }
        if ch == '{' {
            return trimmed[..idx].trim_end().trim_end_matches(';').trim_end();
        }
    }
    trimmed.trim_end().trim_end_matches(';').trim_end()
}

fn safe_slice(source: &str, start: usize, end: usize) -> &str {
    let s = start.min(source.len());
    let e = end.min(source.len()).max(s);
    if source.is_char_boundary(s) && source.is_char_boundary(e) {
        &source[s..e]
    } else {
        ""
    }
}

fn collapse_and_truncate_signature(raw: &str) -> String {
    let mut collapsed = String::with_capacity(raw.len().min(MAX_SIGNATURE_CHARS));
    let mut prev_space = true;
    let mut char_count = 0usize;
    let mut truncated = false;

    for ch in raw.chars() {
        if ch.is_whitespace() {
            if !prev_space {
                if char_count >= MAX_SIGNATURE_CHARS {
                    truncated = true;
                    break;
                }
                collapsed.push(' ');
                char_count += 1;
                prev_space = true;
            }
        } else {
            if char_count >= MAX_SIGNATURE_CHARS {
                truncated = true;
                break;
            }
            collapsed.push(ch);
            char_count += 1;
            prev_space = false;
        }
    }

    while collapsed.ends_with(' ') {
        collapsed.pop();
    }

    if truncated {
        let keep = MAX_SIGNATURE_CHARS.saturating_sub(3);
        let mut out: String = collapsed.chars().take(keep).collect();
        while out.ends_with(' ') {
            out.pop();
        }
        out.push_str("...");
        out.shrink_to_fit();
        return out;
    }

    collapsed.shrink_to_fit();
    collapsed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_rust_public_signatures_and_excludes_private_items_and_bodies() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let file = root.join("src/engine.rs");

        let rust_source = r#"
pub mod sub;
mod private_mod {
    pub struct HiddenInPrivateMod;
}

pub const MAX_WORKERS: usize = 16;
const SECRET_SALT: &str = "DO_NOT_LEAK_PRIVATE_CONST";

pub type EngineResult<T> = Result<T, String>;
type InternalMap = Vec<usize>;

/// Public documentation comment should not clutter the signature.
#[derive(Debug, Clone)]
pub struct Engine<T>
where
    T: Send,
{
    internal_field: T,
}

struct PrivateState {
    token: String,
}

pub enum EngineMode {
    Fast,
    Safe,
}

enum PrivateMode {
    Hidden,
}

pub trait Runner: Send {
    fn run_step(&mut self, input: [u8; 4]) -> usize;
    fn default_hook(&self) -> bool {
        let body_sentinel = "TRAIT_DEFAULT_BODY_MUST_NOT_APPEAR";
        !body_sentinel.is_empty()
    }
}

trait PrivateTrait {
    fn hidden_trait_method(&self);
}

impl<T: Send> Engine<T> {
    pub fn new(value: T) -> Self {
        let body_marker = "METHOD_BODY_MUST_NOT_APPEAR";
        let _ = body_marker;
        Self { internal_field: value }
    }

    fn private_helper(&self) -> usize {
        42
    }
}

pub fn top_level_fn(buf: [u8; 64]) -> usize {
    let secret_body = "FUNCTION_BODY_MUST_NOT_APPEAR";
    buf.len() + secret_body.len()
}

fn private_free_fn() {
    let hidden = "PRIVATE_FN_BODY";
    let _ = hidden;
}
"#;

        let mut map = RepoMap::default();
        assert!(map.update_file_from_text(root, &file, rust_source));

        let summary = map.get("src/engine.rs").expect("summary present");
        assert_eq!(summary.language, LanguageId::Rust);

        // Verify expected public symbol kinds and signatures exist.
        assert!(summary
            .symbols
            .iter()
            .any(|s| s.kind == SymbolKind::Module && s.signature == "pub mod sub"));
        assert!(summary
            .symbols
            .iter()
            .any(|s| s.kind == SymbolKind::Const && s.signature.contains("pub const MAX_WORKERS")));
        assert!(summary
            .symbols
            .iter()
            .any(|s| s.kind == SymbolKind::TypeAlias
                && s.signature.contains("pub type EngineResult<T>")));
        assert!(summary
            .symbols
            .iter()
            .any(|s| s.kind == SymbolKind::Struct
                && s.signature == "pub struct Engine<T> where T: Send"));
        assert!(summary
            .symbols
            .iter()
            .any(|s| s.kind == SymbolKind::Enum && s.signature == "pub enum EngineMode"));
        assert!(summary
            .symbols
            .iter()
            .any(|s| s.kind == SymbolKind::Trait && s.signature == "pub trait Runner: Send"));
        assert!(summary.symbols.iter().any(|s| s.kind == SymbolKind::Method
            && s.signature
                .contains("fn run_step(&mut self, input: [u8; 4]) -> usize")));
        assert!(summary.symbols.iter().any(|s| s.kind == SymbolKind::Method
            && s.signature
                .contains("impl Engine<T>: pub fn new(value: T) -> Self")));
        assert!(summary
            .symbols
            .iter()
            .any(|s| s.kind == SymbolKind::Function
                && s.signature == "pub fn top_level_fn(buf: [u8; 64]) -> usize"));

        // Verify private items and ALL function/item bodies are strictly excluded.
        let rendered = map.render_compact(DEFAULT_REPO_MAP_MAX_BYTES);
        for forbidden in [
            "private_mod",
            "HiddenInPrivateMod",
            "SECRET_SALT",
            "DO_NOT_LEAK_PRIVATE_CONST",
            "InternalMap",
            "internal_field",
            "PrivateState",
            "PrivateMode",
            "PrivateTrait",
            "hidden_trait_method",
            "private_helper",
            "private_free_fn",
            "METHOD_BODY_MUST_NOT_APPEAR",
            "FUNCTION_BODY_MUST_NOT_APPEAR",
            "TRAIT_DEFAULT_BODY_MUST_NOT_APPEAR",
            "PRIVATE_FN_BODY",
        ] {
            assert!(
                !rendered.contains(forbidden),
                "rendered repo map leaked forbidden text `{forbidden}`:\n{rendered}"
            );
        }

        // Also check TOML, Markdown, and non-Tree-sitter code languages.
        let toml_src = "[package]\nname = \"demo\"\n\n[dependencies.foo] # inline\nversion = \"1\"\n\n[[bench]]\nname = \"perf\"\n";
        assert!(map.update_file_from_text(root, &root.join("Cargo.toml"), toml_src));
        let toml_sum = map.get("Cargo.toml").expect("toml summary");
        let toml_sigs: Vec<&str> = toml_sum
            .symbols
            .iter()
            .map(|s| s.signature.as_str())
            .collect();
        assert_eq!(
            toml_sigs,
            vec!["[package]", "[dependencies.foo]", "[[bench]]"]
        );

        let md_src = "# Overview\n\nSome text.\n\n```sh\n# not a heading\n```\n\n## Architecture\n";
        assert!(map.update_file_from_text(root, &root.join("README.md"), md_src));
        let md_sum = map.get("README.md").expect("md summary");
        let md_sigs: Vec<&str> = md_sum
            .symbols
            .iter()
            .map(|s| s.signature.as_str())
            .collect();
        assert_eq!(md_sigs, vec!["# Overview", "## Architecture"]);

        let ts_src = "export interface Config { debug: boolean }\nexport async function boot(cfg: Config): Promise<void> {\n  console.log(cfg);\n}\n";
        assert!(map.update_file_from_text(root, &root.join("web/app.ts"), ts_src));
        let ts_sum = map.get("web/app.ts").expect("ts summary");
        assert_eq!(ts_sum.symbols.len(), 2);
        assert_eq!(ts_sum.symbols[0].kind, SymbolKind::Trait);
        assert_eq!(ts_sum.symbols[1].kind, SymbolKind::Function);
        assert!(!ts_sum.symbols[1].signature.contains("console.log"));
    }

    #[test]
    fn incremental_scan_and_update_only_reparse_modified_files_and_evict_deleted() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        fs::create_dir_all(root.join("src")).expect("mkdir src");

        let alpha = root.join("src/alpha.rs");
        let beta = root.join("src/beta.rs");
        fs::write(&alpha, "pub fn alpha_v1() -> u32 { 1 }\n").expect("write alpha");
        fs::write(&beta, "pub fn beta_v1() -> u32 { 2 }\n").expect("write beta");

        let mut map = RepoMap::default();

        // Initial scan parses both files.
        let s1 = map.scan_workspace(root, |_| false);
        assert_eq!(s1.tracked_files, 2);
        assert_eq!(s1.parse_count, 2);
        assert_eq!(s1.cache_hits, 0);

        // Second scan with no edits: 0 new parses, +2 cache hits.
        let s2 = map.scan_workspace(root, |_| false);
        assert_eq!(s2.tracked_files, 2);
        assert_eq!(s2.parse_count, 2);
        assert_eq!(s2.cache_hits, 2);

        // Modify ONLY alpha (even with identical byte length!) -> only 1 re-parse, beta hits cache.
        fs::write(&alpha, "pub fn alpha_v2() -> u32 { 9 }\n").expect("rewrite alpha");
        let s3 = map.scan_workspace(root, |_| false);
        assert_eq!(s3.tracked_files, 2);
        assert_eq!(s3.parse_count, 3);
        assert_eq!(s3.cache_hits, 3);
        assert!(map
            .get("src/alpha.rs")
            .expect("alpha")
            .symbols
            .iter()
            .any(|s| s.signature.contains("alpha_v2")));

        // update_file_from_text with unchanged text hits cache without re-parsing.
        assert!(!map.update_file_from_text(root, &alpha, "pub fn alpha_v2() -> u32 { 9 }\n"));
        assert_eq!(map.stats().parse_count, 3);
        assert_eq!(map.stats().cache_hits, 4);

        // update_file_from_text with changed text re-parses once.
        assert!(map.update_file_from_text(root, &alpha, "pub fn alpha_v3() -> u32 { 10 }\n"));
        assert_eq!(map.stats().parse_count, 4);

        // Delete beta from disk and re-scan: beta must be evicted!
        fs::remove_file(&beta).expect("remove beta");
        let s4 = map.scan_workspace(root, |_| false);
        assert_eq!(s4.tracked_files, 1);
        assert!(map.get("src/beta.rs").is_none());
        assert!(map.get("src/alpha.rs").is_some());

        // Explicit remove_file removes alpha.
        assert!(map.remove_file(root, &alpha));
        assert!(!map.remove_file(root, &alpha));
        assert_eq!(map.stats().tracked_files, 0);

        // update_file_from_disk re-indexes alpha and hits cache on repeat call.
        assert!(map.update_file_from_disk(root, &alpha));
        assert!(!map.update_file_from_disk(root, &alpha));
        assert!(map.get("src/alpha.rs").is_some());
    }

    #[test]
    fn respects_gitignore_is_excluded_binary_and_strict_byte_and_ram_bounds() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();

        fs::write(root.join(".gitignore"), "ignored_dir/\n*.gen.rs\n").expect("write .gitignore");
        fs::create_dir_all(root.join("src")).expect("mkdir src");
        fs::create_dir_all(root.join("ignored_dir")).expect("mkdir ignored_dir");
        fs::create_dir_all(root.join("target/debug")).expect("mkdir target");

        fs::write(
            root.join("src/a_public.rs"),
            "pub struct AlphaConfig;\npub fn compute_alpha() -> usize { 1 }\n",
        )
        .expect("write a_public.rs");
        fs::write(
            root.join("src/b_unicode.rs"),
            "pub const GREETING: &str = \"你好世界\";\npub fn render_unicode_🦀() -> bool { true }\n",
        )
        .expect("write b_unicode.rs");
        fs::write(
            root.join("src/secret.rs"),
            "pub const API_KEY: &str = \"sk-super-secret\";\n",
        )
        .expect("write secret.rs");
        fs::write(root.join("ignored_dir/skip.rs"), "pub fn ignored_fn() {}\n")
            .expect("write ignored_dir/skip.rs");
        fs::write(root.join("src/auto.gen.rs"), "pub fn generated_fn() {}\n")
            .expect("write auto.gen.rs");
        fs::write(
            root.join("target/debug/out.rs"),
            "pub fn target_artifact() {}\n",
        )
        .expect("write target artifact");
        fs::write(
            root.join("src/binary.rs"),
            b"pub fn fake() {}\0\xff\xfe binary payload",
        )
        .expect("write binary.rs");

        // Oversized file (> 512 KiB) must be skipped.
        let mut huge = String::from("pub fn huge_fn() {}\n");
        huge.push_str(&"// padding line\n".repeat(40_000));
        assert!(huge.len() > MAX_REPO_MAP_FILE_BYTES);
        fs::write(root.join("src/huge.rs"), &huge).expect("write huge.rs");

        let mut excluded_checked = Vec::new();
        let mut map = RepoMap::new(16);
        let stats = map.scan_workspace(root, |path| {
            let blocked = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| name == "secret.rs");
            if blocked {
                excluded_checked.push(path.to_path_buf());
            }
            blocked
        });

        assert_eq!(
            excluded_checked.len(),
            1,
            "secret.rs must be checked & excluded"
        );
        assert_eq!(stats.tracked_files, 2);
        assert!(map.get("src/a_public.rs").is_some());
        assert!(map.get("src/b_unicode.rs").is_some());
        assert!(map.get("src/secret.rs").is_none());
        assert!(map.get("ignored_dir/skip.rs").is_none());
        assert!(map.get("src/auto.gen.rs").is_none());
        assert!(map.get("target/debug/out.rs").is_none());
        assert!(map.get("src/binary.rs").is_none());
        assert!(map.get("src/huge.rs").is_none());

        // Deterministic sorted render_compact & strict <= max_bytes on UTF-8 boundary.
        let full = map.render_compact(DEFAULT_REPO_MAP_MAX_BYTES);
        let idx_a = full.find("src/a_public.rs:").expect("a_public header");
        let idx_b = full.find("src/b_unicode.rs:").expect("b_unicode header");
        assert!(idx_a < idx_b, "render_compact must be path-sorted");
        assert!(!full.contains("API_KEY"));
        assert!(!full.contains("ignored_fn"));

        for budget in [0usize, 1, 5, 17, 45, 70, 95, 128, 256] {
            let bounded = map.render_compact(budget);
            assert!(
                bounded.len() <= budget,
                "render_compact({budget}) exceeded budget: {} bytes",
                bounded.len()
            );
            assert!(std::str::from_utf8(bounded.as_bytes()).is_ok());
        }

        // render_for_files respects requested file subset & strict budget.
        let subset = map.render_for_files(&["src/b_unicode.rs", "src/b_unicode.rs"], 1024);
        assert!(subset.contains("src/b_unicode.rs:"));
        assert!(!subset.contains("src/a_public.rs:"));
        assert_eq!(subset.matches("src/b_unicode.rs:").count(), 1);
        assert!(map.render_for_files(&["src/b_unicode.rs"], 32).len() <= 32);

        // Verify RAM footprint stays tiny and bounded by LRU max_files.
        let mut bounded_map = RepoMap::new(4);
        for i in 0..20 {
            let path = root.join(format!("src/mod_{i:02}.rs"));
            let mut body = format!("pub fn fn_{i}() -> usize {{\n");
            for _ in 0..200 {
                body.push_str("    let noise = \"large body text that must NOT be stored\";\n");
            }
            body.push_str("    0\n}\n");
            bounded_map.update_file_from_text(root, &path, &body);
        }
        let bounded_stats = bounded_map.stats();
        assert_eq!(bounded_stats.tracked_files, 4, "LRU must cap tracked files");
        assert!(
            bounded_stats.estimated_bytes < 4 * 1024,
            "estimated_bytes should stay tiny (got {} bytes)",
            bounded_stats.estimated_bytes
        );
    }

    #[test]
    fn repo_map_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<RepoMap>();
    }

    #[test]
    fn extracts_rust_trait_impls_pub_use_and_trait_associated_items() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let file = root.join("src/lib.rs");

        let rust_source = r#"
use std::collections::HashMap;
pub use crate::core::{Engine, Mode as RunMode};
pub(crate) use self::helpers::run_fast;

pub trait Executor {
    type Output;
    type Error: std::fmt::Display;
    const MAX_RETRIES: usize;
    const DEFAULT_TIMEOUT_MS: u64 = 5000;

    fn execute(&mut self, input: &str) -> Result<Self::Output, Self::Error>;
    fn reset(&mut self) {
        let sentinel = "TRAIT_BODY_NEVER_LEAK";
        let _ = sentinel;
    }
}

pub struct Worker;

impl Worker {
    pub const KIND: &str = "INHERENT_SECRET_VALUE";
    const PRIVATE_CONST: usize = 7;

    pub type Handle = u64;
    type PrivateType = u8;

    pub fn new() -> Self {
        Self
    }

    fn internal_only(&self) -> usize {
        1
    }
}

impl Executor for Worker {
    type Output = Vec<u8>;
    type Error = String;
    const MAX_RETRIES: usize = 3;

    fn execute(&mut self, input: &str) -> Result<Self::Output, Self::Error> {
        let body_secret = "TRAIT_IMPL_BODY_NEVER_LEAK";
        let _ = (input, body_secret);
        Ok(Vec::new())
    }
}

impl std::fmt::Display for Worker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Worker")
    }
}

mod private_sub {
    pub use crate::hidden::SecretExport;

    impl super::Executor for () {
        type Output = ();
        type Error = String;
        const MAX_RETRIES: usize = 1;
        fn execute(&mut self, _input: &str) -> Result<(), String> {
            Ok(())
        }
    }
}
"#;

        let mut map = RepoMap::default();
        assert!(map.update_file_from_text(root, &file, rust_source));
        let summary = map.get("src/lib.rs").expect("summary present");

        // pub use re-exports extracted; private `use` excluded.
        assert!(
            summary.symbols.iter().any(|s| s.kind == SymbolKind::Module
                && s.signature == "pub use crate::core::{Engine, Mode as RunMode}"),
            "expected pub use re-export, got: {:?}",
            summary.symbols
        );
        assert!(summary.symbols.iter().any(|s| s.kind == SymbolKind::Module
            && s.signature == "pub(crate) use self::helpers::run_fast"));

        // Trait associated types and consts extracted (with const default value stripped).
        assert!(
            summary
                .symbols
                .iter()
                .any(|s| s.kind == SymbolKind::TypeAlias
                    && s.signature == "trait Executor: type Output"),
            "expected trait associated type Output, got: {:?}",
            summary.symbols
        );
        assert!(summary
            .symbols
            .iter()
            .any(|s| s.kind == SymbolKind::TypeAlias
                && s.signature == "trait Executor: type Error: std::fmt::Display"));
        assert!(
            summary.symbols.iter().any(|s| s.kind == SymbolKind::Const
                && s.signature == "trait Executor: const MAX_RETRIES: usize"),
            "expected trait associated const MAX_RETRIES, got: {:?}",
            summary.symbols
        );
        assert!(summary.symbols.iter().any(|s| s.kind == SymbolKind::Const
            && s.signature == "trait Executor: const DEFAULT_TIMEOUT_MS: u64"));

        // Inherent impl: public items extracted, private items excluded.
        assert!(summary
            .symbols
            .iter()
            .any(|s| s.kind == SymbolKind::Const
                && s.signature == "impl Worker: pub const KIND: &str"));
        assert!(summary
            .symbols
            .iter()
            .any(|s| s.kind == SymbolKind::TypeAlias
                && s.signature == "impl Worker: pub type Handle = u64"));
        assert!(summary
            .symbols
            .iter()
            .any(|s| s.kind == SymbolKind::Method
                && s.signature == "impl Worker: pub fn new() -> Self"));

        // Trait impl: methods, associated types, and associated consts extracted WITHOUT `pub`!
        assert!(
            summary
                .symbols
                .iter()
                .any(|s| s.kind == SymbolKind::TypeAlias
                    && s.signature == "impl Executor for Worker: type Output = Vec<u8>"),
            "expected trait impl associated type, got: {:?}",
            summary.symbols
        );
        assert!(summary.symbols.iter().any(|s| s.kind == SymbolKind::Const
            && s.signature == "impl Executor for Worker: const MAX_RETRIES: usize"));
        assert!(
            summary.symbols.iter().any(|s| s.kind == SymbolKind::Method
                && s.signature
                    == "impl Executor for Worker: fn execute(&mut self, input: &str) -> Result<Self::Output, Self::Error>"),
            "expected trait impl execute method, got: {:?}",
            summary.symbols
        );
        assert!(
            summary.symbols.iter().any(|s| s.kind == SymbolKind::Method
                && s.signature
                    == "impl std::fmt::Display for Worker: fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result"),
            "expected Display impl fmt method, got: {:?}",
            summary.symbols
        );

        let rendered = map.render_compact(DEFAULT_REPO_MAP_MAX_BYTES);
        for forbidden in [
            "HashMap",
            "5000",
            "TRAIT_BODY_NEVER_LEAK",
            "INHERENT_SECRET_VALUE",
            "PRIVATE_CONST",
            "PrivateType",
            "internal_only",
            "TRAIT_IMPL_BODY_NEVER_LEAK",
            "SecretExport",
            "private_sub",
        ] {
            assert!(
                !rendered.contains(forbidden),
                "leaked forbidden text `{forbidden}`:\n{rendered}"
            );
        }
    }

    #[test]
    fn strips_rust_const_and_static_rhs_values_and_string_braces() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let file = root.join("src/constants.rs");

        let src = r#"
pub const API_KEY: &str = "sk-live-super-secret-value";
pub const TEMPLATE: &str = "hello {world} and {user}";
pub static GLOBAL_TOKEN: &str = "bearer={secret_token}";
pub static mut COUNTER: usize = 987654;
pub const COMPUTED: [u8; 4] = {
    let inner = 42;
    [inner; 4]
};
pub const CONST_GENERIC_TY: [u8; { 1 + 2 }] = [0; 3];
"#;

        let mut map = RepoMap::default();
        assert!(map.update_file_from_text(root, &file, src));
        let summary = map.get("src/constants.rs").expect("constants summary");
        let sigs: Vec<&str> = summary
            .symbols
            .iter()
            .map(|s| s.signature.as_str())
            .collect();

        assert_eq!(
            sigs,
            vec![
                "pub const API_KEY: &str",
                "pub const TEMPLATE: &str",
                "pub static GLOBAL_TOKEN: &str",
                "pub static mut COUNTER: usize",
                "pub const COMPUTED: [u8; 4]",
                "pub const CONST_GENERIC_TY: [u8; { 1 + 2 }]",
            ]
        );

        let rendered = map.render_compact(DEFAULT_REPO_MAP_MAX_BYTES);
        for secret in [
            "sk-live-super-secret-value",
            "hello {world}",
            "secret_token",
            "987654",
            "inner",
            "[0; 3]",
        ] {
            assert!(
                !rendered.contains(secret),
                "const/static RHS value leaked `{secret}`:\n{rendered}"
            );
        }
    }

    #[test]
    fn empty_symbol_files_and_data_files_do_not_evict_source_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        fs::create_dir_all(root.join("src")).expect("mkdir src");

        // Alphabetically earlier non-symbol data files and private-only `.rs` files.
        for i in 0..8 {
            fs::write(
                root.join(format!("a_data_{i}.json")),
                format!("{{\"key\": {i}}}\n"),
            )
            .expect("write json");
            fs::write(
                root.join(format!("a_style_{i}.css")),
                "body { color: red; }\n",
            )
            .expect("write css");
            fs::write(root.join(format!("a_page_{i}.html")), "<h1>hi</h1>\n").expect("write html");
            fs::write(root.join(format!("a_cfg_{i}.yaml")), "key: value\n").expect("write yaml");
            fs::write(
                root.join(format!("src/a_private_{i}.rs")),
                format!("fn hidden_{i}() -> usize {{ {i} }}\n"),
            )
            .expect("write private rs");
        }

        // Alphabetically later symbol-bearing `.rs` files (exact capacity = 4).
        for i in 0..4 {
            fs::write(
                root.join(format!("src/z_public_{i}.rs")),
                format!("pub fn public_api_{i}() -> usize {{ {i} }}\n"),
            )
            .expect("write public rs");
        }

        let mut map = RepoMap::new(4);
        let s1 = map.scan_workspace(root, |_| false);
        assert_eq!(s1.tracked_files, 4, "only symbol-bearing files occupy LRU");
        for i in 0..4 {
            assert!(
                map.get(&format!("src/z_public_{i}.rs")).is_some(),
                "z_public_{i}.rs must not be evicted by empty/data files"
            );
        }
        assert!(map.get("a_data_0.json").is_none());
        assert!(map.get("a_style_0.css").is_none());
        assert!(map.get("a_page_0.html").is_none());
        assert!(map.get("a_cfg_0.yaml").is_none());
        assert!(map.get("src/a_private_0.rs").is_none());

        // Second scan must hit cache for all 4 source files with ZERO re-parses.
        let s2 = map.scan_workspace(root, |_| false);
        assert_eq!(s2.tracked_files, 4);
        assert_eq!(s2.parse_count, s1.parse_count);
        assert_eq!(s2.cache_hits, 4);

        // Single-file updates with JSON or 0-symbol Rust must never evict a source file.
        assert!(!map.update_file_from_text(root, &root.join("extra.json"), "{\"a\": 1}"));
        assert!(map.update_file_from_text(
            root,
            &root.join("src/new_empty.rs"),
            "fn still_private() {}\n"
        ));
        assert!(!map.update_file_from_text(
            root,
            &root.join("src/new_empty.rs"),
            "fn still_private() {}\n"
        ));
        assert_eq!(map.stats().tracked_files, 4);
        assert!(map.get("src/z_public_0.rs").is_some());

        // Editing a tracked file so it loses all public symbols evicts it cleanly.
        assert!(map.update_file_from_text(
            root,
            &root.join("src/z_public_0.rs"),
            "fn now_private() {}\n"
        ));
        assert!(map.get("src/z_public_0.rs").is_none());
        assert_eq!(map.stats().tracked_files, 3);
    }

    #[test]
    fn large_repo_exceeding_max_files_avoids_lru_thrashing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        fs::create_dir_all(root.join("src")).expect("mkdir src");

        // 24 Rust source files + 4 docs, strictly exceeding max_files = 8.
        for i in 0..24usize {
            fs::write(
                root.join(format!("src/mod_{i:02}.rs")),
                format!("pub fn compute_{i:02}(x: u32) -> u32 {{ x + {i} }}\n"),
            )
            .expect("write rust module");
        }
        for i in 0..4usize {
            fs::write(
                root.join(format!("doc_{i}.md")),
                format!("# Document {i}\n"),
            )
            .expect("write doc");
        }

        let mut map = RepoMap::new(8);

        // Scan 1: caches 8 code files (prioritized over docs) and stops once cap is reached.
        let s1 = map.scan_workspace(root, |_| false);
        assert_eq!(s1.tracked_files, 8);
        assert_eq!(
            s1.parse_count, 8,
            "must stop parsing once max_files cap is full"
        );
        assert_eq!(s1.cache_hits, 0);
        for i in 0..8usize {
            assert!(map.get(&format!("src/mod_{i:02}.rs")).is_some());
        }
        assert!(map.get("doc_0.md").is_none());

        // Scan 2 (no changes): ZERO re-parses, 100% cache hits on all 8 cached files!
        let s2 = map.scan_workspace(root, |_| false);
        assert_eq!(s2.tracked_files, 8);
        assert_eq!(s2.parse_count, 8, "zero thrashing on repeated scan");
        assert_eq!(s2.cache_hits, 8);

        // Scan 3: modify 1 cached file + delete 1 cached file -> only 2 parses (modify + backfill).
        fs::write(
            root.join("src/mod_01.rs"),
            "pub fn compute_01_updated(x: u64) -> u64 { x }\n",
        )
        .expect("modify mod_01");
        fs::remove_file(root.join("src/mod_02.rs")).expect("delete mod_02");

        let s3 = map.scan_workspace(root, |_| false);
        assert_eq!(s3.tracked_files, 8);
        assert_eq!(
            s3.parse_count, 10,
            "only modified + replacement file parsed"
        );
        assert_eq!(s3.cache_hits, 14, "6 untouched cached files hit cache");
        assert!(map.get("src/mod_02.rs").is_none());
        assert!(map
            .get("src/mod_01.rs")
            .expect("mod_01 updated")
            .symbols
            .iter()
            .any(|s| s.signature.contains("compute_01_updated")));
        assert!(
            map.get("src/mod_08.rs").is_some(),
            "freed slot backfilled with next source file"
        );

        // Scan 4 (no changes): again zero re-parses and +8 cache hits.
        let s4 = map.scan_workspace(root, |_| false);
        assert_eq!(s4.tracked_files, 8);
        assert_eq!(s4.parse_count, 10);
        assert_eq!(s4.cache_hits, 22);
    }

    #[test]
    fn path_normalization_prevents_duplicate_keys_for_relative_and_canonical_paths() {
        let dir = tempfile::tempdir().expect("tempdir");
        let real_root = dir.path().join("real_ws");
        fs::create_dir_all(real_root.join("src")).expect("mkdir src");
        let file_real = real_root.join("src/lib.rs");
        let content = "pub fn stable_api() -> u32 { 1 }\n";
        fs::write(&file_real, content).expect("write lib.rs");

        let canonical_root = fs::canonicalize(&real_root).expect("canonicalize real_root");
        let canonical_file = canonical_root.join("src/lib.rs");

        let mut map = RepoMap::default();
        let s1 = map.scan_workspace(&real_root, |_| false);
        assert_eq!(s1.tracked_files, 1);
        assert!(map.get("src/lib.rs").is_some());

        // Relative, dot-segment, and canonical absolute paths must all resolve to the same key.
        assert!(!map.update_file_from_text(&real_root, Path::new("src/lib.rs"), content));
        assert!(!map.update_file_from_text(&real_root, Path::new("./src/../src/lib.rs"), content));
        assert!(!map.update_file_from_text(&real_root, &canonical_file, content));
        assert!(!map.update_file_from_disk(&real_root, Path::new("./src/./lib.rs")));
        assert!(!map.update_file_from_disk(&real_root, &canonical_file));
        assert_eq!(
            map.stats().tracked_files,
            1,
            "path variants must never create duplicate cache keys"
        );
        assert_eq!(map.stats().parse_count, 1);

        #[cfg(unix)]
        {
            let link_root = dir.path().join("link_ws");
            std::os::unix::fs::symlink(&real_root, &link_root).expect("create symlink");
            let link_file = link_root.join("src/lib.rs");

            // Updating with symlinked root + canonical file path hits the exact same cache key.
            assert!(!map.update_file_from_text(&link_root, &canonical_file, content));
            assert!(!map.update_file_from_disk(&canonical_root, &link_file));
            assert_eq!(map.stats().tracked_files, 1);
            assert_eq!(map.stats().parse_count, 1);

            // Deleting via symlinked path removes the single canonical entry cleanly.
            assert!(map.remove_file(&canonical_root, &link_file));
            assert_eq!(map.stats().tracked_files, 0);
            assert!(map.get("src/lib.rs").is_none());
        }

        #[cfg(not(unix))]
        {
            assert!(map.remove_file(&real_root, &canonical_file));
            assert_eq!(map.stats().tracked_files, 0);
        }
    }

    #[test]
    fn truncates_max_symbols_per_file_and_max_signature_chars_on_utf8_boundaries() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();

        // 1. File with more than MAX_SYMBOLS_PER_FILE symbols is capped strictly.
        let mut many_syms = String::new();
        for i in 0..(MAX_SYMBOLS_PER_FILE + 25) {
            many_syms.push_str(&format!("pub fn sym_{i:03}() -> usize {{ {i} }}\n"));
        }
        let many_path = root.join("src/many.rs");
        let mut map = RepoMap::default();
        assert!(map.update_file_from_text(root, &many_path, &many_syms));
        let many_summary = map.get("src/many.rs").expect("many summary");
        assert_eq!(many_summary.symbols.len(), MAX_SYMBOLS_PER_FILE);

        // 2. Signature longer than MAX_SIGNATURE_CHARS containing multi-byte UTF-8 CJK + emoji.
        let long_param = "参数_🦀_".repeat(50);
        let unicode_src = format!(
            "pub fn process_unicode_🦀({long_param}: &str, extra_数据: usize) -> Result<String, &'static str> {{ Ok(String::new()) }}\n"
        );
        let unicode_path = root.join("src/unicode_long.rs");
        assert!(map.update_file_from_text(root, &unicode_path, &unicode_src));
        let uni_summary = map.get("src/unicode_long.rs").expect("unicode summary");
        assert_eq!(uni_summary.symbols.len(), 1);
        let sig = &uni_summary.symbols[0].signature;
        assert!(
            sig.chars().count() <= MAX_SIGNATURE_CHARS,
            "signature exceeded MAX_SIGNATURE_CHARS: {} chars",
            sig.chars().count()
        );
        assert!(
            sig.ends_with("..."),
            "truncated signature must end with ellipsis: {sig}"
        );
        assert!(std::str::from_utf8(sig.as_bytes()).is_ok());

        // 3. render_compact byte budget slices cleanly on UTF-8 char boundaries for every byte budget.
        for budget in 0..=200 {
            let rendered = map.render_for_files(&["src/unicode_long.rs"], budget);
            assert!(
                rendered.len() <= budget,
                "render_for_files exceeded budget {budget}: {}",
                rendered.len()
            );
            assert!(std::str::from_utf8(rendered.as_bytes()).is_ok());
        }
    }

    #[test]
    fn hardens_non_rust_extractors_for_comments_exports_python_and_go() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let mut map = RepoMap::default();

        // TypeScript: multiline /* */ comments + export { ... } / export * / export type { ... } / default object.
        let ts_src = r#"
/*
export function commentedOut(): void {}
export class GhostClass {}
*/
export { Alpha, Beta } from './alpha';
export {
    Gamma,
    Delta as D,
} from './gamma';
export * from './utils';
export type { Config, Mode } from './types';
export default {
    a: 1,
    b: 2,
};
export default MainApp;
export const ENDPOINT = "https://example.com/*not_a_comment*/"; // trailing comment
export async function boot(cfg: Config): Promise<void> {
    console.log(cfg);
}
"#;
        assert!(map.update_file_from_text(root, &root.join("src/index.ts"), ts_src));
        let ts_sum = map.get("src/index.ts").expect("ts summary");
        let ts_rendered = map.render_for_files(&["src/index.ts"], DEFAULT_REPO_MAP_MAX_BYTES);
        assert!(!ts_rendered.contains("commentedOut"));
        assert!(!ts_rendered.contains("GhostClass"));
        assert!(!ts_rendered.contains("console.log"));
        assert!(!ts_rendered.contains("trailing comment"));

        assert!(
            ts_sum.symbols.iter().any(|s| s.kind == SymbolKind::Module
                && s.signature == "export { Alpha, Beta } from './alpha'"),
            "export {{ ... }} must be Module and preserve braces: {:?}",
            ts_sum.symbols
        );
        assert!(
            ts_sum.symbols.iter().any(|s| s.kind == SymbolKind::Module
                && s.signature == "export { Gamma, Delta as D, } from './gamma'"),
            "multiline export {{ ... }} must be preserved: {:?}",
            ts_sum.symbols
        );
        assert!(ts_sum
            .symbols
            .iter()
            .any(|s| s.kind == SymbolKind::Module && s.signature == "export * from './utils'"));
        assert!(ts_sum
            .symbols
            .iter()
            .any(|s| s.kind == SymbolKind::TypeAlias
                && s.signature == "export type { Config, Mode } from './types'"));
        assert!(ts_sum
            .symbols
            .iter()
            .any(|s| s.kind == SymbolKind::Module && s.signature == "export default MainApp"));
        assert!(
            !ts_sum
                .symbols
                .iter()
                .any(|s| s.kind == SymbolKind::Function && s.signature.contains('{')),
            "export {{ ... }} must never be misclassified as Function: {:?}",
            ts_sum.symbols
        );
        assert!(ts_sum.symbols.iter().any(|s| s.kind == SymbolKind::Function
            && s.signature == "export async function boot(cfg: Config): Promise<void>"));

        // Python: triple-quoted docstrings, multiline def, inline body stripping, private exclusion.
        let py_src = r#"
"""
def fake_in_docstring(x: int) -> int:
    return x
class FakeDocClass:
    pass
"""

'''single line docstring'''

def _private_helper(secret: str) -> None:
    pass

async def _private_async() -> None:
    pass

class _PrivateState:
    def leaked_method(self) -> None:
        pass

def compute_metrics(
    items: list[str],  # comment with : colon
    limit: int = 10,
) -> dict[str, int]:
    """
    def nested_fake():
        pass
    """
    return {}

def inline_fn(x: int) -> int: return {1: x}

class PublicService(BaseService):
    def _internal(self) -> None:
        pass

    async def handle(
        self,
        payload: bytes,
    ) -> bool:
        return True
"#;
        assert!(map.update_file_from_text(root, &root.join("scripts/service.py"), py_src));
        let py_sum = map.get("scripts/service.py").expect("py summary");
        let py_rendered = map.render_for_files(&["scripts/service.py"], DEFAULT_REPO_MAP_MAX_BYTES);

        for forbidden in [
            "fake_in_docstring",
            "FakeDocClass",
            "_private_helper",
            "_private_async",
            "_PrivateState",
            "leaked_method",
            "nested_fake",
            "_internal",
            "return {1: x}",
        ] {
            assert!(
                !py_rendered.contains(forbidden),
                "Python map leaked `{forbidden}`:\n{py_rendered}"
            );
        }

        assert!(
            py_sum.symbols.iter().any(|s| s.kind == SymbolKind::Function
                && s.signature
                    == "def compute_metrics( items: list[str], limit: int = 10, ) -> dict[str, int]:"),
            "multiline Python def must include full params and return type: {:?}",
            py_sum.symbols
        );
        assert!(
            py_sum.symbols.iter().any(|s| s.kind == SymbolKind::Function
                && s.signature == "def inline_fn(x: int) -> int:"),
            "inline Python def must stop at header colon: {:?}",
            py_sum.symbols
        );
        assert!(py_sum
            .symbols
            .iter()
            .any(|s| s.kind == SymbolKind::Struct
                && s.signature == "class PublicService(BaseService):"));
        assert!(py_sum.symbols.iter().any(|s| s.kind == SymbolKind::Method
            && s.signature == "async def handle( self, payload: bytes, ) -> bool:"));

        // Go: block comments + exported vs unexported funcs/methods/types.
        let go_src = r#"
package server

/*
func CommentedOut() error { return nil }
type GhostType struct {}
*/

type Server struct {
    addr string
}

type internalConfig struct {
    secret string
}

type Handler interface {
    Serve() error
}

type localHandler interface {
    serve() error
}

type UserID string
type rawToken string

func NewServer(addr string) *Server {
    return &Server{addr: addr}
}

func helperInit() {}

func (s *Server) Start(port int) error {
    return nil
}

func (s *Server) parseHeaders(raw string) {}
"#;
        assert!(map.update_file_from_text(root, &root.join("pkg/server.go"), go_src));
        let go_sum = map.get("pkg/server.go").expect("go summary");
        let go_rendered = map.render_for_files(&["pkg/server.go"], DEFAULT_REPO_MAP_MAX_BYTES);

        for forbidden in [
            "CommentedOut",
            "GhostType",
            "internalConfig",
            "localHandler",
            "rawToken",
            "helperInit",
            "parseHeaders",
        ] {
            assert!(
                !go_rendered.contains(forbidden),
                "Go map leaked unexported/commented symbol `{forbidden}`:\n{go_rendered}"
            );
        }

        assert!(go_sum
            .symbols
            .iter()
            .any(|s| s.kind == SymbolKind::Struct && s.signature == "type Server struct"));
        assert!(go_sum
            .symbols
            .iter()
            .any(|s| s.kind == SymbolKind::Trait && s.signature == "type Handler interface"));
        assert!(go_sum
            .symbols
            .iter()
            .any(|s| s.kind == SymbolKind::TypeAlias && s.signature == "type UserID string"));
        assert!(go_sum.symbols.iter().any(|s| s.kind == SymbolKind::Function
            && s.signature == "func NewServer(addr string) *Server"));
        assert!(go_sum.symbols.iter().any(|s| s.kind == SymbolKind::Method
            && s.signature == "func (s *Server) Start(port int) error"));
    }

    #[test]
    fn incremental_single_file_modify_and_delete_preserves_siblings() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        fs::create_dir_all(root.join("src")).expect("mkdir src");

        let one = root.join("src/one.rs");
        let two = root.join("src/two.rs");
        fs::write(&one, "pub fn one_v1() -> i32 { 1 }\n").expect("write one");
        fs::write(&two, "pub fn two_v1() -> i32 { 2 }\n").expect("write two");

        let mut map = RepoMap::default();
        let s1 = map.scan_workspace(root, |_| false);
        assert_eq!(s1.tracked_files, 2);
        assert_eq!(s1.parse_count, 2);

        // Single-file disk modify updates ONLY `one.rs`.
        fs::write(
            &one,
            "pub fn one_v2(flag: bool) -> i32 { if flag { 2 } else { 0 } }\n",
        )
        .expect("modify one");
        assert!(map.update_file_from_disk(root, &one));
        assert!(!map.update_file_from_disk(root, &one));
        assert_eq!(map.stats().parse_count, 3);
        assert!(map
            .get("src/one.rs")
            .expect("one present")
            .symbols
            .iter()
            .any(|s| s.signature == "pub fn one_v2(flag: bool) -> i32"));
        assert!(map
            .get("src/two.rs")
            .expect("two untouched")
            .symbols
            .iter()
            .any(|s| s.signature == "pub fn two_v1() -> i32"));

        // Disk delete + update_file_from_disk evicts `one.rs` without touching `two.rs`.
        fs::remove_file(&one).expect("delete one");
        assert!(!map.update_file_from_disk(root, &one));
        assert!(map.get("src/one.rs").is_none());
        assert!(map.get("src/two.rs").is_some());
        assert_eq!(map.stats().tracked_files, 1);

        // Explicit remove_file evicts `two.rs`.
        assert!(map.remove_file(root, &two));
        assert!(!map.remove_file(root, &two));
        assert_eq!(map.stats().tracked_files, 0);
    }
}
