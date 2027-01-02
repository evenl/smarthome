//! The business logic: discovering nodes from the data sources, recognizing
//! them, keeping My devices and recording their value history.
//!
//! The hub is plain synchronous state. The daemon feeds it the sources'
//! events and frontend requests, and sends the [`Event`]s it produces to
//! every frontend. It doesn't know what kind of source data comes from.

use std::collections::{BTreeMap, BTreeSet};

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use crate::automation::{
    self, AutomationFile, CardInfo, CardState, FileRules, InputSource, RuleSet, RuleState,
    RuleStatus, Sent, TriggerState, WidgetKind, WidgetOptions, WidgetState,
};
use crate::battery::{self, ProfileSet};
use crate::catalog::Catalog;
use crate::config::LogConfig;
use crate::history::{self, History};
use crate::images;
use crate::log::{Level, LogFile};
use crate::mapper::{self, DeviceView, MapperFile, MapperRef, MapperSet};
use crate::model::ValueSpec;
use crate::monitor::{self, Monitor};
use crate::node::{Node, Protocol, Value};
use crate::protocol::{
    Automations, BatteryProfiles, Event, HistoryPage, HistoryQuery, MonitorState, Notification,
    Reply, Request, Snapshot, SourceState,
};
use crate::source::SourceCommand;
use crate::source::{NodeUpdate, SourceEvent};
use crate::store::{self, Location, LocationId, Saved, SavedDevice};

/// Changes returned for "All values".
pub const HISTORY_ROWS: usize = 1000;
/// Most changes returned for one value's graph.
pub const MAX_GRAPH_SAMPLES: usize = 20_000;
/// Longest friendly name accepted.
pub const MAX_NAME_LEN: usize = 40;
/// Where the automations' variables are kept, next to the config.
pub const VARIABLES_FILE: &str = "variables.toml";
/// Where the rules' and triggers' states are kept across restarts.
pub const STATE_FILE: &str = "automation_state.toml";
/// The automations folder, next to the config: every `.rhai` file in it.
pub const AUTOMATIONS_DIR: &str = "scripts/automation";
/// The mapper scripts, which turn device commands into MQTT messages.
pub const MAPPERS_DIR: &str = "scripts/mapper";
/// Most passes over the rules for one change, when rules set variables that
/// rules read.
const MAX_VARIABLE_ROUNDS: usize = 10;
/// The source shown with an automation's notification: "Automation", and
/// the device behind it if known, e.g. "Automation · Hall/Motion".
fn automation_source(cause: Option<&String>) -> String {
    match cause {
        Some(device) => format!("Automation · {device}"),
        None => "Automation".into(),
    }
}

/// The commands of one rule or trigger that turned or fired: the commands
/// (with their place in its `sends` list), the device behind it, and which
/// one it is.
type Outgoing = (
    Vec<(Option<usize>, Result<automation::Outgoing, String>)>,
    Option<String>,
    Sender,
);

/// Who sends commands: a rule turning on (`true`) or off, or a trigger.
#[derive(Debug, Clone)]
enum Sender {
    Rule(String, bool),
    Trigger(String),
}

/// What smarthomed is doing, for the `app_state()` input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AppState {
    /// From the start until every source has connected (at most
    /// [`START_MS`]).
    Start,
    Running,
    /// Shutting down: the last pass of the rules.
    Stopping,
}

/// The longest the start lasts when a source doesn't connect.
const START_MS: i64 = 30_000;

/// The rules that send their current state again (`resend`) in the next pass.
#[derive(Debug, Default)]
enum Resend {
    #[default]
    None,
    All,
    Files(BTreeSet<String>),
}

impl Sender {
    fn name(&self) -> &str {
        match self {
            Sender::Rule(name, _) | Sender::Trigger(name) => name,
        }
    }
}

/// A device's model, for choosing its mapper: as it reported it (e.g.
/// `shellydimmer2`), else its catalog entry's.
fn node_model(node: &Node) -> Option<&str> {
    node.info
        .get("model")
        .map(String::as_str)
        .or_else(|| node.recognition.model.as_ref().map(|m| m.model.as_str()))
}

/// What a mapper sees of a device. Its prefix is the topic its messages
/// are under: a Zigbee2MQTT device's own topic (as it reported on, else its
/// availability topic's, else the one in Zigbee2MQTT's device list, so it
/// can be controlled before it has said anything), a Shelly's learned prefix
/// (or `shellies/<name>`), else what its topics have in common.
fn device_view(node: &Node) -> DeviceView {
    let topics: Vec<String> = node.topics.iter().cloned().collect();
    let usable: Vec<&String> = topics
        .iter()
        .filter(|t| !t.ends_with("/availability"))
        .collect();
    let gen1 = format!("shellies/{}", node.name);
    let prefix = match node.protocol {
        Protocol::Zigbee2mqtt => usable
            .first()
            .map(|t| t.to_string())
            .or_else(|| {
                topics
                    .iter()
                    .find_map(|t| t.strip_suffix("/availability").map(str::to_string))
            })
            .or_else(|| node.info.get("topic").cloned()),
        Protocol::Shelly => node
            .info
            .get("topic_prefix")
            .cloned()
            .or_else(|| {
                topics
                    .iter()
                    .any(|t| t.starts_with(&format!("{gen1}/")))
                    .then_some(gen1)
            })
            // Gen2+: what comes before its own topics' endings.
            .or_else(|| {
                topics.iter().find_map(|t| {
                    ["/events/rpc", "/status/", "/online"]
                        .iter()
                        .find_map(|end| t.find(end).map(|i| t[..i].to_string()))
                })
            }),
        _ => None,
    }
    .unwrap_or_else(|| common_prefix(&usable));
    DeviceView {
        id: node.id.clone(),
        name: node.name.clone(),
        protocol: node.protocol.name().to_string(),
        model: node_model(node).map(str::to_string),
        vendor: node.info.get("vendor").cloned(),
        prefix,
        topics,
        values: node
            .properties
            .iter()
            .map(|(k, p)| (k.clone(), p.value.clone()))
            .collect(),
    }
}

/// The topic levels all `topics` start with; for a single topic, all but
/// its last level.
fn common_prefix(topics: &[&String]) -> String {
    let Some(first) = topics.first() else {
        return String::new();
    };
    let mut levels: Vec<&str> = first.split('/').collect();
    if topics.len() == 1 {
        levels.pop();
    }
    for topic in &topics[1..] {
        let other: Vec<&str> = topic.split('/').collect();
        let same = levels
            .iter()
            .zip(&other)
            .take_while(|(a, b)| a == b)
            .count();
        levels.truncate(same);
    }
    levels.join("/")
}

/// A value that can be set but isn't in the catalog: typed by its value now.
fn spec_for(key: &str, value: &Value) -> ValueSpec {
    let ty = match value {
        Value::Bool(_) => crate::model::ValueType::Bool,
        Value::Number(_) => crate::model::ValueType::Number,
        _ => crate::model::ValueType::Text,
    };
    ValueSpec {
        key: key.to_string(),
        ty,
        description: None,
        access: crate::model::Access::ReadWrite,
        unit: None,
        min: None,
        max: None,
        values: None,
        true_value: None,
        false_value: None,
        history: true,
    }
}

/// The inputs and their values, for the log: "door = true, t = no value".
fn inputs_text(inputs: &[automation::RuleInput], values: &[Option<Value>]) -> String {
    inputs
        .iter()
        .zip(values)
        .map(|(input, value)| match value {
            Some(v) => format!("{} = {v}", input.name),
            None => format!("{} = no value", input.name),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Most notifications kept of each level; the oldest go first.
const MAX_NOTIFICATIONS: usize = 100;
/// How long `z` snoozes an automation's notification.
pub const SNOOZE_MS: i64 = 3_600_000;

pub struct Hub {
    /// The frontend of the request being handled, e.g. "TUI pts/5".
    frontend: Option<String>,
    sources: Vec<SourceState>,
    nodes: BTreeMap<String, Node>,
    devices: Vec<SavedDevice>,
    locations: Vec<Location>,
    monitors: Vec<Monitor>,
    profiles: BatteryProfiles,
    /// The profiles, ready to work out levels.
    profile_set: ProfileSet,
    /// What each monitor measures, as last sent.
    states: Vec<MonitorState>,
    /// Monitors are on (`[monitors] enabled`); when off, nothing is worked
    /// out and nothing is notified.
    monitors_enabled: bool,
    /// Notifications for the user, oldest first.
    notifications: Vec<Notification>,
    last_notification: u64,
    /// Monitors (device ID, key) whose condition holds, with the
    /// notification raised for it (which may have been dismissed since).
    triggered: BTreeMap<(String, String), u64>,
    /// Monitors (device ID, key) whose value has been silent too long, with
    /// the notification raised for it.
    silent: BTreeMap<(String, String), u64>,
    /// When the hub started (unix ms): silence is counted from no earlier.
    started_at: i64,
    /// The profiles file and its modification time when last read.
    profiles_file: Option<(PathBuf, Option<SystemTime>)>,
    automations: Automations,
    /// The rules, ready to evaluate.
    rule_set: RuleSet,
    /// The state of each rule (in the order of `automations.rules`), as last sent.
    rule_states: Vec<RuleState>,
    /// Rules (by lower-case name) that are on and notified, with the
    /// notification raised (which may have been dismissed since).
    /// When it is raised again (repeat or snooze), if it is.
    rule_notified: BTreeMap<String, (u64, Option<i64>)>,
    /// The state of each trigger (in the order of `automations.triggers`).
    trigger_states: Vec<TriggerState>,
    /// The automation files' mistakes as last logged ("file: error").
    automation_errors: Vec<String>,
    /// Commands for the sources (by index), to control devices.
    outbox: Vec<(usize, SourceCommand)>,
    /// The notification log file, if one is written.
    log_file: Option<LogFile>,
    /// The least important notifications kept (more detail isn't made).
    log_level: Level,
    /// The least important ones the main menu shows at first.
    window_level: Level,
    /// The notifications changed since the frontends were told.
    notifications_dirty: bool,
    /// The device (as "Location/Name") behind each rule's condition last
    /// turning true, by lower-case rule name...
    rule_causes: BTreeMap<String, String>,
    /// ...and behind each variable's last change by a rule or trigger, by ID.
    variable_causes: BTreeMap<String, String>,
    /// The device and keys of the message being applied, for the triggers
    /// that fire on every message.
    reported: Option<(String, Vec<String>)>,
    /// The button (ID) being pressed, for its `button(name)` inputs.
    pressed: Option<String>,
    /// What each card's widgets show (in the order of `automations.cards`).
    card_states: Vec<CardState>,
    /// What smarthomed is doing (`app_state()`)...
    app_state: AppState,
    /// ...and the files just loaded again, whose inputs say "reload".
    reloaded: BTreeSet<String>,
    resend: Resend,
    /// Added to the clock for rule timers (tests move time forward).
    clock_offset: i64,
    /// Where home is (latitude, longitude), for the sun in `clock()`.
    home: Option<(f64, f64)>,
    /// The mappers in use (the starter ones until a folder is watched)...
    mappers: MapperSet,
    /// ...their folder, and its files by name.
    mappers_dir: Option<PathBuf>,
    mapper_files: BTreeMap<String, LoadedMapper>,
    /// The mapper files' mistakes as last logged ("file: error").
    mapper_errors: Vec<String>,
    /// The values of each device that can be set, as last sent.
    controls: BTreeMap<String, Vec<ValueSpec>>,
    /// Where the cards' images are (`images/`)...
    images_dir: Option<PathBuf>,
    /// ...and the image mistakes logged ("card: widget: error"), each once
    /// while it lasts.
    image_errors: BTreeSet<String>,
    /// The automations folder...
    automations_dir: Option<PathBuf>,
    /// ...and its files, by name.
    automation_files: BTreeMap<String, LoadedFile>,
    /// The value of each declared variable, in declaration order.
    variables: Vec<(String, Value)>,
    /// Values read from the variables file, used when a variable is declared.
    saved_variables: BTreeMap<String, Value>,
    /// Where the variables are saved; `None` keeps them in memory (tests).
    variables_file: Option<PathBuf>,
    /// `automation_state.toml`, and what was last written to it.
    state_file: Option<PathBuf>,
    saved_state: String,
    /// Where My devices are saved; `None` keeps them in memory (tests).
    store_path: Option<PathBuf>,
    catalog: Catalog,
    history: Option<History>,
    /// The user's `catalog.toml`, where devices' values can be added.
    catalog_file: Option<PathBuf>,
    message_count: u64,
    reported_count: u64,
    seq: u64,
    events: Vec<(u64, Event)>,
}

impl Hub {
    /// `sources` are the data sources whose events will arrive, by index.
    pub fn new(
        sources: Vec<SourceState>,
        store_path: Option<PathBuf>,
        saved: Saved,
        catalog: Catalog,
        history: Option<History>,
    ) -> Self {
        let mut hub = Self {
            frontend: None,
            sources,
            nodes: BTreeMap::new(),
            devices: saved.devices,
            locations: saved.locations,
            monitors: saved.monitors,
            profiles: BatteryProfiles::default(),
            profile_set: ProfileSet::none(),
            states: Vec::new(),
            monitors_enabled: true,
            notifications: Vec::new(),
            last_notification: 0,
            triggered: BTreeMap::new(),
            profiles_file: None,
            automations: Automations::default(),
            rule_set: RuleSet::none(),
            rule_states: Vec::new(),
            rule_notified: BTreeMap::new(),
            trigger_states: Vec::new(),
            automation_errors: Vec::new(),
            outbox: Vec::new(),
            log_file: None,
            log_level: Level::Info,
            window_level: Level::Info,
            notifications_dirty: false,
            rule_causes: BTreeMap::new(),
            variable_causes: BTreeMap::new(),
            reported: None,
            pressed: None,
            card_states: Vec::new(),
            app_state: AppState::Start,
            reloaded: BTreeSet::new(),
            resend: Resend::None,
            clock_offset: 0,
            silent: BTreeMap::new(),
            started_at: history::now_ms(),
            home: None,
            mappers: MapperSet::starter(),
            mappers_dir: None,
            mapper_files: BTreeMap::new(),
            mapper_errors: Vec::new(),
            controls: BTreeMap::new(),
            images_dir: None,
            image_errors: BTreeSet::new(),
            automations_dir: None,
            automation_files: BTreeMap::new(),
            variables: Vec::new(),
            saved_variables: BTreeMap::new(),
            variables_file: None,
            state_file: None,
            saved_state: String::new(),
            store_path,
            catalog,
            catalog_file: None,
            history,
            message_count: 0,
            reported_count: 0,
            seq: 0,
            events: Vec::new(),
        };
        hub.states = hub.compute_states();
        hub
    }

    pub fn nodes(&self) -> &BTreeMap<String, Node> {
        &self.nodes
    }

    pub fn devices(&self) -> &[SavedDevice] {
        &self.devices
    }

    pub fn monitors(&self) -> &[Monitor] {
        &self.monitors
    }

    pub fn locations(&self) -> &[Location] {
        &self.locations
    }

    pub fn sources(&self) -> &[SourceState] {
        &self.sources
    }

    pub fn message_count(&self) -> u64 {
        self.message_count
    }

    pub fn history(&self) -> Option<&History> {
        self.history.as_ref()
    }

    /// Events produced since the last call, with their sequence numbers.
    pub fn take_events(&mut self) -> Vec<(u64, Event)> {
        // The notifications once, however many changes made them.
        if std::mem::take(&mut self.notifications_dirty) {
            self.emit(Event::Notifications(self.notifications.clone()));
        }
        std::mem::take(&mut self.events)
    }

    /// The commands for the sources since last asked: (source, command).
    pub fn take_commands(&mut self) -> Vec<(usize, SourceCommand)> {
        std::mem::take(&mut self.outbox)
    }

    /// Sends an automation's command (`who` names the rule or trigger),
    /// logging it; while paused it is only logged.
    /// Sends a command of rule or trigger `who`; what became of it.
    fn send_command(
        &mut self,
        out: Result<automation::Outgoing, String>,
        cause: Option<&String>,
        who: &str,
    ) -> Sent {
        let source = automation_source(cause);
        let at = self.rule_clock();
        let out = match out {
            Ok(out) => out,
            Err(e) => {
                self.log(Level::Error, &source, format!("{who}: {e}"), false);
                return Sent {
                    at,
                    value: None,
                    problem: Some(e),
                };
            }
        };
        let value = Some(out.value_text());
        if self.automations.paused {
            let text = format!("{who}: paused, didn't send {}", out.label());
            self.log(Level::Info, &source, text, false);
            return Sent {
                at,
                value,
                problem: Some("paused, not sent".into()),
            };
        }
        match self.command_for(&out) {
            Ok(commands) => {
                self.outbox.extend(commands);
                self.log(
                    Level::Debug,
                    &source,
                    format!("{who} sent {}", out.label()),
                    false,
                );
                Sent {
                    at,
                    value,
                    problem: None,
                }
            }
            Err(e) => {
                self.log(Level::Error, &source, format!("{who}: {e}"), false);
                Sent {
                    at,
                    value,
                    problem: Some(e),
                }
            }
        }
    }

    /// Sends the commands of rules or triggers: (commands, cause, who), and
    /// notes in their states what became of those in their `sends` lists.
    fn send_all(&mut self, outgoing: Vec<Outgoing>) {
        for (commands, cause, who) in outgoing {
            for (n, command) in commands {
                let sent = self.send_command(command, cause.as_ref(), who.name());
                let Some(n) = n else { continue };
                let list = match &who {
                    Sender::Rule(name, on) => self
                        .rule_states
                        .iter_mut()
                        .find(|s| s.name == *name)
                        .map(|s| if *on { &mut s.sent_on } else { &mut s.sent_off }),
                    Sender::Trigger(name) => self
                        .trigger_states
                        .iter_mut()
                        .find(|s| s.name == *name)
                        .map(|s| &mut s.sent),
                };
                if let Some(slot) = list.and_then(|l| l.get_mut(n)) {
                    *slot = Some(sent);
                }
            }
        }
    }

    /// The source commands for an automation's command.
    fn command_for(
        &self,
        out: &automation::Outgoing,
    ) -> Result<Vec<(usize, SourceCommand)>, String> {
        match out {
            automation::Outgoing::Device { device, values } => {
                let id = self.resolve_device(device)?;
                self.device_command(&id, values)
            }
            automation::Outgoing::Publish { topic, payload } => {
                let source = self
                    .sources
                    .iter()
                    .position(|s| s.kind == "mqtt")
                    .ok_or("There is no MQTT source to publish with")?;
                Ok(vec![(
                    source,
                    SourceCommand::Publish {
                        topic: topic.clone(),
                        payload: payload.clone().into_bytes(),
                    },
                )])
            }
        }
    }

    /// The messages setting `values` of device `id` together, made by the
    /// device's mapper (see `scripts/mapper`).
    fn device_command(
        &self,
        id: &str,
        values: &[(String, Value)],
    ) -> Result<Vec<(usize, SourceCommand)>, String> {
        let label = self.device_label(id);
        let node = self
            .nodes
            .get(id)
            .ok_or_else(|| format!("{label} hasn't been seen yet"))?;
        let mapper = self.mapper_for(node).ok_or_else(|| {
            format!(
                "{label} can't be controlled: no mapper in {MAPPERS_DIR} is for {} devices{}; \
                 write one, or use publish(topic, payload)",
                node.protocol.name(),
                node_model(node).map_or(String::new(), |m| format!(" of model {m}"))
            )
        })?;
        let options = self.mappers.options(mapper);
        if values.iter().all(|(k, _)| options.contains(k)) {
            let keys: Vec<&str> = values.iter().map(|(k, _)| k.as_str()).collect();
            return Err(format!(
                "{} of {label} can only be given together with a value to set",
                keys.join(", ")
            ));
        }
        for (key, _) in values.iter().filter(|(k, _)| !options.contains(k)) {
            let spec = node.recognition.model.as_ref().and_then(|m| m.value(key));
            match self.mappers.keys(mapper) {
                Some(keys) if !keys.iter().any(|k| k == key) => {
                    return Err(format!(
                        "{key} of {label} can't be set (its mapper, {}, sets {}{})",
                        self.mappers.label(mapper),
                        keys.join(", "),
                        if options.is_empty() {
                            String::new()
                        } else {
                            format!(", with {}", options.join(", "))
                        }
                    ));
                }
                None if spec.is_some_and(|s| !s.access.writable()) => {
                    return Err(format!(
                        "{key} of {label} can't be set (the catalog says read only)"
                    ));
                }
                _ => {}
            }
        }
        let view = device_view(node);
        if view.prefix.is_empty() {
            return Err(format!("{label} hasn't reported on a topic yet"));
        }
        let messages = self
            .mappers
            .command(mapper, &view, values)
            .map_err(|e| format!("{label} {}: {e}", automation::values_text(values)))?;
        let source = self
            .sources
            .iter()
            .position(|s| s.name == node.source)
            .unwrap_or(0);
        Ok(messages
            .into_iter()
            .map(|m| {
                (
                    source,
                    SourceCommand::Publish {
                        topic: m.topic,
                        payload: m.payload.into_bytes(),
                    },
                )
            })
            .collect())
    }

    /// The mapper of a device, if one is for it.
    fn mapper_for(&self, node: &Node) -> Option<MapperRef> {
        self.mappers.find(node.protocol.name(), node_model(node))
    }

    /// The values of each device that can be set: those its mapper lists
    /// (that the device has or its catalog entry knows), or else those the
    /// catalog marks writable. Devices without a mapper have none.
    fn controls_map(&self) -> BTreeMap<String, Vec<ValueSpec>> {
        let mut map = BTreeMap::new();
        for node in self.nodes.values() {
            let Some(mapper) = self.mapper_for(node) else {
                continue;
            };
            let model = node.recognition.model.as_ref();
            let specs: Vec<ValueSpec> = match self.mappers.keys(mapper) {
                Some(keys) => keys
                    .iter()
                    .filter_map(|key| {
                        let mut spec = match model.and_then(|m| m.value(key)) {
                            Some(spec) => spec.clone(),
                            None => spec_for(key, &node.properties.get(key)?.value),
                        };
                        spec.access = crate::model::Access::ReadWrite;
                        Some(spec)
                    })
                    .collect(),
                None => model
                    .map(|m| {
                        m.values
                            .iter()
                            .filter(|v| v.access.writable())
                            .cloned()
                            .collect()
                    })
                    .unwrap_or_default(),
            };
            if !specs.is_empty() {
                map.insert(node.id.clone(), specs);
            }
        }
        map
    }

    /// Tells the frontends when the values that can be set changed.
    fn update_controls(&mut self) {
        let controls = self.controls_map();
        if controls != self.controls {
            self.controls = controls.clone();
            self.emit(Event::Controls(controls));
        }
    }

    /// Starts watching the mapper folder (`scripts/mapper` in `dir`); a
    /// missing folder is created with the starter mappers.
    pub fn watch_mappers(&mut self, dir: &Path) {
        let folder = dir.join(MAPPERS_DIR);
        if !folder.exists() {
            let made = std::fs::create_dir_all(&folder).and_then(|()| {
                mapper::STARTER_MAPPERS
                    .iter()
                    .try_for_each(|(name, text)| std::fs::write(folder.join(name), text))
            });
            if let Err(e) = made {
                eprintln!("Can't create {}: {e}", folder.display());
            }
        }
        self.mappers_dir = Some(folder);
        self.reload_mappers(true);
    }

    /// Reads the mapper files again if any changed (or `force`). A file
    /// with a mistake keeps its last good version.
    fn reload_mappers(&mut self, force: bool) {
        let Some(folder) = &self.mappers_dir else {
            return;
        };
        let listed: BTreeMap<String, (PathBuf, Option<SystemTime>)> =
            match std::fs::read_dir(folder) {
                Ok(entries) => entries
                    .filter_map(Result::ok)
                    .map(|e| e.path())
                    .filter(|p| p.extension().is_some_and(|x| x == "rhai") && p.is_file())
                    .map(|p| {
                        let modified = std::fs::metadata(&p).and_then(|m| m.modified()).ok();
                        let name = p
                            .file_name()
                            .map_or(String::new(), |n| n.to_string_lossy().into_owned());
                        (name, (p, modified))
                    })
                    .collect(),
                Err(_) => BTreeMap::new(),
            };
        let same = listed.len() == self.mapper_files.len()
            && listed.iter().all(|(name, (_, modified))| {
                self.mapper_files
                    .get(name)
                    .is_some_and(|f| f.modified == *modified)
            });
        if same && !force {
            return;
        }
        let mut files = BTreeMap::new();
        for (name, (path, modified)) in listed {
            let before = self.mapper_files.remove(&name);
            let file = match before {
                Some(f) if f.modified == modified && !force => f,
                before => {
                    let good = before.and_then(|f| f.good);
                    match MapperFile::load(&path) {
                        Ok(m) => LoadedMapper {
                            modified,
                            good: Some(Arc::new(m)),
                            error: None,
                        },
                        Err(e) => LoadedMapper {
                            modified,
                            good,
                            error: Some(e),
                        },
                    }
                }
            };
            files.insert(name, file);
        }
        self.mapper_files = files;
        self.mappers = MapperSet::new(
            self.mapper_files
                .values()
                .filter_map(|f| f.good.clone())
                .collect(),
        );
        self.automations.mappers = self
            .mapper_files
            .iter()
            .map(|(name, f)| AutomationFile {
                name: name.clone(),
                error: f.error.as_ref().map(|e| match &f.good {
                    Some(_) => format!("{e} (its last good version is used)"),
                    None => e.clone(),
                }),
            })
            .collect();
        let errors: Vec<String> = self
            .automations
            .mappers
            .iter()
            .filter_map(|f| Some(format!("{}: {}", f.name, f.error.as_ref()?)))
            .collect();
        let new: Vec<String> = errors
            .iter()
            .filter(|e| !self.mapper_errors.contains(e))
            .cloned()
            .collect();
        for e in new {
            self.log(Level::Error, "Mappers", e, false);
        }
        self.mapper_errors = errors;
        self.emit(Event::Automations(Box::new(self.automations.clone())));
        self.update_controls();
    }

    /// Sets a device's value by hand (from the TUI), paused or not.
    fn set_device_value(&mut self, id: &str, key: &str, value: Value) -> Result<String, String> {
        let commands = self.device_command(id, &[(key.to_string(), value.clone())])?;
        self.outbox.extend(commands);
        let text = format!("{} {key} = {value}, set by hand", self.device_label(id));
        let source = self.by_hand("My devices");
        self.log(Level::Debug, &source, text, false);
        Ok(format!("Sent {key} = {value} to {}", self.device_label(id)))
    }

    /// Where the user's `catalog.toml` is (values are added to it).
    pub fn use_catalog_file(&mut self, path: PathBuf) {
        self.catalog_file = Some(path);
    }

    /// Adds the values device `id` sends that its catalog model doesn't
    /// list to the user's `catalog.toml`: a whole entry for its vendor and
    /// model (the model's values plus the new ones, typed from what was
    /// sent) is appended, which wins over earlier ones. Then the catalog
    /// is read again.
    fn add_to_model(&mut self, id: &str) -> Result<String, String> {
        let path = self
            .catalog_file
            .clone()
            .ok_or("There is no catalog.toml to add to")?;
        let label = self.device_label(id);
        let node = self
            .nodes
            .get(id)
            .ok_or_else(|| format!("{label} hasn't been seen yet"))?;
        let (Some(model_name), vendor) = (node.info.get("model"), node.info.get("vendor")) else {
            return Err(format!(
                "{label} doesn't say its model, so it can't have a catalog entry"
            ));
        };
        let mut model = match &node.recognition.model {
            Some(m) => (**m).clone(),
            None => crate::catalog::DeviceModel {
                vendor: vendor.cloned(),
                model: model_name.clone(),
                kind: node.recognition.kind,
                name: node.recognition.product.clone(),
                values: Vec::new(),
            },
        };
        // Adding values doesn't change what's recorded: values a model
        // doesn't list aren't recorded, so they come in with history = false;
        // a device without a model records everything, so a new entry keeps
        // recording them.
        let extends = !model.values.is_empty();
        let guessed: Vec<_> = node
            .properties
            .iter()
            .filter(|(k, _)| model.value(k).is_none() && *k != "availability")
            .filter_map(|(k, p)| crate::catalog::guess_spec(k, &p.value))
            .map(|mut spec| {
                spec.history = !extends;
                spec
            })
            .collect();
        if guessed.is_empty() {
            return Err(format!(
                "{label}: every value it sends is in its model already"
            ));
        }
        let keys: Vec<String> = guessed.iter().map(|g| g.key.clone()).collect();
        model.values.extend(guessed);
        let comment = format!(
            "Added by smarthome {} from {label} ({id}); it replaces any entry above for \
             this model. Check the values marked \"guessed\".",
            chrono::Local::now().format("%Y-%m-%d")
        );
        let entry = crate::catalog::entry_text(&model, &keys, &comment);
        let old = std::fs::read_to_string(&path).unwrap_or_default();
        let text = format!("{old}{entry}");
        let catalog = Catalog::load_text(&text).map_err(|e| format!("{e:#}"))?;
        std::fs::write(&path, &text).map_err(|e| format!("Can't write {}: {e}", path.display()))?;
        self.catalog = catalog;
        // Every device of that model is recognized again.
        let ids: Vec<String> = self.nodes.keys().cloned().collect();
        for id in ids {
            let node = self.nodes.get_mut(&id).expect("listed");
            let before = node.recognition.clone();
            self.catalog.update(node);
            if node.recognition != before {
                let event = Event::Node(Box::new(node.clone()));
                self.emit(event);
            }
        }
        let vendor = model.vendor.as_deref().unwrap_or("");
        let text = format!(
            "Added {} to the model of {vendor} {} in {}: {}",
            if keys.len() == 1 {
                "1 value".to_string()
            } else {
                format!("{} values", keys.len())
            },
            model.model,
            path.display(),
            keys.join(", ")
        );
        self.log(Level::Info, "My devices", text.clone(), false);
        Ok(text)
    }

    /// Pauses (or resumes) the automations' commands.
    fn pause_automations(&mut self, paused: bool) -> Result<String, String> {
        if self.automations.paused == paused {
            return Err(if paused {
                "Already paused"
            } else {
                "Not paused"
            }
            .into());
        }
        self.automations.paused = paused;
        self.emit(Event::Automations(Box::new(self.automations.clone())));
        let text = if paused {
            "Automations paused: commands to devices aren't sent"
        } else {
            "Automations resumed: commands to devices are sent again"
        };
        let source = self.by_hand("Automations");
        self.log(Level::Info, &source, text.into(), false);
        Ok(text.into())
    }

    /// Sets up the notification log from `[log]`: the file (read back, so
    /// the notifications survive a restart) and the levels. `dir` is the
    /// config file's folder.
    pub fn use_log(&mut self, config: &LogConfig, dir: &Path) {
        self.window_level = config.window_level;
        // Debug entries are cheap and the main menu can show them; trace
        // only when the file or the window wants it.
        self.log_level = config.file_level.max(config.window_level).max(Level::Debug);
        let Some(path) = config.file_path(dir) else {
            return;
        };
        let mut file = LogFile::new(
            path,
            config.file_level,
            config.max_size_mb.max(1) * 1_000_000,
        );
        let now = history::now_ms();
        for mut n in file.read_back() {
            self.last_notification = self.last_notification.max(n.id);
            // What it told about may be over: the daemon was stopped. If
            // it still holds, it is notified again.
            if n.lasting && n.ended.is_none() {
                n.ended = Some(now);
                file.ended(&n);
            }
            self.notifications.push(n);
        }
        let levels: Vec<Level> = self.notifications.iter().map(|n| n.level).collect();
        for level in levels {
            self.trim_level(level);
        }
        self.log_file = Some(file);
        self.notifications_dirty = true;
    }

    /// Whether entries of `level` are made.
    fn logs(&self, level: Level) -> bool {
        level <= self.log_level
    }

    /// Adds a notification to the log, if its level is kept: to the main
    /// menu's list (dropping the oldest of its level beyond
    /// [`MAX_NOTIFICATIONS`]) and the file.
    fn log(&mut self, level: Level, source: &str, text: String, lasting: bool) -> Option<u64> {
        if !self.logs(level) {
            return None;
        }
        self.last_notification += 1;
        let id = self.last_notification;
        let n = Notification {
            id,
            created: history::now_ms(),
            source: source.into(),
            text,
            ended: None,
            level,
            lasting,
        };
        if let Some(file) = &mut self.log_file {
            file.added(&n);
        }
        self.notifications.push(n);
        self.trim_level(level);
        self.notifications_dirty = true;
        Some(id)
    }

    /// Keeps the newest [`MAX_NOTIFICATIONS`] of a level.
    fn trim_level(&mut self, level: Level) {
        let count = self
            .notifications
            .iter()
            .filter(|n| n.level == level)
            .count();
        let mut extra = count.saturating_sub(MAX_NOTIFICATIONS);
        self.notifications.retain(|n| {
            let drop = extra > 0 && n.level == level;
            if drop {
                extra -= 1;
            }
            !drop
        });
    }

    /// Sets variables (by ID) set by rules or triggers, logging each change
    /// with the device behind it; true if any changed.
    fn apply_sets(&mut self, sets: Vec<(String, Value)>) -> bool {
        let mut entries = Vec::new();
        for (id, value) in sets {
            if let Some((_, v)) = self.variables.iter_mut().find(|(n, _)| *n == id)
                && *v != value
            {
                let old = std::mem::replace(v, value.clone());
                entries.push((
                    Level::Debug,
                    automation_source(self.variable_causes.get(&id)),
                    format!("{} = {value} (was {old})", automation::variable_name(&id)),
                ));
            }
        }
        let changed = !entries.is_empty();
        self.log_all(entries);
        changed
    }

    /// Writes log entries collected while the hub was borrowed.
    fn log_all(&mut self, entries: Vec<(Level, String, String)>) {
        for (level, source, text) in entries {
            self.log(level, &source, text, false);
        }
    }

    fn emit(&mut self, event: Event) {
        self.seq += 1;
        self.events.push((self.seq, event));
    }

    /// Reports the message count if it changed; called about once a second.
    pub fn on_tick(&mut self) {
        if self.message_count != self.reported_count {
            self.reported_count = self.message_count;
            self.emit(Event::MessageCount(self.message_count));
        }
        self.reload_profiles(false);
        self.reload_automations(false);
        self.reload_mappers(false);
        self.check_started();
        if self.check_silence() {
            self.update_levels();
        }
        // Delays and repeats run out with time.
        if !self.rule_set.is_empty() {
            self.update_rules(false);
        }
    }

    /// Where home is, for sunrise and sunset in `clock()`.
    /// Where the cards' images are.
    pub fn use_images(&mut self, dir: PathBuf) {
        self.images_dir = Some(dir);
    }

    pub fn use_home(&mut self, home: Option<(f64, f64)>) {
        self.home = home;
        self.rule_set.set_home(home);
    }

    /// The `clock()` input's value: the local time to the minute.
    fn clock_value(&self) -> Value {
        use chrono::TimeZone;
        let now = chrono::Local
            .timestamp_millis_opt(self.rule_clock())
            .single()
            .unwrap_or_else(chrono::Local::now);
        Value::Text(now.format("%Y-%m-%d %H:%M").to_string())
    }

    /// The time for rule timers (unix ms).
    fn rule_clock(&self) -> i64 {
        history::now_ms() + self.clock_offset
    }

    /// The `app_state()` input's value for a rule or trigger of `file`.
    fn app_state_value(&self, file: &str) -> Value {
        let state = match self.app_state {
            AppState::Start => "start",
            AppState::Stopping => "stopping",
            AppState::Running if self.reloaded.contains(file) => "reload",
            AppState::Running => "running",
        };
        Value::Text(state.into())
    }

    /// The start is over once every source has connected, or after
    /// [`START_MS`]: `app_state()` says "running", and the rules with
    /// `resend` send their state again.
    fn check_started(&mut self) {
        if self.app_state != AppState::Start {
            return;
        }
        let connected = self
            .sources
            .iter()
            .all(|s| s.status == crate::protocol::ConnStatus::Connected);
        if !connected && self.rule_clock() - self.started_at < START_MS {
            return;
        }
        self.app_state = AppState::Running;
        self.resend = Resend::All;
        self.update_rules(true);
        self.resend = Resend::None;
    }

    /// smarthomed is stopping: a last pass of the rules and triggers with
    /// `app_state()` saying "stopping" (their commands go out before it
    /// stops).
    pub fn stopping(&mut self) {
        self.app_state = AppState::Stopping;
        if !self.rule_set.is_empty() {
            self.update_rules(true);
        }
    }

    /// Moves the rule timers' clock forward, then ticks.
    #[cfg(test)]
    pub(crate) fn advance(&mut self, ms: i64) {
        self.clock_offset += ms;
        self.on_tick();
    }

    /// Reads the battery profiles from `path`, and again whenever it changes.
    /// A missing file is made with some common profiles.
    pub fn watch_profiles(&mut self, path: &Path) {
        if !path.exists()
            && let Err(e) = std::fs::write(path, battery::STARTER_PROFILES)
        {
            eprintln!("Can't create {}: {e}", path.display());
        }
        self.profiles.file = Some(path.display().to_string());
        self.profiles_file = Some((path.to_path_buf(), None));
        self.reload_profiles(true);
    }

    /// Re-reads the profiles file if it changed (or `force`).
    fn reload_profiles(&mut self, force: bool) {
        let Some((path, seen)) = &mut self.profiles_file else {
            return;
        };
        let modified = std::fs::metadata(&*path).and_then(|m| m.modified()).ok();
        if !force && modified == *seen {
            return;
        }
        *seen = modified;
        match ProfileSet::load(path) {
            Ok(set) => {
                self.profiles.profiles = set.profiles();
                self.profiles.error = None;
                self.profile_set = set;
            }
            // Keep the last good profiles, and say what's wrong.
            Err(e) => self.profiles.error = Some(e),
        }
        self.emit(Event::BatteryProfiles(self.profiles.clone()));
        self.update_levels();
    }

    #[cfg(test)]
    pub(crate) fn set_profiles(&mut self, set: ProfileSet) {
        self.profiles.profiles = set.profiles();
        self.profile_set = set;
        self.emit(Event::BatteryProfiles(self.profiles.clone()));
        self.update_levels();
    }

    /// Reads the automation rules from the `.rhai` files of the automations
    /// folder in `dir` (the config's folder), and again whenever they
    /// change. A missing folder is created with an examples file.
    pub fn watch_automations(&mut self, dir: &Path) {
        let folder = dir.join(AUTOMATIONS_DIR);
        if !folder.exists() {
            let made = std::fs::create_dir_all(&folder).and_then(|()| {
                std::fs::write(
                    folder.join("examples.rhai"),
                    automation::STARTER_AUTOMATIONS,
                )
            });
            if let Err(e) = made {
                eprintln!("Can't create {}: {e}", folder.display());
            }
        }
        self.automations.folder = Some(folder.display().to_string());
        self.automations_dir = Some(folder);
        let variables = dir.join(VARIABLES_FILE);
        self.saved_variables = load_variables(&variables);
        self.variables_file = Some(variables);
        // The rules and triggers continue where they were: their first pass
        // compares with these (a delay that ran out meanwhile acts now).
        let state = dir.join(STATE_FILE);
        if let Some((rules, triggers)) = load_state(&state) {
            self.rule_states = rules;
            self.trigger_states = triggers;
        }
        self.state_file = Some(state);
        self.reload_automations(true);
    }

    /// Writes the rules' and triggers' states to `automation_state.toml`
    /// when they changed.
    fn save_state(&mut self) {
        let Some(path) = &self.state_file else {
            return;
        };
        let text = state_text(&self.rule_states, &self.trigger_states);
        if text == self.saved_state {
            return;
        }
        let tmp = path.with_extension("toml.tmp");
        match std::fs::write(&tmp, &text).and_then(|_| std::fs::rename(&tmp, path)) {
            Ok(()) => self.saved_state = text,
            Err(e) => eprintln!("Can't write {}: {e}", path.display()),
        }
    }

    /// Gives the devices of My devices their last recorded values from the
    /// history (at start, before they report again). Returns how many.
    pub fn restore_values(&mut self) -> usize {
        let Some(history) = &self.history else {
            return 0;
        };
        let mut restored = Vec::new();
        for device in &self.devices {
            let Ok(keys) = history.keys(&device.id) else {
                continue;
            };
            for k in keys {
                if let Ok(Some(sample)) = history.before(&device.id, &k.key, i64::MAX)
                    && sample.value != Value::Null
                {
                    restored.push((device.clone(), sample));
                }
            }
        }
        let count = restored.len();
        let devices: std::collections::BTreeSet<_> =
            restored.iter().map(|(d, _)| d.id.clone()).collect();
        for (device, sample) in restored {
            let node = self.nodes.entry(device.id.clone()).or_insert_with(|| {
                let mut node = Node::new(device.id.clone(), device.name.clone(), device.protocol);
                node.source = device.source.clone();
                node.last_seen = 0;
                // Recognized by the vendor and model it last reported.
                for (key, value) in [("vendor", &device.vendor), ("model", &device.model)] {
                    if let Some(value) = value {
                        node.info.insert(key.to_string(), value.clone());
                    }
                }
                self.catalog.update(&mut node);
                node
            });
            // A value the device reported since start is newer.
            if node.properties.contains_key(&sample.key) {
                continue;
            }
            node.last_seen = node.last_seen.max(sample.ts);
            node.properties.insert(
                sample.key,
                crate::node::Property {
                    value: sample.value,
                    topic: String::new(),
                    updated_at: sample.ts,
                    restored: true,
                },
            );
        }
        if count > 0 {
            self.update_levels();
            let text = format!(
                "Restored {count} values of {} devices from the history",
                devices.len()
            );
            self.log(Level::Info, "Daemon", text, false);
        }
        count
    }

    /// Logs something the daemon did as it started.
    pub fn note(&mut self, text: &str) {
        self.log(Level::Info, "Daemon", text.to_string(), false);
    }

    /// Re-reads the automations files that changed (all when `force`), and
    /// puts the rules together again if any did. A file with a mistake
    /// keeps its last good version running.
    fn reload_automations(&mut self, force: bool) {
        let Some(folder) = &self.automations_dir else {
            return;
        };
        let listed = match std::fs::read_dir(folder) {
            Ok(entries) => entries
                .filter_map(Result::ok)
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|x| x == "rhai") && p.is_file())
                .map(|p| {
                    let modified = std::fs::metadata(&p).and_then(|m| m.modified()).ok();
                    let name = p
                        .file_name()
                        .map_or(String::new(), |n| n.to_string_lossy().into_owned());
                    (name, (p, modified))
                })
                .collect::<BTreeMap<_, _>>(),
            Err(e) => {
                let error = format!("{}: {e}", folder.display());
                if self.automations.error.as_ref() != Some(&error) {
                    self.log(Level::Error, "Automations", error.clone(), false);
                    self.automations.error = Some(error);
                    self.emit(Event::Automations(Box::new(self.automations.clone())));
                }
                return;
            }
        };
        let same = listed.len() == self.automation_files.len()
            && listed.iter().all(|(name, (_, modified))| {
                self.automation_files
                    .get(name)
                    .is_some_and(|f| f.modified == *modified)
            });
        if same && !force {
            return;
        }
        let mut files = BTreeMap::new();
        // Files loaded again while running: their app_state() says "reload".
        let mut reloaded = BTreeSet::new();
        for (name, (path, modified)) in listed {
            let before = self.automation_files.remove(&name);
            let file = match before {
                Some(f) if f.modified == modified && !force => f,
                before => {
                    let good = before.and_then(|f| f.good);
                    match FileRules::load(&path) {
                        Ok(rules) => {
                            reloaded.insert(name.clone());
                            LoadedFile {
                                modified,
                                good: Some(Arc::new(rules)),
                                error: None,
                            }
                        }
                        Err(e) => LoadedFile {
                            modified,
                            good,
                            error: Some(e),
                        },
                    }
                }
            };
            files.insert(name, file);
        }
        self.automation_files = files;
        // Files already running come first, so when a file clashes with
        // them, the new one is left out (else by name).
        let running = self.rule_set.file_names();
        let mut goods: Vec<_> = self
            .automation_files
            .iter()
            .filter_map(|(name, f)| Some((!running.contains(name), f.good.clone()?)))
            .collect();
        goods.sort_by_key(|(new, _)| *new);
        let goods = goods.into_iter().map(|(_, f)| f).collect();
        let (set, link_errors) = RuleSet::link(goods);
        let used = set.file_names();
        self.automations.files = self
            .automation_files
            .iter()
            .map(|(name, f)| {
                let link_error = link_errors.iter().find(|(n, _)| n == name).map(|(_, e)| e);
                let error = match (&f.error, link_error) {
                    (Some(e), _) if used.contains(name) => {
                        Some(format!("{e} (its last good version is running)"))
                    }
                    (Some(e), _) => Some(e.clone()),
                    (None, Some(e)) => Some(e.clone()),
                    (None, None) => None,
                };
                AutomationFile {
                    name: name.clone(),
                    error,
                }
            })
            .collect();
        self.automations.error = None;
        // New mistakes in the files.
        let errors: Vec<String> = self
            .automations
            .files
            .iter()
            .filter_map(|f| Some(format!("{}: {}", f.name, f.error.as_ref()?)))
            .filter(|e| !self.automation_errors.contains(e))
            .collect();
        for e in &errors {
            self.log(Level::Error, "Automations", e.clone(), false);
        }
        self.automation_errors = self
            .automations
            .files
            .iter()
            .filter_map(|f| Some(format!("{}: {}", f.name, f.error.as_ref()?)))
            .collect();
        if self.app_state != AppState::Running {
            // At the start every file says "start" (and resends after it).
            self.use_rules(set);
            return;
        }
        // One pass saying "reload" (and resending), then "running".
        self.reloaded = reloaded.clone();
        self.resend = Resend::Files(reloaded);
        self.use_rules(set);
        self.reloaded.clear();
        self.resend = Resend::None;
        self.update_rules(true);
    }

    /// Starts using `set`: the states are worked out again from scratch.
    pub(crate) fn use_rules(&mut self, mut set: RuleSet) {
        set.set_home(self.home);
        // A failure was of the old scripts.
        for state in &mut self.trigger_states {
            state.failed = None;
        }
        self.automations.rules = set.infos();
        self.automations.triggers = set.trigger_infos();
        self.automations.variables = set.variables().to_vec();
        self.automations.cards = set.cards().to_vec();
        self.automations.dashboard = set.dashboard().to_vec();
        // Variables keep their value (or the saved one) if it still fits.
        let variables: Vec<(String, Value)> = set
            .variables()
            .iter()
            .map(|v| {
                let kept = self
                    .variables
                    .iter()
                    .find(|(id, _)| *id == v.id)
                    .map(|(_, value)| value)
                    .or_else(|| self.saved_variables.get(&v.id))
                    .filter(|value| v.check(value).is_ok());
                (v.id.clone(), kept.unwrap_or(&v.initial).clone())
            })
            .collect();
        self.rule_set = set;
        if variables != self.variables {
            self.variables = variables;
            self.emit(Event::Variables(self.variables.clone()));
        }
        self.emit(Event::Automations(Box::new(self.automations.clone())));
        self.update_rules(true);
    }

    pub fn rule_states(&self) -> &[RuleState] {
        &self.rule_states
    }

    pub fn trigger_states(&self) -> &[TriggerState] {
        &self.trigger_states
    }

    pub fn variables(&self) -> &[(String, Value)] {
        &self.variables
    }

    /// Sets a variable (by the user), and works out the rules again.
    /// `id` is the variable's ID (for a global variable, its name).
    fn set_variable(&mut self, id: &str, value: Value, dashboard: bool) -> Result<String, String> {
        let info = self
            .automations
            .variables
            .iter()
            .find(|v| v.id == id.trim())
            .ok_or_else(|| format!("There is no variable \"{id}\""))?;
        info.check(&value)?;
        let message = format!("Set {} to {value}", info.name);
        let Some((_, current)) = self.variables.iter_mut().find(|(i, _)| *i == info.id) else {
            return Err(format!("There is no variable \"{id}\""));
        };
        let entry = format!("{} = {value} (was {current}), set by hand", info.name);
        *current = value;
        // Set by hand: no device behind it.
        let id = info.id.clone();
        self.variable_causes.remove(&id);
        let source = self.by_hand(if dashboard {
            "Dashboard"
        } else {
            "Automations screen"
        });
        self.log(Level::Debug, &source, entry, false);
        self.variables_changed();
        self.update_rules(false);
        Ok(message)
    }

    /// Presses a button of a card (by ID): its `button(name)` inputs are
    /// true for one pass of the rules, and fire the triggers.
    fn press_button(&mut self, id: &str) -> Result<String, String> {
        let (card, label) = self
            .automations
            .cards
            .iter()
            .find_map(|r| {
                r.widgets
                    .iter()
                    .find(|w| matches!(&w.kind, WidgetKind::Button { button } if button == id))
                    .map(|w| (r.title.clone(), w.label.clone()))
            })
            .ok_or_else(|| format!("There is no button \"{id}\""))?;
        let source = self.by_hand("Dashboard");
        self.log(
            Level::Debug,
            &source,
            format!("{card}: {label} pressed"),
            false,
        );
        self.pressed = Some(id.to_string());
        self.update_rules(false);
        self.pressed = None;
        self.update_rules(false);
        Ok(format!("Pressed {label}"))
    }

    pub fn card_states(&self) -> &[CardState] {
        &self.card_states
    }

    /// The value an input of a card's widget has now (none while it has
    /// none); an error for a device that isn't there.
    fn input_value(
        &self,
        source: &InputSource,
        file: &str,
        clock: &Value,
    ) -> Result<Option<Value>, String> {
        Ok(match source {
            InputSource::Value { device, key } => {
                let id = self.resolve_device(device)?;
                self.nodes
                    .get(&id)
                    .and_then(|n| n.properties.get(key))
                    .map(|p| p.value.clone())
                    .filter(|v| *v != Value::Null)
            }
            InputSource::Variable(id) => self
                .variables
                .iter()
                .find(|(v, _)| v == id)
                .map(|(_, v)| v.clone()),
            InputSource::Clock => Some(clock.clone()),
            InputSource::AppState => Some(self.app_state_value(file)),
            InputSource::Button(id) => Some(Value::Bool(self.pressed.as_ref() == Some(id))),
            InputSource::Rule(name) => self
                .rule_states
                .iter()
                .find(|s| s.name.eq_ignore_ascii_case(name))
                .and_then(|s| match s.status {
                    RuleStatus::On => Some(Value::Bool(true)),
                    RuleStatus::Off => Some(Value::Bool(false)),
                    _ => None,
                }),
        })
    }

    /// The device model's spec of a device value input.
    fn input_spec(&self, source: &InputSource) -> Option<crate::model::ValueSpec> {
        let InputSource::Value { device, key } = source else {
            return None;
        };
        let id = self.resolve_device(device).ok()?;
        self.nodes
            .get(&id)?
            .recognition
            .model
            .as_ref()?
            .value(key)
            .cloned()
    }

    /// A widget's value as shown, with its options: true and false by
    /// `labels` (a toggle's as on and off), numbers with `decimals` and a
    /// unit (`unit`, else the device model's).
    fn shown(&self, value: &Value, source: Option<&InputSource>, o: &WidgetOptions) -> String {
        let spec = source.and_then(|s| self.input_spec(s));
        // A device's raw value as its model reads it (e.g. "ON" as true).
        let value = spec
            .as_ref()
            .and_then(|s| s.interpret(value).ok())
            .unwrap_or_else(|| value.clone());
        match &value {
            Value::Bool(b) => match (&o.labels, source, &spec) {
                (Some((on, off)), _, _) => if *b { on } else { off }.clone(),
                (None, None | Some(InputSource::Rule(_)), _) => {
                    if *b { "on" } else { "off" }.into()
                }
                (None, _, Some(spec)) => spec.display(&value),
                _ => value.to_string(),
            },
            Value::Number(n) => {
                let number = match o.decimals {
                    // Halves round up (22.25 → 22.3), as people expect.
                    Some(d) => {
                        let f = 10f64.powi(d as i32);
                        format!("{:.*}", d as usize, (n * f).round() / f)
                    }
                    None => value.to_string(),
                };
                match o.unit.clone().or_else(|| spec.and_then(|s| s.unit)) {
                    Some(unit) if !unit.is_empty() => format!("{number} {unit}"),
                    _ => number,
                }
            }
            v => v.to_string(),
        }
    }

    /// What widget `w` of card `r` shows now (without its alarm).
    fn widget_state(&self, r: usize, w: usize, card: &CardInfo, clock: &Value) -> WidgetState {
        let widget = &card.widgets[w];
        let options = &widget.options;
        match &widget.kind {
            WidgetKind::Toggle { variable }
            | WidgetKind::Selector { variable }
            | WidgetKind::Slider { variable } => {
                let value = self
                    .variables
                    .iter()
                    .find(|(id, _)| *id == *variable)
                    .map(|(_, v)| v.clone());
                WidgetState {
                    text: value.as_ref().map(|v| self.shown(v, None, options)),
                    value,
                    ..Default::default()
                }
            }
            WidgetKind::Button { .. } => WidgetState::default(),
            WidgetKind::Image { inputs, script } => {
                let mut values = Vec::new();
                for input in inputs {
                    match self.input_value(&input.source, &card.file, clock) {
                        Ok(Some(v)) => values.push(v),
                        Ok(None) => return WidgetState::default(),
                        Err(e) => {
                            return WidgetState {
                                error: Some(e),
                                ..Default::default()
                            };
                        }
                    }
                }
                let (name, value) = if *script {
                    match self.rule_set.display_text(r, w, &values) {
                        Ok(text) => (text.clone(), Value::Text(text)),
                        Err(e) => {
                            return WidgetState {
                                error: Some(e),
                                ..Default::default()
                            };
                        }
                    }
                } else {
                    let value = values.remove(0);
                    let name = match &value {
                        Value::Text(t) => t.clone(),
                        other => other.to_string(),
                    };
                    (name, value)
                };
                let (text, text_error) = match self.rule_set.image_text(r, w, &name) {
                    Some(Ok(text)) => (text, None),
                    Some(Err(e)) => (name.clone(), Some(e)),
                    None => (name.clone(), None),
                };
                let image = match &self.images_dir {
                    Some(dir) => images::find(dir, &name),
                    None => Err("there is no images folder".into()),
                };
                let (image, error) = match image {
                    Ok(file) => (Some(file), text_error),
                    Err(e) => (None, Some(e)),
                };
                WidgetState {
                    value: Some(value),
                    text: Some(text),
                    image,
                    error,
                    ..Default::default()
                }
            }
            WidgetKind::Display { inputs, script } => {
                let mut values = Vec::new();
                for input in inputs {
                    match self.input_value(&input.source, &card.file, clock) {
                        Ok(v) => values.push(v),
                        Err(e) => {
                            return WidgetState {
                                error: Some(e),
                                ..Default::default()
                            };
                        }
                    }
                }
                if !script {
                    let value = values.into_iter().next().flatten();
                    let source = &inputs[0].source;
                    // A variable's true/false stays "true"/"false".
                    let text = value.as_ref().map(|v| match (source, v, &options.labels) {
                        (InputSource::Variable(_), Value::Bool(_), None) => v.to_string(),
                        _ => self.shown(v, Some(source), options),
                    });
                    WidgetState {
                        text,
                        value,
                        ..Default::default()
                    }
                } else if values.iter().all(Option::is_some) {
                    let values: Vec<Value> = values.into_iter().flatten().collect();
                    match self.rule_set.display_text(r, w, &values) {
                        Ok(text) => WidgetState {
                            text: Some(text),
                            ..Default::default()
                        },
                        Err(e) => WidgetState {
                            error: Some(e),
                            ..Default::default()
                        },
                    }
                } else {
                    WidgetState::default()
                }
            }
        }
    }

    /// Works out what the cards' widgets show, and tells the frontends
    /// when it changed.
    fn update_cards(&mut self) {
        let clock = self.clock_value();
        let mut states = Vec::new();
        for (r, card) in self.rule_set.cards().iter().enumerate() {
            let widgets = (0..card.widgets.len())
                .map(|w| {
                    let mut state = self.widget_state(r, w, card, &clock);
                    let options = &card.widgets[w].options;
                    // An image's alarm also shows without its file.
                    let image = matches!(card.widgets[w].kind, WidgetKind::Image { .. })
                        && state.value.is_some();
                    if (state.error.is_none() || image) && (options.warn || options.alert) {
                        // A display's text when it has no value of its own.
                        let value = state
                            .value
                            .clone()
                            .or_else(|| state.text.clone().map(Value::Text));
                        if let Some(value) = value {
                            match self.rule_set.widget_alarm(r, w, &value) {
                                Ok(alarm) => state.alarm = alarm,
                                Err(e) => state.error = Some(e),
                            }
                        }
                    }
                    state
                })
                .collect();
            states.push(CardState {
                id: card.id.clone(),
                widgets,
            });
        }
        self.log_image_errors(&states);
        if states != self.card_states {
            self.card_states = states;
            self.emit(Event::CardStates(self.card_states.clone()));
        }
    }

    /// Logs each image widget's mistake once, while it lasts.
    fn log_image_errors(&mut self, states: &[CardState]) {
        let mut errors = BTreeSet::new();
        for (card, state) in self.rule_set.cards().iter().zip(states) {
            for (widget, shown) in card.widgets.iter().zip(&state.widgets) {
                if let (WidgetKind::Image { .. }, Some(e)) = (&widget.kind, &shown.error) {
                    errors.insert((
                        card.file.clone(),
                        format!("card \"{}\": image \"{}\": {e}", card.id, widget.label),
                    ));
                }
            }
        }
        let new: Vec<(String, String)> = errors
            .iter()
            .filter(|(file, e)| !self.image_errors.contains(&format!("{file}: {e}")))
            .cloned()
            .collect();
        self.image_errors = errors
            .iter()
            .map(|(file, e)| format!("{file}: {e}"))
            .collect();
        for (file, e) in new {
            self.log(Level::Warn, "Automations", format!("{file}: {e}"), false);
        }
    }

    /// Saves the variables and tells the frontends.
    fn variables_changed(&mut self) {
        self.emit(Event::Variables(self.variables.clone()));
        for (name, value) in &self.variables {
            self.saved_variables.insert(name.clone(), value.clone());
        }
        if let Some(path) = &self.variables_file
            && let Err(e) = save_variables(path, &self.variables)
        {
            eprintln!("Can't save {}: {e}", path.display());
        }
    }

    /// The device a script means: a device ID, "location_id/Name" or a
    /// name only one device of My devices has.
    fn resolve_device(&self, spec: &str) -> Result<String, String> {
        if self.nodes.contains_key(spec) || self.is_selected(spec) {
            return Ok(spec.to_string());
        }
        let location_by_id = |place: &str| {
            self.locations
                .iter()
                .find(|l| l.id.eq_ignore_ascii_case(place.trim()))
        };
        let named = |name: &str, location: Option<Option<&str>>| {
            self.devices
                .iter()
                .filter(|d| d.display_name().eq_ignore_ascii_case(name.trim()))
                .filter(|d| location.is_none_or(|l| d.location.as_deref() == l))
                .map(|d| d.id.clone())
                .collect::<Vec<_>>()
        };
        // "location_id/Name", trying each '/' as names may contain one.
        for (i, _) in spec.match_indices('/') {
            let (place, name) = (&spec[..i], &spec[i + 1..]);
            if let Some(location) = location_by_id(place) {
                let found = named(name, Some(Some(location.id.as_str())));
                if let [id] = found.as_slice() {
                    return Ok(id.clone());
                }
            }
        }
        match named(spec, None).as_slice() {
            [id] => Ok(id.clone()),
            [] => {
                // A location's name written instead of its ID: say the ID.
                for (i, _) in spec.match_indices('/') {
                    let (place, name) = (&spec[..i], &spec[i + 1..]);
                    if location_by_id(place).is_none()
                        && let Some(l) = self.location(place)
                    {
                        return Err(format!(
                            "No location \"{}\"; its ID is \"{}\": write \"{}/{name}\"",
                            place.trim(),
                            l.id,
                            l.id
                        ));
                    }
                }
                Err(format!("No device \"{spec}\" in My devices"))
            }
            several => {
                let ways: Vec<String> = several
                    .iter()
                    .map(|id| {
                        let device = self.devices.iter().find(|d| &d.id == id).unwrap();
                        match &device.location {
                            Some(l) => format!("{l}/{}", device.display_name()),
                            None => id.clone(),
                        }
                    })
                    .collect();
                Err(format!(
                    "Several devices are named \"{spec}\"; write it as {}",
                    ways.join(", ")
                ))
            }
        }
    }

    /// Works out the state of each rule whose inputs changed (all of them
    /// when `force`), and raises or withdraws their notifications.
    fn update_rules(&mut self, force: bool) {
        let mut force = force;
        let mut reported = self.reported.take();
        // A button press fires the triggers once.
        let mut pressing = self.pressed.clone();
        for _ in 0..MAX_VARIABLE_ROUNDS {
            let rules_set = self.update_rules_once(force);
            let triggers_set =
                self.update_triggers(reported.take().as_ref(), pressing.take().as_deref());
            if !rules_set && !triggers_set {
                self.update_cards();
                self.save_state();
                return;
            }
            force = false;
        }
        self.update_cards();
        self.save_state();
        let error = format!(
            "The rules keep changing variables (stopped after {MAX_VARIABLE_ROUNDS} rounds); \
             check rules that set a variable they read"
        );
        eprintln!("{error}");
        self.log(Level::Error, "Automations", error.clone(), false);
        self.automations.error = Some(error);
        self.emit(Event::Automations(Box::new(self.automations.clone())));
    }

    /// One pass over the rules; true if rules set variables (so the rules
    /// reading them need another pass).
    fn update_rules_once(&mut self, force: bool) -> bool {
        // Only the first pass resends.
        let resend = std::mem::take(&mut self.resend);
        let infos = &self.automations.rules;
        let now = self.rule_clock();
        let names = automation::index_by_name(infos);
        let mut states: Vec<Option<RuleState>> = vec![None; infos.len()];
        let mut restart_reminders = Vec::new();
        let mut sets: Vec<(String, Value)> = Vec::new();
        let mut causes = self.rule_causes.clone();
        let mut set_causes = Vec::new();
        // Log entries about the rules (debug, trace, errors).
        let mut entries: Vec<(Level, String, String)> = Vec::new();
        let mut outgoing = Vec::new();
        let trace = self.logs(Level::Trace);
        let clock = self.clock_value();
        for &i in self.rule_set.order() {
            let info = &infos[i];
            let mut error = None;
            let inputs: Vec<Option<crate::node::Value>> = info
                .inputs
                .iter()
                .map(|input| match &input.source {
                    InputSource::Value { device, key } => match self.resolve_device(device) {
                        Ok(id) => self
                            .nodes
                            .get(&id)
                            .and_then(|n| n.properties.get(key))
                            .map(|p| p.value.clone())
                            .filter(|v| *v != crate::node::Value::Null),
                        Err(e) => {
                            error.get_or_insert(e);
                            None
                        }
                    },
                    InputSource::Variable(name) => self
                        .variables
                        .iter()
                        .find(|(n, _)| n == name)
                        .map(|(_, v)| v.clone()),
                    InputSource::Clock => Some(clock.clone()),
                    InputSource::AppState => Some(self.app_state_value(&info.file)),
                    InputSource::Button(id) => {
                        Some(crate::node::Value::Bool(self.pressed.as_ref() == Some(id)))
                    }
                    InputSource::Rule(name) => names
                        .get(&name.to_lowercase())
                        .and_then(|&r| states[r].as_ref())
                        .and_then(|s| match s.status {
                            RuleStatus::On => Some(crate::node::Value::Bool(true)),
                            RuleStatus::Off => Some(crate::node::Value::Bool(false)),
                            _ => None,
                        }),
                })
                .collect();
            let before = self.rule_states.iter().find(|s| s.name == info.name);
            // Nothing changed and no delay ran out: the state stays.
            if !force
                && let Some(before) = before
                && before.inputs == inputs
                && before.error == error
                && before.until.is_none_or(|t| t > now)
            {
                states[i] = Some(before.clone());
                continue;
            }
            let values: Vec<_> = inputs.iter().flatten().cloned().collect();
            let condition = if error.is_some() || values.len() < inputs.len() {
                None
            } else {
                match self.rule_set.evaluate(i, &values) {
                    Ok(c) => Some(c),
                    Err(e) => {
                        error = Some(e);
                        None
                    }
                }
            };
            // The reset function turning true restarts the timer.
            let reset = match condition.and(self.rule_set.reset(i, &values)) {
                Some(Ok(r)) => Some(r),
                Some(Err(e)) => {
                    error = Some(e);
                    None
                }
                None => None,
            };
            let reset_now = reset == Some(true) && before.is_none_or(|b| b.reset != Some(true));
            let condition = condition.filter(|_| error.is_none());
            // The device behind the condition turning true: that of the
            // first input that changed (and has one).
            let key = info.name.to_lowercase();
            if condition == Some(true) && before.is_none_or(|b| b.condition != Some(true)) {
                let cause = info
                    .inputs
                    .iter()
                    .enumerate()
                    .filter(|(n, _)| before.is_none_or(|b| b.inputs.get(*n) != inputs.get(*n)))
                    .find_map(|(_, input)| self.cause_of(&input.source, &causes));
                match cause {
                    Some(c) => causes.insert(key.clone(), c),
                    None => causes.remove(&key),
                };
            }
            let was_on = before.is_some_and(|b| b.status == RuleStatus::On);
            let condition_since = match before {
                // A running delay starts over.
                Some(b) if b.condition == condition && reset_now && b.until.is_some() => now,
                Some(b) if b.condition == condition => b.condition_since,
                _ => now,
            };
            if reset_now && before.is_none_or(|b| b.until.is_none()) {
                restart_reminders.push(info.name.to_lowercase());
            }
            let held = now - condition_since;
            let (status, until) = match condition {
                None if error.is_some() => (RuleStatus::Error, None),
                None => (RuleStatus::Waiting, None),
                // On once the condition has held for delay_on (at once
                // when it is still on from before).
                Some(true) => match info.delay_on {
                    Some(d) if !was_on && held < d => (RuleStatus::Off, Some(condition_since + d)),
                    _ => (RuleStatus::On, None),
                },
                // Off once the condition has stopped holding for delay_off.
                Some(false) => match info.delay_off {
                    Some(d) if was_on && held < d => (RuleStatus::On, Some(condition_since + d)),
                    _ => (RuleStatus::Off, None),
                },
            };
            let notice = match status {
                RuleStatus::On => match self.rule_set.message(i, &values) {
                    Some(Ok(text)) => Some(text),
                    Some(Err(e)) => Some(format!("{} (notify failed: {e})", info.name)),
                    None => None,
                },
                _ => None,
            };
            let changed = match before {
                Some(b) if b.status == status => b.changed,
                _ => now,
            };
            // Turning on or off sets variables (once all rules are done).
            let turned = match (before.map(|b| b.status), status) {
                (Some(RuleStatus::Off), RuleStatus::On) => Some(true),
                (Some(RuleStatus::On), RuleStatus::Off) => Some(false),
                _ => None,
            };
            // Sends its current state again (it didn't just turn).
            let resend_now = info.resend
                && turned.is_none()
                && matches!(status, RuleStatus::On | RuleStatus::Off)
                && match &resend {
                    Resend::None => false,
                    Resend::All => true,
                    Resend::Files(files) => files.contains(&info.file),
                };
            if resend_now {
                let on = status == RuleStatus::On;
                entries.push((
                    Level::Debug,
                    "Automation".into(),
                    format!(
                        "{} sends that it is {} again (resend)",
                        info.name,
                        if on { "on" } else { "off" }
                    ),
                ));
                outgoing.push((
                    self.rule_set.rule_commands(i, on, &values),
                    causes.get(&key).cloned(),
                    Sender::Rule(info.name.clone(), on),
                ));
            }
            if let Some(on) = turned {
                // Its devices and commands, sent once all rules are done.
                outgoing.push((
                    self.rule_set.rule_commands(i, on, &values),
                    causes.get(&key).cloned(),
                    Sender::Rule(info.name.clone(), on),
                ));
                let names = if on { &info.sets_on } else { &info.sets_off };
                for (n, var) in names.iter().enumerate() {
                    let current = sets
                        .iter()
                        .rev()
                        .find(|(name, _)| name == var)
                        .or_else(|| self.variables.iter().find(|(name, _)| name == var))
                        .map(|(_, v)| v.clone());
                    let Some(current) = current else { continue };
                    match self.rule_set.set_value(i, on, n, &current, &values) {
                        Ok(v) => {
                            sets.push((var.clone(), v));
                            set_causes.push((var.clone(), causes.get(&key).cloned()));
                        }
                        Err(e) => {
                            error.get_or_insert(e);
                        }
                    }
                }
            }
            if trace {
                entries.push((
                    Level::Trace,
                    "Automation".into(),
                    format!(
                        "{}: {} → {}",
                        info.name,
                        inputs_text(&info.inputs, &inputs),
                        condition.map_or("no condition".into(), |c| c.to_string())
                    ),
                ));
            }
            if let Some(b) = before
                && b.status != status
            {
                let (what, source) = match status {
                    RuleStatus::On => ("turned on", automation_source(causes.get(&key))),
                    RuleStatus::Off => ("turned off", "Automation".into()),
                    RuleStatus::Waiting => ("is waiting for its inputs", "Automation".into()),
                    RuleStatus::Error => ("has an error", "Automation".into()),
                };
                // A delay that ran out while the daemon was stopped.
                let late = match b.until {
                    Some(t) if now - t > LATE_MS => format!(
                        " (its delay ran out at {}, while the daemon was stopped)",
                        local_time(t)
                    ),
                    _ => String::new(),
                };
                entries.push((Level::Debug, source, format!("{} {what}{late}", info.name)));
            }
            if let Some(e) = &error
                && before.is_none_or(|b| b.error.as_ref() != Some(e))
            {
                entries.push((
                    Level::Error,
                    "Automation".into(),
                    format!("{}: {e}", info.name),
                ));
            }
            states[i] = Some(RuleState {
                name: info.name.clone(),
                status,
                inputs,
                changed,
                condition,
                condition_since,
                until,
                reset,
                next_notice: before.and_then(|b| b.next_notice),
                error,
                notice,
                // Kept while the rule has as many commands.
                sent_on: kept_sent(before.map(|b| &b.sent_on), info.sends_on.len()),
                sent_off: kept_sent(before.map(|b| &b.sent_off), info.sends_off.len()),
            });
        }
        let states: Vec<RuleState> = states.into_iter().flatten().collect();
        self.rule_causes = causes;
        for (var, cause) in set_causes {
            self.set_variable_cause(var, cause);
        }
        let old = std::mem::replace(&mut self.rule_states, states);
        for key in restart_reminders {
            self.restart_reminder(&key, now);
        }
        self.log_all(entries);
        self.check_rule_notifications();
        self.send_all(outgoing);
        if self.rule_states != old {
            self.emit(Event::RuleStates(self.rule_states.clone()));
        }
        let changed = self.apply_sets(sets);
        if changed {
            self.variables_changed();
        }
        changed
    }

    /// Fires the triggers: those on a device value when `reported` (the
    /// device and keys of a message) has it, those on a variable or rule
    /// when its value changed. True if they set variables.
    fn update_triggers(
        &mut self,
        reported: Option<&(String, Vec<String>)>,
        pressed: Option<&str>,
    ) -> bool {
        if self.automations.triggers.is_empty() && self.trigger_states.is_empty() {
            return false;
        }
        let now = self.rule_clock();
        let infos = self.automations.triggers.clone();
        let mut states = Vec::with_capacity(infos.len());
        let mut sets: Vec<(String, Value)> = Vec::new();
        let mut restarts = Vec::new();
        let mut notices = Vec::new();
        let mut set_causes = Vec::new();
        let mut outgoing = Vec::new();
        let mut entries: Vec<(Level, String, String)> = Vec::new();
        let clock = self.clock_value();
        for (i, info) in infos.iter().enumerate() {
            let mut error = None;
            let mut reported_inputs = Vec::new();
            let inputs: Vec<Option<Value>> = info
                .inputs
                .iter()
                .map(|input| match &input.source {
                    InputSource::Value { device, key } => match self.resolve_device(device) {
                        Ok(id) => {
                            if reported.is_some_and(|(d, keys)| *d == id && keys.contains(key)) {
                                reported_inputs.push(input.name.clone());
                            }
                            self.nodes
                                .get(&id)
                                .and_then(|n| n.properties.get(key))
                                .map(|p| p.value.clone())
                                .filter(|v| *v != Value::Null)
                        }
                        Err(e) => {
                            error.get_or_insert(e);
                            None
                        }
                    },
                    InputSource::Variable(id) => self
                        .variables
                        .iter()
                        .find(|(v, _)| v == id)
                        .map(|(_, v)| v.clone()),
                    InputSource::Clock => Some(clock.clone()),
                    InputSource::AppState => Some(self.app_state_value(&info.file)),
                    InputSource::Button(id) => Some(Value::Bool(self.pressed.as_ref() == Some(id))),
                    InputSource::Rule(name) => self
                        .rule_states
                        .iter()
                        .find(|s| s.name.eq_ignore_ascii_case(name))
                        .and_then(|s| match s.status {
                            RuleStatus::On => Some(Value::Bool(true)),
                            RuleStatus::Off => Some(Value::Bool(false)),
                            _ => None,
                        }),
                })
                .collect();
            let before = self.trigger_states.iter().find(|s| s.name == info.name);
            let old = match before {
                Some(b) if b.inputs.len() == inputs.len() => b.inputs.clone(),
                _ => vec![None; inputs.len()],
            };
            // What fires it: a message with one of its device values, or a
            // variable or rule (that had a value) changing.
            let firing = info.on.iter().find_map(|name| {
                let n = info.inputs.iter().position(|i| i.name == *name)?;
                let fires = match &info.inputs[n].source {
                    // (A message clearing the value, e.g. a button's
                    // action, doesn't count.)
                    InputSource::Value { .. } => {
                        reported_inputs.contains(name) && inputs[n].is_some()
                    }
                    // A press of the button.
                    InputSource::Button(id) => pressed == Some(id.as_str()),
                    // (Its first value counts too, unless it is "running".)
                    InputSource::AppState => {
                        old[n] != inputs[n]
                            && (old[n].is_some()
                                || inputs[n] != Some(Value::Text("running".into())))
                    }
                    _ => old[n].is_some() && old[n] != inputs[n],
                };
                fires.then_some(n)
            });
            let firing = firing.filter(|_| error.is_none());
            // The device behind it firing.
            let cause =
                firing.and_then(|n| self.cause_of(&info.inputs[n].source, &self.rule_causes));
            let mut state = before.cloned().unwrap_or(TriggerState {
                name: info.name.clone(),
                inputs: Vec::new(),
                count: 0,
                fired: None,
                error: None,
                failed: None,
                notice: None,
                sent: Vec::new(),
            });
            state.sent = kept_sent(Some(&state.sent), info.sends.len());
            if let Some(e) = &error
                && state.error.as_ref() != Some(e)
            {
                entries.push((
                    Level::Error,
                    "Automation".into(),
                    format!("{}: {e}", info.name),
                ));
            }
            state.inputs = inputs.clone();
            state.error = error;
            if firing.is_some() {
                let source = automation_source(cause.as_ref());
                match self.fire_trigger(i, info, &inputs, &old, &mut sets) {
                    Ok(false) => {
                        // It worked (and said no): an old failure is over.
                        state.failed = None;
                        if self.logs(Level::Trace) {
                            entries.push((
                                Level::Trace,
                                source,
                                format!(
                                    "{}: {}; its when said no",
                                    info.name,
                                    inputs_text(&info.inputs, &inputs)
                                ),
                            ));
                        }
                    }
                    Ok(true) => {
                        entries.push((Level::Debug, source, format!("{} fired", info.name)));
                        state.count += 1;
                        state.fired = Some(now);
                        state.failed = None;
                        state.notice = match self.rule_set.trigger_message(i, &inputs, &old) {
                            Some(Ok(text)) => Some(text),
                            Some(Err(e)) => Some(format!("{} (notify failed: {e})", info.name)),
                            None => None,
                        };
                        if let Some(text) = &state.notice {
                            notices.push((text.clone(), cause.clone(), info.level));
                        }
                        for var in &info.sets {
                            set_causes.push((var.clone(), cause.clone()));
                        }
                        restarts.extend(info.restarts.iter().cloned());
                        outgoing.push((
                            self.rule_set.trigger_commands(i, &inputs, &old),
                            cause.clone(),
                            Sender::Trigger(info.name.clone()),
                        ));
                    }
                    Err(e) => {
                        entries.push((Level::Error, source, format!("{}: {e}", info.name)));
                        state.failed = Some(e);
                    }
                }
            }
            states.push(state);
        }
        let old = std::mem::replace(&mut self.trigger_states, states);
        self.log_all(entries);
        self.send_all(outgoing);
        if self.trigger_states != old {
            self.emit(Event::TriggerStates(self.trigger_states.clone()));
        }
        // Their notifications: one for each firing.
        if !notices.is_empty() {
            for (text, cause, level) in notices {
                self.log(level, &automation_source(cause.as_ref()), text, false);
            }
            self.notifications_dirty = true;
        }
        for name in restarts {
            self.restart_rule(&name, now);
        }
        for (var, cause) in set_causes {
            self.set_variable_cause(var, cause);
        }
        let changed = self.apply_sets(sets);
        if changed {
            self.variables_changed();
        }
        changed
    }

    /// The device (as "Location/Name") behind an input's change: the
    /// device itself, or what last changed the rule (`rule_causes`) or
    /// variable.
    fn cause_of(
        &self,
        source: &InputSource,
        rule_causes: &BTreeMap<String, String>,
    ) -> Option<String> {
        match source {
            InputSource::Value { device, .. } => {
                let id = self.resolve_device(device).ok()?;
                Some(self.device_label(&id))
            }
            InputSource::Rule(name) => rule_causes.get(&name.to_lowercase()).cloned(),
            InputSource::Variable(id) => self.variable_causes.get(id).cloned(),
            InputSource::Clock | InputSource::AppState | InputSource::Button(_) => None,
        }
    }

    fn set_variable_cause(&mut self, var: String, cause: Option<String>) {
        match cause {
            Some(c) => self.variable_causes.insert(var, c),
            None => self.variable_causes.remove(&var),
        };
    }

    /// A device as "Location/Name" (just the name without a location).
    fn device_label(&self, id: &str) -> String {
        let name = self.device_name(id);
        let location = self
            .devices
            .iter()
            .find(|d| d.id == id)
            .and_then(|d| self.location_label(d.location.as_deref()));
        match location {
            Some(l) => format!("{l}/{name}"),
            None => name,
        }
    }

    /// Fires trigger `i` if its `when` agrees: false if it doesn't. The
    /// variables it sets go into `sets` (all of them, or none on an error).
    fn fire_trigger(
        &self,
        i: usize,
        info: &automation::TriggerInfo,
        inputs: &[Option<Value>],
        old: &[Option<Value>],
        sets: &mut Vec<(String, Value)>,
    ) -> Result<bool, String> {
        if !self.rule_set.trigger_fires(i, inputs, old)? {
            return Ok(false);
        }
        let mut new: Vec<(String, Value)> = Vec::new();
        for (n, id) in info.sets.iter().enumerate() {
            let current = sets
                .iter()
                .chain(new.iter())
                .rev()
                .find(|(v, _)| v == id)
                .or_else(|| self.variables.iter().find(|(v, _)| v == id))
                .map(|(_, v)| v.clone());
            let Some(current) = current else { continue };
            let value = self
                .rule_set
                .trigger_set_value(i, n, &current, inputs, old)?;
            new.push((id.clone(), value));
        }
        sets.extend(new);
        Ok(true)
    }

    /// Restarts a rule's running delay, or else its reminder (as `r` on the
    /// Automations screen); nothing if it has neither.
    fn restart_rule(&mut self, name: &str, now: i64) {
        let Ok(i) = self.rule_index(name) else { return };
        let info = &self.automations.rules[i];
        let key = info.name.to_lowercase();
        let (delay_on, delay_off) = (info.delay_on, info.delay_off);
        let Some(state) = self.rule_states.iter_mut().find(|s| s.name == info.name) else {
            return;
        };
        if state.until.is_some() {
            let delay = match state.status {
                RuleStatus::On => delay_off,
                _ => delay_on,
            };
            state.condition_since = now;
            state.until = Some(now + delay.unwrap_or(0));
            self.emit(Event::RuleStates(self.rule_states.clone()));
        } else if self.restart_reminder(&key, now) {
            self.sync_next_notices();
        }
    }

    /// Starts the repeat (or snooze) of a rule's notification over; false
    /// if none is waiting.
    fn restart_reminder(&mut self, key: &str, now: i64) -> bool {
        let repeat = self
            .automations
            .rules
            .iter()
            .find(|r| r.name.to_lowercase() == key)
            .and_then(|r| r.repeat);
        match self.rule_notified.get_mut(key) {
            Some((_, next @ Some(_))) => {
                *next = Some(now + repeat.unwrap_or(SNOOZE_MS));
                true
            }
            _ => false,
        }
    }

    /// The rule named `name` (ignoring case), by index: its key
    /// (`file/Name`), or its name if only one file has a rule of that name.
    fn rule_index(&self, name: &str) -> Result<usize, String> {
        let name = name.trim();
        let rules = &self.automations.rules;
        if let Some(i) = rules.iter().position(|r| r.name.eq_ignore_ascii_case(name)) {
            return Ok(i);
        }
        let found: Vec<usize> = (0..rules.len())
            .filter(|&i| rules[i].short.eq_ignore_ascii_case(name))
            .collect();
        match found.as_slice() {
            [i] => Ok(*i),
            [] => Err(format!("There is no rule \"{name}\"")),
            _ => Err(format!(
                "\"{name}\" is a rule in several files; name it as file/Name"
            )),
        }
    }

    /// Starts a rule's running delay over (`cancel`: ends it now, so the
    /// rule follows its condition at once). Without a delay running, starts
    /// its reminder over (`cancel`: no more reminders until it turns off).
    fn reset_timer(&mut self, name: &str, cancel: bool) -> Result<String, String> {
        let i = self.rule_index(name)?;
        let info = self.automations.rules[i].clone();
        let now = self.rule_clock();
        let key = info.name.to_lowercase();
        let state = self
            .rule_states
            .iter_mut()
            .find(|s| s.name == info.name)
            .ok_or("The rule hasn't been worked out yet")?;
        if state.until.is_some() {
            let delay = match state.status {
                RuleStatus::On => info.delay_off,
                _ => info.delay_on,
            };
            state.condition_since = if cancel {
                now - delay.unwrap_or(0)
            } else {
                now
            };
            // Logged before what it causes (e.g. the rule turning off).
            let entry = if cancel {
                format!("{}: delay ended by hand", info.name)
            } else {
                format!("{}: delay restarted by hand", info.name)
            };
            let source = self.by_hand("Automations screen");
            self.log(Level::Info, &source, entry, false);
            self.update_rules(true);
            return Ok(if cancel {
                format!("Ended the delay of {}", info.name)
            } else {
                format!("Restarted the delay of {}", info.name)
            });
        }
        let message = if cancel {
            match self.rule_notified.get_mut(&key) {
                Some((_, next @ Some(_))) => {
                    *next = None;
                    format!("No more reminders from {} until it turns off", info.name)
                }
                _ => return Err(format!("{} has no timer running", info.name)),
            }
        } else if self.restart_reminder(&key, now) {
            format!("Restarted the reminder of {}", info.name)
        } else {
            return Err(format!("{} has no timer running", info.name));
        };
        let source = self.by_hand("Automations screen");
        self.log(Level::Info, &source, format!("{message}, by hand"), false);
        self.sync_next_notices();
        Ok(message)
    }

    /// Snoozes an automation's notification: it goes away, and comes back
    /// after [`SNOOZE_MS`] if the rule is still on.
    fn snooze_notification(&mut self, id: u64) -> Result<String, String> {
        let now = self.rule_clock();
        let (key, entry) = self
            .rule_notified
            .iter_mut()
            .find(|(_, (n, _))| *n == id)
            .ok_or("Only notifications from automations can be snoozed")?;
        entry.1 = Some(now + SNOOZE_MS);
        let key = key.clone();
        self.remove_notifications(|n| n.id == id);
        self.sync_next_notices();
        let name = self
            .automations
            .rules
            .iter()
            .find(|r| r.name.to_lowercase() == key)
            .map_or(key.clone(), |r| r.name.clone());
        Ok(format!(
            "Snoozed {name} for {}",
            automation::duration_text(SNOOZE_MS)
        ))
    }

    /// Copies when each rule notifies next into its state, telling the
    /// frontends if that changed.
    fn sync_next_notices(&mut self) {
        let mut changed = false;
        for state in &mut self.rule_states {
            let next = self
                .rule_notified
                .get(&state.name.to_lowercase())
                .and_then(|(_, next)| *next);
            if state.next_notice != next {
                state.next_notice = next;
                changed = true;
            }
        }
        if changed {
            self.emit(Event::RuleStates(self.rule_states.clone()));
        }
    }

    /// Raises a notification for each notifying rule that turned on (and
    /// again every `repeat` while on), and withdraws it once the rule is off
    /// (or gone).
    fn check_rule_notifications(&mut self) {
        let now = self.rule_clock();
        let mut notified = BTreeMap::new();
        let mut ended = Vec::new();
        let mut replaced = Vec::new();
        let mut raise = Vec::new();
        for (info, state) in self.automations.rules.iter().zip(&self.rule_states) {
            let key = info.name.to_lowercase();
            let had = self.rule_notified.get(&key).copied();
            let text = || state.notice.clone().unwrap_or_else(|| info.name.clone());
            match (had, state.status) {
                (Some((n, _)), RuleStatus::Off) => ended.push(n),
                // Time to remind again (even if dismissed or snoozed): the
                // reminder takes the place of the last one.
                (Some((n, Some(next))), RuleStatus::On) if info.notifies && now >= next => {
                    replaced.push(n);
                    raise.push((key, text(), info.repeat, info.level));
                }
                (Some(n), _) if info.notifies => {
                    notified.insert(key, n);
                }
                (Some((n, _)), _) => ended.push(n),
                (None, RuleStatus::On) if info.notifies => {
                    raise.push((key, text(), info.repeat, info.level))
                }
                (None, _) => {}
            }
        }
        // Rules that are gone.
        for (key, (n, _)) in &self.rule_notified {
            if !self
                .automations
                .rules
                .iter()
                .any(|r| r.name.to_lowercase() == *key)
            {
                ended.push(*n);
            }
        }
        // Ended ones stay (the window is a log), marked as ended.
        let mut changed = self.end_notifications(&ended);
        if !replaced.is_empty() {
            changed |= self.remove_notifications(|n| replaced.contains(&n.id)) > 0;
        }
        for (key, text, repeat, level) in raise {
            let source = automation_source(self.rule_causes.get(&key));
            // (Not kept at its level: 0, which is no notification.)
            let n = self.log(level, &source, text, true).unwrap_or(0);
            notified.insert(key, (n, repeat.map(|r| now + r)));
            changed = true;
        }
        self.rule_notified = notified;
        if changed {
            self.notifications_dirty = true;
        }
        for state in &mut self.rule_states {
            state.next_notice = self
                .rule_notified
                .get(&state.name.to_lowercase())
                .and_then(|(_, next)| *next);
        }
    }

    pub fn monitor_states(&self) -> &[MonitorState] {
        &self.states
    }

    /// Turns the battery monitor on or off (from the config).
    pub fn use_monitors(&mut self, enabled: bool) {
        self.monitors_enabled = enabled;
        self.update_levels();
    }

    /// What each monitor measures: the level by its profile for battery
    /// monitors, the value for generic ones (none while monitors are off).
    fn compute_states(&self) -> Vec<MonitorState> {
        if !self.monitors_enabled {
            return Vec::new();
        }
        self.monitors
            .iter()
            .map(|m| {
                let node = self.nodes.get(&m.device_id);
                let value = node.and_then(|n| battery::value_of(n, &m.key));
                let reading = node.and_then(|n| monitor::reading(n, &m.key));
                let spec = node
                    .and_then(|n| n.recognition.model.as_ref())
                    .and_then(|model| model.value(&m.key));
                let shown = reading.as_ref().map(|v| match spec {
                    Some(spec) => spec.display(v),
                    None => v.to_string(),
                });
                let (percent, error) = match m.kind {
                    monitor::MonitorKind::Battery => {
                        match value.and_then(|v| self.profile_set.percent(&m.profile, v)) {
                            Some(Ok(p)) => (Some(p), None),
                            Some(Err(e)) => (None, Some(e)),
                            None => (None, None),
                        }
                    }
                    monitor::MonitorKind::Generic => (None, None),
                };
                MonitorState {
                    device_id: m.device_id.clone(),
                    key: m.key.clone(),
                    value,
                    percent,
                    shown,
                    error,
                    triggered: self
                        .triggered
                        .contains_key(&(m.device_id.clone(), m.key.clone())),
                    reported: node.and_then(|n| n.last_report),
                    silent: self
                        .silent
                        .contains_key(&(m.device_id.clone(), m.key.clone())),
                }
            })
            .collect()
    }

    /// Works out the states again, raises and ends notifications, and tells
    /// the frontends if anything changed.
    fn update_levels(&mut self) {
        let states = self.compute_states();
        let before = std::mem::replace(&mut self.states, states);
        self.check_monitors();
        self.check_silence();
        for state in &mut self.states {
            let id = (state.device_id.clone(), state.key.clone());
            state.triggered = self.triggered.contains_key(&id);
            state.silent = self.silent.contains_key(&id);
        }
        if self.states != before {
            self.emit(Event::MonitorStates(self.states.clone()));
        }
    }

    pub fn notifications(&self) -> &[Notification] {
        &self.notifications
    }

    /// Raises a notification for each monitor whose condition started to
    /// hold, and marks it ended once the condition stops (past the margin).
    /// One that was dismissed stays dismissed until then.
    fn check_monitors(&mut self) {
        if !self.monitors_enabled {
            let end: Vec<u64> = std::mem::take(&mut self.triggered).into_values().collect();
            if self.end_notifications(&end) {
                self.notifications_dirty = true;
            }
            return;
        }
        let mut raise = Vec::new();
        let mut end = Vec::new();
        let mut triggered = BTreeMap::new();
        for (m, state) in self.monitors.iter().zip(&self.states) {
            let id = (m.device_id.clone(), m.key.clone());
            let before = self.triggered.get(&id).copied();
            // Only values reported since the start: one read back from the
            // history may be old.
            let live = self
                .nodes
                .get(&m.device_id)
                .and_then(|n| n.properties.get(&m.key))
                .is_some_and(|p| !p.restored);
            let reading = match m.kind {
                _ if !live => None,
                monitor::MonitorKind::Battery => state.percent.map(Value::Number),
                monitor::MonitorKind::Generic => self
                    .nodes
                    .get(&m.device_id)
                    .and_then(|n| monitor::reading(n, &m.key)),
            };
            let holds = monitor::holds(m, reading.as_ref(), before.is_some());
            match (before, holds) {
                (Some(n), true) => {
                    triggered.insert(id, n);
                }
                (Some(n), false) => end.push(n),
                (None, true) => raise.push((id, m, state)),
                (None, false) => {}
            }
        }
        // Monitors that were removed.
        for (id, n) in &self.triggered {
            if !self
                .monitors
                .iter()
                .any(|m| (m.device_id.as_str(), m.key.as_str()) == (id.0.as_str(), id.1.as_str()))
            {
                end.push(*n);
            }
        }
        end.dedup();
        let raise: Vec<_> = raise
            .into_iter()
            .map(|(id, m, state)| {
                let source = match m.kind {
                    monitor::MonitorKind::Battery => "Battery monitor",
                    monitor::MonitorKind::Generic => "Monitor",
                };
                (id, m.level, source, self.monitor_text(m, state))
            })
            .collect();
        // They stay (the window is a log), marked as ended.
        let mut changed = self.end_notifications(&end);
        for (id, level, source, text) in raise {
            let n = self.log(level, source, text, true).unwrap_or(0);
            triggered.insert(id, n);
            changed = true;
        }
        self.triggered = triggered;
        if changed {
            self.notifications_dirty = true;
        }
    }

    /// Raises a notification for each monitor whose value has been silent
    /// longer than its `silent_after`, and ends it when the value is
    /// reported again. True if any notification changed.
    fn check_silence(&mut self) -> bool {
        let now = self.rule_clock();
        let mut keep = BTreeMap::new();
        let mut raise = Vec::new();
        if self.monitors_enabled {
            for m in &self.monitors {
                let id = (m.device_id.clone(), m.key.clone());
                let last = self.nodes.get(&m.device_id).and_then(|n| n.last_report);
                if !monitor::is_silent(m, last, self.started_at, now) {
                    continue;
                }
                match self.silent.get(&id) {
                    Some(&n) => {
                        keep.insert(id, n);
                    }
                    None => raise.push((id, m.clone(), last)),
                }
            }
        }
        let end: Vec<u64> = self
            .silent
            .iter()
            .filter(|(id, _)| !keep.contains_key(*id))
            .map(|(_, n)| *n)
            .collect();
        if end.is_empty() && raise.is_empty() {
            return false;
        }
        self.end_notifications(&end);
        for (id, m, last) in raise {
            let source = match m.kind {
                monitor::MonitorKind::Battery => "Battery monitor",
                monitor::MonitorKind::Generic => "Monitor",
            };
            let text = self.silence_text(&m, last, now);
            let n = self.log(m.silent_level, source, text, true).unwrap_or(0);
            keep.insert(id, n);
        }
        self.silent = keep;
        self.notifications_dirty = true;
        true
    }

    /// "Freezer in Kitchen: nothing reported for 1d2h (last Dec 20 14:03)".
    fn silence_text(&self, m: &Monitor, last: Option<i64>, now: i64) -> String {
        let device = self.devices.iter().find(|d| d.id == m.device_id);
        let mut name = self.device_name(&m.device_id);
        if let Some(location) = self.location_label(device.and_then(|d| d.location.as_deref())) {
            name.push_str(&format!(" in {location}"));
        }
        let since = last.unwrap_or(self.started_at).max(self.started_at);
        let minutes = u32::try_from((now - since).max(0) / 60_000).unwrap_or(u32::MAX);
        let age = monitor::Period { minutes };
        let when = |ts: i64| {
            chrono::DateTime::from_timestamp_millis(ts)
                .map(|t| {
                    t.with_timezone(&chrono::Local)
                        .format("%b %d %H:%M")
                        .to_string()
                })
                .unwrap_or_default()
        };
        match last {
            Some(t) => format!("{name}: nothing reported for {age} (last {})", when(t)),
            None => format!("{name}: nothing reported for {age}, since the daemon started"),
        }
    }

    /// The notification text of a monitor whose condition holds.
    fn monitor_text(&self, m: &Monitor, state: &MonitorState) -> String {
        let device = self.devices.iter().find(|d| d.id == m.device_id);
        let mut name = self.device_name(&m.device_id);
        if let Some(location) = self.location_label(device.and_then(|d| d.location.as_deref())) {
            name.push_str(&format!(" in {location}"));
        }
        let shown = state.shown.clone().unwrap_or_else(|| "—".into());
        if let Some(text) = &m.text {
            let value = match state.percent {
                Some(p) => format!("{p:.0} %"),
                None => shown,
            };
            return text.replace("{value}", &value);
        }
        let threshold = m.threshold.clone().unwrap_or(Value::Null);
        match m.kind {
            monitor::MonitorKind::Battery => format!(
                "Battery low: {name} is at {:.0} % ({}, notify below {threshold} %)",
                state.percent.unwrap_or_default(),
                m.key,
            ),
            monitor::MonitorKind::Generic => {
                let spec = self
                    .nodes
                    .get(&m.device_id)
                    .and_then(|n| n.recognition.model.as_ref())
                    .and_then(|model| model.value(&m.key));
                match m.when {
                    monitor::Condition::Is => format!("{name}: {} is {shown}", m.key),
                    _ => format!(
                        "{name}: {} is {shown}, {}",
                        m.key,
                        m.condition_text(spec).unwrap_or_default()
                    ),
                }
            }
        }
    }

    /// Marks notifications as ended (now); true if any changed. The
    /// caller tells the frontends.
    fn end_notifications(&mut self, ids: &[u64]) -> bool {
        let now = history::now_ms();
        let mut changed = false;
        for n in &mut self.notifications {
            if ids.contains(&n.id) && n.ended.is_none() {
                n.ended = Some(now);
                if let Some(file) = &mut self.log_file {
                    file.ended(n);
                }
                changed = true;
            }
        }
        changed
    }

    /// Takes notifications off the main menu (dismissed or snoozed),
    /// noting it in the file.
    fn remove_notifications(&mut self, remove: impl Fn(&Notification) -> bool) -> usize {
        let now = history::now_ms();
        let before = self.notifications.len();
        let file = &mut self.log_file;
        self.notifications.retain(|n| {
            if !remove(n) {
                return true;
            }
            if let Some(file) = file {
                file.dismissed(n, now);
            }
            false
        });
        let removed = before - self.notifications.len();
        if removed > 0 {
            self.notifications_dirty = true;
        }
        removed
    }

    /// Dismisses a notification, or all of them. A low battery that was
    /// dismissed notifies again only after it has been replaced.
    /// `level`: with no `id`, only those at that level or more important.
    fn dismiss_notifications(&mut self, ids: Vec<u64>) -> Result<String, String> {
        let wanted: std::collections::HashSet<u64> = ids.iter().copied().collect();
        match (
            ids.len(),
            self.remove_notifications(|n| wanted.contains(&n.id)),
        ) {
            (1, 0) => Err("That notification is gone already".into()),
            (_, 0) => Err("There are no notifications".into()),
            (_, 1) => Ok("Dismissed the notification".into()),
            (_, n) => Ok(format!("Dismissed {n} notifications")),
        }
    }

    pub fn battery_profiles(&self) -> &BatteryProfiles {
        &self.profiles
    }

    /// Writes pending history and stops the history writer.
    pub fn close(&mut self) {
        if let Some(mut history) = self.history.take() {
            history.close();
        }
    }

    fn is_selected(&self, id: &str) -> bool {
        self.devices.iter().any(|d| d.id == id)
    }

    // ----- Data sources -----

    /// An event from `sources[source]`.
    pub fn on_source(&mut self, source: usize, event: SourceEvent) {
        match event {
            SourceEvent::Status(status) => {
                let Some(state) = self.sources.get_mut(source) else {
                    return;
                };
                if state.status != status {
                    state.status = status.clone();
                    self.emit(Event::SourceStatus { source, status });
                    self.check_started();
                }
            }
            SourceEvent::Received(updates) => {
                self.message_count += 1;
                for update in updates {
                    self.apply(source, update);
                }
                // A new device, or a new value, may be one that can be set.
                self.update_controls();
            }
        }
    }

    /// Merges what a source says about a device into its node.
    fn apply(&mut self, source: usize, update: NodeUpdate) {
        let now = self.rule_clock();
        let recording = self.history.is_some() && self.is_selected(&update.id);
        let is_new = !self.nodes.contains_key(&update.id);
        let source_name = self.sources.get(source).map_or("", |s| s.name.as_str());
        let node = self
            .nodes
            .entry(update.id.clone())
            .or_insert_with(|| Node::new(update.id, update.name, update.protocol));
        // Its own name, when it says (a TeslaMate car's display_name can
        // come after its other values).
        if let Some((_, name)) = update.info.iter().find(|(k, _)| k == "display_name") {
            node.name = name.clone();
        }
        node.source = source_name.to_string();
        let before = (node.recognition.clone(), node.info.clone());
        let new_origin = match &update.origin {
            Some(origin) => {
                node.last_seen = now;
                node.topics.insert(origin.clone())
            }
            None => false,
        };
        let reported = update
            .values
            .iter()
            .any(|(k, _)| !crate::catalog::AVAILABILITY_KEYS.contains(&k.as_str()));
        if update.origin.is_some() && !update.retained && reported {
            node.last_report = Some(now);
        }
        node.info.extend(update.info);
        if update.online.is_some() {
            node.online = update.online;
        }
        let origin = update.origin.unwrap_or_default();
        if recording && let Some(history) = &mut self.history {
            for (key, value) in &update.values {
                if wants_history(node, key) {
                    history.record(&node.id, key, value, now);
                }
            }
        }
        for (key, value) in &update.values {
            node.set(key.clone(), value.clone(), &origin, now);
        }
        self.catalog.update(node);
        let event =
            if is_new || new_origin || (node.recognition.clone(), node.info.clone()) != before {
                Event::Node(Box::new(node.clone()))
            } else {
                Event::Values {
                    id: node.id.clone(),
                    last_seen: node.last_seen,
                    last_report: node.last_report,
                    online: node.online,
                    values: update
                        .values
                        .iter()
                        .map(|(k, _)| (k.clone(), node.properties[k].clone()))
                        .collect(),
                }
            };
        let id = node.id.clone();
        let source = node.source.clone();
        self.emit(event);
        if self.monitors.iter().any(|b| b.device_id == id) {
            self.update_levels();
        }
        if !self.rule_set.is_empty() {
            let keys = update.values.iter().map(|(k, _)| k.clone()).collect();
            self.reported = Some((id.clone(), keys));
            self.update_rules(false);
        }
        // My devices remember the source they come from (e.g. when it was
        // renamed), and the vendor and model they report.
        let (vendor, model) = self
            .nodes
            .get(&id)
            .map(|n| (n.info.get("vendor").cloned(), n.info.get("model").cloned()))
            .unwrap_or_default();
        if let Some(device) = self.devices.iter_mut().find(|d| d.id == id) {
            let mut changed = false;
            if device.source != source && !source.is_empty() {
                device.source = source;
                changed = true;
            }
            if model.is_some() && (device.vendor != vendor || device.model != model) {
                device.vendor = vendor;
                device.model = model;
                changed = true;
            }
            if changed {
                let note = self.devices_changed(String::new()).unwrap_or_default();
                if !note.is_empty() {
                    eprintln!("Recording {id}{note}");
                }
            }
        }
    }

    /// Test helper: an MQTT message as the MQTT source (source 0) reports it.
    #[cfg(test)]
    pub(crate) fn mqtt(&mut self, topic: &str, payload: &[u8]) {
        let updates = crate::source::mqtt::translate(topic, payload, "zigbee2mqtt");
        self.on_source(0, SourceEvent::Received(updates));
    }

    // ----- Requests from frontends -----

    /// A request from the frontend `from`, which the log names for changes
    /// made by hand.
    pub fn request_from(
        &mut self,
        request: Request,
        from: Option<String>,
    ) -> Result<Reply, String> {
        self.frontend = from;
        let result = self.request(request);
        self.frontend = None;
        result
    }

    /// The log's source for something done by hand on `screen`, with the
    /// frontend if known: "Automations screen · TUI pts/5".
    fn by_hand(&self, screen: &str) -> String {
        match &self.frontend {
            Some(f) => format!("{screen} · {f}"),
            None => screen.to_string(),
        }
    }

    pub fn request(&mut self, request: Request) -> Result<Reply, String> {
        // Changes to devices and locations are logged with their frontend.
        let configures = matches!(
            request,
            Request::AddDevice { .. }
                | Request::RenameDevice { .. }
                | Request::RemoveDevice { .. }
                | Request::SetLocation { .. }
                | Request::AddLocation { .. }
                | Request::RenameLocation { .. }
                | Request::SetLocationId { .. }
                | Request::RemoveLocation { .. }
        );
        let reply = self.handle(request);
        if configures && let Ok(Reply::Done(text)) = &reply {
            let source = self.by_hand("Configuration");
            self.log(Level::Debug, &source, text.clone(), false);
        }
        reply
    }

    fn handle(&mut self, request: Request) -> Result<Reply, String> {
        match request {
            Request::Snapshot => Ok(Reply::Snapshot(Box::new(self.snapshot()))),
            Request::AddDevice { id, name, location } => self
                .add_device(&id, &name, location.as_deref())
                .map(Reply::Done),
            Request::RenameDevice { id, name } => self.rename_device(&id, &name).map(Reply::Done),
            Request::RemoveDevice { id } => self.remove_device(&id).map(Reply::Done),
            Request::SetLocation { id, location } => {
                self.set_location(&id, location).map(Reply::Done)
            }
            Request::AddLocation { name, id, device } => self
                .add_location(&name, id.as_deref(), device.as_deref())
                .map(Reply::Done),
            Request::RenameLocation { id, new_name } => {
                self.rename_location(&id, &new_name).map(Reply::Done)
            }
            Request::SetLocationId { id, new_id } => {
                self.set_location_id(&id, &new_id).map(Reply::Done)
            }
            Request::RemoveLocation { id } => self.remove_location(&id).map(Reply::Done),
            Request::SetMonitor { monitor, replace } => {
                self.set_monitor(monitor, replace).map(Reply::Done)
            }
            Request::RemoveMonitor { device_id, key } => {
                self.remove_monitor(&device_id, &key).map(Reply::Done)
            }
            Request::DismissNotification { ids } => {
                self.dismiss_notifications(ids).map(Reply::Done)
            }
            Request::SnoozeNotification { id } => self.snooze_notification(id).map(Reply::Done),
            Request::PauseAutomations { paused } => self.pause_automations(paused).map(Reply::Done),
            Request::AddToModel { device_id } => self.add_to_model(&device_id).map(Reply::Done),
            Request::SetDeviceValue {
                device_id,
                key,
                value,
            } => self
                .set_device_value(&device_id, &key, value)
                .map(Reply::Done),
            Request::SetVariable {
                name,
                value,
                dashboard,
            } => self.set_variable(&name, value, dashboard).map(Reply::Done),
            Request::PressButton { button } => self.press_button(&button).map(Reply::Done),
            Request::RestartTimer { rule } => self.reset_timer(&rule, false).map(Reply::Done),
            Request::CancelTimer { rule } => self.reset_timer(&rule, true).map(Reply::Done),
            Request::History(query) => self
                .history_page(&query)
                .map(|p| Reply::History(Box::new(p))),
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            seq: self.seq,
            sources: self.sources.clone(),
            message_count: self.message_count,
            nodes: self.nodes.values().cloned().collect(),
            devices: self.devices.clone(),
            locations: self.locations.clone(),
            monitors: self.monitors.clone(),
            battery_profiles: self.profiles.clone(),
            monitor_states: self.states.clone(),
            monitors_enabled: self.monitors_enabled,
            notifications: self.notifications.clone(),
            automations: self.automations.clone(),
            rule_states: self.rule_states.clone(),
            trigger_states: self.trigger_states.clone(),
            card_states: self.card_states.clone(),
            variables: self.variables.clone(),
            history: self.history.as_ref().map(|h| h.backend_name().to_string()),
            window_level: self.window_level,
            controls: self.controls_map(),
        }
    }

    /// The friendly name to store for `name`: none when empty or the same as
    /// the discovered name. Several devices may have the same name (devices
    /// are told apart by ID).
    fn friendly_name(discovered: &str, name: &str) -> Result<Option<String>, String> {
        let name = name.trim();
        if name.chars().count() > MAX_NAME_LEN {
            return Err(format!("Names can be at most {MAX_NAME_LEN} characters"));
        }
        Ok((!name.is_empty() && name != discovered).then(|| name.to_string()))
    }

    fn add_device(
        &mut self,
        id: &str,
        name: &str,
        location: Option<&str>,
    ) -> Result<String, String> {
        if self.is_selected(id) {
            return Err("The device is already in My devices".into());
        }
        let node = self.nodes.get(id).ok_or("The device is not known (yet)")?;
        let mut device = SavedDevice {
            id: node.id.clone(),
            name: node.name.clone(),
            protocol: node.protocol,
            source: node.source.clone(),
            friendly_name: None,
            location: None,
            vendor: node.info.get("vendor").cloned(),
            model: node.info.get("model").cloned(),
        };
        device.friendly_name = Self::friendly_name(&device.name, name)?;
        // An existing location (any case), or a new one. Everything is
        // checked before anything changes.
        let location = location.map(str::trim).filter(|l| !l.is_empty());
        let (location, new_location) = match location {
            Some(l) => match self.location(l) {
                Some(existing) => (Some(existing.clone()), false),
                None => {
                    let name = self.location_name(l, None)?;
                    let id = store::new_location_id(&self.locations, &name);
                    (Some(Location { id, name }), true)
                }
            },
            None => (None, false),
        };
        let location_id = location.as_ref().map(|l| l.id.clone());
        self.check_name_free(id, device.display_name(), location_id.as_deref())?;
        device.location = location_id;
        // Start the history with the values the device has already reported.
        if let Some(history) = &mut self.history {
            for (key, p) in node
                .properties
                .iter()
                .filter(|(k, _)| wants_history(node, k))
            {
                history.record(&node.id, key, &p.value, p.updated_at);
            }
        }
        let message = match (&location, new_location) {
            (Some(l), true) => format!(
                "Added {} in the new location {}",
                device.display_name(),
                l.name
            ),
            (Some(l), false) => format!("Added {} in {}", device.display_name(), l.name),
            (None, _) => format!("Added {}", device.display_name()),
        };
        if new_location && let Some(l) = location {
            self.locations.push(l);
            self.emit(Event::Locations(self.locations.clone()));
        }
        self.devices.push(device);
        self.devices_changed(message)
    }

    fn rename_device(&mut self, id: &str, name: &str) -> Result<String, String> {
        let (discovered, location) = match self.devices.iter().find(|d| d.id == id) {
            Some(d) => (d.name.clone(), d.location.clone()),
            None => return Err("The device is not in My devices".into()),
        };
        let friendly = Self::friendly_name(&discovered, name)?;
        let new_name = friendly.as_deref().unwrap_or(&discovered);
        self.check_name_free(id, new_name, location.as_deref())?;
        let device = self.devices.iter_mut().find(|d| d.id == id).unwrap();
        let old = device.display_name().to_string();
        device.friendly_name = friendly;
        let message = format!("Renamed {old} to {}", device.display_name());
        self.devices_changed(message)
    }

    fn remove_device(&mut self, id: &str) -> Result<String, String> {
        let i = self
            .devices
            .iter()
            .position(|d| d.id == id)
            .ok_or("The device is not in My devices")?;
        let device = self.devices.remove(i);
        // Its battery monitors go with it.
        let before = self.monitors.len();
        self.monitors.retain(|b| b.device_id != id);
        if self.monitors.len() != before {
            self.emit(Event::Monitors(self.monitors.clone()));
            self.update_levels();
        }
        self.devices_changed(format!("Removed {}", device.display_name()))
    }

    /// The display name of a device of My devices.
    fn device_name(&self, id: &str) -> String {
        self.devices
            .iter()
            .find(|d| d.id == id)
            .map_or(id.to_string(), |d| d.display_name().to_string())
    }

    fn set_monitor(
        &mut self,
        monitor: Monitor,
        replace: Option<(String, String)>,
    ) -> Result<String, String> {
        let text = monitor
            .text
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_string);
        let mut monitor = Monitor {
            key: monitor.key.trim().to_string(),
            text,
            ..monitor
        };
        if monitor.kind == monitor::MonitorKind::Generic {
            monitor.profile.clear();
        }
        monitor.validate()?;
        if !self.is_selected(&monitor.device_id) {
            return Err("Only devices in My devices can be monitored".into());
        }
        if monitor.kind == monitor::MonitorKind::Battery {
            let profile =
                battery::find(&self.profiles.profiles, &monitor.profile).ok_or_else(|| {
                    format!(
                        "There is no battery profile named \"{}\"",
                        monitor.profile.trim()
                    )
                })?;
            monitor.profile = profile.name.clone();
        }
        let same = |b: &Monitor, (id, key): (&str, &str)| b.device_id == id && b.key == key;
        let replacing = match &replace {
            Some((id, key)) => Some(
                self.monitors
                    .iter()
                    .position(|b| same(b, (id, key)))
                    .ok_or("That monitor no longer exists")?,
            ),
            None => None,
        };
        let taken = self
            .monitors
            .iter()
            .enumerate()
            .any(|(i, b)| Some(i) != replacing && same(b, (&monitor.device_id, &monitor.key)));
        if taken {
            return Err(format!(
                "{} {} is already monitored",
                self.device_name(&monitor.device_id),
                monitor.value_label()
            ));
        }
        let what = format!(
            "{} {}",
            self.device_name(&monitor.device_id),
            monitor.value_label()
        );
        let message = match replacing {
            Some(i) => {
                self.monitors[i] = monitor;
                format!("Changed the monitor of {what}")
            }
            None => {
                self.monitors.push(monitor);
                format!("Monitoring {what}")
            }
        };
        self.monitors_changed(message)
    }

    fn remove_monitor(&mut self, device_id: &str, key: &str) -> Result<String, String> {
        let i = self
            .monitors
            .iter()
            .position(|b| b.device_id == device_id && b.key == key)
            .ok_or("That monitor no longer exists")?;
        self.monitors.remove(i);
        let message = format!("Stopped monitoring {} {key}", self.device_name(device_id));
        self.monitors_changed(message)
    }

    /// Saves and tells the frontends that the battery monitors changed.
    fn monitors_changed(&mut self, message: String) -> Result<String, String> {
        self.emit(Event::Monitors(self.monitors.clone()));
        self.update_levels();
        Ok(self.save(message))
    }

    /// Within a location, device names must be unique (ignoring case).
    /// Devices without a location may share names.
    fn check_name_free(&self, id: &str, name: &str, location: Option<&str>) -> Result<(), String> {
        let Some(location) = location else {
            return Ok(());
        };
        let taken = self.devices.iter().any(|d| {
            d.id != id
                && d.location.as_deref() == Some(location)
                && d.display_name().eq_ignore_ascii_case(name)
        });
        if taken {
            return Err(format!(
                "There already is a device named \"{name}\" in {}",
                self.location_label(Some(location)).unwrap_or_default()
            ));
        }
        Ok(())
    }

    /// The location named `name` (ignoring case).
    fn location(&self, name: &str) -> Option<&Location> {
        self.locations
            .iter()
            .find(|l| l.name.eq_ignore_ascii_case(name.trim()))
    }

    fn location_by_id(&self, id: &str) -> Result<&Location, String> {
        self.locations
            .iter()
            .find(|l| l.id == id)
            .ok_or_else(|| "That location no longer exists".into())
    }

    /// The name of a location, if it exists.
    fn location_label(&self, id: Option<&str>) -> Option<String> {
        let id = id?;
        self.locations
            .iter()
            .find(|l| l.id == id)
            .map(|l| l.name.clone())
    }

    fn set_location(&mut self, id: &str, location: Option<LocationId>) -> Result<String, String> {
        let label = match &location {
            Some(l) => Some(self.location_by_id(l)?.name.clone()),
            None => None,
        };
        let name = self
            .devices
            .iter()
            .find(|d| d.id == id)
            .ok_or("The device is not in My devices")?
            .display_name()
            .to_string();
        self.check_name_free(id, &name, location.as_deref())?;
        let device = self.devices.iter_mut().find(|d| d.id == id).unwrap();
        device.location = location;
        let message = match label {
            Some(l) => format!("{name} is in {l}"),
            None => format!("{name} has no location"),
        };
        self.devices_changed(message)
    }

    /// A trimmed, valid location name not used by another location
    /// (`except` is the one being renamed).
    fn location_name(&self, name: &str, except: Option<&str>) -> Result<String, String> {
        let name = name.trim();
        if name.is_empty() {
            return Err("A location needs a name".into());
        }
        if name.chars().count() > MAX_NAME_LEN {
            return Err(format!("Names can be at most {MAX_NAME_LEN} characters"));
        }
        if let Some(other) = self.location(name)
            && Some(other.id.as_str()) != except
        {
            return Err(format!("There already is a location \"{}\"", other.name));
        }
        Ok(name.to_string())
    }

    /// Adds a location, and puts `device` in it if given.
    fn add_location(
        &mut self,
        name: &str,
        id: Option<&str>,
        device: Option<&str>,
    ) -> Result<String, String> {
        let name = self.location_name(name, None)?;
        let id = match id.map(str::trim).filter(|i| !i.is_empty()) {
            Some(id) => self.location_id_free(id, None)?,
            None => store::new_location_id(&self.locations, &name),
        };
        if let Some(device) = device
            && !self.is_selected(device)
        {
            return Err("The device is not in My devices".into());
        }
        self.locations.push(Location {
            id: id.clone(),
            name: name.clone(),
        });
        let Some(device) = device else {
            return self.locations_changed(format!("Added location {name}"));
        };
        // A new location is empty, so the device's name is free there.
        self.emit(Event::Locations(self.locations.clone()));
        let device = self.devices.iter_mut().find(|d| d.id == device).unwrap();
        device.location = Some(id);
        let message = format!("{} is in the new location {name}", device.display_name());
        self.devices_changed(message)
    }

    /// A valid location ID that no other location (but `except`) has.
    fn location_id_free(&self, id: &str, except: Option<&str>) -> Result<String, String> {
        if !crate::ids::valid(id) {
            return Err(format!(
                "An ID uses letters, digits, _ and -, e.g. \"{}\"",
                crate::ids::suggested(id, "location")
            ));
        }
        if let Some(other) = self
            .locations
            .iter()
            .find(|l| l.id.eq_ignore_ascii_case(id) && Some(l.id.as_str()) != except)
        {
            return Err(format!(
                "{} already has the ID \"{}\"",
                other.name, other.id
            ));
        }
        Ok(id.to_string())
    }

    /// Changes a location's ID; refused while a script uses the old one (a
    /// card's location, or a device "id/Name"), as it would then no longer
    /// find it.
    fn set_location_id(&mut self, id: &str, new_id: &str) -> Result<String, String> {
        let location = self.location_by_id(id)?.clone();
        let new_id = self.location_id_free(new_id.trim(), Some(id))?;
        if new_id == id {
            return Ok(format!("{} keeps the ID {id}", location.name));
        }
        let files = self.rule_set.files_naming_location(id);
        if !files.is_empty() {
            return Err(format!(
                "{id} is used in {}; change it to {new_id} there first",
                files.join(", ")
            ));
        }
        for l in &mut self.locations {
            if l.id == id {
                l.id = new_id.clone();
            }
        }
        for d in &mut self.devices {
            if d.location.as_deref() == Some(id) {
                d.location = Some(new_id.clone());
            }
        }
        self.emit(Event::Devices(self.devices.clone()));
        self.locations_changed(format!("{} has the ID {new_id} (was {id})", location.name))
    }

    /// Renames a location. Its devices refer to it by ID, so they stay in it.
    fn rename_location(&mut self, id: &str, new_name: &str) -> Result<String, String> {
        let old = self.location_by_id(id)?.name.clone();
        let new_name = self.location_name(new_name, Some(id))?;
        self.locations.iter_mut().find(|l| l.id == id).unwrap().name = new_name.clone();
        self.locations_changed(format!("Renamed {old} to {new_name}"))
    }

    fn remove_location(&mut self, id: &str) -> Result<String, String> {
        let old = self.location_by_id(id)?.name.clone();
        self.locations.retain(|l| l.id != id);
        let mut moved = 0;
        for device in &mut self.devices {
            if device.location.as_deref() == Some(id) {
                device.location = None;
                moved += 1;
            }
        }
        if moved > 0 {
            self.emit(Event::Devices(self.devices.clone()));
        }
        let message = match moved {
            0 => format!("Removed location {old}"),
            1 => format!("Removed location {old}; its device now has no location"),
            n => format!("Removed location {old}; its {n} devices now have no location"),
        };
        self.locations_changed(message)
    }

    /// Saves and tells the frontends that My devices changed.
    fn devices_changed(&mut self, message: String) -> Result<String, String> {
        self.emit(Event::Devices(self.devices.clone()));
        self.update_rules(false);
        Ok(self.save(message))
    }

    /// Saves and tells the frontends that the locations changed.
    fn locations_changed(&mut self, message: String) -> Result<String, String> {
        self.emit(Event::Locations(self.locations.clone()));
        self.update_rules(false);
        Ok(self.save(message))
    }

    /// Writes `devices.toml`; a failure is added to `message`.
    fn save(&self, message: String) -> String {
        let Some(path) = &self.store_path else {
            return message;
        };
        let saved = Saved {
            locations: self.locations.clone(),
            devices: self.devices.clone(),
            monitors: self.monitors.clone(),
        };
        match store::save(path, &saved) {
            Ok(()) => message,
            Err(e) => format!("{message}, but saving failed: {e:#}"),
        }
    }

    fn history_page(&self, q: &HistoryQuery) -> Result<HistoryPage, String> {
        let history = self.history.as_ref().ok_or("History is not enabled")?;
        let model = self
            .nodes
            .get(&q.device_id)
            .and_then(|n| n.recognition.model.clone());
        let result = (|| -> anyhow::Result<HistoryPage> {
            let mut page = HistoryPage::default();
            let mut keys = history.keys(&q.device_id)?;
            // Modeled values first, in the order of the model.
            let position = |key: &str| {
                model
                    .as_ref()
                    .and_then(|m| m.values.iter().position(|v| v.key == key))
                    .unwrap_or(usize::MAX)
            };
            keys.sort_by_key(|k| position(&k.key));
            page.key = q
                .key
                .clone()
                .filter(|key| keys.iter().any(|k| &k.key == key));
            page.keys = keys;
            page.rows = match &page.key {
                Some(key) => {
                    let now = history::now_ms();
                    let to = q.end_ms.map_or(now, |end| end.min(now));
                    let from = q.range_ms.map_or(i64::MIN, |len| to - len);
                    let rows = history.between(&q.device_id, key, from, to, MAX_GRAPH_SAMPLES)?;
                    page.truncated = rows.len() == MAX_GRAPH_SAMPLES;
                    // With all data (or cut data) the graph starts at the oldest change shown.
                    if from == i64::MIN || page.truncated {
                        page.from_ts = rows.last().map_or(to, |s| s.ts);
                    } else {
                        page.from_ts = from;
                        page.start = history.before(&q.device_id, key, from)?;
                    }
                    page.to_ts = to;
                    rows
                }
                None => history.recent_until(
                    &q.device_id,
                    q.end_ms.unwrap_or(i64::MAX),
                    HISTORY_ROWS,
                )?,
            };
            page.total = history.count(&q.device_id)?;
            page.error = history.error();
            Ok(page)
        })();
        result.map_err(|e| format!("{e:#}"))
    }
}

/// Sources for tests: 0 = "mqtt", 1 = "rest".
#[cfg(test)]
pub(crate) fn test_sources() -> Vec<SourceState> {
    let source = |name: &str, address: &str| SourceState {
        name: name.into(),
        kind: name.into(),
        address: address.into(),
        status: crate::protocol::ConnStatus::Connecting,
    };
    vec![source("mqtt", "h:1883"), source("rest", "http://x")]
}

/// An automations file as last read.
struct LoadedMapper {
    modified: Option<SystemTime>,
    /// Its newest version that compiled.
    good: Option<Arc<MapperFile>>,
    /// Why its newest version doesn't compile.
    error: Option<String>,
}

struct LoadedFile {
    modified: Option<SystemTime>,
    /// Its newest version that compiled.
    good: Option<Arc<FileRules>>,
    /// Why its newest version doesn't compile.
    error: Option<String>,
}

/// The variables saved in `path` (none if it is missing or broken).
/// A timer that ran out this much before it was noticed was missed (the
/// daemon was stopped), not just a tick late.
const LATE_MS: i64 = 30_000;

/// "14:43" (local time) for unix ms.
fn local_time(ms: i64) -> String {
    use chrono::TimeZone;
    chrono::Local
        .timestamp_millis_opt(ms)
        .single()
        .map_or_else(String::new, |t| t.format("%H:%M").to_string())
}

/// A rule's state as kept in `automation_state.toml`.
#[derive(serde::Serialize, serde::Deserialize)]
struct SavedRule {
    name: String,
    status: RuleStatus,
    changed: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    condition: Option<bool>,
    condition_since: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    until: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reset: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    next_notice: Option<i64>,
}

/// A trigger's state as kept in `automation_state.toml`.
#[derive(serde::Serialize, serde::Deserialize)]
struct SavedTrigger {
    name: String,
    count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fired: Option<i64>,
}

#[derive(serde::Serialize, serde::Deserialize, Default)]
struct SavedState {
    #[serde(default, rename = "rule")]
    rules: Vec<SavedRule>,
    #[serde(default, rename = "trigger")]
    triggers: Vec<SavedTrigger>,
}

/// What a rule or trigger did with its `count` commands: as `before`, unless
/// it now has a different number of them.
fn kept_sent(before: Option<&Vec<Option<Sent>>>, count: usize) -> Vec<Option<Sent>> {
    match before {
        Some(b) if b.len() == count => b.clone(),
        _ => vec![None; count],
    }
}

/// The text of `automation_state.toml` for these states.
fn state_text(rules: &[RuleState], triggers: &[TriggerState]) -> String {
    let state = SavedState {
        rules: rules
            .iter()
            .map(|r| SavedRule {
                name: r.name.clone(),
                status: r.status,
                changed: r.changed,
                condition: r.condition,
                condition_since: r.condition_since,
                until: r.until,
                reset: r.reset,
                next_notice: r.next_notice,
            })
            .collect(),
        triggers: triggers
            .iter()
            .map(|t| SavedTrigger {
                name: t.name.clone(),
                count: t.count,
                fired: t.fired,
            })
            .collect(),
    };
    format!(
        "# The rules' and triggers' states, written by the daemon so they\n\
         # continue after a restart (times are unix ms). Delete the file to\n\
         # start the rules from scratch.\n\n{}",
        toml::to_string(&state).unwrap_or_default()
    )
}

/// The states kept in `automation_state.toml`, if there is one.
fn load_state(path: &Path) -> Option<(Vec<RuleState>, Vec<TriggerState>)> {
    let text = std::fs::read_to_string(path).ok()?;
    let state: SavedState = match toml::from_str(&text) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("Can't read {}: {}", path.display(), e.message());
            return None;
        }
    };
    let rules = state
        .rules
        .into_iter()
        .map(|r| RuleState {
            name: r.name,
            status: r.status,
            // Not kept: the first pass works them out from the inputs.
            inputs: Vec::new(),
            changed: r.changed,
            condition: r.condition,
            condition_since: r.condition_since,
            until: r.until,
            reset: r.reset,
            next_notice: r.next_notice,
            error: None,
            notice: None,
            sent_on: Vec::new(),
            sent_off: Vec::new(),
        })
        .collect();
    let triggers = state
        .triggers
        .into_iter()
        .map(|t| TriggerState {
            name: t.name,
            inputs: Vec::new(),
            count: t.count,
            fired: t.fired,
            error: None,
            failed: None,
            notice: None,
            sent: Vec::new(),
        })
        .collect();
    Some((rules, triggers))
}

fn load_variables(path: &Path) -> BTreeMap<String, Value> {
    #[derive(serde::Deserialize)]
    struct File {
        #[serde(default)]
        variables: BTreeMap<String, Value>,
    }
    let Ok(text) = std::fs::read_to_string(path) else {
        return BTreeMap::new();
    };
    match toml::from_str::<File>(&text) {
        Ok(file) => file.variables,
        Err(e) => {
            eprintln!("Can't read {}: {}", path.display(), e.message());
            BTreeMap::new()
        }
    }
}

fn save_variables(path: &Path, variables: &[(String, Value)]) -> anyhow::Result<()> {
    let mut table = toml::Table::new();
    for (name, value) in variables {
        let value = match value {
            Value::Number(n) if n.fract() == 0.0 && n.abs() < 1e15 => {
                toml::Value::Integer(*n as i64)
            }
            Value::Number(n) => toml::Value::Float(*n),
            Value::Bool(b) => toml::Value::Boolean(*b),
            Value::Text(t) => toml::Value::String(t.clone()),
            Value::Null => continue,
        };
        table.insert(name.clone(), value);
    }
    let mut file = toml::Table::new();
    file.insert("variables".into(), toml::Value::Table(table));
    let text = format!(
        "# The automations' variables, written by the daemon (set them on the\n\
         # Automations screen, or here while the daemon is stopped).\n\n{}",
        toml::to_string(&file)?
    );
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Whether a value is recorded: see [`crate::catalog::Recognition::records`].
fn wants_history(node: &Node, key: &str) -> bool {
    node.recognition.records(key)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::node::Value;
    use crate::protocol::ConnStatus;

    pub(crate) fn hub() -> Hub {
        Hub::new(
            test_sources(),
            None,
            Saved::default(),
            Catalog::builtin(),
            None,
        )
    }

    #[test]
    fn any_source_can_report_devices() {
        use crate::node::Protocol;
        let mut h = hub();
        h.on_source(1, SourceEvent::Status(ConnStatus::Connected));
        let mut update = NodeUpdate::new("rest:pump".into(), "pump".into(), Protocol::Plain);
        update.origin = Some("http://pump.local/status".into());
        update.info = vec![("vendor".into(), "Acme".into())];
        update.online = Some(true);
        update.values = vec![("flow".into(), Value::Number(3.5))];
        h.on_source(1, SourceEvent::Received(vec![update]));

        let pump = &h.nodes["rest:pump"];
        assert_eq!(pump.source, "rest");
        assert_eq!(pump.online, Some(true));
        assert_eq!(pump.info["vendor"], "Acme");
        assert_eq!(pump.properties["flow"].topic, "http://pump.local/status");
        assert_eq!(h.sources()[1].status, ConnStatus::Connected);
        assert_eq!(h.sources()[0].status, ConnStatus::Connecting);
        let events = h.take_events();
        assert_eq!(
            events[0].1,
            Event::SourceStatus {
                source: 1,
                status: ConnStatus::Connected
            }
        );
        // A device list entry (no origin) doesn't count as seen.
        let before = h.nodes["rest:pump"].last_seen;
        std::thread::sleep(std::time::Duration::from_millis(5));
        let info = NodeUpdate::new("rest:pump".into(), "pump".into(), Protocol::Plain);
        h.on_source(1, SourceEvent::Received(vec![info]));
        assert_eq!(h.nodes["rest:pump"].last_seen, before);
    }

    fn memory_history() -> History {
        History::new(Box::new(crate::history::MemoryBackend::default()), None).unwrap()
    }

    #[test]
    fn messages_create_nodes_with_properties() {
        let mut h = hub();
        h.mqtt("tele/plug1/LWT", b"Online");
        h.mqtt("tele/plug1/SENSOR", br#"{"ENERGY":{"Power":12}}"#);
        h.mqtt("home/sensor1/temp", b"21.5");
        h.mqtt("zigbee2mqtt/lamp/availability", br#"{"state":"offline"}"#);
        h.mqtt("cmnd/plug1/POWER", b"ON");

        let plug = &h.nodes["tasmota:plug1"];
        assert_eq!(plug.online, Some(true));
        assert_eq!(plug.properties["ENERGY.Power"].value, Value::Number(12.0));
        assert_eq!(plug.properties["LWT"].value, Value::Text("Online".into()));
        assert!(!plug.properties.contains_key("POWER"));
        assert_eq!(
            h.nodes["plain:home/sensor1"].properties["temp"].value,
            Value::Number(21.5)
        );
        let lamp = &h.nodes["z2m:lamp"];
        assert_eq!(lamp.online, Some(false));
        assert!(!lamp.properties.contains_key("state"));
        assert_eq!(h.message_count(), 5);
    }

    #[test]
    fn events_describe_the_changes() {
        let mut h = hub();
        h.mqtt("tele/plug1/LWT", b"Online");
        h.mqtt("tele/plug1/SENSOR", br#"{"ENERGY":{"Power":12}}"#);
        h.mqtt("tele/plug1/SENSOR", br#"{"ENERGY":{"Power":13}}"#);
        h.on_tick();
        h.on_tick(); // no new messages: nothing to report
        let events = h.take_events();
        let seqs: Vec<u64> = events.iter().map(|(s, _)| *s).collect();
        assert_eq!(seqs, vec![1, 2, 3, 4]);
        // New node, new topic: full node. Same topic again: only the values.
        assert!(matches!(&events[0].1, Event::Node(n) if n.id == "tasmota:plug1"));
        assert!(matches!(&events[1].1, Event::Node(_)));
        match &events[2].1 {
            Event::Values { id, values, .. } => {
                assert_eq!(id, "tasmota:plug1");
                assert_eq!(values.len(), 1);
                assert_eq!(values[0].0, "ENERGY.Power");
                assert_eq!(values[0].1.value, Value::Number(13.0));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(events[3].1, Event::MessageCount(3));
        assert_eq!(h.snapshot().seq, 4);
        assert_eq!(h.nodes["tasmota:plug1"].source, "mqtt");
    }

    #[test]
    fn z2m_device_list_adds_info() {
        let mut h = hub();
        let list = r#"[
            {"type":"Coordinator","friendly_name":"Coordinator","ieee_address":"0x0"},
            {"type":"Router","friendly_name":"kitchen/lamp","ieee_address":"0x1",
             "definition":{"vendor":"IKEA","model":"LED1545G12","description":"bulb"}}
        ]"#;
        h.mqtt("zigbee2mqtt/bridge/devices", list.as_bytes());
        assert_eq!(h.nodes.len(), 1);
        let lamp = &h.nodes["z2m:kitchen/lamp"];
        assert_eq!(lamp.info["vendor"], "IKEA");
        assert_eq!(lamp.info["model"], "LED1545G12");
    }

    #[test]
    fn friendly_names_are_checked_and_saved() {
        let store =
            std::env::temp_dir().join(format!("smarthome-hub-test-{}.toml", std::process::id()));
        let mut h = hub();
        h.store_path = Some(store.clone());
        h.mqtt("home/a/x", b"1");
        h.mqtt("home/b/x", b"2");
        let add = |h: &mut Hub, id: &str, name: &str| {
            h.request(Request::AddDevice {
                id: id.into(),
                name: name.into(),
                location: None,
            })
        };
        assert_eq!(
            add(&mut h, "plain:home/a", " Hallway ").unwrap(),
            Reply::Done("Added Hallway".into())
        );
        assert!(add(&mut h, "plain:home/a", "x").is_err(), "already added");
        assert!(add(&mut h, "plain:nope", "x").is_err(), "unknown node");
        let rename = |h: &mut Hub, id: &str, name: &str| {
            h.request(Request::RenameDevice {
                id: id.into(),
                name: name.into(),
            })
        };
        assert!(add(&mut h, "plain:home/b", &"x".repeat(41)).is_err());
        // The discovered name means no friendly name.
        add(&mut h, "plain:home/b", "home/b").unwrap();
        assert_eq!(h.devices[1].friendly_name, None);
        // Several devices may share a friendly name.
        rename(&mut h, "plain:home/b", "Hallway").unwrap();
        assert_eq!(h.devices[1].display_name(), "Hallway");
        assert_eq!(h.devices[0].display_name(), "Hallway");
        assert_eq!(store::load(&store).unwrap().0.devices, h.devices);

        rename(&mut h, "plain:home/a", "hallway").unwrap();
        assert_eq!(h.devices[0].display_name(), "hallway");
        rename(&mut h, "plain:home/a", "").unwrap();
        assert_eq!(h.devices[0].friendly_name, None);

        h.request(Request::RemoveDevice {
            id: "plain:home/a".into(),
        })
        .unwrap();
        assert_eq!(store::load(&store).unwrap().0.devices.len(), 1);
        let events = h.take_events();
        assert!(matches!(&events.last().unwrap().1, Event::Devices(d) if d.len() == 1));
        let _ = std::fs::remove_file(store);
    }

    /// The ID of the location named `name`.
    fn loc(h: &Hub, name: &str) -> LocationId {
        h.location(name).unwrap().id.clone()
    }

    #[test]
    fn locations_can_be_defined_and_devices_put_in_them() {
        let store =
            std::env::temp_dir().join(format!("smarthome-hub-loc-{}.toml", std::process::id()));
        let mut h = hub();
        h.store_path = Some(store.clone());
        h.mqtt("home/a/x", b"1");
        h.mqtt("home/b/x", b"2");
        h.mqtt("home/c/x", b"3");
        let ok = |h: &mut Hub, r: Request| h.request(r).unwrap();
        let err = |h: &mut Hub, r: Request| h.request(r).unwrap_err();
        let add = |name: &str| Request::AddLocation {
            id: None,
            name: name.into(),
            device: None,
        };
        let set = |id: &str, l: Option<LocationId>| Request::SetLocation {
            id: id.into(),
            location: l,
        };
        for id in ["plain:home/a", "plain:home/b", "plain:home/c"] {
            ok(
                &mut h,
                Request::AddDevice {
                    id: id.into(),
                    name: String::new(),
                    location: None,
                },
            );
        }

        assert_eq!(
            ok(&mut h, add(" Kitchen ")),
            Reply::Done("Added location Kitchen".into())
        );
        ok(&mut h, add("Garage"));
        assert_eq!(
            h.locations()
                .iter()
                .map(|l| (l.id.as_str(), l.name.as_str()))
                .collect::<Vec<_>>(),
            [("kitchen", "Kitchen"), ("garage", "Garage")]
        );
        assert!(err(&mut h, add("kitchen")).contains("already"));
        assert!(err(&mut h, add("  ")).contains("needs a name"));

        // Devices refer to their location by ID.
        assert_eq!(
            ok(&mut h, set("plain:home/a", Some("kitchen".into()))),
            Reply::Done("home/a is in Kitchen".into())
        );
        ok(&mut h, set("plain:home/b", Some("kitchen".into())));
        assert_eq!(h.devices[0].location, Some("kitchen".into()));
        assert!(err(&mut h, set("plain:home/a", Some("nope".into()))).contains("no longer exists"));
        assert!(err(&mut h, set("plain:nope", None)).contains("not in My devices"));

        // A new location can be made for a device in one go.
        let r = ok(
            &mut h,
            Request::AddLocation {
                id: None,
                name: "Attic".into(),
                device: Some("plain:home/c".into()),
            },
        );
        assert_eq!(r, Reply::Done("home/c is in the new location Attic".into()));
        assert_eq!(h.devices[2].location, Some("attic".into()));
        let r = Request::AddLocation {
            id: None,
            name: "Shed".into(),
            device: Some("plain:nope".into()),
        };
        assert!(err(&mut h, r).contains("not in My devices"));
        assert!(h.location("Shed").is_none(), "not created");

        // Renaming changes only the location: its devices keep its ID. A
        // case change of the same name is fine.
        h.take_events();
        ok(
            &mut h,
            Request::RenameLocation {
                id: "kitchen".into(),
                new_name: "Kitchen & dining".into(),
            },
        );
        assert_eq!(h.devices[1].location, Some("kitchen".into()));
        assert_eq!(
            h.location_label(Some("kitchen")).unwrap(),
            "Kitchen & dining"
        );
        assert!(
            !h.take_events()
                .iter()
                .any(|(_, e)| matches!(e, Event::Devices(_))),
            "devices didn't change"
        );
        let r = Request::RenameLocation {
            id: "garage".into(),
            new_name: "kitchen & DINING".into(),
        };
        assert!(err(&mut h, r).contains("already"));
        ok(
            &mut h,
            Request::RenameLocation {
                id: "garage".into(),
                new_name: "garage".into(),
            },
        );
        let r = Request::RenameLocation {
            id: "nope".into(),
            new_name: "x".into(),
        };
        assert!(err(&mut h, r).contains("no longer exists"));

        let saved = store::load(&store).unwrap().0;
        assert_eq!(saved.locations, h.locations());
        assert_eq!(saved.devices[0].location, Some("kitchen".into()));

        // Removing a location leaves its devices without one.
        let reply = ok(
            &mut h,
            Request::RemoveLocation {
                id: "kitchen".into(),
            },
        );
        assert_eq!(
            reply,
            Reply::Done(
                "Removed location Kitchen & dining; its 2 devices now have no location".into()
            )
        );
        assert!(h.devices[..2].iter().all(|d| d.location.is_none()));
        assert_eq!(h.locations().len(), 2);
        let events = h.take_events();
        assert!(matches!(&events.last().unwrap().1, Event::Locations(l) if l.len() == 2));
        // IDs are made from names, and kept free.
        ok(&mut h, add("Kitchen"));
        assert_eq!(loc(&h, "kitchen"), "kitchen");
        ok(&mut h, add("Kitchen!"));
        assert_eq!(loc(&h, "kitchen!"), "kitchen_2");
        let garage = loc(&h, "garage");
        ok(&mut h, set("plain:home/a", Some(garage.clone())));
        ok(&mut h, set("plain:home/a", None));
        assert_eq!(h.devices[0].location, None);
        let _ = std::fs::remove_file(store);
    }

    #[test]
    fn my_devices_remember_their_source() {
        let mut h = hub();
        h.mqtt("home/a/x", b"1");
        h.request(Request::AddDevice {
            id: "plain:home/a".into(),
            name: String::new(),
            location: None,
        })
        .unwrap();
        assert_eq!(h.devices[0].source, "mqtt");
        assert_eq!(h.devices[0].protocol, crate::node::Protocol::Plain);
        // A device saved without one (older files) gets it when seen.
        h.devices[0].source.clear();
        h.take_events();
        h.mqtt("home/a/x", b"2");
        assert_eq!(h.devices[0].source, "mqtt");
        assert!(
            h.take_events()
                .iter()
                .any(|(_, e)| matches!(e, Event::Devices(_)))
        );
        // Unchanged: nothing is saved or sent.
        h.mqtt("home/a/x", b"3");
        assert!(
            !h.take_events()
                .iter()
                .any(|(_, e)| matches!(e, Event::Devices(_)))
        );
    }

    #[test]
    fn names_are_unique_within_a_location() {
        let mut h = hub();
        for t in ["home/a/x", "home/b/x", "home/c/x"] {
            h.mqtt(t, b"1");
        }
        let req = |h: &mut Hub, r: Request| h.request(r);
        for id in ["plain:home/a", "plain:home/b", "plain:home/c"] {
            req(
                &mut h,
                Request::AddDevice {
                    id: id.into(),
                    name: "Lamp".into(),
                    location: None,
                },
            )
            .unwrap();
        }
        for name in ["Kitchen", "Hall"] {
            req(
                &mut h,
                Request::AddLocation {
                    id: None,
                    name: name.into(),
                    device: None,
                },
            )
            .unwrap();
        }
        let (kitchen, hall) = (loc(&h, "Kitchen"), loc(&h, "Hall"));
        let set = |id: &str, l: LocationId| Request::SetLocation {
            id: id.into(),
            location: Some(l),
        };
        let rename = |id: &str, n: &str| Request::RenameDevice {
            id: id.into(),
            name: n.into(),
        };

        // Same name without a location, or in different locations: fine.
        req(&mut h, set("plain:home/a", kitchen.clone())).unwrap();
        req(&mut h, set("plain:home/b", hall.clone())).unwrap();
        // A second "Lamp" in the Kitchen is refused, whatever the case.
        let e = req(&mut h, set("plain:home/c", kitchen.clone())).unwrap_err();
        assert_eq!(e, "There already is a device named \"Lamp\" in Kitchen");
        assert_eq!(h.devices[2].location, None);
        req(&mut h, rename("plain:home/c", "Spot")).unwrap();
        req(&mut h, set("plain:home/c", kitchen.clone())).unwrap();
        // Renaming into a name used in its location is refused too.
        assert!(
            req(&mut h, rename("plain:home/c", "LAMP"))
                .unwrap_err()
                .contains("in Kitchen")
        );
        assert_eq!(h.devices[2].display_name(), "Spot");
        // ...but a device can keep (or recase) its own name.
        req(&mut h, rename("plain:home/a", "lamp")).unwrap();
        req(&mut h, set("plain:home/a", kitchen.clone())).unwrap();
        // Clearing the friendly name falls back to the discovered name, also checked.
        req(&mut h, rename("plain:home/c", "home/a")).unwrap();
        assert!(
            req(&mut h, rename("plain:home/a", ""))
                .unwrap_err()
                .contains("\"home/a\"")
        );
    }

    #[test]
    fn devices_can_be_added_into_a_location() {
        let mut h = hub();
        for t in ["home/a/x", "home/b/x", "home/c/x", "home/d/x"] {
            h.mqtt(t, b"1");
        }
        let add = |h: &mut Hub, id: &str, name: &str, location: &str| {
            h.request(Request::AddDevice {
                id: id.into(),
                name: name.into(),
                location: Some(location.into()),
            })
        };
        h.request(Request::AddLocation {
            id: None,
            name: "Kitchen".into(),
            device: None,
        })
        .unwrap();
        // An existing location, in any case.
        let r = add(&mut h, "plain:home/a", "Lamp", "kitchen").unwrap();
        assert_eq!(r, Reply::Done("Added Lamp in Kitchen".into()));
        assert_eq!(h.devices[0].location, Some(loc(&h, "Kitchen")));
        // A new location is created along with it.
        let r = add(&mut h, "plain:home/b", "Lamp", " Garage ").unwrap();
        assert_eq!(
            r,
            Reply::Done("Added Lamp in the new location Garage".into())
        );
        assert_eq!(h.locations().len(), 2);
        assert_eq!(h.devices[1].location, Some(loc(&h, "Garage")));
        // Refused: a name already used in that location. Nothing changes.
        assert!(
            add(&mut h, "plain:home/c", "LAMP", "Kitchen")
                .unwrap_err()
                .contains("in Kitchen")
        );
        // Refused: a bad new location; it isn't created.
        assert!(add(&mut h, "plain:home/c", "Spot", &"x".repeat(41)).is_err());
        assert_eq!((h.devices.len(), h.locations().len()), (2, 2));
        // An empty location means none.
        add(&mut h, "plain:home/d", "Lamp", "  ").unwrap();
        assert_eq!(h.devices[2].location, None);
        let events = h.take_events();
        assert_eq!(
            events
                .iter()
                .filter(|(_, e)| matches!(e, Event::Locations(_)))
                .count(),
            2
        );
    }

    #[test]
    fn generic_monitors_notify_while_their_condition_holds() {
        use crate::monitor::{Condition, MonitorKind};
        let mut h = hub();
        h.mqtt("home/f/temp", b"20");
        h.mqtt("home/d/open", b"false");
        for (id, name) in [("plain:home/f", "Freezer"), ("plain:home/d", "Door")] {
            h.request(Request::AddDevice {
                id: id.into(),
                name: name.into(),
                location: None,
            })
            .unwrap();
        }
        let generic = |id: &str, key: &str, when, threshold| Monitor {
            kind: MonitorKind::Generic,
            when,
            threshold: Some(threshold),
            ..Monitor::battery(id, key, "", None)
        };
        let warm = Monitor {
            level: Level::Error,
            margin: Some(2.0),
            ..generic(
                "plain:home/f",
                "temp",
                Condition::Above,
                Value::Number(25.0),
            )
        };
        h.request(Request::SetMonitor {
            monitor: warm,
            replace: None,
        })
        .unwrap();
        let open = Monitor {
            level: Level::Info,
            text: Some("The door is {value}".into()),
            ..generic("plain:home/d", "open", Condition::Is, Value::Bool(true))
        };
        h.request(Request::SetMonitor {
            monitor: open,
            replace: None,
        })
        .unwrap();
        let open_ones = |h: &Hub| -> Vec<(Level, String)> {
            h.notifications()
                .iter()
                .filter(|n| n.ended.is_none())
                .map(|n| (n.level, n.text.clone()))
                .collect()
        };
        assert!(open_ones(&h).is_empty());
        // Above 25: an error, until it is back at 23 or less.
        h.mqtt("home/f/temp", b"26.5");
        assert_eq!(
            open_ones(&h),
            [(Level::Error, "Freezer: temp is 26.5, above 25".to_string())]
        );
        assert_eq!(h.notifications()[0].source, "Monitor");
        assert!(h.monitor_states()[0].triggered);
        h.mqtt("home/f/temp", b"24");
        assert_eq!(open_ones(&h).len(), 1, "within the margin");
        h.mqtt("home/f/temp", b"23");
        assert!(open_ones(&h).is_empty());
        assert!(!h.monitor_states()[0].triggered);
        // Is: the door open, with its own text.
        h.mqtt("home/d/open", b"true");
        assert_eq!(
            open_ones(&h),
            [(Level::Info, "The door is true".to_string())]
        );
        h.mqtt("home/d/open", b"false");
        assert!(open_ones(&h).is_empty());
        // Numbers can't be compared with text.
        let err = h
            .request(Request::SetMonitor {
                monitor: generic(
                    "plain:home/f",
                    "temp",
                    Condition::Below,
                    Value::Text("x".into()),
                ),
                replace: Some(("plain:home/f".into(), "temp".into())),
            })
            .unwrap_err();
        assert!(err.contains("needs a number"), "{err}");
    }

    #[test]
    fn silent_devices_are_notified() {
        use crate::monitor::{MonitorKind, Period};
        let mut h = hub();
        h.mqtt("home/f/temp", b"20");
        h.request(Request::AddDevice {
            id: "plain:home/f".into(),
            name: "Freezer".into(),
            location: None,
        })
        .unwrap();
        // Silence only: no value, no threshold.
        let m = Monitor {
            kind: MonitorKind::Generic,
            silent_after: Some(Period { minutes: 60 }),
            silent_level: Level::Error,
            ..Monitor::battery("plain:home/f", "", "", None)
        };
        let r = h
            .request(Request::SetMonitor {
                monitor: m,
                replace: None,
            })
            .unwrap();
        assert_eq!(r, Reply::Done("Monitoring Freezer (any)".into()));
        let open = |h: &Hub| -> Vec<(Level, String)> {
            h.notifications()
                .iter()
                .filter(|n| n.ended.is_none())
                .map(|n| (n.level, n.text.clone()))
                .collect()
        };
        h.advance(30 * 60_000);
        // Any value counts, not just one.
        h.mqtt("home/f/door", b"closed");
        h.advance(59 * 60_000);
        assert!(open(&h).is_empty());
        // Availability, and retained messages, don't.
        h.mqtt("home/f/availability", b"online");
        let mut retained = NodeUpdate::new(
            "plain:home/f".into(),
            "home/f".into(),
            crate::node::Protocol::Plain,
        );
        retained.origin = Some("home/f/temp".into());
        retained.values.push(("temp".into(), Value::Number(20.0)));
        retained.retained = true;
        h.on_source(0, SourceEvent::Received(vec![retained]));
        h.advance(60_000);
        let got = open(&h);
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].0, Level::Error);
        assert!(
            got[0]
                .1
                .starts_with("Freezer: nothing reported for 1h (last "),
            "{got:?}"
        );
        assert!(h.monitor_states()[0].silent);
        // Ticks don't raise it again; a report ends it.
        h.advance(10 * 60_000);
        assert_eq!(h.notifications().len(), 1);
        h.mqtt("home/f/temp", b"20");
        assert!(open(&h).is_empty());
        assert!(!h.monitor_states()[0].silent);

        // After a start without a report: counted from the start.
        h.started_at = h.rule_clock();
        if let Some(n) = h.nodes.get_mut("plain:home/f") {
            n.last_report = None;
        }
        h.advance(59 * 60_000);
        assert!(open(&h).is_empty());
        h.advance(60_000);
        let got = open(&h);
        assert!(
            got[0]
                .1
                .contains("nothing reported for 1h, since the daemon started"),
            "{got:?}"
        );
        // Removing the monitor ends it.
        h.request(Request::RemoveMonitor {
            device_id: "plain:home/f".into(),
            key: "".into(),
        })
        .unwrap();
        h.advance(1_000);
        assert!(open(&h).is_empty());
    }

    #[test]
    fn battery_monitors_are_checked_and_follow_their_device() {
        let mut h = hub();
        h.set_profiles(ProfileSet::compile(battery::STARTER_PROFILES).unwrap());
        h.mqtt("home/a/battery", b"80");
        h.mqtt("home/b/voltage", b"2900");
        let monitor = |id: &str, key: &str, profile: &str| Monitor::battery(id, key, profile, None);
        let set = |h: &mut Hub, m: Monitor, replace: Option<(&str, &str)>| {
            h.request(Request::SetMonitor {
                monitor: m,
                replace: replace.map(|(a, b)| (a.into(), b.into())),
            })
        };
        // Only devices of My devices.
        let err = set(&mut h, monitor("plain:home/a", "battery", "Percent"), None).unwrap_err();
        assert!(err.contains("My devices"), "{err}");
        for (id, name) in [("plain:home/a", "Remote"), ("plain:home/b", "Sensor")] {
            h.request(Request::AddDevice {
                id: id.into(),
                name: name.into(),
                location: None,
            })
            .unwrap();
        }
        // The profile's name is stored as the file spells it.
        let r = set(&mut h, monitor("plain:home/a", "battery", "percent"), None).unwrap();
        assert_eq!(r, Reply::Done("Monitoring Remote battery".into()));
        assert_eq!(h.monitors()[0].profile, "Percent");
        // An unknown profile, or the same value twice, is refused.
        let err = set(&mut h, monitor("plain:home/b", "voltage", "AAAA"), None).unwrap_err();
        assert_eq!(err, "There is no battery profile named \"AAAA\"");
        assert!(set(&mut h, monitor("plain:home/a", "battery", "Percent"), None).is_err());
        set(
            &mut h,
            monitor("plain:home/b", "voltage", "CR2032 (mV)"),
            None,
        )
        .unwrap();
        // Changing one replaces it.
        set(
            &mut h,
            monitor("plain:home/b", "voltage", "CR2450 (mV)"),
            Some(("plain:home/b", "voltage")),
        )
        .unwrap();
        assert_eq!(h.monitors().len(), 2);
        assert_eq!(h.monitors()[1].profile, "CR2450 (mV)");
        // Removing a device removes its monitors; removing a monitor works.
        h.request(Request::RemoveDevice {
            id: "plain:home/a".into(),
        })
        .unwrap();
        assert_eq!(h.monitors().len(), 1);
        let r = h
            .request(Request::RemoveMonitor {
                device_id: "plain:home/b".into(),
                key: "voltage".into(),
            })
            .unwrap();
        assert_eq!(r, Reply::Done("Stopped monitoring Sensor voltage".into()));
        assert!(h.monitors().is_empty());
        assert!(
            h.take_events()
                .iter()
                .any(|(_, e)| matches!(e, Event::Monitors(_)))
        );
    }

    #[test]
    fn the_profiles_file_is_created_and_followed() {
        let dir = std::env::temp_dir().join(format!("smarthome-profiles-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("battery_profiles.rhai");
        let _ = std::fs::remove_file(&path);
        let mut h = hub();
        h.watch_profiles(&path);
        // A missing file is created with the starter profiles.
        let starter = ProfileSet::compile(battery::STARTER_PROFILES).unwrap();
        assert_eq!(h.battery_profiles().profiles, starter.profiles());
        assert!(path.exists());
        let changed = |h: &mut Hub, text: &str, secs: u64| {
            std::fs::write(&path, text).unwrap();
            let file = std::fs::File::options().write(true).open(&path).unwrap();
            file.set_modified(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(secs))
                .unwrap();
            h.take_events();
            h.on_tick();
            h.take_events()
                .into_iter()
                .any(|(_, e)| matches!(e, Event::BatteryProfiles(_)))
        };
        // Changes are picked up on the next tick.
        let coin = r#"profile("Coin", #{ empty: 2, full: 3 });"#;
        assert!(changed(&mut h, coin, 1000));
        assert_eq!(h.battery_profiles().profiles[0].name, "Coin");
        assert!(!changed(&mut h, "", 1000), "unchanged modification time");
        // A broken file keeps the last good profiles and says why.
        let broken = r#"profile("Coin", #{ empty: 3, full: 2 });"#;
        assert!(changed(&mut h, broken, 2000));
        let profiles = h.battery_profiles();
        assert_eq!(profiles.profiles[0].name, "Coin");
        assert!(
            profiles.error.as_deref().unwrap().contains("below full"),
            "{profiles:?}"
        );
        assert!(changed(&mut h, "", 3000));
        assert_eq!(
            h.battery_profiles(),
            &BatteryProfiles {
                profiles: vec![],
                file: Some(path.display().to_string()),
                error: None,
            }
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn battery_levels_are_worked_out_by_the_profiles() {
        let mut h = hub();
        h.set_profiles(
            ProfileSet::compile(
                r#"
                profile("Curve", #{ percent: |mv| curve(mv, [[2500, 0], [2900, 60], [3000, 100]]) });
                profile("Broken", #{ percent: |mv| mv.nothing() });
                "#,
            )
            .unwrap(),
        );
        h.mqtt("home/b/voltage", b"2700");
        h.request(Request::AddDevice {
            id: "plain:home/b".into(),
            name: "Sensor".into(),
            location: None,
        })
        .unwrap();
        let monitor = |profile: &str| Monitor::battery("plain:home/b", "voltage", profile, None);
        h.request(Request::SetMonitor {
            monitor: monitor("Curve"),
            replace: None,
        })
        .unwrap();
        let level = |h: &Hub| h.monitor_states()[0].clone();
        assert_eq!(level(&h).value, Some(2700.0));
        assert_eq!(level(&h).percent, Some(30.0));
        // A new value gives a new level, sent to the frontends.
        h.take_events();
        h.mqtt("home/b/voltage", b"2950");
        assert_eq!(level(&h).percent, Some(80.0));
        assert!(
            h.take_events()
                .iter()
                .any(|(_, e)| matches!(e, Event::MonitorStates(l) if l[0].percent == Some(80.0)))
        );
        assert_eq!(h.snapshot().monitor_states, h.monitor_states());
        // A script that fails says why.
        h.request(Request::SetMonitor {
            monitor: monitor("Broken"),
            replace: Some(("plain:home/b".into(), "voltage".into())),
        })
        .unwrap();
        assert_eq!(level(&h).percent, None);
        assert!(level(&h).error.unwrap().contains("Broken"));
        h.request(Request::RemoveDevice {
            id: "plain:home/b".into(),
        })
        .unwrap();
        assert!(h.monitor_states().is_empty());
    }

    #[test]
    fn low_batteries_notify_until_replaced() {
        let mut h = hub();
        h.set_profiles(ProfileSet::compile(battery::STARTER_PROFILES).unwrap());
        h.mqtt("home/b/battery", b"50");
        h.request(Request::AddLocation {
            id: None,
            name: "Hall".into(),
            device: None,
        })
        .unwrap();
        h.request(Request::AddDevice {
            id: "plain:home/b".into(),
            name: "Sensor".into(),
            location: Some("Hall".into()),
        })
        .unwrap();
        let set = |h: &mut Hub, notify_below: Option<f64>| {
            let replace = (!h.monitors().is_empty())
                .then(|| ("plain:home/b".to_string(), "battery".to_string()));
            h.request(Request::SetMonitor {
                monitor: Monitor::battery("plain:home/b", "battery", "Percent", notify_below),
                replace,
            })
            .unwrap();
        };
        let texts =
            |h: &Hub| -> Vec<String> { h.notifications().iter().map(|n| n.text.clone()).collect() };
        set(&mut h, Some(20.0));
        assert!(open(&h).is_empty(), "50 % is fine");
        // Falling below the level notifies once.
        h.mqtt("home/b/battery", b"15");
        assert_eq!(
            texts(&h),
            ["Battery low: Sensor in Hall is at 15 % (battery, notify below 20 %)"]
        );
        assert_eq!(h.notifications()[0].source, "Battery monitor");
        assert!(
            h.take_events()
                .iter()
                .any(|(_, e)| matches!(e, Event::Notifications(n) if n.len() == 1))
        );
        h.mqtt("home/b/battery", b"10");
        h.mqtt("home/b/battery", b"21");
        assert_eq!(open(&h).len(), 1, "not again, nor gone just above");
        // Replaced: the notification ends (and stays, as a log); a new
        // drop notifies again.
        h.mqtt("home/b/battery", b"100");
        assert!(open(&h).is_empty());
        assert_eq!(h.notifications().len(), 1);
        assert!(h.notifications()[0].ended.is_some());
        h.mqtt("home/b/battery", b"12");
        assert_eq!(open(&h).len(), 1);
        assert_eq!(h.snapshot().notifications, h.notifications());
        // Dismissed, it stays away while the battery stays low.
        let id = open(&h)[0].id;
        let r = h
            .request(Request::DismissNotification { ids: vec![id] })
            .unwrap();
        assert_eq!(r, Reply::Done("Dismissed the notification".into()));
        h.mqtt("home/b/battery", b"8");
        assert!(open(&h).is_empty());
        assert!(
            h.request(Request::DismissNotification { ids: vec![id] })
                .is_err()
        );
        // Turning notifying off, or removing the monitor, ends it.
        h.mqtt("home/b/battery", b"100");
        h.mqtt("home/b/battery", b"5");
        assert_eq!(open(&h).len(), 1);
        set(&mut h, None);
        assert!(open(&h).is_empty());
        set(&mut h, Some(20.0));
        assert_eq!(open(&h).len(), 1, "low when turned on");
        h.request(Request::RemoveMonitor {
            device_id: "plain:home/b".into(),
            key: "battery".into(),
        })
        .unwrap();
        assert!(open(&h).is_empty());
        // The ended ones stay until dismissed.
        assert!(!h.notifications().is_empty());
        let r = {
            let ids = h.notifications().iter().map(|n| n.id).collect();
            h.request(Request::DismissNotification { ids })
        };
        assert!(matches!(r, Ok(Reply::Done(_))), "{r:?}");
        let r = {
            let ids = h.notifications().iter().map(|n| n.id).collect();
            h.request(Request::DismissNotification { ids })
        };
        assert_eq!(r, Err("There are no notifications".into()));
    }

    #[test]
    fn value_changes_of_my_devices_are_recorded() {
        let mut h = hub();
        h.history = Some(memory_history());
        h.mqtt("tele/plug1/LWT", b"Online");
        h.mqtt("home/other/temp", b"20");
        // Adding plug1 records its current values as the start of its history.
        h.request(Request::AddDevice {
            id: "tasmota:plug1".into(),
            name: String::new(),
            location: None,
        })
        .unwrap();
        h.mqtt("stat/plug1/POWER", b"ON");
        h.mqtt("stat/plug1/POWER", b"ON"); // no change
        h.mqtt("stat/plug1/POWER", b"OFF");
        h.mqtt("tele/plug1/LWT", b"Offline");
        h.mqtt("home/other/temp", b"21");
        h.history().unwrap().flush();

        let query = |key: Option<&str>, range_ms| HistoryQuery {
            device_id: "tasmota:plug1".into(),
            key: key.map(str::to_string),
            range_ms,
            end_ms: None,
        };
        let page = h.history_page(&query(None, None)).unwrap();
        let got: Vec<(String, String)> = page
            .rows
            .iter()
            .map(|s| (s.key.clone(), s.value.to_string()))
            .collect();
        assert_eq!(
            got,
            vec![
                ("LWT".into(), "Offline".into()),
                ("POWER".into(), "OFF".into()),
                ("POWER".into(), "ON".into()),
                ("LWT".into(), "Online".into()),
            ]
        );
        assert_eq!(page.total, 4);
        assert_eq!(page.key, None);
        let keys: Vec<_> = page
            .keys
            .iter()
            .map(|k| (k.key.as_str(), k.count))
            .collect();
        assert_eq!(keys, vec![("LWT", 2), ("POWER", 2)]);
        assert_eq!(h.history().unwrap().count("plain:home/other").unwrap(), 0);

        // One value over a range.
        let page = h
            .history_page(&query(Some("POWER"), Some(3_600_000)))
            .unwrap();
        assert_eq!(page.key.as_deref(), Some("POWER"));
        let values: Vec<_> = page.rows.iter().map(|s| s.value.to_string()).collect();
        assert_eq!(values, vec!["OFF", "ON"]);
        assert_eq!(page.to_ts - page.from_ts, 3_600_000);
        // A value without history falls back to all values.
        assert_eq!(
            h.history_page(&query(Some("nope"), None)).unwrap().key,
            None
        );
    }

    #[test]
    fn history_windows_can_end_in_the_past() {
        let mut h = automated();
        h.history = Some(memory_history());
        let hour = 3_600_000;
        let now = history::now_ms();
        let hist = h.history.as_mut().unwrap();
        // One change an hour, 10 hours back: value = hours ago.
        for ago in (0..10i64).rev() {
            hist.record(
                "plain:home/freezer",
                "temperature",
                &Value::Number(ago as f64),
                now - ago * hour,
            );
        }
        hist.flush();
        let query = |key: Option<&str>, range_ms: Option<i64>, end_ms: Option<i64>| HistoryQuery {
            device_id: "plain:home/freezer".into(),
            key: key.map(str::to_string),
            range_ms,
            end_ms,
        };
        let values = |page: &HistoryPage| -> Vec<String> {
            page.rows.iter().map(|s| s.value.to_string()).collect()
        };

        // Two hours, ending five hours ago (a bit after the change at 5).
        let end = now - 5 * hour + 1000;
        let page = h
            .history_page(&query(Some("temperature"), Some(2 * hour), Some(end)))
            .unwrap();
        assert_eq!((page.from_ts, page.to_ts), (end - 2 * hour, end));
        assert_eq!(values(&page), vec!["5", "6"]);
        assert_eq!(
            page.start.map(|s| s.value.to_string()).as_deref(),
            Some("7")
        );

        // Everything up to then.
        let page = h
            .history_page(&query(Some("temperature"), None, Some(end)))
            .unwrap();
        assert_eq!(values(&page), vec!["5", "6", "7", "8", "9"]);
        assert_eq!(page.to_ts, end);

        // All values: the newest changes up to then.
        let page = h.history_page(&query(None, None, Some(end))).unwrap();
        assert_eq!(values(&page)[..2], ["5", "6"]);

        // An end in the future is now.
        let page = h
            .history_page(&query(
                Some("temperature"),
                Some(hour),
                Some(now + 10 * hour),
            ))
            .unwrap();
        assert!(page.to_ts <= history::now_ms() && page.to_ts >= now);

        // Old clients don't send it.
        let q: HistoryQuery =
            serde_json::from_str(r#"{"device_id":"d","key":null,"range_ms":null}"#).unwrap();
        assert_eq!(q.end_ms, None);
    }

    #[test]
    fn values_with_history_false_are_not_recorded() {
        let mut h = hub();
        h.history = Some(memory_history());
        h.mqtt(
            "zigbee2mqtt/bridge/devices",
            br#"[{"type":"EndDevice","friendly_name":"pir","definition":{"vendor":"Aqara","model":"RTCGQ11LM"}}]"#,
        );
        h.mqtt(
            "zigbee2mqtt/pir",
            br#"{"occupancy":false,"linkquality":100}"#,
        );
        h.request(Request::AddDevice {
            id: "z2m:pir".into(),
            name: String::new(),
            location: None,
        })
        .unwrap();
        h.mqtt("zigbee2mqtt/pir", br#"{"occupancy":true,"linkquality":90}"#);
        let history = h.history.take().unwrap();
        history.flush();
        let keys: Vec<String> = history
            .recent("z2m:pir", 10)
            .unwrap()
            .into_iter()
            .map(|s| s.key)
            .collect();
        assert_eq!(keys, vec!["occupancy", "occupancy"]);
    }

    #[test]
    fn the_snapshot_survives_json() {
        let mut h = hub();
        h.mqtt(
            "zigbee2mqtt/bridge/devices",
            br#"[{"type":"EndDevice","friendly_name":"pir","definition":{"vendor":"Aqara","model":"RTCGQ11LM"}}]"#,
        );
        h.mqtt(
            "zigbee2mqtt/pir",
            br#"{"occupancy":true,"illuminance":12.5,"x":null,"s":"a"}"#,
        );
        let snap = h.snapshot();
        let json = serde_json::to_string(&snap).unwrap();
        let back: Snapshot = serde_json::from_str(&json).unwrap();
        assert_eq!(back, snap);
        assert!(back.nodes[0].recognition.model.is_some());
    }

    #[test]
    fn missing_values_are_added_to_the_model() {
        let dir = std::env::temp_dir().join(format!("smarthome-model-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("catalog.toml");
        std::fs::write(&path, "# my own entries\n").unwrap();
        let mut h = hub();
        h.use_catalog_file(path.clone());
        h.mqtt(
            "zigbee2mqtt/bridge/devices",
            br#"[{"type":"EndDevice","friendly_name":"pir","definition":{"vendor":"Aqara","model":"RTCGQ11LM"}}]"#,
        );
        h.mqtt(
            "zigbee2mqtt/pir",
            br#"{"occupancy":true,"illuminance":12.5,"led":"OFF","mode":"fast","level":3,"x":null}"#,
        );
        let before = h.nodes["z2m:pir"].recognition.values().len();
        assert!(
            h.nodes["z2m:pir"]
                .recognition
                .model
                .as_ref()
                .unwrap()
                .value("led")
                .is_none()
        );
        h.take_events();
        let reply = h.add_to_model("z2m:pir").unwrap();
        assert!(
            reply.contains("Added 3 values to the model of Aqara RTCGQ11LM"),
            "{reply}"
        );
        assert!(reply.contains("led, level, mode"), "{reply}");
        // Written after what was there, and read back as the device's model.
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("# my own entries\n"), "{text}");
        // Not recorded before, so not after: history = false.
        assert!(text.contains(r#"{ key = "led", type = "bool", true_value = "ON", false_value = "OFF", history = false },  # guessed"#), "{text}");
        assert!(
            text.contains(r#"{ key = "level", type = "number", history = false },  # guessed"#),
            "{text}"
        );
        assert!(
            text.contains(r#"{ key = "mode", type = "text", history = false },  # guessed"#),
            "{text}"
        );
        let model = h.nodes["z2m:pir"].recognition.model.clone().unwrap();
        assert_eq!(model.values.len(), before + 3);
        assert_eq!(
            model.value("level").unwrap().ty,
            crate::model::ValueType::Number
        );
        // The built-in values are kept as they were.
        assert_eq!(
            model.value("illuminance").map(|v| v.ty),
            Some(crate::model::ValueType::Number)
        );
        assert!(
            h.take_events()
                .iter()
                .any(|(_, e)| matches!(e, Event::Node(n) if n.id == "z2m:pir"))
        );
        // A file that loads the same way after a restart.
        assert!(Catalog::load(&path).is_ok());
        // Nothing left to add now.
        assert!(
            h.add_to_model("z2m:pir")
                .unwrap_err()
                .contains("in its model already")
        );

        // A device without a model records everything; a new entry for it
        // keeps doing so.
        h.mqtt("shellies/shellyrgbw2-ABC123/color/0", b"on");
        assert!(
            h.nodes["shelly:shellyrgbw2-ABC123"]
                .recognition
                .model
                .is_none()
        );
        h.add_to_model("shelly:shellyrgbw2-ABC123").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains(r#"{ key = "color/0", type = "bool", true_value = "ON", false_value = "OFF" },  # guessed"#),
            "{text}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_modeled_values_are_recorded() {
        let mut h = hub();
        h.history = Some(memory_history());
        h.mqtt(
            "zigbee2mqtt/bridge/devices",
            br#"[{"type":"EndDevice","friendly_name":"pir","definition":{"vendor":"Aqara","model":"RTCGQ11LM"}}]"#,
        );
        h.request(Request::AddDevice {
            id: "z2m:pir".into(),
            name: "pir".into(),
            location: None,
        })
        .unwrap();
        // occupancy is modeled; linkquality is modeled with history = false;
        // mystery isn't in the model; availability is always recorded.
        h.mqtt(
            "zigbee2mqtt/pir",
            br#"{"occupancy":true,"linkquality":80,"mystery":1}"#,
        );
        h.mqtt("zigbee2mqtt/pir/availability", br#"{"state":"online"}"#);
        // A device without a model: everything.
        h.mqtt("home/thing/x", b"1");
        h.request(Request::AddDevice {
            id: "plain:home/thing".into(),
            name: "thing".into(),
            location: None,
        })
        .unwrap();
        h.mqtt("home/thing/x", b"2");
        h.history().unwrap().flush();
        let keys = |h: &Hub, id: &str| -> Vec<String> {
            let history = h.history().unwrap();
            history
                .keys(id)
                .unwrap()
                .into_iter()
                .map(|k| k.key)
                .collect()
        };
        assert_eq!(keys(&h, "z2m:pir"), ["availability", "occupancy"]);
        assert_eq!(keys(&h, "plain:home/thing"), ["x"]);
        let r = &h.nodes["z2m:pir"].recognition;
        assert_eq!(
            r.not_recorded("mystery").as_deref(),
            Some("mystery isn't in the model of Aqara RTCGQ11LM, so it isn't recorded")
        );
        assert_eq!(
            r.not_recorded("linkquality").as_deref(),
            Some("linkquality isn't recorded (history = false in the catalog)")
        );
    }

    const FREEZER: &str = r#"
        rule("Freezer warm", #{
            inputs: #{ temp: value("Kitchen/Freezer", "temperature") },
            when: |i| i.temp > -12,
            notify: |i| `Freezer is at ${i.temp} °C`,
        });
        rule("Alarm", #{
            inputs: #{ warm: rule_state("Freezer warm"), door: value("Door", "contact") },
            when: |i| i.warm && !i.door,
        });
    "#;

    /// A hub with a freezer in the kitchen and a door, and the rules above.
    /// The notifications that haven't ended (ended ones stay as a log).
    fn open(h: &Hub) -> Vec<&Notification> {
        h.notifications()
            .iter()
            .filter(|n| n.ended.is_none())
            .collect()
    }

    fn automated() -> Hub {
        let mut h = hub();
        h.mqtt("home/freezer/temperature", b"-18");
        h.mqtt("home/door/battery", b"90");
        h.request(Request::AddDevice {
            id: "plain:home/freezer".into(),
            name: "Freezer".into(),
            location: Some("Kitchen".into()),
        })
        .unwrap();
        h.request(Request::AddDevice {
            id: "plain:home/door".into(),
            name: "Door".into(),
            location: None,
        })
        .unwrap();
        h.use_rules(RuleSet::compile(FREEZER).unwrap());
        h
    }

    /// A rule's status, by its key or (in tests) its name.
    fn status(h: &Hub, name: &str) -> RuleStatus {
        h.rule_states()
            .iter()
            .find(|s| s.name == name || s.name.ends_with(&format!("/{name}")))
            .unwrap()
            .status
    }

    #[test]
    fn rules_follow_their_inputs() {
        let mut h = automated();
        assert_eq!(status(&h, "Freezer warm"), RuleStatus::Off);
        assert_eq!(h.rule_states()[0].inputs, [Some(Value::Number(-18.0))]);
        // The door hasn't reported yet.
        assert_eq!(status(&h, "Alarm"), RuleStatus::Waiting);
        h.mqtt("home/door/contact", b"true");
        assert_eq!(status(&h, "Alarm"), RuleStatus::Off);
        // The freezer warming turns on both rules, the second following the first.
        h.take_events();
        h.mqtt("home/freezer/temperature", b"-5");
        assert_eq!(status(&h, "Freezer warm"), RuleStatus::On);
        h.mqtt("home/door/contact", b"false");
        assert_eq!(status(&h, "Alarm"), RuleStatus::On);
        assert!(
            h.take_events()
                .iter()
                .any(|(_, e)| matches!(e, Event::RuleStates(_)))
        );
        // Unrelated messages don't send states again.
        h.mqtt("home/other/x", b"1");
        assert!(
            !h.take_events()
                .iter()
                .any(|(_, e)| matches!(e, Event::RuleStates(_)))
        );
    }

    #[test]
    fn rules_notify_until_off() {
        let mut h = automated();
        let texts =
            |h: &Hub| -> Vec<String> { h.notifications().iter().map(|n| n.text.clone()).collect() };
        assert!(open(&h).is_empty());
        h.mqtt("home/freezer/temperature", b"-8.5");
        assert_eq!(texts(&h), ["Freezer is at -8.5 °C"]);
        assert_eq!(h.notifications()[0].source, "Automation · Kitchen/Freezer");
        assert_eq!(
            h.rule_states()[0].notice.as_deref(),
            Some("Freezer is at -8.5 °C")
        );
        // Still on: no second notification.
        h.mqtt("home/freezer/temperature", b"-7");
        assert_eq!(open(&h).len(), 1);
        // Dismissed, it stays away while the rule is on...
        let id = h.notifications()[0].id;
        h.request(Request::DismissNotification { ids: vec![id] })
            .unwrap();
        h.mqtt("home/freezer/temperature", b"-6");
        assert!(open(&h).is_empty());
        // ...and comes back after the rule was off.
        h.mqtt("home/freezer/temperature", b"-20");
        h.mqtt("home/freezer/temperature", b"-3");
        assert_eq!(texts(&h), ["Freezer is at -3.0 °C"]);
        // Off withdraws it.
        h.mqtt("home/freezer/temperature", b"-20");
        assert!(open(&h).is_empty());
        // So does removing the rule.
        h.mqtt("home/freezer/temperature", b"-3");
        assert_eq!(open(&h).len(), 1);
        h.use_rules(RuleSet::none());
        assert!(open(&h).is_empty());
        assert!(h.rule_states().is_empty());
    }

    #[test]
    fn rules_name_devices_by_location() {
        let mut h = automated();
        // Renaming the device breaks the rule until it is fixed.
        h.request(Request::RenameDevice {
            id: "plain:home/freezer".into(),
            name: "Chest".into(),
        })
        .unwrap();
        assert_eq!(status(&h, "Freezer warm"), RuleStatus::Error);
        let error = h.rule_states()[0].error.clone().unwrap();
        assert!(error.contains("Kitchen/Freezer"), "{error}");
        // Renaming the location back and forth is followed too.
        h.request(Request::RenameDevice {
            id: "plain:home/freezer".into(),
            name: "Freezer".into(),
        })
        .unwrap();
        assert_eq!(status(&h, "Freezer warm"), RuleStatus::Off);
        // A name only, or the ID, also works; two devices with one name don't.
        let rules = |device: &str| {
            format!(
                r#"rule("R", #{{ inputs: #{{ t: value("{device}", "temperature") }}, when: |i| true }});"#
            )
        };
        for device in [
            "Freezer",
            "freezer",
            "plain:home/freezer",
            "kitchen/FREEZER",
        ] {
            h.use_rules(RuleSet::compile(&rules(device)).unwrap());
            assert_eq!(status(&h, "R"), RuleStatus::On, "{device}");
        }
        h.mqtt("home/f2/temperature", b"1");
        h.request(Request::AddDevice {
            id: "plain:home/f2".into(),
            name: "Freezer".into(),
            location: Some("Garage".into()),
        })
        .unwrap();
        h.use_rules(RuleSet::compile(&rules("Freezer")).unwrap());
        assert_eq!(status(&h, "R"), RuleStatus::Error);
        assert!(
            h.rule_states()[0]
                .error
                .as_ref()
                .unwrap()
                .contains("Several")
        );
        h.use_rules(RuleSet::compile(&rules("Garage/Freezer")).unwrap());
        assert_eq!(h.rule_states()[0].inputs, [Some(Value::Number(1.0))]);
    }

    #[test]
    fn device_values_come_back_from_the_history() {
        let mut h = automated();
        h.history = Some(memory_history());
        h.mqtt("home/freezer/temperature", b"-17");
        h.mqtt("home/door/contact", b"true");
        // Values of devices not in My devices aren't recorded.
        h.mqtt("home/other/x", b"1");
        h.history.as_ref().unwrap().flush();
        // As after a restart: nothing reported yet.
        h.nodes.clear();
        assert_eq!(h.restore_values(), 2); // temperature and contact (battery came before the history)
        let freezer = &h.nodes["plain:home/freezer"];
        assert_eq!(
            freezer.properties["temperature"].value,
            Value::Number(-17.0)
        );
        assert_eq!(freezer.name, "home/freezer");
        assert_eq!(
            h.nodes["plain:home/door"].properties["contact"].value,
            Value::Bool(true)
        );
        assert!(!h.nodes.contains_key("plain:home/other"));
        assert!(
            h.notifications()
                .iter()
                .any(|n| n.text == "Restored 2 values of 2 devices from the history")
        );
        // A rule sees them at once.
        h.use_rules(RuleSet::compile(FREEZER).unwrap());
        assert_ne!(status(&h, "Freezer warm"), RuleStatus::Waiting);
    }

    #[test]
    fn models_are_remembered_and_restored_values_dont_notify() {
        use crate::monitor::{Condition, MonitorKind};
        let mut h = hub();
        h.history = Some(memory_history());
        h.mqtt(
            "zigbee2mqtt/bridge/devices",
            br#"[{"type":"EndDevice","friendly_name":"0x05","definition":{"vendor":"Aqara","model":"WSDCGQ11LM"}}]"#,
        );
        h.mqtt("zigbee2mqtt/0x05", br#"{"humidity":40}"#);
        h.request(Request::AddDevice {
            id: "z2m:0x05".into(),
            name: "Bath".into(),
            location: None,
        })
        .unwrap();
        let device = &h.devices()[0];
        assert_eq!(
            (device.vendor.as_deref(), device.model.as_deref()),
            (Some("Aqara"), Some("WSDCGQ11LM"))
        );
        h.request(Request::SetMonitor {
            monitor: Monitor {
                kind: MonitorKind::Generic,
                when: Condition::Above,
                threshold: Some(Value::Number(50.0)),
                ..Monitor::battery("z2m:0x05", "humidity", "", None)
            },
            replace: None,
        })
        .unwrap();
        h.mqtt("zigbee2mqtt/0x05", br#"{"humidity":76.9}"#);
        assert_eq!(h.notifications().len(), 1);
        h.history.as_ref().unwrap().flush();

        // As after a restart: nothing reported, nothing raised yet.
        h.nodes.clear();
        h.notifications.clear();
        h.triggered.clear();
        h.restore_values();
        let node = &h.nodes["z2m:0x05"];
        assert!(node.properties["humidity"].restored);
        assert!(
            node.recognition.model.is_some(),
            "recognized from devices.toml"
        );
        assert_eq!(h.monitor_states()[0].shown.as_deref(), Some("76.9 %"));
        let raised = |h: &Hub| {
            h.notifications()
                .iter()
                .filter(|n| n.source == "Monitor")
                .map(|n| n.text.clone())
                .collect::<Vec<_>>()
        };
        assert!(raised(&h).is_empty(), "the value read back may be old");
        // A live value is checked, with its unit.
        h.mqtt("zigbee2mqtt/0x05", br#"{"humidity":77}"#);
        assert_eq!(raised(&h), ["Bath: humidity is 77 %, above 50 %"]);
    }

    #[test]
    fn rules_continue_after_a_restart() {
        let dir = std::env::temp_dir().join(format!("smarthome-state-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let folder = dir.join(AUTOMATIONS_DIR);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(
            folder.join("light.rhai"),
            r#"variable("motion", #{ initial: false, global: true });
               rule("Light", #{
                   inputs: #{ m: variable("motion") },
                   when: |i| i.m,
                   delay_off: minutes(10),
                   send_when_off: [ publish("light/set", "off") ],
               });
               trigger("Count", #{ inputs: #{ m: variable("motion") }, notify: "moved" });"#,
        )
        .unwrap();
        let start = |offset: i64| {
            let mut h = automated();
            h.clock_offset = offset;
            h.log_level = Level::Debug;
            h.watch_automations(&dir);
            h
        };
        let mut h = start(0);
        h.set_variable("motion", Value::Bool(true), false).unwrap();
        h.set_variable("motion", Value::Bool(false), false).unwrap();
        assert_eq!(status(&h, "Light"), RuleStatus::On, "its delay_off runs");
        assert_eq!(h.trigger_states()[0].count, 2);
        drop(h);
        let text = std::fs::read_to_string(dir.join(STATE_FILE)).unwrap();
        assert!(
            text.contains("[[rule]]") && text.contains("until"),
            "{text}"
        );
        assert!(text.contains(r#"name = "light/Light""#), "{text}");

        // Restarted within the delay: still on, nothing sent, counts kept.
        let mut h = start(5 * 60_000);
        assert_eq!(status(&h, "Light"), RuleStatus::On);
        assert!(h.take_commands().is_empty());
        assert_eq!(h.trigger_states()[0].count, 2);
        // ...and it runs out at the right time.
        h.advance(5 * 60_000 + 1_000);
        assert_eq!(status(&h, "Light"), RuleStatus::Off);
        assert_eq!(h.take_commands().len(), 1);
        drop(h);

        // The delay ran out while stopped: it acts at start, and says so.
        let mut h = start(0);
        h.set_variable("motion", Value::Bool(true), false).unwrap();
        h.set_variable("motion", Value::Bool(false), false).unwrap();
        h.take_commands();
        drop(h);
        let mut h = start(60 * 60_000);
        assert_eq!(status(&h, "Light"), RuleStatus::Off);
        assert_eq!(h.take_commands().len(), 1, "the off is sent at start");
        assert!(
            h.notifications().iter().any(|n| n
                .text
                .starts_with("light/Light turned off (its delay ran out at")
                && n.text.ends_with("while the daemon was stopped)")),
            "{:?}",
            h.notifications()
                .iter()
                .map(|n| &n.text)
                .collect::<Vec<_>>()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_automations_folder_is_created_and_followed() {
        let dir = std::env::temp_dir().join(format!("smarthome-auto-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let folder = dir.join(AUTOMATIONS_DIR);
        let mut h = automated();
        h.watch_automations(&dir);
        assert_eq!(
            std::fs::read_to_string(folder.join("examples.rhai")).unwrap(),
            automation::STARTER_AUTOMATIONS
        );
        let snapshot = h.snapshot();
        assert!(
            snapshot.automations.rules.is_empty(),
            "the examples are comments"
        );
        // New and changed files are picked up on the next tick.
        let write = |name: &str, text: &str, secs: u64| {
            let path = folder.join(name);
            std::fs::write(&path, text).unwrap();
            let file = std::fs::File::options().write(true).open(&path).unwrap();
            file.set_modified(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(secs))
                .unwrap();
        };
        write("kitchen.rhai", FREEZER, 1000);
        h.on_tick();
        let snapshot = h.snapshot();
        assert_eq!(snapshot.automations.rules.len(), 2);
        assert_eq!(snapshot.automations.rules[0].file, "kitchen.rhai");
        assert_eq!(snapshot.rule_states.len(), 2);
        let names: Vec<_> = snapshot
            .automations
            .files
            .iter()
            .map(|f| f.name.as_str())
            .collect();
        assert_eq!(names, ["examples.rhai", "kitchen.rhai"]);
        // A second file can use the first one's rules.
        write(
            "more.rhai",
            r#"rule("Both", #{ inputs: #{ a: rule_state("Alarm") }, when: |i| i.a });"#,
            1000,
        );
        h.on_tick();
        assert_eq!(h.snapshot().automations.rules.len(), 3);
        // A broken file keeps its last good rules; the error is its own.
        write("kitchen.rhai", "rule(", 2000);
        h.on_tick();
        let snapshot = h.snapshot();
        assert_eq!(snapshot.automations.rules.len(), 3);
        let kitchen = &snapshot.automations.files[1];
        assert!(
            kitchen
                .error
                .as_ref()
                .unwrap()
                .contains("last good version is running"),
            "{kitchen:?}"
        );
        assert!(snapshot.automations.files[2].error.is_none());
        // The same rule names in another file are fine: names are per file.
        let before = h.snapshot().automations.rules.len();
        write(
            "clash.rhai",
            r#"rule("Freezer warm", #{ inputs: #{ t: value("Kitchen/Freezer", "temperature") },
                                       when: |i| i.t > 0 });"#,
            3000,
        );
        h.on_tick();
        let snapshot = h.snapshot();
        assert_eq!(snapshot.automations.rules.len(), before + 1);
        let clash = snapshot
            .automations
            .files
            .iter()
            .find(|f| f.name == "clash.rhai");
        assert!(clash.unwrap().error.is_none(), "{clash:?}");
        // A new file that would make a running file's reference mean
        // several rules is the one left out (more.rhai uses "Alarm").
        write(
            "alarm2.rhai",
            r#"rule("Alarm", #{ inputs: #{ t: value("Kitchen/Freezer", "temperature") },
                                when: |i| true });"#,
            3500,
        );
        h.on_tick();
        let snapshot = h.snapshot();
        assert_eq!(snapshot.automations.rules.len(), before + 1);
        let alarm2 = snapshot
            .automations
            .files
            .iter()
            .find(|f| f.name == "alarm2.rhai")
            .unwrap();
        assert!(
            alarm2
                .error
                .as_ref()
                .unwrap()
                .contains("in more.rhai mean several rules"),
            "{alarm2:?}"
        );
        std::fs::remove_file(folder.join("alarm2.rhai")).unwrap();
        // A file that doesn't fit with the others is left out alone: here
        // a name that two other files have, without saying which.
        write(
            "which.rhai",
            r#"rule("Which", #{ inputs: #{ w: rule_state("Freezer warm") }, when: |i| i.w });"#,
            4000,
        );
        h.on_tick();
        let snapshot = h.snapshot();
        assert_eq!(snapshot.automations.rules.len(), before + 1);
        let which = snapshot
            .automations
            .files
            .iter()
            .find(|f| f.name == "which.rhai")
            .unwrap();
        assert!(
            which.error.as_ref().unwrap().contains("several files"),
            "{which:?}"
        );
        // A removed file's rules go.
        std::fs::remove_file(folder.join("which.rhai")).unwrap();
        std::fs::remove_file(folder.join("clash.rhai")).unwrap();
        std::fs::remove_file(folder.join("more.rhai")).unwrap();
        h.on_tick();
        assert_eq!(h.snapshot().automations.rules.len(), 2);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn delays_hold_off_turning_on_and_off() {
        let mut h = automated();
        h.use_rules(
            RuleSet::compile(
                r#"
                rule("Warm", #{
                    inputs: #{ temp: value("Freezer", "temperature") },
                    when: |i| i.temp > -12,
                    delay_on: minutes(10),
                    delay_off: minutes(2),
                    notify: true,
                });
                rule("Follows", #{ inputs: #{ w: rule_state("Warm") }, when: |i| i.w });
                "#,
            )
            .unwrap(),
        );
        h.mqtt("home/freezer/temperature", b"-5");
        let state = h.rule_states()[0].clone();
        assert_eq!(state.status, RuleStatus::Off);
        assert_eq!(state.condition, Some(true));
        assert_eq!(state.until, Some(state.condition_since + 600_000));
        // A short spike doesn't turn it on, and restarts the delay.
        h.advance(300_000);
        h.mqtt("home/freezer/temperature", b"-18");
        assert_eq!(h.rule_states()[0].until, None);
        h.mqtt("home/freezer/temperature", b"-5");
        h.advance(599_000);
        assert_eq!(status(&h, "Warm"), RuleStatus::Off);
        assert!(open(&h).is_empty());
        // Held for 10 minutes: on, and the rules using it follow.
        h.advance(2_000);
        assert_eq!(status(&h, "Warm"), RuleStatus::On);
        assert_eq!(status(&h, "Follows"), RuleStatus::On);
        assert_eq!(open(&h).len(), 1);
        // Stays on for 2 minutes after the condition stops holding...
        h.mqtt("home/freezer/temperature", b"-18");
        assert_eq!(status(&h, "Warm"), RuleStatus::On);
        assert!(h.rule_states()[0].until.is_some());
        h.advance(60_000);
        assert_eq!(status(&h, "Warm"), RuleStatus::On);
        // ...without waiting again when it comes back meanwhile...
        h.mqtt("home/freezer/temperature", b"-5");
        assert_eq!(status(&h, "Warm"), RuleStatus::On);
        assert_eq!(h.rule_states()[0].until, None);
        // ...and turns off when it has stopped for 2 minutes.
        h.mqtt("home/freezer/temperature", b"-18");
        h.advance(121_000);
        assert_eq!(status(&h, "Warm"), RuleStatus::Off);
        assert_eq!(status(&h, "Follows"), RuleStatus::Off);
        assert!(open(&h).is_empty());
    }

    #[test]
    fn repeat_notifies_again_while_on() {
        let mut h = automated();
        h.use_rules(
            RuleSet::compile(
                r#"rule("Warm", #{
                    inputs: #{ temp: value("Freezer", "temperature") },
                    when: |i| i.temp > -12,
                    notify: |i| `Freezer at ${i.temp}`,
                    repeat: minutes(15),
                });"#,
            )
            .unwrap(),
        );
        h.mqtt("home/freezer/temperature", b"-5");
        assert_eq!(open(&h).len(), 1);
        let first = h.notifications()[0].id;
        h.advance(14 * 60_000);
        assert_eq!(h.notifications()[0].id, first);
        // Dismissed, it comes back at the next repeat, with the current text.
        {
            let ids = h.notifications().iter().map(|n| n.id).collect();
            h.request(Request::DismissNotification { ids })
        }
        .unwrap();
        h.mqtt("home/freezer/temperature", b"-4");
        h.advance(60_000);
        assert_eq!(open(&h).len(), 1);
        assert_ne!(h.notifications()[0].id, first);
        assert_eq!(h.notifications()[0].text, "Freezer at -4.0");
        // Repeats replace the old one rather than piling up.
        h.advance(15 * 60_000);
        assert_eq!(open(&h).len(), 1);
        h.mqtt("home/freezer/temperature", b"-18");
        assert!(open(&h).is_empty());
    }

    fn timer_rules(extra: &str) -> RuleSet {
        RuleSet::compile(&format!(
            r#"rule("Warm", #{{
                inputs: #{{ temp: value("Freezer", "temperature"), door: value("Door", "contact") }},
                when: |i| i.temp > -12,
                notify: true,
                {extra}
            }});"#
        ))
        .unwrap()
    }

    #[test]
    fn timers_can_be_restarted_and_cancelled() {
        let mut h = automated();
        h.mqtt("home/door/contact", b"true");
        h.use_rules(timer_rules("delay_on: minutes(10), delay_off: minutes(2),"));
        let reset = |h: &mut Hub, cancel: bool| {
            let rule = "warm".to_string();
            h.request(if cancel {
                Request::CancelTimer { rule }
            } else {
                Request::RestartTimer { rule }
            })
        };
        assert!(
            reset(&mut h, false)
                .unwrap_err()
                .contains("no timer running")
        );
        // Restarting a running delay starts it over from the full time.
        h.mqtt("home/freezer/temperature", b"-5");
        h.advance(8 * 60_000);
        assert_eq!(
            reset(&mut h, false),
            Ok(Reply::Done("Restarted the delay of test/Warm".into()))
        );
        h.advance(8 * 60_000);
        assert_eq!(status(&h, "Warm"), RuleStatus::Off);
        // Cancelling it turns the rule on at once.
        reset(&mut h, true).unwrap();
        assert_eq!(status(&h, "Warm"), RuleStatus::On);
        assert_eq!(h.rule_states()[0].until, None);
        // The rule's notification (the delay ended by hand is logged too).
        let notes = |h: &Hub| {
            open(h)
                .into_iter()
                .filter(|n| !n.text.ends_with("by hand"))
                .count()
        };
        assert_eq!(notes(&h), 1);
        // And for delay_off: cancelling turns it off at once.
        h.mqtt("home/freezer/temperature", b"-18");
        assert_eq!(status(&h, "Warm"), RuleStatus::On);
        assert_eq!(
            reset(&mut h, true),
            Ok(Reply::Done("Ended the delay of test/Warm".into()))
        );
        assert_eq!(status(&h, "Warm"), RuleStatus::Off);
        assert_eq!(notes(&h), 0);
    }

    #[test]
    fn configuration_changes_are_logged_with_their_frontend() {
        let mut h = lamp_hub();
        let from = || Some("web 192.168.1.9".to_string());
        h.request_from(
            Request::RenameDevice {
                id: "z2m:hall_lamp".into(),
                name: "Ceiling".into(),
            },
            from(),
        )
        .unwrap();
        h.request_from(
            Request::AddLocation {
                id: None,
                name: "Attic".into(),
                device: None,
            },
            from(),
        )
        .unwrap();
        // A refused change isn't logged.
        assert!(
            h.request_from(
                Request::RenameDevice {
                    id: "nothing".into(),
                    name: "X".into(),
                },
                from(),
            )
            .is_err()
        );
        let entries: Vec<_> = h
            .notifications()
            .iter()
            .filter(|n| n.source.starts_with("Configuration"))
            .map(|n| (n.level, n.source.as_str(), n.text.as_str()))
            .collect();
        assert_eq!(
            entries,
            [
                (
                    Level::Debug,
                    "Configuration · web 192.168.1.9",
                    "Renamed Lamp to Ceiling"
                ),
                (
                    Level::Debug,
                    "Configuration · web 192.168.1.9",
                    "Added location Attic"
                ),
            ]
        );
    }

    #[test]
    fn changes_by_hand_are_logged_with_their_frontend() {
        let dir = std::env::temp_dir().join(format!("smarthome-byhand-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut h = automated();
        h.use_log(&LogConfig::default(), &dir);
        h.mqtt("home/door/contact", b"true");
        h.use_rules(timer_rules("delay_off: minutes(10),"));
        h.mqtt("home/freezer/temperature", b"-5");
        h.mqtt("home/freezer/temperature", b"-18");
        assert_eq!(status(&h, "Warm"), RuleStatus::On, "its delay_off runs");
        let from = Some("TUI pts/5".to_string());
        h.request_from(
            Request::CancelTimer {
                rule: "warm".into(),
            },
            from,
        )
        .unwrap();
        let entries: Vec<(String, String)> = h
            .notifications()
            .iter()
            .map(|n| (n.source.clone(), n.text.clone()))
            .collect();
        let ended = entries
            .iter()
            .position(|e| {
                *e == (
                    "Automations screen · TUI pts/5".to_string(),
                    "test/Warm: delay ended by hand".to_string(),
                )
            })
            .unwrap_or_else(|| panic!("the request is logged: {entries:?}"));
        let off = entries
            .iter()
            .position(|(_, text)| text == "test/Warm turned off")
            .unwrap();
        assert!(ended < off, "the cause comes first: {entries:?}");
        // Without a frontend (e.g. older ones): the screen only.
        h.request(Request::PauseAutomations { paused: true })
            .unwrap();
        assert_eq!(h.notifications().last().unwrap().source, "Automations");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_reset_function_restarts_the_timer() {
        let mut h = automated();
        h.mqtt("home/door/contact", b"false");
        // The door opening (contact false → true here) extends delay_off.
        h.use_rules(timer_rules("delay_off: minutes(3), reset: |i| i.door,"));
        h.mqtt("home/freezer/temperature", b"-5");
        h.mqtt("home/freezer/temperature", b"-18");
        assert_eq!(status(&h, "Warm"), RuleStatus::On);
        h.advance(2 * 60_000);
        h.mqtt("home/door/contact", b"true");
        assert_eq!(h.rule_states()[0].reset, Some(true));
        h.advance(2 * 60_000);
        assert_eq!(status(&h, "Warm"), RuleStatus::On, "extended to 5 minutes");
        // Staying true doesn't restart it again.
        h.mqtt("home/door/contact", b"true");
        h.advance(61_000);
        assert_eq!(status(&h, "Warm"), RuleStatus::Off);
        // A reset function that fails makes the rule an error.
        h.use_rules(timer_rules("reset: |i| 5,"));
        assert_eq!(status(&h, "Warm"), RuleStatus::Error);
        assert!(h.rule_states()[0].error.as_ref().unwrap().contains("reset"));
    }

    #[test]
    fn reminders_can_be_snoozed_restarted_and_stopped() {
        let mut h = automated();
        h.mqtt("home/door/contact", b"true");
        h.use_rules(timer_rules("repeat: minutes(15),"));
        h.mqtt("home/freezer/temperature", b"-5");
        let id = h.notifications()[0].id;
        let next = h.rule_states()[0].next_notice.unwrap();
        // Snoozing hides it for an hour, without repeats meanwhile.
        assert_eq!(
            h.request(Request::SnoozeNotification { id }),
            Ok(Reply::Done("Snoozed test/Warm for 1h".into()))
        );
        assert!(open(&h).is_empty());
        assert!(h.rule_states()[0].next_notice.unwrap() > next);
        h.advance(59 * 60_000);
        assert!(open(&h).is_empty());
        h.advance(60_000);
        assert_eq!(open(&h).len(), 1);
        // Restarting the reminder postpones the next repeat.
        h.advance(10 * 60_000);
        let before = h.rule_states()[0].next_notice.unwrap();
        h.request(Request::RestartTimer {
            rule: "Warm".into(),
        })
        .unwrap();
        // (The clock is the real one, so allow for it moving on a little.)
        let next = h.rule_states()[0].next_notice.unwrap() - (before + 10 * 60_000);
        assert!((0..1000).contains(&next), "{next}");
        // Cancelling stops reminders until the rule turns off.
        h.request(Request::CancelTimer {
            rule: "Warm".into(),
        })
        .unwrap();
        assert_eq!(h.rule_states()[0].next_notice, None);
        {
            let ids = h.notifications().iter().map(|n| n.id).collect();
            h.request(Request::DismissNotification { ids })
        }
        .unwrap();
        h.advance(60 * 60_000);
        assert!(open(&h).is_empty());
        // Battery notifications can't be snoozed.
        assert!(
            h.request(Request::SnoozeNotification { id: 999 })
                .unwrap_err()
                .contains("Only notifications from automations")
        );
    }

    const COUNTING: &str = r#"
        variable("opened", #{ initial: 0, global: true });
        variable("alarm", #{ initial: false, global: true });
        rule("Door open", #{
            inputs: #{ door: value("Door", "contact") },
            when: |i| !i.door,
            set_when_on: #{ opened: |v, i| v + 1 },
        });
        rule("Often", #{
            inputs: #{ n: variable("opened"), armed: variable("alarm") },
            when: |i| i.armed && i.n >= 2,
            notify: |i| `Opened ${i.n} times`,
        });
    "#;

    const BUTTON: &str = r#"
        variable("presses", #{ initial: 0 });
        variable("last", #{ initial: "" });
        trigger("Pressed", #{
            inputs: #{ action: value("Door", "action"), n: variable("presses") },
            when:   |i, old| i.action != "",
            set:    #{ presses: |v, i| v + 1, last: |v, i, old| `${old.action} -> ${i.action}` },
            notify: |i| `Pressed: ${i.action}`,
            restart: ["Light"],
        });
        rule("Light", #{
            inputs: #{ door: value("Door", "contact") },
            when: |i| !i.door,
            delay_off: minutes(3),
        });
        trigger("Light changed", #{
            inputs: #{ light: rule_state("Light") },
            notify: |i| if i.light { "Light on" } else { "Light off" },
        });
    "#;

    #[test]
    fn triggers_fire_on_every_message_and_act() {
        let mut h = automated();
        h.mqtt("home/door/contact", b"true");
        h.use_rules(RuleSet::compile(BUTTON).unwrap());
        let texts =
            |h: &Hub| -> Vec<String> { h.notifications().iter().map(|n| n.text.clone()).collect() };
        let presses = || Value::Number(0.0);
        assert_eq!(var(&h, "test.rhai::presses"), presses());
        assert!(texts(&h).is_empty(), "nothing fires when loading");
        // Every message fires it, also with the same value...
        h.mqtt("home/door/action", b"single");
        h.mqtt("home/door/action", b"single");
        assert_eq!(var(&h, "test.rhai::presses"), Value::Number(2.0));
        assert_eq!(h.trigger_states()[0].count, 2);
        assert_eq!(
            var(&h, "test.rhai::last"),
            Value::Text("single -> single".into())
        );
        // ...with one notification, the last.
        // ...each with its own notification (the window is a log).
        assert_eq!(texts(&h), ["Pressed: single", "Pressed: single"]);
        // ...unless its when says no; it doesn't fire on its own variable.
        h.mqtt("home/door/action", b"");
        assert_eq!(h.trigger_states()[0].count, 2);
        // Other keys of the device don't fire it.
        h.mqtt("home/door/battery", b"80");
        assert_eq!(h.trigger_states()[0].count, 2);
        // A rule state changing fires the other trigger.
        h.mqtt("home/door/contact", b"false");
        assert_eq!(status(&h, "Light"), RuleStatus::On);
        assert!(
            texts(&h).contains(&"Light on".to_string()),
            "{:?}",
            texts(&h)
        );
        // Pressing restarts the light's delay off.
        h.mqtt("home/door/contact", b"true");
        h.advance(120_000);
        h.mqtt("home/door/action", b"single");
        h.advance(120_000);
        assert_eq!(status(&h, "Light"), RuleStatus::On);
        h.advance(61_000);
        assert_eq!(status(&h, "Light"), RuleStatus::Off);
        assert!(
            texts(&h).contains(&"Light off".to_string()),
            "{:?}",
            texts(&h)
        );
        assert!(texts(&h).contains(&"Light on".to_string()), "kept");
        assert_eq!(h.trigger_states()[1].count, 2);
    }

    #[test]
    fn the_notifications_are_a_log_of_the_newest() {
        let mut h = automated();
        h.use_rules(
            RuleSet::compile(
                r#"trigger("T", #{ inputs: #{ b: value("Door", "battery") },
                                  notify: |i| `Battery ${i.b}` });"#,
            )
            .unwrap(),
        );
        for n in 0..MAX_NOTIFICATIONS + 5 {
            h.mqtt("home/door/battery", n.to_string().as_bytes());
        }
        let log = h.notifications();
        assert_eq!(log.len(), MAX_NOTIFICATIONS);
        assert_eq!(log[0].text, "Battery 5.0", "the oldest went");
        assert_eq!(log[log.len() - 1].text, "Battery 104.0");
    }

    #[test]
    fn notifications_name_the_device_behind_them() {
        let mut h = automated();
        h.mqtt("home/door/contact", b"false");
        h.use_rules(
            RuleSet::compile(
                r#"
                variable("on", #{ initial: false });
                trigger("Opened", #{
                    inputs: #{ door: value("Door", "contact") },
                    when: |i, old| i.door,
                    set: #{ on: true },
                    notify: "Opened",
                });
                rule("Light", #{
                    inputs: #{ on: variable("on") },
                    when: |i| i.on,
                    notify: "Light on",
                });
                rule("Warm", #{
                    inputs: #{ t: value("Kitchen/Freezer", "temperature") },
                    when: |i| i.t > -10,
                    notify: "Warm",
                });
                "#,
            )
            .unwrap(),
        );
        let source = |h: &Hub, text: &str| {
            h.notifications()
                .iter()
                .rev()
                .find(|n| n.text == text)
                .map(|n| n.source.clone())
                .unwrap_or_else(|| panic!("no {text}: {:?}", h.notifications()))
        };
        // A trigger: the device whose message fired it.
        h.mqtt("home/door/contact", b"true");
        assert_eq!(source(&h, "Opened"), "Automation · Door");
        // A rule through a variable the trigger set: the same device.
        assert_eq!(source(&h, "Light on"), "Automation · Door");
        // A rule on a device value, with its location.
        h.mqtt("home/freezer/temperature", b"-5");
        assert_eq!(source(&h, "Warm"), "Automation · Kitchen/Freezer");
        // Set by hand: no device.
        h.request(Request::SetVariable {
            name: "test.rhai::on".into(),
            value: Value::Bool(false),
            dashboard: false,
        })
        .unwrap();
        h.request(Request::SetVariable {
            name: "test.rhai::on".into(),
            value: Value::Bool(true),
            dashboard: false,
        })
        .unwrap();
        assert_eq!(source(&h, "Light on"), "Automation");
    }

    #[test]
    fn the_log_has_levels_a_file_and_survives_a_restart() {
        let dir = std::env::temp_dir().join(format!("smarthome-notelog-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let config = LogConfig::default();
        let rules = r#"
            rule("Warm", #{
                inputs: #{ t: value("Kitchen/Freezer", "temperature") },
                when: |i| i.t > -10,
                notify: "Freezer warm",
                level: "warn",
            });
            trigger("Battery", #{ inputs: #{ b: value("Door", "battery") },
                                  notify: |i| `Battery ${i.b}`, level: "debug" });
        "#;
        let mut h = automated();
        h.use_log(&config, &dir);
        h.use_rules(RuleSet::compile(rules).unwrap());
        h.mqtt("home/freezer/temperature", b"-5");
        h.mqtt("home/door/battery", b"80");
        let entries = |h: &Hub| -> Vec<(Level, String)> {
            h.notifications()
                .iter()
                .map(|n| (n.level, n.text.clone()))
                .collect()
        };
        let got = entries(&h);
        for want in [
            (Level::Debug, "test/Warm turned on".to_string()),
            (Level::Warn, "Freezer warm".to_string()),
            (Level::Debug, "test/Battery fired".to_string()),
            (Level::Debug, "Battery 80.0".to_string()),
        ] {
            assert!(got.contains(&want), "{want:?} in {got:?}");
        }
        // No trace unless asked for.
        assert!(got.iter().all(|(l, _)| *l != Level::Trace));
        let warm = h
            .notifications()
            .iter()
            .find(|n| n.text == "Freezer warm")
            .unwrap();
        assert!(warm.lasting);
        assert_eq!(warm.source, "Automation · Kitchen/Freezer");
        let file = std::fs::read_to_string(dir.join("notifications.log")).unwrap();
        assert!(
            file.contains("WARN  #")
                && file.contains("* Automation · Kitchen/Freezer | Freezer warm"),
            "{file}"
        );
        // D on the main menu showing error to info: the debug entries stay.
        let ids = h
            .notifications()
            .iter()
            .filter(|n| n.level <= Level::Info)
            .map(|n| n.id)
            .collect();
        h.request(Request::DismissNotification { ids }).unwrap();
        assert!(h.notifications().iter().all(|n| n.level == Level::Debug));
        assert!(!h.notifications().is_empty());
        let kept = h.notifications().len();
        // A new daemon reads the log back: not the dismissed ones.
        let mut h = automated();
        h.use_log(&config, &dir);
        assert_eq!(h.notifications().len(), kept);
        assert!(h.notifications().iter().all(|n| n.level == Level::Debug));
        let last = h.notifications().iter().map(|n| n.id).max().unwrap();
        // New ones carry on from the IDs read back.
        h.use_rules(RuleSet::compile(rules).unwrap());
        h.mqtt("home/freezer/temperature", b"-4");
        assert!(h.notifications().iter().any(|n| n.id > last));
        // A lasting one still open when the daemon stopped is ended.
        let open_warm = h
            .notifications()
            .iter()
            .find(|n| n.text == "Freezer warm")
            .unwrap()
            .id;
        let mut h = automated();
        h.use_log(&config, &dir);
        let warm = h
            .notifications()
            .iter()
            .find(|n| n.id == open_warm)
            .unwrap();
        assert!(warm.ended.is_some());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn trace_shows_every_evaluation_and_errors_are_logged() {
        let dir = std::env::temp_dir().join(format!("smarthome-trace-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let config = LogConfig {
            file_level: Level::Trace,
            ..LogConfig::default()
        };
        let mut h = automated();
        h.use_log(&config, &dir);
        h.use_rules(
            RuleSet::compile(
                r#"rule("Warm", #{ inputs: #{ t: value("Kitchen/Freezer", "temperature") },
                                   when: |i| i.t > -10 });
                   rule("Bad", #{ inputs: #{ t: value("Nowhere", "x") }, when: |i| true });"#,
            )
            .unwrap(),
        );
        h.mqtt("home/freezer/temperature", b"-12");
        let texts: Vec<_> = h
            .notifications()
            .iter()
            .map(|n| (n.level, n.text.clone()))
            .collect();
        assert!(
            texts.contains(&(Level::Trace, "test/Warm: t = -12 → false".into())),
            "{texts:?}"
        );
        assert!(
            texts.contains(&(
                Level::Error,
                "test/Bad: No device \"Nowhere\" in My devices".into()
            )),
            "{texts:?}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A hub with a Philips lamp ("Hall/Lamp", state and brightness can be
    /// set) and motion sensor ("Hall/Motion", read only) from Zigbee2MQTT.
    fn lamp_hub() -> Hub {
        let mut h = hub();
        h.mqtt(
            "zigbee2mqtt/bridge/devices",
            br#"[{"type":"Router","friendly_name":"hall_lamp",
                  "definition":{"vendor":"Philips","model":"8718696449691"}},
                 {"type":"EndDevice","friendly_name":"hall_pir",
                  "definition":{"vendor":"Philips","model":"9290012607"}}]"#,
        );
        h.mqtt(
            "zigbee2mqtt/hall_lamp",
            br#"{"state":"OFF","brightness":10}"#,
        );
        h.mqtt("zigbee2mqtt/hall_pir", br#"{"occupancy":false}"#);
        h.request(Request::AddLocation {
            id: None,
            name: "Hall".into(),
            device: None,
        })
        .unwrap();
        for (id, name) in [("z2m:hall_lamp", "Lamp"), ("z2m:hall_pir", "Motion")] {
            h.request(Request::AddDevice {
                id: id.into(),
                name: name.into(),
                location: Some("Hall".into()),
            })
            .unwrap();
        }
        h.log_level = Level::Debug;
        h
    }

    fn published(h: &mut Hub) -> Vec<(String, String)> {
        h.take_commands()
            .into_iter()
            .map(|(source, c)| {
                assert_eq!(source, 0);
                let SourceCommand::Publish { topic, payload } = c;
                (topic, String::from_utf8(payload).unwrap())
            })
            .collect()
    }

    #[test]
    fn the_clock_ticks_every_minute() {
        let mut h = hub();
        h.use_rules(
            RuleSet::compile(
                r#"variable("ticks", #{ initial: 0 });
                   trigger("Tick", #{ inputs: #{ t: clock() }, on: ["t"],
                                      set: #{ ticks: |v, i| v + 1 } });
                   rule("Clock known", #{ inputs: #{ t: clock() }, when: |i| i.t.minutes >= 0 });"#,
            )
            .unwrap(),
        );
        let ticks = |h: &Hub| {
            h.variables
                .iter()
                .find(|(n, _)| n.ends_with("ticks"))
                .unwrap()
                .1
                .clone()
        };
        assert_eq!(ticks(&h), Value::Number(0.0), "not at the start");
        assert_eq!(h.rule_states()[0].status, RuleStatus::On);
        h.advance(1_000);
        h.advance(60_000);
        let n = ticks(&h);
        assert!(n == Value::Number(1.0) || n == Value::Number(2.0), "{n:?}");
        h.advance(60_000);
        assert_ne!(ticks(&h), n);
    }

    #[test]
    fn automations_control_devices() {
        let mut h = lamp_hub();
        h.use_rules(
            RuleSet::compile(
                r#"
                rule("Light", #{
                    inputs: #{ m: value("Hall/Motion", "occupancy") },
                    when: |i| i.m,
                    control: [ device("Hall/Lamp", "state", "ON", "OFF") ],
                    send_when_on: [ command("Hall/Lamp", "brightness", |i| 100 + 100),
                                    publish("shellies/plug/relay/0/command", "on"),
                                    publish("x/json", #{ a: 1 }) ],
                });
                trigger("Wrong", #{
                    inputs: #{ m: value("Hall/Motion", "occupancy") },
                    send: [ command("Hall/Motion", "occupancy", true) ],
                });
                "#,
            )
            .unwrap(),
        );
        assert!(published(&mut h).is_empty(), "nothing at the start");
        h.mqtt("zigbee2mqtt/hall_pir", br#"{"occupancy":true}"#);
        assert_eq!(
            published(&mut h),
            [
                (
                    "zigbee2mqtt/hall_lamp/set".into(),
                    r#"{"state":"ON"}"#.into()
                ),
                (
                    "zigbee2mqtt/hall_lamp/set".into(),
                    r#"{"brightness":200}"#.into()
                ),
                ("shellies/plug/relay/0/command".into(), "on".into()),
                ("x/json".into(), r#"{"a":1}"#.into()),
            ]
        );
        let log: Vec<_> = h
            .notifications()
            .iter()
            .map(|n| (n.level, n.text.clone()))
            .collect();
        assert!(
            log.contains(&(Level::Debug, "test/Light sent Hall/Lamp state = ON".into())),
            "{log:?}"
        );
        assert!(
            log.contains(&(
                Level::Error,
                "test/Wrong: occupancy of Hall/Motion can't be set (the catalog says read only)"
                    .into()
            )),
            "{log:?}"
        );
        // Turning off: OFF only.
        h.mqtt("zigbee2mqtt/hall_pir", br#"{"occupancy":false}"#);
        assert_eq!(
            published(&mut h),
            [(
                "zigbee2mqtt/hall_lamp/set".into(),
                r#"{"state":"OFF"}"#.into()
            )]
        );
        // Paused: logged, not sent.
        h.request(Request::PauseAutomations { paused: true })
            .unwrap();
        assert!(h.snapshot().automations.paused);
        h.mqtt("zigbee2mqtt/hall_pir", br#"{"occupancy":true}"#);
        assert!(published(&mut h).is_empty());
        assert!(
            h.notifications()
                .iter()
                .any(|n| n.text == "test/Light: paused, didn't send Hall/Lamp state = ON"),
        );
        // By hand works while paused.
        let r = h
            .request(Request::SetDeviceValue {
                device_id: "z2m:hall_lamp".into(),
                key: "state".into(),
                value: Value::Text("ON".into()),
            })
            .unwrap();
        assert_eq!(r, Reply::Done("Sent state = ON to Hall/Lamp".into()));
        assert_eq!(
            published(&mut h),
            [(
                "zigbee2mqtt/hall_lamp/set".into(),
                r#"{"state":"ON"}"#.into()
            )]
        );
        assert!(
            h.request(Request::SetDeviceValue {
                device_id: "z2m:hall_pir".into(),
                key: "occupancy".into(),
                value: Value::Bool(true),
            })
            .is_err()
        );
    }

    /// A hub with a Shelly 1 (Gen1) and a Shelly Dimmer Gen3 under a
    /// prefix of its own, both in My devices.
    fn shelly_hub() -> Hub {
        let mut h = lamp_hub();
        h.mqtt("shellies/shelly1-5BA810/relay/0", b"off");
        h.mqtt("shellies/shelly1-5BA810/online", b"true");
        h.mqtt(
            "yttergang/events/rpc",
            br#"{"src":"shellydimmerg3-dcb4d9c25114","dst":"yttergang/events","method":"NotifyStatus",
                 "params":{"ts":1.0,"light:0":{"id":0,"output":false,"brightness":40}}}"#,
        );
        for (id, name) in [
            ("shelly:shelly1-5BA810", "Light"),
            ("shelly:shellydimmerg3-dcb4d9c25114", "Dimmer"),
        ] {
            h.request(Request::AddDevice {
                id: id.into(),
                name: name.into(),
                location: Some("Ute".into()),
            })
            .unwrap();
        }
        h
    }

    #[test]
    fn zigbee_devices_can_be_set_before_they_report() {
        let mut h = hub();
        h.mqtt(
            "zigbee2mqtt/bridge/devices",
            br#"[{"type":"Router","friendly_name":"0x003c84fffe25792b",
                  "definition":{"vendor":"Philips","model":"8718696449691"}},
                 {"type":"Router","friendly_name":"garage/lamp",
                  "definition":{"vendor":"Philips","model":"8718696449691"}}]"#,
        );
        // Known only from the device list (e.g. after a restart, with its
        // values from the history).
        h.request(Request::SetDeviceValue {
            device_id: "z2m:0x003c84fffe25792b".into(),
            key: "state".into(),
            value: Value::Text("ON".into()),
        })
        .unwrap();
        assert_eq!(
            published(&mut h),
            [(
                "zigbee2mqtt/0x003c84fffe25792b/set".into(),
                r#"{"state":"ON"}"#.into()
            )]
        );
        // Known from its availability: that topic without /availability.
        h.mqtt(
            "zigbee2mqtt/garage/lamp/availability",
            br#"{"state":"online"}"#,
        );
        h.request(Request::SetDeviceValue {
            device_id: "z2m:garage/lamp".into(),
            key: "state".into(),
            value: Value::Text("OFF".into()),
        })
        .unwrap();
        assert_eq!(
            published(&mut h),
            [(
                "zigbee2mqtt/garage/lamp/set".into(),
                r#"{"state":"OFF"}"#.into()
            )]
        );
    }

    #[test]
    fn app_state_tells_rules_and_triggers_what_smarthomed_does() {
        let dir = std::env::temp_dir().join(format!("smarthome-appstate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let folder = dir.join(AUTOMATIONS_DIR);
        std::fs::create_dir_all(&folder).unwrap();
        let write = |name: &str, text: &str, secs: u64| {
            let path = folder.join(name);
            std::fs::write(&path, text).unwrap();
            let file = std::fs::File::options().write(true).open(&path).unwrap();
            file.set_modified(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(secs))
                .unwrap();
        };
        let a = r#"
            trigger("Seen", #{
                inputs: #{ s: app_state() },
                when: |i| i.s != "running",
                send: [ publish("a/state", |i, old| i.s) ],
            });
            rule("Lamp", #{
                inputs: #{ m: value("Hall/Motion", "occupancy") },
                when: |i| i.m,
                resend: true,
                control: [ device("Hall/Lamp", "state", "ON", "OFF") ],
            });
            rule("While running", #{
                inputs: #{ s: app_state() },
                when: |i| i.s == "running",
            });
        "#;
        write("a.rhai", a, 1000);
        write(
            "b.rhai",
            r#"trigger("Seen", #{ inputs: #{ s: app_state() }, when: |i| i.s != "running",
                                  send: [ publish("b/state", |i, old| i.s) ] });"#,
            1000,
        );
        let mut h = lamp_hub();
        published(&mut h);
        let sent = |h: &mut Hub| -> Vec<String> {
            published(h)
                .into_iter()
                .map(|(topic, payload)| format!("{topic} {payload}"))
                .collect()
        };
        let running = |h: &Hub| status(h, "While running") == RuleStatus::On;

        // Starting: the triggers see "start"; the lamp is off.
        h.watch_automations(&dir);
        assert_eq!(sent(&mut h), ["a/state start", "b/state start"]);
        assert!(!running(&h));
        // Not before every source has connected (or the start took too long)...
        h.on_source(0, SourceEvent::Status(ConnStatus::Connected));
        assert!(sent(&mut h).is_empty());
        h.advance(START_MS + 1000);
        // ...then "running", and the lamp sends that it is off again.
        assert!(running(&h));
        assert_eq!(
            sent(&mut h),
            [r#"zigbee2mqtt/hall_lamp/set {"state":"OFF"}"#]
        );
        assert!(
            h.notifications()
                .iter()
                .any(|n| n.text.ends_with("Lamp sends that it is off again (resend)"))
        );

        // Movement: on as usual, no resend.
        h.mqtt("zigbee2mqtt/hall_pir", br#"{"occupancy":true}"#);
        assert_eq!(
            sent(&mut h),
            [r#"zigbee2mqtt/hall_lamp/set {"state":"ON"}"#]
        );
        h.on_tick();
        assert!(sent(&mut h).is_empty());

        // Saving a.rhai: only its trigger sees "reload"; its lamp resends "on".
        write("a.rhai", a, 2000);
        h.on_tick();
        assert_eq!(
            sent(&mut h),
            [
                r#"zigbee2mqtt/hall_lamp/set {"state":"ON"}"#,
                "a/state reload"
            ]
        );
        // It says "running" again at once.
        assert!(running(&h));
        h.on_tick();
        assert!(sent(&mut h).is_empty());

        // Stopping: both triggers see it.
        h.stopping();
        assert_eq!(sent(&mut h), ["a/state stopping", "b/state stopping"]);
        assert!(!running(&h));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn app_state_is_known_to_the_rule_language() {
        assert!(RuleSet::compile(r#"rule("R", #{ inputs: #{ s: app_state() }, when: |i| i.s == "start", resend: true });"#).is_ok());
        let err = RuleSet::compile(
            r#"rule("R", #{ inputs: #{ s: app_state() }, when: |i| true, resend: 1 });"#,
        )
        .err()
        .unwrap();
        assert!(err.contains("resend"), "{err}");
    }

    #[test]
    fn several_values_go_out_in_one_message() {
        let mut h = shelly_hub();
        h.use_rules(
            RuleSet::compile(
                r#"
                variable("b", #{ initial: 60 });
                rule("Dark", #{
                    inputs: #{ m: value("Hall/Motion", "occupancy"), b: variable("b") },
                    when: |i| i.m,
                    control: [ device("Hall/Lamp", #{ state: "ON", brightness: 200, transition: 2000 },
                                                   #{ state: "OFF" }) ],
                    send_when_on: [ command("Ute/Dimmer", |i| #{ "light:0.output": true,
                                        "light:0.brightness": i.b, transition: 1500 }) ],
                });
                "#,
            )
            .unwrap(),
        );
        published(&mut h);
        h.mqtt("zigbee2mqtt/hall_pir", br#"{"occupancy":true}"#);
        let sent = published(&mut h);
        assert_eq!(sent.len(), 2, "{sent:?}");
        assert_eq!(sent[0].0, "zigbee2mqtt/hall_lamp/set");
        let z2m: serde_json::Value = serde_json::from_str(&sent[0].1).unwrap();
        assert_eq!(
            z2m,
            serde_json::json!({ "state": "ON", "brightness": 200, "transition": 2.0 }),
            "transition in seconds for Zigbee2MQTT"
        );
        assert_eq!(sent[1].0, "yttergang/rpc");
        let rpc: serde_json::Value = serde_json::from_str(&sent[1].1).unwrap();
        assert_eq!(
            rpc["params"],
            serde_json::json!({ "id": 0, "on": true, "brightness": 60, "transition_duration": 1.5 })
        );
        // The log names all the values.
        let texts: Vec<&str> = h.notifications().iter().map(|n| n.text.as_str()).collect();
        assert!(
            texts
                .iter()
                .any(|t| t.contains("Hall/Lamp brightness = 200, state = ON, transition = 2000")),
            "{texts:?}"
        );
        // Off sends only what it says.
        h.mqtt("zigbee2mqtt/hall_pir", br#"{"occupancy":false}"#);
        assert_eq!(
            published(&mut h),
            [(
                "zigbee2mqtt/hall_lamp/set".into(),
                r#"{"state":"OFF"}"#.into()
            )]
        );
        // Options aren't offered by hand, and only go with a value.
        let controls = h.snapshot().controls;
        assert!(
            !controls["shelly:shellydimmerg3-dcb4d9c25114"]
                .iter()
                .any(|s| s.key == "transition")
        );
        assert!(
            !controls["z2m:hall_lamp"]
                .iter()
                .any(|s| s.key == "transition")
        );
        let e = h
            .request(Request::SetDeviceValue {
                device_id: "shelly:shellydimmerg3-dcb4d9c25114".into(),
                key: "transition".into(),
                value: Value::Number(1000.0),
            })
            .unwrap_err();
        assert!(e.contains("only be given together with a value"), "{e}");
    }

    #[test]
    fn shellys_are_controlled_through_their_mappers() {
        let mut h = shelly_hub();
        assert!(
            h.nodes.contains_key("shelly:shellydimmerg3-dcb4d9c25114"),
            "{:?}",
            h.nodes.keys()
        );
        h.use_rules(
            RuleSet::compile(
                r#"
                rule("Dark", #{
                    inputs: #{ m: value("Hall/Motion", "occupancy") },
                    when: |i| i.m,
                    control: [ device("Ute/Light", "relay/0", "on", "off"),
                               device("Ute/Dimmer", "light:0.output", true, false) ],
                    send_when_on: [ command("Ute/Dimmer", "light:0.brightness", |i| 70) ],
                });
                "#,
            )
            .unwrap(),
        );
        published(&mut h);
        h.mqtt("zigbee2mqtt/hall_pir", br#"{"occupancy":true}"#);
        let sent = published(&mut h);
        assert_eq!(
            sent[0],
            (
                "shellies/shelly1-5BA810/relay/0/command".into(),
                "on".into()
            )
        );
        assert_eq!(sent[1].0, "yttergang/rpc");
        let rpc: serde_json::Value = serde_json::from_str(&sent[1].1).unwrap();
        assert_eq!(rpc["method"], "Light.Set");
        assert_eq!(rpc["params"], serde_json::json!({ "id": 0, "on": true }));
        let rpc: serde_json::Value = serde_json::from_str(&sent[2].1).unwrap();
        assert_eq!(
            rpc["params"],
            serde_json::json!({ "id": 0, "brightness": 70 })
        );
        assert_eq!(sent.len(), 3);
        // By hand too.
        h.request(Request::SetDeviceValue {
            device_id: "shelly:shelly1-5BA810".into(),
            key: "relay/0".into(),
            value: Value::Text("off".into()),
        })
        .unwrap();
        assert_eq!(
            published(&mut h),
            [(
                "shellies/shelly1-5BA810/relay/0/command".into(),
                "off".into()
            )]
        );
        // What can be set: the catalog's writable values, or the mapper's
        // keys the device has.
        let controls = h.snapshot().controls;
        let keys = |id: &str| -> Vec<String> {
            controls
                .get(id)
                .map_or(Vec::new(), |c| c.iter().map(|s| s.key.clone()).collect())
        };
        assert_eq!(keys("shelly:shelly1-5BA810"), ["relay/0"]);
        assert_eq!(
            keys("shelly:shellydimmerg3-dcb4d9c25114"),
            ["light:0.output", "light:0.brightness"]
        );
        assert!(keys("z2m:hall_lamp").contains(&"brightness".to_string()));
        let brightness = &controls["shelly:shellydimmerg3-dcb4d9c25114"][1];
        assert_eq!(
            (brightness.min, brightness.max),
            (Some(0.0), Some(100.0)),
            "from the catalog"
        );
        // A key the mapper doesn't set is refused, and so is a device no
        // mapper is for.
        let e = h
            .request(Request::SetDeviceValue {
                device_id: "shelly:shellydimmerg3-dcb4d9c25114".into(),
                key: "light:0.apower".into(),
                value: Value::Number(1.0),
            })
            .unwrap_err();
        assert!(
            e.contains("its mapper, Shelly Gen2+ (shelly.rhai), sets"),
            "{e}"
        );
        h.mqtt("home/door/contact", b"true");
        let e = h
            .request(Request::SetDeviceValue {
                device_id: "plain:home/door".into(),
                key: "contact".into(),
                value: Value::Bool(false),
            })
            .unwrap_err();
        assert!(
            e.contains("no mapper in scripts/mapper is for plain devices"),
            "{e}"
        );
    }

    #[test]
    fn mappers_are_read_from_their_folder() {
        let dir = std::env::temp_dir().join(format!("smarthome-mappers-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut h = shelly_hub();
        h.watch_mappers(&dir);
        let folder = dir.join(MAPPERS_DIR);
        assert!(folder.join("zigbee2mqtt.rhai").exists() && folder.join("shelly.rhai").exists());
        assert!(
            h.snapshot()
                .automations
                .mappers
                .iter()
                .all(|f| f.error.is_none())
        );
        // A mapper of one's own comes first (files by name).
        std::fs::write(
            folder.join("a_mine.rhai"),
            r#"mapper("Mine", #{ protocol: "shelly", models: ["shelly1"],
                                 command: |d, key, value| publish("mine/" + key, value) });"#,
        )
        .unwrap();
        h.reload_mappers(false);
        h.request(Request::SetDeviceValue {
            device_id: "shelly:shelly1-5BA810".into(),
            key: "relay/0".into(),
            value: Value::Text("on".into()),
        })
        .unwrap();
        assert_eq!(published(&mut h), [("mine/relay/0".into(), "on".into())]);
        // A mistake: reported and logged, its last good version stays.
        std::fs::write(folder.join("a_mine.rhai"), "mapper(").unwrap();
        // (A new modification time, also on coarse file systems.)
        let file = std::fs::File::options()
            .write(true)
            .open(folder.join("a_mine.rhai"))
            .unwrap();
        file.set_modified(SystemTime::now() + std::time::Duration::from_secs(5))
            .unwrap();
        h.reload_mappers(false);
        let files = h.snapshot().automations.mappers;
        let mine = files.iter().find(|f| f.name == "a_mine.rhai").unwrap();
        assert!(
            mine.error
                .as_deref()
                .is_some_and(|e| e.ends_with("(its last good version is used)")),
            "{files:?}"
        );
        assert!(
            h.notifications()
                .iter()
                .any(|n| n.source == "Mappers" && n.level == Level::Error)
        );
        h.request(Request::SetDeviceValue {
            device_id: "shelly:shelly1-5BA810".into(),
            key: "relay/0".into(),
            value: Value::Text("off".into()),
        })
        .unwrap();
        assert_eq!(published(&mut h), [("mine/relay/0".into(), "off".into())]);
        // Without the Zigbee2MQTT file, Zigbee2MQTT devices can't be set.
        std::fs::remove_file(folder.join("zigbee2mqtt.rhai")).unwrap();
        h.reload_mappers(false);
        assert!(!h.snapshot().controls.contains_key("z2m:hall_lamp"));
        let e = h
            .request(Request::SetDeviceValue {
                device_id: "z2m:hall_lamp".into(),
                key: "state".into(),
                value: Value::Text("ON".into()),
            })
            .unwrap_err();
        assert!(e.contains("no mapper"), "{e}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn worked_out_commands_show_their_function_and_last_value() {
        let mut h = lamp_hub();
        let script = r#"
                rule("Light", #{
                    inputs: #{ m: value("Hall/Motion", "occupancy") },
                    when: |i| i.m,
                    send_when_on: [ command("Hall/Lamp", "brightness", |i| if i.m { 100 + 100 } else { 0 }),
                                    publish("x/fixed", "on") ],
                    send_when_off: [ command("Hall/Lamp", "brightness", |i| 1) ],
                });
                trigger("Moved", #{
                    inputs: #{ m: value("Hall/Motion", "occupancy") },
                    send: [ publish("x/moved", |i, old| `m=${i.m}`) ],
                });
                "#;
        h.use_rules(RuleSet::compile(script).unwrap());
        let rule = &h.snapshot().automations.rules[0];
        assert_eq!(
            rule.sends_on[0].code.as_deref(),
            Some("|i| if i.m { 100 + 100 } else { 0 }")
        );
        assert_eq!(
            rule.sends_on[0].label(),
            "Hall/Lamp brightness = (from the script)"
        );
        assert_eq!(rule.sends_on[1].label(), "publish x/fixed on");
        assert_eq!(rule.sends_on[1].code, None);
        assert_eq!(h.rule_states()[0].sent_on, [None, None]);
        h.advance(1_000);
        h.mqtt("zigbee2mqtt/hall_pir", br#"{"occupancy":true}"#);
        published(&mut h);
        let s = &h.rule_states()[0];
        let sent = s.sent_on[0].as_ref().unwrap();
        assert_eq!(
            (sent.value.as_deref(), sent.problem.as_deref()),
            (Some("200"), None)
        );
        assert_eq!(s.sent_on[1].as_ref().unwrap().value.as_deref(), Some("on"));
        assert_eq!(s.sent_off, [None]);
        let t = &h.trigger_states()[0];
        assert_eq!(t.sent[0].as_ref().unwrap().value.as_deref(), Some("m=true"));
        // Paused: worked out, not sent.
        h.request(Request::PauseAutomations { paused: true })
            .unwrap();
        h.mqtt("zigbee2mqtt/hall_pir", br#"{"occupancy":false}"#);
        let sent = h.rule_states()[0].sent_off[0].clone().unwrap();
        assert_eq!(sent.value.as_deref(), Some("1"));
        assert_eq!(sent.problem.as_deref(), Some("paused, not sent"));
        // Kept on a reload of the same rules.
        let before = h.rule_states()[0].sent_on.clone();
        h.use_rules(RuleSet::compile(script).unwrap());
        assert_eq!(h.rule_states()[0].sent_on, before);
    }

    #[test]
    fn trigger_mistakes_are_reported() {
        let err = |text: &str| RuleSet::compile(text).err().unwrap();
        let input = r#"inputs: #{ b: value("D", "k") }"#;
        assert!(err(&format!(r#"trigger("T", #{{ {input} }});"#)).contains("something to do"));
        assert!(
            err(&format!(
                r#"trigger("T", #{{ {input}, on: ["x"], notify: true }});"#
            ))
            .contains("isn't one of its inputs")
        );
        assert!(
            err(&format!(
                r#"trigger("T", #{{ {input}, restart: ["Nope"] }});"#
            ))
            .contains("no rule \"Nope\"")
        );
        assert!(
            err(&format!(
                r#"rule("T", #{{ {input}, when: |i| true }}); trigger("t", #{{ {input}, notify: true }});"#
            ))
            .contains("two rules or triggers")
        );
        // A failing set is shown, and sets nothing.
        let mut h = automated();
        h.use_rules(
            RuleSet::compile(
                r#"variable("n", #{ initial: 0 });
                   trigger("T", #{ inputs: #{ b: value("Door", "battery") },
                                   set: #{ n: |v, i| "text" } });"#,
            )
            .unwrap(),
        );
        h.mqtt("home/door/battery", b"70");
        let state = &h.trigger_states()[0];
        assert_eq!(state.count, 0);
        assert!(
            state.failed.as_ref().unwrap().contains("holds a number"),
            "{state:?}"
        );
        assert_eq!(var(&h, "test.rhai::n"), Value::Number(0.0));
        // A when that fails while an input has no value...
        let failing = r#"trigger("T", #{ inputs: #{ b: value("Door", "battery"), c: value("Door", "x") },
                                        on: ["b"], when: |i, old| i.c && true, notify: "x" });"#;
        h.use_rules(RuleSet::compile(failing).unwrap());
        h.mqtt("home/door/battery", b"71");
        assert!(h.trigger_states()[0].failed.is_some());
        // ...is over once the file is fixed...
        let fixed = failing.replace("i.c && true", "i.c == true");
        h.use_rules(RuleSet::compile(&fixed).unwrap());
        assert_eq!(h.trigger_states()[0].failed, None);
        // ...and once it works (also when its when says no).
        h.use_rules(RuleSet::compile(failing).unwrap());
        h.mqtt("home/door/battery", b"72");
        assert!(h.trigger_states()[0].failed.is_some());
        h.mqtt("home/door/x", b"false");
        h.mqtt("home/door/battery", b"73");
        assert_eq!(h.trigger_states()[0].failed, None);
    }

    fn var(h: &Hub, name: &str) -> Value {
        h.variables()
            .iter()
            .find(|(n, _)| n == name)
            .unwrap()
            .1
            .clone()
    }

    #[test]
    fn rules_set_variables_that_rules_read() {
        let mut h = automated();
        h.mqtt("home/door/contact", b"true");
        h.use_rules(RuleSet::compile(COUNTING).unwrap());
        assert_eq!(var(&h, "opened"), Value::Number(0.0));
        // Each opening counts once (turning on), not closing.
        for _ in 0..2 {
            h.mqtt("home/door/contact", b"false");
            h.mqtt("home/door/contact", b"true");
        }
        assert_eq!(var(&h, "opened"), Value::Number(2.0));
        // The user arms the alarm: the rule reading both follows at once.
        assert_eq!(status(&h, "Often"), RuleStatus::Off);
        assert_eq!(
            h.request(Request::SetVariable {
                name: "alarm".into(),
                value: Value::Bool(true),
                dashboard: false,
            }),
            Ok(Reply::Done("Set alarm to true".into()))
        );
        assert_eq!(status(&h, "Often"), RuleStatus::On);
        assert_eq!(h.notifications()[0].text, "Opened 2.0 times");
        // Values of the wrong type, or unknown variables, are refused.
        assert!(
            h.request(Request::SetVariable {
                name: "alarm".into(),
                value: Value::Number(1.0),
                dashboard: false,
            })
            .unwrap_err()
            .contains("holds true or false")
        );
        assert!(
            h.request(Request::SetVariable {
                name: "nope".into(),
                value: Value::Number(1.0),
                dashboard: false,
            })
            .is_err()
        );
        // The user can reset the counter.
        h.request(Request::SetVariable {
            name: "opened".into(),
            value: Value::Number(0.0),
            dashboard: false,
        })
        .unwrap();
        assert_eq!(status(&h, "Often"), RuleStatus::Off);
        // Reloading keeps the values; a changed type starts from the initial value.
        h.use_rules(RuleSet::compile(COUNTING).unwrap());
        assert_eq!(var(&h, "alarm"), Value::Bool(true));
        h.use_rules(
            RuleSet::compile(&COUNTING.replace("initial: false", "initial: \"x\"")).unwrap(),
        );
        assert_eq!(var(&h, "alarm"), Value::Text("x".into()));
    }

    #[test]
    fn variables_are_saved_and_read_back() {
        let dir = std::env::temp_dir().join(format!("smarthome-vars-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(AUTOMATIONS_DIR)).unwrap();
        std::fs::write(dir.join(AUTOMATIONS_DIR).join("count.rhai"), COUNTING).unwrap();
        let mut h = automated();
        h.watch_automations(&dir);
        h.request(Request::SetVariable {
            name: "opened".into(),
            value: Value::Number(7.0),
            dashboard: false,
        })
        .unwrap();
        let text = std::fs::read_to_string(dir.join(VARIABLES_FILE)).unwrap();
        assert!(text.contains("opened = 7"), "{text}");
        // A new daemon starts from the saved values.
        let mut h = automated();
        h.watch_automations(&dir);
        assert_eq!(var(&h, "opened"), Value::Number(7.0));
        assert_eq!(var(&h, "alarm"), Value::Bool(false));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rules_that_keep_setting_variables_are_stopped() {
        let mut h = automated();
        h.use_rules(
            RuleSet::compile(
                r#"
                variable("x", #{ initial: false, global: true });
                rule("Flip", #{
                    inputs: #{ x: variable("x") },
                    when: |i| !i.x,
                    set_when_on: #{ x: true },
                    set_when_off: #{ x: false },
                });
                "#,
            )
            .unwrap(),
        );
        // Starting up (waiting → on) sets nothing; switching x makes it flip.
        h.request(Request::SetVariable {
            name: "x".into(),
            value: Value::Bool(true),
            dashboard: false,
        })
        .unwrap();
        h.request(Request::SetVariable {
            name: "x".into(),
            value: Value::Bool(false),
            dashboard: false,
        })
        .unwrap();
        let error = h.snapshot().automations.error.unwrap_or_default();
        assert!(error.contains("keep changing variables"), "{error}");
    }

    #[test]
    fn cards_show_values_and_their_widgets_drive_the_rules() {
        let mut h = lamp_hub();
        h.use_rules(
            RuleSet::compile(
                r#"
                enumeration("Mode", ["home", "away"]);
                variable("mode", #{ type: "Mode", initial: "home" });
                variable("guests", #{ initial: false });
                variable("presses", #{ initial: 0 });
                card("Hall", #{
                    location: "Hall",
                    widgets: [
                        toggle("Guests", variable("guests")),
                        selector("Mode", variable("mode")),
                        button("Lamp on", "lamp"),
                        display("Brightness", value("Hall/Lamp", "brightness")),
                        display("Lamp rule", rule_state("Lamp")),
                        display("Status", #{ m: variable("mode"), n: variable("presses") },
                                |i| `${i.m}, pressed ${i.n}`),
                        display("Missing", value("Hall/Nothing", "x")),
                    ],
                });
                rule("Lamp", #{
                    inputs: #{ b: button("lamp") },
                    when: |i| i.b,
                    delay_off: minutes(5),
                    control: [ device("Hall/Lamp", "state", "ON", "OFF") ],
                });
                trigger("Count", #{
                    inputs: #{ b: button("lamp") },
                    set: #{ presses: |v, i| v + 1 },
                });
                "#,
            )
            .unwrap(),
        );
        published(&mut h);
        let texts = |h: &Hub| -> Vec<String> {
            h.card_states()[0]
                .widgets
                .iter()
                .map(|w| w.text.clone().or(w.error.clone()).unwrap_or_default())
                .collect()
        };
        assert_eq!(h.automations.cards[0].id, "Hall");
        let shown = texts(&h);
        assert_eq!(shown[..3], ["off", "home", ""]);
        assert_eq!(shown[4..6], ["off", "home, pressed 0.0"]);
        assert!(shown[6].contains("Nothing"), "{shown:?}");
        assert!(shown[3].starts_with("10"), "{shown:?}");

        // Pressing the button: the rule turns on (and stays on for its
        // delay), the trigger fires once.
        h.request(Request::PressButton {
            button: "test.rhai::lamp".into(),
        })
        .unwrap();
        assert_eq!(
            published(&mut h),
            [(
                "zigbee2mqtt/hall_lamp/set".to_string(),
                r#"{"state":"ON"}"#.to_string()
            )]
        );
        assert_eq!(status(&h, "Lamp"), RuleStatus::On);
        assert_eq!(texts(&h)[4..6], ["on", "home, pressed 1.0"]);
        assert!(
            h.notifications()
                .iter()
                .any(|n| n.source == "Dashboard" && n.text == "Hall: Lamp on pressed")
        );
        assert!(
            h.request(Request::PressButton {
                button: "nope".into()
            })
            .is_err()
        );

        // A toggle sets its variable.
        h.request(Request::SetVariable {
            name: "test.rhai::guests".into(),
            value: Value::Bool(true),
            dashboard: true,
        })
        .unwrap();
        assert_eq!(texts(&h)[0], "on");
        assert!(
            h.notifications()
                .iter()
                .any(|n| n.source == "Dashboard" && n.text.starts_with("guests = true"))
        );
        let snapshot = h.snapshot();
        assert_eq!(snapshot.card_states, h.card_states());
    }

    #[test]
    fn widget_options_shape_what_rooms_show() {
        let mut h = lamp_hub();
        h.use_rules(
            RuleSet::compile(
                r#"
                variable("level", #{ initial: 25, min: 0, max: 100, step: 5 });
                variable("door", #{ initial: true });
                card("Hall", #{
                    widgets: [
                        display("Brightness", value("Hall/Lamp", "brightness"),
                                #{ decimals: 1, unit: "steps", warn: |v| v > 5, alert: |v| v > 50 }),
                        display("Lamp", value("Hall/Lamp", "state"), #{ labels: ["Lit", "Dark"] }),
                        selector("Level", variable("level"), #{ unit: "%" }),
                        toggle("Door", variable("door"), #{ labels: ["Closed", "Open"] }),
                        slider("Slide", variable("level"), #{ unit: "%", decimals: 1, warn: |v| v > 20 }),
                        display("Fails", value("Hall/Lamp", "brightness"), #{ warn: |v| v.nope() }),
                    ],
                });
                "#,
            )
            .unwrap(),
        );
        let state = |h: &Hub, n: usize| h.card_states()[0].widgets[n].clone();
        assert_eq!(state(&h, 0).text.as_deref(), Some("10.0 steps"));
        assert_eq!(state(&h, 0).alarm, Some(automation::Alarm::Warn));
        assert_eq!(state(&h, 1).text.as_deref(), Some("Dark"));
        assert_eq!(state(&h, 2).text.as_deref(), Some("25 %"));
        assert_eq!(state(&h, 3).text.as_deref(), Some("Closed"));
        assert_eq!(state(&h, 4).text.as_deref(), Some("25.0 %"));
        assert_eq!(state(&h, 4).alarm, Some(automation::Alarm::Warn));
        assert!(state(&h, 5).error.unwrap().starts_with("warn:"));
        h.mqtt(
            "zigbee2mqtt/hall_lamp",
            br#"{"state":"ON","brightness":80}"#,
        );
        assert_eq!(state(&h, 0).alarm, Some(automation::Alarm::Alert));
        assert_eq!(state(&h, 1).text.as_deref(), Some("Lit"));
    }

    #[test]
    fn image_widgets_name_files_of_the_images_folder() {
        let dir = std::env::temp_dir().join(format!("smarthome-hub-images-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("weather")).unwrap();
        std::fs::write(dir.join("weather/fair_day.svg"), "<svg/>").unwrap();
        std::fs::write(dir.join("lamp_off.png"), "png").unwrap();
        let mut h = lamp_hub();
        h.use_images(dir.clone());
        h.use_rules(
            RuleSet::compile(
                r#"
                variable("sky", #{ initial: "fair_day" });
                card("Hall", #{
                    widgets: [
                        image("Sky", #{ s: variable("sky") }, |i| `weather/${i.s}`,
                              #{ text: |name| name.split("/")[1], alert: |v| v.contains("snow") }),
                        image("Lamp", #{ s: value("Hall/Lamp", "state") }, |i| `lamp_${i.s.to_lower()}`),
                        image("Plain", variable("sky")),
                    ],
                });
                "#,
            )
            .unwrap(),
        );
        let state = |h: &Hub, n: usize| h.card_states()[0].widgets[n].clone();
        assert_eq!(state(&h, 0).image.as_deref(), Some("weather/fair_day.svg"));
        assert_eq!(state(&h, 0).text.as_deref(), Some("fair_day"));
        assert_eq!(state(&h, 0).alarm, None);
        assert_eq!(state(&h, 1).image.as_deref(), Some("lamp_off.png"));
        assert_eq!(state(&h, 1).text.as_deref(), Some("lamp_off"));
        // Not in the folder: its name, and why, logged once.
        assert_eq!(state(&h, 2).image, None);
        assert_eq!(state(&h, 2).text.as_deref(), Some("fair_day"));
        assert_eq!(
            state(&h, 2).error.as_deref(),
            Some("there is no image images/fair_day.svg or .png")
        );
        let logged = |h: &Hub| {
            h.notifications()
                .iter()
                .filter(|n| n.text.contains("image \"Plain\""))
                .count()
        };
        assert_eq!(logged(&h), 1);
        h.set_variable("test.rhai::sky", Value::Text("heavysnow".into()), false)
            .unwrap();
        assert_eq!(state(&h, 0).image, None);
        assert_eq!(state(&h, 0).text.as_deref(), Some("heavysnow"));
        assert_eq!(state(&h, 0).alarm, Some(automation::Alarm::Alert));
        assert_eq!(logged(&h), 2, "a new mistake is logged again");
        h.mqtt(
            "zigbee2mqtt/hall_lamp",
            br#"{"state":"ON","brightness":80}"#,
        );
        assert_eq!(logged(&h), 2, "not again while it lasts");
        assert!(state(&h, 1).error.unwrap().contains("lamp_on.svg or .png"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn teslamate_cars_are_recognized_and_named() {
        use crate::catalog::DeviceKind;
        let mut h = hub();
        // Retained messages come in any order: the name may come last.
        h.mqtt("teslamate/cars/1/battery_level", b"81");
        h.mqtt("teslamate/cars/1/speed", b"");
        h.mqtt(
            "teslamate/cars/1/location",
            br#"{"latitude": 59.9, "longitude": 10.7}"#,
        );
        h.mqtt("teslamate/cars/1/model", b"Y");
        h.mqtt("teslamate/cars/1/state", b"asleep");
        h.mqtt("teslamate/cars/1/healthy", b"true");
        assert_eq!(h.nodes["teslamate:1"].name, "Tesla 1");
        h.mqtt("teslamate/cars/1/display_name", b"Lyn");
        let car = &h.nodes["teslamate:1"];
        assert_eq!(car.name, "Lyn");
        assert_eq!(car.recognition.kind, DeviceKind::Car);
        assert_eq!(car.info["car"], "Model Y");
        assert_eq!(car.online, Some(true));
        assert_eq!(car.properties["battery_level"].value, Value::Number(81.0));
        assert_eq!(
            car.properties["location.latitude"].value,
            Value::Number(59.9)
        );
        assert!(car.recognition.records("battery_level"));
        assert!(!car.recognition.records("speed"));
        assert!(!car.recognition.records("location.latitude"));
        // A car Tesla can't reach is still logged: online. TeslaMate not
        // able to log it is what makes it offline.
        h.mqtt("teslamate/cars/1/state", b"offline");
        assert_eq!(h.nodes["teslamate:1"].online, Some(true));
        h.mqtt("teslamate/cars/1/healthy", b"false");
        assert_eq!(h.nodes["teslamate:1"].online, Some(false));
    }

    #[test]
    fn location_ids_are_given_chosen_and_kept_while_cards_use_them() {
        let mut h = hub();
        let ok = |h: &mut Hub, r: Request| h.request(r).unwrap();
        let err = |h: &mut Hub, r: Request| h.request(r).unwrap_err();
        let add = |name: &str, id: Option<&str>| Request::AddLocation {
            name: name.into(),
            id: id.map(str::to_string),
            device: None,
        };
        let set_id = |id: &str, new_id: &str| Request::SetLocationId {
            id: id.into(),
            new_id: new_id.into(),
        };
        ok(&mut h, add("Bad 1.etg", None));
        ok(&mut h, add("Hall", Some("hallway")));
        let ids: Vec<&str> = h.locations().iter().map(|l| l.id.as_str()).collect();
        assert_eq!(ids, ["bad_1_etg", "hallway"]);
        assert!(err(&mut h, add("Gang", Some("Hallway"))).contains("Hall already has the ID"));
        assert!(err(&mut h, add("Gang", Some("gang 2"))).contains("letters, digits"));

        // A device in it follows a new ID.
        h.mqtt("home/a/x", b"1");
        ok(
            &mut h,
            Request::AddDevice {
                id: "plain:home/a".into(),
                name: String::new(),
                location: Some("hall".into()),
            },
        );
        assert_eq!(h.devices[0].location.as_deref(), Some("hallway"));
        assert_eq!(
            ok(&mut h, set_id("hallway", "hall")),
            Reply::Done("Hall has the ID hall (was hallway)".into())
        );
        assert_eq!(h.devices[0].location.as_deref(), Some("hall"));
        assert!(err(&mut h, set_id("hall", "bad_1_etg")).contains("already has the ID"));
        assert!(err(&mut h, set_id("nope", "x")).contains("no longer exists"));

        // Not while a card uses it: the script would no longer find it.
        h.use_rules(RuleSet::compile(r#"card("bath", #{ location: "bad_1_etg" });"#).unwrap());
        let e = err(&mut h, set_id("bad_1_etg", "bath1"));
        assert!(
            e.contains("bad_1_etg is used in") && e.contains("change it to bath1 there first"),
            "{e}"
        );
        // Renaming is fine: the card knows it by its ID.
        ok(
            &mut h,
            Request::RenameLocation {
                id: "bad_1_etg".into(),
                new_name: "Bad i første".into(),
            },
        );
        assert_eq!(h.locations()[0].id, "bad_1_etg");
    }

    #[test]
    fn rules_name_devices_by_location_id() {
        let mut h = hub();
        for (topic, location) in [("home/a/x", "Bad 1.etg"), ("home/b/x", "Yttergang")] {
            h.mqtt(topic, b"1");
            let id = format!("plain:{}", &topic[..6]);
            h.request(Request::AddDevice {
                id: id.clone(),
                name: "Motion".into(),
                location: Some(location.into()),
            })
            .unwrap();
        }
        assert_eq!(
            h.resolve_device("bad_1_etg/Motion").unwrap(),
            "plain:home/a"
        );
        assert_eq!(
            h.resolve_device("YTTERGANG/motion").unwrap(),
            "plain:home/b"
        );
        // The location's name says its ID.
        assert_eq!(
            h.resolve_device("Bad 1.etg/Motion").unwrap_err(),
            "No location \"Bad 1.etg\"; its ID is \"bad_1_etg\": write \"bad_1_etg/Motion\""
        );
        assert_eq!(
            h.resolve_device("Motion").unwrap_err(),
            "Several devices are named \"Motion\"; write it as bad_1_etg/Motion, yttergang/Motion"
        );
        assert!(
            h.resolve_device("kitchen/Motion")
                .unwrap_err()
                .contains("No device")
        );

        // A rule naming it keeps the ID from changing, as a card does.
        h.use_rules(
            RuleSet::compile(
                r#"rule("Moving", #{ inputs: #{ m: value("Bad_1_etg/Motion", "x") }, when: |i| i.m == 1 });"#,
            )
            .unwrap(),
        );
        let set_id = |id: &str| Request::SetLocationId {
            id: id.into(),
            new_id: "bath".into(),
        };
        assert!(
            h.request(set_id("bad_1_etg"))
                .unwrap_err()
                .contains("is used in")
        );
        assert!(h.request(set_id("yttergang")).is_ok());
    }
}
