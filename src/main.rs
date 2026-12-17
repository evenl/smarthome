use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Result, bail};
use clap::Parser;
use crossterm::event::{DisableMouseCapture, EnableMouseCapture, Event, EventStream, KeyEventKind};
use crossterm::execute;
use futures::StreamExt;
use ratatui::DefaultTerminal;
use tokio::sync::mpsc;

use smarthome::app::App;
use smarthome::client::{self, ClientEvent};
use smarthome::config::Config;
use smarthome::protocol::ClientMsg;
use smarthome::{daemon, ui};

/// smarthome: the terminal frontend. It connects to the daemon
/// (`smarthomed`), or with `--standalone` does the daemon's work itself while
/// it runs.
#[derive(Parser)]
#[command(version)]
struct Args {
    /// Path to the config file.
    #[arg(short, long, default_value = "smarthome.toml")]
    config: PathBuf,
    /// Do the daemon's work inside the TUI instead (only while it runs).
    #[arg(long)]
    standalone: bool,
    /// (The old subcommands; only to say where they went.)
    #[arg(hide = true)]
    old_command: Option<String>,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    match args.old_command.as_deref() {
        None => {}
        Some("daemon") => bail!("the daemon is a program of its own now: run `smarthomed`"),
        Some("tui") => bail!("`smarthome` is the TUI now: run it without `tui`"),
        Some(other) => bail!("unexpected argument `{other}` (see `smarthome --help`)"),
    }
    let config = Config::load(&args.config)?;
    // devices.toml, catalog.toml, the history and the socket live next to the config file.
    let dir = args.config.parent().unwrap_or(Path::new("")).to_path_buf();
    let socket = config.daemon.socket_path(&dir);

    if args.standalone {
        if daemon::is_running(&socket) {
            bail!(
                "a daemon is running on {}; run `smarthome` without --standalone to use it",
                socket.display()
            );
        }
        let handle = daemon::start_from_config(&config, &dir)?;
        let result = tui(
            client::Target::InProcess(handle.clone()),
            "in this process".into(),
            &dir,
        )
        .await;
        handle.shutdown().await;
        result
    } else {
        let label = socket.display().to_string();
        tui(client::Target::Socket(socket), label, &dir).await
    }
}

async fn tui(target: client::Target, label: String, dir: &Path) -> Result<()> {
    let (requests, events) = client::spawn(target);
    let mut app = App::new(label);
    // What the TUI remembers between runs (e.g. folded automations files).
    let state = dir.join(smarthome::app::UI_STATE_FILE);
    app.ui_state = smarthome::app::UiState::load(&state);
    app.ui_state_path = Some(state);
    let mut terminal = ratatui::init();
    // Mouse clicks; ratatui::init doesn't enable them. Holding Shift while
    // dragging still selects text in most terminals.
    execute!(io::stdout(), EnableMouseCapture)?;
    let restore_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = execute!(io::stdout(), DisableMouseCapture);
        restore_hook(info);
    }));
    let result = run(&mut terminal, app, requests, events).await;
    let _ = execute!(io::stdout(), DisableMouseCapture);
    ratatui::restore();
    result
}

async fn run(
    terminal: &mut DefaultTerminal,
    mut app: App,
    requests: mpsc::UnboundedSender<ClientMsg>,
    mut events: mpsc::Receiver<ClientEvent>,
) -> Result<()> {
    let mut keys = EventStream::new();
    // Redraw regularly so "age" columns stay current.
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    while !app.should_quit {
        for msg in app.outbox.drain(..) {
            let _ = requests.send(msg);
        }
        terminal.draw(|f| ui::draw(f, &app))?;
        tokio::select! {
            Some(event) = keys.next() => {
                match event? {
                    Event::Key(key) if key.kind == KeyEventKind::Press => app.on_key(key),
                    Event::Mouse(mouse) => app.on_mouse(mouse),
                    _ => {}
                }
            }
            Some(event) = events.recv() => {
                app.on_daemon(event);
                // Handle bursts (e.g. many messages at once) before redrawing.
                while let Ok(event) = events.try_recv() {
                    app.on_daemon(event);
                }
            }
            _ = tick.tick() => app.on_tick(),
        }
    }
    Ok(())
}
