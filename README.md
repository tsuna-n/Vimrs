# Vimrs

**Vimrs** is a terminal and native desktop code editor written in Rust with Neovim-style modal editing, a custom monospace grid renderer built directly on `eframe`/`egui::Painter` (zero `egui::TextEdit`), visible-range tree-sitter syntax highlighting, and full Unicode extended grapheme cluster support (including Thai combining vowels/tone marks and multi-codepoint emoji).

The entire editor engine (`vimrs`, `vimrs-core`, `vimrs-modal`, `vimrs-ex`, `vimrs-syntax`, `vimrs-config`) has **zero dependency on `egui` or `eframe`**, allowing deterministic headless integration testing and microsecond-level editing performance even on million-line files.

---

## Terminal IDE

Run from the project root. No display server or desktop libraries are required for the standalone build.

```bash
cargo run -p vimrs-tui -- .
cargo run -p vimrs-tui -- src/lib.rs src/editor.rs
cargo run -p ui -- --tui .
cargo install --locked --path crates/tui
vimrs-tui .
```

The desktop binary still opens the GUI by default. Pass `--tui` first to use the same terminal interface. A single directory opens a file picker rooted there. With file arguments, the launch directory sets the search and project configuration root.

| Keys | Action |
| --- | --- |
| F1 / F2 / F3 | Help, switch buffers, open Ex prompt |
| Ctrl-P / Ctrl-G | Find paths, search text on disk and jump to a line |
| Up / Down, Enter, Esc | Select, accept, cancel |
| Ctrl-N | Request completion after typing a prefix in Insert mode |
| Ctrl-S / Ctrl-Q | Save or ask for a filename, close window with dirty-buffer protection |
| F5 / F6 / F7 | Run, check or build, test |
| F8 | Open the system shell in the project directory. Type `exit` to return |
| `:sp`, `:vsp`, Ctrl-W w | Split horizontally, split vertically, cycle panes |

Use `i` to insert text, Esc for Normal mode, `/pattern` to search, and `:wq` to save and exit. Bracketed paste inserts literal text. The terminal uses the editor's in-memory clipboard.

Save first. Review the displayed command and press Enter only for trusted projects, or Esc to cancel. Commands run in the foreground with terminal input and output. Use Enter after the result to return. F5 and F6 support Cargo, standalone Rust and C/C++, Python, JavaScript, Bash and Go. F7 uses Cargo tests, Python unittest discovery or Go tests. For npm projects, package scripts start/check/test are used when no file-specific action applies. Runtimes and compilers must be on PATH. Use F8 for other build systems. Desktop extension and AI panels are GUI-only. The terminal does not watch external file changes. Reload clean files with `:e!` before editing after an external change.

## Architecture Highlights

See [ARCHITECTURE.md](ARCHITECTURE.md) for full data-flow diagrams, crate dependency DAG, and invariants.

- **`vimrs-core`** — `ropey::Rope` text buffer, grapheme-cluster coordinate model (`unicode-segmentation` + `unicode-width`), atomic non-overlapping `Transaction`s, branching undo/redo tree with automatic dirty-flag restoration, and local marks (`'a'..='z'`).
- **`vimrs-modal`** — Full Neovim grammar parser (`[count]["register][operator][count][motion|text-object]`), all editing modes (`Normal`, `Insert`, `Visual` Char/Line/Block, `CommandLine`, `Replace`, `OperatorPending`), Neovim register bank (unnamed `""`, yank `"0`, named `"a`-`"z` + append `"A`-`"Z`, black-hole `"_`, system clipboard `"+`), Insert/Replace undo coalescing, and dot-repeat (`.`).
- **`vimrs-ex`** — Ex command parser/executor, incremental regex search engine (`/`, `?`, `n`, `N`, `*`, `#`, `:noh`), atomic `:s` / `:%s` substitution, command/search history, and atomic file writes (temp sibling + `sync_all` + rename) with UTF-8, UTF-8 BOM, UTF-16 LE/BE, Latin-1, and CRLF/LF round-tripping.
- **`vimrs-syntax`** — Incremental `tree-sitter` highlighting strictly scoped to visible lines (`QueryCursor::set_byte_range` + zero-copy rope chunk streaming) for Rust, Markdown (block + inline), TOML, and JSON.
- **`vimrs-config`** — TOML configuration loader (`~/.config/vimrs/config.toml`) and built-in `classic-dark` theme with partial override merging.
- **`vimrs` (root crate)** — Headless `Editor` facade and binary-tree `SplitLayout` viewport manager, drivable without a display server via `Editor::handle_key` / `Editor::handle_keys`.
- **`ui` (`crates/ui`)** — Native `eframe`/`egui` binary (`vimrs`) using custom `egui::Painter` grid rendering, HiDPI pixel snapping, IME/dead-key/AltGr input normalization, `arboard` clipboard, and `notify` external file watcher.

Safety guarantees across the workspace: `#![forbid(unsafe_code)]`, `#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]`, and `#![warn(missing_docs)]`.

---

## Prerequisites & Build / Run Commands

### Prerequisites

- **Rust stable toolchain** (1.80+ recommended; includes `rustfmt` and `clippy`)
- **Linux GUI & clipboard libraries** (Debian/Ubuntu):
  ```bash
  sudo apt-get update
  sudo apt-get install -y --no-install-recommends \
    pkg-config \
    libxkbcommon-dev \
    libwayland-dev \
    libxcb-shape0-dev \
    libxcb-xfixes0-dev \
    libgl1-mesa-dev \
    libfontconfig1-dev
  ```
- **macOS / Windows**: standard system SDKs (Xcode Command Line Tools / MSVC) with no extra manual dependencies.

### Commands

```bash
# Run the native GUI editor on one or more files
cargo run -p ui -- somefile.rs

# Run in release mode for maximum responsiveness on huge files
cargo run --release -p ui -- somefile.rs

# Build only the GUI binary
cargo build --release -p ui --bin vimrs

# Run the entire workspace test suite (198 tests: unit, 37 headless integration, 5 proptest, smoke)
cargo test --workspace

# Run formatting and strict clippy lints
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings

# Run large-file Criterion benchmarks (1M-line load/edit & 100k-line keypress/highlight)
cargo bench --bench large_file
```

> **Tip (Automated GUI scripting / screenshots):** Setting the optional environment variable `VIMRS_STARTUP_KEYS` feeds a Neovim key sequence (e.g. `VIMRS_STARTUP_KEYS=":vsp<CR>ggVj"`) immediately after opening CLI files on startup. Normal launches ignore it when unset.

---

## Configuration

Vimrs reads `~/.config/vimrs/config.toml` (Linux/macOS, honoring `$XDG_CONFIG_HOME`) or `%APPDATA%\vimrs\config.toml` (Windows). Missing or partial files fall back cleanly to built-in defaults.

```toml
[editor]
number = true
relativenumber = false
wrap = false
tabstop = 4
expandtab = true
scrolloff = 3
font_family = "JetBrains Mono"
font_size = 14.0
theme = "classic-dark"
# Symbol/keyword/snippet completion popup while typing (`:set autocomplete`).
autocomplete = true

[theme.ui]
background = "#1E1E2E"
foreground = "#CDD6F4"
current_line_bg = "#2A2B3C"
cursor_bg = "#F5E0DC"
cursor_fg = "#1E1E2E"
selection_bg = "#45475A"
search_match_bg = "#F9E2AF"
search_match_fg = "#1E1E2E"

[theme.syntax]
comment = "#6C7086"
keyword = "#CBA6F7"
function = "#89B4FA"
type_name = "#F9E2AF"
string = "#A6E3A1"
number = "#FAB387"
```

---

## Neovim-Style Keybinding Cheat Sheet

### Modes & Cursor Shapes

| Mode | Entry | Exit | Cursor |
| --- | --- | --- | --- |
| **Normal** | default | — | Block |
| **Insert** | `i`, `a`, `I`, `A`, `o`, `O`, `s`, `S`, `c...` | `<Esc>`, `<C-[>` | Bar |
| **Visual Char** | `v` | `<Esc>`, `v` | Block |
| **Visual Line** | `V` | `<Esc>`, `V` | Block |
| **Visual Block** | `<C-v>` | `<Esc>`, `<C-v>` | Block |
| **Replace** | `R` | `<Esc>`, `<C-[>` | Underline |
| **Operator Pending** | `d`, `c`, `y`, `>`, `<`, `gU`, `gu`, `g~` | `<Esc>`, motion/text-obj | Underline |
| **Command / Search** | `:`, `/`, `?` | `<CR>`, `<Esc>`, `<BS>` on empty | Bar |

### Motions (composable with counts & operators)

| Keys | Action |
| --- | --- |
| `h`, `j`, `k`, `l` | Move left / down / up / right (grapheme-aware, sticky visual column on `j`/`k`) |
| `w`, `b`, `e` / `W`, `B`, `E` | Word / WORD forward, backward, end |
| `0`, `^`, `$` | Start of line, first non-blank, end of line (sticky EOL) |
| `gg`, `G`, `{n}G`, `{n}gg` | First line, last line, 1-based line `n` |
| `f{c}`, `F{c}`, `t{c}`, `T{c}`, `;`, `,` | Find/till char forward/backward on line; repeat same/opposite direction |
| `%` | Jump to matching `()`, `[]`, `{}` |
| `{`, `}` | Previous / next paragraph boundary |
| `H`, `M`, `L` | Top / middle / bottom of current viewport |

### Operators, Edits, Text Objects & Repeat

| Keys | Action |
| --- | --- |
| `d`, `c`, `y` (+ motion/text-obj) | Delete, change (enters Insert), yank |
| `dd`, `cc`, `yy`, `D`, `C`, `Y` | Linewise / to-end-of-line shorthands |
| `>`, `<`, `>>`, `<<` | Indent / dedent lines |
| `gU`, `gu`, `g~`, `~` | Uppercase, lowercase, toggle case |
| `x`, `X`, `r{c}`, `J` | Delete under/before cursor, replace char(s), join lines |
| `p`, `P` | Put after / before cursor (charwise, linewise, or blockwise) |
| `u`, `<C-r>`, `.` | Undo, redo, dot-repeat last change (with optional count override) |
| `o` (in Visual) | Swap selection anchor and active cursor end |
| `iw`/`aw`, `iW`/`aW`, `ip`/`ap` | Inner / around word, WORD, paragraph |
| `i"`/`a"`, `i'`/`a'`, `` i` ``/`` a` `` | Inner / around quoted strings |
| `i(`/`a(`/`ib`/`ab`, `i{`/`a{`/`iB`/`aB`, `i[`/`a[` | Inner / around parentheses, braces, brackets |

### Registers & Marks

| Keys | Action |
| --- | --- |
| `""`, `"0` | Default unnamed register / dedicated yank register |
| `"a`–`"z`, `"A`–`"Z` | Named registers (overwrite / append) |
| `"_` | Black-hole register (discard without clobbering unnamed) |
| `"+` | OS system clipboard (`"+y`, `"+p`) |
| `m{a-z}`, `` `{a-z} ``, `'{a-z}` | Set local mark, jump exact position, jump linewise (marks track edits) |

### Completion (IntelliSense-style)

| Action | Keys |
| --- | --- |
| Show symbol/keyword/snippet popup while typing | Automatic in Insert mode (`:set autocomplete` / `:set noac`) |
| Move selection | `<Up>` / `<Down>` |
| Accept completion | `<Tab>` / `<Enter>` (functions insert `name()` with the cursor inside the parens) |
| Dismiss popup | `<Esc>` |

Suggestions are computed locally from the active buffer — variables, functions/methods, types,
modules, language keywords, and snippets — so they appear instantly without an LSP server.
After `.` or `::` all known members are listed. HTML/CSS/Tailwind contexts reuse the Web engine
when `:set autotag` is enabled.

### Search, Scrolling & Window Splits

| Keys | Action |
| --- | --- |
| `/{pat}`, `?{pat}` | Incremental regex search forward / backward (`<Esc>` restores cursor) |
| `n`, `N` | Repeat last search forward / reverse (wraps around buffer) |
| `*`, `#` | Search whole word under cursor forward / backward |
| `<C-d>`, `<C-u>`, `<C-f>`, `<C-b>` | Half-page / full-page scroll down and up |
| `zz`, `zt`, `zb` | Center / top / bottom align cursor line in viewport |
| `<C-w>s`, `<C-w>v`, `<C-w>q` | Horizontal split, vertical split, close active split |
| `<C-w>h/j/k/l`, `<C-w>w` | Directional split focus navigation and wrap-around cycling |

### Ex Commands (`:`)

| Command | Action |
| --- | --- |
| `:w`, `:w <file>`, `:w!` | Atomic save (preserves encoding, CRLF/LF, and trailing newline) |
| `:q`, `:q!`, `:wq`, `:wq <file>`, `:x` | Quit (with dirty-buffer protection unless `!`), write-and-quit, save-if-dirty-and-quit |
| `:e <file>`, `:e! <file>` | Open/switch to file (with dirty guard unless `!`) |
| `:{n}` | Jump to 1-based line number `n` |
| `:[range]s/pat/rep/[g][i]` | Atomic regex substitution (`:s`, `:a,bs`, `:%s`; single `u` undoes all changes) |
| `:set [no]number\|relativenumber\|wrap\|autocomplete[!]` | Enable, disable, or toggle gutter line numbers, soft wrap, and the completion popup |
| `:sp [file]`, `:vsp [file]` | Open horizontal or vertical split (optionally opening `file`) |
| `:bn`, `:bp`, `:ls` | Cycle next/previous open buffer, list open buffers |
| `:noh` / `:nohlsearch` | Clear search highlight while preserving pattern for `n`/`N` |

---

## Benchmarks

Measured via `cargo bench --bench large_file -- --warm-up-time 1 --measurement-time 2 --sample-size 10` on Linux (release build). Every interactive operation is orders of magnitude below the 16 ms (60 fps) frame budget:

| Benchmark | Workload | Median Latency |
| --- | --- | --- |
| `load_and_index_1m_lines/from_text_and_index_1m` | Build `ropey` buffer & line index for 1,000,000 lines (~55 MB) | **30.84 ms** |
| `load_and_index_1m_lines/read_file_and_index_1m_disk` | Read 1,000,000-line file from disk, detect encoding/EOL & index | **70.08 ms** |
| `buffer_1m_lines_edits/single_random_edit_undo_redo` | Random middle edit + undo + redo on 1,000,000 lines | **5.38 µs** |
| `buffer_1m_lines_edits/batch_10_random_edits_undo_redo` | Atomic 10-edit transaction + undo + redo on 1,000,000 lines | **48.49 µs** |
| `editor_100k_keypress_latency/handle_key_vertical_motion` | Full `Editor::handle_key` `j`/`k` motion on 100,000 lines | **852.7 ns** |
| `editor_100k_keypress_latency/handle_key_edit_and_undo` | Full `Editor::handle_key` edit + undo on 100,000 lines | **2.40 µs** |
| `syntax_highlight_100k_rust/visible_60_lines_middle` | Visible 60-line tree-sitter Rust query on 100,000-line file | **514.1 µs** |
| `syntax_highlight_100k_rust/visible_60_lines_scroll` | Visible 60-line tree-sitter query across scrolling on 100,000 lines | **464.8 µs** |

---

## Known Limitations & Neovim Compatibility Gaps

Vimrs is a focused MVP implementing core modal editing, file safety, splits, search/substitute, and visible-range syntax highlighting. The following areas are intentionally out of scope or differ subtly from full Neovim:

- **Out of scope for MVP**: Embedded Lua runtime / Vimscript, plugin ecosystem, LSP client / diagnostics UI (extension traits `EditorHook` and `LspHook` exist in `src/hooks.rs` for future integration), built-in terminal emulator, macros (`q`/`@`), jumplist (`<C-o>`/`<C-i>`), code folding, and split-border drag resizing.
- **Regex dialect**: Search (`/`, `?`) and substitution (`:s`, `:%s`) use Rust's `regex` crate syntax rather than Vim's `\v`/`\m` magic regex dialect (capture backreferences use `$1` / `${1}` rather than `\1`).
- **Syntax grammars**: Built-in tree-sitter grammars currently cover Rust, Markdown (block + inline), TOML, and JSON; all other extensions fall back to plain text.
- **Marks & registers**: Local lowercase marks (`'a'..='z'`) are supported per buffer; global uppercase file marks (`'A'..='Z'`), numbered delete-history registers (`"1`–`"9`), and expression/search registers (`"=`, `"/`) are not implemented.
- **Ex commands**: Supports the core set listed above; visual-range Ex prefixes (`:'<,'>s/...`), `:bd`, `:tab*`, and `:set tabstop=N` / `:set expandtab` runtime Ex setters are not yet wired (configure `tabstop`, `expandtab`, `scrolloff`, and fonts via `config.toml`).
- **Font shaping**: System monospace + Thai/Unicode fallback fonts are auto-discovered from standard OS font directories; complex ligatures and bidirectional (RTL) script reordering are not performed on the fixed-width cell grid.
