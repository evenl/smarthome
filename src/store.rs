//! Persistence of the user's locations, selected devices and monitors
//! (`devices.toml`).

use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::node::Protocol;

/// Identifies a location: devices, and the cards of scripts
/// (`location: "kitchen"`), refer to their location by it, so renaming a
/// location doesn't touch them. Letters, digits, `_` and `-` (see
/// [`crate::ids`]), unique ignoring case.
pub type LocationId = String;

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

/// An ID for a new location named `name`, free among `locations`.
pub fn new_location_id(locations: &[Location], name: &str) -> LocationId {
    crate::ids::suggested_unique(name, "location", locations.iter().map(|l| l.id.as_str()))
}

/// Reads `devices.toml` text, and checks that location IDs are valid and
/// unique and that devices are in locations that exist.
pub fn parse(text: &str) -> Result<Saved, String> {
    let saved: Saved = toml::from_str(text).map_err(|e| e.message().to_string())?;
    for (i, l) in saved.locations.iter().enumerate() {
        if !crate::ids::valid(&l.id) {
            return Err(format!(
                "location \"{}\": the id {:?} should use letters, digits, _ and -",
                l.name, l.id
            ));
        }
        if saved.locations[..i]
            .iter()
            .any(|x| x.id.eq_ignore_ascii_case(&l.id))
        {
            return Err(format!("two locations have id {:?}", l.id));
        }
    }
    for d in &saved.devices {
        if let Some(id) = &d.location
            && !saved.locations.iter().any(|l| &l.id == id)
        {
            return Err(format!(
                "device {} is in location {id:?}, which doesn't exist",
                d.id
            ));
        }
    }
    Ok(saved)
}

/// Locations numbered as they were before they had IDs (`id = 3`) get IDs
/// made from their names, and their devices follow. The text as it should
/// be now and what changed (`Bad 1.etg → bad_1_etg`), or `None` if nothing
/// needed to.
pub fn convert_numbered(text: &str) -> Result<Option<(String, Vec<String>)>, String> {
    let mut table: toml::Table = text
        .parse()
        .map_err(|e: toml::de::Error| e.message().to_string())?;
    let mut numbers: Vec<(i64, String)> = Vec::new();
    let mut given: Vec<String> = Vec::new();
    let mut changed = Vec::new();
    if let Some(toml::Value::Array(locations)) = table.get_mut("location") {
        // IDs already given are kept.
        for l in locations.iter() {
            if let Some(toml::Value::String(id)) = l.get("id") {
                given.push(id.clone());
            }
        }
        for l in locations.iter_mut() {
            let Some(toml::Value::Integer(n)) = l.get("id").cloned() else {
                continue;
            };
            let name = l
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let id =
                crate::ids::suggested_unique(&name, "location", given.iter().map(String::as_str));
            l.as_table_mut()
                .unwrap()
                .insert("id".into(), toml::Value::String(id.clone()));
            changed.push(format!("{name} → {id}"));
            given.push(id.clone());
            numbers.push((n, id));
        }
    }
    if numbers.is_empty() {
        return Ok(None);
    }
    if let Some(toml::Value::Array(devices)) = table.get_mut("device") {
        for d in devices.iter_mut() {
            if let Some(toml::Value::Integer(n)) = d.get("location").cloned()
                && let Some((_, id)) = numbers.iter().find(|(m, _)| *m == n)
            {
                d.as_table_mut()
                    .unwrap()
                    .insert("location".into(), toml::Value::String(id.clone()));
            }
        }
    }
    Ok(Some((
        toml::to_string(&table).map_err(|e| e.to_string())?,
        changed,
    )))
}

/// Reads `devices.toml`; none yet is empty. Numbered locations are given
/// IDs first (see [`convert_numbered`]), the file as it was kept as
/// `devices.toml.bak`; what changed is returned, to be logged.
pub fn load(path: &Path) -> Result<(Saved, Vec<String>)> {
    if !path.exists() {
        return Ok((Saved::default(), Vec::new()));
    }
    let text =
        fs::read_to_string(path).with_context(|| format!("could not read {}", path.display()))?;
    let invalid = |e: String| anyhow::anyhow!("invalid {}: {e}", path.display());
    let Some((converted, changed)) = convert_numbered(&text).map_err(invalid)? else {
        return Ok((parse(&text).map_err(invalid)?, Vec::new()));
    };
    let saved = parse(&converted).map_err(invalid)?;
    let backup = path.with_extension("toml.bak");
    fs::copy(path, &backup).with_context(|| format!("could not write {}", backup.display()))?;
    save(path, &saved)?;
    Ok((saved, changed))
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
        assert_eq!(load(&path).unwrap(), (Saved::default(), vec![]));

        let devices = vec![
            SavedDevice {
                id: "tasmota:plug1".into(),
                name: "plug1".into(),
                protocol: Protocol::Tasmota,
                source: "home broker".into(),
                friendly_name: Some("Kitchen plug".into()),
                location: Some("kitchen".into()),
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
                id: "kitchen".into(),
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
        assert_eq!(load(&path).unwrap(), (saved, vec![]));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn numbered_locations_get_ids_from_their_names() {
        let dir = std::env::temp_dir().join(format!("smarthome-store-ids-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("devices.toml");
        let old = "# comment\n[[location]]\nid = 1\nname = \"Bad 1.etg\"\n\n\
                   [[location]]\nid = 2\nname = \"Kjøkken\"\n\n\
                   [[location]]\nid = 3\nname = \"Bad 1 etg\"\n\n\
                   [[device]]\nid = \"a\"\nname = \"a\"\nprotocol = \"plain\"\nlocation = 2\n\n\
                   [[device]]\nid = \"b\"\nname = \"b\"\nprotocol = \"plain\"\n";
        fs::write(&path, old).unwrap();
        let (saved, changed) = load(&path).unwrap();
        assert_eq!(
            changed,
            [
                "Bad 1.etg → bad_1_etg",
                "Kjøkken → kjokken",
                "Bad 1 etg → bad_1_etg_2"
            ]
        );
        let ids: Vec<&str> = saved.locations.iter().map(|l| l.id.as_str()).collect();
        assert_eq!(ids, ["bad_1_etg", "kjokken", "bad_1_etg_2"]);
        assert_eq!(saved.devices[0].location.as_deref(), Some("kjokken"));
        assert_eq!(saved.devices[1].location, None);
        // The old file is kept, the new one written; read again, it's as it is.
        assert_eq!(
            fs::read_to_string(dir.join("devices.toml.bak")).unwrap(),
            old
        );
        assert_eq!(load(&path).unwrap(), (saved, vec![]));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn mistakes_are_reported() {
        let two =
            "[[location]]\nid = \"a\"\nname = \"A\"\n[[location]]\nid = \"A\"\nname = \"B\"\n";
        assert!(parse(two).unwrap_err().contains("two locations"));
        let bad = "[[location]]\nid = \"a b\"\nname = \"A\"\n";
        assert!(parse(bad).unwrap_err().contains("letters, digits"));
        let missing =
            "[[device]]\nid = \"a\"\nname = \"a\"\nprotocol = \"plain\"\nlocation = \"x\"\n";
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
