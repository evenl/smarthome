//! A frontend's connection to the daemon, reconnecting when it is lost.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Result, bail};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

use crate::daemon;
use crate::protocol::{self, ClientMsg, ServerMsg};

const RETRY_DELAY: Duration = Duration::from_secs(2);

#[derive(Debug)]
pub enum ClientEvent {
    /// Connected; the frontend should ask for a snapshot.
    Connected,
    Disconnected(String),
    Message(ServerMsg),
}

/// Where the daemon is.
pub enum Target {
    Socket(PathBuf),
    /// A hub in this process (`--standalone`).
    InProcess(daemon::Handle),
}

/// Keeps connecting to the daemon. Requests sent while disconnected are
/// dropped (the frontend is told about the disconnect and gives up on them).
/// `from` names this frontend in the daemon's log (e.g. "TUI pts/5"),
/// for requests that don't name one themselves.
pub fn spawn(
    target: Target,
    from: Option<String>,
) -> (
    mpsc::UnboundedSender<ClientMsg>,
    mpsc::Receiver<ClientEvent>,
) {
    let (req_tx, mut req_rx) = mpsc::unbounded_channel::<ClientMsg>();
    let (ev_tx, ev_rx) = mpsc::channel(4096);
    tokio::spawn(async move {
        loop {
            while req_rx.try_recv().is_ok() {}
            let result = match &target {
                Target::Socket(path) => match daemon::connect(path).await {
                    Ok(stream) => run(stream, &mut req_rx, &ev_tx, from.as_deref()).await,
                    Err(e) => Err(anyhow::anyhow!(
                        "no daemon on {} ({e}); start it with `smarthomed`",
                        path.display()
                    )),
                },
                Target::InProcess(handle) => {
                    run(
                        handle.connect_in_process(),
                        &mut req_rx,
                        &ev_tx,
                        from.as_deref(),
                    )
                    .await
                }
            };
            let reason = match result {
                Ok(()) => "the daemon closed the connection".to_string(),
                Err(e) => format!("{e:#}"),
            };
            if ev_tx.send(ClientEvent::Disconnected(reason)).await.is_err() {
                return; // the frontend quit
            }
            tokio::time::sleep(RETRY_DELAY).await;
        }
    });
    (req_tx, ev_rx)
}

async fn run<S: AsyncRead + AsyncWrite>(
    stream: S,
    requests: &mut mpsc::UnboundedReceiver<ClientMsg>,
    events: &mpsc::Sender<ClientEvent>,
    from: Option<&str>,
) -> Result<()> {
    let (reader, mut writer) = tokio::io::split(stream);
    let mut lines = BufReader::new(reader).lines();
    match lines.next_line().await? {
        Some(line) => match serde_json::from_str(&line)? {
            ServerMsg::Hello { version } if version == protocol::VERSION => {}
            ServerMsg::Hello { version } => bail!(
                "the daemon speaks protocol {version}, this frontend {}; restart the daemon",
                protocol::VERSION
            ),
            other => bail!("unexpected first message from the daemon: {other:?}"),
        },
        None => bail!("the daemon closed the connection"),
    }
    if events.send(ClientEvent::Connected).await.is_err() {
        return Ok(());
    }
    loop {
        tokio::select! {
            line = lines.next_line() => {
                let Some(line) = line? else {
                    return Ok(());
                };
                let msg: ServerMsg = serde_json::from_str(&line)?;
                if events.send(ClientEvent::Message(msg)).await.is_err() {
                    return Ok(());
                }
            }
            request = requests.recv() => {
                let Some(mut request) = request else {
                    return Ok(());
                };
                if request.from.is_none() {
                    request.from = from.map(str::to_string);
                }
                let mut line = serde_json::to_vec(&request)?;
                line.push(b'\n');
                writer.write_all(&line).await?;
            }
        }
    }
}
