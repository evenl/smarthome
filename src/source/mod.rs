//! Data sources: where device data comes from.
//!
//! A source connects to something (an MQTT broker, MET Norway's forecast
//! API; other systems later), and turns what it receives into [`NodeUpdate`]s: "this
//! device reported these values". The hub doesn't know what kind of source an
//! update came from.
//!
//! # Adding a source
//!
//! 1. Write a type implementing [`Source`] in a new module here (see `mqtt`).
//!    Its task sends [`SourceEvent`]s: its connection status, and the updates
//!    from each message or poll.
//! 2. Add a variant to [`SourceConfig`] with its settings.
//! 3. Create it in [`build`].
//!
//! Node IDs must be unique across sources, so give them a prefix of their own
//! (like `z2m:` or `tasmota:`).

pub mod metno;
pub mod mqtt;

use serde::Deserialize;
use tokio::sync::mpsc;

use crate::node::{Protocol, Value};
use crate::protocol::ConnStatus;

/// One `[[source]]` entry of the config.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum SourceConfig {
    Mqtt(mqtt::MqttConfig),
    /// Weather forecasts from MET Norway.
    Metno(metno::MetnoConfig),
}

/// What a source reports to the hub.
#[derive(Debug, Clone, PartialEq)]
pub enum SourceEvent {
    Status(ConnStatus),
    /// The updates from one received message or poll (possibly none).
    Received(Vec<NodeUpdate>),
}

/// New information about one device. The hub creates the node if it's new
/// and merges the rest into it.
#[derive(Debug, Clone, PartialEq)]
pub struct NodeUpdate {
    /// Unique across sources, e.g. `z2m:kitchen_lamp`.
    pub id: String,
    /// The name the device has in its own system.
    pub name: String,
    pub protocol: Protocol,
    /// Where the data came from, e.g. the MQTT topic. `None` for
    /// descriptions (device lists) that don't mean the device was seen.
    pub origin: Option<String>,
    /// Static information: `vendor` and `model` (used to look up the device
    /// in the catalog), `description`, `ip`, ...
    pub info: Vec<(String, String)>,
    /// Online/offline, if the update says.
    pub online: Option<bool>,
    pub values: Vec<(String, Value)>,
    /// Kept by the broker and handed over on connecting (MQTT): not a sign
    /// that the device reported just now.
    pub retained: bool,
}

impl NodeUpdate {
    pub fn new(id: String, name: String, protocol: Protocol) -> Self {
        Self {
            id,
            name,
            protocol,
            origin: None,
            info: Vec::new(),
            online: None,
            values: Vec::new(),
            retained: false,
        }
    }
}

/// What the hub asks a source to do (to control devices).
#[derive(Debug, Clone, PartialEq)]
pub enum SourceCommand {
    /// Publish an MQTT message (not retained).
    Publish { topic: String, payload: Vec<u8> },
}

/// A running source's way to report to the hub.
#[derive(Clone)]
pub struct SourceSender {
    index: usize,
    tx: mpsc::Sender<(usize, SourceEvent)>,
}

impl SourceSender {
    pub fn new(index: usize, tx: mpsc::Sender<(usize, SourceEvent)>) -> Self {
        Self { index, tx }
    }

    /// False when the hub has stopped; the source should stop too.
    pub async fn send(&self, event: SourceEvent) -> bool {
        self.tx.send((self.index, event)).await.is_ok()
    }
}

pub trait Source: Send {
    /// The kind of source, e.g. "mqtt".
    fn kind(&self) -> &'static str;

    /// Where it connects to, for display, e.g. "192.168.1.10:1883".
    fn address(&self) -> String;

    /// Starts the source's background task(s). They run, reconnecting as
    /// needed, until `events` reports that the hub has stopped, and carry
    /// out the hub's `commands`.
    fn start(
        self: Box<Self>,
        events: SourceSender,
        commands: mpsc::UnboundedReceiver<SourceCommand>,
    );
}

/// Creates the source for a config entry.
pub fn build(config: &SourceConfig) -> Box<dyn Source> {
    match config {
        SourceConfig::Mqtt(cfg) => Box::new(mqtt::MqttSource::new(cfg.clone())),
        SourceConfig::Metno(cfg) => Box::new(metno::MetnoSource::new(cfg.clone())),
    }
}

impl SourceConfig {
    /// The default name: the kind of source.
    pub fn kind(&self) -> &'static str {
        match self {
            SourceConfig::Mqtt(_) => "mqtt",
            SourceConfig::Metno(_) => "metno",
        }
    }

    pub fn name(&self) -> Option<&str> {
        match self {
            SourceConfig::Mqtt(c) => c.name.as_deref(),
            SourceConfig::Metno(c) => c.name.as_deref(),
        }
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        match self {
            SourceConfig::Mqtt(c) => c.validate(),
            SourceConfig::Metno(c) => c.validate(),
        }
    }
}
