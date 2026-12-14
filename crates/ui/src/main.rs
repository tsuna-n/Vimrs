//! Entry point for the native `vimrs` desktop application (`cargo run -p ui -- [file]`).

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]
#![warn(missing_docs)]

use std::path::PathBuf;

use anyhow::Result;
use tracing_subscriber::EnvFilter;
use ui::VimrsApp;

fn main() -> Result<()> {
    if std::env::args_os().nth(1).is_some_and(|arg| arg == "--tui") {
        return vimrs_tui::run(std::env::args_os().skip(2).map(PathBuf::from).collect());
    }
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let files: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    VimrsApp::run(files)
}
