//! smarthome-web: the web frontend. It serves the browser app on its own
//! (no Apache or such) and connects to the daemon (`smarthomed`) over its
//! Unix socket, like the TUI.

use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use clap::Parser;

use smarthome::config::Config;

/// smarthome-web: the smarthome web frontend. Runs until Ctrl-C or SIGTERM.
#[derive(Parser)]
#[command(name = "smarthome-web", version)]
struct Args {
    /// Path to the config file.
    #[arg(short, long, default_value = "smarthome.toml")]
    config: PathBuf,
    /// Asks for a password and prints its hash, for `[web] password_hash`.
    #[arg(long)]
    hash_password: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    if args.hash_password {
        let password = read_password()?;
        println!(
            "password_hash = \"{}\"",
            smarthome::web::hash_password(&password)?
        );
        return Ok(());
    }
    let config = Config::load(&args.config)?;
    // The socket is next to the config file, as for the daemon.
    let dir = args.config.parent().unwrap_or(Path::new("")).to_path_buf();
    smarthome::web::run(&config, &dir).await
}

/// The password, typed twice without showing it (or one line from a pipe).
fn read_password() -> Result<String> {
    let stdin = std::io::stdin();
    if !stdin.is_terminal() {
        let mut line = String::new();
        stdin.lock().read_line(&mut line)?;
        return Ok(line.trim_end_matches(['\r', '\n']).to_string());
    }
    let ask = |prompt: &str| -> Result<String> {
        eprint!("{prompt}");
        std::io::stderr().flush()?;
        let echo_off = std::process::Command::new("stty")
            .arg("-echo")
            .status()
            .is_ok_and(|s| s.success());
        let mut line = String::new();
        let read = stdin.lock().read_line(&mut line);
        if echo_off {
            let _ = std::process::Command::new("stty").arg("echo").status();
        }
        eprintln!();
        read?;
        Ok(line.trim_end_matches(['\r', '\n']).to_string())
    };
    let first = ask("Password: ")?;
    if ask("Again: ")? != first {
        bail!("the passwords differ");
    }
    Ok(first)
}
