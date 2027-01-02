//! TeslaMate (a logger for Tesla cars): `teslamate/[<namespace>/]cars/<id>/<value>`.
//! Each car is a device, `teslamate:<id>` (`teslamate:<namespace>/<id>`).
//! What describes the car (its name, model, VIN, software version) goes in
//! its info, the rest are values; `location` and `active_route` are JSON.

use super::{Detector, update};
use crate::node::Protocol;
#[cfg(test)]
use crate::node::Value;
use crate::payload;
use crate::source::NodeUpdate;

/// The catalog entry for TeslaMate's cars (see `catalog.toml`).
pub const VENDOR: &str = "Tesla";
pub const MODEL: &str = "TeslaMate";

/// Topics that describe the car, kept in its info (shown in its details).
const INFO: [&str; 8] = [
    "display_name",
    "vin",
    "model",
    "trim_badging",
    "exterior_color",
    "wheel_type",
    "spoiler_type",
    "version",
];

pub struct Teslamate;

impl Detector for Teslamate {
    fn name(&self) -> &'static str {
        "teslamate"
    }

    fn translate(
        &mut self,
        topic: &str,
        parts: &[&str],
        payload: &[u8],
    ) -> Option<Vec<NodeUpdate>> {
        if parts[0] != "teslamate" {
            return None;
        }
        // teslamate/cars/<id>/<value> or teslamate/<namespace>/cars/<id>/<value>
        let (car, key) = match parts {
            [_, "cars", id, key] => (id.to_string(), *key),
            [_, namespace, "cars", id, key] => (format!("{namespace}/{id}"), *key),
            _ => return Some(Vec::new()),
        };
        let mut u = update(
            format!("teslamate:{car}"),
            format!("Tesla {car}"),
            Protocol::Teslamate,
            topic,
        );
        u.info = vec![
            ("vendor".into(), VENDOR.into()),
            ("model".into(), MODEL.into()),
        ];
        let text = String::from_utf8_lossy(payload).trim().to_string();
        if INFO.contains(&key) {
            if text.is_empty() {
                return Some(vec![u]);
            }
            let info = match key {
                // "3", "Y", ... → "Model Y"; "Cybertruck" as it is.
                "model" if text.len() == 1 => ("car".to_string(), format!("Model {text}")),
                "model" => ("car".to_string(), text),
                "version" => ("software".to_string(), text),
                _ => (key.to_string(), text),
            };
            u.info.push(info);
            return Some(vec![u]);
        }
        // Online while TeslaMate can log the car, whatever the car does: a
        // car Tesla can't reach (state "offline") is no fault of the device.
        if key == "healthy" {
            u.online = match text.as_str() {
                "true" => Some(true),
                "false" => Some(false),
                _ => None,
            };
        }
        u.values = match key {
            // {"latitude": …, "longitude": …} → location.latitude, …
            "location" | "active_route" => payload::parse_under(payload, key),
            _ => payload::parse(payload, key),
        };
        Some(vec![u])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(topic: &str, payload: &str) -> NodeUpdate {
        let parts: Vec<&str> = topic.split('/').filter(|p| !p.is_empty()).collect();
        let mut u = Teslamate
            .translate(topic, &parts, payload.as_bytes())
            .unwrap();
        assert_eq!(u.len(), 1, "{u:?}");
        u.remove(0)
    }

    fn info<'a>(u: &'a NodeUpdate, key: &str) -> Option<&'a str> {
        u.info
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    #[test]
    fn a_car_is_a_device_with_values_and_info() {
        let u = one("teslamate/cars/1/battery_level", "88");
        assert_eq!(u.id, "teslamate:1");
        assert_eq!(u.protocol, Protocol::Teslamate);
        assert_eq!(u.origin.as_deref(), Some("teslamate/cars/1/battery_level"));
        assert_eq!(
            u.values,
            vec![("battery_level".into(), Value::Number(88.0))]
        );
        assert_eq!(info(&u, "vendor"), Some("Tesla"));
        assert_eq!(info(&u, "model"), Some("TeslaMate"));

        let u = one("teslamate/cars/1/plugged_in", "true");
        assert_eq!(u.values, vec![("plugged_in".into(), Value::Bool(true))]);
        let u = one("teslamate/cars/1/charging_state", "Charging");
        assert_eq!(
            u.values,
            vec![("charging_state".into(), Value::Text("Charging".into()))]
        );
        let u = one("teslamate/cars/1/geofence", "🏡 Home");
        assert_eq!(
            u.values,
            vec![("geofence".into(), Value::Text("🏡 Home".into()))]
        );

        // Empty: the car has no value now (speed while parked).
        let u = one("teslamate/cars/1/speed", "");
        assert_eq!(u.values, vec![("speed".into(), Value::Null)]);

        // What describes the car is info, not values.
        let u = one("teslamate/cars/1/display_name", "Blue Thunder");
        assert!(u.values.is_empty());
        assert_eq!(info(&u, "display_name"), Some("Blue Thunder"));
        assert_eq!(
            info(&one("teslamate/cars/1/model", "Y"), "car"),
            Some("Model Y")
        );
        assert_eq!(
            info(&one("teslamate/cars/1/model", "Cybertruck"), "car"),
            Some("Cybertruck")
        );
        assert_eq!(
            info(&one("teslamate/cars/1/version", "2026.44.1"), "software"),
            Some("2026.44.1")
        );
        assert_eq!(one("teslamate/cars/1/vin", "").info.len(), 2);
    }

    #[test]
    fn healthy_says_whether_it_is_online() {
        assert_eq!(one("teslamate/cars/1/healthy", "true").online, Some(true));
        assert_eq!(one("teslamate/cars/1/healthy", "false").online, Some(false));
        assert_eq!(one("teslamate/cars/1/healthy", "").online, None);
        // The car's state is only a value: unreachable isn't offline.
        let u = one("teslamate/cars/1/state", "offline");
        assert_eq!(u.online, None);
        assert_eq!(
            u.values,
            vec![("state".into(), Value::Text("offline".into()))]
        );
        assert_eq!(one("teslamate/cars/1/battery_level", "50").online, None);
    }

    #[test]
    fn json_topics_are_split_and_namespaces_kept() {
        let u = one(
            "teslamate/cars/2/location",
            r#"{"latitude": 59.91, "longitude": 10.75}"#,
        );
        assert_eq!(u.id, "teslamate:2");
        assert_eq!(
            u.values,
            vec![
                ("location.latitude".into(), Value::Number(59.91)),
                ("location.longitude".into(), Value::Number(10.75)),
            ]
        );
        let u = one(
            "teslamate/cars/1/active_route",
            r#"{"destination": "Home", "minutes_to_arrival": 23.5, "location": {"latitude": 1.0, "longitude": 2.0}, "error": null}"#,
        );
        assert!(u.values.contains(&(
            "active_route.destination".into(),
            Value::Text("Home".into())
        )));
        assert!(u.values.contains(&(
            "active_route.minutes_to_arrival".into(),
            Value::Number(23.5)
        )));
        assert!(
            u.values
                .contains(&("active_route.location.latitude".into(), Value::Number(1.0)))
        );

        let u = one("teslamate/account_0/cars/1/battery_level", "70");
        assert_eq!(u.id, "teslamate:account_0/1");
        // Other topics under teslamate/ aren't a car's.
        let parts = ["teslamate", "something"];
        assert_eq!(
            Teslamate.translate("teslamate/something", &parts, b"x"),
            Some(vec![])
        );
        assert_eq!(Teslamate.translate("home/x", &["home", "x"], b"x"), None);
    }
}
