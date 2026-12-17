//! Battery monitors: a device's value (e.g. `battery` or `voltage`) mapped
//! onto 0–100 % by a battery profile. Profiles are defined in the Rhai
//! script `battery_profiles.rhai`: a straight line between the empty and
//! full values, or a script function (e.g. a discharge curve).

use std::path::Path;
use std::sync::{Arc, Mutex};

use rhai::{AST, Array, Dynamic, Engine, FnPtr, Map};
use serde::{Deserialize, Serialize};

use crate::node::{Node, Value};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BatteryMonitor {
    /// A device of My devices.
    pub device_id: String,
    /// The value to watch, e.g. `battery` or `voltage`.
    pub key: String,
    /// The name of its battery profile. (Empty for monitors saved before
    /// profiles existed: they need one chosen.)
    #[serde(default)]
    pub profile: String,
    /// Notify when the level falls below this % (`None`: don't).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notify_below: Option<f64>,
}

/// What a frontend knows about a profile: its name and description. The
/// level itself is worked out by the daemon.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BatteryProfile {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The unit of the values it is for (e.g. `mV`), used to suggest it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    /// The value that means empty (0 %) and full (100 %), if given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub empty: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full: Option<f64>,
    /// Whether a script function works out the level (else it is a straight
    /// line from `empty` to `full`).
    #[serde(default)]
    pub scripted: bool,
}

impl BatteryProfile {
    /// "2.5 – 3", for showing the range, if it has one.
    pub fn range(&self) -> Option<String> {
        Some(format!(
            "{} – {}",
            Value::Number(self.empty?),
            Value::Number(self.full?)
        ))
    }

    /// How the level is worked out, in a few words: the range, and whether a
    /// script shapes it.
    pub fn summary(&self) -> String {
        match (self.range(), self.scripted) {
            (Some(range), false) => range,
            (Some(range), true) => format!("{range} curve"),
            (None, _) => "script".into(),
        }
    }
}

/// The value as 0–100 % of the straight line from `empty` to `full`.
pub fn linear(value: f64, empty: f64, full: f64) -> f64 {
    ((value - empty) / (full - empty) * 100.0).clamp(0.0, 100.0)
}

/// Straight lines between `points` (value, %), sorted by value; the first
/// and last % beyond the ends.
pub fn curve(value: f64, points: &[(f64, f64)]) -> f64 {
    let (Some(first), Some(last)) = (points.first(), points.last()) else {
        return 0.0;
    };
    if value <= first.0 {
        return first.1;
    }
    for pair in points.windows(2) {
        let ((x0, y0), (x1, y1)) = (pair[0], pair[1]);
        if value <= x1 {
            if x1 == x0 {
                return y1;
            }
            return y0 + (value - x0) / (x1 - x0) * (y1 - y0);
        }
    }
    last.1
}

/// Written when the profiles file doesn't exist yet.
pub const STARTER_PROFILES: &str = include_str!("battery_profiles.rhai");

/// Most script operations allowed for loading the file or one level, so a
/// script that loops forever can't stall the daemon.
const MAX_OPERATIONS: u64 = 200_000;

type Found = Arc<Mutex<Vec<(String, Map)>>>;

/// The profiles of a profiles script, ready to work out levels.
pub struct ProfileSet {
    engine: Engine,
    ast: AST,
    profiles: Vec<(BatteryProfile, Option<FnPtr>)>,
}

impl std::fmt::Debug for ProfileSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list()
            .entries(self.profiles.iter().map(|(p, _)| p))
            .finish()
    }
}

fn number(d: &Dynamic) -> Option<f64> {
    d.as_float()
        .ok()
        .or_else(|| d.as_int().ok().map(|i| i as f64))
        .filter(|n| n.is_finite())
}

/// The script engine with the helpers profiles can use. `profile(name,
/// fields)` calls are collected in `found`.
fn engine(found: Found) -> Engine {
    let mut engine = Engine::new();
    engine.set_max_operations(MAX_OPERATIONS);
    engine.set_max_call_levels(32);
    engine.set_max_string_size(10_000);
    engine.set_max_array_size(10_000);
    engine.set_max_map_size(1_000);
    engine.on_print(|s| eprintln!("battery profiles: {s}"));
    engine.on_debug(|s, _, pos| eprintln!("battery profiles {pos}: {s}"));
    engine.register_fn(
        "profile",
        move |name: &str, fields: Map| -> Result<(), Box<rhai::EvalAltResult>> {
            found
                .lock()
                .map_err(|_| "profiles are locked")?
                .push((name.to_string(), fields));
            Ok(())
        },
    );
    let arg = |d: &Dynamic, what: &str| -> Result<f64, Box<rhai::EvalAltResult>> {
        number(d).ok_or_else(|| format!("{what} must be a number, not {}", d.type_name()).into())
    };
    engine.register_fn(
        "linear",
        move |value: Dynamic,
              empty: Dynamic,
              full: Dynamic|
              -> Result<f64, Box<rhai::EvalAltResult>> {
            let (v, e, f) = (
                arg(&value, "the value")?,
                arg(&empty, "empty")?,
                arg(&full, "full")?,
            );
            if e == f {
                return Err("linear: empty and full must differ".into());
            }
            Ok(linear(v, e, f))
        },
    );
    engine.register_fn(
        "curve",
        move |value: Dynamic, points: Array| -> Result<f64, Box<rhai::EvalAltResult>> {
            let value = arg(&value, "the value")?;
            let points = points
                .iter()
                .map(|p| {
                    let pair = p.read_lock::<Array>().filter(|a| a.len() == 2);
                    match pair.as_deref().map(|a| (number(&a[0]), number(&a[1]))) {
                        Some((Some(x), Some(y))) => Ok((x, y)),
                        _ => Err("curve: each point must be [value, percent]".to_string()),
                    }
                })
                .collect::<Result<Vec<_>, _>>()?;
            if points.is_empty() {
                return Err("curve: no points".into());
            }
            if points.windows(2).any(|w| w[0].0 > w[1].0) {
                return Err("curve: the points must be sorted by value".into());
            }
            Ok(curve(value, &points))
        },
    );
    engine
}

impl ProfileSet {
    /// No profiles.
    pub fn none() -> Self {
        Self::compile("").expect("an empty script compiles")
    }

    /// Reads and checks a profiles script.
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        Self::compile(&text).map_err(|e| format!("{}: {e}", path.display()))
    }

    /// Runs a profiles script and checks the profiles it defines.
    pub fn compile(text: &str) -> Result<Self, String> {
        let found = Found::default();
        let engine = engine(found.clone());
        let ast = engine.compile(text).map_err(|e| e.to_string())?;
        engine.run_ast(&ast).map_err(|e| e.to_string())?;
        let found = std::mem::take(&mut *found.lock().map_err(|_| "profiles are locked")?);
        let mut profiles: Vec<(BatteryProfile, Option<FnPtr>)> = Vec::new();
        for (name, fields) in found {
            let profile = Self::check(name.trim(), fields)?;
            if profiles
                .iter()
                .any(|(p, _)| p.name.eq_ignore_ascii_case(&profile.0.name))
            {
                return Err(format!(
                    "There are two profiles named \"{}\"",
                    profile.0.name
                ));
            }
            profiles.push(profile);
        }
        Ok(Self {
            engine,
            ast,
            profiles,
        })
    }

    fn check(name: &str, fields: Map) -> Result<(BatteryProfile, Option<FnPtr>), String> {
        if name.is_empty() {
            return Err("A profile has no name".into());
        }
        let wrong = |field: &str, should: &str, d: &Dynamic| {
            format!(
                "Profile \"{name}\": {field} should be {should}, not {}",
                d.type_name()
            )
        };
        let mut profile = BatteryProfile {
            name: name.to_string(),
            description: None,
            unit: None,
            empty: None,
            full: None,
            scripted: false,
        };
        let mut percent = None;
        for (field, value) in fields {
            match field.as_str() {
                "description" | "unit" => {
                    let text = value
                        .clone()
                        .into_string()
                        .map_err(|_| wrong(&field, "text", &value))?;
                    let text = Some(text.trim().to_string()).filter(|t| !t.is_empty());
                    if field == "unit" {
                        profile.unit = text;
                    } else {
                        profile.description = text;
                    }
                }
                "empty" | "full" => {
                    let n = number(&value).ok_or_else(|| wrong(&field, "a number", &value))?;
                    if field == "empty" {
                        profile.empty = Some(n);
                    } else {
                        profile.full = Some(n);
                    }
                }
                "percent" => {
                    percent = Some(
                        value
                            .clone()
                            .try_cast::<FnPtr>()
                            .ok_or_else(|| wrong(&field, "a function, e.g. |v| v / 30", &value))?,
                    );
                }
                _ => {
                    return Err(format!(
                        "Profile \"{name}\": unknown field \"{field}\" (use description, unit, \
                         empty, full or percent)"
                    ));
                }
            }
        }
        match (profile.empty, profile.full) {
            (Some(e), Some(f)) if e >= f => {
                return Err(format!("Profile \"{name}\": empty must be below full"));
            }
            (Some(_), None) | (None, Some(_)) => {
                return Err(format!("Profile \"{name}\": give both empty and full"));
            }
            (None, None) if percent.is_none() => {
                return Err(format!(
                    "Profile \"{name}\": give empty and full, or a percent function"
                ));
            }
            _ => {}
        }
        profile.scripted = percent.is_some();
        Ok((profile, percent))
    }

    /// The profiles, for the frontends.
    pub fn profiles(&self) -> Vec<BatteryProfile> {
        self.profiles.iter().map(|(p, _)| p.clone()).collect()
    }

    /// The level (0–100 %) of `value` by the profile named `name` (ignoring
    /// case); `None` if there is no such profile.
    pub fn percent(&self, name: &str, value: f64) -> Option<Result<f64, String>> {
        let (profile, script) = self
            .profiles
            .iter()
            .find(|(p, _)| p.name.eq_ignore_ascii_case(name.trim()))?;
        let Some(script) = script else {
            let (empty, full) = (profile.empty?, profile.full?);
            return Some(Ok(linear(value, empty, full)));
        };
        let result = script
            .call::<Dynamic>(&self.engine, &self.ast, (value,))
            .map_err(|e| e.to_string())
            .and_then(|d| {
                number(&d).ok_or_else(|| {
                    format!(
                        "the percent function gave {} instead of a number",
                        d.type_name()
                    )
                })
            })
            .map(|p| p.clamp(0.0, 100.0))
            .map_err(|e| format!("Profile \"{}\": {e}", profile.name));
        Some(result)
    }
}

/// The profile named `name` (ignoring case).
pub fn find<'a>(profiles: &'a [BatteryProfile], name: &str) -> Option<&'a BatteryProfile> {
    profiles
        .iter()
        .find(|p| p.name.eq_ignore_ascii_case(name.trim()))
}

/// The profiles of an old `battery_profiles.toml` (min and max per profile)
/// as a profiles script.
pub fn convert_toml(text: &str) -> Result<String, String> {
    #[derive(Deserialize)]
    struct Old {
        name: String,
        description: Option<String>,
        unit: Option<String>,
        min: f64,
        max: f64,
    }
    #[derive(Deserialize)]
    struct OldFile {
        #[serde(default)]
        profile: Vec<Old>,
    }
    let file: OldFile = toml::from_str(text).map_err(|e| e.message().to_string())?;
    let quote = |s: &str| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""));
    let mut out = String::from(
        "// Battery profiles for the Battery monitor, converted from\n\
         // battery_profiles.toml. See the README (Battery profiles) for what a\n\
         // profile can contain, e.g. a discharge curve:\n\
         //     percent: |mv| curve(mv, [[2500, 0], [2900, 60], [3000, 100]]),\n",
    );
    for p in file.profile {
        out.push_str(&format!("\nprofile({}, #{{\n", quote(p.name.trim())));
        if let Some(unit) = &p.unit {
            out.push_str(&format!("    unit: {},\n", quote(unit)));
        }
        if let Some(description) = &p.description {
            out.push_str(&format!("    description: {},\n", quote(description)));
        }
        out.push_str(&format!(
            "    empty: {},\n    full: {},\n}});\n",
            Value::Number(p.min),
            Value::Number(p.max)
        ));
    }
    Ok(out)
}

/// Which third of the range a level is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Low,
    Middle,
    High,
}

impl Level {
    pub fn of(percent: f64) -> Self {
        if percent < 100.0 / 3.0 {
            Level::Low
        } else if percent < 200.0 / 3.0 {
            Level::Middle
        } else {
            Level::High
        }
    }
}

impl BatteryMonitor {
    pub fn validate(&self) -> Result<(), String> {
        if self.key.trim().is_empty() {
            return Err("Choose the value to monitor".into());
        }
        if self.profile.trim().is_empty() {
            return Err("Choose a battery profile".into());
        }
        if let Some(t) = self.notify_below
            && !(t > 0.0 && t < 100.0)
        {
            return Err("Notify below must be a level from 1 to 99 %".into());
        }
        Ok(())
    }
}

/// The current value of `key` as a number, typed by the device's model if
/// it has one.
pub fn value_of(node: &Node, key: &str) -> Option<f64> {
    let value = &node.properties.get(key)?.value;
    let value = match node.recognition.model.as_ref().and_then(|m| m.value(key)) {
        Some(spec) => spec.interpret(value).ok()?,
        None => value.clone(),
    };
    match value {
        Value::Number(n) => Some(n),
        Value::Text(s) => s.trim().parse().ok(),
        Value::Bool(_) | Value::Null => None,
    }
}

/// Keys of a node that could be monitored: modeled number values and
/// reported numbers. Voltage keys come first (the measured value; a reported
/// battery % is often a rough guess), then battery keys.
pub fn candidate_keys(node: &Node) -> Vec<String> {
    let mut keys: Vec<String> = node
        .recognition
        .values()
        .iter()
        .filter(|s| s.ty == crate::model::ValueType::Number && s.access.readable())
        .map(|s| s.key.clone())
        .collect();
    for key in node.properties.keys() {
        if !keys.contains(key) && value_of(node, key).is_some() {
            keys.push(key.clone());
        }
    }
    let rank = |key: &str| {
        let key = key.to_lowercase();
        if key.contains("volt") {
            0
        } else if key.contains("batt") {
            1
        } else {
            2
        }
    };
    keys.sort_by(|a, b| rank(a).cmp(&rank(b)).then_with(|| a.cmp(b)));
    keys
}

/// Is this battery-like: a value with "batt" or "volt" in its name?
pub fn is_battery_key(key: &str) -> bool {
    let key = key.to_lowercase();
    key.contains("batt") || key.contains("volt")
}

/// A suggested profile for a key, the first of:
/// - `used`: the profile already used for the same model and key,
/// - the profile with the device model's range for it (e.g. 0–100 for
///   `battery`),
/// - the first profile for the model's unit for it (e.g. `mV`),
/// - `current`, if it is a profile,
/// - the first profile.
pub fn suggest_profile<'a>(
    profiles: &'a [BatteryProfile],
    node: Option<&Node>,
    key: &str,
    used: Option<&str>,
    current: &str,
) -> Option<&'a BatteryProfile> {
    let spec = node
        .and_then(|n| n.recognition.model.as_ref())
        .and_then(|m| m.value(key));
    let model_range = spec.and_then(|s| Some((s.min?, s.max?)));
    let unit = spec.and_then(|s| s.unit.as_deref());
    used.and_then(|name| find(profiles, name))
        .or_else(|| {
            model_range.and_then(|(min, max)| {
                profiles
                    .iter()
                    .find(|p| p.empty == Some(min) && p.full == Some(max))
            })
        })
        .or_else(|| unit.and_then(|u| profiles.iter().find(|p| p.unit.as_deref() == Some(u))))
        .or_else(|| find(profiles, current))
        .or_else(|| profiles.first())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::Catalog;
    use crate::node::Protocol;

    fn level(set: &ProfileSet, name: &str, value: f64) -> f64 {
        set.percent(name, value).unwrap().unwrap()
    }

    #[test]
    fn values_are_normalized_to_percent() {
        assert!((linear(2.95, 2.7, 3.2) - 50.0).abs() < 1e-9);
        assert_eq!(linear(3.5, 2.7, 3.2), 100.0);
        assert_eq!(linear(1.0, 2.7, 3.2), 0.0);
        let points = [(2500.0, 0.0), (2900.0, 60.0), (3000.0, 100.0)];
        assert_eq!(curve(2000.0, &points), 0.0);
        assert_eq!(curve(2700.0, &points), 30.0);
        assert_eq!(curve(2950.0, &points), 80.0);
        assert_eq!(curve(3100.0, &points), 100.0);
        assert_eq!(Level::of(10.0), Level::Low);
        assert_eq!(Level::of(50.0), Level::Middle);
        assert_eq!(Level::of(90.0), Level::High);
    }

    #[test]
    fn profiles_are_scripts() {
        let set = ProfileSet::compile(
            r#"
            const POINTS = [[2500, 0], [2900, 60], [3000, 100]];
            profile(" Coin ", #{ unit: "mV", empty: 2500, full: 3000,
                                 percent: |mv| curve(mv, POINTS) });
            profile("Line", #{ empty: 2.7, full: 3.2 });
            fn half(v) { v / 2 }
            profile("Half", #{ percent: |v| half(v) });
            profile("Broken", #{ percent: |v| v.nothing() });
            profile("Text", #{ percent: |v| "full" });
            profile("Endless", #{ percent: |v| { loop {} } });
            "#,
        )
        .unwrap();
        let profiles = set.profiles();
        assert_eq!(profiles[0].name, "Coin", "names are trimmed");
        assert_eq!(profiles[0].summary(), "2500 – 3000 curve");
        assert_eq!(profiles[1].summary(), "2.7 – 3.2");
        assert_eq!(profiles[2].summary(), "script");
        assert_eq!(level(&set, "coin", 2700.0), 30.0);
        assert!((level(&set, "Line", 2.95) - 50.0).abs() < 1e-9);
        assert_eq!(level(&set, "Half", 50.0), 25.0);
        assert_eq!(level(&set, "Half", 500.0), 100.0, "kept within 0–100");
        assert!(set.percent("nope", 1.0).is_none());
        for (name, why) in [
            ("Broken", "nothing"),
            ("Text", "instead of a number"),
            ("Endless", "operations"),
        ] {
            let err = set.percent(name, 1.0).unwrap().unwrap_err();
            assert!(err.contains(why) && err.contains(name), "{err}");
        }
    }

    #[test]
    fn profile_files_are_checked() {
        let starter = ProfileSet::compile(STARTER_PROFILES).unwrap();
        let profiles = starter.profiles();
        assert!(profiles.len() >= 3);
        assert_eq!(find(&profiles, "percent").unwrap().full, Some(100.0));
        for (name, _) in &starter.profiles {
            let full = level(&starter, &name.name, 1e9);
            assert_eq!(full, 100.0, "{}", name.name);
        }
        let err = |text: &str| ProfileSet::compile(text).unwrap_err();
        assert!(err(r#"profile("A", #{ empty: 2, full: 2 });"#).contains("below full"));
        assert!(err(r#"profile("A", #{ empty: 2 });"#).contains("both"));
        assert!(err(r#"profile("A", #{ unit: "mV" });"#).contains("percent function"));
        assert!(err(r#"profile("", #{ empty: 1, full: 2 });"#).contains("no name"));
        assert!(err(r#"profile("A", #{ empty: 1, full: 2, maxx: 3 });"#).contains("maxx"));
        assert!(err(r#"profile("A", #{ empty: "1", full: 2 });"#).contains("a number"));
        assert!(err(r#"profile("A", #{ percent: 3 });"#).contains("a function"));
        assert!(
            err("profile(\"A\", #{ empty: 1, full: 2 });\nprofile(\"a\", #{ empty: 1, full: 3 });")
                .contains("two profiles")
        );
        assert!(err("profile(\"A\", #{").contains("line"), "says where");
        assert!(err("loop {}").contains("operations"));
        assert!(ProfileSet::compile("").unwrap().profiles().is_empty());
    }

    #[test]
    fn old_profile_files_are_converted() {
        let old = r#"
            [[profile]]
            name = "Percent"
            unit = "%"
            description = "Say \"hi\""
            min = 0
            max = 100

            [[profile]]
            name = "Li-ion (V)"
            min = 3.3
            max = 4.2
        "#;
        let set = ProfileSet::compile(&convert_toml(old).unwrap()).unwrap();
        let profiles = set.profiles();
        assert_eq!(profiles.len(), 2);
        assert_eq!(profiles[0].description.as_deref(), Some("Say \"hi\""));
        assert_eq!(profiles[0].unit.as_deref(), Some("%"));
        assert_eq!(profiles[1].range().unwrap(), "3.3 – 4.2");
        assert!(convert_toml("[[profile]]\nname = 1").is_err());
    }

    #[test]
    fn monitors_need_a_value_and_a_profile() {
        let m = BatteryMonitor {
            device_id: "d".into(),
            key: "voltage".into(),
            profile: "Coin".into(),
            notify_below: Some(20.0),
        };
        assert!(m.validate().is_ok());
        for bad in [0.0, 100.0, f64::NAN] {
            let m = BatteryMonitor {
                notify_below: Some(bad),
                ..m.clone()
            };
            assert!(m.validate().unwrap_err().contains("Notify"));
        }
        assert!(
            BatteryMonitor {
                key: " ".into(),
                ..m.clone()
            }
            .validate()
            .is_err()
        );
        assert!(
            BatteryMonitor {
                profile: "".into(),
                ..m
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn battery_keys_come_first_with_model_ranges() {
        let mut node = Node::new("z2m:pir".into(), "pir".into(), Protocol::Zigbee2mqtt);
        node.info.insert("vendor".into(), "Aqara".into());
        node.info.insert("model".into(), "RTCGQ11LM".into());
        node.set("illuminance".into(), Value::Number(12.0), "t", 0);
        node.set("voltage".into(), Value::Number(3005.0), "t", 0);
        node.set("note".into(), Value::Text("hi".into()), "t", 0);
        Catalog::builtin().update(&mut node);
        let keys = candidate_keys(&node);
        assert_eq!(keys[0], "voltage");
        assert_eq!(keys[1], "battery");
        assert!(keys.contains(&"illuminance".to_string()));
        assert!(!keys.contains(&"note".to_string()));
        assert_eq!(value_of(&node, "voltage"), Some(3005.0));
        let profiles = ProfileSet::compile(STARTER_PROFILES).unwrap().profiles();
        let suggest = |key, used, current| {
            suggest_profile(&profiles, Some(&node), key, used, current)
                .unwrap()
                .name
                .as_str()
        };
        assert_eq!(
            suggest("battery", None, ""),
            "Percent",
            "the model's 0–100 range"
        );
        assert_eq!(
            suggest("voltage", None, ""),
            "CR2032 (mV)",
            "the first for mV"
        );
        assert_eq!(suggest("voltage", Some("CR2450 (mV)"), ""), "CR2450 (mV)");
        assert_eq!(suggest("voltage", Some("gone"), ""), "CR2032 (mV)");
        // Without a model: the current one, else the first.
        let none = |current| {
            suggest_profile(&profiles, None, "x", None, current)
                .unwrap()
                .name
                .as_str()
        };
        assert_eq!(none("CR2450 (mV)"), "CR2450 (mV)");
        assert_eq!(none("nope"), "Percent");
    }
}
