# Vimrs Architecture

Vimrs is a native desktop GUI text editor written in Rust with Neovim-style modal editing,
a headless core completely decoupled from the GUI toolkit, and a custom monospace grid
renderer built on `eframe`/`egui` (never `egui::TextEdit`).

---

## 1. End-to-End Data Flow

```mermaid
flowchart LR
    OS["OS Window / IME / Keyboard"] --> UIIn["ui::input (egui::Event -> KeyEvent)"]
    UIIn --> Editor["vimrs::Editor::handle_key(KeyEvent)"]
    Editor --> Modal["vimrs_modal::ModalEngine (Mode + Grammar Parser -> Action)"]
    Modal -->|"Buffer Edit / Motion / Register"| Core["vimrs_core::Buffer (ropey + Transaction + UndoTree + Marks)"]
    Modal -->|"Ex / Search Prompt"| Ex["vimrs_ex (parse, SearchEngine, substitute, file_io)"]
    Ex -->|"Atomic Transaction / File I/O"| Core
    Core -->|"Version / TreeEdit"| Syntax["vimrs_syntax::Highlighter (tree-sitter visible range)"]
    Config["vimrs_config (TOML Config + Theme)"] --> Editor
    Editor -->|"StatusInfo, Windows, Spans, SearchMatches"| UIRender["ui::grid / statusline / cmdline (Custom egui::Painter)"]
    UIRender --> Screen["60fps Monospace Grid Frame"]
```

Step-by-step per keypress:

1. **Input capture (`crates/ui/src/input.rs`)**: `eframe`/`egui` delivers raw key and IME
   events (`Event::Key`, `Event::Text`, `Event::Ime(ImeEvent::Commit)`). `ui::input` normalizes
   them into platform-agnostic `vimrs_modal::KeyEvent`s without losing dead keys or composed
   Unicode (Thai, CJK, emoji).
2. **Modal parsing (`crates/modal`)**: `Editor::handle_key` feeds each `KeyEvent` to
   `ModalEngine::feed_key`. The state machine parses the Neovim grammar
   `[count]["register][operator][count][motion|text-object]` according to the active `Mode`
   (`Normal`, `Insert`, `Visual(Char|Line|Block)`, `CommandLine(Ex|SearchForward|SearchBackward)`,
   `Replace`, `OperatorPending`) and emits semantic `Action` values.
3. **Action execution (`crates/modal` + `src/editor.rs` + `crates/core`)**:
   - Text-editing and cursor actions execute via `ModalEngine::execute_action`, which resolves
     motions/text objects against `vimrs_core::Buffer` and mutates text exclusively through
     atomic `vimrs_core::Transaction`s (updating the branching undo/redo tree, local marks,
     registers, and dot-repeat log).
   - Viewport scroll (`Ctrl-d/u/f/b`, `zz/zt/zb`), window splits/focus (`Ctrl-w h/j/k/l/w/q`),
     system clipboard synchronization (`"+`), and command-line/search events return as
     `ModalOutcome`s handled by `vimrs::Editor`.
4. **Ex commands, search, and file I/O (`crates/ex`)**:
   - Submitting `:` parses via `vimrs_ex::parse` into `ExCommand` (`:w`, `:q`, `:q!`, `:wq`,
     `:x`, `:e`, `:{n}`, `:s`, `:%s`, `:set`, `:sp`, `:vsp`, `:bn`, `:bp`, `:ls`, `:noh`).
   - Submitting `/` or `?` updates `SearchEngine`, which matches only visible lines for
     rendering and supports wrap-around `n`/`N` and word search `*`/`#`.
   - `:s` / `:%s` builds a single atomic `Transaction` so one `u` undoes the entire substitution.
   - Saves go through `file_io::write_file_atomic` (temp sibling file + `sync_all` + atomic
     rename) with dirty-buffer guards on `:q` / `:e`.
5. **Visible-range highlighting (`crates/syntax`)**: On render, `Editor::highlights_for_window`
   queries `Highlighter::highlight_range` strictly for `[scroll_line, scroll_line + viewport_lines)`
   using incremental tree-sitter trees, ensuring large (>50 MB) files never stall the UI.
6. **Custom grid rendering (`crates/ui`)**: `VimrsApp::update` queries `Editor::split_layout()`,
   `Editor::windows()`, `Editor::status()`, `Editor::cmdline()`, `Editor::visual_selection()`,
   `Editor::highlights_for_window()`, and `Editor::search_matches_for_window()`, then paints
   only visible rows onto the canvas via `egui::Painter` with mode-specific cursor geometry
   (`Block`, `Bar`, `Underline`).

---

## 2. Workspace Crate Boundaries & Dependency DAG

```mermaid
graph TD
    UI["ui (eframe/egui, arboard, notify, anyhow)"] --> VIMRS["vimrs (root Editor facade)"]
    VIMRS --> CORE["vimrs-core (ropey, unicode-segmentation, unicode-width)"]
    VIMRS --> MODAL["vimrs-modal"]
    VIMRS --> EX["vimrs-ex (regex)"]
    VIMRS --> SYNTAX["vimrs-syntax (tree-sitter, tree-sitter-highlight)"]
    VIMRS --> CONFIG["vimrs-config (serde, toml)"]
    MODAL --> CORE
    EX --> CORE
    SYNTAX --> CORE
    TESTS["tests/ + benches/ (headless integration, proptest, criterion)"] --> VIMRS
```

### Strict Dependency Rules

- `vimrs-core`, `vimrs-modal`, `vimrs-ex`, `vimrs-syntax`, `vimrs-config`, and the root
  `vimrs` crate have **ZERO dependency on `egui` or `eframe`**.
- The entire editor is drivable headlessly via `Editor::handle_key(KeyEvent)` and
  `Editor::handle_keys(&str)` without creating a window or requiring a display server.
- System clipboard (`arboard`) and filesystem watching (`notify`) live in `crates/ui` behind
  clean abstractions (`vimrs::Clipboard` trait and `Editor::reload_file_if_clean`), allowing
  deterministic in-memory testing in headless CI environments.

---

## 3. Core Data Model & Invariants

### 3.1 Buffer & Newline Semantics (`vimrs-core`)

- Every `Buffer` owns a `ropey::Rope` and always contains at least 1 logical line
  (`len_lines() >= 1`).
- Internal line separators in the rope are normalized to `\n`. Original `LineEnding`
  (`Lf` or `CrLf`), `TextEncoding` (`Utf8`, `Utf8Bom`, `Utf16Le`, `Utf16Be`, `Latin1`), and
  `trailing_newline: bool` are stored as buffer metadata so saving round-trips faithfully.
- `Buffer::from_text` preserves the exact provided string byte-for-byte (ideal for property
  testing against a naive `String` model).
- `vimrs_ex::file_io::read_file` strips a single trailing EOF newline when loading a file
  and sets `trailing_newline = true`, avoiding phantom empty trailing lines when jumping to
  `G` while faithfully restoring the EOF newline on `:w`.

### 3.2 Unicode & Grapheme Cluster Model

- `Position { line: usize, col_grapheme: usize }` indexes **Unicode extended grapheme
  clusters** (via `unicode-segmentation`), never raw UTF-8 bytes or `char` codepoints.
- Display widths (for `j`/`k` sticky column, tab expansion, horizontal scrolling, and grid
  painting) use `unicode-width` over each grapheme cluster so:
  - Thai combining vowels and tone marks (e.g. `ก้`, `ผู้`, `น้ำ`, `ที่`) move, highlight,
    delete, and render as single grapheme units with width equal to their base consonant.
  - Multi-codepoint emoji (ZWJ sequences, skin-tone modifiers, regional flags, variation
    selectors) move and delete as single grapheme units with cell width 2.

### 3.3 Transactions, Undo/Redo Tree, and Marks

- All buffer mutations happen through `Buffer::apply(Transaction)` containing non-overlapping
  `Edit { range, replacement }` entries sorted/applied in reverse order so earlier coordinates
  remain valid.
- Each `Transaction` captures `cursor_before`, `cursor_after`, and its exact inverse
  `Transaction` in a branching undo tree (`Vec<UndoNode>`). `Buffer::is_dirty()` compares
  `current_undo_node != saved_undo_node`, so undoing back to the saved state automatically
  clears the dirty flag just like Neovim.
- Local marks (`'a'..='z'`) are adjusted automatically on every applied edit.

### 3.4 Performance Targets (>50 MB / 1M-line files, <16 ms latency)

- `ropey::Rope` provides $O(\log N)$ line/byte/char indexing and edits.
- `ui::grid::paint_window` iterates strictly over `[scroll_line .. scroll_line + viewport_lines)`.
- `vimrs_syntax::Highlighter` maintains an incremental `tree_sitter::Tree` and scopes query
  captures strictly to the visible byte range.
- `vimrs_ex::SearchEngine::matches_in_lines` scans only visible lines per frame.

### 3.5 Future Extension Hooks (`src/hooks.rs`)

- Out of scope for MVP implementation, but designed upfront:
  - `EditorHook`: subscribes to `EditorEvent` (`BufferOpened`, `BufferChanged`, `BufferSaved`,
    `ModeChanged`, `CursorMoved`) for future Lua/plugin automation.
  - `LspHook` + `LspDiagnostic`: read-only diagnostic feed per `BufferId` ready for future
    gutter/underline rendering.

---

## 4. Quality & Safety Rules

- `#![forbid(unsafe_code)]` across the entire workspace.
- `#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]` in all crates so
  no library production code can panic via `unwrap()`/`expect()`.
- `#![warn(missing_docs)]` combined with `cargo clippy --all-targets -- -D warnings` guarantees
  every public type, field, variant, and function is documented.
- Atomic file writes and dirty-buffer protection ensure user data is never silently lost.
