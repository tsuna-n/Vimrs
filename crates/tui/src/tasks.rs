use anyhow::{bail, ensure, Context, Result};
use std::{env, io, path::Path, process::Command};
use vimrs::Editor;

pub(crate) struct Task {
    commands: Vec<Command>,
    _build: Option<tempfile::TempDir>,
    shell: bool,
}

impl Task {
    pub fn prepare(editor: &Editor, key: u8, args: &[String]) -> Result<Self> {
        let mut commands = Vec::new();
        let mut build = None;
        if key == 8 {
            let shell = if cfg!(windows) { "COMSPEC" } else { "SHELL" };
            let fallback = if cfg!(windows) { "cmd.exe" } else { "/bin/sh" };
            commands.push(Command::new(
                env::var_os(shell).unwrap_or_else(|| fallback.into()),
            ));
        } else {
            let buffer = editor.active_buffer();
            ensure!(!buffer.is_dirty(), "Save changes first (Ctrl-S)");
            let file = buffer.path().map(std::path::absolute).transpose()?;
            let root = env::current_dir()?;
            let dir = file.as_deref().and_then(Path::parent).unwrap_or(&root);
            let ext = file
                .as_ref()
                .and_then(|f| f.extension()?.to_str())
                .unwrap_or("");
            let manifest = |name: &str| dir.ancestors().find(|p| p.join(name).is_file());
            let mut cmd = match (key, ext) {
                (5, "py") | (6, "py") => {
                    let mut c = Command::new("python3");
                    if key == 6 {
                        c.args(["-m", "py_compile"]);
                    }
                    c.arg(file.as_ref().context("Save first")?);
                    c
                }
                (5, "js" | "mjs" | "cjs") | (6, "js" | "mjs" | "cjs") => {
                    let mut c = Command::new("node");
                    if key == 6 {
                        c.arg("--check");
                    }
                    c.arg(file.as_ref().context("Save first")?);
                    c
                }
                (5, "sh" | "bash") | (6, "sh" | "bash") => {
                    let mut c = Command::new("bash");
                    if key == 6 {
                        c.arg("-n");
                    }
                    c.arg(file.as_ref().context("Save first")?);
                    c
                }
                (_, "rs" | "toml" | "") if manifest("Cargo.toml").is_some() => {
                    let mut c = Command::new("cargo");
                    c.arg(match key {
                        5 => "run",
                        6 => "check",
                        _ => "test",
                    });
                    if !args.is_empty() {
                        c.arg("--");
                    }
                    c
                }
                (5 | 6, "rs" | "c" | "cc" | "cpp") => {
                    let tmp = tempfile::tempdir()?;
                    let bin = tmp.path().join(format!("app{}", env::consts::EXE_SUFFIX));
                    let mut c = Command::new(match ext {
                        "rs" => "rustc",
                        "c" => "cc",
                        _ => "c++",
                    });
                    c.arg(file.as_ref().context("Save first")?)
                        .arg("-o")
                        .arg(&bin);
                    build = Some(tmp);
                    if key == 5 {
                        commands.push(c);
                        Command::new(bin)
                    } else {
                        c
                    }
                }
                (7, "py") => {
                    let mut c = Command::new("python3");
                    c.args(["-m", "unittest", "discover"]).current_dir(&root);
                    c
                }
                (_, "go") => {
                    let mut c = Command::new("go");
                    c.args(match key {
                        5 => ["run", "."],
                        6 => ["build", "./..."],
                        _ => ["test", "./..."],
                    });
                    c
                }
                (_, _) if manifest("package.json").is_some() => {
                    let mut c = Command::new("npm");
                    c.args(match key {
                        5 => ["run", "start"],
                        6 => ["run", "check"],
                        _ => ["run", "test"],
                    });
                    if !args.is_empty() {
                        c.arg("--");
                    }
                    c
                }
                _ => bail!("No task for this file. F8 opens a shell."),
            };
            cmd.args(args);
            commands.push(cmd);
            for command in &mut commands {
                if command.get_current_dir().is_none() {
                    command.current_dir(dir);
                }
            }
        }
        Ok(Self {
            commands,
            _build: build,
            shell: key == 8,
        })
    }

    pub fn preview(&self) -> Vec<String> {
        use unicode_segmentation::UnicodeSegmentation;
        use unicode_width::UnicodeWidthStr;

        // Keep the executable visible even when the working directory is long.
        let mut lines = Vec::new();
        let width = crossterm::terminal::size().map_or(36, |(cols, _)| {
            usize::from(cols.saturating_sub(8).clamp(4, 36))
        });
        for cmd in &self.commands {
            let mut command = format!("{:?}", cmd.get_program());
            for arg in cmd.get_args() {
                command.push_str(&format!(" {arg:?}"));
            }
            let directory = cmd.get_current_dir().map(|dir| format!("in {dir:?}"));
            for text in std::iter::once(command).chain(directory) {
                let mut row = String::new();
                let mut used = 0;
                for part in text.graphemes(true) {
                    let size = part.width();
                    if used + size > width {
                        lines.push(std::mem::take(&mut row));
                        used = 0;
                    }
                    row.push_str(part);
                    used += size;
                }
                lines.push(row);
            }
        }
        lines
    }

    pub fn execute(mut self) -> Result<()> {
        let count = self.commands.len();
        for (index, c) in self.commands.iter_mut().enumerate() {
            let status = c
                .status()
                .with_context(|| format!("Could not launch {:?}", c.get_program()))?;
            if !self.shell && (!status.success() || index + 1 == count) {
                println!("\n{status} · Enter to return to Vimrs");
                io::stdin().read_line(&mut String::new())?;
            }
            ensure!(status.success(), "{status}");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runner_keeps_paths_and_arguments_literal_and_rejects_unsaved_edits() {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("a b.py");
        std::fs::write(&file, "print(1)").unwrap();
        let mut editor = Editor::with_text("");
        editor.open_file(&file).unwrap();
        let task = Task::prepare(&editor, 5, &["a b".into(), "$HOME".into()]).unwrap();
        let preview = task.preview().concat();
        assert!(preview.contains("python3"));
        assert!(preview.contains(&format!("{file:?}")));
        assert!(preview.contains("$HOME"));
        let cmd = &task.commands[0];
        assert_eq!(cmd.get_program(), "python3");
        assert_eq!(
            cmd.get_args().collect::<Vec<_>>(),
            [file.as_os_str(), "a b".as_ref(), "$HOME".as_ref()]
        );
        editor.insert_text_at_cursor("x");
        assert!(Task::prepare(&editor, 5, &[]).is_err());
    }
}
