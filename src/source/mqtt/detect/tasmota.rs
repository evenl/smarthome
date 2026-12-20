//! Tasmota firmware: `tele/<topic>/<key>`, `stat/<topic>/<key>` and the
//! discovery config `tasmota/discovery/<mac>/config`; `cmnd/...` are commands.

use super::{Detector, availability_state, parse_online, update};
use crate::node::{Protocol, Value};
use crate::payload;
use crate::source::NodeUpdate;

pub struct Tasmota;

impl Detector for Tasmota {
    fn name(&self) -> &'static str {
        "tasmota"
    }

    fn translate(
        &mut self,
        topic: &str,
        parts: &[&str],
        payload: &[u8],
    ) -> Option<Vec<NodeUpdate>> {
        let first = parts[0];
        // Discovery: only the config says something useful.
        if first == "tasmota" && parts.get(1) == Some(&"discovery") {
            return Some(if parts.len() == 4 && parts[3] == "config" {
                config(payload).into_iter().collect()
            } else {
                Vec::new()
            });
        }
        if !matches!(first, "tele" | "stat" | "cmnd") || parts.len() < 3 {
            return None;
        }
        if first == "cmnd" {
            return Some(Vec::new());
        }
        let name = parts[1].to_string();
        let key = parts[2..].join("/");
        let mut u = update(format!("tasmota:{name}"), name, Protocol::Tasmota, topic);
        if first == "tele" && key == "LWT" {
            let state = availability_state(payload);
            u.online = parse_online(&state);
            u.values.push((key, Value::Text(state)));
        } else {
            u.values = payload::parse(payload, &key);
        }
        Some(vec![u])
    }
}

/// Tasmota's discovery config: `t` is the device topic used in tele/stat.
fn config(payload: &[u8]) -> Option<NodeUpdate> {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn tr(topic: &str, payload: &[u8]) -> Option<Vec<NodeUpdate>> {
        let parts: Vec<&str> = topic.split('/').filter(|p| !p.is_empty()).collect();
        Tasmota.translate(topic, &parts, payload)
    }

    #[test]
    fn tele_and_stat() {
        let u = tr("tele/plug1/SENSOR", br#"{"ENERGY":{"Power":12}}"#)
            .unwrap()
            .remove(0);
        assert_eq!(
            (u.id.as_str(), u.protocol),
            ("tasmota:plug1", Protocol::Tasmota)
        );
        assert_eq!(u.origin.as_deref(), Some("tele/plug1/SENSOR"));
        assert_eq!(u.values, vec![("ENERGY.Power".into(), Value::Number(12.0))]);
        assert_eq!(u.online, None);
        let u = tr("stat/plug1/POWER", b"ON").unwrap().remove(0);
        assert_eq!(u.values, vec![("POWER".into(), Value::Text("ON".into()))]);
    }

    #[test]
    fn lwt_is_availability() {
        let u = tr("tele/plug1/LWT", b"Online").unwrap().remove(0);
        assert_eq!(u.online, Some(true));
        assert_eq!(u.values, vec![("LWT".into(), Value::Text("Online".into()))]);
    }

    #[test]
    fn commands_and_other_topics() {
        assert_eq!(tr("cmnd/plug1/POWER", b"ON"), Some(vec![]));
        assert_eq!(
            tr("tasmota/discovery/C4DD572BA657/sensors", b"{}"),
            Some(vec![])
        );
        assert_eq!(tr("tele/plug1", b"x"), None);
        assert_eq!(tr("home/a/b", b"x"), None);
    }

    #[test]
    fn discovery_config_describes_the_device() {
        let u = tr(
            "tasmota/discovery/C4DD572BA657/config",
            br#"{"t":"tasmota_2BA657","md":"Sonoff iFan03","ip":"192.168.1.5"}"#,
        )
        .unwrap()
        .remove(0);
        assert_eq!(u.id, "tasmota:tasmota_2BA657");
        assert_eq!(u.origin, None, "a description, not a sign of life");
        assert!(u.info.contains(&("model".into(), "Sonoff iFan03".into())));
    }
}
