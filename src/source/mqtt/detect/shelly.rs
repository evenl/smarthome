//! Shelly devices. Both generations become `shelly:<model>-<id>`, with the
//! device's own ID, so changing its topic prefix keeps it the same device.
//! The model (`shellydimmer2`, `shellydimmerg3`) is the catalog model.
//!
//! - Gen1 publish under `shellies/<model>-<id>/...`. Values are keyed by the
//!   rest of the topic (`relay/0 = on`); `.../command` and `.../set` are
//!   commands. `shellies/announce` describes a device; on connecting all of
//!   them are asked to announce themselves.
//! - Gen2 and later (Plus, Pro, Gen3, ...) publish under a topic prefix, by
//!   default their device ID (`<model>-<12 hex digits>`), but it can be set
//!   to anything. A prefix is learned from the device ID in `src` of its
//!   `<prefix>/events/rpc` messages, or by asking: an unknown `<x>/online`
//!   with `true`/`false` is held back while `Shelly.GetDeviceInfo` is sent to
//!   `<x>/rpc`. If a Shelly answers, `<x>` is its prefix; if not, the message
//!   is passed on to the next detector.
//!
//!   Values are `<component>.<field>` (`light:0.output`), whether they come
//!   from `status/<component>` or from an RPC notification on `events/rpc`;
//!   button events become `input:0.event`. RPC requests and replies
//!   (`.../rpc`), `<prefix>/command/...` and `<prefix>/debug/...` are not
//!   values.
//!
//! `<prefix>/online` (`true`/`false`) sets the device online or offline.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use super::{Detector, Publish, update};
use crate::node::{Protocol, Value};
use crate::payload;
use crate::source::NodeUpdate;

/// The `src` of our questions; the answers come on `<SRC>/rpc`.
const SRC: &str = "smarthome-detect";
/// How long an `online` message is held back waiting for an answer.
const HOLD_FOR: Duration = Duration::from_secs(3);

pub struct Shelly {
    /// Learned topic prefix → device ID.
    prefixes: HashMap<String, String>,
    /// Prefixes asked about on this connection.
    asked: HashSet<String>,
    /// Question ID → the prefix it was sent to.
    pending: HashMap<u64, String>,
    next_id: u64,
    held: Vec<Held>,
    hold_for: Duration,
    outbox: Vec<Publish>,
}

struct Held {
    prefix: String,
    topic: String,
    payload: Vec<u8>,
    since: Instant,
}

impl Shelly {
    pub fn new() -> Self {
        Self::holding_for(HOLD_FOR)
    }

    pub fn holding_for(hold_for: Duration) -> Self {
        Self {
            prefixes: HashMap::new(),
            asked: HashSet::new(),
            pending: HashMap::new(),
            next_id: 1,
            held: Vec::new(),
            hold_for,
            outbox: Vec::new(),
        }
    }

    /// The learned prefix `topic` is under, and the device's ID.
    fn known(&self, topic: &str) -> Option<(&str, &str)> {
        self.prefixes
            .iter()
            .filter(|(prefix, _)| {
                topic
                    .strip_prefix(prefix.as_str())
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
            })
            .max_by_key(|(prefix, _)| prefix.len())
            .map(|(p, id)| (p.as_str(), id.as_str()))
    }

    /// Sends `Shelly.GetDeviceInfo` to `<prefix>/rpc`, once per connection.
    fn ask(&mut self, prefix: &str) -> bool {
        if !self.asked.insert(prefix.to_string()) {
            return false;
        }
        let id = self.next_id;
        self.next_id += 1;
        self.pending.insert(id, prefix.to_string());
        let question = serde_json::json!({"id": id, "src": SRC, "method": "Shelly.GetDeviceInfo"});
        self.outbox.push(Publish {
            topic: format!("{prefix}/rpc"),
            payload: question.to_string(),
        });
        true
    }

    /// An answer to `Shelly.GetDeviceInfo`: the prefix is learned, and the
    /// device described (with the `online` message held back for it).
    fn answer(&mut self, topic: &str, payload: &[u8]) -> Vec<NodeUpdate> {
        let Ok(msg) = serde_json::from_slice::<serde_json::Value>(payload) else {
            return Vec::new();
        };
        let Some(prefix) = msg["id"].as_u64().and_then(|id| self.pending.remove(&id)) else {
            return Vec::new();
        };
        let info = &msg["result"];
        let Some(device) = info["id"].as_str().filter(|id| id.contains('-')) else {
            // Not a Shelly after all (an error): pass the held message on.
            for h in self.held.iter_mut().filter(|h| h.prefix == prefix) {
                h.since = Instant::now() - self.hold_for;
            }
            return Vec::new();
        };
        self.prefixes.insert(prefix.clone(), device.to_string());
        let mut u = shelly_update(device, topic);
        device_info(&mut u, info);
        u.info.push(("topic_prefix".into(), prefix.clone()));
        let (mine, others): (Vec<Held>, Vec<Held>) =
            self.held.drain(..).partition(|h| h.prefix == prefix);
        self.held = others;
        let mut updates = vec![u];
        for h in mine {
            if let Some(u) = self.gen2(&h.topic, &h.payload) {
                updates.push(u);
            }
        }
        updates
    }

    /// A message under a Gen2+ device's prefix.
    fn gen2(&self, topic: &str, payload: &[u8]) -> Option<NodeUpdate> {
        let (prefix, device) = self.known(topic)?;
        let rest: Vec<&str> = topic[prefix.len()..]
            .split('/')
            .filter(|p| !p.is_empty())
            .collect();
        // Commands to the device and its debug log.
        if matches!(rest.first(), None | Some(&"rpc" | &"command" | &"debug")) {
            return None;
        }
        let key = rest.join("/");
        let mut u = shelly_update(device, topic);
        if key == "announce" {
            // The answer to `announce` on shellies/command: who it is.
            let info = serde_json::from_slice::<serde_json::Value>(payload).ok()?;
            device_info(&mut u, &info);
            u.origin = None;
        } else if key == "online" {
            online(&mut u, payload);
        } else if let Some(component) = key.strip_prefix("status/") {
            u.values = payload::parse_under(payload, component);
        } else if key == "events/rpc" {
            let msg = serde_json::from_slice::<serde_json::Value>(payload).ok()?;
            let params = &msg["params"];
            match msg["method"].as_str()? {
                "NotifyStatus" | "NotifyFullStatus" => {
                    for (component, status) in params.as_object()? {
                        if component != "ts" {
                            u.values.extend(payload::flattened(component, status));
                        }
                    }
                }
                "NotifyEvent" => {
                    for event in params["events"].as_array()? {
                        if let (Some(component), Some(name)) =
                            (event["component"].as_str(), event["event"].as_str())
                        {
                            u.values
                                .push((format!("{component}.event"), Value::Text(name.into())));
                        }
                    }
                }
                _ => return None,
            }
        } else {
            u.values = payload::parse(payload, &key);
        }
        Some(u)
    }
}

impl Detector for Shelly {
    fn name(&self) -> &'static str {
        "shelly"
    }

    fn translate(
        &mut self,
        topic: &str,
        parts: &[&str],
        payload: &[u8],
    ) -> Option<Vec<NodeUpdate>> {
        if parts[0] == "shellies" {
            return gen1(topic, parts, payload);
        }
        // RPC requests and replies; notifications (events/rpc) are values.
        if parts.last() == Some(&"rpc") && parts.len() >= 2 && parts[parts.len() - 2] != "events" {
            if topic == format!("{SRC}/rpc") {
                return Some(self.answer(topic, payload));
            }
            if is_rpc(payload) {
                return Some(Vec::new());
            }
        }
        // The default prefix is the device ID.
        if is_shelly_gen2(parts[0]) && !self.prefixes.contains_key(parts[0]) {
            self.prefixes
                .insert(parts[0].to_string(), parts[0].to_string());
        }
        // A notification says which device sent it.
        if self.known(topic).is_none()
            && let Some(prefix) = topic.strip_suffix("/events/rpc")
            && let Ok(msg) = serde_json::from_slice::<serde_json::Value>(payload)
            && let Some(src) = msg["src"].as_str().filter(|s| is_shelly_gen2(s))
        {
            self.prefixes.insert(prefix.to_string(), src.to_string());
        }
        if let Some((prefix, _)) = self.known(topic) {
            if topic.strip_prefix(prefix) == Some("/online") {
                let prefix = prefix.to_string();
                self.ask(&prefix);
            }
            return Some(self.gen2(topic, payload).into_iter().collect());
        }
        // Maybe a Shelly with a prefix of its own: hold the message and ask.
        if let Some(prefix) = topic.strip_suffix("/online")
            && matches!(
                std::str::from_utf8(payload).map(str::trim),
                Ok("true" | "false")
            )
            && self.ask(prefix)
        {
            self.held.push(Held {
                prefix: prefix.to_string(),
                topic: topic.to_string(),
                payload: payload.to_vec(),
                since: Instant::now(),
            });
            return Some(Vec::new());
        }
        None
    }

    fn connected(&mut self) -> Vec<Publish> {
        self.asked.clear();
        self.pending.clear();
        // Gen1 devices announce themselves when asked.
        vec![Publish {
            topic: "shellies/command".into(),
            payload: "announce".into(),
        }]
    }

    fn outbox(&mut self) -> Vec<Publish> {
        std::mem::take(&mut self.outbox)
    }

    fn released(&mut self) -> Vec<(String, Vec<u8>)> {
        let hold_for = self.hold_for;
        let (done, waiting): (Vec<Held>, Vec<Held>) = self
            .held
            .drain(..)
            .partition(|h| h.since.elapsed() >= hold_for);
        self.held = waiting;
        done.into_iter().map(|h| (h.topic, h.payload)).collect()
    }
}

/// A Shelly Gen2+ device ID, the default topic prefix: `shellydimmerg3-dcb4d9c25114`.
pub fn is_shelly_gen2(level: &str) -> bool {
    level.rsplit_once('-').is_some_and(|(model, id)| {
        model.len() > "shelly".len()
            && model.starts_with("shelly")
            && id.len() == 12
            && id.chars().all(|c| c.is_ascii_hexdigit())
    })
}

/// A new update for the Shelly `name` (`<model>-<id>`), with vendor and model.
fn shelly_update(name: &str, topic: &str) -> NodeUpdate {
    let mut u = update(
        format!("shelly:{name}"),
        name.to_string(),
        Protocol::Shelly,
        topic,
    );
    if let Some((model, _id)) = name.rsplit_once('-') {
        u.info = vec![
            ("vendor".into(), "Shelly".into()),
            ("model".into(), model.to_string()),
        ];
    }
    u
}

/// `<id>/online`: `true` or `false`.
fn online(u: &mut NodeUpdate, payload: &[u8]) {
    u.values = payload::parse(payload, "online");
    u.online = match u.values.first() {
        Some((_, Value::Bool(b))) => Some(*b),
        _ => None,
    };
}

fn gen1(topic: &str, parts: &[&str], payload: &[u8]) -> Option<Vec<NodeUpdate>> {
    let Some(&name) = parts.get(1) else {
        return Some(Vec::new());
    };
    match name {
        "announce" => return Some(announce(topic, payload).into_iter().collect()),
        "command" => return Some(Vec::new()),
        _ if !name.contains('-') => return None,
        _ => {}
    }
    let rest = &parts[2..];
    // relay/0/command, light/0/set, roller/0/command/pos, <id>/command.
    if rest.is_empty() || rest.contains(&"command") || rest.last() == Some(&"set") {
        return Some(Vec::new());
    }
    if rest == ["announce"] {
        return Some(announce(topic, payload).into_iter().collect());
    }
    let mut u = shelly_update(name, topic);
    if rest == ["online"] {
        online(&mut u, payload);
    } else {
        u.values = payload::parse(payload, &rest.join("/"));
    }
    Some(vec![u])
}

/// `shellies/announce` (also `shellies/<id>/announce`): who a Gen1 device is.
fn announce(topic: &str, payload: &[u8]) -> Option<NodeUpdate> {
    let msg = serde_json::from_slice::<serde_json::Value>(payload).ok()?;
    let name = msg["id"].as_str()?;
    let mut u = shelly_update(name, topic);
    u.info.push(("generation".into(), "1".into()));
    for (key, field) in [
        ("product_code", "model"),
        ("ip", "ip"),
        ("mac", "mac"),
        ("version", "fw_ver"),
    ] {
        if let Some(s) = msg[field].as_str() {
            u.info.push((key.to_string(), s.to_string()));
        }
    }
    Some(u)
}

/// The details in a Gen2+ device's info (`Shelly.GetDeviceInfo`, `announce`).
fn device_info(u: &mut NodeUpdate, info: &serde_json::Value) {
    let fields = [
        ("product_code", &info["model"]),
        ("generation", &info["gen"]),
        ("version", &info["ver"]),
        ("mac", &info["mac"]),
        ("app", &info["app"]),
    ];
    for (key, value) in fields {
        match value {
            serde_json::Value::String(s) => u.info.push((key.into(), s.clone())),
            serde_json::Value::Number(n) => u.info.push((key.into(), n.to_string())),
            _ => {}
        }
    }
}

/// A JSON-RPC request or reply (`{"id":1,"src":...,"method":...}`,
/// `{"id":1,"src":...,"dst":...,"result":{...}}`): not a device's state.
fn is_rpc(payload: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(payload).is_ok_and(|msg| {
        msg.get("src").is_some()
            && (msg.get("method").is_some()
                || msg.get("result").is_some()
                || msg.get("error").is_some())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tr(s: &mut Shelly, topic: &str, payload: &[u8]) -> Option<Vec<NodeUpdate>> {
        let parts: Vec<&str> = topic.split('/').filter(|p| !p.is_empty()).collect();
        s.translate(topic, &parts, payload)
    }

    /// The one update a message gives, to a new detector.
    fn one(topic: &str, payload: &[u8]) -> NodeUpdate {
        let mut updates = tr(&mut Shelly::new(), topic, payload).unwrap();
        assert_eq!(updates.len(), 1, "{updates:?}");
        updates.remove(0)
    }

    fn identity(model: &str) -> Vec<(String, String)> {
        vec![
            ("vendor".into(), "Shelly".into()),
            ("model".into(), model.into()),
        ]
    }

    const G3: &str = "shellydimmerg3-dcb4d9c25114";

    fn device_info_answer(id: u64) -> String {
        format!(
            r#"{{"id":{id},"src":"{G3}","dst":"{SRC}","result":{{"name":null,"id":"{G3}",
                "mac":"DCB4D9C25114","model":"S3DM-0010WW","gen":3,"ver":"1.4.0","app":"DimmerG3"}}}}"#
        )
    }

    #[test]
    fn gen1_values() {
        let u = one("shellies/shellyplug-s-ABC123/relay/0", b"on");
        assert_eq!(u.id, "shelly:shellyplug-s-ABC123");
        assert_eq!(
            (u.name.as_str(), u.protocol),
            ("shellyplug-s-ABC123", Protocol::Shelly)
        );
        assert_eq!(u.info, identity("shellyplug-s"));
        assert_eq!(u.values, vec![("relay/0".into(), Value::Text("on".into()))]);

        let u = one("shellies/shellyplug-s-ABC123/online", b"false");
        assert_eq!(u.online, Some(false));
        assert_eq!(u.values, vec![("online".into(), Value::Bool(false))]);
    }

    #[test]
    fn gen1_commands_are_not_values() {
        let s = &mut Shelly::new();
        for topic in [
            "shellies/shellydimmer2-D8BFC019E304/light/0/set",
            "shellies/shelly1-ABC123/relay/0/command",
            "shellies/shellyswitch25-ABC123/roller/0/command/pos",
            "shellies/shelly1-ABC123/command",
            "shellies/command",
        ] {
            assert_eq!(tr(s, topic, b"on"), Some(vec![]), "{topic}");
        }
        // Not a device under shellies/: left to the plain detector.
        assert_eq!(tr(s, "shellies/other/x", b"1"), None);
    }

    #[test]
    fn gen1_devices_are_asked_to_announce_themselves() {
        let mut s = Shelly::new();
        assert_eq!(
            s.connected(),
            [Publish {
                topic: "shellies/command".into(),
                payload: "announce".into()
            }]
        );
        let u = one(
            "shellies/announce",
            br#"{"id":"shellydimmer2-D8BFC019E304","model":"SHDM-2","mac":"D8BFC019E304",
                "ip":"192.168.86.31","fw_ver":"20230913-114008/v1.14.1"}"#,
        );
        assert_eq!(u.id, "shelly:shellydimmer2-D8BFC019E304");
        for kv in [
            ("model", "shellydimmer2"),
            ("product_code", "SHDM-2"),
            ("generation", "1"),
            ("ip", "192.168.86.31"),
            ("version", "20230913-114008/v1.14.1"),
        ] {
            assert!(
                u.info.contains(&(kv.0.into(), kv.1.into())),
                "{kv:?} in {:?}",
                u.info
            );
        }
    }

    #[test]
    fn gen2_status_with_the_default_prefix() {
        let u = one(
            &format!("{G3}/status/light:0"),
            br#"{"id":0,"output":true,"brightness":40,"aenergy":{"total":12.5}}"#,
        );
        assert_eq!(u.id, format!("shelly:{G3}"));
        assert_eq!(u.info, identity("shellydimmerg3"));
        assert!(
            u.values
                .contains(&("light:0.output".into(), Value::Bool(true)))
        );
        assert!(
            u.values
                .contains(&("light:0.brightness".into(), Value::Number(40.0)))
        );
        assert!(
            u.values
                .contains(&("light:0.aenergy.total".into(), Value::Number(12.5)))
        );
        assert_eq!(
            one("shellyplus1pm-A8032AB12345/x/y", b"1").values[0].0,
            "x/y"
        );

        // Online right away, and asked for its details.
        let mut s = Shelly::new();
        let u = tr(&mut s, &format!("{G3}/online"), b"true").unwrap();
        assert_eq!(u[0].online, Some(true));
        let asked = s.outbox();
        assert_eq!(asked[0].topic, format!("{G3}/rpc"));
        assert!(
            asked[0].payload.contains("Shelly.GetDeviceInfo"),
            "{}",
            asked[0].payload
        );
        let u = tr(
            &mut s,
            &format!("{SRC}/rpc"),
            device_info_answer(1).as_bytes(),
        )
        .unwrap();
        assert!(
            u[0].info
                .contains(&("product_code".into(), "S3DM-0010WW".into()))
        );
        assert!(u[0].info.contains(&("generation".into(), "3".into())));
    }

    #[test]
    fn a_prefix_of_its_own_is_learned_by_asking() {
        let mut s = Shelly::new();
        // Held back, and the device asked who it is.
        assert_eq!(tr(&mut s, "hall/dimmer/online", b"true"), Some(vec![]));
        let asked = s.outbox();
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0].topic, "hall/dimmer/rpc");
        let q: serde_json::Value = serde_json::from_str(&asked[0].payload).unwrap();
        assert_eq!((q["src"].as_str(), q["id"].as_u64()), (Some(SRC), Some(1)));
        // Our question comes back from the broker: not a value.
        assert_eq!(
            tr(&mut s, "hall/dimmer/rpc", asked[0].payload.as_bytes()),
            Some(vec![])
        );

        // The answer: the device, then the held message as its online state.
        let u = tr(
            &mut s,
            &format!("{SRC}/rpc"),
            device_info_answer(1).as_bytes(),
        )
        .unwrap();
        assert_eq!(u.len(), 2, "{u:?}");
        assert_eq!(u[0].id, format!("shelly:{G3}"));
        assert!(
            u[0].info
                .contains(&("model".into(), "shellydimmerg3".into()))
        );
        assert!(
            u[0].info
                .contains(&("topic_prefix".into(), "hall/dimmer".into()))
        );
        assert_eq!(
            (u[1].id.as_str(), u[1].online),
            (u[0].id.as_str(), Some(true))
        );
        assert!(s.released().is_empty());

        // From now on, its messages are the device's.
        let u = tr(&mut s, "hall/dimmer/status/light:0", br#"{"output":false}"#).unwrap();
        assert_eq!(u[0].id, format!("shelly:{G3}"));
        assert_eq!(
            u[0].values,
            vec![("light:0.output".into(), Value::Bool(false))]
        );
        let light_set =
            br#"{"id":1,"src":"smarthome","method":"Light.Set","params":{"id":0,"on":true}}"#;
        assert_eq!(tr(&mut s, "hall/dimmer/rpc", light_set), Some(vec![]));
        assert_eq!(
            tr(&mut s, "hall/dimmer/command/light:0", b"on"),
            Some(vec![])
        );
        // Not under it.
        assert_eq!(tr(&mut s, "hall/dimmers/x", b"1"), None);
    }

    #[test]
    fn a_prefix_of_its_own_is_learned_from_a_notification() {
        let mut s = Shelly::new();
        let note = format!(
            r#"{{"src":"{G3}","dst":"x/events","method":"NotifyStatus",
                "params":{{"ts":1,"light:0":{{"output":true}}}}}}"#
        );
        let u = tr(&mut s, "home/1st/hall/events/rpc", note.as_bytes()).unwrap();
        assert_eq!(u[0].id, format!("shelly:{G3}"));
        assert_eq!(
            u[0].values,
            vec![("light:0.output".into(), Value::Bool(true))]
        );
        let u = tr(&mut s, "home/1st/hall/online", b"false").unwrap();
        assert_eq!(
            (u[0].id.as_str(), u[0].online),
            (format!("shelly:{G3}").as_str(), Some(false))
        );
    }

    #[test]
    fn no_answer_passes_the_message_on() {
        let mut s = Shelly::holding_for(Duration::ZERO);
        assert_eq!(tr(&mut s, "home/sensor/online", b"true"), Some(vec![]));
        assert_eq!(
            s.released(),
            [("home/sensor/online".to_string(), b"true".to_vec())]
        );
        // Asked once per connection: now it's someone else's.
        assert_eq!(tr(&mut s, "home/sensor/online", b"false"), None);
        assert!(s.outbox().len() == 1);
        s.connected();
        assert_eq!(tr(&mut s, "home/sensor/online", b"false"), Some(vec![]));
        // Other payloads aren't a Shelly's online state.
        assert_eq!(tr(&mut s, "home/other/online", b"Online"), None);
    }

    #[test]
    fn gen2_announce_is_details_not_values() {
        let u = one(
            &format!("{G3}/announce"),
            br#"{"name":null,"id":"shellydimmerg3-dcb4d9c25114","mac":"DCB4D9C25114","slot":0,
                "model":"S3DM-0A101WWL","gen":3,"fw_id":"20261109-150209/2.2.0-g7968dca",
                "ver":"2.2.0","app":"DimmerG3","auth_en":false,"auth_domain":null}"#,
        );
        assert_eq!(u.id, format!("shelly:{G3}"));
        assert!(u.values.is_empty(), "{:?}", u.values);
        assert!(
            u.info
                .contains(&("product_code".into(), "S3DM-0A101WWL".into()))
        );
        assert!(u.info.contains(&("version".into(), "2.2.0".into())));
    }

    #[test]
    fn gen2_notifications() {
        let u = one(
            &format!("{G3}/events/rpc"),
            br#"{"src":"x","dst":"y","method":"NotifyStatus",
                "params":{"ts":1.5,"light:0":{"id":0,"output":false}}}"#,
        );
        assert_eq!(
            u.values,
            vec![
                ("light:0.id".into(), Value::Number(0.0)),
                ("light:0.output".into(), Value::Bool(false)),
            ]
        );
        let u = one(
            &format!("{G3}/events/rpc"),
            br#"{"method":"NotifyEvent","params":{"ts":1,"events":[
                {"component":"input:1","id":1,"event":"single_push","ts":1}]}}"#,
        );
        assert_eq!(
            u.values,
            vec![("input:1.event".into(), Value::Text("single_push".into()))]
        );
    }

    #[test]
    fn gen2_commands_and_replies() {
        let s = &mut Shelly::new();
        for topic in [
            format!("{G3}/rpc"),
            format!("{G3}/command/light:0"),
            format!("{G3}/debug/log"),
        ] {
            assert_eq!(tr(s, &topic, b"{}"), Some(vec![]), "{topic}");
        }
        let reply = format!(r#"{{"id":1,"src":"{G3}","dst":"smarthome","result":{{}}}}"#);
        assert_eq!(tr(s, "smarthome/rpc", reply.as_bytes()), Some(vec![]));
        // Something else on a topic ending in rpc isn't a Shelly's.
        assert_eq!(tr(s, "home/rpc", b"21"), None);
    }

    #[test]
    fn gen2_ids() {
        assert!(is_shelly_gen2(G3));
        assert!(is_shelly_gen2("shellyplus1pm-A8032AB12345"));
        assert!(!is_shelly_gen2("shelly-dcb4d9c25114"));
        assert!(!is_shelly_gen2("shellyplus1-abc"));
        assert!(!is_shelly_gen2("home"));
    }
}
