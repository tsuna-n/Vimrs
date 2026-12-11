//! Entry point for the native `vimrs` desktop application (`cargo run -p ui -- [file]`).

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]
#![warn(missing_docs)]

use std::path::PathBuf;

use anyhow::Result;
use tracing_subscriber::EnvFilter;
use ui::VimrsApp;

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("--mcp-bridge") {
        let Some(addr_str) = args.get(1) else {
            anyhow::bail!("missing loopback socket address for --mcp-bridge");
        };
        let addr: std::net::SocketAddr = addr_str.parse()?;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        rt.block_on(vimrs_agents::serve_stdio_bridge(addr))?;
        return Ok(());
    }

    let files: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    VimrsApp::run(files)
}
