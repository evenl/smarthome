//! Zigbee2MQTT: `<base>/<friendly name>[/availability]`, and the device list
//! `<base>/bridge/devices`. `.../set` and `.../get` are commands.

use super::{Detector, availability_state, parse_online, update};
use crate::node::{Protocol, Value};
use crate::payload;
use crate::source::NodeUpdate;

pub struct Zigbee2mqtt {
    base: String,
}

impl Zigbee2mqtt {
    pub fn new(base: &str) -> Self {
        Self {
            base: base.to_string(),
        }
    }
}

impl Detector for Zigbee2mqtt {
    fn name(&self) -> &'static str {
        "zigbee2mqtt"
    }

    fn translate(
        &mut self,
        topic: &str,
        parts: &[&str],
        payload: &[u8],
    ) -> Option<Vec<NodeUpdate>> {
        if parts[0] != self.base {
            return None;
        }
        if parts.len() < 2 {
            return Some(Vec::new());
        }
        if parts[1] == "bridge" {
            return Some(if parts.len() == 3 && parts[2] == "devices" {
                devices(&self.base, payload)
            } else {
                Vec::new()
            });
        }
        let last = *parts.last().unwrap();
        if parts.len() > 2 && matches!(last, "set" | "get") {
            return Some(Vec::new());
        }
        let availability = parts.len() > 2 && last == "availability";
        let end = if availability {
            parts.len() - 1
        } else {
            parts.len()
        };
        let name = parts[1..end].join("/");
        let mut u = update(format!("z2m:{name}"), name, Protocol::Zigbee2mqtt, topic);
        if availability {
            let state = availability_state(payload);
            u.online = parse_online(&state);
            u.values.push(("availability".into(), Value::Text(state)));
        } else {
            u.values = payload::parse(payload, "");
        }
        Some(vec![u])
    }
}

/// Zigbee2MQTT's device list (`<base>/bridge/devices`). Each device's
/// topic (`<base>/<friendly name>`) goes in its info as `topic`, so it can
/// be controlled before it has sent anything.
fn devices(base: &str, payload: &[u8]) -> Vec<NodeUpdate> {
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
        update.info.push(("topic".into(), format!("{base}/{name}")));
        updates.push(update);
    }
    updates
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tr(topic: &str, payload: &[u8]) -> Option<Vec<NodeUpdate>> {
        let parts: Vec<&str> = topic.split('/').filter(|p| !p.is_empty()).collect();
        Zigbee2mqtt::new("zigbee2mqtt").translate(topic, &parts, payload)
    }

    fn one(topic: &str, payload: &[u8]) -> NodeUpdate {
        let mut updates = tr(topic, payload).unwrap();
        assert_eq!(updates.len(), 1, "{updates:?}");
        updates.remove(0)
    }

    #[test]
    fn state_topic() {
        let u = one("zigbee2mqtt/living_lamp", br#"{"state":"ON"}"#);
        assert_eq!(u.id, "z2m:living_lamp");
        assert_eq!(u.protocol, Protocol::Zigbee2mqtt);
        assert_eq!(u.values, vec![("state".into(), Value::Text("ON".into()))]);
        assert_eq!(u.online, None);
    }

    #[test]
    fn names_with_slashes_and_availability() {
        let u = one(
            "zigbee2mqtt/kitchen/lamp/availability",
            br#"{"state":"offline"}"#,
        );
        assert_eq!(
            (u.id.as_str(), u.name.as_str()),
            ("z2m:kitchen/lamp", "kitchen/lamp")
        );
        assert_eq!(u.online, Some(false));
        assert_eq!(
            one("zigbee2mqtt/kitchen/lamp", b"{}").id,
            "z2m:kitchen/lamp"
        );
    }

    #[test]
    fn bridge_and_commands() {
        assert_eq!(tr("zigbee2mqtt/bridge/state", b"online"), Some(vec![]));
        assert_eq!(tr("zigbee2mqtt/lamp/set", b"{}"), Some(vec![]));
        assert_eq!(tr("zigbee2mqtt", b"{}"), Some(vec![]));
        assert_eq!(tr("home/lamp", b"{}"), None);
    }

    #[test]
    fn device_list_describes_devices() {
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
    fn another_base() {
        let parts = ["zb", "lamp"];
        let u = Zigbee2mqtt::new("zb")
            .translate("zb/lamp", &parts, b"{}")
            .unwrap();
        assert_eq!(u[0].id, "z2m:lamp");
    }
}
