//! Discovered devices ("nodes") and their key/value properties.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::catalog::Recognition;

/// How a device's messages are laid out on its source (the transport, e.g.
/// an MQTT broker). These are the conventions of MQTT sources.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    /// Zigbee devices published by Zigbee2MQTT (`zigbee2mqtt/...`).
    Zigbee2mqtt,
    /// Tasmota firmware (`tele/...`, `stat/...`).
    Tasmota,
    /// Shelly devices (`shellies/<model>-<id>/...`, `<model>-<id>/...`).
    Shelly,
    /// Any other topics: the device is the first two topic levels.
    Plain,
    /// A weather forecast from MET Norway.
    Metno,
    /// A Tesla car, from TeslaMate (`teslamate/cars/<id>/...`).
    Teslamate,
}

impl Protocol {
    /// The full name, as in `devices.toml`.
    pub fn name(self) -> &'static str {
        match self {
            Protocol::Zigbee2mqtt => "zigbee2mqtt",
            Protocol::Tasmota => "tasmota",
            Protocol::Shelly => "shelly",
            Protocol::Plain => "plain",
            Protocol::Metno => "metno",
            Protocol::Teslamate => "teslamate",
        }
    }

    /// The short name shown in lists, also the prefix of device IDs.
    pub fn label(self) -> &'static str {
        match self {
            Protocol::Zigbee2mqtt => "z2m",
            Protocol::Tasmota => "tasmota",
            Protocol::Shelly => "shelly",
            Protocol::Plain => "plain",
            Protocol::Metno => "metno",
            Protocol::Teslamate => "teslamate",
        }
    }
}

/// A typed property value parsed from an MQTT payload.
/// On the wire a plain JSON number, bool, string or null.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Value {
    Number(f64),
    Bool(bool),
    Text(String),
    Null,
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Number(n) if n.fract() == 0.0 && n.abs() < 1e15 => write!(f, "{}", *n as i64),
            Value::Number(n) => write!(f, "{n}"),
            Value::Bool(b) => write!(f, "{b}"),
            Value::Text(s) => write!(f, "{s}"),
            Value::Null => write!(f, "null"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Property {
    pub value: Value,
    pub topic: String,
    /// Unix time in ms.
    pub updated_at: i64,
    /// Read back from the history at start, not reported since.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub restored: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Node {
    pub id: String,
    pub name: String,
    pub protocol: Protocol,
    /// Name of the data source it came from, e.g. "mqtt".
    #[serde(default)]
    pub source: String,
    /// Where its data came from: MQTT topics, URLs, ...
    pub topics: BTreeSet<String>,
    /// Unix time in ms.
    pub last_seen: i64,
    /// When the device last sent values itself (unix ms): not availability,
    /// descriptions or retained messages. `None` until it does after start.
    #[serde(default)]
    pub last_report: Option<i64>,
    /// `None` when the device has not reported availability.
    pub online: Option<bool>,
    /// Static information such as model and vendor.
    pub info: BTreeMap<String, String>,
    pub properties: BTreeMap<String, Property>,
    /// What kind of device this is, from the catalog.
    pub recognition: Recognition,
}

impl Node {
    pub fn new(id: String, name: String, protocol: Protocol) -> Self {
        Self {
            id,
            name,
            protocol,
            source: String::new(),
            topics: BTreeSet::new(),
            last_seen: crate::history::now_ms(),
            last_report: None,
            online: None,
            info: BTreeMap::new(),
            properties: BTreeMap::new(),
            recognition: Recognition::default(),
        }
    }

    pub fn set(&mut self, key: String, value: Value, topic: &str, now: i64) {
        self.properties.insert(
            key,
            Property {
                value,
                topic: topic.to_string(),
                updated_at: now,
                restored: false,
            },
        );
    }
}
