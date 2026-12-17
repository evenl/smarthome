//! Maps MQTT topics to the node (device) they belong to.

use crate::node::Protocol;

#[derive(Debug, PartialEq)]
pub enum Route {
    /// Commands and bridge internals that don't describe a device's state.
    Ignore,
    /// `<z2m base>/bridge/devices`: the Zigbee2MQTT device list.
    Z2mDevices,
    /// `tasmota/discovery/<mac>/config`: a Tasmota device announcing itself.
    TasmotaConfig,
    Node(NodeRoute),
}

#[derive(Debug, PartialEq)]
pub struct NodeRoute {
    pub id: String,
    pub name: String,
    pub protocol: Protocol,
    /// The part of the topic after the node, used as key for plain payloads.
    pub key: String,
    /// The message reports online/offline status.
    pub availability: bool,
}

pub fn route(topic: &str, z2m_base: &str) -> Route {
    let parts: Vec<&str> = topic.split('/').filter(|p| !p.is_empty()).collect();
    let Some(&first) = parts.first() else {
        return Route::Ignore;
    };
    let last = *parts.last().unwrap();

    // Tasmota discovery: tasmota/discovery/<mac>/config (other subtopics are not useful here).
    if parts.len() >= 2 && first == "tasmota" && parts[1] == "discovery" {
        return if parts.len() == 4 && last == "config" {
            Route::TasmotaConfig
        } else {
            Route::Ignore
        };
    }

    // Zigbee2MQTT: <base>/<friendly name>[/availability]
    if first == z2m_base {
        if parts.len() < 2 {
            return Route::Ignore;
        }
        if parts[1] == "bridge" {
            return if parts.len() == 3 && parts[2] == "devices" {
                Route::Z2mDevices
            } else {
                Route::Ignore
            };
        }
        if parts.len() > 2 && matches!(last, "set" | "get") {
            return Route::Ignore;
        }
        let availability = parts.len() > 2 && last == "availability";
        let end = if availability {
            parts.len() - 1
        } else {
            parts.len()
        };
        let name = parts[1..end].join("/");
        return Route::Node(NodeRoute {
            id: format!("z2m:{name}"),
            name,
            protocol: Protocol::Zigbee2mqtt,
            key: if availability {
                "availability".into()
            } else {
                String::new()
            },
            availability,
        });
    }

    // Tasmota: tele/<topic>/<key>, stat/<topic>/<key>; cmnd/... are commands.
    if matches!(first, "tele" | "stat" | "cmnd") && parts.len() >= 3 {
        if first == "cmnd" {
            return Route::Ignore;
        }
        let name = parts[1].to_string();
        let key = parts[2..].join("/");
        return Route::Node(NodeRoute {
            id: format!("tasmota:{name}"),
            name,
            protocol: Protocol::Tasmota,
            availability: first == "tele" && key == "LWT",
            key,
        });
    }

    // Anything else: the node is the first two topic levels.
    let n = parts.len().min(2);
    let name = parts[..n].join("/");
    Route::Node(NodeRoute {
        id: format!("plain:{name}"),
        name,
        protocol: Protocol::Plain,
        key: parts[n..].join("/"),
        availability: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(topic: &str) -> NodeRoute {
        match route(topic, "zigbee2mqtt") {
            Route::Node(n) => n,
            other => panic!("{topic}: expected node, got {other:?}"),
        }
    }

    #[test]
    fn z2m_state_topic() {
        let n = node("zigbee2mqtt/living_lamp");
        assert_eq!(n.id, "z2m:living_lamp");
        assert_eq!(n.protocol, Protocol::Zigbee2mqtt);
        assert_eq!(n.key, "");
        assert!(!n.availability);
    }

    #[test]
    fn z2m_names_with_slashes_and_availability() {
        let n = node("zigbee2mqtt/kitchen/lamp/availability");
        assert_eq!(n.name, "kitchen/lamp");
        assert!(n.availability);
        assert_eq!(node("zigbee2mqtt/kitchen/lamp").id, "z2m:kitchen/lamp");
    }

    #[test]
    fn z2m_bridge_and_commands() {
        assert_eq!(
            route("zigbee2mqtt/bridge/devices", "zigbee2mqtt"),
            Route::Z2mDevices
        );
        assert_eq!(
            route("zigbee2mqtt/bridge/state", "zigbee2mqtt"),
            Route::Ignore
        );
        assert_eq!(route("zigbee2mqtt/lamp/set", "zigbee2mqtt"), Route::Ignore);
    }

    #[test]
    fn tasmota_topics() {
        let n = node("tele/plug1/SENSOR");
        assert_eq!(n.id, "tasmota:plug1");
        assert_eq!(n.key, "SENSOR");
        assert!(node("tele/plug1/LWT").availability);
        assert_eq!(node("stat/plug1/POWER").key, "POWER");
        assert_eq!(route("cmnd/plug1/POWER", "zigbee2mqtt"), Route::Ignore);
        assert_eq!(
            route("tasmota/discovery/C4DD572BA657/config", "zigbee2mqtt"),
            Route::TasmotaConfig
        );
        assert_eq!(
            route("tasmota/discovery/C4DD572BA657/sensors", "zigbee2mqtt"),
            Route::Ignore
        );
    }

    #[test]
    fn generic_topics() {
        let n = node("home/sensor1/temp");
        assert_eq!(n.id, "plain:home/sensor1");
        assert_eq!(n.key, "temp");
        let n = node("weather");
        assert_eq!(n.id, "plain:weather");
        assert_eq!(n.key, "");
        assert_eq!(node("/home/a/b/c").key, "b/c");
    }
}
