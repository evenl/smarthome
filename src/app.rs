//! The TUI's state and keyboard/mouse handling.
//!
//! The app holds a copy of the daemon's state (nodes, My devices, data
//! sources), kept up to date by the daemon's events. Changes and history
//! queries go to the daemon as requests: they are queued in `outbox`, and
//! the answers come back through [`App::on_daemon`].

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Position, Rect};

use crate::automation::{InputSource, RuleState, TriggerState};
use crate::battery::{self, BatteryProfile};
use crate::client::ClientEvent;
use crate::history::{KeyStats, Sample};
use crate::hub::MAX_NAME_LEN;
use crate::log::Level;
use crate::monitor::{self, Condition, Monitor, MonitorKind};
use crate::node::{Node, Value};
pub use crate::protocol::ConnStatus;
use crate::protocol::{
    Automations, BatteryProfiles, ClientMsg, Event, HistoryPage, HistoryQuery, MonitorState,
    Notification, Reply, Request, ServerMsg, Snapshot, SourceState,
};
use crate::store::{Location, LocationId, SavedDevice};

/// How long a trigger that fired stands out on the Automations screen.
const TRIGGER_HIGHLIGHT: std::time::Duration = std::time::Duration::from_secs(5);

/// The values of a device that can be set by hand, and the one selected.
#[derive(Debug, Clone, PartialEq)]
pub struct DeviceControl {
    pub device_id: String,
    pub index: usize,
    /// The value being typed (or chosen, for a list of values).
    pub input: Option<String>,
}

/// A row of the Automations rule box: a file (by its index in
/// [`App::automation_files`]), or a rule or trigger (by its index in
/// `automations.rules` or `.triggers`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutomationEntry {
    File(usize),
    Rule(usize),
    Trigger(usize),
}

/// Where the TUI remembers things, next to the config.
pub const UI_STATE_FILE: &str = "tui_state.toml";

/// What the TUI remembers between runs (`tui_state.toml`).
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct UiState {
    /// The automations files collapsed in the rule box.
    #[serde(default)]
    pub collapsed: std::collections::BTreeSet<String>,
    /// The groups collapsed in the variable box: file names, and
    /// [`GLOBAL_GROUP`].
    #[serde(default)]
    pub collapsed_variables: std::collections::BTreeSet<String>,
    /// The levels shown in the notifications panel; `None`: from error to
    /// the daemon's `window_level`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notification_levels: Option<std::collections::BTreeSet<Level>>,
    /// The notification sources hidden, by kind (e.g. `Automation` for
    /// `Automation · Hall/Motion`).
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub hidden_sources: std::collections::BTreeSet<String>,
}

/// A row of the notification filter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FilterRow {
    Level(Level),
    /// A kind of source, e.g. `Automation` or `Monitor`.
    Source(String),
}

/// The kind of a notification's source: the part before ` · ` (e.g.
/// `Automation` for `Automation · Hall/Motion`).
pub fn source_kind(source: &str) -> &str {
    source.split(" · ").next().unwrap_or(source)
}

/// The variable box's group of global variables.
pub const GLOBAL_GROUP: &str = "Global";

/// A row of the variable box: a group (by its index in
/// [`App::variable_groups`]) or a variable (by its index in
/// `automations.variables`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VariableEntry {
    Group(usize),
    Variable(usize),
}

impl UiState {
    /// Reads `path`; nothing remembered if it's missing or broken.
    pub fn load(path: &std::path::Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|t| toml::from_str(&t).ok())
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    MainMenu,
    /// The Configuration menu: Available devices, My devices, Locations.
    Configuration,
    Available,
    MyDevices,
    Locations,
    Monitors,
    History,
    Automations,
    /// The cards of the automations, with their widgets.
    Dashboard,
}

/// Time ranges of the graph: label and length in ms (`None` = everything).
pub const RANGES: [(&str, Option<i64>); 9] = [
    ("1h", Some(HOUR)),
    ("2h", Some(2 * HOUR)),
    ("6h", Some(6 * HOUR)),
    ("12h", Some(12 * HOUR)),
    ("24h", Some(24 * HOUR)),
    ("2d", Some(48 * HOUR)),
    ("7d", Some(7 * 24 * HOUR)),
    ("30d", Some(30 * 24 * HOUR)),
    ("all", None),
];
const HOUR: i64 = 3_600_000;
/// The range used until the user picks one: 24h.
pub const DEFAULT_RANGE: usize = 4;

/// The columns the My devices list can be sorted by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortColumn {
    Name,
    Location,
    Type,
    Vendor,
}

impl SortColumn {
    pub const ALL: [SortColumn; 4] = [
        SortColumn::Name,
        SortColumn::Location,
        SortColumn::Type,
        SortColumn::Vendor,
    ];

    pub fn label(self) -> &'static str {
        match self {
            SortColumn::Name => "Name",
            SortColumn::Location => "Location",
            SortColumn::Type => "Type",
            SortColumn::Vendor => "Vendor",
        }
    }

    fn next(self) -> Self {
        let i = Self::ALL.iter().position(|&c| c == self).unwrap();
        Self::ALL[(i + 1) % Self::ALL.len()]
    }
}

/// A column the Monitors screen can be sorted by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MonitorColumn {
    Device,
    Location,
    Value,
    Level,
    Notify,
    Profile,
}

impl MonitorColumn {
    pub const ALL: [MonitorColumn; 6] = [
        MonitorColumn::Device,
        MonitorColumn::Location,
        MonitorColumn::Value,
        MonitorColumn::Level,
        MonitorColumn::Notify,
        MonitorColumn::Profile,
    ];

    pub fn label(self) -> &'static str {
        match self {
            MonitorColumn::Device => "Device",
            MonitorColumn::Location => "Location",
            MonitorColumn::Value => "Value",
            MonitorColumn::Level => "Level",
            MonitorColumn::Notify => "Notify",
            MonitorColumn::Profile => "Profile",
        }
    }

    fn next(self) -> Self {
        let i = Self::ALL.iter().position(|&c| c == self).unwrap();
        Self::ALL[(i + 1) % Self::ALL.len()]
    }
}

/// How the Monitors screen is sorted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MonitorSort {
    pub column: MonitorColumn,
    pub ascending: bool,
}

/// How the My devices list is sorted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceSort {
    pub column: SortColumn,
    pub ascending: bool,
}

/// Something on screen that can be clicked. The UI registers these while
/// drawing; a click is matched against the last frame's areas.
#[derive(Debug, Clone, PartialEq)]
pub enum Target {
    Menu(usize),
    /// An entry of the Configuration menu.
    ConfigMenu(usize),
    Available(usize),
    Mine(usize),
    /// A row of the My devices list, in display order.
    Device(usize),
    /// A column header of the My devices list.
    DeviceColumn(SortColumn),
    /// A column header of the Monitors screen.
    MonitorColumn(MonitorColumn),
    /// A value row in the details panel.
    DetailValue {
        device_id: String,
        key: String,
    },
    /// An entry of the History values list (0 = all values).
    HistoryValue(usize),
    HistoryRange(usize),
    HistoryChange(usize),
    /// An entry of the History screen's device list (`o`).
    HistoryDevice(usize),
    /// An entry of the Locations list (the last one is "No location").
    Location(usize),
    /// An entry of the location picker.
    PickerEntry(usize),
    /// A row of the monitor list, in display order.
    Monitor(usize),
    /// A rule of the Automations screen.
    Rule(usize),
    /// A variable of the Automations screen.
    Variable(usize),
    /// A card of the Dashboard...
    Card(usize),
    /// ...and a widget of the selected card...
    Widget(usize),
    /// ...and the bar of a slider: `width` cells from column `x`.
    SliderBar {
        widget: usize,
        x: u16,
        width: u16,
    },
    /// A value in the list of an enumeration variable's values.
    VariableChoice(usize),
    /// An entry of the battery form's list popup (devices or profiles).
    MonitorListEntry(usize),
    /// A row of the notification filter.
    FilterRow(usize),
    /// A notification on the main menu, in display order (newest first).
    Notification(usize),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    pub area: Rect,
    pub target: Target,
}

/// The History screen for one device.
#[derive(Debug, Clone, PartialEq)]
pub struct HistoryView {
    pub device_id: String,
    /// Values that have history: modeled values in model order, then the rest.
    pub keys: Vec<KeyStats>,
    /// Selected entry of the values list: 0 = all values, n = `keys[n - 1]`.
    pub key_index: usize,
    pub focus: HistoryPane,
    /// Changes of the selected value (or all values), newest first.
    pub rows: Vec<Sample>,
    /// Total changes stored for the device.
    pub total: u64,
    /// Selected row of the changes list.
    pub scroll: usize,
    pub error: Option<String>,
    /// Graph time range, an index into `RANGES`.
    pub range: usize,
    /// For one value: the time span shown (unix ms)...
    pub from_ts: i64,
    pub to_ts: i64,
    /// ...the value in effect at `from_ts`...
    pub start: Option<Sample>,
    /// ...and whether `rows` was cut at `MAX_GRAPH_SAMPLES`.
    pub truncated: bool,
    /// False until the daemon's first answer.
    pub loaded: bool,
    /// The newest history request; older answers are ignored.
    request: Option<u64>,
    /// What drawing keeps between frames.
    pub cache: DrawCache,
}

/// What drawing a history view keeps between frames: the changes table's
/// first row shown, and the graph's points. Not part of what the view is, so
/// views compare equal whatever it holds; new data clears it.
#[derive(Default)]
pub struct DrawCache {
    pub offset: std::cell::Cell<usize>,
    /// The graph for a width and value model (the key), if there is one.
    pub(crate) chart: std::cell::RefCell<Option<(String, Option<crate::ui::history::Points>)>>,
}

impl Clone for DrawCache {
    fn clone(&self) -> Self {
        Self {
            offset: self.offset.clone(),
            chart: self.chart.clone(),
        }
    }
}

impl std::fmt::Debug for DrawCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DrawCache")
    }
}

impl PartialEq for DrawCache {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl HistoryView {
    pub fn new(device_id: String, range: usize) -> Self {
        Self {
            device_id,
            keys: Vec::new(),
            key_index: 0,
            focus: HistoryPane::Values,
            rows: Vec::new(),
            total: 0,
            scroll: 0,
            error: None,
            range,
            from_ts: 0,
            to_ts: 0,
            start: None,
            truncated: false,
            loaded: true,
            request: None,
            cache: DrawCache::default(),
        }
    }

    /// The selected value, or `None` for all values.
    pub fn selected_key(&self) -> Option<&KeyStats> {
        self.key_index.checked_sub(1).and_then(|i| self.keys.get(i))
    }

    fn apply(&mut self, page: HistoryPage) {
        self.key_index = page
            .key
            .as_ref()
            .and_then(|key| page.keys.iter().position(|k| &k.key == key))
            .map_or(0, |i| i + 1);
        self.keys = page.keys;
        self.rows = page.rows;
        self.total = page.total;
        self.from_ts = page.from_ts;
        self.to_ts = page.to_ts;
        self.start = page.start;
        self.truncated = page.truncated;
        self.error = page.error;
        self.loaded = true;
        self.scroll = self.scroll.min(self.rows.len().saturating_sub(1));
        self.cache = DrawCache::default();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryPane {
    /// The list of values on the left.
    Values,
    /// The changes of the selected value.
    Changes,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pane {
    Available,
    Mine,
}

/// The TUI's connection to the daemon.
#[derive(Debug, Clone, PartialEq)]
pub enum DaemonStatus {
    Connecting,
    Connected,
    Disconnected(String),
}

/// The "name this device" dialog.
#[derive(Debug, Clone, PartialEq)]
pub struct Naming {
    pub target: NamingTarget,
    pub input: String,
    /// When adding a device: the location to put it in (empty = none). A
    /// name that isn't a location yet creates one.
    pub location: Option<String>,
    /// When adding a location: the ID scripts will know it by, made from
    /// the name until it is edited.
    pub id: Option<String>,
    pub id_edited: bool,
    /// The field being edited.
    pub field: NamingField,
    pub error: Option<String>,
    /// Sent to the daemon, waiting for its answer.
    pub saving: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NamingField {
    Name,
    Location,
    Id,
}

#[derive(Debug, Clone, PartialEq)]
pub enum NamingTarget {
    /// Adding the node with this ID to My devices.
    Add(String),
    /// Renaming the saved device with this ID.
    Rename(String),
    /// A new location; then put the device with this ID in it.
    AddLocation { assign: Option<String> },
    /// Renaming the location with this ID.
    RenameLocation(LocationId),
    /// Changing the ID of the location with this ID (the input is the ID).
    SetLocationId(LocationId),
}

impl Naming {
    pub fn new(target: NamingTarget, input: String) -> Self {
        Self {
            input,
            location: None,
            id: target_is_add_location(&target).then(String::new),
            id_edited: false,
            field: NamingField::Name,
            error: None,
            saving: false,
            target,
        }
    }

    /// The fields, in the order Tab goes through them.
    pub fn fields(&self) -> Vec<NamingField> {
        let mut fields = vec![NamingField::Name];
        if self.location.is_some() {
            fields.push(NamingField::Location);
        }
        if self.id.is_some() {
            fields.push(NamingField::Id);
        }
        fields
    }

    /// The device being named, if it is a device.
    pub fn device_id(&self) -> Option<&str> {
        match &self.target {
            NamingTarget::Add(id) | NamingTarget::Rename(id) => Some(id),
            NamingTarget::AddLocation { .. }
            | NamingTarget::RenameLocation(_)
            | NamingTarget::SetLocationId(_) => None,
        }
    }
}

fn target_is_add_location(target: &NamingTarget) -> bool {
    matches!(target, NamingTarget::AddLocation { .. })
}

/// The "put this device in a location" list: entry 0 is "No location",
/// then the locations, then "New location…".
#[derive(Debug, Clone, PartialEq)]
pub struct Picker {
    pub device_id: String,
    pub index: usize,
}

impl Picker {
    pub fn entries(&self, locations: &[Location]) -> usize {
        locations.len() + 2
    }
}

pub struct MenuItem {
    pub label: &'static str,
    pub enabled: bool,
}

/// What a main menu entry opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuAction {
    Configuration,
    Monitors,
    Dashboard,
    Automations,
    Quit,
}

/// All main menu entries; [`App::menu`] leaves out those that are off.
pub const MENU: [(&str, MenuAction); 5] = [
    ("Configuration", MenuAction::Configuration),
    ("Monitors", MenuAction::Monitors),
    ("Dashboard", MenuAction::Dashboard),
    ("Automations", MenuAction::Automations),
    ("Quit", MenuAction::Quit),
];

/// The Configuration menu.
pub const CONFIG_MENU: [MenuItem; 3] = [
    MenuItem {
        label: "Available devices",
        enabled: true,
    },
    MenuItem {
        label: "My devices",
        enabled: true,
    },
    MenuItem {
        label: "Locations",
        enabled: true,
    },
];

/// Something the user pressed `d` on once; a second `d` removes it.
#[derive(Debug, Clone, PartialEq)]
enum Confirm {
    Location(LocationId),
    /// A device of My devices, by ID.
    Device(String),
    /// A monitor: device ID and key.
    Monitor(String, String),
}

/// The fields of the monitor form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MonitorField {
    /// Battery or generic.
    Type,
    Device,
    Key,
    /// Battery monitors only.
    Profile,
    /// Below, above or is (generic monitors only; batteries are below).
    When,
    /// The level (%) or value to notify at; empty for off.
    Threshold,
    /// The notification's level.
    Level,
    Margin,
    /// How long without a report before notifying; empty for off.
    Silent,
    /// The level of that notification.
    SilentLevel,
    Text,
}

impl MonitorField {
    /// The fields of a monitor of `kind`, in order.
    pub fn all(kind: MonitorKind) -> &'static [MonitorField] {
        use MonitorField::*;
        match kind {
            MonitorKind::Battery => &[
                Type,
                Device,
                Key,
                Profile,
                Threshold,
                Level,
                Margin,
                Silent,
                SilentLevel,
                Text,
            ],
            MonitorKind::Generic => &[
                Type,
                Device,
                Key,
                When,
                Threshold,
                Level,
                Margin,
                Silent,
                SilentLevel,
                Text,
            ],
        }
    }

    fn step(self, kind: MonitorKind, forward: bool) -> Self {
        let all = Self::all(kind);
        let i = all.iter().position(|&f| f == self).unwrap_or(0);
        let n = all.len();
        all[if forward {
            (i + 1) % n
        } else {
            (i + n - 1) % n
        }]
    }

    /// Fields typed into (the others are chosen).
    pub fn is_text(self) -> bool {
        matches!(
            self,
            MonitorField::Key
                | MonitorField::Threshold
                | MonitorField::Margin
                | MonitorField::Silent
                | MonitorField::Text
        )
    }
}

/// The dialog to add or change a monitor.
#[derive(Debug, Clone, PartialEq)]
pub struct MonitorForm {
    /// The monitor being changed (device ID, key); `None` when adding.
    pub replace: Option<(String, String)>,
    /// The devices to choose from (My devices, by name), by ID.
    pub devices: Vec<String>,
    pub device: usize,
    pub kind: MonitorKind,
    pub key: String,
    /// The battery profile's name.
    pub profile: String,
    pub when: Condition,
    /// The level (%) or value to notify at, as typed; empty for off.
    pub threshold: String,
    pub level: Level,
    /// As typed; empty for the default.
    pub margin: String,
    /// The notification's text; empty for the usual one.
    pub text: String,
    /// How long without a report before notifying, as typed (`24h`).
    pub silent: String,
    pub silent_level: Level,
    pub field: MonitorField,
    /// The list popup that is open, if any.
    pub list: Option<FormList>,
    pub error: Option<String>,
    pub saving: bool,
}

/// A list popup of the monitor form: the devices or the profiles, with
/// entry `index` highlighted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FormList {
    pub field: MonitorField,
    pub index: usize,
}

impl MonitorForm {
    pub fn device_id(&self) -> &str {
        &self.devices[self.device]
    }
}

/// The levels a monitor can notify at, most severe first.
pub const MONITOR_LEVELS: [Level; 3] = [Level::Error, Level::Warn, Level::Info];

/// What to do with the answer to a request.
#[derive(Debug, Clone, PartialEq)]
enum Pending {
    Snapshot,
    /// The naming dialog's request.
    Naming,
    Notice,
    MonitorForm,
    /// History of `device_id`; `wanted` is the value asked for when opening.
    History {
        device_id: String,
        wanted: Option<String>,
    },
    /// History of a marked value (`HistoryMark`).
    HistoryMark {
        device_id: String,
        key: String,
    },
}

/// Most values marked on the History screen.
pub const MAX_HISTORY_MARKS: usize = 8;

/// A value marked on the History screen, graphed with the other marked
/// values (of any device).
pub struct HistoryMark {
    pub device_id: String,
    pub key: String,
    /// Its changes over the History screen's range.
    pub view: HistoryView,
}

pub struct App {
    pub screen: Screen,
    pub menu_index: usize,
    /// The entry selected in the Configuration menu.
    pub config_index: usize,
    /// Where the daemon is, for display.
    pub daemon_label: String,
    pub daemon: DaemonStatus,
    /// True once the state below has been loaded from the daemon.
    pub synced: bool,
    /// The daemon's data sources and their status.
    pub sources: Vec<SourceState>,
    pub nodes: BTreeMap<String, Node>,
    pub selected: Vec<SavedDevice>,
    pub locations: Vec<Location>,
    pub monitors: Vec<Monitor>,
    pub battery_profiles: BatteryProfiles,
    /// The monitors' levels, worked out by the daemon.
    pub monitor_states: Vec<MonitorState>,
    /// Monitors are on in the daemon's config.
    pub monitors_enabled: bool,
    /// The automation rules and their states (same order).
    pub automations: Automations,
    pub rule_states: Vec<RuleState>,
    pub trigger_states: Vec<TriggerState>,
    /// What the cards' widgets show (in the order of `automations.cards`).
    pub card_states: Vec<crate::automation::CardState>,
    /// When (by this TUI's clock) each trigger was last seen firing, for
    /// highlighting it a moment; the daemon's clock may differ.
    pub trigger_seen_firing: BTreeMap<String, std::time::Instant>,
    /// Selected rule of the Automations screen...
    pub rules_index: usize,
    /// The Dashboard: the selected card, its selected widget, and
    /// whether the widgets have the focus.
    pub cards_index: usize,
    pub widget_index: usize,
    pub widgets_focused: bool,
    /// ...whether the map of all rules is shown instead of one rule...
    pub rules_map: bool,
    /// ...and how far the map is scrolled.
    pub rules_scroll: u16,
    /// The automations' variables, by name...
    pub variables: Vec<(String, Value)>,
    /// The values of each device that can be set (by its mapper), by ID.
    pub controls: BTreeMap<String, Vec<crate::model::ValueSpec>>,
    /// ...whether the Automations screen's keys go to the variables list...
    pub variables_focused: bool,
    /// ...its selected entry...
    pub variables_index: usize,
    /// ...and the value being typed for it.
    pub variable_edit: Option<String>,
    /// The value highlighted while choosing one for an enumeration variable.
    pub variable_choice: Option<usize>,
    /// What is remembered between runs, and where (none in tests).
    pub ui_state: UiState,
    pub ui_state_path: Option<std::path::PathBuf>,
    /// Setting a device's values by hand (My devices, `c`).
    pub device_control: Option<DeviceControl>,
    /// Notifications from the daemon, oldest first (shown newest first).
    pub notifications: Vec<Notification>,
    /// The selected notification, in display order...
    pub notifications_index: usize,
    /// ...and whether the main menu's keys go to the notifications.
    pub notifications_focused: bool,
    /// The daemon's `window_level`: the least important notifications
    /// shown until levels are chosen.
    pub window_level: Level,
    /// The notification filter popup, open at this row.
    pub notification_filter: Option<usize>,
    pub message_count: u64,
    /// The daemon's history backend, `None` when history is off.
    pub history_backend: Option<String>,
    pub focus: Pane,
    pub avail_index: usize,
    pub mine_index: usize,
    /// Selected row of the My devices list, in display (sorted) order.
    pub devices_index: usize,
    /// Tab on My devices: the details panel's Values box has the keys.
    pub values_focused: bool,
    /// The selected row of the Values box (see `value_keys`).
    pub values_index: usize,
    /// The Values box's first shown row (kept by drawing).
    pub values_offset: std::cell::Cell<usize>,
    pub devices_sort: DeviceSort,
    pub monitors_sort: MonitorSort,
    pub filter: String,
    pub filtering: bool,
    pub notice: Option<String>,
    pub naming: Option<Naming>,
    pub history_view: Option<HistoryView>,
    /// Values marked on the History screen, in the order marked.
    pub history_marks: Vec<HistoryMark>,
    /// The History screen's device list (`o`), with its selected entry.
    pub history_devices: Option<usize>,
    pub picker: Option<Picker>,
    /// Selected row of the battery monitor list, in display order.
    pub monitors_index: usize,
    pub monitor_form: Option<MonitorForm>,
    /// Selected entry of the Locations list.
    pub locations_index: usize,
    /// A location the user pressed `d` on once; the second `d` removes it.
    confirm_remove: Option<Confirm>,
    /// A rule whose running delay `c` would end, waiting for `y` (any
    /// other key keeps the delay): one stray key mustn't switch a light.
    pub confirm_timer: Option<String>,
    /// The last graph range picked, used for the next graph.
    pub history_range: usize,
    /// Clickable areas of the last drawn frame.
    pub hits: RefCell<Vec<Hit>>,
    pub should_quit: bool,
    /// Requests waiting to be sent to the daemon.
    pub outbox: Vec<ClientMsg>,
    next_id: u64,
    pending: HashMap<u64, Pending>,
}

impl App {
    pub fn new(daemon_label: String) -> Self {
        Self {
            screen: Screen::MainMenu,
            menu_index: 0,
            config_index: 0,
            daemon_label,
            daemon: DaemonStatus::Connecting,
            synced: false,
            sources: Vec::new(),
            nodes: BTreeMap::new(),
            selected: Vec::new(),
            locations: Vec::new(),
            monitors: Vec::new(),
            battery_profiles: BatteryProfiles::default(),
            monitor_states: Vec::new(),
            monitors_enabled: false,
            automations: Automations::default(),
            rule_states: Vec::new(),
            trigger_states: Vec::new(),
            card_states: Vec::new(),
            trigger_seen_firing: BTreeMap::new(),
            rules_index: 0,
            cards_index: 0,
            widget_index: 0,
            widgets_focused: false,
            rules_map: false,
            rules_scroll: 0,
            variables: Vec::new(),
            controls: BTreeMap::new(),
            variables_focused: false,
            variables_index: 0,
            variable_edit: None,
            variable_choice: None,
            ui_state: UiState::default(),
            ui_state_path: None,
            device_control: None,
            notifications: Vec::new(),
            notifications_index: 0,
            notifications_focused: false,
            window_level: Level::Info,
            notification_filter: None,
            monitors_index: 0,
            monitor_form: None,
            message_count: 0,
            history_backend: None,
            focus: Pane::Available,
            avail_index: 0,
            mine_index: 0,
            devices_index: 0,
            values_focused: false,
            values_index: 0,
            values_offset: Default::default(),
            monitors_sort: MonitorSort {
                column: MonitorColumn::Level,
                ascending: true,
            },
            devices_sort: DeviceSort {
                column: SortColumn::Name,
                ascending: true,
            },
            filter: String::new(),
            filtering: false,
            notice: None,
            naming: None,
            history_view: None,
            history_marks: Vec::new(),
            history_devices: None,
            picker: None,
            locations_index: 0,
            confirm_remove: None,
            confirm_timer: None,
            history_range: DEFAULT_RANGE,
            hits: RefCell::new(Vec::new()),
            should_quit: false,
            outbox: Vec::new(),
            next_id: 1,
            pending: HashMap::new(),
        }
    }

    pub fn is_selected(&self, id: &str) -> bool {
        self.selected.iter().any(|d| d.id == id)
    }

    /// Discovered nodes not yet in My devices, matching the filter.
    pub fn available(&self) -> Vec<&Node> {
        let filter = self.filter.to_lowercase();
        self.nodes
            .values()
            .filter(|n| !self.is_selected(&n.id))
            .filter(|n| filter.is_empty() || matches_filter(n, &filter))
            .collect()
    }

    /// The node shown in the details pane.
    pub fn highlighted(&self) -> (Option<&Node>, Option<&SavedDevice>) {
        let saved = match (self.screen, self.focus) {
            (Screen::Available, Pane::Available) => {
                return (self.available().get(self.avail_index).copied(), None);
            }
            (Screen::Available, Pane::Mine) => self.selected.get(self.mine_index),
            (Screen::MyDevices, _) => self.my_device(),
            (
                Screen::MainMenu
                | Screen::Configuration
                | Screen::Locations
                | Screen::Monitors
                | Screen::History
                | Screen::Automations
                | Screen::Dashboard,
                _,
            ) => {
                return (None, None);
            }
        };
        (saved.and_then(|d| self.nodes.get(&d.id)), saved)
    }

    // ----- The daemon -----

    /// Queues a request; `None` (with a notice) when not connected.
    fn send(&mut self, request: Request, pending: Pending) -> Option<u64> {
        if !self.synced && pending != Pending::Snapshot {
            self.notice = Some("Not connected to the daemon".into());
            return None;
        }
        let id = self.next_id;
        self.next_id += 1;
        self.outbox.push(ClientMsg {
            id,
            request,
            from: None,
        });
        self.pending.insert(id, pending);
        Some(id)
    }

    pub fn on_daemon(&mut self, event: ClientEvent) {
        match event {
            ClientEvent::Connected => {
                self.daemon = DaemonStatus::Connected;
                self.pending.clear();
                self.send(Request::Snapshot, Pending::Snapshot);
            }
            ClientEvent::Disconnected(reason) => {
                self.daemon = DaemonStatus::Disconnected(reason);
                self.synced = false;
                self.pending.clear();
                if let Some(naming) = &mut self.naming
                    && naming.saving
                {
                    naming.saving = false;
                    naming.error = Some("Lost the connection to the daemon".into());
                }
                if let Some(view) = &mut self.history_view {
                    view.request = None;
                }
            }
            ClientEvent::Message(ServerMsg::Hello { .. }) => {}
            ClientEvent::Message(ServerMsg::Event { event, .. }) => {
                if self.synced {
                    // Changes can move the selected device in the sorted list.
                    let keep = self.my_device().map(|d| d.id.clone());
                    self.apply_event(event);
                    self.reselect(keep);
                    self.clamp();
                }
            }
            ClientEvent::Message(ServerMsg::Reply { id, result }) => {
                if let Some(pending) = self.pending.remove(&id) {
                    self.apply_reply(id, pending, result);
                    self.clamp();
                }
            }
        }
    }

    fn apply_snapshot(&mut self, snapshot: Snapshot) {
        self.sources = snapshot.sources;
        self.message_count = snapshot.message_count;
        self.nodes = snapshot
            .nodes
            .into_iter()
            .map(|n| (n.id.clone(), n))
            .collect();
        self.selected = snapshot.devices;
        self.locations = snapshot.locations;
        self.monitors = snapshot.monitors;
        self.battery_profiles = snapshot.battery_profiles;
        self.monitor_states = snapshot.monitor_states;
        self.monitors_enabled = snapshot.monitors_enabled;
        if !self.monitors_enabled && self.screen == Screen::Monitors {
            self.screen = Screen::MainMenu;
        }
        self.notifications = snapshot.notifications;
        self.window_level = snapshot.window_level;
        self.automations = snapshot.automations;
        self.rule_states = snapshot.rule_states;
        self.trigger_states = snapshot.trigger_states;
        self.card_states = snapshot.card_states;
        self.variables = snapshot.variables;
        self.controls = snapshot.controls;
        self.history_backend = snapshot.history;
        self.synced = true;
        if self.screen == Screen::History {
            self.refresh_history();
        }
    }

    fn apply_event(&mut self, event: Event) {
        match event {
            Event::SourceStatus { source, status } => {
                if let Some(s) = self.sources.get_mut(source) {
                    s.status = status;
                }
            }
            Event::Node(node) => {
                // Keep the highlighted available node in place when new nodes are inserted.
                let keep = self.available().get(self.avail_index).map(|n| n.id.clone());
                self.nodes.insert(node.id.clone(), *node);
                if let Some(id) = keep
                    && let Some(i) = self.available().iter().position(|n| n.id == id)
                {
                    self.avail_index = i;
                }
            }
            Event::Values {
                id,
                last_seen,
                last_report,
                online,
                values,
            } => {
                if let Some(node) = self.nodes.get_mut(&id) {
                    node.last_seen = last_seen;
                    node.last_report = last_report;
                    node.online = online;
                    node.topics
                        .extend(values.iter().map(|(_, p)| p.topic.clone()));
                    node.properties.extend(values);
                }
            }
            Event::Devices(devices) => self.selected = devices,
            Event::Locations(locations) => self.locations = locations,
            Event::Monitors(monitors) => self.monitors = monitors,
            Event::BatteryProfiles(profiles) => self.battery_profiles = profiles,
            Event::MonitorStates(levels) => self.monitor_states = levels,
            Event::Notifications(notifications) => self.notifications = notifications,
            Event::Automations(automations) => self.automations = *automations,
            Event::RuleStates(states) => self.rule_states = states,
            Event::TriggerStates(states) => {
                for state in &states {
                    let before = self.trigger_state(&state.name).map_or(0, |s| s.count);
                    if state.count > before {
                        self.trigger_seen_firing
                            .insert(state.name.clone(), std::time::Instant::now());
                    }
                }
                self.trigger_states = states;
            }
            Event::Variables(variables) => self.variables = variables,
            Event::CardStates(states) => self.card_states = states,
            Event::Controls(controls) => self.controls = controls,
            Event::MessageCount(n) => self.message_count = n,
        }
    }

    fn apply_reply(&mut self, id: u64, pending: Pending, result: Result<Reply, String>) {
        match (pending, result) {
            (Pending::Snapshot, Ok(Reply::Snapshot(snapshot))) => self.apply_snapshot(*snapshot),
            (Pending::Naming, Ok(Reply::Done(message))) => {
                if self.naming.as_ref().is_some_and(|n| n.saving) {
                    self.naming = None;
                }
                self.notice = Some(message);
            }
            (Pending::Naming, Err(e)) => match &mut self.naming {
                Some(naming) if naming.saving => {
                    naming.saving = false;
                    naming.error = Some(e);
                }
                _ => self.notice = Some(e),
            },
            (Pending::Notice, Ok(Reply::Done(message))) => self.notice = Some(message),
            (Pending::MonitorForm, Ok(Reply::Done(message))) => {
                if self.monitor_form.as_ref().is_some_and(|f| f.saving) {
                    self.monitor_form = None;
                }
                self.notice = Some(message);
            }
            (Pending::MonitorForm, Err(e)) => match &mut self.monitor_form {
                Some(form) if form.saving => {
                    form.saving = false;
                    form.error = Some(e);
                }
                _ => self.notice = Some(e),
            },
            (Pending::HistoryMark { device_id, key }, result) => {
                let Some(mark) = self
                    .history_marks
                    .iter_mut()
                    .find(|m| m.device_id == device_id && m.key == key)
                else {
                    return;
                };
                if mark.view.request != Some(id) {
                    return;
                }
                mark.view.request = None;
                match result {
                    Ok(Reply::History(page)) => mark.view.apply(*page),
                    Ok(other) => mark.view.error = Some(format!("unexpected answer: {other:?}")),
                    Err(e) => {
                        mark.view.error = Some(e);
                        mark.view.loaded = true;
                    }
                }
            }
            (Pending::History { device_id, wanted }, result) => {
                let Some(view) = &mut self.history_view else {
                    return;
                };
                if view.device_id != device_id || view.request != Some(id) {
                    return; // an older answer, or for another device
                }
                view.request = None;
                match result {
                    Ok(Reply::History(page)) => {
                        if let Some(key) = wanted
                            && page.key.is_none()
                        {
                            self.notice = Some(format!("No changes of {key} stored yet"));
                        }
                        view.apply(*page);
                    }
                    Ok(other) => view.error = Some(format!("unexpected answer: {other:?}")),
                    Err(e) => {
                        view.error = Some(e);
                        view.loaded = true;
                    }
                }
            }
            (_, Err(e)) => self.notice = Some(e),
            (pending, Ok(reply)) => {
                self.notice = Some(format!("Unexpected answer to {pending:?}: {reply:?}"))
            }
        }
    }

    // ----- Keyboard -----

    pub fn on_key(&mut self, key: KeyEvent) {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.should_quit = true;
            return;
        }
        self.notice = None;
        if self.naming.is_some() {
            self.naming_key(key);
            self.clamp();
            return;
        }
        if self.history_devices.is_some() {
            self.history_devices_key(key.code);
            return;
        }
        if self.picker.is_some() {
            self.picker_key(key.code);
            return;
        }
        if self.variable_edit.is_some() {
            self.variable_edit_key(key);
            return;
        }
        if self.variable_choice.is_some() {
            self.variable_choice_key(key.code);
            return;
        }
        if self.monitor_form.is_some() {
            self.monitor_form_key(key);
            return;
        }
        if self.notification_filter.is_some() {
            self.filter_key(key.code);
            return;
        }
        if self.device_control.is_some() {
            self.device_control_key(key);
            return;
        }
        if let Some(rule) = self.confirm_timer.take() {
            if key.code == KeyCode::Char('y')
                && key.modifiers.difference(KeyModifiers::SHIFT).is_empty()
            {
                self.send(Request::CancelTimer { rule }, Pending::Notice);
            } else {
                self.notice = Some("The delay keeps running".into());
            }
            return;
        }
        let confirm = self.confirm_remove.take();
        match self.screen {
            Screen::MainMenu => self.menu_key(key.code),
            Screen::Configuration => self.config_key(key.code),
            Screen::Available => self.available_key(key.code, confirm),
            Screen::MyDevices => self.devices_key(key.code, confirm),
            Screen::Locations => self.locations_key(key.code, confirm),
            Screen::Monitors => self.monitors_key(key.code, confirm),
            Screen::History => self.history_key(key.code),
            Screen::Automations => self.automations_key(key.code),
            Screen::Dashboard => self.dashboard_key(key.code),
        }
        self.clamp();
    }

    /// Registers a clickable area (called by the UI while drawing).
    pub fn hit(&self, area: Rect, target: Target) {
        if area.width > 0 && area.height > 0 {
            self.hits.borrow_mut().push(Hit { area, target });
        }
    }

    pub fn on_mouse(&mut self, event: MouseEvent) {
        if self.confirm_timer.is_some() {
            if matches!(event.kind, MouseEventKind::Down(_)) {
                self.confirm_timer = None;
                self.notice = Some("The delay keeps running".into());
            }
            return;
        }
        if self.naming.is_some() || self.device_control.is_some() {
            return;
        }
        if let Some(form) = &mut self.monitor_form {
            // Only the device list takes the mouse; a click outside closes it.
            if form.list.is_none() {
                return;
            }
            let position = Position::new(event.column, event.row);
            let hit = self.hits.borrow().iter().find_map(|h| match h.target {
                Target::MonitorListEntry(i) if h.area.contains(position) => Some(i),
                _ => None,
            });
            match event.kind {
                MouseEventKind::Down(MouseButton::Left) => match hit {
                    Some(i) => {
                        let mut form = self.monitor_form.take().unwrap();
                        self.choose_form_entry(&mut form, i);
                        self.monitor_form = Some(form);
                    }
                    None => form.list = None,
                },
                MouseEventKind::ScrollUp => {
                    self.on_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE))
                }
                MouseEventKind::ScrollDown => {
                    self.on_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE))
                }
                _ => {}
            }
            return;
        }
        if self.variable_choice.is_some() && event.kind == MouseEventKind::Down(MouseButton::Left) {
            let inside = self.hits.borrow().iter().any(|h| {
                matches!(h.target, Target::VariableChoice(_))
                    && h.area.contains(Position::new(event.column, event.row))
            });
            if !inside {
                self.variable_choice = None;
                return;
            }
        }
        if self.history_devices.is_some() && event.kind == MouseEventKind::Down(MouseButton::Left) {
            // A click outside the device list closes it.
            let inside = self.hits.borrow().iter().any(|h| {
                matches!(h.target, Target::HistoryDevice(_))
                    && h.area.contains(Position::new(event.column, event.row))
            });
            if !inside {
                self.history_devices = None;
                return;
            }
        }
        if self.picker.is_some() && event.kind == MouseEventKind::Down(MouseButton::Left) {
            // A click outside the picker closes it.
            let inside = self.hits.borrow().iter().any(|h| {
                matches!(h.target, Target::PickerEntry(_))
                    && h.area.contains(Position::new(event.column, event.row))
            });
            if !inside {
                self.picker = None;
                return;
            }
        }
        match event.kind {
            MouseEventKind::Down(MouseButton::Left) => self.on_click(event.column, event.row),
            MouseEventKind::ScrollUp => self.on_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE)),
            MouseEventKind::ScrollDown => {
                self.on_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE))
            }
            _ => {}
        }
    }

    pub fn on_click(&mut self, column: u16, row: u16) {
        // The last registered area is the one drawn on top.
        let target = self
            .hits
            .borrow()
            .iter()
            .rev()
            .find(|h| h.area.contains(Position::new(column, row)))
            .map(|h| h.target.clone());
        let Some(target) = target else {
            return;
        };
        self.notice = None;
        match target {
            Target::Menu(i) => {
                self.notifications_focused = false;
                self.menu_index = i;
                self.activate(i);
            }
            Target::ConfigMenu(i) => {
                self.config_index = i;
                self.activate_config(i);
            }
            Target::Notification(i) => {
                self.notifications_focused = true;
                self.notifications_index = i;
            }
            Target::Available(i) => {
                self.focus = Pane::Available;
                self.avail_index = i;
            }
            Target::Mine(i) => {
                self.focus = Pane::Mine;
                self.mine_index = i;
            }
            Target::Device(i) => {
                let before = self.my_device().map(|d| d.id.clone());
                self.devices_index = i;
                self.values_focused = false;
                self.after_device_move(before);
            }
            Target::DeviceColumn(column) => self.sort_devices_by(column),
            Target::MonitorColumn(column) => self.sort_monitors_by(column),
            Target::DetailValue { device_id, key } => self.open_history_for(&device_id, Some(&key)),
            Target::HistoryValue(i) => {
                if let Some(view) = &mut self.history_view {
                    view.focus = HistoryPane::Values;
                    if view.key_index != i {
                        view.key_index = i;
                        view.scroll = 0;
                        self.refresh_history();
                    }
                }
            }
            Target::HistoryRange(i) => self.set_range(i),
            Target::HistoryDevice(i) => self.choose_history_device(i),
            Target::Location(i) => self.locations_index = i,
            Target::Monitor(i) => self.monitors_index = i,
            Target::Rule(i) => {
                self.variables_focused = false;
                self.rules_index = i;
                // A click on a file's row folds it.
                if matches!(self.selected_entry(), Some(AutomationEntry::File(_))) {
                    self.fold_file(None);
                }
            }
            Target::Variable(i) => {
                self.variables_focused = true;
                self.variables_index = i;
                // A click on a group's row folds it.
                if self.selected_variable().is_none() {
                    self.fold_group(None);
                }
            }
            Target::VariableChoice(i) => self.choose_variable_value(i),
            Target::Card(i) => {
                if self.cards_index != i {
                    self.widget_index = 0;
                }
                self.cards_index = i;
                self.widgets_focused = false;
            }
            Target::Widget(i) => {
                self.widgets_focused = true;
                self.widget_index = i;
                self.use_widget(true);
            }
            Target::SliderBar { widget, x, width } => {
                self.widgets_focused = true;
                self.widget_index = widget;
                let fraction = f64::from(column.saturating_sub(x)) / f64::from(width.max(2) - 1);
                self.slide_to(fraction);
            }
            Target::MonitorListEntry(_) => {}
            Target::FilterRow(i) => {
                self.notification_filter = Some(i);
                self.toggle_filter_row(i);
            }
            Target::PickerEntry(i) => {
                if let Some(picker) = &mut self.picker {
                    picker.index = i;
                    self.pick();
                }
            }
            Target::HistoryChange(i) => {
                if let Some(view) = &mut self.history_view {
                    view.focus = HistoryPane::Changes;
                    view.scroll = i;
                }
            }
        }
        self.clamp();
    }

    fn menu_key(&mut self, code: KeyCode) {
        if self.notifications_focused {
            self.notifications_key(code);
            return;
        }
        match code {
            KeyCode::Tab | KeyCode::BackTab if !self.notification_order().is_empty() => {
                self.notifications_focused = true
            }
            KeyCode::Up | KeyCode::Char('k') => self.menu_index = self.menu_index.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => {
                self.menu_index = (self.menu_index + 1).min(self.menu().len() - 1)
            }
            KeyCode::Enter => self.activate(self.menu_index),
            KeyCode::Char(c @ '1'..='9') => {
                let i = c as usize - '1' as usize;
                if i < self.menu().len() {
                    self.menu_index = i;
                    self.activate(i);
                }
            }
            KeyCode::Char('f') => self.notification_filter = Some(0),
            KeyCode::Char('q') | KeyCode::Esc => self.should_quit = true,
            _ => {}
        }
    }

    /// The notifications shown (at the chosen levels, from sources that
    /// aren't hidden), in display order: newest first.
    pub fn notification_order(&self) -> Vec<&Notification> {
        let levels = self.shown_levels();
        self.notifications
            .iter()
            .rev()
            .filter(|n| levels.contains(&n.level))
            .filter(|n| {
                !self
                    .ui_state
                    .hidden_sources
                    .contains(source_kind(&n.source))
            })
            .collect()
    }

    /// The levels shown in the notifications panel.
    pub fn shown_levels(&self) -> std::collections::BTreeSet<Level> {
        match &self.ui_state.notification_levels {
            Some(levels) => levels.clone(),
            None => Level::ALL
                .into_iter()
                .filter(|l| *l <= self.window_level)
                .collect(),
        }
    }

    /// The rows of the notification filter: the levels, then the kinds of
    /// source there are (or that are hidden), by name.
    pub fn filter_rows(&self) -> Vec<FilterRow> {
        let mut sources: std::collections::BTreeSet<String> = self
            .notifications
            .iter()
            .map(|n| source_kind(&n.source).to_string())
            .collect();
        sources.extend(self.ui_state.hidden_sources.iter().cloned());
        Level::ALL
            .into_iter()
            .map(FilterRow::Level)
            .chain(sources.into_iter().map(FilterRow::Source))
            .collect()
    }

    /// Whether a filter row is ticked (shown).
    pub fn filter_shows(&self, row: &FilterRow) -> bool {
        match row {
            FilterRow::Level(l) => self.shown_levels().contains(l),
            FilterRow::Source(s) => !self.ui_state.hidden_sources.contains(s),
        }
    }

    /// How many notifications a filter row is about.
    pub fn filter_count(&self, row: &FilterRow) -> usize {
        self.notifications
            .iter()
            .filter(|n| match row {
                FilterRow::Level(l) => n.level == *l,
                FilterRow::Source(s) => source_kind(&n.source) == s,
            })
            .count()
    }

    /// Shows or hides the notifications of filter row `i`; remembered.
    fn toggle_filter_row(&mut self, i: usize) {
        match self.filter_rows().get(i) {
            Some(FilterRow::Level(l)) => {
                let mut levels = self.shown_levels();
                if !levels.remove(l) {
                    levels.insert(*l);
                }
                self.ui_state.notification_levels = Some(levels);
            }
            Some(FilterRow::Source(s)) => {
                if !self.ui_state.hidden_sources.remove(s) {
                    self.ui_state.hidden_sources.insert(s.clone());
                }
            }
            None => return,
        }
        self.notifications_index = 0;
        self.save_ui_state();
    }

    fn filter_key(&mut self, code: KeyCode) {
        let Some(index) = self.notification_filter else {
            return;
        };
        let last = self.filter_rows().len().saturating_sub(1);
        match code {
            KeyCode::Esc | KeyCode::Char('f') | KeyCode::Enter => self.notification_filter = None,
            KeyCode::Char('q') => self.should_quit = true,
            KeyCode::Up | KeyCode::Char('k') => {
                self.notification_filter = Some(index.saturating_sub(1))
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.notification_filter = Some((index + 1).min(last))
            }
            KeyCode::Char(' ') => self.toggle_filter_row(index),
            KeyCode::Char(c @ '1'..='5') => {
                let i = c as usize - '1' as usize;
                self.notification_filter = Some(i);
                self.toggle_filter_row(i);
            }
            KeyCode::Char('a') => {
                self.ui_state.notification_levels = Some(Level::ALL.into_iter().collect());
                self.ui_state.hidden_sources.clear();
                self.notifications_index = 0;
                self.save_ui_state();
            }
            _ => {}
        }
    }

    fn notifications_key(&mut self, code: KeyCode) {
        let selected = self
            .notification_order()
            .get(self.notifications_index)
            .map(|n| n.id);
        match code {
            KeyCode::Tab | KeyCode::BackTab | KeyCode::Esc => self.notifications_focused = false,
            KeyCode::Up | KeyCode::Char('k') => {
                self.notifications_index = self.notifications_index.saturating_sub(1)
            }
            KeyCode::Down | KeyCode::Char('j') => self.notifications_index += 1,
            KeyCode::Char('d') | KeyCode::Delete if selected.is_some() => {
                let ids = selected.into_iter().collect();
                self.send(Request::DismissNotification { ids }, Pending::Notice);
            }
            // All of those shown.
            KeyCode::Char('D') => {
                let ids = self.notification_order().iter().map(|n| n.id).collect();
                self.send(Request::DismissNotification { ids }, Pending::Notice);
            }
            KeyCode::Char('z') => {
                if let Some(id) = selected {
                    self.send(Request::SnoozeNotification { id }, Pending::Notice);
                }
            }
            KeyCode::Char('f') => self.notification_filter = Some(0),
            KeyCode::Char('q') => self.should_quit = true,
            _ => {}
        }
    }

    /// The main menu entries: label and what it opens.
    pub fn menu(&self) -> Vec<(&'static str, MenuAction)> {
        MENU.iter()
            .copied()
            .filter(|(_, action)| *action != MenuAction::Monitors || self.monitors_enabled)
            .filter(|(_, action)| {
                *action != MenuAction::Dashboard || !self.automations.cards.is_empty()
            })
            .collect()
    }

    fn activate(&mut self, index: usize) {
        let Some((_, action)) = self.menu().get(index).copied() else {
            return;
        };
        match action {
            MenuAction::Configuration => self.screen = Screen::Configuration,
            MenuAction::Monitors => self.screen = Screen::Monitors,
            MenuAction::Dashboard => self.screen = Screen::Dashboard,
            MenuAction::Automations => {
                self.screen = Screen::Automations;
                // Start on a rule rather than on its (open) file's row.
                if let Some(AutomationEntry::File(_)) = self.selected_entry()
                    && let Some((file, _)) = self.automation_entries().get(self.rules_index)
                    && !self.ui_state.collapsed.contains(file)
                    && self.automation_entries().len() > self.rules_index + 1
                {
                    self.rules_index += 1;
                }
            }
            MenuAction::Quit => self.should_quit = true,
        }
    }

    fn config_key(&mut self, code: KeyCode) {
        match code {
            KeyCode::Up | KeyCode::Char('k') => {
                self.config_index = self.config_index.saturating_sub(1)
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.config_index = (self.config_index + 1).min(CONFIG_MENU.len() - 1)
            }
            KeyCode::Enter => self.activate_config(self.config_index),
            KeyCode::Char(c @ '1'..='9') => {
                let i = c as usize - '1' as usize;
                if i < CONFIG_MENU.len() {
                    self.config_index = i;
                    self.activate_config(i);
                }
            }
            KeyCode::Esc => self.screen = Screen::MainMenu,
            KeyCode::Char('q') => self.should_quit = true,
            _ => {}
        }
    }

    fn activate_config(&mut self, index: usize) {
        match index {
            0 => self.screen = Screen::Available,
            1 => self.screen = Screen::MyDevices,
            2 => self.screen = Screen::Locations,
            _ => {}
        }
    }

    fn automations_key(&mut self, code: KeyCode) {
        match code {
            KeyCode::Esc => self.screen = Screen::MainMenu,
            KeyCode::Char('q') => self.should_quit = true,
            KeyCode::Char('m') => {
                self.rules_map = !self.rules_map;
                self.rules_scroll = 0;
            }
            KeyCode::Char('p') => {
                let paused = !self.automations.paused;
                self.send(Request::PauseAutomations { paused }, Pending::Notice);
            }
            KeyCode::Tab | KeyCode::BackTab if !self.rules_map => {
                self.variables_focused =
                    !self.variables_focused && !self.variable_entries().is_empty();
                // Into the variables: on a variable rather than its (open)
                // group's row.
                if self.variables_focused
                    && self.selected_variable().is_none()
                    && let Some(VariableEntry::Variable(_)) =
                        self.variable_entries().get(self.variables_index + 1)
                {
                    self.variables_index += 1;
                }
            }
            _ if self.variables_focused && !self.rules_map => self.variables_key(code),
            KeyCode::Up | KeyCode::Char('k') if self.rules_map => {
                self.rules_scroll = self.rules_scroll.saturating_sub(1)
            }
            KeyCode::Down | KeyCode::Char('j') if self.rules_map => {
                self.rules_scroll = self.rules_scroll.saturating_add(1)
            }
            KeyCode::PageUp if self.rules_map => {
                self.rules_scroll = self.rules_scroll.saturating_sub(10)
            }
            KeyCode::PageDown if self.rules_map => {
                self.rules_scroll = self.rules_scroll.saturating_add(10)
            }
            KeyCode::Char(c @ ('r' | 'c')) => {
                if let Some(AutomationEntry::Rule(i)) = self.selected_entry() {
                    let rule = self.automations.rules[i].name.clone();
                    // Ending a running delay switches things at once: asked first.
                    if c == 'c' && self.rule_state(&rule).is_some_and(|s| s.until.is_some()) {
                        self.confirm_timer = Some(rule);
                        return;
                    }
                    let request = if c == 'r' {
                        Request::RestartTimer { rule }
                    } else {
                        Request::CancelTimer { rule }
                    };
                    self.send(request, Pending::Notice);
                }
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.rules_index = self.rules_index.saturating_sub(1)
            }
            KeyCode::Down | KeyCode::Char('j') => self.rules_index += 1,
            KeyCode::Home => self.rules_index = 0,
            KeyCode::End => self.rules_index = usize::MAX,
            KeyCode::Enter | KeyCode::Char(' ')
                if matches!(self.selected_entry(), Some(AutomationEntry::File(_))) =>
            {
                self.fold_file(None)
            }
            KeyCode::Left | KeyCode::Char('h') => self.fold_file(Some(true)),
            KeyCode::Right | KeyCode::Char('l') => self.fold_file(Some(false)),
            KeyCode::Char('-') => self.fold_all(true),
            KeyCode::Char('+') => self.fold_all(false),
            _ => {}
        }
    }

    /// The card selected on the Dashboard...
    pub fn card(&self) -> Option<&crate::automation::CardInfo> {
        self.automations.cards.get(self.cards_index)
    }

    /// ...and what its widgets show.
    pub fn card_state(&self, id: &str) -> Option<&crate::automation::CardState> {
        self.card_states.iter().find(|s| s.id == id)
    }

    pub fn variable_info(&self, id: &str) -> Option<&crate::automation::VariableInfo> {
        self.automations.variables.iter().find(|v| v.id == id)
    }

    fn dashboard_key(&mut self, code: KeyCode) {
        let widgets = self.card().map_or(0, |r| r.widgets.len());
        if !self.widgets_focused {
            match code {
                KeyCode::Up | KeyCode::Char('k') => {
                    if self.cards_index > 0 {
                        self.cards_index -= 1;
                        self.widget_index = 0;
                    }
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    if self.cards_index + 1 < self.automations.cards.len() {
                        self.cards_index += 1;
                        self.widget_index = 0;
                    }
                }
                KeyCode::Tab | KeyCode::BackTab | KeyCode::Enter | KeyCode::Right
                    if widgets > 0 =>
                {
                    self.widgets_focused = true
                }
                KeyCode::Esc => self.screen = Screen::MainMenu,
                KeyCode::Char('q') => self.should_quit = true,
                _ => {}
            }
            return;
        }
        match code {
            KeyCode::Up | KeyCode::Char('k') => {
                self.widget_index = self.widget_index.saturating_sub(1)
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.widget_index = (self.widget_index + 1).min(widgets.saturating_sub(1))
            }
            KeyCode::Enter | KeyCode::Char(' ') => self.use_widget(true),
            KeyCode::Right | KeyCode::Char('+') => self.step_widget(true),
            KeyCode::Left | KeyCode::Char('-') => self.step_widget(false),
            KeyCode::PageUp => self.slide_tenth(true),
            KeyCode::PageDown => self.slide_tenth(false),
            KeyCode::Tab | KeyCode::BackTab | KeyCode::Esc => self.widgets_focused = false,
            KeyCode::Char('q') => self.should_quit = true,
            _ => {}
        }
    }

    /// Uses the selected widget: flips a toggle, presses a button, moves a
    /// selector to its next value (`forward`, wrapping around).
    fn use_widget(&mut self, forward: bool) {
        use crate::automation::WidgetKind;
        let Some(widget) = self
            .card()
            .and_then(|r| r.widgets.get(self.widget_index))
            .cloned()
        else {
            return;
        };
        match &widget.kind {
            WidgetKind::Toggle { variable } => {
                if let Some(Value::Bool(b)) = self.variable(variable).cloned() {
                    self.send_card_variable(variable, Value::Bool(!b));
                }
            }
            WidgetKind::Selector { variable } => {
                let Some(info) = self.variable_info(variable).cloned() else {
                    return;
                };
                let current = self.variable(variable).cloned();
                let next = match (&info.enumeration, &current) {
                    (Some(e), Some(Value::Text(t))) => {
                        let i = e.values.iter().position(|v| v == t).unwrap_or(0);
                        let n = e.values.len();
                        let j = if forward {
                            (i + 1) % n
                        } else {
                            (i + n - 1) % n
                        };
                        Some(Value::Text(e.values[j].clone()))
                    }
                    (None, Some(v)) => {
                        // At the end of the range: around to the other end.
                        let around = match (forward, info.min, info.max) {
                            (true, Some(min), _) => Some(Value::Number(min)),
                            (false, _, Some(max)) => Some(Value::Number(max)),
                            _ => None,
                        };
                        info.stepped(v, forward).or(around)
                    }
                    _ => None,
                };
                if let Some(next) = next.filter(|n| Some(n) != current.as_ref()) {
                    self.send_card_variable(variable, next);
                }
            }
            WidgetKind::Button { button } => {
                self.send(
                    Request::PressButton {
                        button: button.clone(),
                    },
                    Pending::Notice,
                );
            }
            WidgetKind::Display { .. } | WidgetKind::Image { .. } => {
                self.notice = Some(format!("{} only shows a value", widget.label));
            }
            WidgetKind::Slider { .. } => {
                self.notice = Some(format!(
                    "←→ move {} a step, PgUp/PgDn a tenth, or click on the bar",
                    widget.label
                ));
            }
        }
    }

    /// The selected widget's slider: its variable's info and value.
    fn selected_slider(&self) -> Option<(crate::automation::VariableInfo, Value)> {
        use crate::automation::WidgetKind;
        let Some(WidgetKind::Slider { variable }) = self
            .card()
            .and_then(|r| r.widgets.get(self.widget_index))
            .map(|w| &w.kind)
        else {
            return None;
        };
        Some((
            self.variable_info(variable)?.clone(),
            self.variable(variable)?.clone(),
        ))
    }

    /// PgUp/PgDn on a slider: a tenth of its range (at least a step).
    fn slide_tenth(&mut self, up: bool) {
        let Some((info, current)) = self.selected_slider() else {
            return;
        };
        let range = info.max.unwrap_or(0.0) - info.min.unwrap_or(0.0);
        let steps = (range / 10.0 / info.slider_step()).round().max(1.0);
        if let Some(next) = info.slid(&current, if up { steps } else { -steps }) {
            self.send_card_variable(&info.id, next);
        }
    }

    /// A click on a slider's bar: the value at that point.
    fn slide_to(&mut self, fraction: f64) {
        let Some((info, current)) = self.selected_slider() else {
            return;
        };
        if let Some(next) = info.slider_value(fraction).filter(|n| *n != current) {
            self.send_card_variable(&info.id, next);
        }
    }

    /// ←→ on a selector: the previous or next value, stopping at the ends;
    /// on a slider a step.
    fn step_widget(&mut self, up: bool) {
        use crate::automation::WidgetKind;
        if let Some((info, current)) = self.selected_slider() {
            if let Some(next) = info.slid(&current, if up { 1.0 } else { -1.0 }) {
                self.send_card_variable(&info.id, next);
            }
            return;
        }
        let Some(WidgetKind::Selector { variable }) = self
            .card()
            .and_then(|r| r.widgets.get(self.widget_index))
            .map(|w| w.kind.clone())
        else {
            return;
        };
        let (Some(info), Some(current)) = (
            self.variable_info(&variable).cloned(),
            self.variable(&variable).cloned(),
        ) else {
            return;
        };
        let next = match (&info.enumeration, &current) {
            (Some(e), Value::Text(t)) => {
                let i = e.values.iter().position(|v| v == t).unwrap_or(0);
                let j = if up {
                    (i + 1).min(e.values.len() - 1)
                } else {
                    i.saturating_sub(1)
                };
                (j != i).then(|| Value::Text(e.values[j].clone()))
            }
            _ => info.stepped(&current, up),
        };
        if let Some(next) = next {
            self.send_card_variable(&variable, next);
        }
    }

    fn send_card_variable(&mut self, id: &str, value: Value) {
        self.send(
            Request::SetVariable {
                name: id.to_string(),
                value,
                dashboard: true,
            },
            Pending::Notice,
        );
    }

    fn variables_key(&mut self, code: KeyCode) {
        match code {
            KeyCode::Up | KeyCode::Char('k') => {
                self.variables_index = self.variables_index.saturating_sub(1);
                return;
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.variables_index += 1;
                return;
            }
            _ => {}
        }
        // A group's row: it folds.
        let Some(index) = self.selected_variable() else {
            match code {
                KeyCode::Enter | KeyCode::Char(' ') => self.fold_group(None),
                KeyCode::Left | KeyCode::Char('h') => self.fold_group(Some(true)),
                KeyCode::Right | KeyCode::Char('l') => self.fold_group(Some(false)),
                KeyCode::Char('-') => self.fold_all_groups(true),
                KeyCode::Char('+') => self.fold_all_groups(false),
                _ => {}
            }
            return;
        };
        let info = &self.automations.variables[index];
        let name = info.id.clone();
        let current = self
            .variable(&name)
            .cloned()
            .unwrap_or(info.initial.clone());
        let choices = info.enumeration.as_ref().map(|e| e.values.clone());
        match code {
            KeyCode::Up | KeyCode::Char('k') => {
                self.variables_index = self.variables_index.saturating_sub(1)
            }
            KeyCode::Down | KeyCode::Char('j') => self.variables_index += 1,
            KeyCode::Enter | KeyCode::Char(' ') | KeyCode::Char('e') => match current {
                // An enumeration: pick one of its values.
                Value::Text(now) if choices.is_some() => {
                    let index = choices
                        .unwrap_or_default()
                        .iter()
                        .position(|v| *v == now)
                        .unwrap_or(0);
                    self.variable_choice = Some(index);
                }
                Value::Bool(b) => {
                    self.send(
                        Request::SetVariable {
                            name,
                            value: Value::Bool(!b),
                            dashboard: false,
                        },
                        Pending::Notice,
                    );
                }
                other => self.variable_edit = Some(other.to_string()),
            },
            // A number with a step: a step up or down, within its range.
            KeyCode::Right | KeyCode::Left | KeyCode::Char('+' | '-' | 'l' | 'h') => {
                let up = matches!(code, KeyCode::Right | KeyCode::Char('+' | 'l'));
                let (stepped, has_step) = (info.stepped(&current, up), info.step.is_some());
                let label = info.name.clone();
                match stepped {
                    Some(value) => {
                        self.send(
                            Request::SetVariable {
                                name,
                                value,
                                dashboard: false,
                            },
                            Pending::Notice,
                        );
                    }
                    None if !has_step => {}
                    None => {
                        let side = if up { "highest" } else { "lowest" };
                        self.notice = Some(format!("{label} is at its {side} already"));
                    }
                }
            }
            _ => {}
        }
    }

    /// Typing a new value for the selected variable.
    fn variable_edit_key(&mut self, key: KeyEvent) {
        let selected = self.selected_variable();
        let Some(input) = &mut self.variable_edit else {
            return;
        };
        match key.code {
            KeyCode::Esc => self.variable_edit = None,
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => input.clear(),
            KeyCode::Char(c) => input.push(c),
            KeyCode::Backspace => {
                input.pop();
            }
            KeyCode::Enter => {
                let Some(info) = selected.map(|i| &self.automations.variables[i]) else {
                    self.variable_edit = None;
                    return;
                };
                let value = match &info.initial {
                    Value::Number(_) => match input.trim().replace(',', ".").parse::<f64>() {
                        Ok(n) if n.is_finite() => Value::Number(n),
                        _ => {
                            self.notice = Some(format!("{} holds a number", info.name));
                            return;
                        }
                    },
                    _ => Value::Text(input.clone()),
                };
                let name = info.id.clone();
                self.variable_edit = None;
                self.send(
                    Request::SetVariable {
                        name,
                        value,
                        dashboard: false,
                    },
                    Pending::Notice,
                );
            }
            _ => {}
        }
    }

    /// The value of the variable with ID `id`.
    pub fn variable(&self, id: &str) -> Option<&Value> {
        self.variables.iter().find(|(n, _)| n == id).map(|(_, v)| v)
    }

    /// The values of the selected variable's enumeration, when choosing one.
    pub fn variable_choices(&self) -> Option<&[String]> {
        self.variable_choice?;
        let info = self.automations.variables.get(self.selected_variable()?)?;
        info.enumeration.as_ref().map(|e| e.values.as_slice())
    }

    fn variable_choice_key(&mut self, code: KeyCode) {
        let Some(index) = self.variable_choice else {
            return;
        };
        let count = self.variable_choices().map_or(0, <[String]>::len);
        match code {
            KeyCode::Esc => self.variable_choice = None,
            KeyCode::Up | KeyCode::Char('k') => {
                self.variable_choice = Some(index.saturating_sub(1))
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.variable_choice = Some((index + 1).min(count.saturating_sub(1)))
            }
            KeyCode::Enter | KeyCode::Char(' ') => self.choose_variable_value(index),
            _ => {}
        }
    }

    /// Sets the selected variable to value `index` of its enumeration.
    fn choose_variable_value(&mut self, index: usize) {
        let value = self.variable_choices().and_then(|c| c.get(index)).cloned();
        self.variable_choice = None;
        let (Some(value), Some(info)) = (
            value,
            self.selected_variable()
                .map(|i| &self.automations.variables[i]),
        ) else {
            return;
        };
        let name = info.id.clone();
        self.send(
            Request::SetVariable {
                name,
                value: Value::Text(value),
                dashboard: false,
            },
            Pending::Notice,
        );
    }

    /// The state of the rule named `name`, if the daemon worked it out.
    pub fn rule_state(&self, name: &str) -> Option<&RuleState> {
        self.rule_states.iter().find(|s| s.name == name)
    }

    /// The automation files in display order: those of the folder, then
    /// any other a rule, trigger or variable names.
    pub fn automation_files(&self) -> Vec<String> {
        let a = &self.automations;
        let mut names: Vec<String> = a.files.iter().map(|f| f.name.clone()).collect();
        let others = a
            .rules
            .iter()
            .map(|r| &r.file)
            .chain(a.triggers.iter().map(|t| &t.file))
            .chain(a.variables.iter().filter_map(|v| v.file.as_ref()));
        for name in others {
            if !names.contains(name) {
                names.push(name.clone());
            }
        }
        names
    }

    /// The rules and triggers as listed (by file, rules first), with their
    /// file; `rules_index` is a position in it.
    /// The file selected in the rule box (its row, or one of its rules
    /// or triggers): the variable box shows what is in its scope.
    pub fn scope_file(&self) -> Option<String> {
        self.automation_entries()
            .get(self.rules_index)
            .map(|(file, _)| file.clone())
    }

    /// The variable box's groups: the global variables (`None`), then the
    /// selected file's own, if it has any.
    pub fn variable_groups(&self) -> Vec<Option<String>> {
        let variables = &self.automations.variables;
        let mut groups = Vec::new();
        if variables.iter().any(|v| v.file.is_none()) {
            groups.push(None);
        }
        if let Some(file) = self.scope_file()
            && variables.iter().any(|v| v.file.as_ref() == Some(&file))
        {
            groups.push(Some(file));
        }
        groups
    }

    /// The variables (IDs) the rule or trigger selected in the rule box
    /// reads or sets.
    pub fn used_variables(&self) -> Vec<String> {
        let a = &self.automations;
        let (inputs, sets): (&[crate::automation::RuleInput], Vec<&String>) =
            match self.selected_entry() {
                Some(AutomationEntry::Rule(i)) => {
                    let r = &a.rules[i];
                    (&r.inputs, r.sets_on.iter().chain(&r.sets_off).collect())
                }
                Some(AutomationEntry::Trigger(i)) => {
                    let t = &a.triggers[i];
                    (&t.inputs, t.sets.iter().collect())
                }
                _ => return Vec::new(),
            };
        inputs
            .iter()
            .filter_map(|i| match &i.source {
                InputSource::Variable(id) => Some(id.clone()),
                _ => None,
            })
            .chain(sets.into_iter().cloned())
            .collect()
    }

    /// A group's name as shown and remembered: "Global" or the file.
    pub fn group_name(group: &Option<String>) -> &str {
        group.as_deref().unwrap_or(GLOBAL_GROUP)
    }

    /// The rows of the variable box: each group, then (unless it's
    /// collapsed) its variables.
    pub fn variable_entries(&self) -> Vec<VariableEntry> {
        let mut entries = Vec::new();
        for (n, group) in self.variable_groups().iter().enumerate() {
            entries.push(VariableEntry::Group(n));
            if self
                .ui_state
                .collapsed_variables
                .contains(Self::group_name(group))
            {
                continue;
            }
            for (i, v) in self.automations.variables.iter().enumerate() {
                if v.file == *group {
                    entries.push(VariableEntry::Variable(i));
                }
            }
        }
        entries
    }

    /// The variable selected in the variable box (an index into
    /// `automations.variables`), unless a group's row is.
    pub fn selected_variable(&self) -> Option<usize> {
        match self.variable_entries().get(self.variables_index)? {
            VariableEntry::Variable(i) => Some(*i),
            VariableEntry::Group(_) => None,
        }
    }

    /// The group of the selected row of the variable box.
    fn selected_group(&self) -> Option<Option<String>> {
        let groups = self.variable_groups();
        match self.variable_entries().get(self.variables_index)? {
            VariableEntry::Group(n) => groups.get(*n).cloned(),
            VariableEntry::Variable(i) => Some(self.automations.variables[*i].file.clone()),
        }
    }

    /// Collapses, expands (or toggles, `None`) the selected row's group,
    /// and selects the group's row.
    fn fold_group(&mut self, collapse: Option<bool>) {
        let Some(group) = self.selected_group() else {
            return;
        };
        let name = Self::group_name(&group).to_string();
        let set = &mut self.ui_state.collapsed_variables;
        let collapse = collapse.unwrap_or(!set.contains(&name));
        if collapse {
            set.insert(name);
        } else {
            set.remove(&name);
        }
        self.select_group(&group);
        self.save_ui_state();
    }

    /// Collapses or expands every group of the variable box.
    fn fold_all_groups(&mut self, collapse: bool) {
        let group = self.selected_group();
        self.ui_state.collapsed_variables = if collapse {
            self.variable_groups()
                .iter()
                .map(|g| Self::group_name(g).to_string())
                .collect()
        } else {
            Default::default()
        };
        if let Some(group) = group {
            self.select_group(&group);
        }
        self.save_ui_state();
    }

    fn select_group(&mut self, group: &Option<String>) {
        let groups = self.variable_groups();
        if let Some(i) = self
            .variable_entries()
            .iter()
            .position(|e| matches!(e, VariableEntry::Group(n) if groups.get(*n) == Some(group)))
        {
            self.variables_index = i;
        }
    }

    /// The rows of the rule box: each file, then (unless it's collapsed)
    /// its rules and triggers.
    pub fn automation_entries(&self) -> Vec<(String, AutomationEntry)> {
        let a = &self.automations;
        let mut entries = Vec::new();
        for (n, file) in self.automation_files().into_iter().enumerate() {
            entries.push((file.clone(), AutomationEntry::File(n)));
            if self.ui_state.collapsed.contains(&file) {
                continue;
            }
            for (i, r) in a.rules.iter().enumerate() {
                if r.file == file {
                    entries.push((file.clone(), AutomationEntry::Rule(i)));
                }
            }
            for (i, t) in a.triggers.iter().enumerate() {
                if t.file == file {
                    entries.push((file.clone(), AutomationEntry::Trigger(i)));
                }
            }
        }
        entries
    }

    /// Collapses (`Some(true)`), expands (`Some(false)`) or toggles (`None`)
    /// the file of the selected row, and selects the file's row.
    fn fold_file(&mut self, collapse: Option<bool>) {
        let entries = self.automation_entries();
        let Some((file, _)) = entries.get(self.rules_index).cloned() else {
            return;
        };
        let collapse = collapse.unwrap_or(!self.ui_state.collapsed.contains(&file));
        if collapse {
            self.ui_state.collapsed.insert(file.clone());
        } else {
            self.ui_state.collapsed.remove(&file);
        }
        if let Some(i) = self
            .automation_entries()
            .iter()
            .position(|(f, e)| *f == file && matches!(e, AutomationEntry::File(_)))
        {
            self.rules_index = i;
        }
        self.save_ui_state();
    }

    /// Collapses or expands every file.
    fn fold_all(&mut self, collapse: bool) {
        let file = self
            .automation_entries()
            .get(self.rules_index)
            .map(|(f, _)| f.clone());
        self.ui_state.collapsed = if collapse {
            self.automation_files().into_iter().collect()
        } else {
            Default::default()
        };
        // Stay on the same file.
        if let Some(file) = file
            && let Some(i) = self
                .automation_entries()
                .iter()
                .position(|(f, e)| *f == file && matches!(e, AutomationEntry::File(_)))
        {
            self.rules_index = i;
        }
        self.save_ui_state();
    }

    fn save_ui_state(&self) {
        let Some(path) = &self.ui_state_path else {
            return;
        };
        let text = format!(
            "# Remembered by the TUI between runs.\n\n{}",
            toml::to_string(&self.ui_state).unwrap_or_default()
        );
        if let Err(e) = std::fs::write(path, text) {
            eprintln!("Can't write {}: {e}", path.display());
        }
    }

    pub fn selected_entry(&self) -> Option<AutomationEntry> {
        self.automation_entries()
            .get(self.rules_index)
            .map(|(_, e)| *e)
    }

    /// Whether trigger `name` fired in the last few seconds.
    pub fn trigger_just_fired(&self, name: &str) -> bool {
        self.trigger_seen_firing
            .get(name)
            .is_some_and(|t| t.elapsed() < TRIGGER_HIGHLIGHT)
    }

    pub fn trigger_state(&self, name: &str) -> Option<&TriggerState> {
        self.trigger_states.iter().find(|s| s.name == name)
    }

    fn available_key(&mut self, code: KeyCode, confirm: Option<Confirm>) {
        if self.filtering {
            match code {
                KeyCode::Esc => {
                    self.filtering = false;
                    self.filter.clear();
                }
                KeyCode::Enter => self.filtering = false,
                KeyCode::Backspace => {
                    self.filter.pop();
                }
                KeyCode::Char(c) => self.filter.push(c),
                _ => {}
            }
            self.avail_index = 0;
            return;
        }
        match code {
            KeyCode::Esc => self.screen = Screen::Configuration,
            KeyCode::Char('q') => self.should_quit = true,
            KeyCode::Tab | KeyCode::BackTab | KeyCode::Left | KeyCode::Right => {
                self.focus = match self.focus {
                    Pane::Available => Pane::Mine,
                    Pane::Mine => Pane::Available,
                }
            }
            KeyCode::Up | KeyCode::Char('k') => {
                let i = self.focused_index();
                *i = i.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => *self.focused_index() += 1,
            KeyCode::Char('/') => {
                self.focus = Pane::Available;
                self.filtering = true;
            }
            KeyCode::Char('a') | KeyCode::Enter if self.focus == Pane::Available => {
                self.add_highlighted()
            }
            KeyCode::Char('d') | KeyCode::Delete if self.focus == Pane::Mine => {
                self.remove_device(self.mine_index, confirm)
            }
            KeyCode::Char('r') if self.focus == Pane::Mine => self.start_rename(self.mine_index),
            KeyCode::Char('l') if self.focus == Pane::Mine => self.open_picker(self.mine_index),
            _ => {}
        }
    }

    fn devices_key(&mut self, code: KeyCode, confirm: Option<Confirm>) {
        if self.values_focused {
            return self.values_key(code);
        }
        let before = self.my_device().map(|d| d.id.clone());
        self.devices_list_key(code, confirm);
        self.after_device_move(before);
    }

    /// A different device selected: its values are shown from the top.
    fn after_device_move(&mut self, before: Option<String>) {
        if self.my_device().map(|d| d.id.clone()) != before {
            self.values_index = 0;
            self.values_offset.set(0);
        }
    }

    /// The rows of the selected device's Values box: each value's key, and
    /// `None` for the "not in model" heading.
    pub fn detail_rows(&self) -> Vec<Option<String>> {
        self.my_device()
            .and_then(|d| self.nodes.get(&d.id))
            .map(value_keys)
            .unwrap_or_default()
    }

    /// Keys in the Values box: moving and scrolling, Enter for a graph.
    fn values_key(&mut self, code: KeyCode) {
        let rows = self.detail_rows();
        if rows.is_empty() {
            self.values_focused = false;
            return;
        }
        let last = rows.len() - 1;
        match code {
            KeyCode::Tab | KeyCode::BackTab | KeyCode::Esc => self.values_focused = false,
            KeyCode::Char('q') => self.should_quit = true,
            // The selected device's own keys work here too: add to its
            // model, control it.
            KeyCode::Char('M') | KeyCode::Char('c') => self.devices_list_key(code, None),
            KeyCode::Enter | KeyCode::Char('h') => {
                let key = rows.get(self.values_index).cloned().flatten();
                if let (Some(device), Some(key)) = (self.my_device(), key) {
                    let id = device.id.clone();
                    self.open_history_for(&id, Some(&key));
                }
            }
            code => {
                let old = self.values_index.min(last);
                let mut index = moved(old, code, last);
                // Past the heading row, in the direction moved.
                if rows[index].is_none() {
                    index = if index >= old && index < last {
                        index + 1
                    } else if index > 0 {
                        index - 1
                    } else {
                        index + 1
                    };
                }
                self.values_index = index.min(last);
            }
        }
    }

    fn devices_list_key(&mut self, code: KeyCode, confirm: Option<Confirm>) {
        match code {
            KeyCode::Tab | KeyCode::BackTab => {
                let rows = self.detail_rows();
                if !rows.is_empty() {
                    self.values_focused = true;
                    let i = self.values_index.min(rows.len() - 1);
                    self.values_index = if rows[i].is_some() { i } else { i + 1 };
                }
            }
            KeyCode::Char('d') | KeyCode::Delete => {
                if let Some(i) = self.my_device_index() {
                    self.remove_device(i, confirm);
                }
            }
            KeyCode::Esc => self.screen = Screen::Configuration,
            KeyCode::Char('q') => self.should_quit = true,
            KeyCode::Up | KeyCode::Char('k') => {
                self.devices_index = self.devices_index.saturating_sub(1)
            }
            KeyCode::Down | KeyCode::Char('j') => self.devices_index += 1,
            KeyCode::Char('r') | KeyCode::Enter => {
                if let Some(i) = self.my_device_index() {
                    self.start_rename(i);
                }
            }
            KeyCode::Char('s') => self.sort_devices_by(self.devices_sort.column.next()),
            KeyCode::Char('S') => self.sort_devices_by(self.devices_sort.column),
            KeyCode::Char('h') => self.open_history(),
            KeyCode::Char('c') => self.open_device_control(),
            KeyCode::Char('M') => {
                if let Some(device) = self.my_device() {
                    let device_id = device.id.clone();
                    self.send(Request::AddToModel { device_id }, Pending::Notice);
                }
            }
            KeyCode::Char('l') => {
                if let Some(i) = self.my_device_index() {
                    self.open_picker(i);
                }
            }
            _ => {}
        }
    }

    /// The current value of `key` of a device named as in scripts: a
    /// device ID, "Location/Name" or a name only one device has.
    pub fn device_value(&self, spec: &str, key: &str) -> Option<&Value> {
        let id = self.device_id(spec)?;
        self.nodes.get(&id)?.properties.get(key).map(|p| &p.value)
    }

    /// Whether `key` of a device (as written in a script) is one of its
    /// values, to compare with what a rule wants: not when its mapper only
    /// takes it with others (e.g. `transition`).
    pub fn is_device_value(&self, spec: &str, key: &str) -> bool {
        match self.device_id(spec).and_then(|id| self.controls.get(&id)) {
            Some(specs) => specs.iter().any(|s| s.key == key),
            None => true,
        }
    }

    /// The ID of a device as written in a script: an ID, "Location/Name" or
    /// a name of one device.
    fn device_id(&self, spec: &str) -> Option<String> {
        Some(if self.nodes.contains_key(spec) {
            spec.to_string()
        } else {
            let label = |d: &SavedDevice| {
                let location = d
                    .location
                    .as_ref()
                    .and_then(|l| self.locations.iter().find(|x| &x.id == l));
                match location {
                    Some(l) => format!("{}/{}", l.name, d.display_name()),
                    None => d.display_name().to_string(),
                }
            };
            let by_label: Vec<_> = self
                .selected
                .iter()
                .filter(|d| label(d).eq_ignore_ascii_case(spec.trim()))
                .collect();
            let by_name: Vec<_> = self
                .selected
                .iter()
                .filter(|d| d.display_name().eq_ignore_ascii_case(spec.trim()))
                .collect();
            match (by_label.as_slice(), by_name.as_slice()) {
                ([d], _) | ([], [d]) => d.id.clone(),
                _ => return None,
            }
        })
    }

    /// The values of a device that can be set, as the daemon says (through
    /// the device's mapper).
    pub fn settable_values(&self, device_id: &str) -> Vec<crate::model::ValueSpec> {
        self.controls.get(device_id).cloned().unwrap_or_default()
    }

    fn open_device_control(&mut self) {
        let Some(device) = self.my_device() else {
            return;
        };
        let id = device.id.clone();
        if self.settable_values(&id).is_empty() {
            self.notice = Some(
                "No values of this device can be set (no mapper is for it, or its catalog \
                 entry has none that can be set)"
                    .into(),
            );
            return;
        }
        self.device_control = Some(DeviceControl {
            device_id: id,
            index: 0,
            input: None,
        });
    }

    fn device_control_key(&mut self, key: KeyEvent) {
        let Some(control) = self.device_control.clone() else {
            return;
        };
        let values = self.settable_values(&control.device_id);
        let Some(spec) = values.get(control.index.min(values.len().saturating_sub(1))) else {
            self.device_control = None;
            return;
        };
        let current = self
            .nodes
            .get(&control.device_id)
            .and_then(|n| n.properties.get(&spec.key))
            .map(|p| p.value.clone());
        let set = |c: &mut Option<DeviceControl>, f: &dyn Fn(&mut DeviceControl)| {
            if let Some(c) = c {
                f(c);
            }
        };
        match (&control.input, key.code) {
            // Typing (or choosing) a value.
            (Some(_), KeyCode::Esc) => set(&mut self.device_control, &|c| c.input = None),
            (Some(input), KeyCode::Enter) => {
                let value = match spec.ty {
                    crate::model::ValueType::Number => match input.trim().parse::<f64>() {
                        Ok(n) => Value::Number(n),
                        Err(_) => {
                            self.notice = Some(format!("{} needs a number", spec.key));
                            return;
                        }
                    },
                    _ => Value::Text(input.clone()),
                };
                set(&mut self.device_control, &|c| c.input = None);
                self.send_device_value(&control.device_id, &spec.key, value);
            }
            (Some(input), KeyCode::Left | KeyCode::Right) if spec.values.is_some() => {
                let choices = spec.values.clone().unwrap_or_default();
                let at = choices.iter().position(|v| v == input).unwrap_or(0);
                let next = if key.code == KeyCode::Right {
                    (at + 1) % choices.len()
                } else {
                    (at + choices.len() - 1) % choices.len()
                };
                let choice = choices[next].clone();
                set(&mut self.device_control, &|c| {
                    c.input = Some(choice.clone())
                });
            }
            (Some(_), KeyCode::Char('u')) if key.modifiers.contains(KeyModifiers::CONTROL) => {
                set(&mut self.device_control, &|c| c.input = Some(String::new()))
            }
            (Some(_), KeyCode::Backspace) => set(&mut self.device_control, &|c| {
                if let Some(i) = &mut c.input {
                    i.pop();
                }
            }),
            (Some(_), KeyCode::Char(ch))
                if spec.values.is_none() && !key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                set(&mut self.device_control, &|c| {
                    if let Some(i) = &mut c.input {
                        i.push(ch);
                    }
                })
            }
            (Some(_), _) => {}
            // Choosing which value.
            (None, KeyCode::Esc | KeyCode::Char('c')) => self.device_control = None,
            (None, KeyCode::Char('q')) => self.should_quit = true,
            (None, KeyCode::Up | KeyCode::Char('k')) => set(&mut self.device_control, &|c| {
                c.index = c.index.saturating_sub(1)
            }),
            (None, KeyCode::Down | KeyCode::Char('j')) => {
                let last = values.len() - 1;
                set(&mut self.device_control, &|c| {
                    c.index = (c.index + 1).min(last)
                })
            }
            (None, KeyCode::Enter | KeyCode::Char(' ')) => match spec.ty {
                // On/off: the other one, as the device writes it.
                crate::model::ValueType::Bool => {
                    let on_text = spec.true_value.clone().unwrap_or_else(|| "ON".into());
                    let off_text = spec.false_value.clone().unwrap_or_else(|| "OFF".into());
                    let is_on = match &current {
                        Some(Value::Bool(b)) => *b,
                        Some(Value::Text(t)) => t.eq_ignore_ascii_case(&on_text),
                        _ => false,
                    };
                    let value = match &current {
                        Some(Value::Bool(_)) if spec.true_value.is_none() => Value::Bool(!is_on),
                        _ => Value::Text(if is_on { off_text } else { on_text }),
                    };
                    self.send_device_value(&control.device_id, &spec.key, value);
                }
                _ => {
                    let start = match (&current, &spec.values) {
                        (Some(Value::Null) | None, Some(choices)) => {
                            choices.first().cloned().unwrap_or_default()
                        }
                        (Some(Value::Null) | None, None) => String::new(),
                        (Some(v), _) => v.to_string(),
                    };
                    set(&mut self.device_control, &|c| c.input = Some(start.clone()));
                }
            },
            (None, _) => {}
        }
    }

    fn send_device_value(&mut self, device_id: &str, key: &str, value: Value) {
        self.send(
            Request::SetDeviceValue {
                device_id: device_id.to_string(),
                key: key.to_string(),
                value,
            },
            Pending::Notice,
        );
    }

    fn open_history(&mut self) {
        if let Some(device) = self.my_device() {
            let id = device.id.clone();
            self.open_history_for(&id, None);
        }
    }

    /// Opens the History screen of a device in My devices, with one value
    /// selected (and its graph shown) or all values.
    pub fn open_history_for(&mut self, device_id: &str, key: Option<&str>) {
        if !self.synced {
            self.notice = Some("Not connected to the daemon".into());
            return;
        }
        if self.history_backend.is_none() {
            self.notice = Some("History is not enabled in the daemon's config".into());
            return;
        }
        if !self.is_selected(device_id) {
            self.notice = Some("Add the device to My devices to record its history".into());
            return;
        }
        // Older values may have been recorded before; show them, but say why
        // there are no new ones.
        if let Some(key) = key
            && let Some(reason) = self
                .nodes
                .get(device_id)
                .and_then(|n| n.recognition.not_recorded(key))
        {
            self.notice = Some(reason);
        }
        let mut view = HistoryView::new(device_id.to_string(), self.history_range);
        view.loaded = false;
        if key.is_some() {
            view.focus = HistoryPane::Changes;
        }
        self.history_view = Some(view);
        self.request_history(key.map(str::to_string), key.map(str::to_string));
        self.screen = Screen::History;
    }

    fn set_range(&mut self, range: usize) {
        let range = range.min(RANGES.len() - 1);
        self.history_range = range;
        if let Some(view) = &mut self.history_view {
            view.range = range;
            view.scroll = 0;
        }
        self.refresh_history();
        for i in 0..self.history_marks.len() {
            self.request_mark(i);
        }
    }

    /// Asks the daemon for marked value `i`'s changes over the range.
    fn request_mark(&mut self, i: usize) {
        let Some(mark) = self.history_marks.get(i) else {
            return;
        };
        let (device_id, key) = (mark.device_id.clone(), mark.key.clone());
        let query = HistoryQuery {
            device_id: device_id.clone(),
            key: Some(key.clone()),
            range_ms: RANGES[self.history_range].1,
            end_ms: None,
        };
        let id = self.send(
            Request::History(query),
            Pending::HistoryMark { device_id, key },
        );
        if let (Some(mark), Some(id)) = (self.history_marks.get_mut(i), id) {
            mark.view.request = Some(id);
        }
    }

    /// Marks the History screen's selected value, or unmarks it.
    fn toggle_mark(&mut self) {
        let Some(view) = &self.history_view else {
            return;
        };
        let Some(key) = view.selected_key().map(|k| k.key.clone()) else {
            self.notice = Some("Choose a value to mark (not All values)".into());
            return;
        };
        let device_id = view.device_id.clone();
        if let Some(i) = self
            .history_marks
            .iter()
            .position(|m| m.device_id == device_id && m.key == key)
        {
            self.history_marks.remove(i);
            return;
        }
        if self.history_marks.len() >= MAX_HISTORY_MARKS {
            self.notice = Some(format!("At most {MAX_HISTORY_MARKS} values can be marked"));
            return;
        }
        let mut view = HistoryView::new(device_id.clone(), self.history_range);
        view.loaded = false;
        self.history_marks.push(HistoryMark {
            device_id,
            key,
            view,
        });
        self.request_mark(self.history_marks.len() - 1);
    }

    /// Whether `key` of `device_id` is marked on the History screen.
    pub fn is_marked(&self, device_id: &str, key: &str) -> bool {
        self.history_marks
            .iter()
            .any(|m| m.device_id == device_id && m.key == key)
    }

    /// My devices for the History screen's device list, by name.
    pub fn history_device_list(&self) -> Vec<&SavedDevice> {
        let mut devices: Vec<&SavedDevice> = self.selected.iter().collect();
        devices.sort_by_key(|d| d.display_name().to_lowercase());
        devices
    }

    fn history_devices_key(&mut self, code: KeyCode) {
        let Some(index) = &mut self.history_devices else {
            return;
        };
        let count = self.selected.len();
        match code {
            KeyCode::Esc | KeyCode::Char('o') => self.history_devices = None,
            KeyCode::Up | KeyCode::Char('k') => *index = index.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => {
                *index = (*index + 1).min(count.saturating_sub(1))
            }
            KeyCode::Enter => {
                let i = *index;
                self.choose_history_device(i);
            }
            _ => {}
        }
    }

    /// Switches the History screen to entry `i` of the device list.
    fn choose_history_device(&mut self, i: usize) {
        self.history_devices = None;
        let Some(id) = self.history_device_list().get(i).map(|d| d.id.clone()) else {
            return;
        };
        self.open_history_for(&id, None);
    }

    /// Asks the daemon for the History screen's data again.
    pub fn refresh_history(&mut self) {
        let key = self
            .history_view
            .as_ref()
            .and_then(|v| v.selected_key())
            .map(|k| k.key.clone());
        self.request_history(key, None);
    }

    fn request_history(&mut self, key: Option<String>, wanted: Option<String>) {
        let Some(view) = &self.history_view else {
            return;
        };
        let device_id = view.device_id.clone();
        let query = HistoryQuery {
            device_id: device_id.clone(),
            key,
            range_ms: RANGES[view.range].1,
            end_ms: None,
        };
        let id = self.send(
            Request::History(query),
            Pending::History { device_id, wanted },
        );
        if let (Some(view), Some(id)) = (&mut self.history_view, id) {
            view.request = Some(id);
        }
    }

    /// Called about once a second.
    pub fn on_tick(&mut self) {
        // Keep the History screen current, one request at a time.
        if self.screen == Screen::History
            && self.synced
            && self
                .history_view
                .as_ref()
                .is_some_and(|v| v.request.is_none())
        {
            self.refresh_history();
        }
        if self.screen == Screen::History && self.synced {
            for i in 0..self.history_marks.len() {
                if self.history_marks[i].view.request.is_none() {
                    self.request_mark(i);
                }
            }
        }
    }

    fn history_key(&mut self, code: KeyCode) {
        let Some(view) = &mut self.history_view else {
            self.screen = Screen::MyDevices;
            return;
        };
        match code {
            KeyCode::Esc => {
                self.screen = Screen::MyDevices;
                self.history_view = None;
                return;
            }
            KeyCode::Char('q') => {
                self.should_quit = true;
                return;
            }
            KeyCode::Char(' ') => {
                self.toggle_mark();
                return;
            }
            KeyCode::Char('x') => {
                self.history_marks.clear();
                return;
            }
            KeyCode::Char('o') => {
                let current = view.device_id.clone();
                let index = self
                    .history_device_list()
                    .iter()
                    .position(|d| d.id == current)
                    .unwrap_or(0);
                self.history_devices = Some(index);
                return;
            }
            // With marked values the graphs replace the changes list.
            KeyCode::Tab | KeyCode::BackTab | KeyCode::Left | KeyCode::Right | KeyCode::Enter
                if !self.history_marks.is_empty() =>
            {
                view.focus = HistoryPane::Values;
                return;
            }
            KeyCode::Tab | KeyCode::BackTab | KeyCode::Left | KeyCode::Right => {
                view.focus = match view.focus {
                    HistoryPane::Values => HistoryPane::Changes,
                    HistoryPane::Changes => HistoryPane::Values,
                };
                return;
            }
            KeyCode::Enter if view.focus == HistoryPane::Values => {
                view.focus = HistoryPane::Changes;
                return;
            }
            KeyCode::Char(c @ '1'..='9') => {
                self.set_range(c as usize - '1' as usize);
                return;
            }
            // + zooms in (shorter range), - zooms out.
            KeyCode::Char('+') | KeyCode::Char('=') => {
                let range = view.range.saturating_sub(1);
                self.set_range(range);
                return;
            }
            KeyCode::Char('-') => {
                let range = view.range + 1;
                self.set_range(range);
                return;
            }
            _ => {}
        }
        match view.focus {
            HistoryPane::Values => {
                let last = view.keys.len(); // entry 0 is "All values"
                let before = view.key_index;
                view.key_index = moved(view.key_index, code, last);
                if view.key_index != before {
                    view.scroll = 0;
                    self.refresh_history();
                }
            }
            HistoryPane::Changes => {
                view.scroll = moved(view.scroll, code, view.rows.len().saturating_sub(1));
            }
        }
    }

    fn focused_index(&mut self) -> &mut usize {
        match self.focus {
            Pane::Available => &mut self.avail_index,
            Pane::Mine => &mut self.mine_index,
        }
    }

    fn add_highlighted(&mut self) {
        let Some(node) = self.available().get(self.avail_index).copied() else {
            return;
        };
        // Suggest the product name: more useful than e.g. a Zigbee address.
        let input = node
            .recognition
            .product
            .clone()
            .unwrap_or_else(|| node.name.clone());
        let mut naming = Naming::new(NamingTarget::Add(node.id.clone()), input);
        // The location starts empty (none) for every new device.
        naming.location = Some(String::new());
        self.naming = Some(naming);
    }

    fn start_rename(&mut self, index: usize) {
        if let Some(device) = self.selected.get(index) {
            let target = NamingTarget::Rename(device.id.clone());
            self.naming = Some(Naming::new(target, device.display_name().to_string()));
        }
    }

    fn naming_key(&mut self, key: KeyEvent) {
        let Some(naming) = self.naming.as_mut() else {
            return;
        };
        // Tab moves between the fields (when there are more than one).
        let fields = naming.fields();
        if matches!(key.code, KeyCode::Tab | KeyCode::BackTab) && fields.len() > 1 {
            let at = fields.iter().position(|f| *f == naming.field).unwrap_or(0);
            let n = fields.len();
            let next = if key.code == KeyCode::Tab {
                at + 1
            } else {
                at + n - 1
            };
            naming.field = fields[next % n];
            return;
        }
        // ↑↓ in the location field step through the locations (and none).
        if naming.field == NamingField::Location
            && matches!(key.code, KeyCode::Up | KeyCode::Down)
            && !naming.saving
        {
            let names: Vec<&str> = std::iter::once("")
                .chain(self.locations.iter().map(|l| l.name.as_str()))
                .collect();
            let text = naming.location.as_deref().unwrap_or_default();
            let at = names
                .iter()
                .position(|n| n.eq_ignore_ascii_case(text.trim()));
            let next = match (key.code, at) {
                (KeyCode::Down, Some(i)) => (i + 1) % names.len(),
                (KeyCode::Up, Some(i)) => (i + names.len() - 1) % names.len(),
                (KeyCode::Down, None) => 1.min(names.len() - 1),
                _ => 0,
            };
            naming.location = Some(names[next].to_string());
            naming.error = None;
            return;
        }
        let field = naming.field;
        let text = match field {
            NamingField::Location => naming.location.get_or_insert_with(String::new),
            NamingField::Id => naming.id.get_or_insert_with(String::new),
            NamingField::Name => &mut naming.input,
        };
        let edited = match key.code {
            KeyCode::Esc => {
                self.naming = None;
                return;
            }
            _ if naming.saving => false,
            KeyCode::Enter => {
                self.finish_naming();
                return;
            }
            KeyCode::Backspace => text.pop().is_some(),
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                text.clear();
                true
            }
            KeyCode::Char(c)
                if !key.modifiers.contains(KeyModifiers::CONTROL)
                    && text.chars().count() < MAX_NAME_LEN =>
            {
                text.push(c);
                true
            }
            _ => false,
        };
        if !edited {
            return;
        }
        naming.error = None;
        match field {
            // An ID typed is kept; emptied, it follows the name again (as
            // the name is next changed).
            NamingField::Id => {
                naming.id_edited = !naming.id.as_deref().unwrap_or_default().is_empty();
                return;
            }
            NamingField::Name if !naming.id_edited && naming.id.is_some() => {}
            _ => return,
        }
        if !naming.id_edited {
            let name = naming.input.trim();
            naming.id = Some(if name.is_empty() {
                String::new()
            } else {
                crate::store::new_location_id(&self.locations, name)
            });
        }
    }

    /// Sends the name to the daemon, which checks it.
    fn finish_naming(&mut self) {
        let Some(naming) = &self.naming else {
            return;
        };
        let name = naming.input.clone();
        let request = match &naming.target {
            NamingTarget::Add(id) => {
                let location = naming.location.clone().unwrap_or_default();
                Request::AddDevice {
                    id: id.clone(),
                    name,
                    location: Some(location).filter(|l| !l.trim().is_empty()),
                }
            }
            NamingTarget::Rename(id) => Request::RenameDevice {
                id: id.clone(),
                name,
            },
            // An ID made from the name is left to the daemon to make.
            NamingTarget::AddLocation { assign } => Request::AddLocation {
                name,
                id: naming.id.clone().filter(|_| naming.id_edited),
                device: assign.clone(),
            },
            NamingTarget::RenameLocation(id) => Request::RenameLocation {
                id: id.clone(),
                new_name: name,
            },
            NamingTarget::SetLocationId(id) => Request::SetLocationId {
                id: id.clone(),
                new_id: name,
            },
        };
        let sent = self.send(request, Pending::Naming).is_some();
        if let Some(naming) = &mut self.naming {
            naming.error = (!sent).then(|| "Not connected to the daemon".into());
            naming.saving = sent;
        }
    }

    /// Removes `selected[index]` from My devices, on the second `d`: its
    /// friendly name and location are lost. (Its history stays stored.)
    fn remove_device(&mut self, index: usize, confirm: Option<Confirm>) {
        let Some(device) = self.selected.get(index) else {
            return;
        };
        let id = device.id.clone();
        if confirm != Some(Confirm::Device(id.clone())) {
            self.notice = Some(format!(
                "Press d again to remove {} from My devices",
                device.display_name()
            ));
            self.confirm_remove = Some(Confirm::Device(id));
            return;
        }
        self.send(Request::RemoveDevice { id }, Pending::Notice);
    }

    fn clamp(&mut self) {
        let last = |len: usize| len.saturating_sub(1);
        self.avail_index = self.avail_index.min(last(self.available().len()));
        self.mine_index = self.mine_index.min(last(self.selected.len()));
        self.devices_index = self.devices_index.min(last(self.selected.len()));
        self.monitors_index = self.monitors_index.min(last(self.monitors.len()));
        self.rules_index = self.rules_index.min(last(self.automation_entries().len()));
        self.cards_index = self.cards_index.min(last(self.automations.cards.len()));
        let widgets = self.card().map_or(0, |r| r.widgets.len());
        self.widget_index = self.widget_index.min(last(widgets));
        if widgets == 0 {
            self.widgets_focused = false;
        }
        if self.screen == Screen::Dashboard && self.automations.cards.is_empty() {
            self.screen = Screen::MainMenu;
        }
        self.variables_index = self
            .variables_index
            .min(last(self.variable_entries().len()));
        if self.variable_entries().is_empty() {
            self.variables_focused = false;
        }
        let shown = self.notification_order().len();
        self.notifications_index = self.notifications_index.min(last(shown));
        if shown == 0 {
            self.notifications_focused = false;
        }
        // The Locations list ends with "No location".
        self.locations_index = self.locations_index.min(self.locations.len());
        if let Some(picker) = &mut self.picker {
            picker.index = picker.index.min(picker.entries(&self.locations) - 1);
        }
    }

    // ----- My devices order -----

    /// My devices in display order, as indices into `selected`.
    pub fn device_order(&self) -> Vec<usize> {
        let sort = self.devices_sort;
        let mut order: Vec<usize> = (0..self.selected.len()).collect();
        order.sort_by(|&a, &b| {
            let (a, b) = (&self.selected[a], &self.selected[b]);
            let by_column = match (self.sort_key(a, sort.column), self.sort_key(b, sort.column)) {
                // Devices without a value go last, whichever the direction.
                (None, None) => std::cmp::Ordering::Equal,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (Some(_), None) => std::cmp::Ordering::Less,
                (Some(x), Some(y)) if sort.ascending => x.cmp(&y),
                (Some(x), Some(y)) => y.cmp(&x),
            };
            // Ties: by name, then ID, so the order is stable.
            by_column
                .then_with(|| {
                    a.display_name()
                        .to_lowercase()
                        .cmp(&b.display_name().to_lowercase())
                })
                .then_with(|| a.id.cmp(&b.id))
        });
        order
    }

    /// What a device is sorted by in `column` (lowercase), `None` if it has no value.
    pub fn sort_key(&self, device: &SavedDevice, column: SortColumn) -> Option<String> {
        let node = self.nodes.get(&device.id);
        let key = match column {
            SortColumn::Name => Some(device.display_name().to_string()),
            SortColumn::Location => self
                .location_name(device.location.as_deref())
                .map(str::to_string),
            SortColumn::Type => node
                .map(|n| n.recognition.kind)
                .filter(|k| *k != crate::catalog::DeviceKind::Unknown)
                .map(|k| k.tag().to_string()),
            SortColumn::Vendor => node.and_then(|n| n.info.get("vendor").cloned()),
        };
        key.map(|k| k.to_lowercase())
    }

    /// The selected device of the My devices list, as an index into `selected`.
    fn my_device_index(&self) -> Option<usize> {
        self.device_order().get(self.devices_index).copied()
    }

    /// The selected device of the My devices list.
    pub fn my_device(&self) -> Option<&SavedDevice> {
        self.my_device_index().map(|i| &self.selected[i])
    }

    /// Selects the device with this ID in the My devices list again.
    fn reselect(&mut self, id: Option<String>) {
        if let Some(id) = id
            && let Some(i) = self
                .device_order()
                .iter()
                .position(|&i| self.selected[i].id == id)
        {
            self.devices_index = i;
        }
    }

    /// Sorts by `column`; the same column again reverses the order.
    fn sort_devices_by(&mut self, column: SortColumn) {
        let keep = self.my_device().map(|d| d.id.clone());
        let sort = &mut self.devices_sort;
        if sort.column == column {
            sort.ascending = !sort.ascending;
        } else {
            *sort = DeviceSort {
                column,
                ascending: true,
            };
        }
        self.reselect(keep);
    }

    // ----- Battery monitor -----

    /// What the daemon says about a monitor's level.
    pub fn monitor_state(&self, monitor: &Monitor) -> Option<&MonitorState> {
        self.monitor_states
            .iter()
            .find(|l| l.device_id == monitor.device_id && l.key == monitor.key)
    }

    /// The current value and level (%) of a monitor, if the device reported
    /// it and its profile could work out the level.
    pub fn monitor_level(&self, monitor: &Monitor) -> Option<(f64, f64)> {
        let state = self.monitor_state(monitor)?;
        Some((state.value?, state.percent?))
    }

    /// The name shown for a device of My devices.
    pub fn device_name(&self, id: &str) -> String {
        self.selected
            .iter()
            .find(|d| d.id == id)
            .map_or(id.to_string(), |d| d.display_name().to_string())
    }

    /// Battery monitors in display order (by `monitors_sort`; lowest
    /// level first at the start), as indices into `monitors`. Monitors
    /// without a level (or notify level) stay last in either direction.
    pub fn monitor_order(&self) -> Vec<usize> {
        use std::cmp::Ordering;
        let sort = self.monitors_sort;
        let mut order: Vec<usize> = (0..self.monitors.len()).collect();
        let level = |i: usize| self.monitor_level(&self.monitors[i]).map(|(_, p)| p);
        let threshold = |i: usize| match self.monitors[i].threshold {
            Some(crate::node::Value::Number(n)) => Some(n),
            _ => None,
        };
        let name = |i: usize| self.device_name(&self.monitors[i].device_id).to_lowercase();
        let text = |i: usize| {
            let m = &self.monitors[i];
            match sort.column {
                MonitorColumn::Location => self
                    .device_location(&m.device_id)
                    .unwrap_or_default()
                    .to_lowercase(),
                MonitorColumn::Value => m.key.to_lowercase(),
                MonitorColumn::Profile => m.profile.to_lowercase(),
                _ => name(i),
            }
        };
        // Known values in the chosen direction; unknown ones last.
        let numbers = |x: Option<f64>, y: Option<f64>| match (x, y) {
            (Some(x), Some(y)) => {
                let o = x.total_cmp(&y);
                if sort.ascending { o } else { o.reverse() }
            }
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => Ordering::Equal,
        };
        order.sort_by(|&a, &b| {
            let by_column = match sort.column {
                MonitorColumn::Level => numbers(level(a), level(b)),
                MonitorColumn::Notify => numbers(threshold(a), threshold(b)),
                _ => {
                    let o = text(a).cmp(&text(b));
                    if sort.ascending { o } else { o.reverse() }
                }
            };
            by_column
                .then_with(|| name(a).cmp(&name(b)))
                .then_with(|| a.cmp(&b))
        });
        order
    }

    /// Sorts the Battery monitor screen by `column`; the same column again
    /// reverses the order. The selected monitor stays selected.
    fn sort_monitors_by(&mut self, column: MonitorColumn) {
        let keep = self
            .selected_monitor()
            .map(|m| (m.device_id.clone(), m.key.clone()));
        let sort = &mut self.monitors_sort;
        if sort.column == column {
            sort.ascending = !sort.ascending;
        } else {
            *sort = MonitorSort {
                column,
                ascending: true,
            };
        }
        if let Some((device, key)) = keep
            && let Some(i) = self
                .monitor_order()
                .iter()
                .position(|&i| self.monitors[i].device_id == device && self.monitors[i].key == key)
        {
            self.monitors_index = i;
        }
    }

    fn selected_monitor(&self) -> Option<&Monitor> {
        let order = self.monitor_order();
        order.get(self.monitors_index).map(|&i| &self.monitors[i])
    }

    fn monitors_key(&mut self, code: KeyCode, confirm: Option<Confirm>) {
        match code {
            KeyCode::Esc => self.screen = Screen::MainMenu,
            KeyCode::Char('q') => self.should_quit = true,
            KeyCode::Up | KeyCode::Char('k') => {
                self.monitors_index = self.monitors_index.saturating_sub(1)
            }
            KeyCode::Down | KeyCode::Char('j') => self.monitors_index += 1,
            KeyCode::Char('s') => self.sort_monitors_by(self.monitors_sort.column.next()),
            KeyCode::Char('S') => self.sort_monitors_by(self.monitors_sort.column),
            KeyCode::Char('a') => self.open_monitor_form(None),
            KeyCode::Char('e') | KeyCode::Enter => {
                if let Some(monitor) = self.selected_monitor().cloned() {
                    self.open_monitor_form(Some(monitor));
                }
            }
            KeyCode::Char('d') | KeyCode::Delete => {
                let Some(m) = self.selected_monitor().cloned() else {
                    return;
                };
                let this = Confirm::Monitor(m.device_id.clone(), m.key.clone());
                if confirm != Some(this.clone()) {
                    self.notice = Some(format!(
                        "Press d again to stop monitoring {} {}",
                        self.device_name(&m.device_id),
                        m.value_label()
                    ));
                    self.confirm_remove = Some(this);
                    return;
                }
                let request = Request::RemoveMonitor {
                    device_id: m.device_id,
                    key: m.key,
                };
                self.send(request, Pending::Notice);
            }
            _ => {}
        }
    }

    /// Opens the form to add a monitor, or to change `monitor`.
    fn open_monitor_form(&mut self, monitor: Option<Monitor>) {
        let mut devices: Vec<&SavedDevice> = self.selected.iter().collect();
        devices.sort_by_key(|d| {
            (
                d.display_name().to_lowercase(),
                self.location_name(d.location.as_deref())
                    .map(str::to_lowercase),
            )
        });
        let devices: Vec<String> = devices.into_iter().map(|d| d.id.clone()).collect();
        if devices.is_empty() {
            self.notice = Some("Add devices to My devices first".into());
            return;
        }
        let mut form = MonitorForm {
            replace: None,
            devices,
            device: 0,
            kind: MonitorKind::Battery,
            key: String::new(),
            profile: String::new(),
            when: Condition::Below,
            threshold: String::new(),
            level: Level::Warn,
            margin: String::new(),
            text: String::new(),
            silent: String::new(),
            silent_level: Level::Warn,
            field: MonitorField::Type,
            list: None,
            error: None,
            saving: false,
        };
        match monitor {
            Some(m) => {
                form.device = form
                    .devices
                    .iter()
                    .position(|d| *d == m.device_id)
                    .unwrap_or(0);
                form.kind = m.kind;
                form.key = m.key.clone();
                form.profile = m.profile.clone();
                form.when = m.when;
                form.threshold = m
                    .threshold
                    .as_ref()
                    .map(|v| self.value_label(&form, v))
                    .unwrap_or_default();
                form.level = m.level;
                form.margin = m
                    .margin
                    .map(|t| crate::node::Value::Number(t).to_string())
                    .unwrap_or_default();
                form.text = m.text.clone().unwrap_or_default();
                form.silent = m.silent_after.map(|p| p.to_string()).unwrap_or_default();
                form.silent_level = m.silent_level;
                form.field = MonitorField::Device;
                // Battery monitors without a (known) profile get one suggested.
                if m.kind == MonitorKind::Battery && self.battery_profile(&m.profile).is_none() {
                    self.suggest_battery_profile(&mut form);
                }
                form.replace = Some((m.device_id, m.key));
            }
            None => self.start_kind(&mut form),
        }
        self.monitor_form = Some(form);
    }

    /// Starts the form over for its kind: a battery monitor at the first
    /// device with a battery value that isn't monitored yet.
    fn start_kind(&self, form: &mut MonitorForm) {
        if form.kind == MonitorKind::Battery {
            let fits = |id: &String| {
                self.nodes.get(id).is_some_and(|n| {
                    battery::candidate_keys(n)
                        .iter()
                        .any(|k| battery::is_battery_key(k))
                }) && !self
                    .monitors
                    .iter()
                    .any(|m| m.device_id == *id && m.kind == MonitorKind::Battery)
            };
            if let Some(i) = form.devices.iter().position(fits) {
                form.device = i;
            }
            form.when = Condition::Below;
            if form.threshold.trim().parse::<f64>().is_err() {
                form.threshold.clear();
            }
        }
        self.pick_monitor_key(form, 0);
    }

    /// The keys the form's device offers: numbers for a battery monitor,
    /// every value for a generic one.
    pub fn monitor_keys(&self, form: &MonitorForm) -> Vec<String> {
        self.keys_of(form.kind, form.device_id())
    }

    /// The keys a device offers for a monitor of `kind`.
    pub fn keys_of(&self, kind: MonitorKind, id: &str) -> Vec<String> {
        let Some(node) = self.nodes.get(id) else {
            return Vec::new();
        };
        match kind {
            MonitorKind::Battery => battery::candidate_keys(node),
            MonitorKind::Generic => {
                let mut keys: Vec<String> = node
                    .recognition
                    .values()
                    .iter()
                    .filter(|s| s.access.readable())
                    .map(|s| s.key.clone())
                    .collect();
                for key in node.properties.keys() {
                    if !keys.contains(key) {
                        keys.push(key.clone());
                    }
                }
                // Last: none, for watching the device for silence only.
                keys.push(String::new());
                keys
            }
        }
    }

    /// Selects the `index`th key of the form's device, suggests a profile
    /// (battery) and a fitting condition (generic).
    fn pick_monitor_key(&self, form: &mut MonitorForm, index: usize) {
        let keys = self.monitor_keys(form);
        form.key = keys.get(index).cloned().unwrap_or_default();
        match form.kind {
            MonitorKind::Battery => self.suggest_battery_profile(form),
            MonitorKind::Generic => self.fit_condition(form),
        }
    }

    /// The model's description of the form's value, if any.
    pub fn form_spec(&self, form: &MonitorForm) -> Option<&crate::model::ValueSpec> {
        self.nodes
            .get(form.device_id())?
            .recognition
            .model
            .as_ref()?
            .value(form.key.trim())
    }

    /// The form's value as the device reports it now.
    pub fn form_reading(&self, form: &MonitorForm) -> Option<crate::node::Value> {
        monitor::reading(self.nodes.get(form.device_id())?, form.key.trim())
    }

    /// The conditions the form's value can have: below, above and is for
    /// numbers; is for the rest.
    pub fn form_conditions(&self, form: &MonitorForm) -> &'static [Condition] {
        if form.kind == MonitorKind::Battery {
            &[Condition::Below]
        } else if monitor::is_numeric(self.form_spec(form), self.form_reading(form).as_ref()) {
            &[Condition::Below, Condition::Above, Condition::Is]
        } else {
            &[Condition::Is]
        }
    }

    /// What "is" can be chosen from for the form's value (on/off, enum).
    pub fn form_options(&self, form: &MonitorForm) -> Vec<crate::node::Value> {
        monitor::is_options(self.form_spec(form), self.form_reading(form).as_ref())
    }

    /// A value as the form shows it: on/off by the model's labels.
    pub fn value_label(&self, form: &MonitorForm, value: &crate::node::Value) -> String {
        match (value, self.form_spec(form)) {
            (crate::node::Value::Bool(b), Some(spec)) => spec.bool_label(*b).to_string(),
            (crate::node::Value::Bool(true), None) => "on".into(),
            (crate::node::Value::Bool(false), None) => "off".into(),
            (v, _) => v.to_string(),
        }
    }

    /// Keeps the condition one the value can have (a number without a
    /// threshold yet starts at below); a changed condition starts without
    /// a threshold.
    fn fit_condition(&self, form: &mut MonitorForm) {
        let conditions = self.form_conditions(form);
        let unset = form.when == Condition::Is && form.threshold.trim().is_empty();
        if !conditions.contains(&form.when) || (unset && conditions[0] != Condition::Is) {
            form.when = conditions[0];
            form.threshold.clear();
        }
    }

    /// The typed threshold as a value, by the condition and the value's type.
    fn form_threshold(&self, form: &MonitorForm) -> Result<Option<crate::node::Value>, String> {
        use crate::node::Value;
        let text = form.threshold.trim();
        if text.is_empty() {
            return Ok(None);
        }
        let number = text.replace(',', ".").parse::<f64>();
        match (form.kind, form.when) {
            (MonitorKind::Battery, _) => number
                .map(|n| Some(Value::Number(n)))
                .map_err(|_| "Notify below must be a level from 1 to 99 %".into()),
            (_, Condition::Below | Condition::Above) => number
                .map(|n| Some(Value::Number(n)))
                .map_err(|_| format!("Notify {} needs a number", form.when.name())),
            (_, Condition::Is) => {
                let options = self.form_options(form);
                if let Some(v) = options.iter().find(|v| {
                    self.value_label(form, v).eq_ignore_ascii_case(text)
                        || v.to_string().eq_ignore_ascii_case(text)
                }) {
                    return Ok(Some(v.clone()));
                }
                if !options.is_empty() {
                    let labels: Vec<String> =
                        options.iter().map(|v| self.value_label(form, v)).collect();
                    return Err(format!("Choose one of: {}", labels.join(", ")));
                }
                let numeric =
                    monitor::is_numeric(self.form_spec(form), self.form_reading(form).as_ref());
                Ok(Some(match number {
                    Ok(n) if numeric => Value::Number(n),
                    _ => Value::Text(text.to_string()),
                }))
            }
        }
    }

    /// Sets the form's profile to the one suggested for its device and value.
    fn suggest_battery_profile(&self, form: &mut MonitorForm) {
        let id = form.device_id();
        let node = self.nodes.get(id);
        // The profile other monitors of the same model and value use.
        let model = |id: &str| {
            let m = self.nodes.get(id)?.recognition.model.as_ref()?;
            Some((m.vendor.clone(), m.model.clone()))
        };
        let used = model(id).and_then(|this| {
            self.monitors
                .iter()
                .filter(|b| b.device_id != id && b.key == form.key)
                .filter(|b| self.battery_profile(&b.profile).is_some())
                .find(|b| model(&b.device_id).as_ref() == Some(&this))
                .map(|b| b.profile.clone())
        });
        let profiles = &self.battery_profiles.profiles;
        let suggested =
            battery::suggest_profile(profiles, node, &form.key, used.as_deref(), &form.profile);
        if let Some(p) = suggested {
            form.profile = p.name.clone();
        }
    }

    /// The profile a monitor uses, if it exists.
    pub fn battery_profile(&self, name: &str) -> Option<&BatteryProfile> {
        battery::find(&self.battery_profiles.profiles, name)
    }

    /// Opens the list for `field` (devices or profiles) at its current entry.
    fn open_form_list(&self, form: &mut MonitorForm, field: MonitorField) {
        let index = match field {
            MonitorField::Device => form.device,
            MonitorField::Profile => {
                let profiles = &self.battery_profiles.profiles;
                if profiles.is_empty() {
                    let file = self
                        .battery_profiles
                        .file
                        .as_deref()
                        .unwrap_or("battery_profiles.rhai");
                    form.error = Some(format!("No battery profiles yet: add them to {file}"));
                    return;
                }
                profiles
                    .iter()
                    .position(|p| p.name.eq_ignore_ascii_case(&form.profile))
                    .unwrap_or(0)
            }
            _ => return,
        };
        form.list = Some(FormList { field, index });
    }

    /// How many entries the open list has.
    pub fn form_list_len(&self, form: &MonitorForm) -> usize {
        match form.list.map(|l| l.field) {
            Some(MonitorField::Device) => form.devices.len(),
            Some(MonitorField::Profile) => self.battery_profiles.profiles.len(),
            _ => 0,
        }
    }

    fn monitor_form_key(&mut self, key: KeyEvent) {
        let Some(mut form) = self.monitor_form.take() else {
            return;
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        // A list popup: the devices or the profiles.
        if let Some(list) = form.list {
            let last = self.form_list_len(&form).saturating_sub(1);
            let i = list.index;
            let to = |index| Some(FormList { index, ..list });
            match key.code {
                KeyCode::Esc => form.list = None,
                KeyCode::Up | KeyCode::Char('k') => form.list = to(i.saturating_sub(1)),
                KeyCode::Down | KeyCode::Char('j') => form.list = to((i + 1).min(last)),
                KeyCode::Home => form.list = to(0),
                KeyCode::End => form.list = to(last),
                KeyCode::Enter | KeyCode::Char(' ') => self.choose_form_entry(&mut form, i),
                _ => {}
            }
            self.monitor_form = Some(form);
            return;
        }
        let up = key.code == KeyCode::Up;
        let choose = matches!(key.code, KeyCode::Char(' ') | KeyCode::Up | KeyCode::Down);
        match key.code {
            KeyCode::Esc => return,
            _ if form.saving => {}
            KeyCode::Tab => form.field = form.field.step(form.kind, true),
            KeyCode::BackTab => form.field = form.field.step(form.kind, false),
            // On the device and profile fields, Space/↑↓ open their list.
            // (Enter always saves.)
            _ if choose && matches!(form.field, MonitorField::Device | MonitorField::Profile) => {
                form.error = None;
                let field = form.field;
                self.open_form_list(&mut form, field);
                self.monitor_form = Some(form);
                return;
            }
            KeyCode::Enter => {
                self.monitor_form = Some(form);
                self.save_monitor_form();
                return;
            }
            _ if choose && form.field == MonitorField::Type => {
                form.kind = match form.kind {
                    MonitorKind::Battery => MonitorKind::Generic,
                    MonitorKind::Generic => MonitorKind::Battery,
                };
                if form.replace.is_none() {
                    self.start_kind(&mut form);
                } else if !self.monitor_keys(&form).contains(&form.key) {
                    self.pick_monitor_key(&mut form, 0);
                } else if form.kind == MonitorKind::Battery {
                    form.when = Condition::Below;
                    self.suggest_battery_profile(&mut form);
                } else {
                    self.fit_condition(&mut form);
                }
            }
            _ if choose && form.field == MonitorField::When => {
                let all = self.form_conditions(&form);
                let i = all.iter().position(|c| *c == form.when).unwrap_or(0);
                let next = all[(if up { i + all.len() - 1 } else { i + 1 }) % all.len()];
                if (next == Condition::Is) != (form.when == Condition::Is) {
                    form.threshold.clear();
                }
                form.when = next;
            }
            _ if choose
                && matches!(form.field, MonitorField::Level | MonitorField::SilentLevel) =>
            {
                let level = match form.field {
                    MonitorField::Level => &mut form.level,
                    _ => &mut form.silent_level,
                };
                let i = MONITOR_LEVELS.iter().position(|l| l == level).unwrap_or(1);
                let n = MONITOR_LEVELS.len();
                *level = MONITOR_LEVELS[(if up { i + n - 1 } else { i + 1 }) % n];
            }
            // ↑↓ on the silence: 1h, 6h, 12h, 1d, 2d, 7d and off.
            KeyCode::Up | KeyCode::Down if form.field == MonitorField::Silent => {
                form.silent = step_silent(&form.silent, up);
            }
            KeyCode::Up | KeyCode::Down if form.field == MonitorField::Key => {
                let keys = self.monitor_keys(&form);
                if !keys.is_empty() {
                    let n = keys.len();
                    let at = keys.iter().position(|k| *k == form.key);
                    let next = match (key.code, at) {
                        (KeyCode::Down, Some(i)) => (i + 1) % n,
                        (KeyCode::Up, Some(i)) => (i + n - 1) % n,
                        _ => 0,
                    };
                    self.pick_monitor_key(&mut form, next);
                }
            }
            KeyCode::Up | KeyCode::Down if form.field == MonitorField::Threshold => {
                self.step_threshold(&mut form, up);
            }
            KeyCode::Char(c)
                if matches!(form.field, MonitorField::Margin)
                    && !(c.is_ascii_digit() || c == '.' || c == ',')
                    && !ctrl => {}
            KeyCode::Char(c)
                if form.field == MonitorField::Threshold
                    && (form.kind == MonitorKind::Battery || form.when != Condition::Is)
                    && !(c.is_ascii_digit() || matches!(c, '.' | ',' | '-'))
                    && !ctrl => {}
            code => {
                let (text, max) = match form.field {
                    MonitorField::Key => (Some(&mut form.key), MAX_NAME_LEN),
                    MonitorField::Threshold => (Some(&mut form.threshold), MAX_NAME_LEN),
                    MonitorField::Margin => (Some(&mut form.margin), MAX_NAME_LEN),
                    MonitorField::Silent => (Some(&mut form.silent), MAX_NAME_LEN),
                    MonitorField::Text => (Some(&mut form.text), MAX_MONITOR_TEXT),
                    _ => (None, 0),
                };
                if let Some(text) = text {
                    match code {
                        KeyCode::Backspace => {
                            text.pop();
                        }
                        KeyCode::Char('u') if ctrl => text.clear(),
                        KeyCode::Char(c) if !ctrl && text.chars().count() < max => text.push(c),
                        _ => {}
                    }
                    if form.field == MonitorField::Key && form.kind == MonitorKind::Generic {
                        self.fit_condition(&mut form);
                    }
                }
            }
        }
        form.error = None;
        self.monitor_form = Some(form);
    }

    /// ↑↓ on the threshold: battery levels by 5 %, the options of an on/off
    /// or enum value, numbers by 1 (starting at the current value).
    fn step_threshold(&self, form: &mut MonitorForm, up: bool) {
        if form.kind == MonitorKind::Battery {
            form.threshold = step_notify(&form.threshold, up);
            return;
        }
        if form.when == Condition::Is {
            let labels: Vec<String> = self
                .form_options(form)
                .iter()
                .map(|v| self.value_label(form, v))
                .collect();
            if labels.is_empty() {
                return;
            }
            let n = labels.len();
            let at = labels
                .iter()
                .position(|l| l.eq_ignore_ascii_case(form.threshold.trim()));
            let next = match at {
                Some(i) if up => (i + n - 1) % n,
                Some(i) => (i + 1) % n,
                None => 0,
            };
            form.threshold = labels[next].clone();
            return;
        }
        let now = form.threshold.trim().replace(',', ".").parse::<f64>().ok();
        let next = match now {
            Some(t) if up => t.floor() + 1.0,
            Some(t) => t.ceil() - 1.0,
            None => match self.form_reading(form) {
                Some(crate::node::Value::Number(n)) => n.round(),
                _ => 0.0,
            },
        };
        form.threshold = crate::node::Value::Number(next).to_string();
    }

    /// Takes entry `index` of the open list. A new device gets its first
    /// value and a suggested profile, and the form moves on to the value.
    fn choose_form_entry(&self, form: &mut MonitorForm, index: usize) {
        let Some(list) = form.list.take() else {
            return;
        };
        match list.field {
            MonitorField::Device => {
                if index != form.device || form.key.is_empty() {
                    form.device = index;
                    self.pick_monitor_key(form, 0);
                }
                form.field = MonitorField::Key;
            }
            MonitorField::Profile => {
                if let Some(p) = self.battery_profiles.profiles.get(index) {
                    form.profile = p.name.clone();
                }
            }
            _ => {}
        }
        form.error = None;
    }

    /// The location of a device of My devices.
    pub fn device_location(&self, id: &str) -> Option<&str> {
        let device = self.selected.iter().find(|d| d.id == id)?;
        self.location_name(device.location.as_deref())
    }

    /// The location a card names by its ID (ignoring case), or what's wrong:
    /// a location's name written instead gets its ID.
    pub fn card_location(&self, id: &str) -> Result<&Location, String> {
        if let Some(l) = self
            .locations
            .iter()
            .find(|l| l.id.eq_ignore_ascii_case(id))
        {
            return Ok(l);
        }
        Err(
            match self
                .locations
                .iter()
                .find(|l| l.name.eq_ignore_ascii_case(id.trim()))
            {
                Some(l) => format!("There is no location \"{id}\"; its ID is \"{}\"", l.id),
                None => format!("There is no location \"{id}\""),
            },
        )
    }

    /// The name of a location, if it (still) exists.
    pub fn location_name(&self, id: Option<&str>) -> Option<&str> {
        let id = id?;
        self.locations
            .iter()
            .find(|l| l.id == id)
            .map(|l| l.name.as_str())
    }

    /// Sends the monitor to the daemon.
    fn save_monitor_form(&mut self) {
        let Some(form) = &self.monitor_form else {
            return;
        };
        let monitor = self.form_threshold(form).and_then(|threshold| {
            let margin = match form.margin.trim() {
                "" => None,
                text => Some(
                    text.replace(',', ".")
                        .parse::<f64>()
                        .map_err(|_| "The margin must be a number".to_string())?,
                ),
            };
            let silent_after = match form.silent.trim() {
                "" => None,
                text => Some(monitor::Period::parse(text)?),
            };
            let text = form.text.trim();
            let monitor = Monitor {
                kind: form.kind,
                device_id: form.device_id().to_string(),
                key: form.key.trim().to_string(),
                profile: match form.kind {
                    MonitorKind::Battery => form.profile.clone(),
                    MonitorKind::Generic => String::new(),
                },
                when: form.when,
                threshold,
                level: form.level,
                text: (!text.is_empty()).then(|| text.to_string()),
                margin,
                silent_after,
                silent_level: form.silent_level,
            };
            monitor.validate()?;
            Ok(monitor)
        });
        let monitor = match monitor {
            Ok(m) => m,
            Err(e) => {
                if let Some(form) = &mut self.monitor_form {
                    form.error = Some(e);
                }
                return;
            }
        };
        let request = Request::SetMonitor {
            monitor,
            replace: form.replace.clone(),
        };
        let sent = self.send(request, Pending::MonitorForm).is_some();
        if let Some(form) = &mut self.monitor_form {
            form.saving = sent;
            form.error = (!sent).then(|| "Not connected to the daemon".into());
        }
    }

    // ----- Locations -----

    /// Devices of My devices in a location (`None`: in none).
    pub fn devices_in(&self, location: Option<&str>) -> Vec<&SavedDevice> {
        self.selected
            .iter()
            .filter(|d| d.location.as_deref() == location)
            .collect()
    }

    /// The location selected on the Locations screen; `None` for "No location".
    pub fn selected_location(&self) -> Option<&Location> {
        self.locations.get(self.locations_index)
    }

    fn locations_key(&mut self, code: KeyCode, confirm: Option<Confirm>) {
        match code {
            KeyCode::Esc => self.screen = Screen::Configuration,
            KeyCode::Char('q') => self.should_quit = true,
            KeyCode::Up | KeyCode::Char('k') => {
                self.locations_index = self.locations_index.saturating_sub(1)
            }
            KeyCode::Down | KeyCode::Char('j') => self.locations_index += 1,
            KeyCode::Char('a') => {
                self.naming = Some(Naming::new(
                    NamingTarget::AddLocation { assign: None },
                    String::new(),
                ));
            }
            KeyCode::Char('r') | KeyCode::Enter => {
                if let Some(l) = self.selected_location() {
                    let target = NamingTarget::RenameLocation(l.id.clone());
                    self.naming = Some(Naming::new(target, l.name.clone()));
                }
            }
            KeyCode::Char('i') => {
                if let Some(l) = self.selected_location() {
                    let target = NamingTarget::SetLocationId(l.id.clone());
                    self.naming = Some(Naming::new(target, l.id.clone()));
                }
            }
            KeyCode::Char('d') | KeyCode::Delete => {
                let Some((id, name)) = self
                    .selected_location()
                    .map(|l| (l.id.clone(), l.name.clone()))
                else {
                    return;
                };
                let count = self.devices_in(Some(&id)).len();
                // Ask once more when devices would lose their location.
                if count > 0 && confirm != Some(Confirm::Location(id.clone())) {
                    self.notice = Some(format!(
                        "{name} has {count} device{}; press d again to remove it",
                        if count == 1 { "" } else { "s" }
                    ));
                    self.confirm_remove = Some(Confirm::Location(id));
                    return;
                }
                self.send(Request::RemoveLocation { id }, Pending::Notice);
            }
            _ => {}
        }
    }

    /// Opens the location picker for `selected[index]`.
    fn open_picker(&mut self, index: usize) {
        let Some(device) = self.selected.get(index) else {
            return;
        };
        // Start at the device's current location.
        let current = device
            .location
            .as_ref()
            .and_then(|l| self.locations.iter().position(|x| &x.id == l))
            .map_or(0, |i| i + 1);
        self.picker = Some(Picker {
            device_id: device.id.clone(),
            index: current,
        });
    }

    fn picker_key(&mut self, code: KeyCode) {
        let Some(picker) = &mut self.picker else {
            return;
        };
        let last = picker.entries(&self.locations) - 1;
        match code {
            KeyCode::Esc => self.picker = None,
            KeyCode::Enter => self.pick(),
            code => picker.index = moved(picker.index, code, last),
        }
    }

    /// Acts on the picker's selected entry.
    fn pick(&mut self) {
        let Some(picker) = self.picker.take() else {
            return;
        };
        let new_entry = self.locations.len() + 1;
        if picker.index == new_entry {
            let target = NamingTarget::AddLocation {
                assign: Some(picker.device_id),
            };
            self.naming = Some(Naming::new(target, String::new()));
            return;
        }
        let location = picker
            .index
            .checked_sub(1)
            .and_then(|i| self.locations.get(i))
            .map(|l| l.id.clone());
        self.send(
            Request::SetLocation {
                id: picker.device_id,
                location,
            },
            Pending::Notice,
        );
    }
}

/// The keys of a device's Values box, top to bottom: its modeled values,
/// then (after a `None` for the "not in model" heading) the others.
pub fn value_keys(node: &Node) -> Vec<Option<String>> {
    let specs = node.recognition.values();
    let mut keys: Vec<_> = specs.iter().map(|s| Some(s.key.clone())).collect();
    let others: Vec<_> = node
        .properties
        .keys()
        .filter(|k| !specs.iter().any(|s| &s.key == *k))
        .map(|k| Some(k.clone()))
        .collect();
    if !specs.is_empty() && !others.is_empty() {
        keys.push(None);
    }
    keys.extend(others);
    keys
}

/// Moves a list selection with the arrow, page and home/end keys.
fn moved(index: usize, code: KeyCode, last: usize) -> usize {
    match code {
        KeyCode::Up | KeyCode::Char('k') => index.saturating_sub(1),
        KeyCode::Down | KeyCode::Char('j') => (index + 1).min(last),
        KeyCode::PageUp => index.saturating_sub(20),
        KeyCode::PageDown => (index + 20).min(last),
        KeyCode::Home | KeyCode::Char('g') => 0,
        KeyCode::End | KeyCode::Char('G') => last,
        _ => index,
    }
}

/// Case-insensitive match on ID, device kind, product name, vendor and model.
fn matches_filter(node: &Node, filter: &str) -> bool {
    let r = &node.recognition;
    [
        Some(node.id.as_str()),
        Some(r.kind.tag()),
        r.product.as_deref(),
        node.info.get("vendor").map(String::as_str),
        node.info.get("model").map(String::as_str),
    ]
    .into_iter()
    .flatten()
    .any(|s| s.to_lowercase().contains(filter))
}

/// The silence one step up or down the ready-made periods from `text`:
/// up from off starts at the shortest, down from it turns it off.
fn step_silent(text: &str, up: bool) -> String {
    let steps = monitor::Period::STEPS;
    let now = monitor::Period::parse(text).ok().map(|p| p.minutes);
    let next = match (now, up) {
        (None, true) => Some(steps[0]),
        (None, false) => None,
        (Some(m), true) => steps.iter().copied().find(|&s| s > m).or(Some(m)),
        (Some(m), false) => steps.iter().rev().copied().find(|&s| s < m),
    };
    next.map(|minutes| monitor::Period { minutes }.to_string())
        .unwrap_or_default()
}

/// The longest notification text of a monitor.
pub const MAX_MONITOR_TEXT: usize = 200;

/// The notify level one step (5 %) up or down from `text`: up from off
/// starts at 20 %, down from 5 % turns it off.
fn step_notify(text: &str, up: bool) -> String {
    let next = match (text.trim().parse::<f64>().ok(), up) {
        (None, true) => Some(20.0),
        (None, false) => None,
        (Some(t), true) => Some(((t / 5.0).floor() + 1.0) * 5.0),
        (Some(t), false) => Some(((t / 5.0).ceil() - 1.0) * 5.0),
    };
    match next.map(|t| t.clamp(0.0, 95.0)) {
        Some(t) if t > 0.0 => crate::node::Value::Number(t).to_string(),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The ID of the daemon's location named `name`.
    fn location_id(t: &Harness, name: &str) -> LocationId {
        t.hub
            .locations()
            .iter()
            .find(|l| l.name == name)
            .unwrap()
            .id
            .clone()
    }
    use crate::protocol::Request;
    use crate::testkit::Harness;

    #[test]
    fn a_new_location_gets_an_id_from_its_name_or_the_one_typed() {
        let mut t = Harness::new();
        t.app.screen = Screen::Locations;
        t.key(KeyCode::Char('a'));
        t.type_text("Bad 1.etg");
        let naming = t.app.naming.as_ref().unwrap();
        assert_eq!(naming.id.as_deref(), Some("bad_1_etg"));
        assert_eq!(naming.fields(), [NamingField::Name, NamingField::Id]);
        // Typed, the ID stays when the name changes.
        t.key(KeyCode::Tab);
        for _ in 0.."bad_1_etg".len() {
            t.key(KeyCode::Backspace);
        }
        t.type_text("bath");
        t.key(KeyCode::Tab);
        t.type_text("!");
        let naming = t.app.naming.as_ref().unwrap();
        assert_eq!(
            (naming.input.as_str(), naming.id.as_deref()),
            ("Bad 1.etg!", Some("bath"))
        );
        t.key(KeyCode::Enter);
        t.pump();
        assert_eq!(t.app.locations[0].id, "bath");
        assert_eq!(t.app.locations[0].name, "Bad 1.etg!");

        // i changes the ID of the selected location.
        t.app.locations_index = 0;
        t.key(KeyCode::Char('i'));
        t.key(KeyCode::Char('1'));
        t.key(KeyCode::Enter);
        t.pump();
        assert_eq!(t.app.locations[0].id, "bath1");
    }

    #[test]
    fn starts_in_menu_with_available_devices_first() {
        let mut t = Harness::new();
        assert_eq!(t.app.screen, Screen::MainMenu);
        assert_eq!(t.app.menu_index, 0);
        // Configuration first, with Available devices first in it.
        t.key(KeyCode::Enter);
        assert_eq!(t.app.screen, Screen::Configuration);
        t.key(KeyCode::Enter);
        assert_eq!(t.app.screen, Screen::Available);
        t.key(KeyCode::Esc);
        assert_eq!(t.app.screen, Screen::Configuration);
        t.key(KeyCode::Char('3'));
        assert_eq!(t.app.screen, Screen::Locations);
        t.key(KeyCode::Esc);
        t.key(KeyCode::Esc);
        assert_eq!(t.app.screen, Screen::MainMenu);
        // The rest of the main menu.
        t.key(KeyCode::Char('2'));
        assert_eq!(t.app.screen, Screen::Monitors);
        t.key(KeyCode::Esc);
        t.key(KeyCode::Char('3'));
        assert_eq!(t.app.screen, Screen::Automations);
    }

    #[test]
    fn the_battery_monitor_can_be_sorted() {
        let mut t = Harness::new();
        // Remote 50 %, Sensor 10 %, Clock no value yet; notify on Remote only.
        for (topic, value) in [("home/a/battery", "50"), ("home/b/battery", "10")] {
            t.message(topic, value.as_bytes());
        }
        t.message("home/c/other", b"1");
        for (id, name, notify) in [
            ("plain:home/a", "Remote", Some(20.0)),
            ("plain:home/b", "Sensor", None),
            ("plain:home/c", "Clock", None),
        ] {
            t.hub
                .request(Request::AddDevice {
                    id: id.into(),
                    name: name.into(),
                    location: None,
                })
                .unwrap();
            t.hub
                .request(Request::SetMonitor {
                    monitor: Monitor::battery(id, "battery", "Percent", notify),
                    replace: None,
                })
                .unwrap();
        }
        t.pump();
        t.app.screen = Screen::Monitors;
        let names = |t: &Harness| -> Vec<String> {
            t.app
                .monitor_order()
                .iter()
                .map(|&i| t.app.device_name(&t.app.monitors[i].device_id))
                .collect()
        };
        // Lowest level first; no level last, also when reversed.
        assert_eq!(names(&t), ["Sensor", "Remote", "Clock"]);
        let screen = t.render(140, 20);
        assert!(screen.contains("Level ▲"), "{screen}");
        t.key(KeyCode::Char('S'));
        assert_eq!(names(&t), ["Remote", "Sensor", "Clock"]);
        // s: next column (Notify), the selection follows its monitor.
        t.app.monitors_index = 1; // Sensor
        t.key(KeyCode::Char('s'));
        assert_eq!(t.app.monitors_sort.column, MonitorColumn::Notify);
        assert_eq!(names(&t), ["Remote", "Clock", "Sensor"]);
        assert_eq!(t.app.selected_monitor().unwrap().device_id, "plain:home/b");
        // Clicking the Device header sorts by name; again reverses.
        t.render(140, 20);
        let header = t
            .app
            .hits
            .borrow()
            .iter()
            .find(|h| h.target == Target::MonitorColumn(MonitorColumn::Device))
            .map(|h| h.area)
            .unwrap();
        let click = |t: &mut Harness| {
            t.app.on_mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: header.x + 1,
                row: header.y,
                modifiers: KeyModifiers::NONE,
            })
        };
        click(&mut t);
        assert_eq!(names(&t), ["Clock", "Remote", "Sensor"]);
        click(&mut t);
        assert_eq!(names(&t), ["Sensor", "Remote", "Clock"]);
        let screen = t.render(140, 20);
        assert!(screen.contains("Device ▼"), "{screen}");
    }

    #[test]
    fn the_battery_monitor_can_be_off() {
        let mut t = Harness::new();
        t.message("home/a/battery", b"5");
        t.hub
            .request(Request::AddDevice {
                id: "plain:home/a".into(),
                name: "Remote".into(),
                location: None,
            })
            .unwrap();
        t.hub
            .request(Request::SetMonitor {
                monitor: Monitor::battery("plain:home/a", "battery", "Percent", Some(20.0)),
                replace: None,
            })
            .unwrap();
        assert!(
            t.hub
                .notifications()
                .iter()
                .any(|n| n.text.starts_with("Battery low"))
        );
        // Off: no levels, the notification is withdrawn, no menu entry.
        t.hub.use_monitors(false);
        assert!(t.hub.monitor_states().is_empty());
        assert!(
            t.hub
                .notifications()
                .iter()
                .filter(|n| n.text.starts_with("Battery low"))
                .all(|n| n.ended.is_some())
        );
        let snapshot = t.hub.snapshot();
        t.app.apply_snapshot(snapshot);
        let labels: Vec<_> = t.app.menu().iter().map(|(l, _)| *l).collect();
        assert_eq!(labels, ["Configuration", "Automations", "Quit"]);
        let screen = t.render(100, 30);
        assert!(!screen.contains(". Battery monitor"), "{screen}");
        assert!(screen.contains("2. Automations"), "{screen}");
        t.key(KeyCode::Char('2'));
        assert_eq!(t.app.screen, Screen::Automations);
        // The monitor is kept for when it's turned on again.
        assert_eq!(t.hub.snapshot().monitors.len(), 1);
    }

    #[test]
    fn the_app_mirrors_the_daemon() {
        let mut t = Harness::new();
        assert!(t.app.synced);
        assert_eq!(t.app.sources, t.hub.sources());
        t.hub
            .on_source(1, crate::source::SourceEvent::Status(ConnStatus::Connected));
        t.pump();
        assert_eq!(t.app.sources[1].status, ConnStatus::Connected);
        t.message("tele/plug1/LWT", b"Online");
        t.message("tele/plug1/SENSOR", br#"{"ENERGY":{"Power":12}}"#);
        t.message("tele/plug1/SENSOR", br#"{"ENERGY":{"Power":13}}"#);
        assert_eq!(t.app.nodes, *t.hub.nodes());
        assert_eq!(
            t.app.nodes["tasmota:plug1"].properties["ENERGY.Power"]
                .value
                .to_string(),
            "13"
        );
        t.hub.on_tick();
        t.pump();
        assert_eq!(t.app.message_count, 3);

        // Lost connection: requests are refused until the next snapshot.
        t.app.on_daemon(ClientEvent::Disconnected("gone".into()));
        assert!(!t.app.synced);
        t.key(KeyCode::Enter); // Configuration
        t.key(KeyCode::Enter); // Available devices
        t.key(KeyCode::Char('a'));
        t.key(KeyCode::Enter);
        assert_eq!(
            t.app.naming.as_ref().unwrap().error.as_deref(),
            Some("Not connected to the daemon")
        );
        t.key(KeyCode::Esc);
        t.message("home/new/x", b"1"); // missed while disconnected
        t.app.on_daemon(ClientEvent::Connected);
        t.pump();
        assert!(t.app.synced);
        assert_eq!(t.app.nodes, *t.hub.nodes());
    }

    #[test]
    fn add_remove_and_filter() {
        let mut t = Harness::new();
        t.message("home/a/x", b"1");
        t.message("home/b/x", b"2");
        t.key(KeyCode::Enter); // Configuration
        t.key(KeyCode::Enter); // into Available devices
        t.key(KeyCode::Down);
        t.key(KeyCode::Char('a'));
        assert!(t.app.naming.is_some());
        t.key(KeyCode::Enter); // keep suggested name
        assert!(t.app.naming.is_none());
        assert_eq!(t.app.selected[0].id, "plain:home/b");
        assert_eq!(t.app.selected[0].friendly_name, None);
        assert_eq!(t.app.notice.as_deref(), Some("Added home/b"));
        assert_eq!(t.app.available().len(), 1);
        assert_eq!(t.app.selected, t.hub.devices());

        t.key(KeyCode::Char('/'));
        t.type_text("zzz");
        assert!(t.app.available().is_empty());
        t.key(KeyCode::Esc);
        assert_eq!(t.app.available().len(), 1);

        t.key(KeyCode::Tab);
        t.key(KeyCode::Char('d'));
        assert!(t.app.notice.as_deref().unwrap().contains("Press d again"));
        assert_eq!(t.app.selected.len(), 1);
        t.key(KeyCode::Char('d'));
        assert!(t.app.selected.is_empty());
        assert!(t.hub.devices().is_empty());
        assert_eq!(t.app.available().len(), 2);
    }

    #[test]
    fn devices_are_removed_from_my_devices() {
        let mut t = Harness::new();
        for (topic, id, name) in [
            ("home/a/x", "plain:home/a", "Beta"),
            ("home/b/x", "plain:home/b", "Alpha"),
        ] {
            t.message(topic, b"1");
            t.hub
                .request(Request::AddDevice {
                    id: id.into(),
                    name: name.into(),
                    location: None,
                })
                .unwrap();
        }
        t.pump();
        t.key(KeyCode::Char('1')); // Configuration
        t.key(KeyCode::Char('2'));
        // The list is sorted by name: the first row is "Alpha" (mqtt:home/b).
        t.app.devices_index = 0;
        t.key(KeyCode::Char('d'));
        assert_eq!(
            t.app.notice.as_deref(),
            Some("Press d again to remove Alpha from My devices")
        );
        // Any other key cancels.
        t.key(KeyCode::Down);
        t.key(KeyCode::Up);
        t.key(KeyCode::Char('d'));
        assert_eq!(t.app.selected.len(), 2);
        t.key(KeyCode::Delete);
        assert_eq!(t.app.notice.as_deref(), Some("Removed Alpha"));
        let ids: Vec<&str> = t.hub.devices().iter().map(|d| d.id.as_str()).collect();
        assert_eq!(ids, ["plain:home/a"]);
        // It's back among the available nodes, and the selection stays valid.
        assert!(t.app.available().iter().any(|n| n.id == "plain:home/b"));
        assert_eq!(t.app.my_device().unwrap().display_name(), "Beta");
        t.key(KeyCode::Char('d'));
        t.key(KeyCode::Char('d'));
        assert!(t.app.selected.is_empty());
        assert!(t.render(100, 20).contains("No devices yet"));
    }

    #[test]
    fn friendly_names_on_add_and_rename() {
        let mut t = Harness::new();
        t.message(
            "zigbee2mqtt/bridge/devices",
            br#"[{"type":"EndDevice","friendly_name":"0x01","definition":{"vendor":"Aqara","model":"RTCGQ11LM"}},
                 {"type":"EndDevice","friendly_name":"0x02","definition":{"vendor":"Aqara","model":"RTCGQ11LM"}}]"#,
        );
        t.key(KeyCode::Enter); // Configuration
        t.key(KeyCode::Enter); // into Available devices

        // The dialog suggests the product name; Esc cancels the add.
        t.key(KeyCode::Char('a'));
        assert_eq!(t.app.naming.as_ref().unwrap().input, "Aqara motion sensor");
        t.key(KeyCode::Esc);
        assert!(t.app.naming.is_none() && t.app.selected.is_empty());

        // Add with a friendly name; 'q' is typed, not quit.
        t.key(KeyCode::Char('a'));
        t.clear_input();
        t.type_text("Hallway motion q");
        t.key(KeyCode::Backspace);
        t.key(KeyCode::Backspace);
        t.key(KeyCode::Enter);
        assert!(!t.app.should_quit);
        assert_eq!(t.app.selected[0].display_name(), "Hallway motion");

        // Two devices may have the same name.
        t.key(KeyCode::Char('a'));
        t.clear_input();
        t.type_text("Hallway motion");
        t.key(KeyCode::Enter);
        assert!(t.app.naming.is_none());
        assert_eq!(t.app.selected[1].display_name(), "Hallway motion");

        // A name that's too long: the daemon refuses, the dialog stays.
        t.key(KeyCode::Tab);
        t.key(KeyCode::Char('r'));
        t.app.naming.as_mut().unwrap().input = "x".repeat(41);
        t.key(KeyCode::Enter);
        let naming = t.app.naming.as_ref().unwrap();
        assert!(
            naming.error.as_deref().unwrap().contains("at most"),
            "{naming:?}"
        );
        assert!(!naming.saving);
        t.key(KeyCode::Esc);
        t.key(KeyCode::Tab);

        // Rename from the My devices list; an empty name clears it.
        t.key(KeyCode::Tab);
        t.key(KeyCode::Char('r'));
        assert_eq!(t.app.naming.as_ref().unwrap().input, "Hallway motion");
        t.clear_input();
        t.key(KeyCode::Enter);
        assert_eq!(t.app.selected[0].friendly_name, None);
        assert_eq!(t.app.selected[0].display_name(), "0x01");

        // Renaming a device to its own current name is fine.
        t.key(KeyCode::Down);
        t.key(KeyCode::Char('r'));
        t.key(KeyCode::Enter);
        assert_eq!(t.app.selected[1].display_name(), "Hallway motion");
    }

    #[test]
    fn history_screen() {
        let mut t = Harness::with_history();
        t.message("tele/plug1/LWT", b"Online");
        t.key(KeyCode::Enter); // Configuration
        t.key(KeyCode::Enter); // into Available devices
        t.key(KeyCode::Char('a'));
        t.key(KeyCode::Enter);
        t.message("stat/plug1/POWER", b"ON");
        t.message("stat/plug1/POWER", b"OFF");

        // Open the History screen from My devices.
        t.key(KeyCode::Esc);
        t.key(KeyCode::Char('2'));
        t.key(KeyCode::Char('h'));
        assert_eq!(t.app.screen, Screen::History);
        let view = t.app.history_view.as_ref().unwrap();
        assert!(view.loaded);
        assert_eq!(view.rows.len(), 3);
        let keys: Vec<_> = view
            .keys
            .iter()
            .map(|k| (k.key.as_str(), k.count))
            .collect();
        assert_eq!(keys, vec![("LWT", 1), ("POWER", 2)]);
        assert_eq!(view.focus, HistoryPane::Values);

        // Select POWER: only its changes are shown.
        t.key(KeyCode::Down);
        t.key(KeyCode::Down);
        let view = t.app.history_view.as_ref().unwrap();
        assert_eq!(view.selected_key().unwrap().key, "POWER");
        let values: Vec<_> = view.rows.iter().map(|s| s.value.to_string()).collect();
        assert_eq!(values, vec!["OFF", "ON"]);

        // New changes show up on the next tick, POWER still selected.
        t.message("stat/plug1/POWER", b"ON");
        t.app.on_tick();
        t.pump();
        let view = t.app.history_view.as_ref().unwrap();
        assert_eq!(view.selected_key().unwrap().key, "POWER");
        assert_eq!(view.rows.len(), 3);

        // Only the newest request's answer counts.
        t.key(KeyCode::Up);
        let stale = t.app.outbox.clone();
        t.app.outbox.clear();
        t.key(KeyCode::Down);
        t.app.outbox.splice(0..0, stale);
        t.pump();
        assert_eq!(
            t.app
                .history_view
                .as_ref()
                .unwrap()
                .selected_key()
                .unwrap()
                .key,
            "POWER"
        );

        // Enter moves to the changes list, where arrows scroll.
        t.key(KeyCode::Enter);
        t.key(KeyCode::Down);
        let view = t.app.history_view.as_ref().unwrap();
        assert_eq!(
            (view.focus, view.scroll, view.key_index),
            (HistoryPane::Changes, 1, 2)
        );
        t.key(KeyCode::Esc);
        assert_eq!(t.app.screen, Screen::MyDevices);
    }

    #[test]
    fn history_needs_history_enabled() {
        let mut t = Harness::new();
        t.message("home/a/x", b"1");
        t.key(KeyCode::Enter); // Configuration
        t.key(KeyCode::Enter);
        t.key(KeyCode::Char('a'));
        t.key(KeyCode::Enter);
        t.key(KeyCode::Esc);
        t.key(KeyCode::Char('2'));
        t.key(KeyCode::Char('h'));
        assert_eq!(t.app.screen, Screen::MyDevices);
        assert!(t.app.notice.as_deref().unwrap().contains("not enabled"));
    }

    #[test]
    fn clicking_a_value_opens_its_graph() {
        let mut t = Harness::with_history();
        t.message("tele/plug1/LWT", b"Online");
        t.key(KeyCode::Enter); // Configuration
        t.key(KeyCode::Enter); // Available devices
        t.key(KeyCode::Char('a'));
        t.key(KeyCode::Enter);
        t.message("tele/plug1/SENSOR", br#"{"ENERGY":{"Power":12}}"#);
        t.message("tele/plug1/SENSOR", br#"{"ENERGY":{"Power":40}}"#);

        t.key(KeyCode::Esc);
        t.key(KeyCode::Char('2')); // My devices
        t.render(140, 40);
        let area = t
            .app
            .hits
            .borrow()
            .iter()
            .find(|h| matches!(&h.target, Target::DetailValue { key, .. } if key == "ENERGY.Power"))
            .map(|h| h.area)
            .expect("value rows are clickable");
        t.app.on_click(area.x + 2, area.y);
        t.pump();

        assert_eq!(t.app.screen, Screen::History);
        let view = t.app.history_view.as_ref().unwrap();
        assert_eq!(view.selected_key().unwrap().key, "ENERGY.Power");
        assert_eq!(view.focus, HistoryPane::Changes);
        assert_eq!(view.range, DEFAULT_RANGE);
        assert_eq!(view.to_ts - view.from_ts, RANGES[DEFAULT_RANGE].1.unwrap());
        let values: Vec<_> = view.rows.iter().map(|s| s.value.to_string()).collect();
        assert_eq!(values, vec!["40", "12"]);

        // Number keys pick a range; the choice is remembered for the next graph.
        t.key(KeyCode::Char('1'));
        let view = t.app.history_view.as_ref().unwrap();
        assert_eq!((view.range, view.to_ts - view.from_ts), (0, 3_600_000));
        t.key(KeyCode::Char('-'));
        assert_eq!(t.app.history_view.as_ref().unwrap().range, 1);
        t.key(KeyCode::Char('9')); // all
        assert_eq!(t.app.history_view.as_ref().unwrap().rows.len(), 2);
        assert_eq!(t.app.history_range, 8);

        // A range button click.
        t.render(140, 40);
        let hit = t
            .app
            .hits
            .borrow()
            .iter()
            .find(|h| h.target == Target::HistoryRange(2))
            .map(|h| h.area)
            .expect("range buttons are clickable");
        t.app.on_click(hit.x, hit.y);
        t.pump();
        assert_eq!(t.app.history_view.as_ref().unwrap().range, 2);

        // A value without stored changes: all values, with a notice.
        t.key(KeyCode::Esc);
        t.app.open_history_for("tasmota:plug1", Some("nothing"));
        t.pump();
        assert_eq!(t.app.history_view.as_ref().unwrap().key_index, 0);
        assert!(
            t.app
                .notice
                .as_deref()
                .unwrap()
                .contains("No changes of nothing")
        );

        // Clicking a value of a device not in My devices explains why nothing opens.
        t.key(KeyCode::Esc);
        t.app.open_history_for("plain:elsewhere", Some("x"));
        assert_eq!(t.app.screen, Screen::MyDevices);
        assert!(t.app.notice.as_deref().unwrap().contains("My devices"));
    }

    #[test]
    fn locations_are_defined_and_devices_put_in_them() {
        let mut t = Harness::new();
        t.message("home/a/x", b"1");
        t.message("home/b/x", b"2");
        t.key(KeyCode::Enter); // Configuration
        t.key(KeyCode::Enter); // Available devices: add both
        for _ in 0..2 {
            t.key(KeyCode::Char('a'));
            t.key(KeyCode::Enter);
        }
        t.key(KeyCode::Esc);

        // Define a location on the Locations screen.
        t.key(KeyCode::Char('3'));
        assert_eq!(t.app.screen, Screen::Locations);
        assert!(t.render(100, 30).contains("No locations yet"));
        t.key(KeyCode::Char('a'));
        t.type_text("Kitchen");
        t.key(KeyCode::Enter);
        assert!(t.app.naming.is_none());
        assert_eq!(t.app.locations, t.hub.locations());
        assert_eq!(t.app.locations[0].name, "Kitchen");

        // Put a device in it from My devices with the picker.
        t.key(KeyCode::Esc);
        t.key(KeyCode::Char('2'));
        t.key(KeyCode::Char('l'));
        assert_eq!(
            t.app.picker.as_ref().unwrap().index,
            0,
            "starts at its current: none"
        );
        t.key(KeyCode::Down);
        t.key(KeyCode::Enter);
        assert!(t.app.picker.is_none());
        assert_eq!(
            t.app.location_name(t.app.selected[0].location.as_deref()),
            Some("Kitchen")
        );
        assert_eq!(t.app.notice.as_deref(), Some("home/a is in Kitchen"));
        let screen = t.render(140, 30);
        assert!(screen.contains("Kitchen"), "{screen}");
        assert!(screen.contains("Location"), "{screen}");

        // "New location…" in the picker creates one and puts the device there.
        t.key(KeyCode::Down);
        t.key(KeyCode::Char('l'));
        t.key(KeyCode::End);
        t.key(KeyCode::Enter);
        assert!(t.app.naming.is_some());
        t.type_text("Garage");
        t.key(KeyCode::Enter);
        assert_eq!(t.app.locations.len(), 2);
        assert_eq!(
            t.app.location_name(t.app.selected[1].location.as_deref()),
            Some("Garage")
        );

        // Clicking a picker entry picks it; clicking outside closes the picker.
        t.key(KeyCode::Char('l'));
        t.render(140, 30);
        let area = t
            .app
            .hits
            .borrow()
            .iter()
            .find(|h| h.target == Target::PickerEntry(0))
            .map(|h| h.area)
            .unwrap();
        t.app.on_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: area.x + 1,
            row: area.y,
            modifiers: KeyModifiers::NONE,
        });
        t.pump();
        assert_eq!(t.app.selected[1].location, None);
        t.key(KeyCode::Char('l'));
        t.render(140, 30);
        t.app.on_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        });
        assert!(t.app.picker.is_none());

        // Rename: the devices move along. Duplicates are refused in the dialog.
        t.key(KeyCode::Esc);
        t.key(KeyCode::Char('3'));
        let screen = t.render(100, 30);
        assert!(
            screen.contains("Kitchen") && screen.contains("No location"),
            "{screen}"
        );
        t.key(KeyCode::Char('r'));
        t.clear_input();
        t.type_text("garage");
        t.key(KeyCode::Enter);
        assert!(
            t.app
                .naming
                .as_ref()
                .unwrap()
                .error
                .as_deref()
                .unwrap()
                .contains("already")
        );
        t.clear_input();
        t.type_text("Kitchen & dining");
        t.key(KeyCode::Enter);
        assert_eq!(
            t.app.location_name(t.app.selected[0].location.as_deref()),
            Some("Kitchen & dining")
        );

        // Removing a location with devices asks for a second d.
        t.key(KeyCode::Char('d'));
        assert!(t.app.notice.as_deref().unwrap().contains("press d again"));
        assert_eq!(t.app.locations.len(), 2);
        t.key(KeyCode::Char('d'));
        assert_eq!(t.app.locations.len(), 1);
        assert_eq!(t.app.selected[0].location, None);
        // An empty location goes at once; "No location" can't be removed.
        t.key(KeyCode::Char('d'));
        assert!(t.app.locations.is_empty());
        t.key(KeyCode::Char('d'));
        t.key(KeyCode::Char('r'));
        assert!(t.app.naming.is_none());
    }

    #[test]
    fn my_devices_sort_by_column() {
        let mut t = Harness::new();
        // Shelly: vendor from the topic. Aqara: vendor and type from Zigbee2MQTT.
        t.message("shellies/shellyplug-s-A1/relay/0", b"on");
        t.message(
            "zigbee2mqtt/bridge/devices",
            br#"[{"type":"EndDevice","friendly_name":"pir","definition":{"vendor":"Aqara","model":"RTCGQ11LM"}}]"#,
        );
        t.message("home/thing/x", b"1");
        for (id, name) in [
            ("plain:home/thing", "Zeta"),
            ("shelly:shellyplug-s-A1", "Alpha"),
            ("z2m:pir", "Mid"),
        ] {
            t.hub
                .request(Request::AddDevice {
                    id: id.into(),
                    name: name.into(),
                    location: None,
                })
                .unwrap();
        }
        t.pump();
        t.key(KeyCode::Char('1')); // Configuration
        t.key(KeyCode::Char('2'));
        let names = |t: &Harness| -> Vec<String> {
            t.app
                .device_order()
                .iter()
                .map(|&i| t.app.selected[i].display_name().to_string())
                .collect()
        };
        assert_eq!(names(&t), ["Alpha", "Mid", "Zeta"]);

        // Select "Mid", then sort by location (s): the selection follows it.
        t.app.devices_index = 1;
        assert_eq!(t.app.my_device().unwrap().display_name(), "Mid");
        t.hub
            .request(Request::AddLocation {
                id: None,
                name: "Attic".into(),
                device: None,
            })
            .unwrap();
        t.hub
            .request(Request::SetLocation {
                id: "plain:home/thing".into(),
                location: Some(location_id(&t, "Attic")),
            })
            .unwrap();
        t.pump();
        t.key(KeyCode::Char('s'));
        assert_eq!(
            t.app.devices_sort,
            DeviceSort {
                column: SortColumn::Location,
                ascending: true
            }
        );
        // Devices without a location go last, also when reversed.
        assert_eq!(names(&t), ["Zeta", "Alpha", "Mid"]);
        assert_eq!(t.app.my_device().unwrap().display_name(), "Mid");
        t.key(KeyCode::Char('S'));
        // Same location: still by name, A to Z.
        assert_eq!(names(&t), ["Zeta", "Alpha", "Mid"]);
        assert!(!t.app.devices_sort.ascending);

        // Clicking a header sorts by it; clicking it again reverses.
        let screen = t.render(160, 30);
        let header = |t: &Harness, column| {
            t.app
                .hits
                .borrow()
                .iter()
                .find(|h| h.target == Target::DeviceColumn(column))
                .map(|h| h.area)
                .unwrap()
        };
        let vendor = header(&t, SortColumn::Vendor);
        let line = screen.lines().nth(vendor.y as usize).unwrap();
        let at: String = line.chars().skip(vendor.x as usize).take(6).collect();
        assert_eq!(
            at, "Vendor",
            "the click area is where the header is drawn: {line}"
        );
        t.app.on_click(vendor.x, vendor.y);
        assert_eq!(names(&t), ["Mid", "Alpha", "Zeta"], "Aqara, Shelly, none");
        t.app.on_click(vendor.x, vendor.y);
        assert_eq!(names(&t), ["Alpha", "Mid", "Zeta"]);
        let screen = t.render(160, 30);
        assert!(screen.contains("Vendor ▼"), "{screen}");
        let kind = header(&t, SortColumn::Type);
        t.app.on_click(kind.x, kind.y);
        assert_eq!(names(&t), ["Mid", "Alpha", "Zeta"], "motion, plug, unknown");

        // Actions use the device shown at the selected row.
        t.render(160, 30);
        let row = t
            .app
            .hits
            .borrow()
            .iter()
            .find(|h| h.target == Target::Device(1))
            .map(|h| h.area)
            .unwrap();
        t.app.on_click(row.x + 3, row.y);
        t.key(KeyCode::Char('r'));
        assert_eq!(t.app.naming.as_ref().unwrap().input, "Alpha");
    }

    #[test]
    fn a_location_can_be_chosen_when_adding() {
        let mut t = Harness::new();
        for topic in ["home/a/x", "home/b/x", "home/c/x"] {
            t.message(topic, b"1");
        }
        t.hub
            .request(Request::AddLocation {
                id: None,
                name: "Kitchen".into(),
                device: None,
            })
            .unwrap();
        t.hub
            .request(Request::AddLocation {
                id: None,
                name: "Hall".into(),
                device: None,
            })
            .unwrap();
        t.pump();
        t.key(KeyCode::Enter); // Configuration
        t.key(KeyCode::Enter); // Available devices

        // Tab to the location field; ↓ steps through none, Kitchen, Hall.
        t.key(KeyCode::Char('a'));
        assert_eq!(t.app.naming.as_ref().unwrap().location.as_deref(), Some(""));
        t.key(KeyCode::Tab);
        t.key(KeyCode::Down);
        t.key(KeyCode::Down);
        assert_eq!(
            t.app.naming.as_ref().unwrap().location.as_deref(),
            Some("Hall")
        );
        t.key(KeyCode::Down);
        t.key(KeyCode::Down);
        t.key(KeyCode::Up);
        assert_eq!(
            t.app.naming.as_ref().unwrap().location.as_deref(),
            Some(""),
            "wraps around"
        );
        t.key(KeyCode::Down);
        let screen = t.render(100, 30);
        assert!(screen.contains("Location  Kitchen"), "{screen}");
        // Tab back to the name; typing goes there.
        t.key(KeyCode::BackTab);
        t.clear_input();
        t.type_text("Lamp");
        t.key(KeyCode::Enter);
        assert!(t.app.naming.is_none());
        assert_eq!(
            t.app.location_name(t.app.selected[0].location.as_deref()),
            Some("Kitchen")
        );
        assert_eq!(t.app.notice.as_deref(), Some("Added Lamp in Kitchen"));

        // The next add starts with no location again.
        t.key(KeyCode::Char('a'));
        assert_eq!(t.app.naming.as_ref().unwrap().location.as_deref(), Some(""));
        // A name already used in the chosen location is refused.
        t.key(KeyCode::Tab);
        t.type_text("kitchen");
        t.key(KeyCode::BackTab);
        t.clear_input();
        t.type_text("Lamp");
        t.key(KeyCode::Enter);
        let naming = t.app.naming.as_ref().unwrap();
        assert!(
            naming.error.as_deref().unwrap().contains("in Kitchen"),
            "{naming:?}"
        );
        t.key(KeyCode::Tab);
        t.clear_input();
        t.type_text("Attic");
        let screen = t.render(100, 30);
        assert!(screen.contains("(new location)"), "{screen}");
        t.key(KeyCode::Enter);
        assert!(t.app.naming.is_none());
        assert_eq!(t.app.locations.len(), 3);
        assert_eq!(
            t.app.location_name(t.app.selected[1].location.as_deref()),
            Some("Attic")
        );

        // The next add starts with no location again.
        t.key(KeyCode::Char('a'));
        assert_eq!(t.app.naming.as_ref().unwrap().location.as_deref(), Some(""));
        // Renaming has no location field; Tab does nothing there.
        t.key(KeyCode::Esc);
        t.key(KeyCode::Tab);
        t.key(KeyCode::Char('r'));
        t.key(KeyCode::Tab);
        let naming = t.app.naming.as_ref().unwrap();
        assert_eq!(
            (naming.location.as_deref(), naming.field),
            (None, NamingField::Name)
        );
    }

    #[test]
    fn low_batteries_are_notified_on_the_main_menu() {
        let mut t = Harness::new();
        t.message("home/a/battery", b"50");
        t.hub
            .request(Request::AddDevice {
                id: "plain:home/a".into(),
                name: "Remote".into(),
                location: None,
            })
            .unwrap();
        t.pump();
        assert!(t.render(100, 30).contains("No notifications"));
        t.key(KeyCode::Char('2')); // Monitors
        t.key(KeyCode::Char('a'));
        assert_eq!(
            t.app.monitor_form.as_ref().unwrap().field,
            MonitorField::Type
        );
        t.key(KeyCode::Tab);
        t.key(KeyCode::Char(' ')); // the device list
        t.key(KeyCode::Enter); // the device
        t.key(KeyCode::Tab);
        t.key(KeyCode::Tab);
        assert_eq!(
            t.app.monitor_form.as_ref().unwrap().field,
            MonitorField::Threshold
        );
        assert!(t.render(100, 24).contains("Threshold off"));
        // ↑ starts at 20 %, steps of 5; typing works too.
        t.key(KeyCode::Up);
        assert!(t.render(100, 24).contains("Threshold below 20_ %"));
        t.key(KeyCode::Down);
        assert_eq!(t.app.monitor_form.as_ref().unwrap().threshold, "15");
        t.clear_input();
        t.type_text("x2y5");
        assert_eq!(t.app.monitor_form.as_ref().unwrap().threshold, "25");
        t.key(KeyCode::Enter);
        assert!(t.app.monitor_form.is_none());
        assert_eq!(
            t.hub.monitors()[0].threshold,
            Some(crate::node::Value::Number(25.0))
        );
        assert!(t.render(140, 20).contains("< 25 %"));

        // Below 25 %: a notification on the main menu.
        t.message("home/a/battery", b"10");
        t.pump();
        t.key(KeyCode::Esc);
        assert_eq!(t.app.screen, Screen::MainMenu);
        let menu = t.render(100, 30);
        assert!(menu.contains("Notifications (1)"), "{menu}");
        assert!(
            menu.contains("Battery low: Remote is at 10 % (battery, notify below 25 %)"),
            "{menu}"
        );
        // Replaced, it stays as a log entry, marked as ended.
        t.message("home/a/battery", b"100");
        t.pump();
        let menu = t.render(140, 30);
        assert!(menu.contains("Notifications (1)"), "{menu}");
        assert!(menu.contains("→"), "the time it ended: {menu}");
        // Tab goes to the notifications, d dismisses.
        t.key(KeyCode::Tab);
        assert!(t.app.notifications_focused);
        t.key(KeyCode::Char('d'));
        assert!(t.app.notifications.is_empty());
        assert!(!t.app.notifications_focused, "back to the menu");
        assert!(t.render(100, 30).contains("No notifications"));
        assert_eq!(t.app.notice.as_deref(), Some("Dismissed the notification"));
        t.key(KeyCode::Tab);
        assert!(!t.app.notifications_focused, "nothing to go to");
        assert_eq!(step_notify("5", false), "");
        assert_eq!(step_notify("95", true), "95");
        assert_eq!(step_notify("22", false), "20");
    }

    #[test]
    fn batteries_are_monitored_as_bars() {
        let mut t = Harness::new();
        t.message("home/a/battery", b"20");
        t.message("home/b/voltage", b"2.8");
        t.message("home/b/temp", b"21");
        for (id, name) in [("plain:home/a", "Remote"), ("plain:home/b", "Sensor")] {
            t.hub
                .request(Request::AddDevice {
                    id: id.into(),
                    name: name.into(),
                    location: None,
                })
                .unwrap();
        }
        t.pump();
        t.key(KeyCode::Char('2')); // Monitors
        assert_eq!(t.app.screen, Screen::Monitors);
        assert!(t.render(100, 20).contains("Nothing monitored yet"));

        // Adding starts at the type (battery) and the device with a battery
        // value; Space on the device opens the list.
        t.hub
            .request(Request::SetLocation {
                id: "plain:home/a".into(),
                location: None,
            })
            .unwrap();
        t.hub
            .request(Request::AddLocation {
                id: None,
                name: "Hall".into(),
                device: None,
            })
            .unwrap();
        t.hub
            .request(Request::SetLocation {
                id: "plain:home/b".into(),
                location: Some(location_id(&t, "Hall")),
            })
            .unwrap();
        t.pump();
        t.key(KeyCode::Char('a'));
        assert!(t.render(100, 24).contains("Type      battery ▾"));
        t.key(KeyCode::Tab);
        t.key(KeyCode::Char(' '));
        let form = t.app.monitor_form.as_ref().unwrap();
        assert_eq!(
            form.list,
            Some(FormList {
                field: MonitorField::Device,
                index: 0
            })
        );
        let screen = t.render(100, 24);
        assert!(screen.contains("Choose a device"), "{screen}");
        assert!(
            screen
                .lines()
                .any(|l| l.contains("Sensor") && l.contains("Hall") && l.contains("voltage 2.8")),
            "{screen}"
        );
        // Enter takes it, with its value and range 0–100, and moves on.
        t.key(KeyCode::Enter);
        let form = t.app.monitor_form.as_ref().unwrap();
        assert_eq!(form.list, None);
        assert_eq!(form.field, MonitorField::Key);
        assert_eq!(
            (form.device_id(), form.key.as_str()),
            ("plain:home/a", "battery")
        );
        assert_eq!(form.profile, "Percent", "the model's 0–100 range");
        assert!(t.render(100, 24).contains("no location"));
        t.key(KeyCode::Enter);
        assert!(t.app.monitor_form.is_none());
        assert_eq!(t.app.notice.as_deref(), Some("Monitoring Remote battery"));

        // The sensor's voltage, with a profile chosen from the list.
        t.key(KeyCode::Char('a'));
        // Remote's battery is monitored now, so the form starts at Sensor.
        assert_eq!(
            t.app.monitor_form.as_ref().unwrap().device_id(),
            "plain:home/b"
        );
        t.key(KeyCode::Tab);
        t.key(KeyCode::Char(' '));
        t.key(KeyCode::Down); // stays at the last
        t.key(KeyCode::Enter);
        let form = t.app.monitor_form.as_ref().unwrap();
        assert_eq!(form.device_id(), "plain:home/b");
        assert_eq!(form.key, "voltage", "voltage keys come before others");
        assert!(t.render(100, 24).contains("in Hall"));
        t.key(KeyCode::Down);
        assert_eq!(t.app.monitor_form.as_ref().unwrap().key, "temp");
        t.key(KeyCode::Up);
        t.key(KeyCode::Tab);
        assert_eq!(t.app.monitor_form.as_ref().unwrap().profile, "Percent");
        t.key(KeyCode::Char(' ')); // opens the profile list
        let screen = t.render(100, 24);
        assert!(screen.contains("Choose a battery profile"), "{screen}");
        assert!(
            screen
                .lines()
                .any(|l| l.contains("CR2032 (mV)") && l.contains("2500 – 3000")),
            "{screen}"
        );
        for _ in 0..4 {
            t.key(KeyCode::Down);
        }
        t.key(KeyCode::Enter);
        let form = t.app.monitor_form.as_ref().unwrap();
        assert_eq!(form.profile, "2×AA/AAA alkaline (V)");
        assert_eq!(form.list, None);
        assert!(t.render(100, 24).contains("2 – 3"));
        // Enter saves from any field.
        assert_eq!(form.field, MonitorField::Profile);
        t.key(KeyCode::Enter);
        assert!(t.app.monitor_form.is_none(), "{:?}", t.app.monitor_form);
        // The same value twice is refused.
        t.key(KeyCode::Char('a'));
        t.key(KeyCode::Enter);
        let form = t.app.monitor_form.as_ref().unwrap();
        assert!(
            form.error.as_deref().unwrap().contains("already monitored"),
            "{form:?}"
        );
        t.key(KeyCode::Esc);

        // Lowest level first: Remote at 20 %, then Sensor at 80 %.
        let order: Vec<&str> = t
            .app
            .monitor_order()
            .iter()
            .map(|&i| t.app.monitors[i].key.as_str())
            .collect();
        assert_eq!(order, ["battery", "voltage"]);
        let screen = t.render(160, 20);
        assert!(
            screen.contains(" 20 %") && screen.contains(" 80 %"),
            "{screen}"
        );
        assert!(screen.contains("2×AA/AAA alkaline (V)  2 – 3"), "{screen}");

        // A new value moves the bar.
        t.message("home/a/battery", b"95");
        t.pump();
        assert!(t.render(120, 20).contains(" 95 %"));

        // Change the selected one (now Sensor, the lowest), then remove it.
        t.app.monitors_index = 0;
        t.key(KeyCode::Char('e'));
        let form = t.app.monitor_form.as_ref().unwrap();
        assert_eq!(
            (form.key.as_str(), form.profile.as_str()),
            ("voltage", "2×AA/AAA alkaline (V)")
        );
        assert_eq!(form.device_id(), "plain:home/b");
        t.key(KeyCode::Esc);
        t.key(KeyCode::Char('d'));
        assert_eq!(t.app.monitors.len(), 2);
        t.key(KeyCode::Char('d'));
        assert_eq!(t.app.monitors.len(), 1);
        assert_eq!(t.hub.monitors()[0].key, "battery");
        // A profile that has gone from the file is shown as missing.
        t.hub.set_profiles(battery::ProfileSet::none());
        t.pump();
        let screen = t.render(140, 20);
        assert!(screen.contains("no profile \"Percent\""), "{screen}");
    }

    #[test]
    fn generic_monitors_are_added_in_the_form() {
        let mut t = Harness::new();
        t.message("home/d/open", b"false");
        t.message("home/d/temp", b"21");
        t.hub
            .request(Request::AddDevice {
                id: "plain:home/d".into(),
                name: "Door".into(),
                location: None,
            })
            .unwrap();
        t.pump();
        t.key(KeyCode::Char('2')); // Monitors
        t.key(KeyCode::Char('a'));
        t.key(KeyCode::Down); // generic
        let form = t.app.monitor_form.as_ref().unwrap();
        assert_eq!(form.kind, MonitorKind::Generic);
        let screen = t.render(100, 24);
        assert!(!screen.contains("Profile"), "{screen}");
        assert!(screen.contains("Notify    "), "{screen}");
        // The first value is on/off: only "is", chosen with ↑↓.
        t.key(KeyCode::Tab);
        t.key(KeyCode::Tab);
        let form = t.app.monitor_form.as_ref().unwrap();
        assert_eq!((form.key.as_str(), form.when), ("open", Condition::Is));
        t.key(KeyCode::Tab);
        t.key(KeyCode::Down);
        assert_eq!(t.app.monitor_form.as_ref().unwrap().when, Condition::Is);
        t.key(KeyCode::Tab);
        t.key(KeyCode::Down);
        assert_eq!(t.app.monitor_form.as_ref().unwrap().threshold, "on");
        // The level: warn, then info.
        t.key(KeyCode::Tab);
        t.key(KeyCode::Down);
        assert_eq!(t.app.monitor_form.as_ref().unwrap().level, Level::Info);
        t.key(KeyCode::Enter);
        assert!(t.app.monitor_form.is_none(), "{:?}", t.app.monitor_form);
        let m = &t.hub.monitors()[0];
        assert_eq!(
            (m.kind, m.when, &m.threshold, m.level, m.profile.as_str()),
            (
                MonitorKind::Generic,
                Condition::Is,
                &Some(crate::node::Value::Bool(true)),
                Level::Info,
                ""
            )
        );

        // A number: below, above or is; ↑ starts at the value now.
        t.key(KeyCode::Char('a'));
        t.key(KeyCode::Down); // generic
        t.key(KeyCode::Tab);
        t.key(KeyCode::Tab);
        t.key(KeyCode::Down); // temp
        t.key(KeyCode::Tab);
        assert_eq!(t.app.monitor_form.as_ref().unwrap().when, Condition::Below);
        t.key(KeyCode::Down);
        assert_eq!(t.app.monitor_form.as_ref().unwrap().when, Condition::Above);
        t.key(KeyCode::Tab);
        t.key(KeyCode::Up);
        assert_eq!(t.app.monitor_form.as_ref().unwrap().threshold, "21");
        t.type_text("x5");
        t.key(KeyCode::Tab); // level
        t.key(KeyCode::Tab); // margin
        t.type_text("2");
        t.key(KeyCode::Tab); // silent: ↑ starts at 1h, then 6h
        t.key(KeyCode::Up);
        t.key(KeyCode::Up);
        assert_eq!(t.app.monitor_form.as_ref().unwrap().silent, "6h");
        t.key(KeyCode::Tab); // its level
        t.key(KeyCode::Up);
        t.key(KeyCode::Tab);
        t.type_text("Too warm: {value}");
        t.key(KeyCode::Enter);
        assert!(t.app.monitor_form.is_none(), "{:?}", t.app.monitor_form);
        let m = &t.hub.monitors()[1];
        assert_eq!(
            (m.when, &m.threshold, m.margin, m.text.as_deref()),
            (
                Condition::Above,
                &Some(crate::node::Value::Number(215.0)),
                Some(2.0),
                Some("Too warm: {value}")
            )
        );
        assert_eq!(
            (m.silent_after.map(|p| p.minutes), m.silent_level),
            (Some(360), Level::Error)
        );
        let screen = t.render(140, 20);
        assert!(screen.contains("> 215"), "{screen}");
        assert!(
            screen.contains("Reported") && screen.contains("s ago"),
            "{screen}"
        );
        assert!(screen.contains("is on"), "{screen}");
        t.message("home/d/open", b"true");
        t.pump();
        let screen = t.render(140, 20);
        assert!(screen.contains("● notifying (info)"), "{screen}");
    }

    #[test]
    fn same_sensors_are_offered_the_same_profile() {
        let mut t = Harness::new();
        t.message(
            "zigbee2mqtt/bridge/devices",
            br#"[{"type":"EndDevice","friendly_name":"0x01","definition":{"vendor":"Aqara","model":"RTCGQ11LM"}},
                 {"type":"EndDevice","friendly_name":"0x02","definition":{"vendor":"Aqara","model":"RTCGQ11LM"}}]"#,
        );
        for (topic, id) in [
            ("zigbee2mqtt/0x01", "z2m:0x01"),
            ("zigbee2mqtt/0x02", "z2m:0x02"),
        ] {
            t.message(topic, br#"{"battery":100,"voltage":3045}"#);
            t.hub
                .request(Request::AddDevice {
                    id: id.into(),
                    name: String::new(),
                    location: None,
                })
                .unwrap();
        }
        // The second sensor is monitored already.
        t.hub
            .request(Request::SetMonitor {
                monitor: Monitor::battery("z2m:0x02", "voltage", "CR2032 (mV)", None),
                replace: None,
            })
            .unwrap();
        t.pump();
        t.key(KeyCode::Char('2')); // Monitors
        // The first sensor: voltage first, and the first mV profile. It is
        // the one whose battery isn't monitored yet.
        t.key(KeyCode::Char('a'));
        let form = t.app.monitor_form.as_ref().unwrap();
        assert_eq!(form.device_id(), "z2m:0x01");
        assert_eq!(
            (form.key.as_str(), form.profile.as_str()),
            ("voltage", "CR2032 (mV)")
        );
        t.key(KeyCode::Esc);
        // Once a sensor of that model uses another profile, it is offered.
        t.hub
            .request(Request::SetMonitor {
                monitor: Monitor::battery("z2m:0x02", "voltage", "CR2450 (mV)", None),
                replace: Some(("z2m:0x02".into(), "voltage".into())),
            })
            .unwrap();
        t.pump();
        t.key(KeyCode::Char('a'));
        let form = t.app.monitor_form.as_ref().unwrap();
        assert_eq!(form.profile, "CR2450 (mV)");
        // Choose another profile from the list, then Enter saves it.
        t.key(KeyCode::Tab);
        t.key(KeyCode::Tab);
        t.key(KeyCode::Tab);
        t.key(KeyCode::Down); // opens the list
        t.key(KeyCode::Down);
        t.key(KeyCode::Enter); // takes the entry
        assert_eq!(
            t.app.monitor_form.as_ref().unwrap().profile,
            "2×AA/AAA alkaline (mV)"
        );
        t.key(KeyCode::Enter); // saves
        assert!(t.app.monitor_form.is_none(), "{:?}", t.app.monitor_form);
        let saved = t
            .hub
            .monitors()
            .iter()
            .find(|b| b.device_id == "z2m:0x01")
            .unwrap();
        assert_eq!(saved.profile, "2×AA/AAA alkaline (mV)");
    }
}
