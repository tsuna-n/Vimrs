//! Terminal frontend for the headless Vimrs editor.
#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

mod clipboard;
mod project;
mod render;
mod tasks;

use anyhow::{ensure, Result};
use crossterm::{
    cursor::Show,
    event::{
        self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode as K, KeyEvent,
        KeyEventKind, KeyModifiers as M,
    },
    execute,
    terminal::{self, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{backend::CrosstermBackend, Terminal};
use std::{
    env,
    io::{self, IsTerminal},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    time::Duration,
};
use tasks::Task;
use vimrs::{
    config::Config,
    core::Position,
    modal::{self, Mode},
    web_assist::CompletionItem,
    Editor, UiPanelRequest,
};

struct Screen;
impl Screen {
    fn enter() -> Result<Self> {
        terminal::enable_raw_mode()?;
        let guard = Self;
        execute!(io::stdout(), EnterAlternateScreen, EnableBracketedPaste)?;
        Ok(guard)
    }
}
impl Drop for Screen {
    fn drop(&mut self) {
        let _ = execute!(
            io::stdout(),
            DisableBracketedPaste,
            Show,
            LeaveAlternateScreen
        );
        let _ = terminal::disable_raw_mode();
    }
}

#[derive(Default)]
struct Overlay {
    title: String,
    query: String,
    rows: Vec<String>,
    selected: usize,
}

enum Panel {
    Help,
    Buffers,
    Completion(Vec<CompletionItem>),
    Search(bool),
    Confirm(Task),
}

struct Pending {
    cancel: Arc<AtomicBool>,
    receiver: mpsc::Receiver<Vec<project::Hit>>,
}
impl Drop for Pending {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

struct App {
    editor: Editor,
    root: PathBuf,
    panel: Option<Panel>,
    view: Overlay,
    pending: Option<Pending>,
    hits: Vec<project::Hit>,
}

impl App {
    fn show(&mut self, panel: Panel) {
        let (title, rows) = match &panel {
            Panel::Help => (
                "Vimrs  /  Esc to close",
                [
                    "Ctrl-P  Find file     Ctrl-G  Search project",
                    "Ctrl-S  Save          Ctrl-Q  Close window",
                    "F2  Buffers           F3  Ex command",
                    "F5  Run               F6  Check / build",
                    "F7  Test              F8  Shell (exit to return)",
                    "Ctrl-N  Complete      Enter  Accept",
                    "Up / Down  Select     Esc  Cancel",
                    "i  Insert   Esc  Normal   /  Search   n  Next",
                    ":w path   :q   :wq   :vsp   :sp   Ctrl-W w",
                ]
                .into_iter()
                .map(String::from)
                .collect(),
            ),
            Panel::Buffers => (
                "Open buffers",
                self.editor
                    .buffers()
                    .iter()
                    .map(|b| {
                        format!(
                            "{} {}",
                            if b.is_dirty() { "+" } else { " " },
                            b.path()
                                .map_or_else(|| "[New]".into(), |p| p.display().to_string())
                        )
                    })
                    .collect(),
            ),
            Panel::Completion(items) => (
                "Complete",
                items
                    .iter()
                    .map(|i| format!("{}   {}", i.label, i.detail))
                    .collect(),
            ),
            Panel::Search(content) => (
                if *content {
                    "Search project"
                } else {
                    "Find file"
                },
                vec![],
            ),
            Panel::Confirm(t) => ("Run command?  Enter / Esc", t.preview()),
        };
        self.view = Overlay {
            title: title.into(),
            rows,
            ..Default::default()
        };
        self.panel = Some(panel);
        self.search();
    }

    fn search(&mut self) {
        let Some(Panel::Search(content)) = self.panel else {
            return;
        };
        self.pending = None;
        self.view.selected = 0;
        self.hits.clear();
        if content && self.view.query.is_empty() {
            self.view.rows = vec!["Type text to search".into()];
            return;
        }
        self.view.rows = vec!["Searching…".into()];
        let root = self.root.clone();
        let query = self.view.query.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        let (tx, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(80));
            if !flag.load(Ordering::Relaxed) {
                let _ = tx.send(project::search(&root, &query, content, &flag));
            }
        });
        self.pending = Some(Pending { cancel, receiver });
    }

    fn collect(&mut self) -> bool {
        let Some(job) = &self.pending else {
            return false;
        };
        match job.receiver.try_recv() {
            Ok(hits) => {
                self.view.rows = hits.iter().map(|h| h.label.clone()).collect();
                if hits.is_empty() {
                    self.view.rows.push("No matches".into());
                }
                self.hits = hits;
            }
            Err(mpsc::TryRecvError::Empty) => return false,
            Err(_) => self.view.rows = vec!["Search failed".into()],
        }
        self.pending = None;
        true
    }

    fn picker(&mut self, k: KeyEvent) -> Result<Option<Task>> {
        let index = self.view.selected;
        let last = self.view.rows.len().saturating_sub(1);
        match k.code {
            K::Esc => {
                self.panel = None;
                self.pending = None;
            }
            K::Up => self.view.selected = index.saturating_sub(1),
            K::Down => self.view.selected = (index + 1).min(last),
            K::PageUp => self.view.selected = index.saturating_sub(10),
            K::PageDown => self.view.selected = (index + 10).min(last),
            K::Enter | K::Tab
                if k.code == K::Enter || matches!(self.panel, Some(Panel::Completion(_))) =>
            {
                if matches!(self.panel, Some(Panel::Search(_))) && self.hits.is_empty() {
                    return Ok(None);
                }
                match self.panel.take() {
                    Some(Panel::Search(content)) => {
                        if let Some(hit) = self.hits.get(index) {
                            self.editor.open_file(&hit.path)?;
                            if content {
                                self.editor.set_cursor_in_window(
                                    self.editor.active_window().id,
                                    Position::new(hit.line, 0),
                                );
                            }
                        }
                    }
                    Some(Panel::Buffers) => {
                        if let Some(b) = self.editor.buffers().get(index) {
                            self.editor.focus_buffer(b.id());
                        }
                    }
                    Some(Panel::Completion(items)) => {
                        if let Some(item) = items.get(index) {
                            self.editor.apply_completion(item);
                        }
                    }
                    Some(Panel::Confirm(task)) => return Ok(Some(task)),
                    _ => {}
                }
            }
            _ if matches!(self.panel, Some(Panel::Search(_))) => {
                match k.code {
                    K::Backspace => {
                        self.view.query.pop();
                    }
                    K::Char(ch) if !k.modifiers.intersects(M::CONTROL | M::ALT) => {
                        self.view.query.push(ch)
                    }
                    _ => return Ok(None),
                }
                self.search();
            }
            _ => {}
        }
        Ok(None)
    }

    fn key(&mut self, k: KeyEvent) -> Result<Option<Task>> {
        if self.panel.is_some() {
            return self.picker(k);
        }
        let ctrl = k.modifiers.contains(M::CONTROL);
        match k.code {
            K::F(1) => self.show(Panel::Help),
            K::F(2) => self.show(Panel::Buffers),
            K::F(3) => self.editor.open_command_prompt(),
            K::F(n @ 5..=8) => self.show(Panel::Confirm(Task::prepare(&self.editor, n, &[])?)),
            K::Char('p' | 'g') if ctrl => self.show(Panel::Search(k.code == K::Char('g'))),
            K::Char('n') if ctrl => {
                let items = self.editor.code_completions();
                ensure!(
                    !items.is_empty(),
                    "No completions. Try Ctrl-N after typing in Insert mode."
                );
                self.show(Panel::Completion(items));
            }
            K::Char('s') if ctrl => {
                if self.editor.active_buffer().path().is_some() {
                    self.editor.save_active_buffer();
                } else {
                    self.editor.open_save_as_prompt();
                }
            }
            K::Char('q') if ctrl => {
                self.editor.open_command_prompt();
                self.editor.handle_keys("q<CR>")?;
            }
            _ => {
                if let Some(key) = translate(k) {
                    self.editor.handle_key(key)?;
                }
            }
        }
        match self.editor.take_ui_request() {
            UiPanelRequest::None => {}
            UiPanelRequest::Runcode(args) => {
                self.show(Panel::Confirm(Task::prepare(&self.editor, 5, &args)?))
            }
            _ => self
                .editor
                .notify_error("Panel available in desktop mode only"),
        }
        Ok(None)
    }
}

fn translate(k: KeyEvent) -> Option<modal::KeyEvent> {
    use modal::KeyCode as C;
    let code = match k.code {
        K::Char(c) => C::Char(c),
        K::Esc => C::Escape,
        K::Enter => C::Enter,
        K::Backspace => C::Backspace,
        K::Delete => C::Delete,
        K::Tab | K::BackTab => C::Tab,
        K::Up => C::Up,
        K::Down => C::Down,
        K::Left => C::Left,
        K::Right => C::Right,
        K::Home => C::Home,
        K::End => C::End,
        K::PageUp => C::PageUp,
        K::PageDown => C::PageDown,
        K::F(n) => C::F(n),
        _ => return None,
    };
    Some(modal::KeyEvent::new(
        code,
        modal::KeyModifiers {
            ctrl: k.modifiers.contains(M::CONTROL),
            alt: k.modifiers.contains(M::ALT),
            shift: k.modifiers.contains(M::SHIFT) || k.code == K::BackTab,
        },
    ))
}

/// Runs the interactive terminal frontend with optional file paths or a directory.
///
/// # Errors
/// Returns errors for invalid arguments, startup file failures and terminal I/O.
pub fn run(mut paths: Vec<PathBuf>) -> Result<()> {
    if paths
        .first()
        .is_some_and(|p| p == std::path::Path::new("--help") || p == std::path::Path::new("-h"))
    {
        println!("vimrs-tui [directory | file ...]   ·   vimrs --tui [directory | file ...]\nF1 Help   Ctrl-P Files   Ctrl-G Search   Ctrl-S Save   Ctrl-Q Quit");
        return Ok(());
    }
    ensure!(
        io::stdin().is_terminal() && io::stdout().is_terminal(),
        "Vimrs needs an interactive terminal"
    );
    let directory = paths.len() == 1 && paths[0].is_dir();
    if directory {
        env::set_current_dir(&paths[0])?;
        paths.clear();
    }
    let root = env::current_dir()?;
    let mut editor = Editor::new(Config::load_layered(Some(&root)))
        .with_clipboard(Box::new(clipboard::TuiClipboard::new()));
    for p in paths {
        ensure!(!p.is_dir(), "Pass one directory or a list of files");
        editor.open_file(&std::path::absolute(p)?)?;
    }
    editor.notify_info("F1 Help   Ctrl-P Files   Ctrl-G Search   Ctrl-Q Quit");
    let mut app = App {
        editor,
        root,
        panel: None,
        view: Overlay::default(),
        pending: None,
        hits: vec![],
    };
    if directory {
        app.show(Panel::Search(false));
    }
    #[cfg(unix)]
    let _interrupt = signal_hook::flag::register(
        signal_hook::consts::SIGINT,
        Arc::new(AtomicBool::new(false)),
    )?;
    let mut screen = Screen::enter()?;
    let mut term = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    while !app.editor.should_quit() {
        app.collect();
        term.draw(|f| render::draw(f, &mut app.editor, app.panel.as_ref().map(|_| &app.view)))?;
        if app.pending.is_some() && !event::poll(Duration::from_millis(35))? {
            continue;
        }
        match event::read()? {
            Event::Key(k) if k.kind != KeyEventKind::Release => match app.key(k) {
                Err(e) => app.editor.notify_error(e.to_string()),
                Ok(Some(task)) => {
                    drop(screen);
                    let result = task.execute();
                    screen = Screen::enter()?;
                    term.clear()?;
                    match result {
                        Ok(()) => app.editor.notify_info("Task finished"),
                        Err(e) => app.editor.notify_error(e.to_string()),
                    }
                }
                _ => {}
            },
            Event::Paste(text) if matches!(app.panel, Some(Panel::Search(_))) => {
                app.view
                    .query
                    .extend(text.chars().filter(|c| !c.is_control()).take(512));
                app.search();
            }
            Event::Paste(text)
                if app.panel.is_none() && matches!(app.editor.mode(), Mode::CommandLine(_)) =>
            {
                app.editor.paste_into_cmdline(&text);
            }
            Event::Paste(text) if app.panel.is_none() => app.editor.paste_text(&text),
            _ => {}
        }
    }
    Ok(())
}
