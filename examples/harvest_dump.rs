//! Headless harvest: connects using smarthome.toml, listens for N seconds
//! (default 10) and prints every discovered node with its key/value pairs.
//!
//!     cargo run --example harvest_dump -- [seconds] [config path]

use std::time::Duration;

use smarthome::catalog::Catalog;
use smarthome::config::Config;
use smarthome::hub::Hub;
use smarthome::protocol::{ConnStatus, SourceState};
use smarthome::source::{self, SourceSender};
use tokio::sync::mpsc;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let secs: u64 = args.next().map(|s| s.parse()).transpose()?.unwrap_or(10);
    let path = args.next().unwrap_or_else(|| "smarthome.toml".into());
    let config = Config::load(path.as_ref())?;
    let dir = std::path::Path::new(&path)
        .parent()
        .unwrap_or("".as_ref())
        .to_path_buf();

    // A hub of its own with all configured sources: no saved devices, no
    // history (so it doesn't interfere with a running daemon).
    let (tx, mut rx) = mpsc::channel(1024);
    let mut states = Vec::new();
    for (i, cfg) in config.sources().iter().enumerate() {
        let source = source::build(cfg);
        states.push(SourceState {
            name: config.source_name(i),
            kind: source.kind().into(),
            address: source.address(),
            status: ConnStatus::Connecting,
        });
        // Only listens: nothing is sent to the source.
        let (_commands, commands_rx) = tokio::sync::mpsc::unbounded_channel();
        source.start(SourceSender::new(i, tx.clone()), commands_rx);
    }
    let mut hub = Hub::new(
        states,
        None,
        smarthome::store::Saved::default(),
        Catalog::load(&dir.join("catalog.toml"))?,
        None,
    );

    let deadline = tokio::time::sleep(Duration::from_secs(secs));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            Some((i, event)) = rx.recv() => hub.on_source(i, event),
            _ = &mut deadline => break,
        }
    }

    for s in hub.sources() {
        println!(
            "Source {} ({}) at {}: {:?}",
            s.name, s.kind, s.address, s.status
        );
    }
    println!(
        "{} messages, {} nodes\n",
        hub.message_count(),
        hub.nodes().len()
    );
    for node in hub.nodes().values() {
        let r = &node.recognition;
        println!(
            "{} [{}] online={:?} kind={} product={} by={}",
            node.id,
            node.protocol.label(),
            node.online,
            r.kind.tag(),
            r.product.as_deref().unwrap_or("-"),
            r.by.map_or("-", |b| b.label())
        );
        for (k, v) in &node.info {
            println!("    ({k}) {v}");
        }
        let specs = r.values();
        for spec in specs {
            match node.properties.get(&spec.key) {
                Some(p) => match spec.interpret(&p.value) {
                    Ok(v) => println!("    {} = {}  [{spec}]", spec.key, spec.display(&v)),
                    Err(e) => println!("    {} = {}  [{spec}]  MISMATCH: {e}", spec.key, p.value),
                },
                None => println!("    {} —  [{spec}]", spec.key),
            }
        }
        for (k, p) in &node.properties {
            if !specs.iter().any(|s| &s.key == k) {
                let tag = if specs.is_empty() {
                    ""
                } else {
                    "  (not in model)"
                };
                println!("    {k} = {}{tag}", p.value);
            }
        }
    }
    Ok(())
}
