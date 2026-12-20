//! The business logic: discovering nodes from the data sources, recognizing
//! them, keeping My devices and recording their value history.
//!
//! The hub is plain synchronous state. The daemon feeds it the sources'
//! events and frontend requests, and sends the [`Event`]s it produces to
//! every frontend. It doesn't know what kind of source data comes from.

use std::collections::BTreeMap;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use crate::automation::{
    self, AutomationFile, FileRules, InputSource, RuleSet, RuleState, RuleStatus, TriggerState,
};
use crate::battery::{self, BatteryMonitor, ProfileSet};
use crate::catalog::Catalog;
use crate::config::LogConfig;
use crate::history::{self, History};
use crate::log::{Level, LogFile};
use crate::node::{Node, Value};
use crate::protocol::{
    Automations, BatteryLevel, BatteryProfiles, Event, HistoryPage, HistoryQuery, Notification,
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
/// How far (in %) a low battery must rise above its notify level before it
/// counts as replaced: a new drop then notifies again. Keeps a level that
/// wobbles around the notify level from notifying over and over.
pub const BATTERY_RECOVERY: f64 = 5.0;
/// Where the automations' variables are kept, next to the config.
pub const VARIABLES_FILE: &str = "variables.toml";
/// Where the rules' and triggers' states are kept across restarts.
pub const STATE_FILE: &str = "automation_state.toml";
/// The automations folder, next to the config: every `.rhai` file in it.
pub const AUTOMATIONS_DIR: &str = "scripts/automation";
/// Where automations were kept before the folder; no longer read.
const OLD_AUTOMATIONS_FILE: &str = "automations.rhai";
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

/// The commands of one rule or trigger that turned or fired: the commands,
/// the device behind it, and its name.
type Outgoing = (
    Vec<Result<automation::Outgoing, String>>,
    Option<String>,
    String,
);

/// A device value as JSON; whole numbers as integers (254, not 254.0).
fn json_value(value: &Value) -> serde_json::Value {
    match value {
        Value::Number(n) if n.fract() == 0.0 && n.abs() < 1e15 => (*n as i64).into(),
        Value::Number(n) => (*n).into(),
        Value::Bool(b) => (*b).into(),
        Value::Text(t) => t.clone().into(),
        Value::Null => serde_json::Value::Null,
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
    sources: Vec<SourceState>,
    nodes: BTreeMap<String, Node>,
    devices: Vec<SavedDevice>,
    locations: Vec<Location>,
    batteries: Vec<BatteryMonitor>,
    profiles: BatteryProfiles,
    /// The profiles, ready to work out levels.
    profile_set: ProfileSet,
    /// The current level of each battery monitor, as last sent.
    levels: Vec<BatteryLevel>,
    /// The battery monitor is on (`[batteries] enabled`); when off, no
    /// levels are worked out and nothing is notified.
    batteries_enabled: bool,
    /// Notifications for the user, oldest first.
    notifications: Vec<Notification>,
    last_notification: u64,
    /// Battery monitors (device ID, key) that are low, with the notification
    /// raised for it (which may have been dismissed since).
    low_batteries: BTreeMap<(String, String), u64>,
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
    /// Added to the clock for rule timers (tests move time forward).
    clock_offset: i64,
    /// Where home is (latitude, longitude), for the sun in `clock()`.
    home: Option<(f64, f64)>,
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
            sources,
            nodes: BTreeMap::new(),
            devices: saved.devices,
            locations: saved.locations,
            batteries: saved.batteries,
            profiles: BatteryProfiles::default(),
            profile_set: ProfileSet::none(),
            levels: Vec::new(),
            batteries_enabled: true,
            notifications: Vec::new(),
            last_notification: 0,
            low_batteries: BTreeMap::new(),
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
            clock_offset: 0,
            home: None,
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
        hub.levels = hub.compute_levels();
        hub
    }

    pub fn nodes(&self) -> &BTreeMap<String, Node> {
        &self.nodes
    }

    pub fn devices(&self) -> &[SavedDevice] {
        &self.devices
    }

    pub fn batteries(&self) -> &[BatteryMonitor] {
        &self.batteries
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
    fn send_command(
        &mut self,
        out: Result<automation::Outgoing, String>,
        cause: Option<&String>,
        who: &str,
    ) {
        let source = automation_source(cause);
        let out = match out {
            Ok(out) => out,
            Err(e) => {
                self.log(Level::Error, &source, format!("{who}: {e}"), false);
                return;
            }
        };
        if self.automations.paused {
            let text = format!("{who}: paused, didn't send {}", out.label());
            self.log(Level::Info, &source, text, false);
            return;
        }
        match self.command_for(&out) {
            Ok(command) => {
                self.outbox.push(command);
                self.log(
                    Level::Debug,
                    &source,
                    format!("{who} sent {}", out.label()),
                    false,
                );
            }
            Err(e) => {
                self.log(Level::Error, &source, format!("{who}: {e}"), false);
            }
        }
    }

    /// Sends the commands of rules or triggers: (commands, cause, who).
    fn send_all(&mut self, outgoing: Vec<Outgoing>) {
        for (commands, cause, who) in outgoing {
            for command in commands {
                self.send_command(command, cause.as_ref(), &who);
            }
        }
    }

    /// The source command for an automation's command.
    fn command_for(&self, out: &automation::Outgoing) -> Result<(usize, SourceCommand), String> {
        match out {
            automation::Outgoing::Device { device, key, value } => {
                let id = self.resolve_device(device)?;
                self.device_command(&id, key, value)
            }
            automation::Outgoing::Publish { topic, payload } => {
                let source = self
                    .sources
                    .iter()
                    .position(|s| s.kind == "mqtt")
                    .ok_or("There is no MQTT source to publish with")?;
                Ok((
                    source,
                    SourceCommand::Publish {
                        topic: topic.clone(),
                        payload: payload.clone().into_bytes(),
                    },
                ))
            }
        }
    }

    /// The command setting `key` of device `id` to `value`: for a
    /// Zigbee2MQTT device, `{"key": value}` to its `/set` topic.
    fn device_command(
        &self,
        id: &str,
        key: &str,
        value: &Value,
    ) -> Result<(usize, SourceCommand), String> {
        let label = self.device_label(id);
        let node = self
            .nodes
            .get(id)
            .ok_or_else(|| format!("{label} hasn't been seen yet"))?;
        if node.protocol != crate::node::Protocol::Zigbee2mqtt {
            return Err(format!(
                "{label} isn't a Zigbee2MQTT device; use publish(topic, payload) for it"
            ));
        }
        if let Some(spec) = node.recognition.model.as_ref().and_then(|m| m.value(key))
            && !spec.access.writable()
        {
            return Err(format!(
                "{key} of {label} can't be set (the catalog says read only)"
            ));
        }
        // The topic the device's values come from, plus /set.
        let base = node
            .properties
            .get(key)
            .map(|p| p.topic.clone())
            .filter(|t| !t.is_empty() && !t.ends_with("/availability"))
            .or_else(|| {
                node.topics
                    .iter()
                    .find(|t| !t.ends_with("/availability"))
                    .cloned()
            })
            .ok_or_else(|| format!("{label} hasn't reported on a topic yet"))?;
        let source = self
            .sources
            .iter()
            .position(|s| s.name == node.source)
            .unwrap_or(0);
        let mut payload = serde_json::Map::new();
        payload.insert(key.to_string(), json_value(value));
        Ok((
            source,
            SourceCommand::Publish {
                topic: format!("{base}/set"),
                payload: serde_json::Value::Object(payload).to_string().into_bytes(),
            },
        ))
    }

    /// Sets a device's value by hand (from the TUI), paused or not.
    fn set_device_value(&mut self, id: &str, key: &str, value: Value) -> Result<String, String> {
        let command = self.device_command(id, key, &value)?;
        self.outbox.push(command);
        let text = format!("{} {key} = {value}, set by hand", self.device_label(id));
        self.log(Level::Debug, "My devices", text, false);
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
        self.emit(Event::Automations(self.automations.clone()));
        let text = if paused {
            "Automations paused: commands to devices aren't sent"
        } else {
            "Automations resumed: commands to devices are sent again"
        };
        self.log(Level::Info, "Automations", text.into(), false);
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
        // Delays and repeats run out with time.
        if !self.rule_set.is_empty() {
            self.update_rules(false);
        }
    }

    /// Where home is, for sunrise and sunset in `clock()`.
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

    /// Moves the rule timers' clock forward, then ticks.
    #[cfg(test)]
    pub(crate) fn advance(&mut self, ms: i64) {
        self.clock_offset += ms;
        self.on_tick();
    }

    /// Reads the battery profiles from `path`, and again whenever it changes.
    /// A missing file is made from the old `battery_profiles.toml` next to it
    /// if there is one, else with some common profiles.
    pub fn watch_profiles(&mut self, path: &Path) {
        if !path.exists() {
            let old = path.with_extension("toml");
            let text = match std::fs::read_to_string(&old) {
                Ok(text) => battery::convert_toml(&text).unwrap_or_else(|e| {
                    eprintln!("Can't convert {}: {e}", old.display());
                    battery::STARTER_PROFILES.to_string()
                }),
                Err(_) => battery::STARTER_PROFILES.to_string(),
            };
            if let Err(e) = std::fs::write(path, text) {
                eprintln!("Can't create {}: {e}", path.display());
            }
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
        let old = dir.join(OLD_AUTOMATIONS_FILE);
        self.automations.notice = old.exists().then(|| {
            format!(
                "{} is no longer read: move it into {}",
                old.display(),
                folder.display()
            )
        });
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
                    self.emit(Event::Automations(self.automations.clone()));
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
        for (name, (path, modified)) in listed {
            let before = self.automation_files.remove(&name);
            let file = match before {
                Some(f) if f.modified == modified && !force => f,
                before => {
                    let good = before.and_then(|f| f.good);
                    match FileRules::load(&path) {
                        Ok(rules) => LoadedFile {
                            modified,
                            good: Some(Arc::new(rules)),
                            error: None,
                        },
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
        self.use_rules(set);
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
        self.adopt_old_names();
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
        self.emit(Event::Automations(self.automations.clone()));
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
    fn set_variable(&mut self, id: &str, value: Value) -> Result<String, String> {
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
        self.log(Level::Debug, "Automations screen", entry, false);
        self.variables_changed();
        self.update_rules(false);
        Ok(message)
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

    /// The device a rule's input means: a device ID, "Location/Name" or a
    /// name only one device of My devices has.
    fn resolve_device(&self, spec: &str) -> Result<String, String> {
        if self.nodes.contains_key(spec) || self.is_selected(spec) {
            return Ok(spec.to_string());
        }
        let named = |name: &str, location: Option<Option<LocationId>>| {
            self.devices
                .iter()
                .filter(|d| d.display_name().eq_ignore_ascii_case(name.trim()))
                .filter(|d| location.is_none_or(|l| d.location == l))
                .map(|d| d.id.clone())
                .collect::<Vec<_>>()
        };
        // "Location/Name", trying each '/' as names may contain one.
        for (i, _) in spec.match_indices('/') {
            let (place, name) = (&spec[..i], &spec[i + 1..]);
            if let Some(location) = self.location(place.trim()) {
                let found = named(name, Some(Some(location.id)));
                if let [id] = found.as_slice() {
                    return Ok(id.clone());
                }
            }
        }
        match named(spec, None).as_slice() {
            [id] => Ok(id.clone()),
            [] => Err(format!("No device \"{spec}\" in My devices")),
            _ => Err(format!(
                "Several devices are named \"{spec}\"; write it as Location/{spec}"
            )),
        }
    }

    /// Works out the state of each rule whose inputs changed (all of them
    /// when `force`), and raises or withdraws their notifications.
    fn update_rules(&mut self, force: bool) {
        let mut force = force;
        let mut reported = self.reported.take();
        for _ in 0..MAX_VARIABLE_ROUNDS {
            let rules_set = self.update_rules_once(force);
            let triggers_set = self.update_triggers(reported.take().as_ref());
            if !rules_set && !triggers_set {
                self.save_state();
                return;
            }
            force = false;
        }
        self.save_state();
        let error = format!(
            "The rules keep changing variables (stopped after {MAX_VARIABLE_ROUNDS} rounds); \
             check rules that set a variable they read"
        );
        eprintln!("{error}");
        self.log(Level::Error, "Automations", error.clone(), false);
        self.automations.error = Some(error);
        self.emit(Event::Automations(self.automations.clone()));
    }

    /// One pass over the rules; true if rules set variables (so the rules
    /// reading them need another pass).
    fn update_rules_once(&mut self, force: bool) -> bool {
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
            if let Some(on) = turned {
                // Its devices and commands, sent once all rules are done.
                outgoing.push((
                    self.rule_set.rule_commands(i, on, &values),
                    causes.get(&key).cloned(),
                    info.name.clone(),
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
    fn update_triggers(&mut self, reported: Option<&(String, Vec<String>)>) -> bool {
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
            });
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
                            info.name.clone(),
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
        if self.trigger_states != states {
            self.trigger_states = states;
            self.emit(Event::TriggerStates(self.trigger_states.clone()));
        }
        self.log_all(entries);
        self.send_all(outgoing);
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
            InputSource::Clock => None,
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
            .and_then(|d| self.location_label(d.location));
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

    /// States kept under a rule's or trigger's name from before names were
    /// per file (`Light`, now `yttergang_lys/Light`) go on under its key,
    /// when only one file has that name.
    fn adopt_old_names(&mut self) {
        fn adopt<'a>(
            names: &mut [&mut String],
            infos: impl Iterator<Item = (&'a String, &'a String)> + Clone,
        ) {
            let keys: Vec<String> = names.iter().map(|n| n.to_string()).collect();
            for name in names.iter_mut() {
                if infos.clone().any(|(key, _)| key == &**name) {
                    continue;
                }
                let found: Vec<&String> = infos
                    .clone()
                    .filter(|(_, short)| short == &&**name)
                    .map(|(key, _)| key)
                    .collect();
                if let [key] = found.as_slice()
                    && !keys.contains(key)
                {
                    **name = (*key).clone();
                }
            }
        }
        let rules = self.automations.rules.iter().map(|r| (&r.name, &r.short));
        let mut names: Vec<&mut String> =
            self.rule_states.iter_mut().map(|s| &mut s.name).collect();
        adopt(&mut names, rules);
        let triggers = self
            .automations
            .triggers
            .iter()
            .map(|t| (&t.name, &t.short));
        let mut names: Vec<&mut String> = self
            .trigger_states
            .iter_mut()
            .map(|s| &mut s.name)
            .collect();
        adopt(&mut names, triggers);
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

    pub fn battery_levels(&self) -> &[BatteryLevel] {
        &self.levels
    }

    /// Turns the battery monitor on or off (from the config).
    pub fn use_batteries(&mut self, enabled: bool) {
        self.batteries_enabled = enabled;
        self.update_levels();
    }

    /// The level of each battery monitor, by its profile (none while the
    /// battery monitor is off).
    fn compute_levels(&self) -> Vec<BatteryLevel> {
        if !self.batteries_enabled {
            return Vec::new();
        }
        self.batteries
            .iter()
            .map(|m| {
                let value = self
                    .nodes
                    .get(&m.device_id)
                    .and_then(|n| battery::value_of(n, &m.key));
                let (percent, error) =
                    match value.and_then(|v| self.profile_set.percent(&m.profile, v)) {
                        Some(Ok(p)) => (Some(p), None),
                        Some(Err(e)) => (None, Some(e)),
                        None => (None, None),
                    };
                BatteryLevel {
                    device_id: m.device_id.clone(),
                    key: m.key.clone(),
                    value,
                    percent,
                    error,
                }
            })
            .collect()
    }

    /// Works out the levels again, and tells the frontends if they changed.
    fn update_levels(&mut self) {
        let levels = self.compute_levels();
        if levels != self.levels {
            self.levels = levels.clone();
            self.emit(Event::BatteryLevels(levels));
        }
        self.check_low_batteries();
    }

    pub fn notifications(&self) -> &[Notification] {
        &self.notifications
    }

    /// Raises a notification for each monitor that fell below its notify
    /// level, and withdraws it once the battery is back up (replaced).
    fn check_low_batteries(&mut self) {
        let mut raise = Vec::new();
        let mut withdraw = Vec::new();
        let mut low = BTreeMap::new();
        for (monitor, level) in self.batteries.iter().zip(&self.levels) {
            let Some(below) = monitor.notify_below else {
                continue;
            };
            let id = (monitor.device_id.clone(), monitor.key.clone());
            match (self.low_batteries.get(&id), level.percent) {
                // Back up: replaced or recharged.
                (Some(&n), Some(p)) if p >= below + BATTERY_RECOVERY => withdraw.push(n),
                // Still low (or no level right now).
                (Some(&n), _) => {
                    low.insert(id, n);
                }
                (None, Some(p)) if p < below => raise.push((id, monitor, p, below)),
                (None, _) => {}
            }
        }
        // Monitors that were removed or no longer notify.
        for (id, n) in &self.low_batteries {
            if !low.contains_key(id) && !raise.iter().any(|(r, ..)| r == id) {
                withdraw.push(*n);
            }
        }
        withdraw.dedup();
        let raise: Vec<_> = raise
            .into_iter()
            .map(|(id, monitor, percent, below)| {
                let device = self.devices.iter().find(|d| d.id == monitor.device_id);
                let mut text = format!("Battery low: {}", self.device_name(&monitor.device_id));
                if let Some(location) = self.location_label(device.and_then(|d| d.location)) {
                    text.push_str(&format!(" in {location}"));
                }
                text.push_str(&format!(
                    " is at {percent:.0} % ({}, notify below {} %)",
                    monitor.key,
                    crate::node::Value::Number(below)
                ));
                (id, text)
            })
            .collect();
        // They stay (the window is a log), marked as ended.
        let mut changed = self.end_notifications(&withdraw);
        for (id, text) in raise {
            let n = self
                .log(Level::Warn, "Battery monitor", text, true)
                .unwrap_or(0);
            low.insert(id, n);
            changed = true;
        }
        self.low_batteries = low;
        if changed {
            self.notifications_dirty = true;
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
    fn dismiss_notification(
        &mut self,
        id: Option<u64>,
        level: Option<Level>,
    ) -> Result<String, String> {
        match id {
            Some(id) => {
                if self.remove_notifications(|n| n.id == id) == 0 {
                    return Err("That notification is gone already".into());
                }
                Ok("Dismissed the notification".into())
            }
            None => {
                let level = level.unwrap_or(Level::Trace);
                match self.remove_notifications(|n| n.level <= level) {
                    0 => Err("There are no notifications".into()),
                    _ => Ok("Dismissed all notifications".into()),
                }
            }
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
                }
            }
            SourceEvent::Received(updates) => {
                self.message_count += 1;
                for update in updates {
                    self.apply(source, update);
                }
            }
        }
    }

    /// Merges what a source says about a device into its node.
    fn apply(&mut self, source: usize, update: NodeUpdate) {
        let now = history::now_ms();
        let recording = self.history.is_some() && self.is_selected(&update.id);
        let is_new = !self.nodes.contains_key(&update.id);
        let source_name = self.sources.get(source).map_or("", |s| s.name.as_str());
        let node = self
            .nodes
            .entry(update.id.clone())
            .or_insert_with(|| Node::new(update.id, update.name, update.protocol));
        node.source = source_name.to_string();
        let before = (node.recognition.clone(), node.info.clone());
        let new_origin = match &update.origin {
            Some(origin) => {
                node.last_seen = now;
                node.topics.insert(origin.clone())
            }
            None => false,
        };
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
        if self.batteries.iter().any(|b| b.device_id == id) {
            self.update_levels();
        }
        if !self.rule_set.is_empty() {
            let keys = update.values.iter().map(|(k, _)| k.clone()).collect();
            self.reported = Some((id.clone(), keys));
            self.update_rules(false);
        }
        // My devices remember the source they come from (filled in for
        // devices saved before sources were, or when it was renamed).
        if let Some(device) = self.devices.iter_mut().find(|d| d.id == id)
            && device.source != source
            && !source.is_empty()
        {
            device.source = source;
            let note = self.devices_changed(String::new()).unwrap_or_default();
            if !note.is_empty() {
                eprintln!("Recording the source of {id}{note}");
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

    pub fn request(&mut self, request: Request) -> Result<Reply, String> {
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
            Request::AddLocation { name, device } => {
                self.add_location(&name, device.as_deref()).map(Reply::Done)
            }
            Request::RenameLocation { id, new_name } => {
                self.rename_location(id, &new_name).map(Reply::Done)
            }
            Request::RemoveLocation { id } => self.remove_location(id).map(Reply::Done),
            Request::SetBattery { monitor, replace } => {
                self.set_battery(monitor, replace).map(Reply::Done)
            }
            Request::RemoveBattery { device_id, key } => {
                self.remove_battery(&device_id, &key).map(Reply::Done)
            }
            Request::DismissNotification { id, level } => {
                self.dismiss_notification(id, level).map(Reply::Done)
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
            Request::SetVariable { name, value } => {
                self.set_variable(&name, value).map(Reply::Done)
            }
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
            batteries: self.batteries.clone(),
            battery_profiles: self.profiles.clone(),
            battery_levels: self.levels.clone(),
            batteries_enabled: self.batteries_enabled,
            notifications: self.notifications.clone(),
            automations: self.automations.clone(),
            rule_states: self.rule_states.clone(),
            trigger_states: self.trigger_states.clone(),
            variables: self.variables.clone(),
            history: self.history.as_ref().map(|h| h.backend_name().to_string()),
            window_level: self.window_level,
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
                    let id = store::next_location_id(&self.locations);
                    (Some(Location { id, name }), true)
                }
            },
            None => (None, false),
        };
        let location_id = location.as_ref().map(|l| l.id);
        self.check_name_free(id, device.display_name(), location_id)?;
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
            Some(d) => (d.name.clone(), d.location),
            None => return Err("The device is not in My devices".into()),
        };
        let friendly = Self::friendly_name(&discovered, name)?;
        let new_name = friendly.as_deref().unwrap_or(&discovered);
        self.check_name_free(id, new_name, location)?;
        let device = self.devices.iter_mut().find(|d| d.id == id).unwrap();
        device.friendly_name = friendly;
        let message = format!("Renamed to {}", device.display_name());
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
        let before = self.batteries.len();
        self.batteries.retain(|b| b.device_id != id);
        if self.batteries.len() != before {
            self.emit(Event::Batteries(self.batteries.clone()));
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

    fn set_battery(
        &mut self,
        monitor: BatteryMonitor,
        replace: Option<(String, String)>,
    ) -> Result<String, String> {
        let monitor = BatteryMonitor {
            key: monitor.key.trim().to_string(),
            ..monitor
        };
        monitor.validate()?;
        if !self.is_selected(&monitor.device_id) {
            return Err("Only devices in My devices can be monitored".into());
        }
        let profile =
            battery::find(&self.profiles.profiles, &monitor.profile).ok_or_else(|| {
                format!(
                    "There is no battery profile named \"{}\"",
                    monitor.profile.trim()
                )
            })?;
        let monitor = BatteryMonitor {
            profile: profile.name.clone(),
            ..monitor
        };
        let same = |b: &BatteryMonitor, (id, key): (&str, &str)| b.device_id == id && b.key == key;
        let replacing = match &replace {
            Some((id, key)) => Some(
                self.batteries
                    .iter()
                    .position(|b| same(b, (id, key)))
                    .ok_or("That battery monitor no longer exists")?,
            ),
            None => None,
        };
        let taken = self
            .batteries
            .iter()
            .enumerate()
            .any(|(i, b)| Some(i) != replacing && same(b, (&monitor.device_id, &monitor.key)));
        if taken {
            return Err(format!(
                "{} {} is already monitored",
                self.device_name(&monitor.device_id),
                monitor.key
            ));
        }
        let what = format!("{} {}", self.device_name(&monitor.device_id), monitor.key);
        let message = match replacing {
            Some(i) => {
                self.batteries[i] = monitor;
                format!("Changed the battery monitor of {what}")
            }
            None => {
                self.batteries.push(monitor);
                format!("Monitoring the battery of {what}")
            }
        };
        self.batteries_changed(message)
    }

    fn remove_battery(&mut self, device_id: &str, key: &str) -> Result<String, String> {
        let i = self
            .batteries
            .iter()
            .position(|b| b.device_id == device_id && b.key == key)
            .ok_or("That battery monitor no longer exists")?;
        self.batteries.remove(i);
        let message = format!("Stopped monitoring {} {key}", self.device_name(device_id));
        self.batteries_changed(message)
    }

    /// Saves and tells the frontends that the battery monitors changed.
    fn batteries_changed(&mut self, message: String) -> Result<String, String> {
        self.emit(Event::Batteries(self.batteries.clone()));
        self.update_levels();
        Ok(self.save(message))
    }

    /// Within a location, device names must be unique (ignoring case).
    /// Devices without a location may share names.
    fn check_name_free(
        &self,
        id: &str,
        name: &str,
        location: Option<LocationId>,
    ) -> Result<(), String> {
        let Some(location) = location else {
            return Ok(());
        };
        let taken = self.devices.iter().any(|d| {
            d.id != id
                && d.location == Some(location)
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

    fn location_by_id(&self, id: LocationId) -> Result<&Location, String> {
        self.locations
            .iter()
            .find(|l| l.id == id)
            .ok_or_else(|| "That location no longer exists".into())
    }

    /// The name of a location, if it exists.
    fn location_label(&self, id: Option<LocationId>) -> Option<String> {
        let id = id?;
        self.locations
            .iter()
            .find(|l| l.id == id)
            .map(|l| l.name.clone())
    }

    fn set_location(&mut self, id: &str, location: Option<LocationId>) -> Result<String, String> {
        let label = match location {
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
        self.check_name_free(id, &name, location)?;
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
    fn location_name(&self, name: &str, except: Option<LocationId>) -> Result<String, String> {
        let name = name.trim();
        if name.is_empty() {
            return Err("A location needs a name".into());
        }
        if name.chars().count() > MAX_NAME_LEN {
            return Err(format!("Names can be at most {MAX_NAME_LEN} characters"));
        }
        if let Some(other) = self.location(name)
            && Some(other.id) != except
        {
            return Err(format!("There already is a location \"{}\"", other.name));
        }
        Ok(name.to_string())
    }

    /// Adds a location, and puts `device` in it if given.
    fn add_location(&mut self, name: &str, device: Option<&str>) -> Result<String, String> {
        let name = self.location_name(name, None)?;
        if let Some(device) = device
            && !self.is_selected(device)
        {
            return Err("The device is not in My devices".into());
        }
        let id = store::next_location_id(&self.locations);
        self.locations.push(Location {
            id,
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

    /// Renames a location. Its devices refer to it by ID, so they stay in it.
    fn rename_location(&mut self, id: LocationId, new_name: &str) -> Result<String, String> {
        let old = self.location_by_id(id)?.name.clone();
        let new_name = self.location_name(new_name, Some(id))?;
        self.locations.iter_mut().find(|l| l.id == id).unwrap().name = new_name.clone();
        self.locations_changed(format!("Renamed {old} to {new_name}"))
    }

    fn remove_location(&mut self, id: LocationId) -> Result<String, String> {
        let old = self.location_by_id(id)?.name.clone();
        self.locations.retain(|l| l.id != id);
        let mut moved = 0;
        for device in &mut self.devices {
            if device.location == Some(id) {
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
            batteries: self.batteries.clone(),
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
                    let to = history::now_ms();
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
                None => history.recent(&q.device_id, HISTORY_ROWS)?,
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
mod tests {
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
        assert_eq!(store::load(&store).unwrap().devices, h.devices);

        rename(&mut h, "plain:home/a", "hallway").unwrap();
        assert_eq!(h.devices[0].display_name(), "hallway");
        rename(&mut h, "plain:home/a", "").unwrap();
        assert_eq!(h.devices[0].friendly_name, None);

        h.request(Request::RemoveDevice {
            id: "plain:home/a".into(),
        })
        .unwrap();
        assert_eq!(store::load(&store).unwrap().devices.len(), 1);
        let events = h.take_events();
        assert!(matches!(&events.last().unwrap().1, Event::Devices(d) if d.len() == 1));
        let _ = std::fs::remove_file(store);
    }

    /// The ID of the location named `name`.
    fn loc(h: &Hub, name: &str) -> LocationId {
        h.location(name).unwrap().id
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
                .map(|l| (l.id, l.name.as_str()))
                .collect::<Vec<_>>(),
            [(1, "Kitchen"), (2, "Garage")]
        );
        assert!(err(&mut h, add("kitchen")).contains("already"));
        assert!(err(&mut h, add("  ")).contains("needs a name"));

        // Devices refer to their location by ID.
        assert_eq!(
            ok(&mut h, set("plain:home/a", Some(1))),
            Reply::Done("home/a is in Kitchen".into())
        );
        ok(&mut h, set("plain:home/b", Some(1)));
        assert_eq!(h.devices[0].location, Some(1));
        assert!(err(&mut h, set("plain:home/a", Some(9))).contains("no longer exists"));
        assert!(err(&mut h, set("plain:nope", None)).contains("not in My devices"));

        // A new location can be made for a device in one go.
        let r = ok(
            &mut h,
            Request::AddLocation {
                name: "Attic".into(),
                device: Some("plain:home/c".into()),
            },
        );
        assert_eq!(r, Reply::Done("home/c is in the new location Attic".into()));
        assert_eq!(h.devices[2].location, Some(3));
        let r = Request::AddLocation {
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
                id: 1,
                new_name: "Kitchen & dining".into(),
            },
        );
        assert_eq!(h.devices[1].location, Some(1));
        assert_eq!(h.location_label(Some(1)).unwrap(), "Kitchen & dining");
        assert!(
            !h.take_events()
                .iter()
                .any(|(_, e)| matches!(e, Event::Devices(_))),
            "devices didn't change"
        );
        let r = Request::RenameLocation {
            id: 2,
            new_name: "kitchen & DINING".into(),
        };
        assert!(err(&mut h, r).contains("already"));
        ok(
            &mut h,
            Request::RenameLocation {
                id: 2,
                new_name: "garage".into(),
            },
        );
        let r = Request::RenameLocation {
            id: 9,
            new_name: "x".into(),
        };
        assert!(err(&mut h, r).contains("no longer exists"));

        let saved = store::load(&store).unwrap();
        assert_eq!(saved.locations, h.locations());
        assert_eq!(saved.devices[0].location, Some(1));

        // Removing a location leaves its devices without one.
        let reply = ok(&mut h, Request::RemoveLocation { id: 1 });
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
        // IDs aren't reused for new locations while higher ones exist.
        ok(&mut h, add("Cellar"));
        assert_eq!(loc(&h, "cellar"), 4);
        let garage = loc(&h, "garage");
        ok(&mut h, set("plain:home/a", Some(garage)));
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
        req(&mut h, set("plain:home/a", kitchen)).unwrap();
        req(&mut h, set("plain:home/b", hall)).unwrap();
        // A second "Lamp" in the Kitchen is refused, whatever the case.
        let e = req(&mut h, set("plain:home/c", kitchen)).unwrap_err();
        assert_eq!(e, "There already is a device named \"Lamp\" in Kitchen");
        assert_eq!(h.devices[2].location, None);
        req(&mut h, rename("plain:home/c", "Spot")).unwrap();
        req(&mut h, set("plain:home/c", kitchen)).unwrap();
        // Renaming into a name used in its location is refused too.
        assert!(
            req(&mut h, rename("plain:home/c", "LAMP"))
                .unwrap_err()
                .contains("in Kitchen")
        );
        assert_eq!(h.devices[2].display_name(), "Spot");
        // ...but a device can keep (or recase) its own name.
        req(&mut h, rename("plain:home/a", "lamp")).unwrap();
        req(&mut h, set("plain:home/a", kitchen)).unwrap();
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
    fn battery_monitors_are_checked_and_follow_their_device() {
        let mut h = hub();
        h.set_profiles(ProfileSet::compile(battery::STARTER_PROFILES).unwrap());
        h.mqtt("home/a/battery", b"80");
        h.mqtt("home/b/voltage", b"2900");
        let monitor = |id: &str, key: &str, profile: &str| BatteryMonitor {
            device_id: id.into(),
            key: key.into(),
            profile: profile.into(),
            notify_below: None,
        };
        let set = |h: &mut Hub, m: BatteryMonitor, replace: Option<(&str, &str)>| {
            h.request(Request::SetBattery {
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
        assert_eq!(
            r,
            Reply::Done("Monitoring the battery of Remote battery".into())
        );
        assert_eq!(h.batteries()[0].profile, "Percent");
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
        assert_eq!(h.batteries().len(), 2);
        assert_eq!(h.batteries()[1].profile, "CR2450 (mV)");
        // Removing a device removes its monitors; removing a monitor works.
        h.request(Request::RemoveDevice {
            id: "plain:home/a".into(),
        })
        .unwrap();
        assert_eq!(h.batteries().len(), 1);
        let r = h
            .request(Request::RemoveBattery {
                device_id: "plain:home/b".into(),
                key: "voltage".into(),
            })
            .unwrap();
        assert_eq!(r, Reply::Done("Stopped monitoring Sensor voltage".into()));
        assert!(h.batteries().is_empty());
        assert!(
            h.take_events()
                .iter()
                .any(|(_, e)| matches!(e, Event::Batteries(_)))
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
        // An old battery_profiles.toml next to it is converted.
        std::fs::remove_file(&path).unwrap();
        let old = path.with_extension("toml");
        std::fs::write(
            &old,
            "[[profile]]\nname = \"Mine\"\nmin = 2500\nmax = 3100\n",
        )
        .unwrap();
        let mut h = hub();
        h.watch_profiles(&path);
        let profiles = &h.battery_profiles().profiles;
        assert_eq!(profiles.len(), 1);
        assert_eq!(profiles[0].range().unwrap(), "2500 – 3100");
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
        let monitor = |profile: &str| BatteryMonitor {
            device_id: "plain:home/b".into(),
            key: "voltage".into(),
            profile: profile.into(),
            notify_below: None,
        };
        h.request(Request::SetBattery {
            monitor: monitor("Curve"),
            replace: None,
        })
        .unwrap();
        let level = |h: &Hub| h.battery_levels()[0].clone();
        assert_eq!(level(&h).value, Some(2700.0));
        assert_eq!(level(&h).percent, Some(30.0));
        // A new value gives a new level, sent to the frontends.
        h.take_events();
        h.mqtt("home/b/voltage", b"2950");
        assert_eq!(level(&h).percent, Some(80.0));
        assert!(
            h.take_events()
                .iter()
                .any(|(_, e)| matches!(e, Event::BatteryLevels(l) if l[0].percent == Some(80.0)))
        );
        assert_eq!(h.snapshot().battery_levels, h.battery_levels());
        // A script that fails says why.
        h.request(Request::SetBattery {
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
        assert!(h.battery_levels().is_empty());
    }

    #[test]
    fn low_batteries_notify_until_replaced() {
        let mut h = hub();
        h.set_profiles(ProfileSet::compile(battery::STARTER_PROFILES).unwrap());
        h.mqtt("home/b/battery", b"50");
        h.request(Request::AddLocation {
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
            let replace = (!h.batteries().is_empty())
                .then(|| ("plain:home/b".to_string(), "battery".to_string()));
            h.request(Request::SetBattery {
                monitor: BatteryMonitor {
                    device_id: "plain:home/b".into(),
                    key: "battery".into(),
                    profile: "Percent".into(),
                    notify_below,
                },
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
            .request(Request::DismissNotification {
                id: Some(id),
                level: None,
            })
            .unwrap();
        assert_eq!(r, Reply::Done("Dismissed the notification".into()));
        h.mqtt("home/b/battery", b"8");
        assert!(open(&h).is_empty());
        assert!(
            h.request(Request::DismissNotification {
                id: Some(id),
                level: None,
            })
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
        h.request(Request::RemoveBattery {
            device_id: "plain:home/b".into(),
            key: "battery".into(),
        })
        .unwrap();
        assert!(open(&h).is_empty());
        // The ended ones stay until dismissed.
        assert!(!h.notifications().is_empty());
        let r = h.request(Request::DismissNotification {
            id: None,
            level: None,
        });
        assert_eq!(r, Ok(Reply::Done("Dismissed all notifications".into())));
        let r = h.request(Request::DismissNotification {
            id: None,
            level: None,
        });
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
        h.request(Request::DismissNotification {
            id: Some(id),
            level: None,
        })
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
        h.set_variable("motion", Value::Bool(true)).unwrap();
        h.set_variable("motion", Value::Bool(false)).unwrap();
        assert_eq!(status(&h, "Light"), RuleStatus::On, "its delay_off runs");
        assert_eq!(h.trigger_states()[0].count, 2);
        drop(h);
        let text = std::fs::read_to_string(dir.join(STATE_FILE)).unwrap();
        assert!(
            text.contains("[[rule]]") && text.contains("until"),
            "{text}"
        );
        // Kept by a version from before names were per file: under the
        // plain names. They carry over.
        assert!(text.contains(r#"name = "light/Light""#), "{text}");
        let old = text
            .replace(r#"name = "light/Light""#, r#"name = "Light""#)
            .replace(r#"name = "light/Count""#, r#"name = "Count""#);
        std::fs::write(dir.join(STATE_FILE), old).unwrap();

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
        h.set_variable("motion", Value::Bool(true)).unwrap();
        h.set_variable("motion", Value::Bool(false)).unwrap();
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
        // An old single file is no longer read, and says so.
        std::fs::write(dir.join("automations.rhai"), FREEZER).unwrap();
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
        assert!(
            snapshot
                .automations
                .notice
                .unwrap()
                .contains("no longer read"),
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
        h.request(Request::DismissNotification {
            id: None,
            level: None,
        })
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
        assert_eq!(open(&h).len(), 1);
        // And for delay_off: cancelling turns it off at once.
        h.mqtt("home/freezer/temperature", b"-18");
        assert_eq!(status(&h, "Warm"), RuleStatus::On);
        assert_eq!(
            reset(&mut h, true),
            Ok(Reply::Done("Ended the delay of test/Warm".into()))
        );
        assert_eq!(status(&h, "Warm"), RuleStatus::Off);
        assert!(open(&h).is_empty());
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
        h.request(Request::DismissNotification {
            id: None,
            level: None,
        })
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
        })
        .unwrap();
        h.request(Request::SetVariable {
            name: "test.rhai::on".into(),
            value: Value::Bool(true),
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
        // D on the main menu at "info": the debug entries stay.
        h.request(Request::DismissNotification {
            id: None,
            level: Some(Level::Info),
        })
        .unwrap();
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
            })
            .unwrap_err()
            .contains("holds true or false")
        );
        assert!(
            h.request(Request::SetVariable {
                name: "nope".into(),
                value: Value::Number(1.0),
            })
            .is_err()
        );
        // The user can reset the counter.
        h.request(Request::SetVariable {
            name: "opened".into(),
            value: Value::Number(0.0),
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
        })
        .unwrap();
        h.request(Request::SetVariable {
            name: "x".into(),
            value: Value::Bool(false),
        })
        .unwrap();
        let error = h.snapshot().automations.error.unwrap_or_default();
        assert!(error.contains("keep changing variables"), "{error}");
    }
}
