//! Mappers: Rhai scripts in `scripts/mapper` that turn "set these values of
//! this device" into the MQTT messages the device understands. The
//! automations' `device(...)` and `command(...)`, and setting values by hand
//! in My devices, go through them, so any kind of device can be controlled
//! once a mapper knows it.
//!
//! ```rhai
//! mapper("Shelly Gen1 relay", #{
//!     protocol: "shelly",
//!     models:   ["shelly1", "shelly1pm"],
//!     command:  |d, key, value| publish(`${d.prefix}/${key}/command`, value),
//! });
//! ```
//!
//! A mapper with `command` gets one value at a time; one with
//! `set: |d, values|` gets all values set together as a map, so it can make
//! one message of e.g. on, brightness and transition. `options` are keys it
//! takes only together with others (`transition`): they aren't device
//! values, so My devices doesn't offer them.
//!
//! The first mapper (files by name, then in their order) whose `protocol`
//! and `models` match a device is its mapper.

use std::path::Path;
use std::sync::Arc;

use rhai::{AST, Array, Dynamic, Engine, FnPtr, Map, Scope};

use crate::node::Value;

/// Written to the mapper folder when it doesn't exist yet.
pub const STARTER_MAPPERS: [(&str, &str); 2] = [
    ("zigbee2mqtt.rhai", include_str!("mappers/zigbee2mqtt.rhai")),
    ("shelly.rhai", include_str!("mappers/shelly.rhai")),
];

/// Most script operations allowed for loading a file or one command.
const MAX_OPERATIONS: u64 = 100_000;

/// An MQTT message a mapper sends.
#[derive(Debug, Clone, PartialEq)]
pub struct Message {
    pub topic: String,
    pub payload: String,
}

/// What a mapper sees of a device (as `d`).
#[derive(Debug, Clone, Default)]
pub struct DeviceView {
    pub id: String,
    /// As discovered, e.g. `hall_lamp` or `shelly1-5BA810`.
    pub name: String,
    /// `zigbee2mqtt`, `shelly`, `tasmota` or `plain`.
    pub protocol: String,
    pub model: Option<String>,
    pub vendor: Option<String>,
    /// The topic its messages are under, e.g. `zigbee2mqtt/hall_lamp` or
    /// `shellies/shelly1-5BA810`.
    pub prefix: String,
    pub topics: Vec<String>,
    /// Its values now.
    pub values: Vec<(String, Value)>,
}

impl DeviceView {
    fn to_map(&self) -> Map {
        let text = |s: &str| Dynamic::from(s.to_string());
        let maybe = |s: &Option<String>| s.as_deref().map_or(Dynamic::UNIT, text);
        let mut map = Map::new();
        map.insert("id".into(), text(&self.id));
        map.insert("name".into(), text(&self.name));
        map.insert("protocol".into(), text(&self.protocol));
        map.insert("model".into(), maybe(&self.model));
        map.insert("vendor".into(), maybe(&self.vendor));
        map.insert("prefix".into(), text(&self.prefix));
        map.insert(
            "topics".into(),
            Dynamic::from_array(self.topics.iter().map(|t| text(t)).collect()),
        );
        let values: Map = self
            .values
            .iter()
            .map(|(k, v)| (k.as_str().into(), to_dynamic(v)))
            .collect();
        map.insert("values".into(), Dynamic::from_map(values));
        map
    }
}

/// A device value as a mapper sees it: whole numbers as integers, so they
/// go out as `200`, not `200.0`.
fn to_dynamic(value: &Value) -> Dynamic {
    match value {
        Value::Number(n) if n.fract() == 0.0 && n.abs() < 1e15 => Dynamic::from_int(*n as i64),
        Value::Number(n) => Dynamic::from_float(*n),
        Value::Bool(b) => Dynamic::from_bool(*b),
        Value::Text(s) => Dynamic::from(s.clone()),
        Value::Null => Dynamic::UNIT,
    }
}

/// A payload as sent: a map as JSON, a text as it is, others as written.
fn payload_text(d: &Dynamic) -> String {
    if let Some(map) = d.clone().try_cast::<Map>() {
        return rhai::format_map_as_json(&map);
    }
    match d.clone().into_string() {
        Ok(text) => text,
        Err(_) => d.to_string(),
    }
}

#[derive(Clone)]
struct Mapper {
    name: String,
    protocol: Option<String>,
    /// Lower case; `*` matches any text.
    models: Vec<String>,
    /// The keys it sets; `None`: those the catalog marks writable.
    keys: Option<Vec<String>>,
    /// Keys it takes only together with others, e.g. `transition`.
    options: Vec<String>,
    action: Action,
}

#[derive(Clone)]
enum Action {
    /// `command: |d, key, value|`, called for each value.
    EachValue(FnPtr),
    /// `set: |d, values|`, called once with a map of them.
    AllValues(FnPtr),
}

impl Mapper {
    fn matches(&self, protocol: &str, model: Option<&str>) -> bool {
        if self
            .protocol
            .as_deref()
            .is_some_and(|p| !p.eq_ignore_ascii_case(protocol))
        {
            return false;
        }
        if self.models.is_empty() {
            return true;
        }
        let Some(model) = model.map(str::to_lowercase) else {
            return false;
        };
        self.models.iter().any(|pattern| glob(pattern, &model))
    }
}

/// Whether `text` matches `pattern`, where `*` stands for any text.
fn glob(pattern: &str, text: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == text;
    }
    let (first, last) = (parts[0], parts[parts.len() - 1]);
    if !text.starts_with(first) || text.len() < first.len() + last.len() {
        return false;
    }
    let mut rest = &text[first.len()..text.len() - last.len()];
    if !text.ends_with(last) {
        return false;
    }
    for part in &parts[1..parts.len() - 1] {
        match rest.find(part) {
            Some(i) => rest = &rest[i + part.len()..],
            None => return false,
        }
    }
    true
}

/// The mappers of one file.
pub struct MapperFile {
    pub name: String,
    engine: Engine,
    ast: AST,
    mappers: Vec<Mapper>,
}

impl std::fmt::Debug for MapperFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MapperFile")
            .field("name", &self.name)
            .field("mappers", &self.mappers.len())
            .finish()
    }
}

fn engine(file: &str, found: Arc<std::sync::Mutex<Vec<(String, Map)>>>) -> Engine {
    let mut engine = Engine::new();
    engine.set_max_operations(MAX_OPERATIONS);
    engine.set_max_call_levels(32);
    engine.set_max_string_size(10_000);
    engine.set_max_array_size(1_000);
    engine.set_max_map_size(1_000);
    let (a, b) = (file.to_string(), file.to_string());
    engine.on_print(move |s| eprintln!("{a}: {s}"));
    engine.on_debug(move |s, _, pos| eprintln!("{b} {pos}: {s}"));
    engine.register_type_with_name::<Message>("Message");
    engine.register_fn("publish", |topic: &str, payload: Dynamic| Message {
        topic: topic.trim().to_string(),
        payload: payload_text(&payload),
    });
    engine.register_fn(
        "mapper",
        move |name: &str, fields: Map| -> Result<(), Box<rhai::EvalAltResult>> {
            found
                .lock()
                .map_err(|_| "mappers are locked")?
                .push((name.to_string(), fields));
            Ok(())
        },
    );
    engine
}

/// A list of texts in field `field` of mapper `name`.
fn texts(name: &str, field: &str, value: &Dynamic) -> Result<Vec<String>, String> {
    let list = value
        .clone()
        .try_cast::<Array>()
        .ok_or_else(|| format!("Mapper \"{name}\": {field} should be a list of texts"))?;
    list.iter()
        .map(|item| {
            item.clone()
                .into_string()
                .map(|s| s.trim().to_string())
                .map_err(|_| format!("Mapper \"{name}\": {field} should be a list of texts"))
        })
        .collect()
}

impl MapperFile {
    pub fn load(path: &Path) -> Result<Self, String> {
        let name = path
            .file_name()
            .map_or(String::new(), |n| n.to_string_lossy().into_owned());
        let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
        Self::compile(&name, &text)
    }

    /// Runs mapper file `name` and checks the mappers it declares.
    pub fn compile(name: &str, text: &str) -> Result<Self, String> {
        let found = Arc::new(std::sync::Mutex::new(Vec::new()));
        let engine = engine(name, found.clone());
        let ast = engine.compile(text).map_err(|e| e.to_string())?;
        let mut scope = Scope::new();
        engine
            .run_ast_with_scope(&mut scope, &ast)
            .map_err(|e| e.to_string())?;
        let declared = std::mem::take(&mut *found.lock().map_err(|_| "mappers are locked")?);
        let mut mappers = Vec::new();
        for (mapper, fields) in declared {
            for key in fields.keys() {
                if ![
                    "protocol",
                    "models",
                    "keys",
                    "options",
                    "command",
                    "set",
                    "description",
                ]
                .contains(&key.as_str())
                {
                    return Err(format!(
                        "Mapper \"{mapper}\": unknown field {key} (use protocol, models, keys, \
                         options, command or set, and description)"
                    ));
                }
            }
            let protocol = match fields.get("protocol") {
                None => None,
                Some(p) => Some(p.clone().into_string().map_err(|_| {
                    format!("Mapper \"{mapper}\": protocol should be a text, e.g. \"shelly\"")
                })?),
            };
            let models = match fields.get("models") {
                None => Vec::new(),
                Some(m) => texts(&mapper, "models", m)?
                    .into_iter()
                    .map(|m| m.to_lowercase())
                    .collect(),
            };
            if protocol.is_none() && models.is_empty() {
                return Err(format!(
                    "Mapper \"{mapper}\": say which devices it is for: protocol, models or both"
                ));
            }
            let keys = match fields.get("keys") {
                None => None,
                Some(k) => Some(texts(&mapper, "keys", k)?),
            };
            let function = |field: &str, args: &str| {
                fields.get(field).map(|c| {
                    c.clone().try_cast::<FnPtr>().ok_or_else(|| {
                        format!(
                            "Mapper \"{mapper}\": {field} should be a function {args} \
                             returning publish(topic, payload) or a list of them"
                        )
                    })
                })
            };
            let action = match (
                function("command", "|d, key, value|"),
                function("set", "|d, values|"),
            ) {
                (Some(_), Some(_)) => {
                    return Err(format!(
                        "Mapper \"{mapper}\": give command or set, not both"
                    ));
                }
                (Some(f), None) => Action::EachValue(f?),
                (None, Some(f)) => Action::AllValues(f?),
                (None, None) => {
                    return Err(format!(
                        "Mapper \"{mapper}\": give command: |d, key, value| (one value at a \
                         time) or set: |d, values| (all values set together), returning \
                         publish(topic, payload) or a list of them"
                    ));
                }
            };
            let options = match fields.get("options") {
                None => Vec::new(),
                Some(o) => texts(&mapper, "options", o)?,
            };
            if !options.is_empty() && matches!(action, Action::EachValue(_)) {
                return Err(format!(
                    "Mapper \"{mapper}\": options need set: |d, values|, which gets them \
                     together with the values they go with"
                ));
            }
            mappers.push(Mapper {
                name: mapper,
                protocol,
                models,
                keys,
                options,
                action,
            });
        }
        if mappers.is_empty() {
            return Err("No mapper(...) in the file".into());
        }
        Ok(Self {
            name: name.to_string(),
            engine,
            ast,
            mappers,
        })
    }
}

/// The mapper chosen for a device: (file, mapper) in a [`MapperSet`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MapperRef(usize, usize);

/// The mappers of all files, files by name.
#[derive(Debug, Clone, Default)]
pub struct MapperSet {
    files: Vec<Arc<MapperFile>>,
}

impl MapperSet {
    pub fn new(files: Vec<Arc<MapperFile>>) -> Self {
        Self { files }
    }

    /// The starter mappers, used until a mapper folder is watched.
    pub fn starter() -> Self {
        Self::new(
            STARTER_MAPPERS
                .iter()
                .map(|(name, text)| {
                    Arc::new(MapperFile::compile(name, text).expect("starter mappers"))
                })
                .collect(),
        )
    }

    /// The mapper for devices of `protocol` and `model`, if any.
    pub fn find(&self, protocol: &str, model: Option<&str>) -> Option<MapperRef> {
        self.files.iter().enumerate().find_map(|(f, file)| {
            file.mappers
                .iter()
                .position(|m| m.matches(protocol, model))
                .map(|m| MapperRef(f, m))
        })
    }

    fn get(&self, r: MapperRef) -> &Mapper {
        &self.files[r.0].mappers[r.1]
    }

    /// E.g. "Shelly Gen1 relay (shelly.rhai)".
    pub fn label(&self, r: MapperRef) -> String {
        format!("{} ({})", self.get(r).name, self.files[r.0].name)
    }

    /// The keys a mapper lists; `None`: those the catalog marks writable.
    pub fn keys(&self, r: MapperRef) -> Option<&[String]> {
        self.get(r).keys.as_deref()
    }

    /// The keys a mapper takes only together with others.
    pub fn options(&self, r: MapperRef) -> &[String] {
        &self.get(r).options
    }

    /// The messages that set `values` of `device`, together.
    pub fn command(
        &self,
        r: MapperRef,
        device: &DeviceView,
        values: &[(String, Value)],
    ) -> Result<Vec<Message>, String> {
        let file = &self.files[r.0];
        let mapper = &file.mappers[r.1];
        let d = Dynamic::from_map(device.to_map());
        let failed = |e: Box<rhai::EvalAltResult>| format!("mapper \"{}\": {e}", mapper.name);
        match &mapper.action {
            Action::AllValues(f) => {
                let map: Map = values
                    .iter()
                    .map(|(k, v)| (k.as_str().into(), to_dynamic(v)))
                    .collect();
                let result = f
                    .call::<Dynamic>(&file.engine, &file.ast, (d, Dynamic::from_map(map)))
                    .map_err(failed)?;
                Self::messages(mapper, "set", result)
            }
            Action::EachValue(f) => {
                let mut messages = Vec::new();
                for (key, value) in values {
                    let result = f
                        .call::<Dynamic>(
                            &file.engine,
                            &file.ast,
                            (d.clone(), Dynamic::from(key.clone()), to_dynamic(value)),
                        )
                        .map_err(failed)?;
                    messages.extend(Self::messages(mapper, "command", result)?);
                }
                Ok(messages)
            }
        }
    }

    /// The messages a mapper's function gave.
    fn messages(mapper: &Mapper, field: &str, result: Dynamic) -> Result<Vec<Message>, String> {
        let wrong = |what: &str| {
            format!(
                "mapper \"{}\" gave {what}; its {field} should give publish(topic, payload) or \
                 a list of them",
                mapper.name
            )
        };
        let messages = if let Some(m) = result.clone().try_cast::<Message>() {
            vec![m]
        } else if let Some(list) = result.clone().try_cast::<Array>() {
            list.into_iter()
                .map(|item| {
                    let name = item.type_name();
                    item.try_cast::<Message>().ok_or_else(|| wrong(name))
                })
                .collect::<Result<Vec<_>, _>>()?
        } else {
            return Err(wrong(result.type_name()));
        };
        if let Some(m) = messages.iter().find(|m| m.topic.is_empty()) {
            return Err(format!(
                "mapper \"{}\": a message without a topic ({})",
                mapper.name, m.payload
            ));
        }
        Ok(messages)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(protocol: &str, model: &str, prefix: &str) -> DeviceView {
        DeviceView {
            id: format!("{protocol}:{model}"),
            name: model.into(),
            protocol: protocol.into(),
            model: Some(model.into()),
            prefix: prefix.into(),
            ..Default::default()
        }
    }

    #[test]
    fn globs_match_models() {
        assert!(glob("shelly1", "shelly1"));
        assert!(!glob("shelly1", "shelly1pm"));
        assert!(glob("shellyplus*", "shellyplus1pm"));
        assert!(glob("*g3", "shellydimmerg3"));
        assert!(glob("shelly*g3", "shellydimmerg3"));
        assert!(!glob("shelly*g3", "shellyg"));
        assert!(glob("*", "anything"));
    }

    #[test]
    fn the_starter_mappers_speak_zigbee2mqtt_and_shelly() {
        let set = MapperSet::starter();
        let send = |d: &DeviceView, key: &str, value: Value| {
            let r = set.find(&d.protocol, d.model.as_deref()).expect("a mapper");
            set.command(r, d, &[(key.to_string(), value)]).unwrap()
        };
        let m = |topic: &str, payload: &str| Message {
            topic: topic.into(),
            payload: payload.into(),
        };
        let lamp = device("zigbee2mqtt", "8718696449691", "zigbee2mqtt/hall_lamp");
        assert_eq!(
            send(&lamp, "brightness", Value::Number(200.0)),
            [m("zigbee2mqtt/hall_lamp/set", r#"{"brightness":200}"#)]
        );
        assert_eq!(
            send(&lamp, "state", Value::Text("ON".into())),
            [m("zigbee2mqtt/hall_lamp/set", r#"{"state":"ON"}"#)]
        );
        let relay = device("shelly", "shelly1", "shellies/shelly1-5BA810");
        assert_eq!(
            send(&relay, "relay/0", Value::Text("on".into())),
            [m("shellies/shelly1-5BA810/relay/0/command", "on")]
        );
        assert_eq!(
            send(&relay, "relay/0", Value::Bool(false)),
            [m("shellies/shelly1-5BA810/relay/0/command", "off")]
        );
        let dimmer = device("shelly", "shellydimmer2", "shellies/shellydimmer2-D8BF");
        assert_eq!(
            send(&dimmer, "light/0", Value::Text("on".into())),
            [m("shellies/shellydimmer2-D8BF/light/0/command", "on")]
        );
        assert_eq!(
            send(&dimmer, "brightness", Value::Number(40.0)),
            [m(
                "shellies/shellydimmer2-D8BF/light/0/set",
                r#"{"brightness":40}"#
            )]
        );
        let g3 = device("shelly", "shellydimmerg3", "shellydimmerg3-dcb4");
        let sent = send(&g3, "light:0.brightness", Value::Number(55.0));
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].topic, "shellydimmerg3-dcb4/rpc");
        let json: serde_json::Value = serde_json::from_str(&sent[0].payload).unwrap();
        assert_eq!(json["method"], "Light.Set");
        assert_eq!(
            json["params"],
            serde_json::json!({ "id": 0, "brightness": 55 })
        );
        let sent = send(&g3, "light:0.output", Value::Bool(true));
        let json: serde_json::Value = serde_json::from_str(&sent[0].payload).unwrap();
        assert_eq!(json["params"], serde_json::json!({ "id": 0, "on": true }));
        let plus = device("shelly", "shellyplus1", "shellyplus1-abc");
        let sent = send(&plus, "switch:0.output", Value::Bool(false));
        let json: serde_json::Value = serde_json::from_str(&sent[0].payload).unwrap();
        assert_eq!(json["method"], "Switch.Set");
        assert_eq!(json["params"], serde_json::json!({ "id": 0, "on": false }));
        // A key it can't set is refused with the mapper's message.
        let r = set.find("shelly", Some("shelly1")).unwrap();
        let e = set
            .command(r, &relay, &[("input/0".into(), Value::Bool(true))])
            .unwrap_err();
        assert!(e.contains("input/0"), "{e}");
        // Unknown kinds of device have no mapper.
        assert!(set.find("tasmota", Some("sonoff")).is_none());
    }

    #[test]
    fn dimmers_get_their_values_together() {
        let set = MapperSet::starter();
        let send = |d: &DeviceView, values: &[(&str, Value)]| {
            let r = set.find(&d.protocol, d.model.as_deref()).expect("a mapper");
            let values: Vec<(String, Value)> = values
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect();
            set.command(r, d, &values)
        };
        let json = |m: &Message| serde_json::from_str::<serde_json::Value>(&m.payload).unwrap();
        let dimmer = device("shelly", "shellydimmer2", "shellies/shellydimmer2-D8BF");
        let sent = send(
            &dimmer,
            &[
                ("light/0", Value::Text("on".into())),
                ("brightness", Value::Number(80.0)),
                ("transition", Value::Number(5000.0)),
            ],
        )
        .unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].topic, "shellies/shellydimmer2-D8BF/light/0/set");
        assert_eq!(
            json(&sent[0]),
            serde_json::json!({ "turn": "on", "brightness": 80, "transition": 5000 })
        );
        let sent = send(&dimmer, &[("light/0", Value::Text("off".into()))]).unwrap();
        assert_eq!(sent[0].topic, "shellies/shellydimmer2-D8BF/light/0/command");
        assert_eq!(sent[0].payload, "off");
        // Gen2+: one call per component; transition only for lights.
        let plus = device("shelly", "shellyplus2pm", "plus");
        let sent = send(
            &plus,
            &[
                ("switch:0.output", Value::Bool(true)),
                ("switch:1.output", Value::Bool(false)),
            ],
        )
        .unwrap();
        assert_eq!(sent.len(), 2);
        assert_eq!(
            json(&sent[1])["params"],
            serde_json::json!({ "id": 1, "on": false })
        );
        let e = send(
            &plus,
            &[
                ("switch:0.output", Value::Bool(true)),
                ("transition", Value::Number(1.0)),
            ],
        )
        .unwrap_err();
        assert!(e.contains("transition only works for lights"), "{e}");
        let r = set.find("shelly", Some("shellydimmerg3")).unwrap();
        assert_eq!(set.options(r), ["transition"]);
    }

    #[test]
    fn mapper_mistakes_are_reported() {
        let err = |text: &str| MapperFile::compile("t.rhai", text).unwrap_err();
        assert!(err("").contains("No mapper"));
        assert!(
            err(r#"mapper("A", #{ command: |d, k, v| publish("x", v) });"#)
                .contains("say which devices")
        );
        assert!(err(r#"mapper("A", #{ protocol: "shelly" });"#).contains("give command"));
        assert!(
            err(r#"mapper("A", #{ protocol: "x", command: |d, k, v| 1, set: |d, v| 1 });"#)
                .contains("not both")
        );
        assert!(
            err(
                r#"mapper("A", #{ protocol: "x", options: ["transition"], command: |d, k, v| 1 });"#
            )
            .contains("options need set")
        );
        assert!(
            err(r#"mapper("A", #{ protocol: "shelly", command: 1 });"#)
                .contains("command should be a function")
        );
        assert!(
            err(r#"mapper("A", #{ protocol: "x", modles: [], command: |d, k, v| 1 });"#)
                .contains("unknown field modles")
        );
        assert!(
            err(r#"mapper("A", #{ protocol: "x", models: "y", command: |d, k, v| 1 });"#)
                .contains("list of texts")
        );
        // What the command gives is checked when it runs.
        let file = MapperFile::compile(
            "t.rhai",
            r#"mapper("A", #{ protocol: "x", command: |d, k, v| if k == "list" { [publish("t", v), 3] } else { 42 } });"#,
        )
        .unwrap();
        let set = MapperSet::new(vec![Arc::new(file)]);
        let r = set.find("x", None).unwrap();
        let d = device("x", "m", "p");
        let e = set
            .command(r, &d, &[("k".into(), Value::Bool(true))])
            .unwrap_err();
        assert!(e.contains("gave i64"), "{e}");
        let e = set
            .command(r, &d, &[("list".into(), Value::Bool(true))])
            .unwrap_err();
        assert!(e.contains("gave i64"), "{e}");
    }

    #[test]
    fn the_first_matching_mapper_is_used() {
        let file = MapperFile::compile(
            "t.rhai",
            r#"
            mapper("Special", #{ protocol: "shelly", models: ["shelly1"], keys: ["relay/0"],
                                 command: |d, k, v| publish("special", v) });
            mapper("Any shelly", #{ protocol: "shelly", command: |d, k, v| [publish("a", v), publish("b", d.prefix)] });
            "#,
        )
        .unwrap();
        let set = MapperSet::new(vec![Arc::new(file)]);
        let special = set.find("shelly", Some("SHELLY1")).unwrap();
        assert_eq!(set.label(special), "Special (t.rhai)");
        assert_eq!(set.keys(special), Some(&["relay/0".to_string()][..]));
        let any = set.find("shelly", Some("shellyplus1")).unwrap();
        assert_eq!(set.keys(any), None);
        let d = device("shelly", "shellyplus1", "pre");
        let sent = set
            .command(any, &d, &[("k".into(), Value::Number(1.5))])
            .unwrap();
        assert_eq!(sent.len(), 2);
        assert_eq!(
            (sent[0].payload.as_str(), sent[1].payload.as_str()),
            ("1.5", "pre")
        );
        assert!(set.find("zigbee2mqtt", None).is_none());
    }
}
