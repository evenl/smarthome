//! The MQTT source: subscribes to everything on a broker and hands each
//! message to the detectors (Zigbee2MQTT, Tasmota, Shelly, plain).

pub mod detect;

use std::time::Duration;

use anyhow::{Result, bail};
use rumqttc::{AsyncClient, Event, MqttOptions, Packet, QoS};
use serde::Deserialize;

use super::{Source, SourceCommand, SourceEvent, SourceSender};
use crate::protocol::ConnStatus;
use detect::Detectors;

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
    /// The detectors to use (default all): zigbee2mqtt, tasmota, shelly, plain.
    pub detectors: Option<Vec<String>>,
}

fn default_port() -> u16 {
    1883
}

fn default_z2m_base() -> String {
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
        self.detectors()?;
        Ok(())
    }

    pub fn detectors(&self) -> Result<Detectors> {
        Detectors::new(self.detectors.as_deref(), &self.zigbee2mqtt_base)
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
        let mut detectors = match cfg.detectors() {
            Ok(d) => d,
            Err(e) => {
                eprintln!("MQTT source: {e}; using all detectors");
                Detectors::new(None, &cfg.zigbee2mqtt_base).expect("all detectors")
            }
        };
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
                    Ok(Event::Incoming(Packet::ConnAck(_))) => {
                        let status = match client.try_subscribe("#", QoS::AtMostOnce) {
                            Ok(()) => ConnStatus::Connected,
                            Err(e) => ConnStatus::Disconnected(format!("subscribe failed: {e}")),
                        };
                        send_all(&client, detectors.connected());
                        Some(SourceEvent::Status(status))
                    }
                    Ok(Event::Incoming(Packet::Publish(p))) => {
                        let mut updates = detectors.translate(&p.topic, &p.payload);
                        for u in &mut updates {
                            u.retained = p.retain;
                        }
                        send_all(&client, detectors.outbox());
                        Some(SourceEvent::Received(updates))
                    }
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

/// Sends what the detectors want to send (questions to devices).
fn send_all(client: &AsyncClient, messages: Vec<detect::Publish>) {
    for m in messages {
        if let Err(e) = client.try_publish(&m.topic, QoS::AtMostOnce, false, m.payload) {
            eprintln!("Can't publish to {}: {e}", m.topic);
        }
    }
}

/// A client ID unique to this run, so two running instances (or the daemon
/// and `harvest_dump`) don't disconnect each other. Max 23 chars per MQTT 3.1.1.
fn random_client_id() -> String {
    use std::hash::{BuildHasher, RandomState};
    let n = RandomState::new().hash_one(std::process::id()) as u32;
    format!("smarthome-{n:08x}")
}

/// What one MQTT message says about devices, with all detectors.
#[cfg(test)]
pub fn translate(topic: &str, payload: &[u8], z2m_base: &str) -> Vec<super::NodeUpdate> {
    Detectors::new(None, z2m_base)
        .unwrap()
        .translate(topic, payload)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_is_checked() {
        let cfg = |s: &str| toml::from_str::<MqttConfig>(s).unwrap();
        assert!(cfg("host = \"h\"").validate().is_ok());
        assert_eq!(cfg("host = \"h\"").zigbee2mqtt_base, "zigbee2mqtt");
        assert!(cfg("host = \" \"").validate().is_err());
        assert!(cfg("host = \"h\"\npassword = \"p\"").validate().is_err());
        assert!(
            cfg("host = \"h\"\ndetectors = [\"shelly\", \"generic\"]")
                .validate()
                .is_ok()
        );
        let e = cfg("host = \"h\"\ndetectors = [\"hue\"]")
            .validate()
            .unwrap_err();
        assert!(e.to_string().contains("unknown detector \"hue\""), "{e}");
    }
}
