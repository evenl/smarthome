//! Persistence of the user's locations, selected devices and monitors
//! (`devices.toml`).

use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::node::Protocol;

/// Identifies a location for good: devices refer to their location by it,
/// so renaming a location doesn't touch its devices.
pub type LocationId = u32;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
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
    /// The vendor and model it reported, so it is recognized (units, types)
    /// from the start, before its source says so again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vendor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

/// A place devices can be put in, e.g. "Kitchen" or "Garage".
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Location {
    pub id: LocationId,
    pub name: String,
}

/// Everything in `devices.toml`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Saved {
    #[serde(default, rename = "location")]
    pub locations: Vec<Location>,
    #[serde(default, rename = "device")]
    pub devices: Vec<SavedDevice>,
    #[serde(default, rename = "monitor")]
    pub monitors: Vec<crate::monitor::Monitor>,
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

/// Reads `devices.toml` text, and checks that location IDs are unique and
/// that devices are in locations that exist.
pub fn parse(text: &str) -> Result<Saved, String> {
    let saved: Saved = toml::from_str(text).map_err(|e| e.message().to_string())?;
    for (i, l) in saved.locations.iter().enumerate() {
        if saved.locations[..i].iter().any(|x| x.id == l.id) {
            return Err(format!("two locations have id {}", l.id));
        }
    }
    for d in &saved.devices {
        if let Some(id) = d.location
            && !saved.locations.iter().any(|l| l.id == id)
        {
            return Err(format!(
                "device {} is in location {id}, which doesn't exist",
                d.id
            ));
        }
    }
    Ok(saved)
}

/// Reads `devices.toml`; none yet is empty.
pub fn load(path: &Path) -> Result<Saved> {
    if !path.exists() {
        return Ok(Saved::default());
    }
    let text =
        fs::read_to_string(path).with_context(|| format!("could not read {}", path.display()))?;
    parse(&text).map_err(|e| anyhow::anyhow!("invalid {}: {e}", path.display()))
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
                vendor: None,
                model: Some("Sonoff S31".into()),
            },
            SavedDevice {
                id: "z2m:kitchen/lamp".into(),
                name: "kitchen/lamp".into(),
                protocol: Protocol::Zigbee2mqtt,
                source: String::new(),
                friendly_name: None,
                location: None,
                vendor: Some("Aqara".into()),
                model: Some("WXKG11LM".into()),
            },
        ];
        let saved = Saved {
            locations: vec![Location {
                id: 3,
                name: "Kitchen".into(),
            }],
            devices,
            monitors: vec![crate::monitor::Monitor::battery(
                "z2m:kitchen/lamp",
                "voltage",
                "CR2032 (mV)",
                Some(20.0),
            )],
        };
        save(&path, &saved).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("[[monitor]]") && text.contains("threshold = 20.0"),
            "{text}"
        );
        assert_eq!(load(&path).unwrap(), saved);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn mistakes_are_reported() {
        let two = "[[location]]\nid = 1\nname = \"A\"\n[[location]]\nid = 1\nname = \"B\"\n";
        assert!(parse(two).unwrap_err().contains("two locations"));
        let missing = "[[device]]\nid = \"a\"\nname = \"a\"\nprotocol = \"plain\"\nlocation = 9\n";
        assert!(parse(missing).unwrap_err().contains("doesn't exist"));
        // Old forms are no longer read.
        let old = "[[device]]\nid = \"a\"\nname = \"a\"\nbackend = \"plain\"\n";
        assert!(parse(old).is_err());
        let old = "[[location]]\nname = \"A\"\n";
        assert!(parse(old).is_err());
        let old = "[[battery]]\ndevice_id = \"a\"\nkey = \"battery\"\n";
        assert!(parse(old).is_err());
        let old = "[[monitor]]\ndevice_id = \"a\"\nkey = \"battery\"\nnotify_below = 20\n";
        assert!(parse(old).is_err());
    }
}
