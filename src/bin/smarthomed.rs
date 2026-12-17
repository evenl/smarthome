//! smarthomed: the daemon. It stays connected to the data sources, keeps
//! My devices, the history, the battery monitor and the automations, and
//! serves the TUI (`smarthome`) over a Unix socket.

use std::path::{Path, PathBuf};

use anyhow::Result;
use clap::Parser;

use smarthome::config::Config;
use smarthome::daemon;

/// smarthomed: the smarthome daemon. Runs until Ctrl-C or SIGTERM.
#[derive(Parser)]
#[command(name = "smarthomed", version)]
struct Args {
    /// Path to the config file.
    #[arg(short, long, default_value = "smarthome.toml")]
    config: PathBuf,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let config = Config::load(&args.config)?;
    // devices.toml, catalog.toml, the history and the socket live next to the config file.
    let dir = args.config.parent().unwrap_or(Path::new("")).to_path_buf();
    daemon::run(&config, &dir).await
}
