//! Messages between the daemon (which runs the business logic) and frontends.
//!
//! The wire format is one JSON object per line. On connect the daemon sends
//! [`ServerMsg::Hello`]. The client then asks for a [`Request::Snapshot`] and
//! afterwards receives every [`Event`] that changes the state, so it can keep
//! its own copy up to date. Other requests are answered with a
//! [`ServerMsg::Reply`] carrying the request's `id`.

use serde::{Deserialize, Serialize};

use crate::automation::{
    AutomationFile, RuleInfo, RuleState, TriggerInfo, TriggerState, VariableInfo,
};
use crate::battery::{BatteryMonitor, BatteryProfile};
use crate::history::{KeyStats, Sample};
pub use crate::log::Level;
use crate::node::{Node, Property, Value};
use crate::store::{Location, LocationId, SavedDevice};

/// Bumped when messages change incompatibly.
pub const VERSION: u32 = 22;

/// A data source's connection (e.g. to the MQTT broker).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ConnStatus {
    Connecting,
    Connected,
    Disconnected(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ServerMsg {
    Hello {
        version: u32,
    },
    /// A state change; `seq` increases by one per event.
    Event {
        seq: u64,
        event: Event,
    },
    Reply {
        id: u64,
        result: Result<Reply, String>,
    },
}

/// One data source of the daemon.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourceState {
    /// From the config, e.g. "mqtt".
    pub name: String,
    /// The kind of source, e.g. "mqtt".
    pub kind: String,
    /// Where it connects to, e.g. "192.168.1.10:1883".
    pub address: String,
    pub status: ConnStatus,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClientMsg {
    pub id: u64,
    pub request: Request,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Request {
    /// The whole state; events after it follow.
    Snapshot,
    /// Adds a discovered node to My devices. `name` is the friendly name;
    /// empty or the discovered name means none. `location` is the name of
    /// the location to put it in (as typed); one that doesn't exist yet is
    /// created.
    AddDevice {
        id: String,
        name: String,
        #[serde(default)]
        location: Option<String>,
    },
    RenameDevice {
        id: String,
        name: String,
    },
    RemoveDevice {
        id: String,
    },
    /// Puts a device of My devices in a location, or in none.
    SetLocation {
        id: String,
        location: Option<LocationId>,
    },
    /// Adds a location, and puts `device` (of My devices) in it if given.
    AddLocation {
        name: String,
        #[serde(default)]
        device: Option<String>,
    },
    /// Renames a location; its devices stay in it.
    RenameLocation {
        id: LocationId,
        new_name: String,
    },
    /// Removes a location; its devices are left without one.
    RemoveLocation {
        id: LocationId,
    },
    /// Adds a battery monitor, or replaces the one for (`device_id`, `key`)
    /// given in `replace`.
    SetBattery {
        monitor: BatteryMonitor,
        #[serde(default)]
        replace: Option<(String, String)>,
    },
    RemoveBattery {
        device_id: String,
        key: String,
    },
    /// Dismisses a notification, or all of them (`None`).
    DismissNotification {
        id: Option<u64>,
        /// With no `id`: only those at this level or more important (the
        /// ones shown); `None` is all.
        #[serde(default)]
        level: Option<Level>,
    },
    /// Adds the values a device sends that its catalog model doesn't
    /// list to the user's `catalog.toml` (with guessed types).
    AddToModel {
        device_id: String,
    },
    /// Stops (or starts again) the automations sending commands to
    /// devices; rules and triggers go on being worked out and logged.
    PauseAutomations {
        paused: bool,
    },
    /// Sets a device's value by hand (a command to the device).
    SetDeviceValue {
        device_id: String,
        key: String,
        value: Value,
    },
    /// Dismisses an automation's notification for an hour; it comes back
    /// then if the rule is still on.
    SnoozeNotification {
        id: u64,
    },
    /// Sets a variable of the automations (of the type it holds).
    SetVariable {
        name: String,
        value: Value,
    },
    /// Starts a rule's running delay over, or else its reminder.
    RestartTimer {
        rule: String,
    },
    /// Ends a rule's running delay now, or else stops its reminders until
    /// it turns off.
    CancelTimer {
        rule: String,
    },
    History(HistoryQuery),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Reply {
    Snapshot(Box<Snapshot>),
    /// Done; the text says what happened, e.g. "Added Hallway motion".
    Done(String),
    History(Box<HistoryPage>),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    /// The last event included in this snapshot.
    pub seq: u64,
    pub sources: Vec<SourceState>,
    pub message_count: u64,
    pub nodes: Vec<Node>,
    pub devices: Vec<SavedDevice>,
    pub locations: Vec<Location>,
    pub batteries: Vec<BatteryMonitor>,
    pub battery_profiles: BatteryProfiles,
    /// The current level of each battery monitor.
    #[serde(default)]
    pub battery_levels: Vec<BatteryLevel>,
    /// Whether the battery monitor is on (`[batteries] enabled`).
    #[serde(default)]
    pub batteries_enabled: bool,
    /// Notifications for the user, oldest first.
    #[serde(default)]
    pub notifications: Vec<Notification>,
    /// The rules of `automations.rhai`...
    #[serde(default)]
    pub automations: Automations,
    /// ...and their states, in the same order.
    #[serde(default)]
    pub rule_states: Vec<RuleState>,
    /// The states of the triggers, in the order of `automations.triggers`.
    #[serde(default)]
    pub trigger_states: Vec<TriggerState>,
    /// The value of each variable of `automations.variables`, by name.
    #[serde(default)]
    pub variables: Vec<(String, Value)>,
    /// Name of the history backend, `None` when history is off.
    pub history: Option<String>,
    /// The least important notifications the main menu shows at first.
    #[serde(default)]
    pub window_level: Level,
}

/// The automation rules, from the files of the automations folder.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Automations {
    /// The rules of all files, grouped by file (files by name).
    pub rules: Vec<RuleInfo>,
    /// The triggers of all files, likewise.
    #[serde(default)]
    pub triggers: Vec<TriggerInfo>,
    /// The global variables, then each file's own.
    #[serde(default)]
    pub variables: Vec<VariableInfo>,
    /// The `.rhai` files of the folder, by name, with their problems.
    #[serde(default)]
    pub files: Vec<AutomationFile>,
    /// The automations folder, for showing the user.
    pub folder: Option<String>,
    /// A problem with the folder, or with the rules together (e.g. rules
    /// that keep changing variables).
    pub error: Option<String>,
    /// Something to tell the user, e.g. an old file that is no longer read.
    #[serde(default)]
    pub notice: Option<String>,
    /// Commands to devices are not sent (for trying out scripts).
    #[serde(default)]
    pub paused: bool,
}

/// Something the user should know about, shown on the main menu until
/// dismissed (or until it no longer applies).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Notification {
    pub id: u64,
    /// When it was raised (unix ms).
    pub created: i64,
    /// What raised it, e.g. "Battery monitor".
    pub source: String,
    pub text: String,
    /// When what it tells about ended (unix ms), e.g. the rule turned off
    /// or the battery was replaced. It stays until dismissed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<i64>,
    #[serde(default)]
    pub level: Level,
    /// Whether it tells about something that lasts (a rule that is on, a
    /// low battery), and so can end.
    #[serde(default)]
    pub lasting: bool,
}

/// The level of a battery monitor, worked out by the daemon.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BatteryLevel {
    pub device_id: String,
    pub key: String,
    /// The device's current value, if it reported one.
    pub value: Option<f64>,
    /// The level in %, when there is a value and a profile.
    pub percent: Option<f64>,
    /// Why the profile's script couldn't work out the level.
    pub error: Option<String>,
}

/// The battery profiles, from `battery_profiles.rhai`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BatteryProfiles {
    pub profiles: Vec<BatteryProfile>,
    /// Where they are defined, for showing the user.
    pub file: Option<String>,
    /// Why the file couldn't be read; the profiles are then the last good ones.
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Event {
    /// The status of `sources[source]` changed.
    SourceStatus { source: usize, status: ConnStatus },
    /// A new node, or one whose info or recognition changed.
    Node(Box<Node>),
    /// New property values of a known node.
    Values {
        id: String,
        last_seen: i64,
        online: Option<bool>,
        values: Vec<(String, Property)>,
    },
    /// My devices changed.
    Devices(Vec<SavedDevice>),
    /// The locations changed.
    Locations(Vec<Location>),
    /// The battery monitors changed.
    Batteries(Vec<BatteryMonitor>),
    /// The battery profiles file changed.
    BatteryProfiles(BatteryProfiles),
    /// The levels of the battery monitors changed.
    BatteryLevels(Vec<BatteryLevel>),
    /// The notifications changed.
    Notifications(Vec<Notification>),
    /// The automations file changed.
    Automations(Automations),
    /// The states of the rules changed (in the order of the rules).
    RuleStates(Vec<RuleState>),
    /// The states of the triggers changed (in the order of the triggers).
    TriggerStates(Vec<TriggerState>),
    /// The values of the variables changed.
    Variables(Vec<(String, Value)>),
    /// Total messages received from all sources (sent at most about once a second).
    MessageCount(u64),
}

/// The history of a device, for the History screen.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HistoryQuery {
    pub device_id: String,
    /// One value, or `None` for the newest changes of all values.
    pub key: Option<String>,
    /// For one value: how far back, in ms; `None` = everything.
    pub range_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct HistoryPage {
    /// Values that have history: modeled values in model order, then the rest.
    pub keys: Vec<KeyStats>,
    /// The value shown, if it has history (else all values are shown).
    pub key: Option<String>,
    /// Changes, newest first.
    pub rows: Vec<Sample>,
    /// Total changes stored for the device.
    pub total: u64,
    /// For one value: the time span shown (unix ms)...
    pub from_ts: i64,
    pub to_ts: i64,
    /// ...the value in effect at `from_ts`...
    pub start: Option<Sample>,
    /// ...and whether `rows` was cut at the limit.
    pub truncated: bool,
    /// A problem writing history, e.g. a full disk.
    pub error: Option<String>,
}
