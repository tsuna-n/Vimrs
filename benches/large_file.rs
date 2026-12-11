//! Criterion performance benchmarks targeting large-file responsiveness:
//!
//! 1. Loading and line-indexing a 1,000,000-line (~50 MB) file
//! 2. Random edits + undo/redo in a 1,000,000-line [`vimrs::core::Buffer`]
//! 3. Keypress handling latency (`Editor::handle_key`) on a 100,000-line file (`< 16 ms`)
//! 4. Visible-range tree-sitter highlighting (60 lines) on a 100,000-line Rust buffer

use std::fmt::Write as _;
use std::hint::black_box;
use std::io::Write as _;

use criterion::{criterion_group, criterion_main, Criterion};
use tempfile::NamedTempFile;
use vimrs::core::{Buffer, BufferId, Edit, Position, Range, Transaction};
use vimrs::ex::read_file;
use vimrs::modal::KeyEvent;
use vimrs::syntax::{Highlighter, LanguageId};
use vimrs::Editor;

const ONE_MILLION_LINES: usize = 1_000_000;
const HUNDRED_THOUSAND_LINES: usize = 100_000;

/// Generates `num_lines` lines of ~51 bytes each (~51 MB for 1,000,000 lines).
fn generate_large_text(num_lines: usize) -> String {
    let mut out = String::with_capacity(num_lines * 52);
    for i in 0..num_lines {
        let _ = writeln!(out, "line {i:07}: alpha beta gamma delta epsilon zeta!");
    }
    out
}

/// Generates `num_lines` lines of valid Rust source code (5 lines per function).
fn generate_large_rust(num_lines: usize) -> String {
    let func_count = num_lines / 5;
    let mut out = String::with_capacity(func_count * 160);
    for i in 0..func_count {
        let _ = write!(
            out,
            "/// Computes deterministic hash step {i}.\npub fn compute_{i:05}(input: usize) -> usize {{\n    let acc = input.wrapping_mul(31).wrapping_add({i});\n    acc ^ (input >> 2)\n}}\n"
        );
    }
    out
}

/// Simple deterministic LCG PRNG for reproducible random line indices.
struct Lcg(u64);

impl Lcg {
    const fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_usize(&mut self, bound: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        usize::try_from((self.0 >> 32) % (bound as u64)).unwrap_or(0)
    }
}

fn bench_load_and_index_1m_lines(c: &mut Criterion) {
    let text = generate_large_text(ONE_MILLION_LINES);

    let mut temp_file = NamedTempFile::new().expect("create temp 1M-line file");
    temp_file
        .write_all(text.as_bytes())
        .expect("write temp 1M-line file");
    temp_file.flush().expect("flush temp 1M-line file");
    let temp_path = temp_file.path().to_path_buf();

    let mut group = c.benchmark_group("load_and_index_1m_lines");
    group.sample_size(10);

    group.bench_function("from_text_and_index_1m", |b| {
        b.iter(|| {
            let buf = Buffer::from_text(BufferId(1), black_box(&text));
            let lines = buf.len_lines();
            let mid_line = lines / 2;
            let mid_text = buf.line_text(mid_line);
            let mid_byte = buf.pos_to_byte(Position::new(mid_line, 12));
            let round_trip = buf.byte_to_pos(mid_byte);
            black_box((lines, mid_text, mid_byte, round_trip))
        });
    });

    group.bench_function("read_file_and_index_1m_disk", |b| {
        b.iter(|| {
            let loaded = read_file(black_box(&temp_path)).expect("read 1M-line file");
            let buf = Buffer::from_file_contents(
                BufferId(1),
                temp_path.clone(),
                &loaded.text,
                loaded.encoding,
                loaded.line_ending,
                loaded.trailing_newline,
            );
            let lines = buf.len_lines();
            let last = buf.line_text(lines - 1);
            black_box((lines, last))
        });
    });

    group.finish();
}

fn bench_random_edits_undo_redo_1m_lines(c: &mut Criterion) {
    let text = generate_large_text(ONE_MILLION_LINES);
    let mut buf = Buffer::from_text(BufferId(1), &text);
    let total_lines = buf.len_lines();
    let mut rng = Lcg::new(0x5EED_CAFE_BABE_1234);

    let mut group = c.benchmark_group("buffer_1m_lines_edits");

    group.bench_function("single_random_edit_undo_redo", |b| {
        b.iter(|| {
            let line = rng.next_usize(total_lines.saturating_sub(2));
            let pos = Position::new(line, 5);
            let end = Position::new(line, 10);
            let tx = Transaction::single(Edit::replace(Range::new(pos, end), "PATCH"), pos, end);
            let applied = buf.apply(black_box(tx)).expect("apply edit");
            let undone = buf.undo();
            let redone = buf.redo();
            let clean = buf.undo();
            black_box((applied, undone, redone, clean))
        });
    });

    group.bench_function("batch_10_random_edits_undo_redo", |b| {
        b.iter(|| {
            for _ in 0..10 {
                let line = rng.next_usize(total_lines.saturating_sub(2));
                let pos = Position::new(line, 0);
                let tx =
                    Transaction::single(Edit::insert(pos, "/*edit*/"), pos, Position::new(line, 8));
                let _ = buf.apply(tx).expect("apply batch edit");
            }
            for _ in 0..10 {
                black_box(buf.undo());
            }
            for _ in 0..10 {
                black_box(buf.redo());
            }
            for _ in 0..10 {
                black_box(buf.undo());
            }
        });
    });

    group.finish();
}

fn bench_editor_keypress_latency_100k_lines(c: &mut Criterion) {
    let text = generate_large_text(HUNDRED_THOUSAND_LINES);
    let mut editor = Editor::with_text(&text);
    let win = editor.active_window_id();
    editor.set_window_viewport(win, 60, 120);
    editor
        .handle_keys(":50000<CR>")
        .expect("jump to middle of 100k-line buffer");

    let mut group = c.benchmark_group("editor_100k_keypress_latency");

    let mut down = true;
    group.bench_function("handle_key_vertical_motion", |b| {
        b.iter(|| {
            let ev = if down {
                KeyEvent::char('j')
            } else {
                KeyEvent::char('k')
            };
            down = !down;
            editor.handle_key(black_box(ev)).expect("handle motion key");
            black_box(editor.active_window().cursor.pos)
        });
    });

    let mut delete_next = true;
    group.bench_function("handle_key_edit_and_undo", |b| {
        b.iter(|| {
            let ev = if delete_next {
                KeyEvent::char('x')
            } else {
                KeyEvent::char('u')
            };
            delete_next = !delete_next;
            editor.handle_key(black_box(ev)).expect("handle edit key");
            black_box(editor.active_buffer().version())
        });
    });

    group.finish();
}

fn bench_visible_range_highlight_100k_rust(c: &mut Criterion) {
    let rust_source = generate_large_rust(HUNDRED_THOUSAND_LINES);
    let buf = Buffer::from_text(BufferId(1), &rust_source);
    let mut highlighter =
        Highlighter::new(LanguageId::Rust).expect("initialize Rust tree-sitter highlighter");

    // Warm up the initial full syntax tree parse before timing steady-state visible queries.
    let _ = highlighter.highlight_range(&buf, Range::lines(0, 60));

    let mut group = c.benchmark_group("syntax_highlight_100k_rust");

    group.bench_function("visible_60_lines_middle", |b| {
        let visible = Range::lines(50_000, 50_060);
        b.iter(|| {
            let spans = highlighter.highlight_range(black_box(&buf), black_box(visible));
            black_box(spans)
        });
    });

    let mut top = 10_000usize;
    group.bench_function("visible_60_lines_scroll", |b| {
        b.iter(|| {
            let visible = Range::lines(top, top + 60);
            top = if top + 61 < HUNDRED_THOUSAND_LINES {
                top + 1
            } else {
                10_000
            };
            let spans = highlighter.highlight_range(black_box(&buf), black_box(visible));
            black_box(spans)
        });
    });

    group.finish();
}

criterion_group!(
    benches,
    bench_load_and_index_1m_lines,
    bench_random_edits_undo_redo_1m_lines,
    bench_editor_keypress_latency_100k_lines,
    bench_visible_range_highlight_100k_rust
);
criterion_main!(benches);
