//! File persistence (`:w`, `:w <file>`, `:wq`, `:x`), dirty-buffer protection (`:q` vs `:q!`),
//! atomic disk writes, CRLF preservation, external reload (`reload_file_if_clean`),
//! and `:set` options (`number`, `nonumber`, `relativenumber`, `wrap`).

use tempfile::TempDir;
use vimrs::core::LineEnding;

use super::helpers::{editor_with, keys, text};

fn ex_path(path: &std::path::Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

#[test]
fn dirty_buffer_blocks_quit_and_bang_overrides() {
    let mut ed = editor_with("initial");
    assert!(!ed.should_quit());

    // Make buffer dirty.
    keys(&mut ed, "A modified<Esc>");
    assert!(ed.active_buffer().is_dirty());
    assert!(ed.status().is_dirty);

    // :q must refuse to quit and report a status error.
    keys(&mut ed, ":q<CR>");
    assert!(!ed.should_quit());
    let status = ed.status();
    assert!(status.is_error_message);
    assert!(status.message.is_some());

    // :q! overrides dirty protection and marks editor ready to quit.
    keys(&mut ed, ":q!<CR>");
    assert!(ed.should_quit());
}

#[test]
fn atomic_save_write_write_as_and_no_leftover_temp_files() {
    let dir = TempDir::new().expect("create tempdir");
    let orig = dir.path().join("notes.txt");
    let copy = dir.path().join("notes_copy.txt");
    std::fs::write(&orig, "first line\nsecond line\n").expect("seed file");

    let mut ed = editor_with("");
    ed.open_file(&orig).expect("open seeded file");
    assert_eq!(text(&ed), "first line\nsecond line");
    assert!(!ed.active_buffer().is_dirty());

    // Edit and save via :w.
    keys(&mut ed, "ciwFIRST<Esc>");
    assert!(ed.active_buffer().is_dirty());
    keys(&mut ed, ":w<CR>");
    assert!(!ed.active_buffer().is_dirty());
    assert!(!ed.status().is_error_message);

    // Verify exact contents on disk (including preserved trailing newline).
    let on_disk = std::fs::read_to_string(&orig).expect("read saved file");
    assert_eq!(on_disk, "FIRST line\nsecond line\n");

    // Save to a second path via :w <file>.
    keys(&mut ed, &format!(":w {}<CR>", ex_path(&copy)));
    assert!(!ed.status().is_error_message);
    let copy_disk = std::fs::read_to_string(&copy).expect("read copy file");
    assert_eq!(copy_disk, "FIRST line\nsecond line\n");

    // Atomic save must not leave behind stray temp sibling files.
    let entries: Vec<_> = std::fs::read_dir(dir.path())
        .expect("read tempdir")
        .map(|e| e.expect("dir entry").file_name())
        .collect();
    assert_eq!(
        entries.len(),
        2,
        "expected exactly 2 files in tempdir, found: {entries:?}"
    );
}

#[test]
fn write_unnamed_buffer_without_path_reports_error() {
    let mut ed = editor_with("scratch");
    keys(&mut ed, "A!<Esc>:w<CR>");
    assert!(ed.status().is_error_message);
    assert!(ed.active_buffer().is_dirty());
    assert!(!ed.should_quit());
}

#[test]
fn wq_and_x_save_and_quit_semantics() {
    let dir = TempDir::new().expect("create tempdir");

    // :wq saves dirty changes and quits.
    let p1 = dir.path().join("wq.txt");
    std::fs::write(&p1, "before\n").expect("write p1");
    let mut ed = editor_with("");
    ed.open_file(&p1).expect("open p1");
    keys(&mut ed, "ciwafter<Esc>:wq<CR>");
    assert!(ed.should_quit());
    assert!(!ed.active_buffer().is_dirty());
    assert_eq!(std::fs::read_to_string(&p1).expect("read p1"), "after\n");

    // :x on a clean buffer quits without error.
    let p2 = dir.path().join("x_clean.txt");
    std::fs::write(&p2, "untouched\n").expect("write p2");
    let mut ed = editor_with("");
    ed.open_file(&p2).expect("open p2");
    keys(&mut ed, ":x<CR>");
    assert!(ed.should_quit());
    assert_eq!(
        std::fs::read_to_string(&p2).expect("read p2"),
        "untouched\n"
    );

    // :x on a dirty buffer writes changes and quits.
    let p3 = dir.path().join("x_dirty.txt");
    std::fs::write(&p3, "old\n").expect("write p3");
    let mut ed = editor_with("");
    ed.open_file(&p3).expect("open p3");
    keys(&mut ed, "ciwnew<Esc>:x<CR>");
    assert!(ed.should_quit());
    assert!(!ed.active_buffer().is_dirty());
    assert_eq!(std::fs::read_to_string(&p3).expect("read p3"), "new\n");
}

#[test]
fn crlf_line_endings_round_trip_and_reload_if_clean() {
    let dir = TempDir::new().expect("create tempdir");
    let path = dir.path().join("windows.txt");
    std::fs::write(&path, b"one\r\ntwo\r\n").expect("write crlf file");

    let mut ed = editor_with("");
    ed.open_file(&path).expect("open crlf file");
    assert_eq!(ed.active_buffer().line_ending(), LineEnding::CrLf);
    assert_eq!(text(&ed), "one\ntwo");

    keys(&mut ed, "ciwONE<Esc>:w<CR>");
    let raw = std::fs::read(&path).expect("read raw bytes");
    assert_eq!(raw, b"ONE\r\ntwo\r\n");

    // External update while buffer is clean reloads contents.
    std::fs::write(&path, b"EXTERNAL\r\ntwo\r\n").expect("external write");
    let reloaded = ed.reload_file_if_clean(&path).expect("reload clean");
    assert!(reloaded);
    assert_eq!(text(&ed), "EXTERNAL\ntwo");

    // External update while buffer is dirty is ignored to protect local edits.
    keys(&mut ed, "A local<Esc>");
    assert!(ed.active_buffer().is_dirty());
    std::fs::write(&path, b"OVERWRITTEN\r\n").expect("second external write");
    let reloaded_dirty = ed.reload_file_if_clean(&path).expect("reload dirty");
    assert!(!reloaded_dirty);
    assert_eq!(text(&ed), "EXTERNAL local\ntwo");
}

#[test]
fn set_options_number_nonumber_relativenumber_and_wrap() {
    let mut ed = editor_with("line 1\nline 2");

    // Default EditorConfig values.
    assert!(ed.config().editor.number);
    assert!(!ed.config().editor.relativenumber);
    assert!(!ed.config().editor.wrap);

    keys(&mut ed, ":set nonumber<CR>");
    assert!(!ed.config().editor.number);

    keys(&mut ed, ":set number<CR>");
    assert!(ed.config().editor.number);

    keys(&mut ed, ":set relativenumber<CR>");
    assert!(ed.config().editor.relativenumber);

    keys(&mut ed, ":set norelativenumber<CR>");
    assert!(!ed.config().editor.relativenumber);

    keys(&mut ed, ":set wrap<CR>");
    assert!(ed.config().editor.wrap);

    keys(&mut ed, ":set nowrap<CR>");
    assert!(!ed.config().editor.wrap);

    // Toggle syntax with `!`.
    keys(&mut ed, ":set wrap!<CR>");
    assert!(ed.config().editor.wrap);
    keys(&mut ed, ":set wrap!<CR>");
    assert!(!ed.config().editor.wrap);
}

#[test]
fn syntax_highlighting_rust_file_visible_range_and_filetype() {
    use vimrs::syntax::HighlightGroup;

    let dir = TempDir::new().expect("create tempdir");
    let rs_path = dir.path().join("sample.rs");
    std::fs::write(
        &rs_path,
        "// greeting\npub fn hello() -> &'static str {\n    \"world\"\n}\n",
    )
    .expect("write rust file");

    let mut ed = editor_with("");
    ed.open_file(&rs_path).expect("open rust file");
    assert_eq!(ed.status().filetype, "rust");

    let win = ed.active_window_id();
    let spans = ed.highlights_for_window(win);
    assert!(!spans.is_empty(), "expected non-empty Rust highlight spans");
    assert!(
        spans.iter().any(|s| s.group == HighlightGroup::Keyword),
        "expected Keyword span in Rust file: {spans:?}"
    );
    assert!(
        spans.iter().any(|s| s.group == HighlightGroup::String),
        "expected String span in Rust file: {spans:?}"
    );
}
