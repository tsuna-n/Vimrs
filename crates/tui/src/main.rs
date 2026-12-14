//! Standalone terminal editor.
#![forbid(unsafe_code)]

fn main() -> anyhow::Result<()> {
    vimrs_tui::run(
        std::env::args_os()
            .skip(1)
            .map(std::path::PathBuf::from)
            .collect(),
    )
}
