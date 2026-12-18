# Vimrs terminal IDE

Keep the desktop default. Add standalone vimrs-tui and vimrs --tui using one library, no display dependency in standalone builds. One optional directory sets cwd. Use existing Editor for modal input, file safety, highlighting, completion, splits and configuration.

- Lead owns manifests, lock, desktop entry, docs, crates/tui/src/{lib,main,tasks}.rs. Event loop owns Editor. F1 help, F2 buffers, Ctrl-P files, Ctrl-G literal project search, Ctrl-N completion, Ctrl-S save, F5 run, F6 check, F7 test, F8 shell. Explicit commands temporarily restore terminal for interactive I/O.
- Frontend owns ONLY crates/tui/src/render.rs and render/ tests. ratatui 0.29. pub(crate) fn draw(frame: &mut ratatui::Frame<'_>, editor: &mut vimrs::Editor, overlay: Option<&crate::Overlay>). Overlay fields title: String, query: String, rows: Vec<String>, selected: usize. Render splits, selection/search, syntax, line numbers, status/messages/command, cursor, scrollable picker/help/completion. Sanitize control chars.
- Backend owns ONLY crates/tui/src/project.rs and project/ tests. pub(crate) fn search(root: &std::path::Path, query: &str, content: bool, cancelled: &std::sync::atomic::AtomicBool) -> Vec<Hit>. Hit pub(crate) fields path: PathBuf (absolute), line: usize (zero based), label: String. Files fuzzy by relative path (empty lists files), content literal with line preview. Respect ignore files, bounded results and file sizes, skip binaries. Lead owns background dispatch and selection.
- QA verifies after integration. No changes to core contracts. Test via cargo and pseudo-terminal including Thai, save, quit, resize and project navigation.

## Codex Code Assist
Lead owns crates/agents/Cargo.toml and crates/agents/src/assist.rs. Built-in Codex uses verified read-only exec with sanitized stdin in an empty temporary directory. Return the last completed agent message through AssistExecutor. Preserve rate limits, cancellation, explicit ACP specs and UI diff approval.
