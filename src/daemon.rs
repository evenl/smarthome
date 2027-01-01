//! The daemon: runs the [`Hub`] with its MQTT connection and serves frontends
//! over a Unix socket (or in the same process, see [`Handle::connect_in_process`]).

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{broadcast, mpsc, oneshot};

use crate::catalog::Catalog;
use crate::config::Config;
use crate::hub::Hub;
use crate::protocol::{self, ClientMsg, ConnStatus, Event, Reply, Request, ServerMsg, SourceState};
use crate::source::{self, Source, SourceCommand, SourceEvent, SourceSender};
use crate::{history, store};

/// Events buffered per frontend; one that falls further behind is dropped
/// (and reconnects, getting a fresh snapshot).
const EVENT_BUFFER: usize = 8192;

enum Cmd {
    /// A request, and the frontend it came from.
    Request(
        Box<Request>,
        Option<String>,
        oneshot::Sender<Result<Reply, String>>,
    ),
    Shutdown(oneshot::Sender<()>),
}

/// A running hub task. Cloning gives another handle to the same hub.
#[derive(Clone)]
pub struct Handle {
    tx: mpsc::Sender<Cmd>,
    events: broadcast::Sender<(u64, Event)>,
}

/// Builds the hub and its (not yet started) sources from the config.
/// Devices, catalog and history live next to the config file.
pub fn open_hub(config: &Config, dir: &Path) -> Result<(Hub, Vec<Box<dyn Source>>)> {
    let store_path = dir.join("devices.toml");
    let (saved, given_ids) = store::load(&store_path)?;
    let catalog = Catalog::load(&dir.join("catalog.toml"))?;
    let history = history::open(&config.history, dir)?;
    let sources: Vec<Box<dyn Source>> = config.sources().iter().map(source::build).collect();
    let states = sources
        .iter()
        .enumerate()
        .map(|(i, s)| SourceState {
            name: config.source_name(i),
            kind: s.kind().to_string(),
            address: s.address(),
            status: ConnStatus::Connecting,
        })
        .collect();
    let mut hub = Hub::new(states, Some(store_path), saved, catalog, history);
    // First, so notifications read back come before new ones.
    hub.use_log(&config.log, dir);
    if !given_ids.is_empty() {
        hub.note(&format!(
            "Gave the locations IDs (the old devices.toml is devices.toml.bak): {}",
            given_ids.join(", ")
        ));
    }
    hub.use_catalog_file(dir.join("catalog.toml"));
    hub.use_home(config.home.as_ref().map(|h| (h.latitude, h.longitude)));
    hub.use_images(dir.join(crate::images::IMAGES_DIR));
    hub.use_monitors(config.monitors.enabled);
    if config.monitors.enabled {
        hub.watch_profiles(&dir.join("battery_profiles.rhai"));
    }
    // Device values as last recorded, before the rules first look at them.
    hub.restore_values();
    // The mappers first: the rules may send commands as they start.
    hub.watch_mappers(dir);
    hub.watch_automations(dir);
    Ok((hub, sources))
}

/// Starts the hub task, fed by the sources' events from `sources`.
/// `commands` go to the sources (by index), for controlling devices.
/// How long commands sent while stopping get to go out.
const STOPPING_SEND_TIME: Duration = Duration::from_secs(1);

pub fn start(
    mut hub: Hub,
    mut sources: mpsc::Receiver<(usize, SourceEvent)>,
    commands: Vec<mpsc::UnboundedSender<SourceCommand>>,
) -> Handle {
    let (tx, mut rx) = mpsc::channel::<Cmd>(256);
    let (events, _) = broadcast::channel(EVENT_BUFFER);
    let handle = Handle {
        tx,
        events: events.clone(),
    };
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            tokio::select! {
                Some((source, event)) = sources.recv() => hub.on_source(source, event),
                cmd = rx.recv() => match cmd {
                    Some(Cmd::Request(request, from, reply)) => {
                        let result = hub.request_from(*request, from);
                        // Events first, so a frontend sees the new state with the reply.
                        for event in hub.take_events() {
                            let _ = events.send(event);
                        }
                        for (source, command) in hub.take_commands() {
                            if let Some(tx) = commands.get(source) {
                                let _ = tx.send(command);
                            }
                        }
                        let _ = reply.send(result);
                    }
                    Some(Cmd::Shutdown(done)) => {
                        // A last pass of the rules (app_state() = "stopping");
                        // its commands get a moment to reach the broker.
                        hub.stopping();
                        for event in hub.take_events() {
                            let _ = events.send(event);
                        }
                        let mut sent = false;
                        for (source, command) in hub.take_commands() {
                            if let Some(tx) = commands.get(source) {
                                sent |= tx.send(command).is_ok();
                            }
                        }
                        if sent {
                            tokio::time::sleep(STOPPING_SEND_TIME).await;
                        }
                        hub.close();
                        let _ = done.send(());
                        return;
                    }
                    None => {
                        hub.close();
                        return;
                    }
                },
                _ = tick.tick() => hub.on_tick(),
            }
            for event in hub.take_events() {
                // No receivers is fine: no frontend connected.
                let _ = events.send(event);
            }
            for (source, command) in hub.take_commands() {
                if let Some(tx) = commands.get(source) {
                    let _ = tx.send(command);
                }
            }
        }
    });
    handle
}

impl Handle {
    pub async fn request(&self, request: Request) -> Result<Reply, String> {
        self.request_from(request, None).await
    }

    /// A request from the frontend `from` (named in the log).
    pub async fn request_from(
        &self,
        request: Request,
        from: Option<String>,
    ) -> Result<Reply, String> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(Cmd::Request(Box::new(request), from, tx))
            .await
            .map_err(|_| "the daemon is shutting down".to_string())?;
        rx.await
            .map_err(|_| "the daemon is shutting down".to_string())?
    }

    /// Stops the hub, writing pending history first.
    pub async fn shutdown(&self) {
        let (tx, rx) = oneshot::channel();
        if self.tx.send(Cmd::Shutdown(tx)).await.is_ok() {
            let _ = rx.await;
        }
    }

    /// A connection to this hub within the process, speaking the same
    /// protocol as the socket. Used by `smarthome --standalone`.
    pub fn connect_in_process(&self) -> tokio::io::DuplexStream {
        let (client, server) = tokio::io::duplex(1 << 20);
        let handle = self.clone();
        tokio::spawn(async move {
            let _ = serve(server, handle).await;
        });
        client
    }
}

/// Talks to one frontend until it disconnects.
pub async fn serve<S: AsyncRead + AsyncWrite>(stream: S, handle: Handle) -> Result<()> {
    let mut events = handle.events.subscribe();
    let (reader, mut writer) = tokio::io::split(stream);
    let mut lines = BufReader::new(reader).lines();
    send(
        &mut writer,
        &ServerMsg::Hello {
            version: protocol::VERSION,
        },
    )
    .await?;
    // Events are forwarded once the frontend has a snapshot, and only those
    // newer than it.
    let mut after: Option<u64> = None;
    loop {
        tokio::select! {
            line = lines.next_line() => {
                let Some(line) = line? else {
                    return Ok(());
                };
                let msg: ClientMsg = match serde_json::from_str(&line) {
                    Ok(msg) => msg,
                    Err(e) => bail!("bad message from frontend: {e}"),
                };
                let result = handle.request_from(msg.request, msg.from).await;
                if let Ok(Reply::Snapshot(snapshot)) = &result {
                    after = Some(snapshot.seq);
                }
                // Changes made by the request go out before its reply.
                while let Ok((seq, event)) = events.try_recv() {
                    if after.is_some_and(|after| seq > after) {
                        send(&mut writer, &ServerMsg::Event { seq, event }).await?;
                    }
                }
                send(&mut writer, &ServerMsg::Reply { id: msg.id, result }).await?;
            }
            event = events.recv() => match event {
                Ok((seq, event)) => {
                    if after.is_some_and(|after| seq > after) {
                        send(&mut writer, &ServerMsg::Event { seq, event }).await?;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    bail!("frontend fell {n} events behind");
                }
                Err(broadcast::error::RecvError::Closed) => return Ok(()),
            },
        }
    }
}

async fn send<W: AsyncWrite + Unpin>(writer: &mut W, msg: &ServerMsg) -> Result<()> {
    let mut line = serde_json::to_vec(msg)?;
    line.push(b'\n');
    writer.write_all(&line).await?;
    Ok(())
}

/// Starts the hub and its sources for `config`, without a socket.
pub fn start_from_config(config: &Config, dir: &Path) -> Result<Handle> {
    let (hub, sources) = open_hub(config, dir)?;
    let (tx, rx) = mpsc::channel(1024);
    let mut commands = Vec::new();
    for (i, source) in sources.into_iter().enumerate() {
        let (command_tx, command_rx) = mpsc::unbounded_channel();
        source.start(SourceSender::new(i, tx.clone()), command_rx);
        commands.push(command_tx);
    }
    Ok(start(hub, rx, commands))
}

/// `smarthomed`: runs until Ctrl-C or SIGTERM.
pub async fn run(config: &Config, dir: &Path) -> Result<()> {
    let socket = config.daemon.socket_path(dir);
    let listener = bind(&socket)?;
    let handle = start_from_config(config, dir)?;
    for (i, source) in config.sources().iter().enumerate() {
        let address = source::build(source).address();
        eprintln!(
            "smarthomed: source {} ({}) at {address}",
            config.source_name(i),
            source.kind()
        );
    }
    eprintln!("smarthomed: listening on {}", socket.display());

    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let (stream, _) = accepted?;
                let handle = handle.clone();
                tokio::spawn(async move {
                    if let Err(e) = serve(stream, handle).await
                        && !is_hang_up(&e)
                    {
                        eprintln!("frontend disconnected: {e:#}");
                    }
                });
            }
            _ = tokio::signal::ctrl_c() => break,
            _ = term.recv() => break,
        }
    }
    eprintln!("smarthomed: stopping");
    handle.shutdown().await;
    let _ = std::fs::remove_file(&socket);
    Ok(())
}

/// A frontend that just went away (e.g. a "daemon running?" check).
fn is_hang_up(e: &anyhow::Error) -> bool {
    use std::io::ErrorKind::{BrokenPipe, ConnectionReset};
    e.downcast_ref::<std::io::Error>()
        .is_some_and(|e| matches!(e.kind(), BrokenPipe | ConnectionReset))
}

/// Binds the socket, replacing a stale one left by a daemon that crashed.
fn bind(path: &PathBuf) -> Result<UnixListener> {
    if path.exists() {
        if std::os::unix::net::UnixStream::connect(path).is_ok() {
            bail!("a daemon is already running on {}", path.display());
        }
        std::fs::remove_file(path)
            .with_context(|| format!("could not remove stale socket {}", path.display()))?;
    }
    let listener = UnixListener::bind(path)
        .with_context(|| format!("could not listen on {}", path.display()))?;
    // Only this user may connect.
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

/// Whether a daemon answers on `path`.
pub fn is_running(path: &Path) -> bool {
    std::os::unix::net::UnixStream::connect(path).is_ok()
}

/// Connects to the daemon's socket.
pub async fn connect(path: &Path) -> std::io::Result<UnixStream> {
    UnixStream::connect(path).await
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn read(
        lines: &mut tokio::io::Lines<BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
    ) -> ServerMsg {
        loop {
            let line = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
                .await
                .expect("no message from the daemon")
                .unwrap()
                .unwrap();
            match serde_json::from_str(&line).unwrap() {
                // Sent once a second; not what these tests look at.
                ServerMsg::Event {
                    event: Event::MessageCount(_),
                    ..
                } => continue,
                msg => return msg,
            }
        }
    }

    #[tokio::test]
    async fn frontends_get_a_snapshot_then_newer_events() {
        let hub = Hub::new(
            crate::hub::test_sources(),
            None,
            crate::store::Saved::default(),
            Catalog::builtin(),
            None,
        );
        let (source_tx, source_rx) = mpsc::channel(16);
        let handle = start(hub, source_rx, Vec::new());
        let mqtt = SourceSender::new(0, source_tx);
        let message = |topic: &str, payload: &[u8]| {
            SourceEvent::Received(crate::source::mqtt::translate(
                topic,
                payload,
                "zigbee2mqtt",
            ))
        };
        assert!(mqtt.send(SourceEvent::Status(ConnStatus::Connected)).await);
        assert!(mqtt.send(message("home/a/temp", b"20")).await);

        let (reader, mut writer) = tokio::io::split(handle.connect_in_process());
        let mut lines = BufReader::new(reader).lines();
        assert_eq!(
            read(&mut lines).await,
            ServerMsg::Hello {
                version: protocol::VERSION
            }
        );

        let request = |id, request| {
            let mut line = serde_json::to_vec(&ClientMsg {
                id,
                request,
                from: None,
            })
            .unwrap();
            line.push(b'\n');
            line
        };
        writer
            .write_all(&request(1, Request::Snapshot))
            .await
            .unwrap();
        let snapshot = match read(&mut lines).await {
            ServerMsg::Reply {
                id: 1,
                result: Ok(Reply::Snapshot(s)),
            } => s,
            other => panic!("{other:?}"),
        };
        assert_eq!(snapshot.sources[0].status, ConnStatus::Connected);
        assert_eq!(snapshot.nodes.len(), 1);

        assert!(mqtt.send(message("home/a/temp", b"21")).await);
        match read(&mut lines).await {
            ServerMsg::Event {
                seq,
                event: Event::Values { values, .. },
            } => {
                assert!(seq > snapshot.seq, "only events after the snapshot");
                assert_eq!(values[0].1.value, crate::node::Value::Number(21.0));
            }
            other => panic!("{other:?}"),
        }

        // Requests are answered; the change itself comes as an event first.
        writer
            .write_all(&request(
                2,
                Request::AddDevice {
                    id: "plain:home/a".into(),
                    name: "Attic".into(),
                    location: None,
                },
            ))
            .await
            .unwrap();
        assert!(
            matches!(read(&mut lines).await, ServerMsg::Event { event: Event::Devices(d), .. } if d.len() == 1)
        );
        assert_eq!(
            read(&mut lines).await,
            ServerMsg::Reply {
                id: 2,
                result: Ok(Reply::Done("Added Attic".into()))
            }
        );
        handle.shutdown().await;
    }
}
