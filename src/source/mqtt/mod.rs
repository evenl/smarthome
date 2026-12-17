//! The MQTT source: subscribes to everything on a broker and recognizes
//! Zigbee2MQTT, Tasmota, Shelly and plain topics.

mod topics;

use std::time::Duration;

use anyhow::{Result, bail};
use rumqttc::{AsyncClient, Event, MqttOptions, Packet, QoS};
use serde::Deserialize;

use super::{NodeUpdate, Source, SourceCommand, SourceEvent, SourceSender};
use crate::node::{Protocol, Value};
use crate::payload;
use crate::protocol::ConnStatus;
use topics::Route;

/// Largest packet accepted; Zigbee2MQTT's device list can be big.
const MAX_PACKET: usize = 4 * 1024 * 1024;
const RETRY_DELAY: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MqttConfig {
    /// Name of the source (default "mqtt").
    pub name: Option<String>,
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    /// Must be unique on the broker; a random one is used when not set.
    pub client_id: Option<String>,
    pub username: Option<String>,
    pub password: Option<String>,
    /// Base topic used by Zigbee2MQTT.
    #[serde(default = "default_z2m_base")]
    pub zigbee2mqtt_base: String,
}

fn default_port() -> u16 {
    1883
}

pub(crate) fn default_z2m_base() -> String {
    "zigbee2mqtt".into()
}

impl MqttConfig {
    pub fn validate(&self) -> Result<()> {
        if self.host.trim().is_empty() {
            bail!("host must not be empty");
        }
        if self.password.is_some() && self.username.is_none() {
            bail!("password is set but username is missing");
        }
        Ok(())
    }
}

pub struct MqttSource {
    cfg: MqttConfig,
}

impl MqttSource {
    pub fn new(cfg: MqttConfig) -> Self {
        Self { cfg }
    }
}

impl Source for MqttSource {
    fn kind(&self) -> &'static str {
        "mqtt"
    }

    fn address(&self) -> String {
        format!("{}:{}", self.cfg.host, self.cfg.port)
    }

    /// Connects, subscribes to all topics and reports every message.
    /// Reconnects automatically.
    fn start(
        self: Box<Self>,
        events: SourceSender,
        mut commands: tokio::sync::mpsc::UnboundedReceiver<SourceCommand>,
    ) {
        let cfg = self.cfg;
        let client_id = cfg.client_id.clone().unwrap_or_else(random_client_id);
        let mut opts = MqttOptions::new(client_id, &cfg.host, cfg.port);
        opts.set_keep_alive(Duration::from_secs(30));
        opts.set_max_packet_size(MAX_PACKET, MAX_PACKET);
        if let Some(user) = &cfg.username {
            opts.set_credentials(user, cfg.password.clone().unwrap_or_default());
        }
        let (client, mut eventloop) = AsyncClient::new(opts, 64);

        // Commands go out on their own task; the client queues them while
        // the connection is down (a full queue drops them, reported).
        let sender = client.clone();
        tokio::spawn(async move {
            while let Some(command) = commands.recv().await {
                match command {
                    SourceCommand::Publish { topic, payload } => {
                        if let Err(e) = sender.try_publish(&topic, QoS::AtLeastOnce, false, payload)
                        {
                            eprintln!("Can't publish to {topic}: {e}");
                        }
                    }
                }
            }
        });

        tokio::spawn(async move {
            loop {
                let event = match eventloop.poll().await {
                    Ok(Event::Incoming(Packet::ConnAck(_))) => Some(SourceEvent::Status(
                        match client.try_subscribe("#", QoS::AtMostOnce) {
                            Ok(()) => ConnStatus::Connected,
                            Err(e) => ConnStatus::Disconnected(format!("subscribe failed: {e}")),
                        },
                    )),
                    Ok(Event::Incoming(Packet::Publish(p))) => Some(SourceEvent::Received(
                        translate(&p.topic, &p.payload, &cfg.zigbee2mqtt_base),
                    )),
                    Ok(_) => None,
                    Err(e) => {
                        let status = SourceEvent::Status(ConnStatus::Disconnected(e.to_string()));
                        if !events.send(status).await {
                            break;
                        }
                        tokio::time::sleep(RETRY_DELAY).await;
                        None
                    }
                };
                if let Some(event) = event
                    && !events.send(event).await
                {
                    break;
                }
            }
        });
    }
}

/// A client ID unique to this run, so two running instances (or the daemon
/// and `harvest_dump`) don't disconnect each other. Max 23 chars per MQTT 3.1.1.
fn random_client_id() -> String {
    use std::hash::{BuildHasher, RandomState};
    let n = RandomState::new().hash_one(std::process::id()) as u32;
    format!("smarthome-{n:08x}")
}

/// What one MQTT message says about devices.
pub fn translate(topic: &str, payload: &[u8], z2m_base: &str) -> Vec<NodeUpdate> {
    match topics::route(topic, z2m_base) {
        Route::Ignore => Vec::new(),
        Route::Z2mDevices => z2m_devices(payload),
        Route::TasmotaConfig => tasmota_config(payload).into_iter().collect(),
        Route::Node(r) => {
            let mut update = NodeUpdate::new(r.id, r.name, r.protocol);
            update.origin = Some(topic.to_string());
            if r.availability {
                let state = availability_state(payload);
                update.online = parse_online(&state);
                update.values.push((r.key, Value::Text(state)));
            } else {
                update.values = payload::parse(payload, &r.key);
            }
            update.info = shelly_identity(&update);
            vec![update]
        }
    }
}

/// Zigbee2MQTT's device list (`<base>/bridge/devices`).
fn z2m_devices(payload: &[u8]) -> Vec<NodeUpdate> {
    let Ok(list) = serde_json::from_slice::<Vec<serde_json::Value>>(payload) else {
        return Vec::new();
    };
    let mut updates = Vec::new();
    for dev in list {
        if dev["type"] == "Coordinator" {
            continue;
        }
        let Some(name) = dev["friendly_name"].as_str() else {
            continue;
        };
        let mut update = NodeUpdate::new(
            format!("z2m:{name}"),
            name.to_string(),
            Protocol::Zigbee2mqtt,
        );
        let fields = [
            ("ieee_address", &dev["ieee_address"]),
            ("type", &dev["type"]),
            ("vendor", &dev["definition"]["vendor"]),
            ("model", &dev["definition"]["model"]),
            ("description", &dev["definition"]["description"]),
        ];
        for (key, value) in fields {
            if let Some(s) = value.as_str() {
                update.info.push((key.to_string(), s.to_string()));
            }
        }
        updates.push(update);
    }
    updates
}

/// Tasmota's discovery config: `t` is the device topic used in tele/stat.
fn tasmota_config(payload: &[u8]) -> Option<NodeUpdate> {
    let cfg = serde_json::from_slice::<serde_json::Value>(payload).ok()?;
    let topic = cfg["t"].as_str()?;
    let mut update = NodeUpdate::new(
        format!("tasmota:{topic}"),
        topic.to_string(),
        Protocol::Tasmota,
    );
    let fields = [
        ("device_name", "dn"),
        ("model", "md"),
        ("ip", "ip"),
        ("hostname", "hn"),
        ("mac", "mac"),
        ("version", "sw"),
    ];
    for (key, field) in fields {
        if let Some(s) = cfg[field].as_str() {
            update.info.push((key.to_string(), s.to_string()));
        }
    }
    Some(update)
}

/// Shelly Gen1 devices publish under `shellies/<model>-<id>`; use that as vendor/model.
fn shelly_identity(update: &NodeUpdate) -> Vec<(String, String)> {
    if update.protocol == Protocol::Plain
        && let Some(rest) = update.name.strip_prefix("shellies/")
        && let Some((model, _id)) = rest.rsplit_once('-')
    {
        return vec![
            ("vendor".into(), "Shelly".into()),
            ("model".into(), model.to_string()),
        ];
    }
    Vec::new()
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

    fn one(topic: &str, payload: &[u8]) -> NodeUpdate {
        let mut updates = translate(topic, payload, "zigbee2mqtt");
        assert_eq!(updates.len(), 1, "{updates:?}");
        updates.remove(0)
    }

    #[test]
    fn messages_become_node_updates() {
        let u = one("tele/plug1/SENSOR", br#"{"ENERGY":{"Power":12}}"#);
        assert_eq!(
            (u.id.as_str(), u.protocol),
            ("tasmota:plug1", Protocol::Tasmota)
        );
        assert_eq!(u.origin.as_deref(), Some("tele/plug1/SENSOR"));
        assert_eq!(u.values, vec![("ENERGY.Power".into(), Value::Number(12.0))]);
        assert_eq!(u.online, None);

        let u = one("tele/plug1/LWT", b"Online");
        assert_eq!(u.online, Some(true));
        assert_eq!(u.values, vec![("LWT".into(), Value::Text("Online".into()))]);
        let u = one("zigbee2mqtt/lamp/availability", br#"{"state":"offline"}"#);
        assert_eq!((u.id.as_str(), u.online), ("z2m:lamp", Some(false)));

        let u = one("home/sensor1/temp", b"21.5");
        assert_eq!(u.id, "plain:home/sensor1");
        assert_eq!(u.values, vec![("temp".into(), Value::Number(21.5))]);
        assert!(translate("cmnd/plug1/POWER", b"ON", "zigbee2mqtt").is_empty());
    }

    #[test]
    fn z2m_device_list_describes_devices() {
        let list = br#"[
            {"type":"Coordinator","friendly_name":"Coordinator","ieee_address":"0x0"},
            {"type":"Router","friendly_name":"kitchen/lamp","ieee_address":"0x1",
             "definition":{"vendor":"IKEA","model":"LED1545G12","description":"bulb"}}
        ]"#;
        let u = one("zigbee2mqtt/bridge/devices", list);
        assert_eq!(u.id, "z2m:kitchen/lamp");
        assert_eq!(u.origin, None, "a description, not a sign of life");
        assert!(u.info.contains(&("vendor".into(), "IKEA".into())));
        assert!(u.info.contains(&("model".into(), "LED1545G12".into())));
    }

    #[test]
    fn tasmota_config_describes_the_device() {
        let u = one(
            "tasmota/discovery/C4DD572BA657/config",
            br#"{"t":"tasmota_2BA657","md":"Sonoff iFan03","ip":"192.168.1.5"}"#,
        );
        assert_eq!(u.id, "tasmota:tasmota_2BA657");
        assert!(u.info.contains(&("model".into(), "Sonoff iFan03".into())));
    }

    #[test]
    fn shelly_model_comes_from_the_topic() {
        let u = one("shellies/shellyplug-s-ABC123/relay/0", b"on");
        assert_eq!(u.id, "plain:shellies/shellyplug-s-ABC123");
        assert_eq!(
            u.info,
            vec![
                ("vendor".into(), "Shelly".into()),
                ("model".into(), "shellyplug-s".into())
            ]
        );
    }

    #[test]
    fn config_is_checked() {
        let cfg = |s: &str| toml::from_str::<MqttConfig>(s).unwrap();
        assert!(cfg("host = \"h\"").validate().is_ok());
        assert_eq!(cfg("host = \"h\"").zigbee2mqtt_base, "zigbee2mqtt");
        assert!(cfg("host = \" \"").validate().is_err());
        assert!(cfg("host = \"h\"\npassword = \"p\"").validate().is_err());
    }
}
