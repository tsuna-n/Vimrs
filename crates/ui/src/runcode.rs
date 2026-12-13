//! Native Rust port of the user's Neovim `:Runcode` runner (`~/.config/nvim/lua/config/runcode.lua`).
//!
//! Saves and launches the current source file in a detached `kitty` terminal window with
//! automatic Python `.venv` discovery, Cargo workspace detection, and safe temp-dir compilation
//! for standalone Rust/C/C++ files.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Wrapper script executed inside Kitty so arguments remain literal and temp build dirs clean up.
const RUNNER_WRAPPER_SCRIPT: &str = r#"
build_dir=$1
shift
trap '[ -z "$build_dir" ] || rm -rf -- "$build_dir"' EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM
"$@"
status=$?
printf '\n[Runcode] Process exited with code %s\n' "$status"
exit "$status"
"#;

/// Launches `file` in a detached `kitty` window using language-appropriate interpreter/compiler.
///
/// # Errors
///
/// Returns a user-facing error message if `kitty`, the required runtime/compiler, or filetype is
/// unsupported.
pub fn run_file_in_kitty(file: &Path, args: &[String]) -> Result<String, String> {
    let kitty = find_executable(&["kitty"])
        .ok_or_else(|| "Runcode: 'kitty' terminal not found in PATH".to_owned())?;

    let abs_file = std::fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
    let file_str = abs_file.to_string_lossy().into_owned();
    let basename = abs_file
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("file")
        .to_owned();
    let mut work_dir = abs_file
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf);

    let ext = abs_file
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    let mut argv: Vec<String> = Vec::new();
    let mut compiler: Option<Vec<String>> = None;

    match ext.as_str() {
        "py" => {
            let venv_py = find_upward(&work_dir, &[".venv", "venv"])
                .map(|d| d.join("bin").join("python"))
                .filter(|p| p.is_file());
            let py = match venv_py {
                Some(p) => p.to_string_lossy().into_owned(),
                None => find_executable(&["python3", "python"])
                    .ok_or_else(|| "Runcode: missing python3 / python".to_owned())?,
            };
            argv.push(py);
            argv.push(file_str);
        }
        "ts" | "tsx" | "mts" => {
            let rt = find_executable(&["bun", "tsx", "deno", "ts-node", "node"])
                .ok_or_else(|| "Runcode: missing bun / tsx / deno / ts-node / node".to_owned())?;
            argv.push(rt.clone());
            if rt == "deno" {
                argv.push(String::from("run"));
            } else if rt == "node" {
                argv.push(String::from("--experimental-strip-types"));
            }
            argv.push(file_str);
        }
        "js" | "mjs" | "cjs" => {
            let rt = find_executable(&["node", "bun", "deno"])
                .ok_or_else(|| "Runcode: missing node / bun / deno".to_owned())?;
            argv.push(rt.clone());
            if rt == "deno" {
                argv.push(String::from("run"));
            }
            argv.push(file_str);
        }
        "rs" => {
            if let Some(manifest) = find_upward(&work_dir, &["Cargo.toml"]) {
                let cargo = find_executable(&["cargo"])
                    .ok_or_else(|| "Runcode: missing cargo".to_owned())?;
                if let Some(dir) = manifest.parent() {
                    work_dir = dir.to_path_buf();
                }
                argv.extend([cargo, String::from("run"), String::from("--")]);
            } else {
                let rustc = find_executable(&["rustc"])
                    .ok_or_else(|| "Runcode: missing rustc".to_owned())?;
                compiler = Some(vec![rustc, file_str]);
            }
        }
        "go" => {
            let go = find_executable(&["go"]).ok_or_else(|| "Runcode: missing go".to_owned())?;
            argv.extend([go, String::from("run"), file_str]);
        }
        "c" => {
            let cc = find_executable(&["gcc", "clang"])
                .ok_or_else(|| "Runcode: missing gcc / clang".to_owned())?;
            compiler = Some(vec![
                cc,
                String::from("-Wall"),
                String::from("-Wextra"),
                file_str,
            ]);
        }
        "cpp" | "cc" | "cxx" => {
            let cxx = find_executable(&["g++", "clang++"])
                .ok_or_else(|| "Runcode: missing g++ / clang++".to_owned())?;
            compiler = Some(vec![
                cxx,
                String::from("-std=c++17"),
                String::from("-Wall"),
                String::from("-Wextra"),
                file_str,
            ]);
        }
        "java" => {
            let java =
                find_executable(&["java"]).ok_or_else(|| "Runcode: missing java".to_owned())?;
            argv.extend([java, file_str]);
        }
        "lua" => {
            let lua = find_executable(&["lua", "luajit"])
                .ok_or_else(|| "Runcode: missing lua / luajit".to_owned())?;
            argv.extend([lua, file_str]);
        }
        "sh" | "bash" => {
            let sh = find_executable(&["bash", "sh"])
                .ok_or_else(|| "Runcode: missing bash / sh".to_owned())?;
            argv.extend([sh, file_str]);
        }
        "zsh" => {
            let zsh = find_executable(&["zsh"]).ok_or_else(|| "Runcode: missing zsh".to_owned())?;
            argv.extend([zsh, file_str]);
        }
        "fish" => {
            let fish =
                find_executable(&["fish"]).ok_or_else(|| "Runcode: missing fish".to_owned())?;
            argv.extend([fish, file_str]);
        }
        "rb" => {
            let rb =
                find_executable(&["ruby"]).ok_or_else(|| "Runcode: missing ruby".to_owned())?;
            argv.extend([rb, file_str]);
        }
        "php" => {
            let php = find_executable(&["php"]).ok_or_else(|| "Runcode: missing php".to_owned())?;
            argv.extend([php, file_str]);
        }
        "pl" => {
            let pl =
                find_executable(&["perl"]).ok_or_else(|| "Runcode: missing perl".to_owned())?;
            argv.extend([pl, file_str]);
        }
        "r" => {
            let r = find_executable(&["Rscript"])
                .ok_or_else(|| "Runcode: missing Rscript".to_owned())?;
            argv.extend([r, file_str]);
        }
        "jl" => {
            let jl =
                find_executable(&["julia"]).ok_or_else(|| "Runcode: missing julia".to_owned())?;
            argv.extend([jl, file_str]);
        }
        other => {
            return Err(format!("Runcode: unsupported extension '.{other}'"));
        }
    }

    let mut temp_dir_str = String::new();
    if let Some(mut comp_argv) = compiler {
        let temp_dir = create_temp_build_dir()?;
        let bin_path = temp_dir.join("program");
        let bin_str = bin_path.to_string_lossy().into_owned();
        comp_argv.push(String::from("-o"));
        comp_argv.push(bin_str.clone());

        let mut run_argv = vec![bin_str];
        run_argv.extend(args.iter().cloned());

        let compile_cmd = shell_escape_join(&comp_argv);
        let exec_cmd = shell_escape_join(&run_argv);
        argv = vec![
            String::from("sh"),
            String::from("-c"),
            format!("{compile_cmd} && exec {exec_cmd}"),
        ];
        temp_dir_str = temp_dir.to_string_lossy().into_owned();
    } else {
        argv.extend(args.iter().cloned());
    }

    let mut cmd = Command::new(kitty);
    cmd.args([
        "--detach",
        "--hold",
        "--start-as=normal",
        "--title",
        &format!("Runcode: {basename}"),
        "--directory",
    ])
    .arg(&work_dir)
    .args(["sh", "-c", RUNNER_WRAPPER_SCRIPT, "runcode", &temp_dir_str])
    .args(&argv)
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());

    cmd.spawn()
        .map_err(|err| format!("Runcode: failed to launch kitty: {err}"))?;

    Ok(format!("Runcode: running {basename} in Kitty"))
}

/// Offloads [`run_file_in_kitty`] onto the bounded [`crate::worker_pool::UiWorkerPool`] so
/// executable discovery, upward manifest walks, and `Command::spawn` never block the UI thread.
pub fn spawn_runcode_async(
    pool: &crate::worker_pool::UiWorkerPool,
    file: PathBuf,
    args: Vec<String>,
    tx: tokio::sync::mpsc::Sender<Result<String, String>>,
    wake: egui::Context,
) {
    pool.spawn_blocking_io(move || {
        let res = run_file_in_kitty(&file, &args);
        let _ = tx.try_send(res);
        wake.request_repaint();
    });
}

fn find_executable(candidates: &[&str]) -> Option<String> {
    let path_var = std::env::var_os("PATH")?;
    for &name in candidates {
        for dir in std::env::split_paths(&path_var) {
            let full = dir.join(name);
            if full.is_file() {
                return Some(name.to_owned());
            }
        }
    }
    None
}

fn find_upward(start_dir: &Path, names: &[&str]) -> Option<PathBuf> {
    let mut cur = Some(start_dir);
    while let Some(dir) = cur {
        for &name in names {
            let candidate = dir.join(name);
            if candidate.exists() {
                return Some(candidate);
            }
        }
        cur = dir.parent();
    }
    None
}

fn create_temp_build_dir() -> Result<PathBuf, String> {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!("vimrs-runcode-{}-{ts}", std::process::id()));
    std::fs::create_dir_all(&dir)
        .map_err(|err| format!("Runcode: cannot create temp build dir: {err}"))?;
    Ok(dir)
}

fn shell_escape_join(argv: &[String]) -> String {
    argv.iter()
        .map(|arg| format!("'{}'", arg.replace('\'', "'\\''")))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_escape_quotes_spaces_and_single_quotes_safely() {
        let joined = shell_escape_join(&[
            String::from("gcc"),
            String::from("my file's.c"),
            String::from("-o"),
            String::from("/tmp/out"),
        ]);
        assert_eq!(joined, "'gcc' 'my file'\\''s.c' '-o' '/tmp/out'");
    }
}
