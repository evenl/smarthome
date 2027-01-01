//! Recognizes what kind of device a node is from its vendor and model.
//!
//! Lookup order:
//! 1. The catalog (built-in `catalog.toml`, plus the user's `catalog.toml`).
//! 2. Keywords in the device description or model (e.g. "Motion sensor").
//! 3. The properties the device reports (e.g. `occupancy` → motion sensor).

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::model::ValueSpec;
use crate::node::Node;

const BUILTIN: &str = include_str!("catalog.toml");

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeviceKind {
    Light,
    Dimmer,
    Switch,
    Plug,
    Fan,
    Motion,
    Climate,
    Contact,
    Remote,
    Repeater,
    Weather,
    Car,
    #[default]
    Unknown,
}

impl DeviceKind {
    /// The name in catalog files, e.g. "motion".
    pub fn tag_name(self) -> &'static str {
        match self {
            DeviceKind::Unknown => "unknown",
            other => other.tag(),
        }
    }

    /// Short tag for lists.
    pub fn tag(self) -> &'static str {
        match self {
            DeviceKind::Light => "light",
            DeviceKind::Dimmer => "dimmer",
            DeviceKind::Switch => "switch",
            DeviceKind::Plug => "plug",
            DeviceKind::Fan => "fan",
            DeviceKind::Motion => "motion",
            DeviceKind::Climate => "climate",
            DeviceKind::Contact => "contact",
            DeviceKind::Remote => "remote",
            DeviceKind::Repeater => "repeater",
            DeviceKind::Weather => "weather",
            DeviceKind::Car => "car",
            DeviceKind::Unknown => "?",
        }
    }
}

impl fmt::Display for DeviceKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            DeviceKind::Light => "Light",
            DeviceKind::Dimmer => "Dimmer",
            DeviceKind::Switch => "Switch / relay",
            DeviceKind::Plug => "Smart plug",
            DeviceKind::Fan => "Fan",
            DeviceKind::Motion => "Motion sensor",
            DeviceKind::Climate => "Temperature / humidity sensor",
            DeviceKind::Contact => "Door / window sensor",
            DeviceKind::Remote => "Remote / button",
            DeviceKind::Repeater => "Repeater",
            DeviceKind::Weather => "Weather forecast",
            DeviceKind::Car => "Car",
            DeviceKind::Unknown => "Unknown",
        })
    }
}

/// How a node's kind was determined.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RecognizedBy {
    Catalog,
    Description,
    Properties,
}

impl RecognizedBy {
    pub fn label(self) -> &'static str {
        match self {
            RecognizedBy::Catalog => "catalog",
            RecognizedBy::Description => "description",
            RecognizedBy::Properties => "properties",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Recognition {
    pub kind: DeviceKind,
    /// Product name from the catalog.
    pub product: Option<String>,
    pub by: Option<RecognizedBy>,
    /// The catalog entry, with the device's modeled values.
    pub model: Option<Arc<DeviceModel>>,
}

/// Keys that say whether a device is online; always recorded.
pub(crate) const AVAILABILITY_KEYS: [&str; 3] = ["availability", "online", "LWT"];

impl Recognition {
    /// Modeled values; empty when the device has no model.
    pub fn values(&self) -> &[ValueSpec] {
        self.model.as_ref().map_or(&[], |m| &m.values)
    }

    /// Whether the value `key` is recorded in history: a device whose model
    /// lists values records those (unless `history = false`), one without
    /// records everything. Online state is always recorded.
    pub fn records(&self, key: &str) -> bool {
        self.not_recorded(key).is_none()
    }

    /// Why the value `key` isn't recorded in history, if it isn't.
    pub fn not_recorded(&self, key: &str) -> Option<String> {
        let values = self.values();
        if values.is_empty() {
            return None;
        }
        match values.iter().find(|v| v.key == key) {
            Some(v) if v.history => None,
            Some(_) => Some(format!(
                "{key} isn't recorded (history = false in the catalog)"
            )),
            None if AVAILABILITY_KEYS.contains(&key) => None,
            None => {
                let model = self.model.as_ref().map_or(String::new(), |m| {
                    format!("{} {}", m.vendor.as_deref().unwrap_or(""), m.model)
                });
                Some(format!(
                    "{key} isn't in the model of {}, so it isn't recorded",
                    model.trim()
                ))
            }
        }
    }
}

/// One `[[device]]` entry of the catalog.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceModel {
    pub vendor: Option<String>,
    pub model: String,
    pub kind: DeviceKind,
    pub name: Option<String>,
    #[serde(default, rename = "value")]
    pub values: Vec<ValueSpec>,
}

impl DeviceModel {
    pub fn value(&self, key: &str) -> Option<&ValueSpec> {
        self.values.iter().find(|v| v.key == key)
    }

    fn validate(&self) -> Result<()> {
        let mut seen = HashSet::new();
        for v in &self.values {
            if !seen.insert(v.key.as_str()) {
                bail!("value `{}` is listed twice", v.key);
            }
            v.validate().with_context(|| format!("value `{}`", v.key))?;
        }
        Ok(())
    }
}

#[derive(Deserialize)]
struct CatalogFile {
    #[serde(default, rename = "device")]
    devices: Vec<DeviceModel>,
}

#[derive(Debug, Clone)]
pub struct Catalog {
    /// Keyed by (lowercase vendor or "", lowercase model).
    entries: HashMap<(String, String), Arc<DeviceModel>>,
}

impl Catalog {
    pub fn builtin() -> Self {
        let mut catalog = Catalog {
            entries: HashMap::new(),
        };
        catalog
            .add(BUILTIN)
            .expect("built-in catalog.toml is valid");
        catalog
    }

    /// The built-in catalog extended (and overridden) by the user's file, if it exists.
    pub fn load(user_path: &Path) -> Result<Self> {
        let mut catalog = Self::builtin();
        if user_path.exists() {
            let text = fs::read_to_string(user_path)
                .with_context(|| format!("could not read {}", user_path.display()))?;
            catalog
                .add(&text)
                .with_context(|| format!("invalid {}", user_path.display()))?;
        }
        Ok(catalog)
    }

    fn add(&mut self, text: &str) -> Result<()> {
        let file: CatalogFile = toml::from_str(text)?;
        for entry in file.devices {
            entry.validate().with_context(|| {
                format!(
                    "device {} {}",
                    entry.vendor.as_deref().unwrap_or("(any vendor)"),
                    entry.model
                )
            })?;
            let key = (
                entry.vendor.as_deref().unwrap_or("").to_lowercase(),
                entry.model.to_lowercase(),
            );
            self.entries.insert(key, Arc::new(entry));
        }
        Ok(())
    }

    /// The built-in catalog with the user's file `text`.
    pub fn load_text(text: &str) -> Result<Self> {
        let mut catalog = Self::builtin();
        catalog.add(text)?;
        Ok(catalog)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn lookup(&self, vendor: &str, model: &str) -> Option<&Arc<DeviceModel>> {
        let model = model.to_lowercase();
        self.entries
            .get(&(vendor.to_lowercase(), model.clone()))
            .or_else(|| self.entries.get(&(String::new(), model)))
    }

    /// Recognizes the node's kind and model.
    pub fn update(&self, node: &mut Node) {
        node.recognition = self.recognize(node);
    }

    pub fn recognize(&self, node: &Node) -> Recognition {
        let vendor = node.info.get("vendor").map(String::as_str).unwrap_or("");
        let model = node.info.get("model").map(String::as_str);

        if let Some(entry) = model.and_then(|m| self.lookup(vendor, m)) {
            return Recognition {
                kind: entry.kind,
                product: entry.name.clone(),
                by: Some(RecognizedBy::Catalog),
                model: Some(entry.clone()),
            };
        }
        let text = [node.info.get("description").map(String::as_str), model]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" ");
        if let Some(kind) = kind_from_text(&text) {
            return Recognition {
                kind,
                product: None,
                by: Some(RecognizedBy::Description),
                model: None,
            };
        }
        if let Some(kind) = kind_from_properties(node) {
            return Recognition {
                kind,
                product: None,
                by: Some(RecognizedBy::Properties),
                model: None,
            };
        }
        Recognition::default()
    }
}

/// Keyword rules, checked in order. A keyword matches at the start of a word,
/// so "led" matches "LED2003G10" but not "controlled".
const KEYWORDS: &[(&[&str], DeviceKind)] = &[
    (&["repeater", "range extender"], DeviceKind::Repeater),
    (&["motion", "occupancy", "presence"], DeviceKind::Motion),
    (&["door", "window", "contact"], DeviceKind::Contact),
    (
        &[
            "temperature",
            "humidity",
            "climate",
            "weather",
            "thermometer",
        ],
        DeviceKind::Climate,
    ),
    (
        &[
            "remote",
            "button",
            "dimmer switch",
            "wireless",
            "scene",
            "rotary",
        ],
        DeviceKind::Remote,
    ),
    (&["plug", "outlet", "socket"], DeviceKind::Plug),
    (&["fan", "ifan"], DeviceKind::Fan),
    (&["dimmer"], DeviceKind::Dimmer),
    (
        &["bulb", "light", "lamp", "led", "spot", "downlight"],
        DeviceKind::Light,
    ),
    (&["switch", "relay"], DeviceKind::Switch),
];

fn kind_from_text(text: &str) -> Option<DeviceKind> {
    let words: Vec<String> = text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect();
    let haystack = format!(" {}", words.join(" "));
    KEYWORDS
        .iter()
        .find(|(keywords, _)| keywords.iter().any(|k| haystack.contains(&format!(" {k}"))))
        .map(|&(_, kind)| kind)
}

fn kind_from_properties(node: &Node) -> Option<DeviceKind> {
    let has = |k: &str| node.properties.contains_key(k);
    if has("occupancy") {
        Some(DeviceKind::Motion)
    } else if has("contact") {
        Some(DeviceKind::Contact)
    } else if has("temperature") && has("humidity") {
        Some(DeviceKind::Climate)
    } else if has("action") {
        Some(DeviceKind::Remote)
    } else if has("brightness") {
        Some(DeviceKind::Light)
    } else if has("relay/0") || has("POWER") || has("POWER1") {
        Some(DeviceKind::Switch)
    } else {
        None
    }
}

/// A guess at a value's spec from what a device sent: its key and type
/// (text "ON"/"OFF" as an on/off with those words).
pub fn guess_spec(key: &str, value: &crate::node::Value) -> Option<ValueSpec> {
    use crate::model::{Access, ValueType};
    use crate::node::Value;
    let mut spec = ValueSpec {
        key: key.to_string(),
        ty: ValueType::Text,
        description: None,
        access: Access::Read,
        unit: None,
        min: None,
        max: None,
        values: None,
        true_value: None,
        false_value: None,
        history: true,
    };
    match value {
        Value::Null => return None,
        Value::Number(_) => spec.ty = ValueType::Number,
        Value::Bool(_) => spec.ty = ValueType::Bool,
        Value::Text(t) if t.eq_ignore_ascii_case("on") || t.eq_ignore_ascii_case("off") => {
            spec.ty = ValueType::Bool;
            spec.true_value = Some("ON".into());
            spec.false_value = Some("OFF".into());
        }
        Value::Text(_) => {}
    }
    Some(spec)
}

/// A value spec as a TOML inline table: `{ key = "battery", type = "number" }`.
fn inline_spec(spec: &ValueSpec) -> String {
    let table = toml::Table::try_from(spec).unwrap_or_default();
    let mut parts = Vec::new();
    // key and type first, the rest in the file's usual order.
    for field in [
        "key",
        "type",
        "unit",
        "min",
        "max",
        "values",
        "true_value",
        "false_value",
        "access",
        "history",
        "description",
    ] {
        let Some(v) = table.get(field) else { continue };
        // Defaults aren't written.
        if (field == "access" && v.as_str() == Some("read"))
            || (field == "history" && v.as_bool() == Some(true))
        {
            continue;
        }
        parts.push(format!("{field} = {v}"));
    }
    format!("{{ {} }}", parts.join(", "))
}

/// A catalog entry as text for the user's `catalog.toml`: `model` with its
/// values, the `guessed` ones marked for checking.
pub fn entry_text(model: &DeviceModel, guessed: &[String], comment: &str) -> String {
    let mut text = format!("\n# {comment}\n[[device]]\n");
    if let Some(vendor) = &model.vendor {
        text.push_str(&format!("vendor = {}\n", toml::Value::from(vendor.clone())));
    }
    text.push_str(&format!(
        "model = {}\n",
        toml::Value::from(model.model.clone())
    ));
    text.push_str(&format!("kind = \"{}\"\n", model.kind.tag_name()));
    if let Some(name) = &model.name {
        text.push_str(&format!("name = {}\n", toml::Value::from(name.clone())));
    }
    text.push_str("value = [\n");
    for spec in &model.values {
        text.push_str(&format!("  {},", inline_spec(spec)));
        if guessed.contains(&spec.key) {
            text.push_str("  # guessed from what the device sent: check the type, unit and range");
        }
        text.push('\n');
    }
    text.push_str("]\n");
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::{Protocol, Value};

    fn node(protocol: Protocol, name: &str, info: &[(&str, &str)]) -> Node {
        let mut n = Node::new(format!("x:{name}"), name.into(), protocol);
        for (k, v) in info {
            n.info.insert(k.to_string(), v.to_string());
        }
        n
    }

    #[test]
    fn builtin_catalog_parses() {
        assert!(Catalog::builtin().len() > 20);
    }

    #[test]
    fn catalog_match_is_case_insensitive() {
        let c = Catalog::builtin();
        let r = c.recognize(&node(
            Protocol::Zigbee2mqtt,
            "a",
            &[("vendor", "aqara"), ("model", "rtcgq11lm")],
        ));
        assert_eq!(r.kind, DeviceKind::Motion);
        assert_eq!(r.product.as_deref(), Some("Aqara motion sensor"));
        assert_eq!(r.by, Some(RecognizedBy::Catalog));
    }

    #[test]
    fn model_only_entries_match_any_vendor() {
        let c = Catalog::builtin();
        let r = c.recognize(&node(Protocol::Tasmota, "t", &[("model", "Sonoff iFan03")]));
        assert_eq!(r.kind, DeviceKind::Fan);
    }

    #[test]
    fn unknown_models_fall_back_to_description() {
        let c = Catalog::builtin();
        let cases = [
            ("Motion sensor", DeviceKind::Motion),
            ("Temperature and humidity sensor", DeviceKind::Climate),
            ("Hue dimmer switch", DeviceKind::Remote),
            ("Wireless mini switch", DeviceKind::Remote),
            ("TRADFRI bulb E27", DeviceKind::Light),
            ("Smart plug", DeviceKind::Plug),
            ("Remote controlled thing", DeviceKind::Remote),
            ("In-wall relay", DeviceKind::Switch),
        ];
        for (desc, kind) in cases {
            let n = node(
                Protocol::Zigbee2mqtt,
                "a",
                &[("vendor", "Acme"), ("model", "X1"), ("description", desc)],
            );
            let r = c.recognize(&n);
            assert_eq!(r.kind, kind, "{desc}");
            assert_eq!(r.by, Some(RecognizedBy::Description));
        }
        assert_eq!(kind_from_text("controlled"), None);
    }

    #[test]
    fn properties_are_last_resort() {
        let c = Catalog::builtin();
        let mut n = node(Protocol::Plain, "home/thing", &[]);
        assert_eq!(c.recognize(&n), Recognition::default());
        n.set("occupancy".into(), Value::Bool(true), "home/thing", 0);
        let r = c.recognize(&n);
        assert_eq!(
            (r.kind, r.by),
            (DeviceKind::Motion, Some(RecognizedBy::Properties))
        );
    }

    #[test]
    fn the_weather_forecast_is_in_the_catalog() {
        let c = Catalog::builtin();
        let mut n = node(
            Protocol::Metno,
            "weather",
            &[("vendor", "MET Norway"), ("model", "Locationforecast 2.0")],
        );
        c.update(&mut n);
        assert_eq!(n.recognition.kind, DeviceKind::Weather);
        // The weather now is recorded, the forecast ahead isn't.
        assert!(n.recognition.records("air_temperature"));
        assert!(n.recognition.records("symbol_code"));
        assert!(!n.recognition.records("+3h.air_temperature"));
        assert!(!n.recognition.records("next_6h.precipitation"));
    }

    #[test]
    fn shelly_models_are_in_the_catalog() {
        let c = Catalog::builtin();
        let mut n = node(
            Protocol::Plain,
            "shellies/shellyplug-s-ABC123",
            &[("vendor", "Shelly"), ("model", "shellyplug-s")],
        );
        c.update(&mut n);
        assert_eq!(n.recognition.kind, DeviceKind::Plug);
        assert_eq!(n.recognition.product.as_deref(), Some("Shelly Plug S"));

        let mut n = node(
            Protocol::Plain,
            "shellydimmerg3-dcb4d9c25114",
            &[("vendor", "Shelly"), ("model", "shellydimmerg3")],
        );
        c.update(&mut n);
        assert_eq!(n.recognition.kind, DeviceKind::Dimmer);
        assert_eq!(n.recognition.product.as_deref(), Some("Shelly Dimmer Gen3"));
    }

    #[test]
    fn user_entries_override_builtin() {
        let mut c = Catalog::builtin();
        c.add("[[device]]\nvendor = \"Aqara\"\nmodel = \"RTCGQ11LM\"\nkind = \"contact\"\n")
            .unwrap();
        let r = c.recognize(&node(
            Protocol::Zigbee2mqtt,
            "a",
            &[("vendor", "Aqara"), ("model", "RTCGQ11LM")],
        ));
        assert_eq!(r.kind, DeviceKind::Contact);
        assert!(r.values().is_empty());
        assert!(
            c.add("[[device]]\nmodel = \"x\"\nkind = \"toaster\"\n")
                .is_err()
        );
    }

    #[test]
    fn device_values_are_modeled() {
        let mut c = Catalog::builtin();
        c.add(
            r#"
            [[device]]
            model = "M1"
            kind = "plug"
            [[device.value]]
            key = "state"
            type = "bool"
            true_value = "ON"
            false_value = "OFF"
            access = "readwrite"
            [[device.value]]
            key = "power"
            type = "number"
            unit = "W"
            "#,
        )
        .unwrap();
        let r = c.recognize(&node(Protocol::Zigbee2mqtt, "a", &[("model", "M1")]));
        assert_eq!(r.values().len(), 2);
        let model = r.model.unwrap();
        assert!(model.value("state").unwrap().access.writable());
        assert_eq!(model.value("power").unwrap().unit.as_deref(), Some("W"));
    }

    #[test]
    fn invalid_models_are_rejected_with_context() {
        let mut c = Catalog::builtin();
        let dup = "[[device]]\nmodel = \"M\"\nkind = \"plug\"\n[[device.value]]\nkey = \"a\"\ntype = \"text\"\n[[device.value]]\nkey = \"a\"\ntype = \"text\"\n";
        let err = format!("{:#}", c.add(dup).unwrap_err());
        assert!(
            err.contains("device (any vendor) M") && err.contains("twice"),
            "{err}"
        );
        let bad = "[[device]]\nmodel = \"M\"\nkind = \"plug\"\n[[device.value]]\nkey = \"a\"\ntype = \"enum\"\n";
        let err = format!("{:#}", c.add(bad).unwrap_err());
        assert!(err.contains("value `a`") && err.contains("values"), "{err}");
    }

    #[test]
    fn builtin_models_have_values() {
        let c = Catalog::builtin();
        let r = c.recognize(&node(
            Protocol::Zigbee2mqtt,
            "a",
            &[("vendor", "Aqara"), ("model", "RTCGQ11LM")],
        ));
        assert!(r.model.unwrap().value("occupancy").is_some());
    }

    #[test]
    fn docs_example_parses() {
        let readme = include_str!("../docs/devices.md");
        let start = readme.find("# catalog.toml, next to").unwrap();
        let block = &readme[start..start + readme[start..].find("```").unwrap()];
        let mut c = Catalog::builtin();
        c.add(block).unwrap();
        let r = c.recognize(&node(
            Protocol::Zigbee2mqtt,
            "a",
            &[("vendor", "Aqara"), ("model", "MCCGQ11LM")],
        ));
        assert_eq!(r.values().len(), 4);
    }
}
