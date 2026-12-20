//! Persistence of the user's locations, selected devices and battery
//! monitors (`devices.toml`).

use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::node::Protocol;

/// Identifies a location for good: devices refer to their location by it,
/// so renaming a location doesn't touch its devices.
pub type LocationId = u32;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedDevice {
    pub id: String,
    pub name: String,
    /// How its messages are laid out, e.g. `zigbee2mqtt`.
    pub protocol: Protocol,
    /// The data source (`[[source]]` in the config) it comes from, by name;
    /// kept up to date when the device is seen.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source: String,
    /// Name chosen by the user, e.g. "Hallway motion".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub friendly_name: Option<String>,
    /// The location the device is in, by ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<LocationId>,
}

/// A place devices can be put in, e.g. "Kitchen" or "Garage".
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Location {
    pub id: LocationId,
    pub name: String,
}

/// Everything in `devices.toml`.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Saved {
    #[serde(default, rename = "location")]
    pub locations: Vec<Location>,
    #[serde(default, rename = "device")]
    pub devices: Vec<SavedDevice>,
    #[serde(default, rename = "battery")]
    pub batteries: Vec<crate::battery::BatteryMonitor>,
}

impl SavedDevice {
    /// The friendly name, or the discovered name if none is set.
    pub fn display_name(&self) -> &str {
        self.friendly_name.as_deref().unwrap_or(&self.name)
    }
}

/// The next free location ID.
pub fn next_location_id(locations: &[Location]) -> LocationId {
    locations.iter().map(|l| l.id).max().unwrap_or(0) + 1
}

/// `devices.toml` as written by any version: locations may lack an ID
/// (older files, or added by hand), and devices may name their location
/// instead of giving its ID.
#[derive(Deserialize)]
struct RawSaved {
    #[serde(default, rename = "location")]
    locations: Vec<RawLocation>,
    #[serde(default, rename = "device")]
    devices: Vec<RawDevice>,
    #[serde(default, rename = "battery")]
    batteries: Vec<crate::battery::BatteryMonitor>,
}

#[derive(Deserialize)]
struct RawLocation {
    id: Option<LocationId>,
    name: String,
}

#[derive(Deserialize)]
struct RawDevice {
    id: String,
    name: String,
    protocol: Option<Protocol>,
    /// What `protocol` was called before.
    backend: Option<Protocol>,
    #[serde(default)]
    source: String,
    #[serde(default)]
    friendly_name: Option<String>,
    #[serde(default)]
    location: Option<LocationRef>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum LocationRef {
    Id(LocationId),
    Name(String),
}

/// Reads `devices.toml` text. Also says whether it was in an older form
/// (locations without IDs or by name, `backend` for `protocol`, `mqtt:`
/// device IDs), so it can be written back upgraded.
pub fn parse(text: &str) -> Result<(Saved, bool), String> {
    let raw: RawSaved = toml::from_str(text).map_err(|e| e.message().to_string())?;
    let mut upgraded = false;
    let mut locations: Vec<Location> = Vec::new();
    // Locations with an ID first, so new IDs don't clash with them.
    for l in &raw.locations {
        if let Some(id) = l.id {
            if locations.iter().any(|x| x.id == id) {
                return Err(format!("two locations have id {id}"));
            }
            locations.push(Location {
                id,
                name: l.name.clone(),
            });
        }
    }
    for l in &raw.locations {
        if l.id.is_none() {
            upgraded = true;
            let id = next_location_id(&locations);
            locations.push(Location {
                id,
                name: l.name.clone(),
            });
        }
    }
    // Keep the file's order.
    let order = |l: &Location| raw.locations.iter().position(|r| r.name == l.name);
    locations.sort_by_key(order);
    let mut devices = Vec::new();
    // Devices of plain MQTT topics had IDs starting with "mqtt:"; Shellys
    // were plain devices before they got a protocol of their own.
    let new_id = |id: &str| {
        if let Some(rest) = id.strip_prefix("mqtt:") {
            return Some(
                shelly_name(rest)
                    .map_or_else(|| format!("plain:{rest}"), |name| format!("shelly:{name}")),
            );
        }
        let rest = id.strip_prefix("plain:")?;
        shelly_name(rest).map(|name| format!("shelly:{name}"))
    };
    let mut batteries = raw.batteries;
    for b in &mut batteries {
        if let Some(id) = new_id(&b.device_id) {
            b.device_id = id;
            upgraded = true;
        }
    }
    for d in raw.devices {
        let protocol = match (d.protocol, d.backend) {
            (Some(p), _) => p,
            (None, Some(p)) => {
                upgraded = true;
                p
            }
            (None, None) => return Err(format!("device {} has no protocol", d.id)),
        };
        let (id, protocol, name) = match new_id(&d.id) {
            Some(id) => {
                upgraded = true;
                match id.strip_prefix("shelly:") {
                    // Its name was the topic it came from.
                    Some(name) => (
                        id.clone(),
                        Protocol::Shelly,
                        shelly_name(&d.name).unwrap_or(name).to_string(),
                    ),
                    None => (id, protocol, d.name),
                }
            }
            None => (d.id, protocol, d.name),
        };
        let location = match d.location {
            None => None,
            Some(LocationRef::Id(location_id)) => {
                if !locations.iter().any(|l| l.id == location_id) {
                    return Err(format!(
                        "device {} is in location {location_id}, which doesn't exist",
                        id
                    ));
                }
                Some(location_id)
            }
            Some(LocationRef::Name(name)) => {
                upgraded = true;
                let name = name.trim().to_string();
                let found = locations
                    .iter()
                    .find(|l| l.name.eq_ignore_ascii_case(&name))
                    .map(|l| l.id);
                match found {
                    Some(id) => Some(id),
                    None if name.is_empty() => None,
                    // A location only named by a device: create it.
                    None => {
                        let id = next_location_id(&locations);
                        locations.push(Location { id, name });
                        Some(id)
                    }
                }
            }
        };
        devices.push(SavedDevice {
            id,
            name,
            protocol,
            source: d.source,
            friendly_name: d.friendly_name,
            location,
        });
    }
    let saved = Saved {
        locations,
        devices,
        batteries,
    };
    Ok((saved, upgraded))
}

/// The Shelly of a plain device name: `shellies/<model>-<id>` (Gen1) or
/// `<model>-<12 hex digits>` (Gen2 and later) gives `<model>-<id>`.
fn shelly_name(name: &str) -> Option<&str> {
    match name.strip_prefix("shellies/") {
        Some(rest) if rest.contains('-') && !rest.contains('/') => Some(rest),
        Some(_) => None,
        None => crate::source::mqtt::detect::is_shelly_gen2(name).then_some(name),
    }
}

/// Reads `devices.toml`. One in an older form is upgraded in place; the
/// original is kept as `devices.toml.bak`.
pub fn load(path: &Path) -> Result<Saved> {
    if !path.exists() {
        return Ok(Saved::default());
    }
    let text =
        fs::read_to_string(path).with_context(|| format!("could not read {}", path.display()))?;
    let (saved, upgraded) =
        parse(&text).map_err(|e| anyhow::anyhow!("invalid {}: {e}", path.display()))?;
    if upgraded {
        let backup = path.with_extension("toml.bak");
        fs::copy(path, &backup).with_context(|| format!("could not write {}", backup.display()))?;
        save(path, &saved)?;
        eprintln!(
            "Converted {} to the current format (the old file is {})",
            path.display(),
            backup.display()
        );
    }
    Ok(saved)
}

pub fn save(path: &Path, saved: &Saved) -> Result<()> {
    let text = format!(
        "# Locations and devices selected in smarthome. This file is rewritten by the program.\n\n{}",
        toml::to_string_pretty(saved)?
    );
    // Write to a temporary file first so a crash never leaves a half-written file.
    let tmp = path.with_extension("toml.tmp");
    fs::write(&tmp, text).with_context(|| format!("could not write {}", tmp.display()))?;
    fs::rename(&tmp, path).with_context(|| format!("could not write {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_and_load_roundtrip() {
        let dir = std::env::temp_dir().join(format!("smarthome-store-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("devices.toml");
        assert_eq!(load(&path).unwrap(), Saved::default());

        let devices = vec![
            SavedDevice {
                id: "tasmota:plug1".into(),
                name: "plug1".into(),
                protocol: Protocol::Tasmota,
                source: "home broker".into(),
                friendly_name: Some("Kitchen plug".into()),
                location: Some(3),
            },
            SavedDevice {
                id: "z2m:kitchen/lamp".into(),
                name: "kitchen/lamp".into(),
                protocol: Protocol::Zigbee2mqtt,
                source: String::new(),
                friendly_name: None,
                location: None,
            },
        ];
        let saved = Saved {
            locations: vec![Location {
                id: 3,
                name: "Kitchen".into(),
            }],
            devices,
            batteries: vec![crate::battery::BatteryMonitor {
                device_id: "z2m:kitchen/lamp".into(),
                key: "voltage".into(),
                profile: "CR2032 (mV)".into(),
                notify_below: None,
            }],
        };
        save(&path, &saved).unwrap();
        assert_eq!(load(&path).unwrap(), saved);
        // Monitors from before profiles existed load without one.
        fs::write(
            &path,
            "[[battery]]\ndevice_id = \"a\"\nkey = \"voltage\"\nmin = 1\nmax = 2\n",
        )
        .unwrap();
        assert_eq!(load(&path).unwrap().batteries[0].profile, "");
        // Files from before locations existed still load.
        fs::write(
            &path,
            "[[device]]\nid = \"a\"\nname = \"a\"\nbackend = \"generic\"\n",
        )
        .unwrap();
        assert_eq!(load(&path).unwrap().devices[0].location, None);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn locations_by_name_are_given_ids() {
        let dir = std::env::temp_dir().join(format!("smarthome-store-ids-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("devices.toml");
        let old = r#"
            [[location]]
            name = "Kitchen"

            [[location]]
            name = "Hall"

            [[device]]
            id = "a"
            name = "a"
            backend = "generic"
            location = "hall"

            [[device]]
            id = "b"
            name = "b"
            backend = "generic"
            location = "Garage"
        "#;
        fs::write(&path, old).unwrap();
        let saved = load(&path).unwrap();
        let names: Vec<(LocationId, &str)> = saved
            .locations
            .iter()
            .map(|l| (l.id, l.name.as_str()))
            .collect();
        assert_eq!(names, [(1, "Kitchen"), (2, "Hall"), (3, "Garage")]);
        assert_eq!(saved.devices[0].location, Some(2), "found ignoring case");
        assert_eq!(saved.devices[1].location, Some(3), "created");
        // Written back with IDs; the old file is kept.
        assert_eq!(
            fs::read_to_string(path.with_extension("toml.bak")).unwrap(),
            old
        );
        let text = fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("id = 2") && text.contains("location = 2"),
            "{text}"
        );
        assert_eq!(parse(&text).unwrap(), (saved, false));

        // A location added by hand without an ID gets the next one.
        let (saved, upgraded) =
            parse("[[location]]\nid = 4\nname = \"A\"\n[[location]]\nname = \"B\"\n").unwrap();
        assert!(upgraded);
        assert_eq!(saved.locations[1].id, 5);
        // Mistakes are reported.
        let two = "[[location]]\nid = 1\nname = \"A\"\n[[location]]\nid = 1\nname = \"B\"\n";
        assert!(parse(two).unwrap_err().contains("two locations"));
        let missing = "[[device]]\nid = \"a\"\nname = \"a\"\nbackend = \"generic\"\nlocation = 9\n";
        assert!(parse(missing).unwrap_err().contains("doesn't exist"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn old_device_entries_are_converted() {
        let old = r#"
            [[device]]
            id = "mqtt:home/a"
            name = "home/a"
            backend = "generic"

            [[device]]
            id = "z2m:0x01"
            name = "0x01"
            backend = "zigbee2mqtt"

            [[battery]]
            device_id = "mqtt:home/a"
            key = "battery"
            profile = "Percent"

            [[battery]]
            device_id = "z2m:0x01"
            key = "voltage"
            profile = "CR2032 (mV)"
        "#;
        let (saved, upgraded) = parse(old).unwrap();
        assert!(upgraded);
        let devices: Vec<(&str, Protocol)> = saved
            .devices
            .iter()
            .map(|d| (d.id.as_str(), d.protocol))
            .collect();
        assert_eq!(
            devices,
            [
                ("plain:home/a", Protocol::Plain),
                ("z2m:0x01", Protocol::Zigbee2mqtt)
            ]
        );
        let monitors: Vec<&str> = saved
            .batteries
            .iter()
            .map(|b| b.device_id.as_str())
            .collect();
        assert_eq!(monitors, ["plain:home/a", "z2m:0x01"]);
        // Written back in the new form, which loads as is.
        let text = toml::to_string_pretty(&saved).unwrap();
        assert!(
            text.contains("protocol = \"plain\"") && !text.contains("backend"),
            "{text}"
        );
        assert_eq!(parse(&text).unwrap(), (saved, false));
        let none = "[[device]]\nid = \"a\"\nname = \"a\"\n";
        assert!(parse(none).unwrap_err().contains("no protocol"));
    }

    #[test]
    fn shellys_get_their_own_protocol() {
        let old = r#"
            [[location]]
            id = 1
            name = "Hall"

            [[device]]
            id = "plain:shellies/shellydimmer2-D8BFC019E304"
            name = "shellies/shellydimmer2-D8BFC019E304"
            protocol = "plain"
            friendly_name = "Dimmer"
            location = 1

            [[device]]
            id = "plain:shellydimmerg3-dcb4d9c25114"
            name = "shellydimmerg3-dcb4d9c25114"
            protocol = "plain"

            [[device]]
            id = "mqtt:shellies/shelly1-5BA810"
            name = "shellies/shelly1-5BA810"
            backend = "generic"

            [[device]]
            id = "plain:shellies/announce"
            name = "shellies/announce"
            protocol = "plain"

            [[battery]]
            device_id = "plain:shellies/shellyht-ABC123"
            key = "battery"
            profile = "Percent"
        "#;
        let (saved, upgraded) = parse(old).unwrap();
        assert!(upgraded);
        let devices: Vec<(&str, &str, Protocol)> = saved
            .devices
            .iter()
            .map(|d| (d.id.as_str(), d.name.as_str(), d.protocol))
            .collect();
        assert_eq!(
            devices,
            [
                (
                    "shelly:shellydimmer2-D8BFC019E304",
                    "shellydimmer2-D8BFC019E304",
                    Protocol::Shelly
                ),
                (
                    "shelly:shellydimmerg3-dcb4d9c25114",
                    "shellydimmerg3-dcb4d9c25114",
                    Protocol::Shelly
                ),
                ("shelly:shelly1-5BA810", "shelly1-5BA810", Protocol::Shelly),
                (
                    "plain:shellies/announce",
                    "shellies/announce",
                    Protocol::Plain
                ),
            ]
        );
        assert_eq!(saved.devices[0].friendly_name.as_deref(), Some("Dimmer"));
        assert_eq!(saved.devices[0].location, Some(1));
        assert_eq!(saved.batteries[0].device_id, "shelly:shellyht-ABC123");
        let text = toml::to_string_pretty(&saved).unwrap();
        assert_eq!(parse(&text).unwrap(), (saved, false));
    }
}
