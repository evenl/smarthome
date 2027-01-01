//! Detectors: each one knows how one family of devices lays out its MQTT
//! topics, and turns their messages into node updates.
//!
//! The detectors are asked in a fixed order; the first that claims a topic
//! handles it. `plain` comes last and claims everything that's left.
//!
//! # Adding a detector
//!
//! 1. Write a type implementing [`Detector`] in a new module here.
//! 2. Add its name to [`NAMES`] and create it in [`Detectors::new`], before
//!    `plain`.
//! 3. If its devices are a new [`Protocol`], add that too: it's the prefix of
//!    their IDs and is saved in `devices.toml`.

mod plain;
mod shelly;
mod tasmota;
mod teslamate;
mod z2m;

use anyhow::{Result, bail};

use super::super::NodeUpdate;
use crate::node::Protocol;

pub use shelly::is_shelly_gen2;

/// The detectors, in the order they are asked.
pub const NAMES: [&str; 5] = ["zigbee2mqtt", "tasmota", "shelly", "teslamate", "plain"];

/// An MQTT message a detector wants to send (to ask devices who they are).
#[derive(Debug, Clone, PartialEq)]
pub struct Publish {
    pub topic: String,
    pub payload: String,
}

pub trait Detector: Send {
    fn name(&self) -> &'static str;

    /// What a message says about devices: `None` if the topic isn't this
    /// detector's (the next one is asked), `Some(vec![])` if it is but says
    /// nothing about a device's state (a command, a reply), or is held back
    /// until the detector knows more.
    fn translate(&mut self, topic: &str, parts: &[&str], payload: &[u8])
    -> Option<Vec<NodeUpdate>>;

    /// The connection is (re)established: messages to send now.
    fn connected(&mut self) -> Vec<Publish> {
        Vec::new()
    }

    /// Messages to send, asked for while translating.
    fn outbox(&mut self) -> Vec<Publish> {
        Vec::new()
    }

    /// Messages held back that turned out not to be this detector's; they are
    /// passed on to the detectors after it.
    fn released(&mut self) -> Vec<(String, Vec<u8>)> {
        Vec::new()
    }
}

pub struct Detectors(Vec<Box<dyn Detector>>);

impl Detectors {
    /// The detectors named in `enabled` (all of them if `None`), in the
    /// order of [`NAMES`]. `generic` is accepted for `plain`.
    pub fn new(enabled: Option<&[String]>, z2m_base: &str) -> Result<Self> {
        let wanted = |name: &str| {
            enabled.is_none_or(|list| {
                list.iter()
                    .any(|n| n == name || (name == "plain" && n == "generic"))
            })
        };
        if let Some(list) = enabled {
            for n in list {
                if !NAMES.contains(&n.as_str()) && n != "generic" {
                    bail!("unknown detector {n:?}; known are {}", NAMES.join(", "));
                }
            }
        }
        let mut all: Vec<Box<dyn Detector>> = Vec::new();
        if wanted("zigbee2mqtt") {
            all.push(Box::new(z2m::Zigbee2mqtt::new(z2m_base)));
        }
        if wanted("tasmota") {
            all.push(Box::new(tasmota::Tasmota));
        }
        if wanted("shelly") {
            all.push(Box::new(shelly::Shelly::new()));
        }
        if wanted("teslamate") {
            all.push(Box::new(teslamate::Teslamate));
        }
        if wanted("plain") {
            all.push(Box::new(plain::Plain));
        }
        Ok(Self(all))
    }

    pub fn names(&self) -> Vec<&'static str> {
        self.0.iter().map(|d| d.name()).collect()
    }

    /// What one MQTT message says about devices (with any held-back
    /// messages that are now passed on).
    pub fn translate(&mut self, topic: &str, payload: &[u8]) -> Vec<NodeUpdate> {
        let mut out = Vec::new();
        for i in 0..self.0.len() {
            for (topic, payload) in self.0[i].released() {
                out.extend(self.route(&topic, &payload, i + 1));
            }
        }
        out.extend(self.route(topic, payload, 0));
        out
    }

    /// Asks the detectors from `first` on.
    fn route(&mut self, topic: &str, payload: &[u8], first: usize) -> Vec<NodeUpdate> {
        let parts: Vec<&str> = topic.split('/').filter(|p| !p.is_empty()).collect();
        if parts.is_empty() {
            return Vec::new();
        }
        self.0
            .iter_mut()
            .skip(first)
            .find_map(|d| d.translate(topic, &parts, payload))
            .unwrap_or_default()
    }

    /// The connection is (re)established: what to send now.
    pub fn connected(&mut self) -> Vec<Publish> {
        self.0.iter_mut().flat_map(|d| d.connected()).collect()
    }

    /// What the detectors want to send after the last message.
    pub fn outbox(&mut self) -> Vec<Publish> {
        self.0.iter_mut().flat_map(|d| d.outbox()).collect()
    }
}

/// An update from the message on `topic`.
fn update(id: String, name: String, protocol: Protocol, topic: &str) -> NodeUpdate {
    let mut update = NodeUpdate::new(id, name, protocol);
    update.origin = Some(topic.to_string());
    update
}

/// Availability payloads are either plain (`Online`) or JSON (`{"state":"online"}`).
fn availability_state(payload: &[u8]) -> String {
    let text = String::from_utf8_lossy(payload).trim().to_string();
    serde_json::from_str::<serde_json::Value>(&text)
        .ok()
        .and_then(|v| v["state"].as_str().map(str::to_string))
        .unwrap_or(text)
}

fn parse_online(state: &str) -> Option<bool> {
    if state.eq_ignore_ascii_case("online") {
        Some(true)
    } else if state.eq_ignore_ascii_case("offline") {
        Some(false)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detectors_can_be_chosen() {
        let names = |list: Option<&[&str]>| {
            let list: Option<Vec<String>> = list.map(|l| l.iter().map(|s| s.to_string()).collect());
            Detectors::new(list.as_deref(), "zigbee2mqtt").map(|d| d.names())
        };
        assert_eq!(names(None).unwrap(), NAMES);
        // Always in the fixed order; "generic" means plain.
        assert_eq!(
            names(Some(&["generic", "shelly"])).unwrap(),
            ["shelly", "plain"]
        );
        assert!(names(Some(&["hue"])).is_err());
    }

    #[test]
    fn the_first_detector_that_claims_a_topic_wins() {
        let mut all = Detectors::new(None, "zigbee2mqtt").unwrap();
        let mut id = |topic: &str| all.translate(topic, b"1").first().map(|u| u.id.clone());
        assert_eq!(id("zigbee2mqtt/lamp").as_deref(), Some("z2m:lamp"));
        assert_eq!(id("tele/plug/STATE").as_deref(), Some("tasmota:plug"));
        assert_eq!(
            id("shellies/shelly1-ABC123/relay/0").as_deref(),
            Some("shelly:shelly1-ABC123")
        );
        assert_eq!(
            id("teslamate/cars/1/battery_level").as_deref(),
            Some("teslamate:1")
        );
        assert_eq!(id("home/a/b").as_deref(), Some("plain:home/a"));
        assert_eq!(id("/"), None);

        // Without the Shelly detector, its topics are plain ones.
        let mut some = Detectors::new(Some(&["plain".into()]), "zigbee2mqtt").unwrap();
        let u = some.translate("shellies/shelly1-ABC123/relay/0", b"on");
        assert_eq!(u[0].id, "plain:shellies/shelly1-ABC123");
    }

    #[test]
    fn held_messages_go_to_the_next_detectors() {
        let mut d = Detectors(vec![
            Box::new(shelly::Shelly::holding_for(std::time::Duration::ZERO)),
            Box::new(plain::Plain),
        ]);
        // Might be a Shelly with its own prefix: held, and the device asked.
        assert!(d.translate("home/sensor/online", b"true").is_empty());
        let asked = d.outbox();
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0].topic, "home/sensor/rpc");
        // No answer in time: with the next message (here our own question,
        // back from the broker, which isn't a value), it's passed on.
        let u = d.translate(&asked[0].topic, asked[0].payload.as_bytes());
        let ids: Vec<&str> = u.iter().map(|u| u.id.as_str()).collect();
        assert_eq!(ids, ["plain:home/sensor"]);
        assert_eq!(
            u[0].values,
            vec![("online".into(), crate::node::Value::Bool(true))]
        );
        assert_eq!(d.translate("home/other/x", b"1")[0].id, "plain:home/other");
        // Asked once per connection.
        assert!(!d.translate("home/sensor/online", b"false").is_empty());
        assert!(d.outbox().is_empty());
    }
}
