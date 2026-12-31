//! Automations: rules written in Rhai, in the `.rhai` files of the
//! automations folder (`scripts/automation`). Each rule declares its inputs
//! (device values, the state of other rules, variables) and a `when`
//! condition over them, so the app knows what is connected to what and can
//! draw it. A rule that is on can raise a notification, and rules can set
//! variables (also settable by the user) that other rules read.
//!
//! Each file is compiled on its own ([`FileRules`]); [`RuleSet::link`] puts
//! the files together. Rule names are shared by all files, so rules can use
//! each other across files. Variables and enumeration types belong to their
//! file unless declared with `global: true`.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use rhai::{AST, Array, Dynamic, Engine, FnPtr, Map, Module, NativeCallContext, Scope};
use serde::{Deserialize, Serialize};

use crate::log::Level;
use crate::node::Value;

/// Written as `examples.rhai` when the automations folder doesn't exist yet.
pub const STARTER_AUTOMATIONS: &str = include_str!("automations.rhai");

/// Most script operations allowed for loading a file or one evaluation.
const MAX_OPERATIONS: u64 = 200_000;

/// Where an input of a rule comes from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum InputSource {
    /// A value of a device: `device` as written in the script
    /// (`Location/Name`, `Name` or a device ID).
    Value { device: String, key: String },
    /// Whether another rule is on.
    Rule(String),
    /// A variable, by its ID (see [`VariableInfo::id`]).
    Variable(String),
    /// The local time, to the minute ("2026-12-15 22:14"); scripts see a
    /// map with the hour, weekday, sun, ... (see [`clock_map`]).
    Clock,
    /// What smarthomed is doing: "start", "reload" (of the input's file),
    /// "running" or "stopping" (see [`APP_STATES`]).
    AppState,
    /// A button of a card, by its ID (`file.rhai::name`): `true` while it
    /// is being pressed (one pass), else `false`.
    Button(String),
}

/// The values of `app_state()`.
pub const APP_STATES: [&str; 4] = ["start", "reload", "running", "stopping"];

impl InputSource {
    /// How it is shown, e.g. "Kitchen/Freezer · temperature".
    pub fn label(&self) -> String {
        match self {
            InputSource::Value { device, key } => format!("{device} · {key}"),
            InputSource::Rule(name) => name.clone(),
            InputSource::Variable(id) => format!("variable {}", variable_name(id)),
            InputSource::Clock => "clock".into(),
            InputSource::AppState => "app state".into(),
            InputSource::Button(id) => format!("button {}", variable_name(id)),
        }
    }
}

/// The name part of a variable ID.
pub fn variable_name(id: &str) -> &str {
    id.split_once("::").map_or(id, |(_, name)| name)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RuleInput {
    /// The name the `when` function knows it by, e.g. `temp`.
    pub name: String,
    pub source: InputSource,
}

/// What a frontend knows about a rule: what it is connected to.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RuleInfo {
    /// Its key, with its file: `kitchen/Freezer warm` (see `qualified`).
    pub name: String,
    /// Its name as written in its file: `Freezer warm`.
    #[serde(default)]
    pub short: String,
    /// The file it is defined in, e.g. `kitchen.rhai`.
    #[serde(default)]
    pub file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub inputs: Vec<RuleInput>,
    /// Whether it raises a notification while on...
    pub notifies: bool,
    /// ...and its level.
    #[serde(default)]
    pub level: Level,
    /// How long (ms) the condition must hold before the rule turns on...
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay_on: Option<i64>,
    /// ...and how long the rule stays on after the condition stops holding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay_off: Option<i64>,
    /// While on, the notification is raised again this often (ms).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repeat: Option<i64>,
    /// Whether a `reset` function restarts its timer.
    #[serde(default)]
    pub resets: bool,
    /// Whether it sends its `control` and `send_when_*` commands for its
    /// current state again when smarthomed starts or its file is loaded.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub resend: bool,
    /// The variables (IDs) it sets when it turns on...
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sets_on: Vec<String>,
    /// ...and when it turns off.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sets_off: Vec<String>,
    /// The devices it drives.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub controls: Vec<ControlInfo>,
    /// The commands it sends when it turns on, and off (as shown).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sends_on: Vec<SendInfo>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sends_off: Vec<SendInfo>,
}

/// A device a rule drives: the values in `on` are set when the rule turns
/// on, those in `off` when it turns off (either may be empty).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ControlInfo {
    /// As written: "Location/Name", a name or a device ID.
    pub device: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub on: Vec<(String, Value)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub off: Vec<(String, Value)>,
}

/// Values set together, e.g. "light/0 = on, brightness = 80".
pub fn values_text(values: &[(String, Value)]) -> String {
    values
        .iter()
        .map(|(k, v)| format!("{k} = {v}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// A command worked out and ready to go to a device.
#[derive(Debug, Clone, PartialEq)]
pub enum Outgoing {
    /// Set values of a device, together (`device` as written in the
    /// script).
    Device {
        device: String,
        values: Vec<(String, Value)>,
    },
    /// Publish an MQTT message.
    Publish { topic: String, payload: String },
}

impl Outgoing {
    /// Its value, e.g. "ON"; the payload for publish.
    pub fn value_text(&self) -> String {
        match self {
            Outgoing::Device { values, .. } => match values.as_slice() {
                [(_, value)] => value.to_string(),
                _ => values_text(values),
            },
            Outgoing::Publish { payload, .. } => payload.clone(),
        }
    }

    /// For the log, e.g. "Hall/Lamp state = ON".
    pub fn label(&self) -> String {
        match self {
            Outgoing::Device { device, values } => format!("{device} {}", values_text(values)),
            Outgoing::Publish { topic, payload } => format!("{topic} ← {payload}"),
        }
    }
}

/// A command a rule or trigger sends, as the frontends show it: e.g.
/// "Hall/Fan state =" and "TOGGLE", or "publish home/alarm" and a value
/// worked out by a function in the script.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SendInfo {
    /// What it sets: "Hall/Fan state =", or "publish home/alarm".
    pub target: String,
    /// The value, when the script gives it as is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// The function working the value out, as written in the script.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

impl SendInfo {
    /// E.g. "Hall/Fan state = TOGGLE"; "Hall/Lamp brightness = (from the
    /// script)" for a value worked out each time.
    pub fn label(&self) -> String {
        format!(
            "{} {}",
            self.target,
            self.value.as_deref().unwrap_or("(from the script)")
        )
    }
}

/// What a rule or trigger last did with one of its commands.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Sent {
    /// When (unix ms).
    pub at: i64,
    /// The value it worked out (a payload for publish); `None` when working
    /// it out failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// Why it wasn't sent (paused, or an error); `None` when it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
}

/// A command as written in a script: its value may be a function of the
/// inputs.
#[derive(Clone)]
enum CommandDecl {
    /// One value of a device...
    Device {
        device: String,
        key: String,
        value: CommandValue,
    },
    /// ...or several together: a map of key → value.
    DeviceValues {
        device: String,
        values: CommandValue,
    },
    Publish {
        topic: String,
        payload: CommandValue,
    },
}

#[derive(Clone)]
enum CommandValue {
    Fixed(Dynamic),
    /// A function, and its text in the script (if it could be found).
    Script(FnPtr, Option<String>),
}

impl CommandDecl {
    /// As shown on the Automations screen.
    fn info(&self) -> SendInfo {
        let (target, v) = match self {
            CommandDecl::Device { device, key, value } => (format!("{device} {key} ="), value),
            CommandDecl::DeviceValues { device, values } => (device.clone(), values),
            CommandDecl::Publish { topic, payload } => (format!("publish {topic}"), payload),
        };
        match v {
            CommandValue::Fixed(d) => SendInfo {
                target,
                value: Some(match (self, d.clone().try_cast::<Map>()) {
                    (CommandDecl::DeviceValues { .. }, Some(map)) => map
                        .iter()
                        .map(|(k, v)| format!("{k} = {v}"))
                        .collect::<Vec<_>>()
                        .join(", "),
                    _ => d.to_string(),
                }),
                code: None,
            },
            CommandValue::Script(_, code) => SendInfo {
                target,
                value: None,
                code: code.clone(),
            },
        }
    }
}

/// The text of argument `index` (from 0) of the call at `pos` in `text`,
/// e.g. `|i| i.level * 2` of `command("Hall/Lamp", "brightness", |i|
/// i.level * 2)`. Strings, comments and brackets are skipped over.
fn call_argument(text: &str, pos: rhai::Position, index: usize) -> Option<String> {
    let (line, column) = (pos.line()?, pos.position()?);
    let start: usize = text
        .split_inclusive('\n')
        .take(line - 1)
        .map(str::len)
        .sum::<usize>()
        + text
            .split_inclusive('\n')
            .nth(line - 1)?
            .char_indices()
            .nth(column - 1)?
            .0;
    let rest = &text[start..];
    let open = rest.find('(')?;
    let mut chars = rest[open + 1..].char_indices().peekable();
    let body = &rest[open + 1..];
    let (mut depth, mut arg, mut from) = (0usize, 0usize, 0usize);
    while let Some((i, c)) = chars.next() {
        match c {
            '"' | '`' | '\'' => {
                // To the closing quote (a backslash escapes the next one).
                while let Some((_, d)) = chars.next() {
                    if d == '\\' {
                        chars.next();
                    } else if d == c {
                        break;
                    }
                }
            }
            '/' if chars.peek().is_some_and(|(_, d)| *d == '/') => {
                for (_, d) in chars.by_ref() {
                    if d == '\n' {
                        break;
                    }
                }
            }
            '/' if chars.peek().is_some_and(|(_, d)| *d == '*') => {
                chars.next();
                let mut star = false;
                for (_, d) in chars.by_ref() {
                    if star && d == '/' {
                        break;
                    }
                    star = d == '*';
                }
            }
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' if depth > 0 => depth -= 1,
            ',' | ')' if depth == 0 => {
                if arg == index {
                    let code = body[from..i].trim();
                    return (!code.is_empty()).then(|| code.to_string());
                }
                if c == ')' {
                    return None;
                }
                arg += 1;
                from = i + 1;
            }
            _ => {}
        }
    }
    None
}

/// What a frontend knows about a trigger: it fires when one of its `on`
/// inputs changes (and its `when` filter agrees), and then acts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TriggerInfo {
    /// Its key, with its file: `hall/Button pressed` (see `qualified`).
    pub name: String,
    /// Its name as written in its file.
    #[serde(default)]
    pub short: String,
    pub file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub inputs: Vec<RuleInput>,
    /// The names of the inputs whose changes fire it.
    pub on: Vec<String>,
    /// Whether a `when` function filters the changes.
    pub filtered: bool,
    /// Whether it raises a notification when it fires...
    pub notifies: bool,
    /// ...and its level.
    #[serde(default)]
    pub level: Level,
    /// The variables (IDs) it sets when it fires.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sets: Vec<String>,
    /// The rules whose timers it restarts when it fires.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub restarts: Vec<String>,
    /// The commands it sends when it fires (as shown).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sends: Vec<SendInfo>,
}

/// The state of a trigger, kept by the daemon.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TriggerState {
    pub name: String,
    /// The value of each input (as in [`TriggerInfo::inputs`]), as last seen.
    pub inputs: Vec<Option<Value>>,
    /// How often it fired since the daemon started...
    pub count: u64,
    /// ...and when last (unix ms).
    pub fired: Option<i64>,
    /// Why it can't run now (e.g. a device that isn't there)...
    pub error: Option<String>,
    /// ...and why its last firing failed (its when, notify or set).
    pub failed: Option<String>,
    /// The text of its last notification.
    pub notice: Option<String>,
    /// What it last did with each of its commands (as in
    /// [`TriggerInfo::sends`]), since the daemon started.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sent: Vec<Option<Sent>>,
}

/// An enumeration type: a variable of it holds one of `values`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Enumeration {
    pub name: String,
    pub values: Vec<String>,
}

/// A variable of the automations: declared in a file, set by rules or by
/// the user, read by rules.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VariableInfo {
    /// How rules and the saved values know it: the name of a global
    /// variable, `file::name` for a file's own.
    pub id: String,
    pub name: String,
    /// The file it belongs to; `None` for a global variable.
    pub file: Option<String>,
    /// The file declaring it.
    pub declared_in: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Its value until it is set; also gives its type (number, true/false
    /// or text).
    pub initial: Value,
    /// For a variable of an enumeration type: the type.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enumeration: Option<Enumeration>,
    /// For a number: the range it must be in...
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
    /// ...and how much ←→ change it on the Automations screen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<f64>,
}

/// A number as shown, e.g. "5" or "2.5".
fn number_text(n: f64) -> String {
    Value::Number(n).to_string()
}

impl VariableInfo {
    /// Whether the variable can hold `value`.
    pub fn check(&self, value: &Value) -> Result<(), String> {
        if !same_kind(value, &self.initial) {
            return Err(format!(
                "{} holds {}, not {}",
                self.name,
                kind_name(&self.initial),
                kind_name(value)
            ));
        }
        if let (Some(e), Value::Text(t)) = (&self.enumeration, value)
            && !e.values.contains(t)
        {
            return Err(format!(
                "{} is a {}: one of {}, not \"{t}\"",
                self.name,
                e.name,
                e.values.join(", ")
            ));
        }
        if let Value::Number(n) = value
            && (self.min.is_some_and(|min| *n < min) || self.max.is_some_and(|max| *n > max))
        {
            return Err(format!(
                "{} must be {}, not {}",
                self.name,
                self.range_text(),
                number_text(*n)
            ));
        }
        Ok(())
    }

    /// The range of a number, e.g. "from 0 to 100" or "at least 0".
    fn range_text(&self) -> String {
        match (self.min, self.max) {
            (Some(min), Some(max)) => {
                format!("from {} to {}", number_text(min), number_text(max))
            }
            (Some(min), None) => format!("at least {}", number_text(min)),
            (None, Some(max)) => format!("at most {}", number_text(max)),
            (None, None) => String::new(),
        }
    }

    /// The value ←→ give: `current` a step up or down, kept in the range;
    /// `None` without a step, or when it can't move that way.
    pub fn stepped(&self, current: &Value, up: bool) -> Option<Value> {
        let (Some(step), Value::Number(n)) = (self.step, current) else {
            return None;
        };
        let mut new = if up { n + step } else { n - step };
        if let Some(max) = self.max {
            new = new.min(max);
        }
        if let Some(min) = self.min {
            new = new.max(min);
        }
        (new != *n).then_some(Value::Number(new))
    }

    /// How far a slider of it moves at a time: its `step`, else 1.
    pub fn slider_step(&self) -> f64 {
        self.step.filter(|s| *s > 0.0).unwrap_or(1.0)
    }

    /// The value at `fraction` (0 to 1) of a slider from `min` to `max`,
    /// on a step.
    pub fn slider_value(&self, fraction: f64) -> Option<Value> {
        let (min, max) = (self.min?, self.max?);
        let step = self.slider_step();
        let steps = (fraction.clamp(0.0, 1.0) * (max - min) / step).round();
        let n = (min + steps * step).clamp(min, max);
        // Away from float noise, e.g. 0.30000000000000004.
        Some(Value::Number((n * 1e9).round() / 1e9))
    }

    /// Where `value` is on a slider from `min` to `max` (0 to 1).
    pub fn slider_fraction(&self, value: &Value) -> Option<f64> {
        let (min, max, Value::Number(n)) = (self.min?, self.max?, value) else {
            return None;
        };
        (max > min).then(|| ((n - min) / (max - min)).clamp(0.0, 1.0))
    }

    /// `current` moved by `by` steps of the slider (+ or −), kept from
    /// `min` to `max`; `None` when it doesn't move.
    pub fn slid(&self, current: &Value, by: f64) -> Option<Value> {
        let (min, max, Value::Number(n)) = (self.min?, self.max?, current) else {
            return None;
        };
        let new = (n + by * self.slider_step()).clamp(min, max);
        let new = (new * 1e9).round() / 1e9;
        (new != *n).then_some(Value::Number(new))
    }

    /// Its type as shown, e.g. "a number" or "Mode (home, away)".
    pub fn type_text(&self) -> String {
        match &self.enumeration {
            Some(e) => format!("{} ({})", e.name, e.values.join(", ")),
            None => {
                let mut text = kind_name(&self.initial).to_string();
                if self.min.is_some() || self.max.is_some() {
                    text = format!("{text} {}", self.range_text());
                }
                if let Some(step) = self.step {
                    text.push_str(&format!(", in steps of {}", number_text(step)));
                }
                text
            }
        }
    }
}

/// A file of the automations folder, and what is wrong with it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AutomationFile {
    pub name: String,
    /// Why it (or its newest version) isn't used.
    pub error: Option<String>,
}

/// A card: widgets to see and change things, on the Dashboard.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CardInfo {
    /// What `dashboard(...)` and the messages call it: letters, digits, `_`
    /// and `-`, unique among all files (ignoring case).
    pub id: String,
    /// What the frontends show: its `title`, else its ID.
    pub title: String,
    /// The file it is defined in.
    pub file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// A location of My devices whose devices are listed with the card.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    /// All its widgets, in the order they are written (the order of
    /// [`CardState::widgets`])...
    pub widgets: Vec<Widget>,
    /// ...and how they are laid out: sections of rows of widgets (by
    /// index into `widgets`).
    #[serde(default)]
    pub sections: Vec<Section>,
}

/// Where the cards go on the Dashboard, by index into the cards (which are
/// in reading order: rows left to right, columns top to bottom).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum DashItem {
    Card(usize),
    /// Side by side, sharing the width.
    Row(Vec<DashItem>),
    /// One above the other.
    Column(Vec<DashItem>),
    /// As many side by side as fit, then on: cards named loose in
    /// `dashboard(...)`, and the cards it doesn't name.
    Flow(Vec<usize>),
}

/// An ID like `text`, for messages: lower case, letters and digits, with
/// `_` for the rest (e.g. "Bad i første etg" → "bad_i_forste_etg").
fn suggested_id(text: &str) -> String {
    let mut id = String::new();
    for c in text.trim().chars().flat_map(char::to_lowercase) {
        let plain = match c {
            'æ' | 'ä' => "ae",
            'ø' | 'ö' => "o",
            'å' | 'à' | 'á' | 'â' => "a",
            'é' | 'è' | 'ê' | 'ë' => "e",
            'ü' | 'ú' => "u",
            _ => "",
        };
        if c.is_ascii_alphanumeric() {
            id.push(c);
        } else if !plain.is_empty() {
            id.push_str(plain);
        } else if !id.ends_with('_') {
            id.push('_');
        }
    }
    let id = id.trim_matches('_').to_string();
    if id.is_empty() { "card".into() } else { id }
}

/// `dashboard(...)`, `row(...)` and `column(...)` as written: card IDs.
#[derive(Clone, Debug)]
enum DashDecl {
    Name(String),
    Row(Vec<DashDecl>),
    Column(Vec<DashDecl>),
}

/// The card names, rows and columns of a `dashboard`, `row` or `column`
/// list; `None` when it holds none of them (widgets: a card's row).
fn dash_items(what: &str, list: &Array) -> Result<Option<Vec<DashDecl>>, String> {
    let mut items = Vec::new();
    for d in list {
        if let Ok(name) = d.clone().into_string() {
            items.push(DashDecl::Name(name.trim().to_string()));
        } else if let Some(decl) = d.clone().try_cast::<DashDecl>() {
            items.push(decl);
        } else if items.is_empty() {
            return Ok(None);
        } else {
            return Err(format!(
                "{what}: on the Dashboard, a row holds card names and column(...) or row(...) \
                 of them, not {}",
                d.type_name()
            ));
        }
    }
    Ok(Some(items))
}

/// The Dashboard from `dashboard(...)` (or none): where each card goes,
/// by index into the cards in reading order, and that order (as indices
/// into `cards`). Cards it doesn't name come last, in file order.
fn lay_out(
    decls: Option<&[DashDecl]>,
    cards: &[CardInfo],
) -> Result<(Vec<DashItem>, Vec<usize>), String> {
    let mut reading: Vec<usize> = Vec::new();
    fn place(
        decl: &DashDecl,
        cards: &[CardInfo],
        reading: &mut Vec<usize>,
    ) -> Result<DashItem, String> {
        match decl {
            DashDecl::Name(name) => {
                let i = cards
                    .iter()
                    .position(|c| c.id.eq_ignore_ascii_case(name))
                    .ok_or_else(|| format!("there is no card \"{name}\""))?;
                if reading.contains(&i) {
                    return Err(format!("the card \"{}\" is named twice", cards[i].id));
                }
                reading.push(i);
                Ok(DashItem::Card(reading.len() - 1))
            }
            DashDecl::Row(items) => Ok(DashItem::Row(
                items
                    .iter()
                    .map(|d| place(d, cards, reading))
                    .collect::<Result<_, _>>()?,
            )),
            DashDecl::Column(items) => Ok(DashItem::Column(
                items
                    .iter()
                    .map(|d| place(d, cards, reading))
                    .collect::<Result<_, _>>()?,
            )),
        }
    }
    let mut layout: Vec<DashItem> = Vec::new();
    for decl in decls.unwrap_or_default() {
        let item = place(decl, cards, &mut reading)?;
        // Loose names flow together.
        match (item, layout.last_mut()) {
            (DashItem::Card(i), Some(DashItem::Flow(flow))) => flow.push(i),
            (DashItem::Card(i), _) => layout.push(DashItem::Flow(vec![i])),
            (item, _) => layout.push(item),
        }
    }
    let rest: Vec<usize> = (0..cards.len()).filter(|i| !reading.contains(i)).collect();
    if !rest.is_empty() {
        let start = reading.len();
        reading.extend(&rest);
        let placed = (start..reading.len()).collect::<Vec<_>>();
        match layout.last_mut() {
            Some(DashItem::Flow(flow)) => flow.extend(placed),
            _ => layout.push(DashItem::Flow(placed)),
        }
    }
    Ok((layout, reading))
}

/// A part of a card, under its title if it has one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Section {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub rows: Vec<Row>,
}

/// Widgets (indices into [`CardInfo::widgets`]) side by side (`fixed`,
/// from `row([...])`), or flowing onto as many lines as they need.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Row {
    pub widgets: Vec<usize>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fixed: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Widget {
    pub label: String,
    pub kind: WidgetKind,
    #[serde(default, skip_serializing_if = "WidgetOptions::is_default")]
    pub options: WidgetOptions,
}

/// How big a widget is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WidgetSize {
    Small,
    Normal,
    /// A big value.
    Large,
    /// The whole width of the card.
    Wide,
}

/// A widget's options, from the map after its arguments.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WidgetOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<WidgetSize>,
    /// How many decimals a number shows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decimals: Option<u32>,
    /// The unit shown after a number (instead of the device model's).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    /// What true and false are shown as.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub labels: Option<(String, String)>,
    /// Whether `warn` and `alert` functions colour the value.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub warn: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub alert: bool,
}

impl WidgetOptions {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// A widget's value is worth a look (`warn`) or needs attention (`alert`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Alarm {
    Warn,
    Alert,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum WidgetKind {
    /// Flips a true/false variable (by ID).
    Toggle { variable: String },
    /// Picks the value of a variable (by ID): one of an enumeration's, or
    /// a number in steps.
    Selector { variable: String },
    /// Slides a number variable (by ID) between its `min` and `max`.
    Slider { variable: String },
    /// Pressing it fires the `button(name)` inputs; `button` is its ID
    /// (`file.rhai::name`).
    Button { button: String },
    /// Shows the value of its one input, or (`script`) the text a
    /// function works out from its inputs.
    Display {
        inputs: Vec<RuleInput>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        script: bool,
    },
    /// Shows the image (in `images/`) named by its one input's value, or
    /// (`script`) by the text a function works out from its inputs.
    Image {
        inputs: Vec<RuleInput>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        script: bool,
    },
}

/// What a widget shows, worked out by the daemon.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WidgetState {
    /// Its value: the variable's, or the one input's of a display.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<Value>,
    /// As shown: the value with its unit, or a display's text; an image's
    /// name, or what its `text` function makes of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// An image's file in `images/`, e.g. `weather/fair_day.svg`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// What its `warn` and `alert` functions say about the value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alarm: Option<Alarm>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// The state of a card's widgets, in the order of [`CardInfo::widgets`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CardState {
    /// The card's ID.
    pub id: String,
    pub widgets: Vec<WidgetState>,
}

/// A widget as written in a script, before its names are resolved.
#[derive(Clone)]
struct WidgetDecl {
    label: String,
    kind: WidgetKind,
    options: WidgetOptions,
    scripts: WidgetScripts,
}

/// A widget's functions: a display's text (an image's name), an image's
/// `text`, and its warn and alert.
#[derive(Clone, Default)]
struct WidgetScripts {
    display: Option<FnPtr>,
    text: Option<FnPtr>,
    warn: Option<FnPtr>,
    alert: Option<FnPtr>,
}

/// `section(...)` or `row(...)` in a card's widgets.
#[derive(Clone)]
enum LayoutDecl {
    Section(String, Vec<LayoutItem>),
    Row(Vec<WidgetDecl>),
}

#[derive(Clone)]
enum LayoutItem {
    Widget(Box<WidgetDecl>),
    Row(Vec<WidgetDecl>),
}

impl WidgetDecl {
    fn new(label: &str, kind: WidgetKind) -> Self {
        Self {
            label: label.trim().to_string(),
            kind,
            options: WidgetOptions::default(),
            scripts: WidgetScripts::default(),
        }
    }

    /// With the options of the map after its arguments.
    fn with(mut self, options: Map) -> Result<Self, String> {
        let what = format!("{} \"{}\"", self.kind_name(), self.label);
        let mut allowed: Vec<&str> = vec!["size"];
        match &self.kind {
            WidgetKind::Toggle { .. } => allowed.extend(["labels", "warn", "alert"]),
            WidgetKind::Selector { .. } | WidgetKind::Slider { .. } => {
                allowed.extend(["decimals", "unit", "warn", "alert"])
            }
            WidgetKind::Button { .. } => {}
            WidgetKind::Display { script: true, .. } => allowed.extend(["warn", "alert"]),
            WidgetKind::Display { .. } => {
                allowed.extend(["decimals", "unit", "labels", "warn", "alert"])
            }
            WidgetKind::Image { .. } => allowed.extend(["text", "warn", "alert"]),
        }
        let function = |field: &str, d: &Dynamic| {
            d.clone().try_cast::<FnPtr>().ok_or_else(|| {
                format!(
                    "{what}: {field} should be a function, e.g. |v| v > 25, not {}",
                    d.type_name()
                )
            })
        };
        for (field, value) in options {
            if !allowed.contains(&field.as_str()) {
                return Err(format!(
                    "{what}: unknown option \"{field}\" (use {})",
                    allowed.join(", ")
                ));
            }
            match field.as_str() {
                "size" => {
                    let text = value.clone().into_string().unwrap_or_default();
                    self.options.size = Some(match text.as_str() {
                        "small" => WidgetSize::Small,
                        "normal" => WidgetSize::Normal,
                        "large" => WidgetSize::Large,
                        "wide" => WidgetSize::Wide,
                        _ => {
                            return Err(format!(
                                "{what}: size should be \"small\", \"normal\", \"large\" or \"wide\""
                            ));
                        }
                    })
                }
                "decimals" => {
                    let n = value
                        .as_int()
                        .ok()
                        .filter(|n| (0..=6).contains(n))
                        .ok_or_else(|| {
                            format!("{what}: decimals should be a whole number from 0 to 6")
                        })?;
                    self.options.decimals = Some(n as u32);
                }
                "unit" => {
                    self.options.unit = Some(
                        value
                            .clone()
                            .into_string()
                            .map_err(|_| format!("{what}: unit should be a text, e.g. \"°C\""))?
                            .trim()
                            .to_string(),
                    )
                }
                "labels" => {
                    let list = value.clone().try_cast::<Array>().unwrap_or_default();
                    let texts: Vec<String> = list
                        .iter()
                        .filter_map(|d| d.clone().into_string().ok())
                        .collect();
                    match texts.as_slice() {
                        [on, off] if list.len() == 2 => {
                            self.options.labels =
                                Some((on.trim().to_string(), off.trim().to_string()))
                        }
                        _ => {
                            return Err(format!(
                                "{what}: labels should be two texts, for true and false, e.g. [\"Open\", \"Closed\"]"
                            ));
                        }
                    }
                }
                "text" => {
                    self.scripts.text = Some(function(&field, &value).map_err(|_| {
                        format!(
                            "{what}: text should be a function of the image's name, \
                             e.g. |name| sky(name), not {}",
                            value.type_name()
                        )
                    })?);
                }
                "warn" => {
                    self.scripts.warn = Some(function(&field, &value)?);
                    self.options.warn = true;
                }
                "alert" => {
                    self.scripts.alert = Some(function(&field, &value)?);
                    self.options.alert = true;
                }
                _ => {}
            }
        }
        Ok(self)
    }

    fn kind_name(&self) -> &'static str {
        match self.kind {
            WidgetKind::Toggle { .. } => "toggle",
            WidgetKind::Selector { .. } => "selector",
            WidgetKind::Slider { .. } => "slider",
            WidgetKind::Button { .. } => "button",
            WidgetKind::Display { .. } => "display",
            WidgetKind::Image { .. } => "image",
        }
    }
}

/// The widgets of `section` and `row` lists.
fn layout_items(what: &str, list: Array, rows: bool) -> Result<Vec<LayoutItem>, String> {
    let mut items = Vec::new();
    for d in list {
        if let Some(w) = d.clone().try_cast::<WidgetDecl>() {
            items.push(LayoutItem::Widget(Box::new(w)));
        } else if let Some(layout) = d.clone().try_cast::<LayoutDecl>() {
            match layout {
                LayoutDecl::Row(widgets) if rows => items.push(LayoutItem::Row(widgets)),
                LayoutDecl::Row(_) => return Err(format!("{what}: a row can't hold a row")),
                LayoutDecl::Section(..) => {
                    return Err(format!("{what}: a section can only be in a card's widgets"));
                }
            }
        } else if d.is::<DashDecl>() {
            return Err(format!(
                "{what}: card names and column(...) belong in dashboard(...), not in a card"
            ));
        } else {
            return Err(format!(
                "{what}: a widget should be toggle(...), selector(...), slider(...), button(...), display(...) or image(...), not {}",
                d.type_name()
            ));
        }
    }
    if items.is_empty() {
        return Err(format!("{what}: give it widgets"));
    }
    Ok(items)
}

/// A card as declared in a file: its variables, buttons and rules as
/// written (names).
struct Card {
    info: CardInfo,
    /// The functions of each widget (as `info.widgets`).
    scripts: Vec<WidgetScripts>,
}

/// Whether two values are of the same type (number, true/false, text).
pub fn same_kind(a: &Value, b: &Value) -> bool {
    std::mem::discriminant(a) == std::mem::discriminant(b)
}

/// The type of a value, for messages.
pub fn kind_name(v: &Value) -> &'static str {
    match v {
        Value::Number(_) => "a number",
        Value::Bool(_) => "true or false",
        Value::Text(_) => "a text",
        Value::Null => "nothing",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RuleStatus {
    On,
    Off,
    /// An input has no value yet.
    Waiting,
    /// The script failed, or an input names an unknown device.
    Error,
}

impl RuleStatus {
    pub fn label(self) -> &'static str {
        match self {
            RuleStatus::On => "on",
            RuleStatus::Off => "off",
            RuleStatus::Waiting => "waiting",
            RuleStatus::Error => "error",
        }
    }
}

/// The current state of a rule, worked out by the daemon.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RuleState {
    pub name: String,
    pub status: RuleStatus,
    /// The value of each input (as in [`RuleInfo::inputs`]), if it has one.
    pub inputs: Vec<Option<Value>>,
    /// When the status last changed (unix ms).
    pub changed: i64,
    /// What `when` gave, while all inputs have a value. It differs from the
    /// status while a delay runs.
    #[serde(default)]
    pub condition: Option<bool>,
    /// When the condition last changed (unix ms).
    #[serde(default)]
    pub condition_since: i64,
    /// While a delay runs: when the status changes (unix ms), unless the
    /// condition changes back first. Off turns on, on turns off.
    #[serde(default)]
    pub until: Option<i64>,
    /// What the `reset` function last gave; its timer restarts when this
    /// turns true.
    #[serde(default)]
    pub reset: Option<bool>,
    /// When the notification is raised again (repeat or snooze), while on.
    #[serde(default)]
    pub next_notice: Option<i64>,
    pub error: Option<String>,
    /// The notification text, while on.
    pub notice: Option<String>,
    /// What it last did with each of its commands (as in
    /// [`RuleInfo::sends_on`] and `sends_off`), since the daemon started.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sent_on: Vec<Option<Sent>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sent_off: Vec<Option<Sent>>,
}

/// A length of time for the timer fields, from `seconds`, `minutes` or
/// `hours`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Duration(pub i64);

/// Shortest repeat allowed, so a mistake can't flood the notifications.
pub const MIN_REPEAT_MS: i64 = 10_000;

/// A duration as text, e.g. "45s", "5m", "1h 30m", "2m 05s".
pub fn duration_text(ms: i64) -> String {
    let s = (ms.max(0) + 999) / 1000;
    let (h, m, sec) = (s / 3600, s / 60 % 60, s % 60);
    match (h, m, sec) {
        (0, 0, s) => format!("{s}s"),
        (0, m, 0) => format!("{m}m"),
        (0, m, s) => format!("{m}m {s:02}s"),
        (h, 0, _) => format!("{h}h"),
        (h, m, _) => format!("{h}h {m:02}m"),
    }
}

/// What a rule's `notify` field says.
#[derive(Clone)]
enum Notify {
    None,
    /// `notify: true`: the rule's name.
    Name,
    Text(String),
    Script(FnPtr),
}

/// What a rule sets a variable to: a fixed value, or a function of the
/// variable's value and the inputs.
#[derive(Clone)]
enum Setter {
    Fixed(Value),
    Script(FnPtr),
}

struct Rule {
    /// With variables as written (names); resolved when linking.
    info: RuleInfo,
    when: FnPtr,
    reset: Option<FnPtr>,
    notify: Notify,
    set_on: Vec<(String, Setter)>,
    set_off: Vec<(String, Setter)>,
    send_on: Vec<CommandDecl>,
    send_off: Vec<CommandDecl>,
}

struct Trigger {
    /// With variables as written (names); resolved when linking.
    info: TriggerInfo,
    when: Option<FnPtr>,
    notify: Notify,
    set: Vec<(String, Setter)>,
    send: Vec<CommandDecl>,
}

/// A variable as declared in a file.
struct VarDecl {
    name: String,
    global: bool,
    description: Option<String>,
    initial: Value,
    type_name: Option<String>,
    min: Option<f64>,
    max: Option<f64>,
    step: Option<f64>,
}

/// An enumeration type as declared in a file.
struct EnumDecl {
    enumeration: Enumeration,
    global: bool,
}

/// The `rule`, `variable` and `enumeration` calls of a script.
#[derive(Default)]
struct Calls {
    rules: Vec<(String, Map)>,
    triggers: Vec<(String, Map)>,
    variables: Vec<(String, Map)>,
    enumerations: Vec<(String, Array, Map)>,
    cards: Vec<(String, Map)>,
    /// Each `dashboard(...)` of the file.
    dashboards: Vec<Vec<DashDecl>>,
}

type Found = Arc<Mutex<Calls>>;

/// One automations file, compiled and checked on its own.
pub struct FileRules {
    name: String,
    engine: Engine,
    ast: AST,
    rules: Vec<Rule>,
    triggers: Vec<Trigger>,
    variables: Vec<VarDecl>,
    enumerations: Vec<EnumDecl>,
    cards: Vec<Card>,
    /// Its `dashboard(...)`, if it has one.
    dashboard: Option<Vec<DashDecl>>,
}

impl std::fmt::Debug for FileRules {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileRules")
            .field("name", &self.name)
            .field("rules", &self.rules.len())
            .finish()
    }
}

/// The engine for automations file `file`, whose text is `text`.
fn engine(found: Found, file: &str, text: Arc<str>) -> Engine {
    let mut engine = Engine::new();
    engine.set_max_operations(MAX_OPERATIONS);
    engine.set_max_call_levels(32);
    // Cards nest deeply: card, section, row, widget, options, function.
    engine.set_max_expr_depths(256, 128);
    engine.set_max_string_size(10_000);
    engine.set_max_array_size(10_000);
    engine.set_max_map_size(1_000);
    let (a, b) = (file.to_string(), file.to_string());
    engine.on_print(move |s| eprintln!("{a}: {s}"));
    engine.on_debug(move |s, _, pos| eprintln!("{b} {pos}: {s}"));
    engine.register_type_with_name::<InputSource>("Input");
    let calls = found.clone();
    engine.register_fn(
        "rule",
        move |name: &str, fields: Map| -> Result<(), Box<rhai::EvalAltResult>> {
            calls
                .lock()
                .map_err(|_| "rules are locked")?
                .rules
                .push((name.to_string(), fields));
            Ok(())
        },
    );
    let calls = found.clone();
    engine.register_fn(
        "trigger",
        move |name: &str, fields: Map| -> Result<(), Box<rhai::EvalAltResult>> {
            calls
                .lock()
                .map_err(|_| "rules are locked")?
                .triggers
                .push((name.to_string(), fields));
            Ok(())
        },
    );
    let calls = found.clone();
    engine.register_fn(
        "variable",
        move |name: &str, fields: Map| -> Result<(), Box<rhai::EvalAltResult>> {
            calls
                .lock()
                .map_err(|_| "rules are locked")?
                .variables
                .push((name.to_string(), fields));
            Ok(())
        },
    );
    let calls = found.clone();
    engine.register_fn(
        "enumeration",
        move |name: &str, values: Array| -> Result<(), Box<rhai::EvalAltResult>> {
            calls
                .lock()
                .map_err(|_| "rules are locked")?
                .enumerations
                .push((name.to_string(), values, Map::new()));
            Ok(())
        },
    );
    let calls = found.clone();
    engine.register_fn(
        "enumeration",
        move |name: &str, values: Array, fields: Map| -> Result<(), Box<rhai::EvalAltResult>> {
            calls
                .lock()
                .map_err(|_| "rules are locked")?
                .enumerations
                .push((name.to_string(), values, fields));
            Ok(())
        },
    );
    let calls = found.clone();
    engine.register_fn(
        "dashboard",
        move |list: Array| -> Result<(), Box<rhai::EvalAltResult>> {
            let what = "dashboard(...)";
            let items = match dash_items(what, &list)? {
                Some(items) if !items.is_empty() => items,
                Some(_) => return Err(format!("{what}: give it card names").into()),
                None => {
                    return Err(format!(
                        "{what}: it holds card names, and row(...) and column(...) of them, \
                         not {}",
                        list[0].type_name()
                    )
                    .into());
                }
            };
            calls
                .lock()
                .map_err(|_| "rules are locked")?
                .dashboards
                .push(items);
            Ok(())
        },
    );
    let calls = found;
    engine.register_fn(
        "card",
        move |name: &str, fields: Map| -> Result<(), Box<rhai::EvalAltResult>> {
            calls
                .lock()
                .map_err(|_| "rules are locked")?
                .cards
                .push((name.to_string(), fields));
            Ok(())
        },
    );
    engine.register_fn("variable", |name: &str| {
        InputSource::Variable(name.trim().to_string())
    });
    engine.register_type_with_name::<WidgetDecl>("Widget");
    engine.register_type_with_name::<LayoutDecl>("Layout");
    type Out<T> = Result<T, Box<rhai::EvalAltResult>>;
    let variable_of = |what: &str, label: &str, input: InputSource| match input {
        InputSource::Variable(name) => Ok(name),
        other => Err(format!(
            "{what}(\"{label}\", ...): give it a variable, e.g. variable(\"name\"), not {}",
            other.label()
        )),
    };
    let toggle = move |label: &str, input: InputSource| -> Result<WidgetDecl, String> {
        Ok(WidgetDecl::new(
            label,
            WidgetKind::Toggle {
                variable: variable_of("toggle", label, input)?,
            },
        ))
    };
    let selector = move |label: &str, input: InputSource| -> Result<WidgetDecl, String> {
        Ok(WidgetDecl::new(
            label,
            WidgetKind::Selector {
                variable: variable_of("selector", label, input)?,
            },
        ))
    };
    let slider = move |label: &str, input: InputSource| -> Result<WidgetDecl, String> {
        Ok(WidgetDecl::new(
            label,
            WidgetKind::Slider {
                variable: variable_of("slider", label, input)?,
            },
        ))
    };
    let button = |label: &str, name: &str| {
        WidgetDecl::new(
            label,
            WidgetKind::Button {
                button: name.trim().to_string(),
            },
        )
    };
    let display = |label: &str, input: InputSource| {
        WidgetDecl::new(
            label,
            WidgetKind::Display {
                inputs: vec![RuleInput {
                    name: "value".into(),
                    source: input,
                }],
                script: false,
            },
        )
    };
    let display_fn = |label: &str, inputs: Map, f: FnPtr| -> Result<WidgetDecl, String> {
        let label = label.trim().to_string();
        let mut list = Vec::new();
        for (name, source) in inputs {
            let source = source.clone().try_cast::<InputSource>().ok_or_else(|| {
                format!(
                    "display(\"{label}\", ...): input \"{name}\" should be value(device, key), \
                     rule_state(name), variable(name), clock(), app_state() or button(name), not {}",
                    source.type_name()
                )
            })?;
            list.push(RuleInput {
                name: name.to_string(),
                source,
            });
        }
        if list.is_empty() {
            return Err(format!("display(\"{label}\", ...): give it inputs"));
        }
        let mut w = WidgetDecl::new(
            &label,
            WidgetKind::Display {
                inputs: list,
                script: true,
            },
        );
        w.scripts.display = Some(f);
        Ok(w)
    };
    let image = move |label: &str, input: InputSource| {
        let mut w = display(label, input);
        if let WidgetKind::Display { inputs, .. } = w.kind {
            w.kind = WidgetKind::Image {
                inputs,
                script: false,
            };
        }
        w
    };
    let image_fn = move |label: &str, inputs: Map, f: FnPtr| -> Result<WidgetDecl, String> {
        let mut w =
            display_fn(label, inputs, f).map_err(|e| e.replacen("display(", "image(", 1))?;
        if let WidgetKind::Display { inputs, .. } = w.kind {
            w.kind = WidgetKind::Image {
                inputs,
                script: true,
            };
        }
        Ok(w)
    };
    engine.register_fn(
        "toggle",
        move |l: &str, i: InputSource| -> Out<WidgetDecl> { Ok(toggle(l, i)?) },
    );
    engine.register_fn(
        "toggle",
        move |l: &str, i: InputSource, o: Map| -> Out<WidgetDecl> { Ok(toggle(l, i)?.with(o)?) },
    );
    engine.register_fn(
        "selector",
        move |l: &str, i: InputSource| -> Out<WidgetDecl> { Ok(selector(l, i)?) },
    );
    engine.register_fn(
        "selector",
        move |l: &str, i: InputSource, o: Map| -> Out<WidgetDecl> { Ok(selector(l, i)?.with(o)?) },
    );
    engine.register_fn(
        "slider",
        move |l: &str, i: InputSource| -> Out<WidgetDecl> { Ok(slider(l, i)?) },
    );
    engine.register_fn(
        "slider",
        move |l: &str, i: InputSource, o: Map| -> Out<WidgetDecl> { Ok(slider(l, i)?.with(o)?) },
    );
    engine.register_fn("button", move |l: &str, n: &str| button(l, n));
    engine.register_fn(
        "button",
        move |l: &str, n: &str, o: Map| -> Out<WidgetDecl> { Ok(button(l, n).with(o)?) },
    );
    engine.register_fn("button", |name: &str| {
        InputSource::Button(name.trim().to_string())
    });
    engine.register_fn("display", move |l: &str, i: InputSource| display(l, i));
    engine.register_fn(
        "display",
        move |l: &str, i: InputSource, o: Map| -> Out<WidgetDecl> { Ok(display(l, i).with(o)?) },
    );
    engine.register_fn(
        "display",
        move |l: &str, i: Map, f: FnPtr| -> Out<WidgetDecl> { Ok(display_fn(l, i, f)?) },
    );
    engine.register_fn(
        "display",
        move |l: &str, i: Map, f: FnPtr, o: Map| -> Out<WidgetDecl> {
            Ok(display_fn(l, i, f)?.with(o)?)
        },
    );
    engine.register_fn("image", move |l: &str, i: InputSource| image(l, i));
    engine.register_fn(
        "image",
        move |l: &str, i: InputSource, o: Map| -> Out<WidgetDecl> { Ok(image(l, i).with(o)?) },
    );
    engine.register_fn(
        "image",
        move |l: &str, i: Map, f: FnPtr| -> Out<WidgetDecl> { Ok(image_fn(l, i, f)?) },
    );
    engine.register_fn(
        "image",
        move |l: &str, i: Map, f: FnPtr, o: Map| -> Out<WidgetDecl> {
            Ok(image_fn(l, i, f)?.with(o)?)
        },
    );
    engine.register_type_with_name::<DashDecl>("Dashboard layout");
    // A row of widgets in a card, or of cards on the Dashboard.
    engine.register_fn("row", |list: Array| -> Out<Dynamic> {
        if let Some(cards) = dash_items("row(...)", &list)?
            && !cards.is_empty()
        {
            return Ok(Dynamic::from(DashDecl::Row(cards)));
        }
        let items = layout_items("row(...)", list, false)?;
        Ok(Dynamic::from(LayoutDecl::Row(
            items
                .into_iter()
                .filter_map(|i| match i {
                    LayoutItem::Widget(w) => Some(*w),
                    LayoutItem::Row(_) => None,
                })
                .collect(),
        )))
    });
    engine.register_fn("column", |list: Array| -> Out<DashDecl> {
        match dash_items("column(...)", &list)? {
            Some(cards) if !cards.is_empty() => Ok(DashDecl::Column(cards)),
            Some(_) => Err("column(...): give it card names".into()),
            None => Err(format!(
                "column(...): it holds card names, and row(...) of them, for dashboard(...), \
                 not {}",
                list[0].type_name()
            )
            .into()),
        }
    });
    engine.register_fn(
        "section",
        |title: &str, widgets: Array| -> Out<LayoutDecl> {
            let title = title.trim().to_string();
            let items = layout_items(&format!("section(\"{title}\", ...)"), widgets, true)?;
            Ok(LayoutDecl::Section(title, items))
        },
    );
    engine.register_type_with_name::<ControlInfo>("Control");
    engine.register_type_with_name::<CommandDecl>("Command");
    engine.register_fn(
        "device",
        |device: &str,
         key: &str,
         on: Dynamic,
         off: Dynamic|
         -> Result<ControlInfo, Box<rhai::EvalAltResult>> {
            let key = key.trim().to_string();
            Ok(ControlInfo {
                device: device.trim().to_string(),
                on: vec![(key.clone(), from_dynamic(&on)?)],
                off: vec![(key, from_dynamic(&off)?)],
            })
        },
    );
    engine.register_fn(
        "device",
        |device: &str, key: &str, on: Dynamic| -> Result<ControlInfo, Box<rhai::EvalAltResult>> {
            Ok(ControlInfo {
                device: device.trim().to_string(),
                on: vec![(key.trim().to_string(), from_dynamic(&on)?)],
                off: Vec::new(),
            })
        },
    );
    // Several values together: device("Bathroom/Dimmer", #{ "light/0": "on",
    // brightness: 80, transition: 5000 }, #{ "light/0": "off" }).
    engine.register_fn(
        "device",
        |device: &str, on: Map, off: Map| -> Result<ControlInfo, Box<rhai::EvalAltResult>> {
            Ok(ControlInfo {
                device: device.trim().to_string(),
                on: map_values(&on)?,
                off: map_values(&off)?,
            })
        },
    );
    engine.register_fn(
        "device",
        |device: &str, on: Map| -> Result<ControlInfo, Box<rhai::EvalAltResult>> {
            Ok(ControlInfo {
                device: device.trim().to_string(),
                on: map_values(&on)?,
                off: Vec::new(),
            })
        },
    );
    // A function's text is cut out of the script, for the frontends.
    let command_value = move |text: &str, ctx: &NativeCallContext, d: Dynamic, index| match d
        .clone()
        .try_cast::<FnPtr>()
    {
        Some(f) => CommandValue::Script(f, call_argument(text, ctx.call_position(), index)),
        None => CommandValue::Fixed(d),
    };
    let script = text.clone();
    engine.register_fn(
        "command",
        move |ctx: NativeCallContext, device: &str, key: &str, value: Dynamic| {
            CommandDecl::Device {
                device: device.trim().to_string(),
                key: key.trim().to_string(),
                value: command_value(&script, &ctx, value, 2),
            }
        },
    );
    // Several values together: a map, or a function giving one.
    let script = text.clone();
    engine.register_fn(
        "command",
        move |ctx: NativeCallContext,
              device: &str,
              values: Dynamic|
              -> Result<CommandDecl, Box<rhai::EvalAltResult>> {
            if let Some(map) = values.clone().try_cast::<Map>() {
                map_values(&map)?;
            } else if !values.is_fnptr() {
                return Err(format!(
                    "command(\"{device}\", ...): give a key and a value, or a map of them \
                     (or a function giving one), not {}",
                    values.type_name()
                )
                .into());
            }
            Ok(CommandDecl::DeviceValues {
                device: device.trim().to_string(),
                values: command_value(&script, &ctx, values, 1),
            })
        },
    );
    engine.register_fn(
        "publish",
        move |ctx: NativeCallContext, topic: &str, payload: Dynamic| CommandDecl::Publish {
            topic: topic.trim().to_string(),
            payload: command_value(&text, &ctx, payload, 1),
        },
    );
    engine.register_fn("clock", || InputSource::Clock);
    engine.register_fn("app_state", || InputSource::AppState);
    engine.register_fn("value", |device: &str, key: &str| InputSource::Value {
        device: device.trim().to_string(),
        key: key.trim().to_string(),
    });
    engine.register_type_with_name::<Duration>("Duration");
    for (name, unit) in [
        ("seconds", 1_000.0),
        ("minutes", 60_000.0),
        ("hours", 3_600_000.0),
    ] {
        engine.register_fn(name, move |n: i64| Duration((n as f64 * unit) as i64));
        engine.register_fn(name, move |n: f64| Duration((n * unit) as i64));
    }
    engine.register_fn("rule_state", |name: &str| {
        InputSource::Rule(name.trim().to_string())
    });
    engine
}

/// A device value as a script sees it.
fn to_dynamic(value: &Value) -> Dynamic {
    match value {
        Value::Number(n) => Dynamic::from_float(*n),
        Value::Bool(b) => Dynamic::from_bool(*b),
        Value::Text(s) => Dynamic::from(s.clone()),
        Value::Null => Dynamic::UNIT,
    }
}

/// The clock input's text ("2026-12-15 22:14", local time) as scripts see
/// it: `hour`, `minute`, `minutes` (since midnight), `time` ("22:14"),
/// `date`, `weekday` (1 = Monday ... 7 = Sunday) and `weekend`; with `home`
/// also `sunrise` and `sunset` (minutes since midnight) and `sun_up`.
pub fn clock_map(text: &str, home: Option<(f64, f64)>) -> Dynamic {
    use chrono::{Datelike, Timelike};
    let Ok(t) = chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M") else {
        return Dynamic::from(text.to_string());
    };
    let minutes = i64::from(t.hour() * 60 + t.minute());
    let weekday = i64::from(t.weekday().number_from_monday());
    let mut map = Map::new();
    map.insert("hour".into(), Dynamic::from_int(i64::from(t.hour())));
    map.insert("minute".into(), Dynamic::from_int(i64::from(t.minute())));
    map.insert("minutes".into(), Dynamic::from_int(minutes));
    map.insert("time".into(), Dynamic::from(t.format("%H:%M").to_string()));
    map.insert(
        "date".into(),
        Dynamic::from(t.format("%Y-%m-%d").to_string()),
    );
    map.insert("weekday".into(), Dynamic::from_int(weekday));
    map.insert("weekend".into(), Dynamic::from_bool(weekday >= 6));
    if let Some((latitude, longitude)) = home {
        let (rise, set) = sun_minutes(t.date(), latitude, longitude);
        map.insert("sunrise".into(), Dynamic::from_int(rise));
        map.insert("sunset".into(), Dynamic::from_int(set));
        map.insert(
            "sun_up".into(),
            Dynamic::from_bool(minutes >= rise && minutes < set),
        );
    }
    map.into()
}

/// Sunrise and sunset on `date` in local minutes since midnight. All day
/// (0, 1440) for midnight sun; noon to noon (never up) for polar night.
pub fn sun_minutes(date: chrono::NaiveDate, latitude: f64, longitude: f64) -> (i64, i64) {
    use chrono::{TimeZone, Timelike};
    let local = |ts: i64| {
        chrono::Local
            .timestamp_opt(ts, 0)
            .single()
            .map_or(0, |t| i64::from(t.hour() * 60 + t.minute()))
    };
    match crate::sun::sun(date, latitude, longitude) {
        crate::sun::Sun::RisesAndSets { rise, set } => (local(rise), local(set)),
        crate::sun::Sun::AlwaysUp => (0, 24 * 60),
        crate::sun::Sun::AlwaysDown => (12 * 60, 12 * 60),
    }
}

/// A script value as a variable value.
/// The values of a map given to device(...) or command(...), keys as
/// written.
fn map_values(map: &Map) -> Result<Vec<(String, Value)>, String> {
    if map.is_empty() {
        return Err("give at least one value, e.g. #{ brightness: 80 }".into());
    }
    map.iter()
        .map(|(k, v)| {
            Ok((
                k.trim().to_string(),
                from_dynamic(v).map_err(|e| format!("{k}: {e}"))?,
            ))
        })
        .collect()
}

fn from_dynamic(d: &Dynamic) -> Result<Value, String> {
    if let Ok(b) = d.as_bool() {
        Ok(Value::Bool(b))
    } else if let Ok(f) = d.as_float() {
        Ok(Value::Number(f))
    } else if let Ok(i) = d.as_int() {
        Ok(Value::Number(i as f64))
    } else if d.is_string() {
        Ok(Value::Text(d.clone().into_string().unwrap_or_default()))
    } else {
        Err(format!(
            "{} can't be kept in a variable (use a number, true/false or a text)",
            d.type_name()
        ))
    }
}

/// `global: true` in a declaration's fields.
fn is_global(fields: &Map, what: &str) -> Result<bool, String> {
    match fields.get("global") {
        None => Ok(false),
        Some(g) => g
            .as_bool()
            .map_err(|_| format!("{what}: global should be true or false")),
    }
}

impl FileRules {
    /// Reads and checks an automations file.
    pub fn load(path: &Path) -> Result<Self, String> {
        let name = path
            .file_name()
            .map_or(String::new(), |n| n.to_string_lossy().into_owned());
        let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
        Self::compile(&name, &text)
    }

    /// Runs the automations file `name` and checks what it defines (on its
    /// own; see [`RuleSet::link`] for checks across files).
    pub fn compile(name: &str, text: &str) -> Result<Self, String> {
        let found = Found::default();
        let mut engine = engine(found.clone(), name, Arc::from(text));
        let ast = engine.compile(text).map_err(|e| e.to_string())?;
        let mut scope = Scope::new();
        engine
            .run_ast_with_scope(&mut scope, &ast)
            .map_err(|e| e.to_string())?;
        // The file's constants, for its functions as global::NAME (rule
        // functions see them by name already).
        let mut constants = Module::new();
        for (name, constant, value) in scope.iter() {
            if constant {
                constants.set_var(name, value);
            }
        }
        engine.register_static_module("global", constants.into());
        let found = std::mem::take(&mut *found.lock().map_err(|_| "rules are locked")?);
        let mut enumerations: Vec<EnumDecl> = Vec::new();
        for (type_name, values, fields) in found.enumerations {
            let e = Self::check_enumeration(type_name.trim(), values, fields)?;
            if enumerations
                .iter()
                .any(|d| d.enumeration.name == e.enumeration.name)
            {
                return Err(format!(
                    "There are two enumerations named \"{}\"",
                    e.enumeration.name
                ));
            }
            enumerations.push(e);
        }
        let mut variables: Vec<VarDecl> = Vec::new();
        for (var, fields) in found.variables {
            let v = Self::check_variable(var.trim(), fields)?;
            if variables
                .iter()
                .any(|d| d.name.eq_ignore_ascii_case(&v.name))
            {
                return Err(format!("There are two variables named \"{}\"", v.name));
            }
            variables.push(v);
        }
        let mut rules: Vec<Rule> = Vec::new();
        for (rule, fields) in found.rules {
            let mut rule = Self::check(rule.trim(), fields)?;
            rule.info.file = name.to_string();
            if rules
                .iter()
                .any(|r| r.info.name.eq_ignore_ascii_case(&rule.info.name))
            {
                return Err(format!("There are two rules named \"{}\"", rule.info.name));
            }
            rules.push(rule);
        }
        let mut triggers: Vec<Trigger> = Vec::new();
        for (trigger, fields) in found.triggers {
            let mut trigger = Self::check_trigger(trigger.trim(), fields)?;
            trigger.info.file = name.to_string();
            let taken = rules
                .iter()
                .map(|r| &r.info.name)
                .chain(triggers.iter().map(|t| &t.info.name))
                .any(|n| n.eq_ignore_ascii_case(&trigger.info.name));
            if taken {
                return Err(format!(
                    "There are two rules or triggers named \"{}\"",
                    trigger.info.name
                ));
            }
            triggers.push(trigger);
        }
        let mut cards: Vec<Card> = Vec::new();
        for (card, fields) in found.cards {
            let mut card = Self::check_card(card.trim(), fields)?;
            card.info.file = name.to_string();
            if cards
                .iter()
                .any(|r| r.info.id.eq_ignore_ascii_case(&card.info.id))
            {
                return Err(format!(
                    "There are two cards with the ID \"{}\"",
                    card.info.id
                ));
            }
            cards.push(card);
        }
        if found.dashboards.len() > 1 {
            return Err("dashboard(...) is written twice; write it once".into());
        }
        let dashboard = found.dashboards.into_iter().next();
        Ok(Self {
            name: name.to_string(),
            engine,
            ast,
            rules,
            triggers,
            variables,
            enumerations,
            cards,
            dashboard,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    fn check_card(name: &str, fields: Map) -> Result<Card, String> {
        if name.is_empty() {
            return Err("A card has no ID".into());
        }
        if !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        {
            return Err(format!(
                "Card \"{name}\": an ID uses letters, digits, _ and -; give it a title for \
                 the rest, e.g. card(\"{}\", #{{ title: \"{name}\", ... }})",
                suggested_id(name)
            ));
        }
        let what = format!("Card \"{name}\"");
        let text = |field: &str, d: &Dynamic| -> Result<Option<String>, String> {
            d.clone()
                .into_string()
                .map(|t| Some(t.trim().to_string()).filter(|t| !t.is_empty()))
                .map_err(|_| format!("{what}: {field} should be a text, not {}", d.type_name()))
        };
        let (mut description, mut location, mut title) = (None, None, None);
        let mut widgets: Vec<WidgetDecl> = Vec::new();
        let mut sections: Vec<Section> = Vec::new();
        for (field, value) in fields {
            match field.as_str() {
                "title" => title = text(&field, &value)?,
                "description" => description = text(&field, &value)?,
                "location" => location = text(&field, &value)?,
                "widgets" => {
                    let list = value.clone().try_cast::<Array>().ok_or_else(|| {
                        format!(
                            "{what}: widgets should be a list, e.g. [ toggle(...), display(...) ], not {}",
                            value.type_name()
                        )
                    })?;
                    // Widgets outside a section go in one without a title.
                    let mut loose: Vec<LayoutItem> = Vec::new();
                    let mut parts: Vec<(Option<String>, Vec<LayoutItem>)> = Vec::new();
                    for d in list {
                        match d.clone().try_cast::<LayoutDecl>() {
                            Some(LayoutDecl::Section(title, items)) => {
                                if !loose.is_empty() {
                                    parts.push((None, std::mem::take(&mut loose)));
                                }
                                parts.push((Some(title).filter(|t| !t.is_empty()), items));
                            }
                            Some(LayoutDecl::Row(row)) => loose.push(LayoutItem::Row(row)),
                            None => loose.extend(layout_items(&what, vec![d], true)?),
                        }
                    }
                    if !loose.is_empty() {
                        parts.push((None, loose));
                    }
                    for (title, items) in parts {
                        let mut rows: Vec<Row> = Vec::new();
                        let mut add = |w: WidgetDecl| -> Result<usize, String> {
                            if w.label.is_empty() {
                                return Err(format!("{what}: a widget has no label"));
                            }
                            if let WidgetKind::Button { button } = &w.kind
                                && button.is_empty()
                            {
                                return Err(format!("{what}: button \"{}\" has no name", w.label));
                            }
                            widgets.push(w);
                            Ok(widgets.len() - 1)
                        };
                        for item in items {
                            match item {
                                LayoutItem::Widget(w) => {
                                    let n = add(*w)?;
                                    match rows.last_mut() {
                                        Some(row) if !row.fixed => row.widgets.push(n),
                                        _ => rows.push(Row {
                                            widgets: vec![n],
                                            fixed: false,
                                        }),
                                    }
                                }
                                LayoutItem::Row(list) => {
                                    let mut row = Row {
                                        widgets: Vec::new(),
                                        fixed: true,
                                    };
                                    for w in list {
                                        row.widgets.push(add(w)?);
                                    }
                                    rows.push(row);
                                }
                            }
                        }
                        sections.push(Section { title, rows });
                    }
                }
                _ => {
                    return Err(format!(
                        "{what}: unknown field \"{field}\" (use title, widgets, location or description)"
                    ));
                }
            }
        }
        if widgets.is_empty() && location.is_none() {
            return Err(format!("{what}: give it widgets or a location"));
        }
        Ok(Card {
            info: CardInfo {
                id: name.to_string(),
                title: title.unwrap_or_else(|| name.to_string()),
                file: String::new(),
                description,
                location,
                widgets: widgets
                    .iter()
                    .map(|w| Widget {
                        label: w.label.clone(),
                        kind: w.kind.clone(),
                        options: w.options.clone(),
                    })
                    .collect(),
                sections,
            },
            scripts: widgets.into_iter().map(|w| w.scripts).collect(),
        })
    }

    fn check_enumeration(name: &str, values: Array, fields: Map) -> Result<EnumDecl, String> {
        if name.is_empty() {
            return Err("An enumeration has no name".into());
        }
        let what = format!("Enumeration \"{name}\"");
        let global = is_global(&fields, &what)?;
        if let Some(field) = fields.keys().find(|k| k.as_str() != "global") {
            return Err(format!("{what}: unknown field \"{field}\" (use global)"));
        }
        let mut list: Vec<String> = Vec::new();
        for v in values {
            let text = v.clone().into_string().map_err(|_| {
                format!("{what}: its values should be texts, not {}", v.type_name())
            })?;
            let text = text.trim().to_string();
            if text.is_empty() || list.contains(&text) {
                return Err(format!("{what}: values must be unique and not empty"));
            }
            list.push(text);
        }
        if list.is_empty() {
            return Err(format!("{what}: give it values, e.g. [\"home\", \"away\"]"));
        }
        Ok(EnumDecl {
            enumeration: Enumeration {
                name: name.to_string(),
                values: list,
            },
            global,
        })
    }

    fn check_variable(name: &str, fields: Map) -> Result<VarDecl, String> {
        if name.is_empty() {
            return Err("A variable has no name".into());
        }
        let mut initial = None;
        let mut description = None;
        let mut type_name = None;
        let (mut min, mut max, mut step) = (None, None, None);
        let number = |field: &str, d: &Dynamic| -> Result<f64, String> {
            d.as_float()
                .or_else(|_| d.as_int().map(|i| i as f64))
                .map_err(|_| {
                    format!(
                        "Variable \"{name}\": {field} should be a number, not {}",
                        d.type_name()
                    )
                })
        };
        let global = is_global(&fields, &format!("Variable \"{name}\""))?;
        for (field, value) in fields {
            match field.as_str() {
                "initial" => {
                    initial = Some(
                        from_dynamic(&value)
                            .map_err(|e| format!("Variable \"{name}\": initial: {e}"))?,
                    )
                }
                "description" => {
                    description = value
                        .clone()
                        .into_string()
                        .ok()
                        .map(|t| t.trim().to_string())
                        .filter(|t| !t.is_empty())
                }
                "type" => {
                    type_name = Some(value.clone().into_string().map_err(|_| {
                        format!("Variable \"{name}\": type should be the name of an enumeration")
                    })?)
                }
                "min" => min = Some(number(&field, &value)?),
                "max" => max = Some(number(&field, &value)?),
                "step" => step = Some(number(&field, &value)?),
                "global" => {}
                _ => {
                    return Err(format!(
                        "Variable \"{name}\": unknown field \"{field}\" (use initial, type, \
                         min, max, step, global or description)"
                    ));
                }
            }
        }
        let initial = initial.ok_or_else(|| {
            format!("Variable \"{name}\": give it an initial value, e.g. initial: 0")
        })?;
        if (min.is_some() || max.is_some() || step.is_some())
            && !matches!(initial, Value::Number(_))
        {
            return Err(format!(
                "Variable \"{name}\": min, max and step are for numbers (its initial value \
                 isn't one)"
            ));
        }
        if let (Some(min), Some(max)) = (min, max)
            && min > max
        {
            return Err(format!("Variable \"{name}\": min is above max"));
        }
        if step.is_some_and(|s| s <= 0.0) {
            return Err(format!("Variable \"{name}\": step should be above 0"));
        }
        Ok(VarDecl {
            name: name.to_string(),
            global,
            description,
            initial,
            type_name,
            min,
            max,
            step,
        })
    }

    fn check_trigger(name: &str, fields: Map) -> Result<Trigger, String> {
        if name.is_empty() {
            return Err("A trigger has no name".into());
        }
        let wrong = |field: &str, should: &str, d: &Dynamic| {
            format!(
                "Trigger \"{name}\": {field} should be {should}, not {}",
                d.type_name()
            )
        };
        let texts = |field: &str, d: &Dynamic| -> Result<Vec<String>, String> {
            let list = d
                .clone()
                .try_cast::<Array>()
                .ok_or_else(|| wrong(field, "a list of names, e.g. [\"b\"]", d))?;
            list.iter()
                .map(|v| {
                    v.clone()
                        .into_string()
                        .map(|t| t.trim().to_string())
                        .map_err(|_| wrong(field, "a list of names", d))
                })
                .collect()
        };
        let mut inputs = Vec::new();
        let mut send = Vec::new();
        let mut on = None;
        let mut when = None;
        let mut level = Level::Info;
        let mut notify = Notify::None;
        let mut set = Vec::new();
        let mut restarts = Vec::new();
        let mut description = None;
        for (field, value) in fields {
            match field.as_str() {
                "inputs" => {
                    let map = value
                        .clone()
                        .try_cast::<Map>()
                        .ok_or_else(|| wrong(&field, "a map, e.g. #{ b: value(...) }", &value))?;
                    for (input, source) in map {
                        let source = source.clone().try_cast::<InputSource>().ok_or_else(|| {
                            format!(
                                "Trigger \"{name}\": input \"{input}\" should be \
                                 value(device, key), rule_state(name), variable(name), clock(), app_state() or button(name), not {}",
                                source.type_name()
                            )
                        })?;
                        inputs.push(RuleInput {
                            name: input.to_string(),
                            source,
                        });
                    }
                }
                "on" => on = Some(texts(&field, &value)?),
                "restart" => restarts = texts(&field, &value)?,
                "send" => send = commands(&format!("Trigger \"{name}\""), &field, &value)?,
                "when" => {
                    when = Some(value.clone().try_cast::<FnPtr>().ok_or_else(|| {
                        wrong(
                            &field,
                            "a function, e.g. |i, old| i.b == \"single\"",
                            &value,
                        )
                    })?)
                }
                "notify" => {
                    notify = if let Some(f) = value.clone().try_cast::<FnPtr>() {
                        Notify::Script(f)
                    } else if let Ok(b) = value.as_bool() {
                        if b { Notify::Name } else { Notify::None }
                    } else if let Ok(text) = value.clone().into_string() {
                        Notify::Text(text)
                    } else {
                        return Err(wrong(&field, "true, a text or a function", &value));
                    };
                }
                "set" => {
                    let map = value.clone().try_cast::<Map>().ok_or_else(|| {
                        wrong(&field, "a map, e.g. #{ count: |v, i| v + 1 }", &value)
                    })?;
                    for (var, setter) in map {
                        let setter = match setter.clone().try_cast::<FnPtr>() {
                            Some(f) => Setter::Script(f),
                            None => Setter::Fixed(
                                from_dynamic(&setter)
                                    .map_err(|e| format!("Trigger \"{name}\": set: {var}: {e}"))?,
                            ),
                        };
                        set.push((var.to_string(), setter));
                    }
                }
                "level" => {
                    level = value
                        .clone()
                        .into_string()
                        .ok()
                        .and_then(|t| Level::parse(&t))
                        .ok_or_else(|| {
                            wrong(
                                &field,
                                "\"error\", \"warn\", \"info\", \"debug\" or \"trace\"",
                                &value,
                            )
                        })?;
                }
                "description" => {
                    let text = value
                        .clone()
                        .into_string()
                        .map_err(|_| wrong(&field, "text", &value))?;
                    description = Some(text.trim().to_string()).filter(|t| !t.is_empty());
                }
                _ => {
                    return Err(format!(
                        "Trigger \"{name}\": unknown field \"{field}\" (use inputs, on, when, \
                         set, notify, level, send, restart or description)"
                    ));
                }
            }
        }
        if inputs.is_empty() {
            return Err(format!("Trigger \"{name}\": give it inputs"));
        }
        // By default every input fires it, but not the variables it sets
        // itself (else setting one would fire it again).
        let on = on.unwrap_or_else(|| {
            inputs
                .iter()
                .filter(|i| {
                    !matches!(&i.source, InputSource::Variable(v) if set.iter().any(|(s, _)| s == v))
                        && i.source != InputSource::Clock
                })
                .map(|i| i.name.clone())
                .collect()
        });
        if let Some(missing) = on.iter().find(|n| !inputs.iter().any(|i| i.name == **n)) {
            return Err(format!(
                "Trigger \"{name}\": on names \"{missing}\", which isn't one of its inputs"
            ));
        }
        if on.is_empty() {
            return Err(format!("Trigger \"{name}\": on needs at least one input"));
        }
        if set.is_empty()
            && matches!(notify, Notify::None)
            && restarts.is_empty()
            && send.is_empty()
        {
            return Err(format!(
                "Trigger \"{name}\": give it something to do: set, notify, send or restart"
            ));
        }
        Ok(Trigger {
            info: TriggerInfo {
                name: name.to_string(),
                short: name.to_string(),
                file: String::new(),
                description,
                inputs,
                on,
                filtered: when.is_some(),
                notifies: !matches!(notify, Notify::None),
                level,
                sets: set.iter().map(|(v, _)| v.clone()).collect(),
                restarts,
                sends: send.iter().map(CommandDecl::info).collect(),
            },
            when,
            notify,
            set,
            send,
        })
    }

    fn check(name: &str, fields: Map) -> Result<Rule, String> {
        if name.is_empty() {
            return Err("A rule has no name".into());
        }
        let wrong = |field: &str, should: &str, d: &Dynamic| {
            format!(
                "Rule \"{name}\": {field} should be {should}, not {}",
                d.type_name()
            )
        };
        let mut inputs = Vec::new();
        let mut when = None;
        let mut reset = None;
        let (mut set_on, mut set_off) = (Vec::new(), Vec::new());
        let (mut send_on, mut send_off) = (Vec::new(), Vec::new());
        let mut controls = Vec::new();
        let mut notify = Notify::None;
        let mut level = Level::Info;
        let mut description = None;
        let mut resend = false;
        let (mut delay_on, mut delay_off, mut repeat) = (None, None, None);
        for (field, value) in fields {
            match field.as_str() {
                "inputs" => {
                    let map = value.clone().try_cast::<Map>().ok_or_else(|| {
                        wrong(&field, "a map, e.g. #{ temp: value(...) }", &value)
                    })?;
                    for (input, source) in map {
                        let source = source.clone().try_cast::<InputSource>().ok_or_else(|| {
                            format!(
                                "Rule \"{name}\": input \"{input}\" should be \
                                 value(device, key), rule_state(name), variable(name), clock(), app_state() or button(name), not {}",
                                source.type_name()
                            )
                        })?;
                        if let InputSource::Value { device, key } = &source
                            && (device.is_empty() || key.is_empty())
                        {
                            return Err(format!(
                                "Rule \"{name}\": input \"{input}\" needs a device and a key"
                            ));
                        }
                        inputs.push(RuleInput {
                            name: input.to_string(),
                            source,
                        });
                    }
                }
                "send_when_on" => send_on = commands(&format!("Rule \"{name}\""), &field, &value)?,
                "send_when_off" => {
                    send_off = commands(&format!("Rule \"{name}\""), &field, &value)?
                }
                "control" => {
                    let list = value.clone().try_cast::<Array>().ok_or_else(|| {
                        wrong(
                            &field,
                            "a list, e.g. [ device(\"Hall/Lamp\", \"state\", \"ON\", \"OFF\") ]",
                            &value,
                        )
                    })?;
                    for item in list {
                        controls.push(item.clone().try_cast::<ControlInfo>().ok_or_else(|| {
                            format!(
                                "Rule \"{name}\": control: use device(name, key, on, off), not {}",
                                item.type_name()
                            )
                        })?);
                    }
                }
                "set_when_on" | "set_when_off" => {
                    let map = value.clone().try_cast::<Map>().ok_or_else(|| {
                        wrong(&field, "a map, e.g. #{ count: |v, i| v + 1 }", &value)
                    })?;
                    let mut setters = Vec::new();
                    for (var, setter) in map {
                        let setter = match setter.clone().try_cast::<FnPtr>() {
                            Some(f) => Setter::Script(f),
                            None => Setter::Fixed(
                                from_dynamic(&setter)
                                    .map_err(|e| format!("Rule \"{name}\": {field}: {var}: {e}"))?,
                            ),
                        };
                        setters.push((var.to_string(), setter));
                    }
                    if field == "set_when_on" {
                        set_on = setters;
                    } else {
                        set_off = setters;
                    }
                }
                "reset" => {
                    reset = Some(value.clone().try_cast::<FnPtr>().ok_or_else(|| {
                        wrong(
                            &field,
                            "a function, e.g. |i| i.button == \"single\"",
                            &value,
                        )
                    })?);
                }
                "when" => {
                    when =
                        Some(value.clone().try_cast::<FnPtr>().ok_or_else(|| {
                            wrong(&field, "a function, e.g. |i| i.temp > 5", &value)
                        })?);
                }
                "notify" => {
                    notify = if let Some(f) = value.clone().try_cast::<FnPtr>() {
                        Notify::Script(f)
                    } else if let Ok(b) = value.as_bool() {
                        if b { Notify::Name } else { Notify::None }
                    } else if let Ok(text) = value.clone().into_string() {
                        Notify::Text(text)
                    } else {
                        return Err(wrong(&field, "true, a text or a function", &value));
                    };
                }
                "delay_on" | "delay_off" | "repeat" => {
                    let Duration(ms) = value
                        .clone()
                        .try_cast::<Duration>()
                        .ok_or_else(|| wrong(&field, "a time, e.g. minutes(5)", &value))?;
                    if ms < 0 {
                        return Err(format!("Rule \"{name}\": {field} can't be negative"));
                    }
                    match field.as_str() {
                        "delay_on" => delay_on = Some(ms).filter(|&ms| ms > 0),
                        "delay_off" => delay_off = Some(ms).filter(|&ms| ms > 0),
                        _ => repeat = Some(ms),
                    }
                }
                "level" => {
                    level = value
                        .clone()
                        .into_string()
                        .ok()
                        .and_then(|t| Level::parse(&t))
                        .ok_or_else(|| {
                            wrong(
                                &field,
                                "\"error\", \"warn\", \"info\", \"debug\" or \"trace\"",
                                &value,
                            )
                        })?;
                }
                "description" => {
                    let text = value
                        .clone()
                        .into_string()
                        .map_err(|_| wrong(&field, "text", &value))?;
                    description = Some(text.trim().to_string()).filter(|t| !t.is_empty());
                }
                "resend" => {
                    resend = value
                        .as_bool()
                        .map_err(|_| wrong(&field, "true or false", &value))?;
                }
                _ => {
                    return Err(format!(
                        "Rule \"{name}\": unknown field \"{field}\" (use inputs, when, notify, level, \
                         delay_on, delay_off, repeat, reset, set_when_on, set_when_off, control, \
                         send_when_on, send_when_off, resend or description)"
                    ));
                }
            }
        }
        if inputs.is_empty() {
            return Err(format!("Rule \"{name}\": give it inputs"));
        }
        let when = when.ok_or_else(|| format!("Rule \"{name}\": give it a when function"))?;
        if let Some(ms) = repeat {
            if matches!(notify, Notify::None) {
                return Err(format!("Rule \"{name}\": repeat needs notify"));
            }
            if ms < MIN_REPEAT_MS {
                return Err(format!(
                    "Rule \"{name}\": repeat at most every {}",
                    duration_text(MIN_REPEAT_MS)
                ));
            }
        }
        Ok(Rule {
            info: RuleInfo {
                name: name.to_string(),
                short: name.to_string(),
                file: String::new(),
                description,
                inputs,
                notifies: !matches!(notify, Notify::None),
                level,
                delay_on,
                delay_off,
                repeat,
                resets: reset.is_some(),
                resend,
                sets_on: set_on.iter().map(|(v, _)| v.clone()).collect(),
                sets_off: set_off.iter().map(|(v, _)| v.clone()).collect(),
                controls,
                sends_on: send_on.iter().map(CommandDecl::info).collect(),
                sends_off: send_off.iter().map(CommandDecl::info).collect(),
            },
            when,
            reset,
            set_on,
            set_off,
            send_on,
            send_off,
            notify,
        })
    }
}

/// A declared command, with its value worked out by `call` if it is a
/// function.
fn work_out(
    decl: &CommandDecl,
    call: impl Fn(&FnPtr) -> Result<Dynamic, String>,
) -> Result<Outgoing, String> {
    let value = |v: &CommandValue| match v {
        CommandValue::Fixed(d) => Ok(d.clone()),
        CommandValue::Script(f, _) => call(f),
    };
    match decl {
        CommandDecl::Device {
            device,
            key,
            value: v,
        } => Ok(Outgoing::Device {
            device: device.clone(),
            values: vec![(
                key.clone(),
                from_dynamic(&value(v)?).map_err(|e| format!("{device} {key}: {e}"))?,
            )],
        }),
        CommandDecl::DeviceValues { device, values } => {
            let given = value(values)?;
            let map = given.clone().try_cast::<Map>().ok_or_else(|| {
                format!(
                    "{device}: the function should give a map of values, e.g. #{{ brightness: 80 }}, \
                     not {}",
                    given.type_name()
                )
            })?;
            Ok(Outgoing::Device {
                device: device.clone(),
                values: map_values(&map).map_err(|e| format!("{device}: {e}"))?,
            })
        }
        CommandDecl::Publish { topic, payload } => Ok(Outgoing::Publish {
            topic: topic.clone(),
            payload: command_payload(&value(payload)?),
        }),
    }
}

/// A list of commands (`send`, `send_when_on`, ...), checked.
fn commands(owner: &str, field: &str, value: &Dynamic) -> Result<Vec<CommandDecl>, String> {
    let list = value.clone().try_cast::<Array>().ok_or_else(|| {
        format!(
            "{owner}: {field} should be a list, e.g. [ command(\"Hall/Lamp\", \"state\", \"ON\") ], \
             not {}",
            value.type_name()
        )
    })?;
    list.iter()
        .map(|item| {
            item.clone().try_cast::<CommandDecl>().ok_or_else(|| {
                format!(
                    "{owner}: {field}: use command(device, key, value) or publish(topic, payload), \
                     not {}",
                    item.type_name()
                )
            })
        })
        .collect()
}

/// A command's value, worked out: a device value, or an MQTT payload (a
/// map becomes JSON).
fn command_payload(d: &Dynamic) -> String {
    if let Some(map) = d.clone().try_cast::<Map>() {
        return rhai::format_map_as_json(&map);
    }
    match d.clone().into_string() {
        Ok(text) => text,
        Err(_) => d.to_string(),
    }
}

/// The rules of all automations files, linked and ready to evaluate.
pub struct RuleSet {
    files: Vec<Arc<FileRules>>,
    /// Each rule as (file, rule) indices, in file order.
    rules: Vec<(usize, usize)>,
    /// The rules with their variables resolved to IDs.
    infos: Vec<RuleInfo>,
    /// Each trigger as (file, trigger) indices, in file order...
    triggers: Vec<(usize, usize)>,
    /// ...and with its variables resolved.
    trigger_infos: Vec<TriggerInfo>,
    /// Each card as (file, card) indices, in file order...
    cards: Vec<(usize, usize)>,
    /// ...and with its variables, buttons and rules resolved.
    card_infos: Vec<CardInfo>,
    /// Where the cards go on the Dashboard.
    dashboard: Vec<DashItem>,
    /// Indices into `infos`, each rule after the rules it uses.
    order: Vec<usize>,
    /// Global variables first, then each file's own.
    variables: Vec<VariableInfo>,
    /// Where home is (latitude, longitude), for the sun in `clock()`.
    home: Option<(f64, f64)>,
}

impl std::fmt::Debug for RuleSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(&self.infos).finish()
    }
}

impl RuleInfo {
    /// Its name as shown where `here` (a file) is being looked at: as
    /// written in its own file, else with its file (`yttergang_lys/Light`).
    pub fn label(&self, here: Option<&str>) -> &str {
        label(&self.name, &self.short, &self.file, here)
    }
}

impl TriggerInfo {
    /// As `RuleInfo::label`.
    pub fn label(&self, here: Option<&str>) -> &str {
        label(&self.name, &self.short, &self.file, here)
    }
}

fn label<'a>(name: &'a str, short: &'a str, file: &str, here: Option<&str>) -> &'a str {
    if !short.is_empty() && here == Some(file) {
        short
    } else {
        name
    }
}

/// A rule's or trigger's key: its file (without `.rhai`) and its name,
/// e.g. `yttergang_lys/Light`. Names only need to be unique in a file.
pub fn qualified(file: &str, name: &str) -> String {
    format!("{}/{name}", file.strip_suffix(".rhai").unwrap_or(file))
}

/// The rule that `name` means in file `f` (for `rule_state` and `restart`):
/// its own file's rule of that name, else `file/Name`, else the one rule of
/// that name in another file. Case doesn't matter.
///
/// A mistake is `(file, text)`: in file `f` the text says what's wrong
/// with the reference. When the reference only became ambiguous through a
/// later file (by loading order: files already running come first), that
/// later file is the one blamed, with a text of its own, so what was
/// running keeps running.
fn resolve_rule(files: &[Arc<FileRules>], f: usize, name: &str) -> Result<String, (usize, String)> {
    let name = name.trim();
    let all = || {
        files.iter().enumerate().flat_map(|(n, file)| {
            file.rules
                .iter()
                .map(move |r| (n, qualified(&file.name, &r.info.name), &r.info.name))
        })
    };
    if let Some(r) = files[f]
        .rules
        .iter()
        .find(|r| r.info.name.eq_ignore_ascii_case(name))
    {
        return Ok(qualified(&files[f].name, &r.info.name));
    }
    if let Some((_, key, _)) = all().find(|(_, key, _)| key.eq_ignore_ascii_case(name)) {
        return Ok(key);
    }
    let found: Vec<(usize, String)> = all()
        .filter(|(_, _, short)| short.eq_ignore_ascii_case(name))
        .map(|(n, key, _)| (n, key))
        .collect();
    match found.as_slice() {
        [(_, key)] => Ok(key.clone()),
        [] => {
            let trigger = files.iter().any(|file| {
                file.triggers
                    .iter()
                    .any(|t| t.info.name.eq_ignore_ascii_case(name))
            });
            Err((
                f,
                if trigger {
                    format!("\"{name}\" is a trigger, not a rule (only rules have a state)")
                } else {
                    format!("there is no rule \"{name}\"")
                },
            ))
        }
        several => {
            let keys = several
                .iter()
                .map(|(_, k)| format!("\"{k}\""))
                .collect::<Vec<_>>()
                .join(" or ");
            let last = several.iter().map(|(n, _)| *n).max().unwrap_or(f);
            if last > f {
                Err((
                    last,
                    format!(
                        "Rule \"{name}\" would make the rule_state or restart \"{name}\" in \
                         {} mean several rules ({keys}); rename it, or write which \
                         there",
                        files[f].name
                    ),
                ))
            } else {
                Err((
                    f,
                    format!("\"{name}\" is a rule in several files; write which: {keys}"),
                ))
            }
        }
    }
}

/// The rules in an order where each comes after the rules it uses, or the
/// rules of a loop.
fn sort(infos: &[RuleInfo]) -> Result<Vec<usize>, Vec<usize>> {
    let index = |name: &str| infos.iter().position(|r| r.name.eq_ignore_ascii_case(name));
    let uses: Vec<Vec<usize>> = infos
        .iter()
        .map(|rule| {
            rule.inputs
                .iter()
                .filter_map(|input| match &input.source {
                    InputSource::Rule(other) => index(other),
                    _ => None,
                })
                .collect()
        })
        .collect();
    #[derive(Clone, Copy, PartialEq)]
    enum Mark {
        New,
        Visiting,
        Done,
    }
    fn visit(
        i: usize,
        uses: &[Vec<usize>],
        marks: &mut [Mark],
        order: &mut Vec<usize>,
        path: &mut Vec<usize>,
    ) -> Result<(), Vec<usize>> {
        match marks[i] {
            Mark::Done => return Ok(()),
            Mark::Visiting => {
                let start = path.iter().position(|&p| p == i).unwrap_or(0);
                let mut cycle = path[start..].to_vec();
                cycle.push(i);
                return Err(cycle);
            }
            Mark::New => {}
        }
        marks[i] = Mark::Visiting;
        path.push(i);
        for &u in &uses[i] {
            visit(u, uses, marks, order, path)?;
        }
        path.pop();
        marks[i] = Mark::Done;
        order.push(i);
        Ok(())
    }
    let mut marks = vec![Mark::New; infos.len()];
    let mut order = Vec::new();
    for i in 0..infos.len() {
        visit(i, &uses, &mut marks, &mut order, &mut Vec::new())?;
    }
    Ok(order)
}

/// Why a file can't be linked.
type LinkError = (usize, String);

impl RuleSet {
    /// No rules.
    pub fn none() -> Self {
        Self::link(Vec::new()).0
    }

    /// One file's rules on their own (for tests and simple use): the first
    /// problem is the error.
    pub fn compile(text: &str) -> Result<Self, String> {
        let file = FileRules::compile("test.rhai", text)?;
        let (set, errors) = Self::link(vec![Arc::new(file)]);
        match errors.into_iter().next() {
            Some((_, e)) => Err(e),
            None => Ok(set),
        }
    }

    /// Several files' rules, with the problems of each file that can't be
    /// used (by name).
    pub fn compile_files(files: &[(&str, &str)]) -> (Self, Vec<(String, String)>) {
        let mut compiled = Vec::new();
        let mut errors = Vec::new();
        for (name, text) in files {
            match FileRules::compile(name, text) {
                Ok(f) => compiled.push(Arc::new(f)),
                Err(e) => errors.push((name.to_string(), e)),
            }
        }
        let (set, link_errors) = Self::link(compiled);
        errors.extend(link_errors);
        (set, errors)
    }

    /// Puts files together, leaving out each file that doesn't fit with the
    /// others (a rule or global name used twice, a reference to something
    /// that isn't there, rules using each other in a loop). Returns the
    /// problems by file name. Files are taken in the order given; when two
    /// files clash, the later one is left out. The rules keep that order.
    pub fn link(files: Vec<Arc<FileRules>>) -> (Self, Vec<(String, String)>) {
        let mut files = files;
        let mut errors: Vec<(String, String)> = Vec::new();
        loop {
            match Self::try_link(&files) {
                Ok(set) => return (set, errors),
                Err(failed) => {
                    // Leave out the failing files and try again.
                    let mut failed = failed;
                    failed.sort_by_key(|(i, _)| std::cmp::Reverse(*i));
                    failed.dedup_by_key(|(i, _)| *i);
                    for (i, e) in failed {
                        errors.push((files[i].name.clone(), e));
                        files.remove(i);
                    }
                }
            }
        }
    }

    fn try_link(files: &[Arc<FileRules>]) -> Result<Self, Vec<LinkError>> {
        // Names shared by all files: global variables and types. Rules
        // and triggers are named per file (see `resolve_rule`).
        let mut global_types: HashMap<String, (usize, Enumeration)> = HashMap::new();
        let mut global_vars: HashMap<String, usize> = HashMap::new();
        let mut card_names: HashMap<String, usize> = HashMap::new();
        let mut dashboard_file: Option<usize> = None;
        for (f, file) in files.iter().enumerate() {
            let clash = |what: &str, name: &str, other: usize| {
                Err(vec![(
                    f,
                    format!("{what} \"{name}\" is also defined in {}", files[other].name),
                )])
            };
            for e in file.enumerations.iter().filter(|e| e.global) {
                if let Some((other, _)) = global_types.get(&e.enumeration.name) {
                    return clash("Global enumeration", &e.enumeration.name, *other);
                }
            }
            for v in file.variables.iter().filter(|v| v.global) {
                if let Some(&other) = global_vars.get(&v.name) {
                    return clash("Global variable", &v.name, other);
                }
            }
            for r in &file.cards {
                if let Some(&other) = card_names.get(&r.info.id.to_lowercase()) {
                    return clash("Card", &r.info.id, other);
                }
            }
            for r in &file.cards {
                card_names.insert(r.info.id.to_lowercase(), f);
            }
            if file.dashboard.is_some() {
                if let Some(other) = dashboard_file {
                    return Err(vec![(
                        f,
                        format!(
                            "dashboard(...) is also written in {}; write it once",
                            files[other].name
                        ),
                    )]);
                }
                dashboard_file = Some(f);
            }
            for e in file.enumerations.iter().filter(|e| e.global) {
                global_types.insert(e.enumeration.name.clone(), (f, e.enumeration.clone()));
            }
            for v in file.variables.iter().filter(|v| v.global) {
                global_vars.insert(v.name.clone(), f);
            }
        }
        // Each file's variables, with their types and IDs.
        let mut failed: Vec<LinkError> = Vec::new();
        let mut globals = Vec::new();
        let mut locals = Vec::new();
        for (f, file) in files.iter().enumerate() {
            for v in &file.variables {
                if !v.global && global_vars.contains_key(&v.name) {
                    failed.push((
                        f,
                        format!(
                            "Variable \"{}\" has the name of a global variable (in {})",
                            v.name, files[global_vars[&v.name]].name
                        ),
                    ));
                    continue;
                }
                let enumeration = match &v.type_name {
                    None => None,
                    Some(t) => {
                        let found = file
                            .enumerations
                            .iter()
                            .find(|e| e.enumeration.name == *t)
                            .map(|e| e.enumeration.clone())
                            .or_else(|| global_types.get(t).map(|(_, e)| e.clone()));
                        match found {
                            Some(e) => Some(e),
                            None => {
                                failed.push((
                                    f,
                                    format!(
                                        "Variable \"{}\": there is no enumeration \"{t}\"; \
                                         define it with enumeration(\"{t}\", [...])",
                                        v.name
                                    ),
                                ));
                                continue;
                            }
                        }
                    }
                };
                let info = VariableInfo {
                    id: if v.global {
                        v.name.clone()
                    } else {
                        format!("{}::{}", file.name, v.name)
                    },
                    name: v.name.clone(),
                    file: (!v.global).then(|| file.name.clone()),
                    declared_in: file.name.clone(),
                    description: v.description.clone(),
                    initial: v.initial.clone(),
                    enumeration,
                    min: v.min,
                    max: v.max,
                    step: v.step,
                };
                if let Err(e) = info.check(&info.initial) {
                    failed.push((f, format!("Variable \"{}\": initial: {e}", v.name)));
                    continue;
                }
                if v.global {
                    globals.push(info);
                } else {
                    locals.push(info);
                }
            }
        }
        if !failed.is_empty() {
            return Err(failed);
        }
        let mut variables = globals;
        variables.extend(locals);
        // The buttons of the cards: (file, name).
        let mut buttons: Vec<(usize, String)> = Vec::new();
        for (f, file) in files.iter().enumerate() {
            for w in file.cards.iter().flat_map(|r| &r.info.widgets) {
                if let WidgetKind::Button { button } = &w.kind
                    && !buttons.iter().any(|(bf, b)| *bf == f && b == button)
                {
                    buttons.push((f, button.clone()));
                }
            }
        }
        // The button `name` means in file `f`: its own, else the one of
        // that name in another file.
        let resolve_button = |f: usize, name: &str| -> Result<String, String> {
            let id = |bf: usize| format!("{}::{name}", files[bf].name);
            if buttons.iter().any(|(bf, b)| *bf == f && b == name) {
                return Ok(id(f));
            }
            let others: Vec<usize> = buttons
                .iter()
                .filter(|(_, b)| b == name)
                .map(|(bf, _)| *bf)
                .collect();
            match others.as_slice() {
                [one] => Ok(id(*one)),
                [] => Err(format!(
                    "there is no button \"{name}\"; put button(label, \"{name}\") in a card"
                )),
                _ => Err(format!("several files have a button \"{name}\"")),
            }
        };
        // The rules, with rule and variable references resolved.
        let mut rules = Vec::new();
        let mut infos = Vec::new();
        for (f, file) in files.iter().enumerate() {
            let resolve = |name: &str| -> Option<String> {
                variables
                    .iter()
                    .find(|v| v.name == name && v.file.as_deref() == Some(&file.name))
                    .or_else(|| {
                        variables
                            .iter()
                            .find(|v| v.name == name && v.file.is_none())
                    })
                    .map(|v| v.id.clone())
            };
            for (r, rule) in file.rules.iter().enumerate() {
                let mut info = rule.info.clone();
                info.short = info.name.clone();
                info.name = qualified(&file.name, &info.short);
                let missing = |name: &str| {
                    (
                        f,
                        format!(
                            "Rule \"{}\": there is no variable \"{name}\"; declare it with \
                             variable(\"{name}\", #{{ initial: ... }})",
                            info.name
                        ),
                    )
                };
                for input in &mut info.inputs {
                    match &input.source {
                        InputSource::Variable(name) => match resolve(name) {
                            Some(id) => input.source = InputSource::Variable(id),
                            None => failed.push(missing(name)),
                        },
                        InputSource::Rule(other) => match resolve_rule(files, f, other) {
                            Ok(name) => input.source = InputSource::Rule(name),
                            Err((n, e)) if n == f => failed
                                .push((f, format!("Rule \"{}\": {e} for rule_state", info.short))),
                            Err(other_file) => failed.push(other_file),
                        },
                        InputSource::Button(name) => match resolve_button(f, name) {
                            Ok(id) => input.source = InputSource::Button(id),
                            Err(e) => failed.push((f, format!("Rule \"{}\": {e}", info.short))),
                        },
                        _ => {}
                    }
                }
                for list in [&mut info.sets_on, &mut info.sets_off] {
                    for var in list.iter_mut() {
                        match resolve(var) {
                            Some(id) => *var = id,
                            None => failed.push(missing(var)),
                        }
                    }
                }
                rules.push((f, r));
                infos.push(info);
            }
        }
        let mut triggers = Vec::new();
        let mut trigger_infos = Vec::new();
        for (f, file) in files.iter().enumerate() {
            let resolve = |name: &str| -> Option<String> {
                variables
                    .iter()
                    .find(|v| v.name == name && v.file.as_deref() == Some(&file.name))
                    .or_else(|| {
                        variables
                            .iter()
                            .find(|v| v.name == name && v.file.is_none())
                    })
                    .map(|v| v.id.clone())
            };
            for (t, trigger) in file.triggers.iter().enumerate() {
                let mut info = trigger.info.clone();
                info.short = info.name.clone();
                info.name = qualified(&file.name, &info.short);
                let name = info.short.clone();
                let mut later = Vec::new();
                let mut problem =
                    |text: String| failed.push((f, format!("Trigger \"{name}\": {text}")));
                for input in &mut info.inputs {
                    match &input.source {
                        InputSource::Variable(var) => match resolve(var) {
                            Some(id) => input.source = InputSource::Variable(id),
                            None => problem(format!("there is no variable \"{var}\"")),
                        },
                        InputSource::Rule(other) => match resolve_rule(files, f, other) {
                            Ok(name) => input.source = InputSource::Rule(name),
                            Err((n, e)) if n == f => problem(format!("{e} for rule_state")),
                            Err(other_file) => later.push(other_file),
                        },
                        InputSource::Button(name) => match resolve_button(f, name) {
                            Ok(id) => input.source = InputSource::Button(id),
                            Err(e) => problem(e),
                        },
                        _ => {}
                    }
                }
                for var in &mut info.sets {
                    match resolve(var) {
                        Some(id) => *var = id,
                        None => problem(format!("there is no variable \"{var}\"")),
                    }
                }
                for other in &mut info.restarts {
                    match resolve_rule(files, f, other) {
                        Ok(name) => *other = name,
                        Err((n, e)) if n == f => problem(format!("{e} to restart")),
                        Err(other_file) => later.push(other_file),
                    }
                }
                failed.extend(later);
                triggers.push((f, t));
                trigger_infos.push(info);
            }
        }
        let mut cards = Vec::new();
        let mut card_infos = Vec::new();
        for (f, file) in files.iter().enumerate() {
            let resolve = |name: &str| {
                variables
                    .iter()
                    .find(|v| v.name == name && v.file.as_deref() == Some(&file.name))
                    .or_else(|| {
                        variables
                            .iter()
                            .find(|v| v.name == name && v.file.is_none())
                    })
            };
            for (r, card) in file.cards.iter().enumerate() {
                let mut info = card.info.clone();
                let card_name = info.id.clone();
                let mut later = Vec::new();
                for w in &mut info.widgets {
                    let label = w.label.clone();
                    let mut problem = |text: String| {
                        failed.push((f, format!("Card \"{card_name}\": {label}: {text}")))
                    };
                    let missing = |name: &str| {
                        format!(
                            "there is no variable \"{name}\"; declare it with \
                             variable(\"{name}\", #{{ initial: ... }})"
                        )
                    };
                    match &mut w.kind {
                        WidgetKind::Toggle { variable } => match resolve(variable) {
                            Some(v) if matches!(v.initial, Value::Bool(_)) => {
                                *variable = v.id.clone()
                            }
                            Some(v) => problem(format!(
                                "a toggle needs a variable of true or false; {} holds {}",
                                v.name,
                                kind_name(&v.initial)
                            )),
                            None => problem(missing(variable)),
                        },
                        WidgetKind::Slider { variable } => match resolve(variable) {
                            Some(v)
                                if matches!(v.initial, Value::Number(_))
                                    && v.min.is_some()
                                    && v.max.is_some() =>
                            {
                                *variable = v.id.clone()
                            }
                            Some(v) => problem(format!(
                                "a slider needs a variable of a number with min and max; {} holds {}",
                                v.name,
                                v.type_text()
                            )),
                            None => problem(missing(variable)),
                        },
                        WidgetKind::Selector { variable } => match resolve(variable) {
                            Some(v)
                                if v.enumeration.is_some()
                                    && (w.options.decimals.is_some()
                                        || w.options.unit.is_some()) =>
                            {
                                problem("decimals and unit are for a selector of a number".into())
                            }
                            Some(v)
                                if v.enumeration.is_some()
                                    || (matches!(v.initial, Value::Number(_))
                                        && v.step.is_some()) =>
                            {
                                *variable = v.id.clone()
                            }
                            Some(v) => problem(format!(
                                "a selector needs a variable of an enumeration, or a number \
                                 with a step; {} holds {}",
                                v.name,
                                v.type_text()
                            )),
                            None => problem(missing(variable)),
                        },
                        WidgetKind::Button { button } => {
                            *button = format!("{}::{button}", file.name);
                        }
                        WidgetKind::Display { inputs, .. } | WidgetKind::Image { inputs, .. } => {
                            for input in inputs {
                                match &input.source {
                                    InputSource::Variable(name) => match resolve(name) {
                                        Some(v) => {
                                            input.source = InputSource::Variable(v.id.clone())
                                        }
                                        None => problem(missing(name)),
                                    },
                                    InputSource::Rule(other) => {
                                        match resolve_rule(files, f, other) {
                                            Ok(name) => input.source = InputSource::Rule(name),
                                            Err((n, e)) if n == f => {
                                                problem(format!("{e} for rule_state"))
                                            }
                                            Err(other_file) => later.push(other_file),
                                        }
                                    }
                                    InputSource::Button(name) => match resolve_button(f, name) {
                                        Ok(id) => input.source = InputSource::Button(id),
                                        Err(e) => problem(e),
                                    },
                                    InputSource::Value { device, key }
                                        if device.is_empty() || key.is_empty() =>
                                    {
                                        problem("a value needs a device and a key".into())
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                }
                failed.extend(later);
                cards.push((f, r));
                card_infos.push(info);
            }
        }
        if !failed.is_empty() {
            return Err(failed);
        }
        let decls = dashboard_file.and_then(|f| files[f].dashboard.as_deref());
        let (dashboard, reading) = lay_out(decls, &card_infos)
            .map_err(|e| vec![(dashboard_file.unwrap_or(0), format!("dashboard(...): {e}"))])?;
        // The cards in reading order, so the TUI's list follows it.
        let cards: Vec<(usize, usize)> = reading.iter().map(|&i| cards[i]).collect();
        let card_infos: Vec<CardInfo> = reading.iter().map(|&i| card_infos[i].clone()).collect();
        let order = sort(&infos).map_err(|cycle| {
            let names: Vec<&str> = cycle.iter().map(|&i| infos[i].name.as_str()).collect();
            let message = format!("The rules use each other in a loop: {}", names.join(" → "));
            cycle
                .iter()
                .map(|&i| (rules[i].0, message.clone()))
                .collect::<Vec<_>>()
        })?;
        Ok(Self {
            files: files.to_vec(),
            rules,
            infos,
            triggers,
            trigger_infos,
            cards,
            card_infos,
            dashboard,
            order,
            variables,
            home: None,
        })
    }

    /// Where home is (latitude, longitude), for the sun in `clock()`.
    pub fn set_home(&mut self, home: Option<(f64, f64)>) {
        self.home = home;
    }

    /// An input's value as scripts see it.
    fn script_value(&self, source: &InputSource, value: &Value) -> Dynamic {
        match (source, value) {
            (InputSource::Clock, Value::Text(t)) => clock_map(t, self.home),
            _ => to_dynamic(value),
        }
    }

    /// The commands rule `rule` sends on turning on (`on`) or off: its
    /// controlled devices first, then `send_when_on`/`send_when_off` (with
    /// their place in [`RuleInfo::sends_on`] or `sends_off`).
    pub fn rule_commands(
        &self,
        rule: usize,
        on: bool,
        values: &[Value],
    ) -> Vec<(Option<usize>, Result<Outgoing, String>)> {
        let (file, r) = self.rule(rule);
        let mut out: Vec<(Option<usize>, Result<Outgoing, String>)> = r
            .info
            .controls
            .iter()
            .filter_map(|c| {
                let values = if on { c.on.clone() } else { c.off.clone() };
                (!values.is_empty()).then(|| {
                    (
                        None,
                        Ok(Outgoing::Device {
                            device: c.device.clone(),
                            values,
                        }),
                    )
                })
            })
            .collect();
        let decls = if on { &r.send_on } else { &r.send_off };
        let inputs = self.input_map(rule, values);
        for (n, decl) in decls.iter().enumerate() {
            out.push((
                Some(n),
                work_out(decl, |f| {
                    f.call::<Dynamic>(&file.engine, &file.ast, (inputs.clone(),))
                        .map_err(|e| e.to_string())
                }),
            ));
        }
        out
    }

    /// The commands trigger `trigger` sends when it fires (with their
    /// place in [`TriggerInfo::sends`]).
    pub fn trigger_commands(
        &self,
        trigger: usize,
        values: &[Option<Value>],
        old: &[Option<Value>],
    ) -> Vec<(Option<usize>, Result<Outgoing, String>)> {
        let decls = &self.trigger(trigger).1.send;
        decls
            .iter()
            .enumerate()
            .map(|(n, decl)| {
                let out = work_out(decl, |f| {
                    self.call_trigger_fn(
                        trigger,
                        f,
                        vec![self.trigger_map(trigger, values).into()],
                        self.trigger_map(trigger, old),
                    )
                });
                (Some(n), out)
            })
            .collect()
    }

    /// The cards (all files, in file order), for the frontends.
    pub fn cards(&self) -> &[CardInfo] {
        &self.card_infos
    }

    /// Where the cards go on the Dashboard (by index into [`Self::cards`]).
    pub fn dashboard(&self) -> &[DashItem] {
        &self.dashboard
    }

    /// The text display `widget` of card `card` works out from its input
    /// values (one per input).
    pub fn display_text(
        &self,
        card: usize,
        widget: usize,
        values: &[Value],
    ) -> Result<String, String> {
        let (f, r) = self.cards[card];
        let file = &self.files[f];
        let Some(script) = &file.cards[r].scripts[widget].display else {
            return Err("it has no function".into());
        };
        let (WidgetKind::Display { inputs, .. } | WidgetKind::Image { inputs, .. }) =
            &self.card_infos[card].widgets[widget].kind
        else {
            return Err("it isn't a display".into());
        };
        let map: Map = inputs
            .iter()
            .zip(values)
            .map(|(input, value)| {
                (
                    input.name.as_str().into(),
                    self.script_value(&input.source, value),
                )
            })
            .collect();
        script
            .call::<Dynamic>(&file.engine, &file.ast, (map,))
            .map(|d| d.to_string())
            .map_err(|e| e.to_string())
    }

    /// What an image's `text` function makes of its name; `None` without
    /// one.
    pub fn image_text(
        &self,
        card: usize,
        widget: usize,
        name: &str,
    ) -> Option<Result<String, String>> {
        let (f, r) = self.cards[card];
        let file = &self.files[f];
        let script = file.cards[r].scripts[widget].text.as_ref()?;
        Some(
            script
                .call::<Dynamic>(&file.engine, &file.ast, (Dynamic::from(name.to_string()),))
                .map(|d| d.to_string())
                .map_err(|e| format!("text: {e}")),
        )
    }

    /// What the `alert` and `warn` functions of a widget say about its
    /// value (`alert` first).
    pub fn widget_alarm(
        &self,
        card: usize,
        widget: usize,
        value: &Value,
    ) -> Result<Option<Alarm>, String> {
        let (f, r) = self.cards[card];
        let file = &self.files[f];
        let scripts = &file.cards[r].scripts[widget];
        for (name, script, alarm) in [
            ("alert", &scripts.alert, Alarm::Alert),
            ("warn", &scripts.warn, Alarm::Warn),
        ] {
            let Some(script) = script else { continue };
            let d = script
                .call::<Dynamic>(&file.engine, &file.ast, (to_dynamic(value),))
                .map_err(|e| format!("{name}: {e}"))?;
            if d.as_bool()
                .map_err(|_| format!("{name} gave {} instead of true or false", d.type_name()))?
            {
                return Ok(Some(alarm));
            }
        }
        Ok(None)
    }

    /// No rules, triggers or cards.
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty() && self.triggers.is_empty() && self.cards.is_empty()
    }

    /// The triggers (all files, in file order), for the frontends.
    pub fn trigger_infos(&self) -> Vec<TriggerInfo> {
        self.trigger_infos.clone()
    }

    fn trigger(&self, i: usize) -> (&FileRules, &Trigger) {
        let (f, t) = self.triggers[i];
        let file = &self.files[f];
        (file, &file.triggers[t])
    }

    /// Input values as the trigger's scripts see them (missing ones as ()).
    fn trigger_map(&self, trigger: usize, values: &[Option<Value>]) -> Map {
        self.trigger_infos[trigger]
            .inputs
            .iter()
            .zip(values)
            .map(|(input, value)| {
                let v = value
                    .as_ref()
                    .map_or(Dynamic::UNIT, |v| self.script_value(&input.source, v));
                (input.name.as_str().into(), v)
            })
            .collect()
    }

    /// Calls `f` with `args` and the old values; a function that doesn't
    /// take the old values (e.g. `|i| ...`) is called without them.
    fn call_trigger_fn(
        &self,
        trigger: usize,
        f: &FnPtr,
        args: Vec<Dynamic>,
        old: Map,
    ) -> Result<Dynamic, String> {
        let file = self.trigger(trigger).0;
        let mut with_old = args.clone();
        with_old.push(old.into());
        match f.call::<Dynamic>(&file.engine, &file.ast, with_old) {
            Err(e) if matches!(*e, rhai::EvalAltResult::ErrorFunctionNotFound(..)) => f
                .call::<Dynamic>(&file.engine, &file.ast, args)
                .map_err(|e| e.to_string()),
            other => other.map_err(|e| e.to_string()),
        }
    }

    /// Whether trigger `trigger` fires for these values (its `when`
    /// filter; true without one).
    pub fn trigger_fires(
        &self,
        trigger: usize,
        values: &[Option<Value>],
        old: &[Option<Value>],
    ) -> Result<bool, String> {
        let Some(when) = &self.trigger(trigger).1.when else {
            return Ok(true);
        };
        let args = vec![self.trigger_map(trigger, values).into()];
        let d = self.call_trigger_fn(trigger, when, args, self.trigger_map(trigger, old))?;
        d.as_bool()
            .map_err(|_| format!("when gave {} instead of true or false", d.type_name()))
    }

    /// The notification text of a trigger firing; `None` if it doesn't notify.
    pub fn trigger_message(
        &self,
        trigger: usize,
        values: &[Option<Value>],
        old: &[Option<Value>],
    ) -> Option<Result<String, String>> {
        let t = self.trigger(trigger).1;
        Some(match &t.notify {
            Notify::None => return None,
            Notify::Name => Ok(t.info.name.clone()),
            Notify::Text(text) => Ok(text.clone()),
            Notify::Script(f) => self
                .call_trigger_fn(
                    trigger,
                    f,
                    vec![self.trigger_map(trigger, values).into()],
                    self.trigger_map(trigger, old),
                )
                .map(|d| d.to_string()),
        })
    }

    /// The new value of variable number `n` that a trigger sets.
    pub fn trigger_set_value(
        &self,
        trigger: usize,
        n: usize,
        current: &Value,
        values: &[Option<Value>],
        old: &[Option<Value>],
    ) -> Result<Value, String> {
        let (var, setter) = &self.trigger(trigger).1.set[n];
        let new = match setter {
            Setter::Fixed(v) => v.clone(),
            Setter::Script(f) => self
                .call_trigger_fn(
                    trigger,
                    f,
                    vec![
                        to_dynamic(current),
                        self.trigger_map(trigger, values).into(),
                    ],
                    self.trigger_map(trigger, old),
                )
                .and_then(|d| from_dynamic(&d))
                .map_err(|e| format!("setting {var}: {e}"))?,
        };
        let id = &self.trigger_infos[trigger].sets[n];
        if let Some(v) = self.variables.iter().find(|v| v.id == *id) {
            v.check(&new).map_err(|e| format!("setting {e}"))?;
        }
        Ok(new)
    }

    /// The names of the files in use.
    pub fn file_names(&self) -> Vec<String> {
        self.files.iter().map(|f| f.name.clone()).collect()
    }

    /// The declared variables: the global ones, then each file's own.
    pub fn variables(&self) -> &[VariableInfo] {
        &self.variables
    }

    fn rule(&self, i: usize) -> (&FileRules, &Rule) {
        let (f, r) = self.rules[i];
        let file = &self.files[f];
        (file, &file.rules[r])
    }

    /// The new value of variable number `n` of the variables rule `rule`
    /// sets when it turns on (`on`) or off, from the variable's `current`
    /// value and the rule's input values.
    pub fn set_value(
        &self,
        rule: usize,
        on: bool,
        n: usize,
        current: &Value,
        values: &[Value],
    ) -> Result<Value, String> {
        let (file, r) = self.rule(rule);
        let (var, setter) = &(if on { &r.set_on } else { &r.set_off })[n];
        let new = match setter {
            Setter::Fixed(v) => v.clone(),
            Setter::Script(f) => f
                .call::<Dynamic>(
                    &file.engine,
                    &file.ast,
                    (to_dynamic(current), self.input_map(rule, values)),
                )
                .map_err(|e| e.to_string())
                .and_then(|d| from_dynamic(&d))
                .map_err(|e| format!("setting {var}: {e}"))?,
        };
        let info = &self.infos[rule];
        let id = &(if on { &info.sets_on } else { &info.sets_off })[n];
        if let Some(v) = self.variables.iter().find(|v| v.id == *id) {
            v.check(&new).map_err(|e| format!("setting {e}"))?;
        }
        Ok(new)
    }

    /// The rules (all files, in file order), for the frontends.
    pub fn infos(&self) -> Vec<RuleInfo> {
        self.infos.clone()
    }

    /// Indices of the rules (into [`Self::infos`]) in evaluation order.
    pub fn order(&self) -> &[usize] {
        &self.order
    }

    fn input_map(&self, rule: usize, values: &[Value]) -> Map {
        self.infos[rule]
            .inputs
            .iter()
            .zip(values)
            .map(|(input, value)| {
                (
                    input.name.as_str().into(),
                    self.script_value(&input.source, value),
                )
            })
            .collect()
    }

    fn call(&self, rule: usize, f: &FnPtr, values: &[Value]) -> Result<Dynamic, String> {
        let (file, _) = self.rule(rule);
        f.call::<Dynamic>(&file.engine, &file.ast, (self.input_map(rule, values),))
            .map_err(|e| e.to_string())
    }

    /// Whether rule `rule` is on for these input values (one per input).
    pub fn evaluate(&self, rule: usize, values: &[Value]) -> Result<bool, String> {
        let result = self.call(rule, &self.rule(rule).1.when, values)?;
        result
            .as_bool()
            .map_err(|_| format!("when gave {} instead of true or false", result.type_name()))
    }

    /// What rule `rule`'s `reset` function gives for these values; `None`
    /// if it has none.
    pub fn reset(&self, rule: usize, values: &[Value]) -> Option<Result<bool, String>> {
        let f = self.rule(rule).1.reset.as_ref()?;
        Some(
            self.call(rule, f, values)
                .and_then(|d| {
                    d.as_bool().map_err(|_| {
                        format!("reset gave {} instead of true or false", d.type_name())
                    })
                })
                .map_err(|e| format!("reset: {e}")),
        )
    }

    /// The notification text of rule `rule` for these input values; `None`
    /// if it doesn't notify.
    pub fn message(&self, rule: usize, values: &[Value]) -> Option<Result<String, String>> {
        let r = self.rule(rule).1;
        Some(match &r.notify {
            Notify::None => return None,
            Notify::Name => Ok(r.info.name.clone()),
            Notify::Text(t) => Ok(t.clone()),
            Notify::Script(f) => self.call(rule, f, values).map(|d| d.to_string()),
        })
    }
}

/// Rule indices by name (ignoring case).
pub fn index_by_name(rules: &[RuleInfo]) -> HashMap<String, usize> {
    rules
        .iter()
        .enumerate()
        .map(|(i, r)| (r.name.to_lowercase(), i))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_call_argument_is_cut_out_of_the_script() {
        let text = "let x = 1;\n  command(\"A, b\", \"k\", |i| f(i.a, [1, 2]) // a, comment\n  ) ;";
        let at = rhai::Position::new(2, 3);
        assert_eq!(call_argument(text, at, 0).as_deref(), Some("\"A, b\""));
        assert_eq!(
            call_argument(text, at, 2).as_deref(),
            Some("|i| f(i.a, [1, 2]) // a, comment")
        );
        assert_eq!(call_argument(text, at, 3), None);
        assert_eq!(
            call_argument("ø command(1, `x)`)", rhai::Position::new(1, 3), 1).as_deref(),
            Some("`x)`")
        );
    }

    const RULES: &str = r#"
        rule("Freezer warm", #{
            inputs: #{ temp: value("Kitchen/Freezer", "temperature") },
            when: |i| i.temp > -12,
            notify: |i| `Freezer is at ${i.temp} °C`,
        });
        rule("Away", #{
            description: "Nobody moving and the door shut",
            inputs: #{ hall: value("Hall motion", "occupancy"), warm: rule_state("Freezer warm") },
            when: |i| !i.hall && i.warm,
            notify: true,
        });
    "#;

    #[test]
    fn rules_are_read_with_their_inputs() {
        let set = RuleSet::compile(RULES).unwrap();
        let infos = set.infos();
        assert_eq!(infos.len(), 2);
        assert_eq!(infos[0].name, "test/Freezer warm");
        assert_eq!(infos[0].short, "Freezer warm");
        assert_eq!(
            infos[0].inputs[0].source,
            InputSource::Value {
                device: "Kitchen/Freezer".into(),
                key: "temperature".into()
            }
        );
        assert!(infos[0].notifies);
        assert_eq!(
            infos[1].description.as_deref(),
            Some("Nobody moving and the door shut")
        );
        assert_eq!(
            infos[1].inputs[1].source,
            InputSource::Rule("test/Freezer warm".into())
        );
        // Freezer warm is used by Away, so it is evaluated first.
        assert_eq!(set.order(), &[0, 1]);
    }

    #[test]
    fn rules_are_evaluated() {
        let set = RuleSet::compile(RULES).unwrap();
        // Integers in the script compare with the (float) values.
        assert_eq!(set.evaluate(0, &[Value::Number(-8.5)]), Ok(true));
        assert_eq!(set.evaluate(0, &[Value::Number(-18.0)]), Ok(false));
        assert_eq!(
            set.message(0, &[Value::Number(-8.5)]),
            Some(Ok("Freezer is at -8.5 °C".into()))
        );
        // Inputs are given in name order: hall, warm.
        assert_eq!(
            set.evaluate(1, &[Value::Bool(false), Value::Bool(true)]),
            Ok(true)
        );
        assert_eq!(set.message(1, &[]), Some(Ok("Away".into())));
        // Rhai compares values of different types as unequal: false.
        assert_eq!(set.evaluate(0, &[Value::Text("x".into())]), Ok(false));
    }

    #[test]
    fn when_must_give_true_or_false() {
        let set = RuleSet::compile(
            r#"rule("R", #{ inputs: #{ a: value("D", "k") }, when: |i| i.a + 1 });"#,
        )
        .unwrap();
        let err = set.evaluate(0, &[Value::Number(1.0)]).unwrap_err();
        assert!(err.contains("true or false"), "{err}");
    }

    #[test]
    fn mistakes_are_reported() {
        let err = |text: &str| RuleSet::compile(text).unwrap_err();
        assert!(err(r#"rule("R", #{ when: |i| true });"#).contains("give it inputs"));
        assert!(err(r#"rule("R", #{ inputs: #{ a: value("D", "k") } });"#).contains("when"));
        assert!(
            err(r#"rule("R", #{ inputs: #{ a: 5 }, when: |i| true });"#)
                .contains("value(device, key)")
        );
        assert!(
            err(r#"rule("R", #{ inputs: #{ a: value("D", "k") }, when: |i| true, colour: 1 });"#)
                .contains("unknown field")
        );
        assert!(
            err(r#"rule("R", #{ inputs: #{ a: rule_state("X") }, when: |i| true });"#)
                .contains("no rule \"X\"")
        );
        let two = r#"
            rule("R", #{ inputs: #{ a: value("D", "k") }, when: |i| true });
            rule("r", #{ inputs: #{ a: value("D", "k") }, when: |i| true });
        "#;
        assert!(err(two).contains("two rules"));
        let looped = r#"
            rule("A", #{ inputs: #{ b: rule_state("B") }, when: |i| i.b });
            rule("B", #{ inputs: #{ a: rule_state("A") }, when: |i| i.a });
        "#;
        assert!(
            err(looped).contains("loop: test/A → test/B → test/A"),
            "{}",
            err(looped)
        );
    }

    #[test]
    fn the_starter_file_compiles() {
        RuleSet::compile(STARTER_AUTOMATIONS).unwrap();
    }

    #[test]
    fn scripts_cant_loop_forever() {
        let set = RuleSet::compile(
            r#"rule("R", #{ inputs: #{ a: value("D", "k") }, when: |i| { loop {} } });"#,
        )
        .unwrap();
        assert!(set.evaluate(0, &[Value::Number(1.0)]).is_err());
    }

    #[test]
    fn timers_are_read_and_checked() {
        let set = RuleSet::compile(
            r#"rule("R", #{ inputs: #{ a: value("D", "k") }, when: |i| i.a,
                delay_on: minutes(5), delay_off: seconds(90), repeat: hours(0.5), notify: true });"#,
        )
        .unwrap();
        let info = &set.infos()[0];
        assert_eq!(info.delay_on, Some(300_000));
        assert_eq!(info.delay_off, Some(90_000));
        assert_eq!(info.repeat, Some(1_800_000));
        let err = |fields: &str| {
            RuleSet::compile(&format!(
                r#"rule("R", #{{ inputs: #{{ a: value("D", "k") }}, when: |i| i.a, {fields} }});"#
            ))
            .unwrap_err()
        };
        assert!(err("delay_on: 5").contains("a time, e.g. minutes(5)"));
        assert!(err("delay_off: seconds(-1)").contains("negative"));
        assert!(err("repeat: minutes(5)").contains("repeat needs notify"));
        assert!(err("repeat: seconds(1), notify: true").contains("at most every 10s"));
    }

    #[test]
    fn durations_as_text() {
        assert_eq!(duration_text(0), "0s");
        assert_eq!(duration_text(45_000), "45s");
        assert_eq!(duration_text(44_001), "45s");
        assert_eq!(duration_text(300_000), "5m");
        assert_eq!(duration_text(125_000), "2m 05s");
        assert_eq!(duration_text(3_600_000), "1h");
        assert_eq!(duration_text(5_400_000), "1h 30m");
    }

    #[test]
    fn constants_are_seen_everywhere() {
        let set = RuleSet::compile(
            r#"
            const LIMIT = -12;
            fn warm(t) { t > global::LIMIT }
            rule("R", #{ inputs: #{ t: value("D", "k") }, when: |i| warm(i.t) && i.t > LIMIT });
            "#,
        )
        .unwrap();
        assert_eq!(set.evaluate(0, &[Value::Number(-11.0)]), Ok(true));
        assert_eq!(set.evaluate(0, &[Value::Number(-13.0)]), Ok(false));
    }

    #[test]
    fn variables_are_declared_read_and_set() {
        let set = RuleSet::compile(
            r#"
            variable("count", #{ initial: 0, description: "Door openings" });
            variable("away", #{ initial: false, global: true });
            rule("Door", #{
                inputs: #{ open: value("D", "contact"), away: variable("away") },
                when: |i| i.open,
                set_when_on: #{ count: |v, i| v + 1 },
                set_when_off: #{ away: true, count: "many" },
            });
            "#,
        )
        .unwrap();
        // Global variables first; a file's own have the file in their ID.
        let vars = set.variables();
        assert_eq!(vars[0].id, "away");
        assert_eq!(vars[0].file, None);
        assert_eq!(vars[1].id, "test.rhai::count");
        assert_eq!(vars[1].name, "count");
        assert_eq!(vars[1].file.as_deref(), Some("test.rhai"));
        assert_eq!(vars[1].initial, Value::Number(0.0));
        assert_eq!(vars[1].description.as_deref(), Some("Door openings"));
        let info = &set.infos()[0];
        assert_eq!(info.inputs[0].source, InputSource::Variable("away".into()));
        assert_eq!(info.sets_on, ["test.rhai::count"]);
        assert_eq!(info.sets_off, ["away", "test.rhai::count"]);
        let values = [Value::Bool(false), Value::Bool(true)];
        assert_eq!(
            set.set_value(0, true, 0, &Value::Number(2.0), &values),
            Ok(Value::Number(3.0))
        );
        assert_eq!(
            set.set_value(0, false, 0, &Value::Bool(false), &values),
            Ok(Value::Bool(true))
        );
        // A value of another type is refused.
        let err = set
            .set_value(0, false, 1, &Value::Number(1.0), &values)
            .unwrap_err();
        assert!(err.contains("count holds a number, not a text"), "{err}");
    }

    #[test]
    fn number_variables_can_have_a_range_and_step() {
        let set = RuleSet::compile(
            r#"
            variable("level", #{ initial: 50, min: 0, max: 100, step: 10 });
            variable("floor", #{ initial: 2.5, min: -1 });
            rule("R", #{ inputs: #{ b: value("D", "k") }, when: |i| i.b,
                         set_when_on: #{ level: |v, i| v + 60 } });
            "#,
        )
        .unwrap();
        let level = &set.variables()[0];
        assert_eq!(level.name, "level");
        assert_eq!(level.type_text(), "a number from 0 to 100, in steps of 10");
        assert_eq!(set.variables()[1].type_text(), "a number at least -1");
        assert!(level.check(&Value::Number(100.0)).is_ok());
        assert_eq!(
            level.check(&Value::Number(120.0)),
            Err("level must be from 0 to 100, not 120".into())
        );
        // Out of range from a rule: refused.
        let err = set
            .set_value(0, true, 0, &Value::Number(50.0), &[Value::Bool(true)])
            .unwrap_err();
        assert!(err.contains("from 0 to 100, not 110"), "{err}");
        // Steps stop at the ends.
        assert_eq!(
            level.stepped(&Value::Number(95.0), true),
            Some(Value::Number(100.0))
        );
        assert_eq!(level.stepped(&Value::Number(100.0), true), None);
        assert_eq!(
            level.stepped(&Value::Number(5.0), false),
            Some(Value::Number(0.0))
        );
        assert_eq!(
            set.variables()[1].stepped(&Value::Number(1.0), true),
            None,
            "no step"
        );
        // Mistakes.
        let err = |text: &str| RuleSet::compile(text).err().unwrap();
        assert!(
            err(r#"variable("x", #{ initial: 200, max: 100 });"#).contains("at most 100, not 200")
        );
        assert!(
            err(r#"variable("x", #{ initial: 1, min: 5, max: 2 });"#).contains("min is above max")
        );
        assert!(
            err(r#"variable("x", #{ initial: 1, step: 0 });"#).contains("step should be above 0")
        );
        assert!(err(r#"variable("x", #{ initial: "a", min: 0 });"#).contains("are for numbers"));
        assert!(
            err(r#"variable("x", #{ initial: 1, min: "0" });"#).contains("min should be a number")
        );
    }

    #[test]
    fn scopes_across_files() {
        let (set, errors) = RuleSet::compile_files(&[
            (
                "a.rhai",
                r#"
                enumeration("Mode", ["home", "away", "night"], #{ global: true });
                variable("mode", #{ type: "Mode", initial: "home", global: true });
                variable("count", #{ initial: 0 });
                rule("A", #{ inputs: #{ m: variable("mode"), c: variable("count") },
                             when: |i| i.m == "away" });
                "#,
            ),
            (
                "b.rhai",
                r#"
                enumeration("Level", ["low", "high"]);
                variable("count", #{ initial: 10 });
                variable("level", #{ type: "Level", initial: "low" });
                rule("B", #{ inputs: #{ a: rule_state("A"), c: variable("count"),
                                        m: variable("mode") },
                             when: |i| i.a,
                             set_when_on: #{ mode: "night", level: "high" } });
                "#,
            ),
        ]);
        assert!(errors.is_empty(), "{errors:?}");
        let ids: Vec<_> = set.variables().iter().map(|v| v.id.as_str()).collect();
        assert_eq!(
            ids,
            ["mode", "a.rhai::count", "b.rhai::count", "b.rhai::level"]
        );
        // Each file sees its own count, and the global mode.
        let infos = set.infos();
        assert_eq!(
            infos[0].inputs[0].source,
            InputSource::Variable("a.rhai::count".into())
        );
        assert_eq!(
            infos[1].inputs[1].source,
            InputSource::Variable("b.rhai::count".into())
        );
        assert_eq!(
            infos[1].inputs[2].source,
            InputSource::Variable("mode".into())
        );
        // B uses A from the other file, so A comes first.
        assert_eq!(set.order(), &[0, 1]);
        // Enumerations: only their values.
        let mode = &set.variables()[0];
        assert_eq!(mode.type_text(), "Mode (home, away, night)");
        assert!(mode.check(&Value::Text("night".into())).is_ok());
        let err = mode.check(&Value::Text("party".into())).unwrap_err();
        assert!(err.contains("one of home, away, night"), "{err}");
        assert!(mode.check(&Value::Number(1.0)).is_err());
        let values = [
            Value::Bool(true),
            Value::Number(1.0),
            Value::Text("home".into()),
        ];
        assert_eq!(
            set.set_value(1, true, 1, &Value::Text("home".into()), &values),
            Ok(Value::Text("night".into()))
        );
    }

    #[test]
    fn rule_names_are_per_file() {
        let light = |extra: &str| {
            format!(
                r#"rule("Light", #{{ inputs: #{{ a: value("D", "k") }}, when: |i| true }});
                   trigger("Day", #{{ inputs: #{{ a: value("D", "k") }}, notify: true }});
                   {extra}"#
            )
        };
        let (set, errors) = RuleSet::compile_files(&[
            // Its own file's Light wins.
            (
                "hall.rhai",
                &light(
                    r#"rule("Uses own", #{ inputs: #{ l: rule_state("Light") }, when: |i| i.l });
                         trigger("Again", #{ inputs: #{ a: value("D", "k") }, restart: ["light"] });"#,
                ),
            ),
            ("bath.rhai", &light("")),
            // Only one file has "Fan": its name alone is enough.
            (
                "fan.rhai",
                r#"rule("Fan", #{ inputs: #{ a: value("D", "k") }, when: |i| true });"#,
            ),
            (
                "other.rhai",
                r#"rule("Uses fan", #{ inputs: #{ f: rule_state("Fan") }, when: |i| i.f });
                   rule("Uses bath", #{ inputs: #{ l: rule_state("Bath/light") }, when: |i| i.l });"#,
            ),
        ]);
        assert!(errors.is_empty(), "{errors:?}");
        let names: Vec<_> = set.infos().iter().map(|r| r.name.clone()).collect();
        assert!(names.contains(&"hall/Light".to_string()), "{names:?}");
        assert!(names.contains(&"bath/Light".to_string()), "{names:?}");
        let input = |name: &str| {
            let r = set.infos().iter().find(|r| r.name == name).unwrap().clone();
            r.inputs[0].source.clone()
        };
        assert_eq!(
            input("hall/Uses own"),
            InputSource::Rule("hall/Light".into())
        );
        assert_eq!(input("other/Uses fan"), InputSource::Rule("fan/Fan".into()));
        assert_eq!(
            input("other/Uses bath"),
            InputSource::Rule("bath/Light".into())
        );
        let again = set
            .trigger_infos()
            .into_iter()
            .find(|t| t.short == "Again")
            .unwrap();
        assert_eq!(again.restarts, ["hall/Light"]);
        assert_eq!(again.name, "hall/Again");
        // Shown by name in its own file, else with its file.
        let light = set
            .infos()
            .iter()
            .find(|r| r.name == "bath/Light")
            .unwrap()
            .clone();
        assert_eq!(light.label(Some("bath.rhai")), "Light");
        assert_eq!(light.label(Some("hall.rhai")), "bath/Light");
        // A name in several other files has to say which; a trigger has no state.
        let (_, errors) = RuleSet::compile_files(&[
            ("hall.rhai", &light_text()),
            ("bath.rhai", &light_text()),
            (
                "x.rhai",
                r#"rule("X", #{ inputs: #{ l: rule_state("Light") }, when: |i| i.l });
                   trigger("Y", #{ inputs: #{ a: value("D", "k") }, restart: ["Day"] });"#,
            ),
        ]);
        let text = &errors.iter().find(|(f, _)| f == "x.rhai").unwrap().1;
        assert!(
            text.contains(
                r#""Light" is a rule in several files; write which: "hall/Light" or "bath/Light""#
            ),
            "{text}"
        );
        // Within a file, a name is still only for one.
        let (_, errors) = RuleSet::compile_files(&[(
            "a.rhai",
            r#"rule("L", #{ inputs: #{ a: value("D", "k") }, when: |i| true });
               trigger("L", #{ inputs: #{ a: value("D", "k") }, notify: true });"#,
        )]);
        assert_eq!(errors.len(), 1, "{errors:?}");
    }

    fn light_text() -> String {
        r#"rule("Light", #{ inputs: #{ a: value("D", "k") }, when: |i| true });
           trigger("Day", #{ inputs: #{ a: value("D", "k") }, notify: true });"#
            .to_string()
    }

    #[test]
    fn files_that_dont_fit_are_left_out() {
        let rule = |name: &str, extra: &str| {
            format!(
                r#"rule("{name}", #{{ inputs: #{{ a: value("D", "k") {extra} }}, when: |i| true }});"#
            )
        };
        let (set, errors) = RuleSet::compile_files(&[
            ("a.rhai", &rule("A", "")),
            // The same rule name in another file is fine: names are per file.
            ("b.rhai", &rule("a", "")),
            // A file's own variable isn't seen by other files.
            (
                "c.rhai",
                r#"variable("x", #{ initial: 1 }); enumeration("T", ["p"]);"#,
            ),
            ("d.rhai", &rule("D", r#", x: variable("x")"#)),
            // ...nor its types.
            ("e.rhai", r#"variable("y", #{ type: "T", initial: "p" });"#),
            // A global name twice.
            ("f.rhai", r#"variable("g", #{ initial: 1, global: true });"#),
            ("g.rhai", r#"variable("g", #{ initial: 2, global: true });"#),
            // A file variable with a global's name.
            ("h.rhai", r#"variable("g", #{ initial: 3 });"#),
            // A value outside its enumeration.
            (
                "i.rhai",
                r#"enumeration("E", ["a"]); variable("z", #{ type: "E", initial: "b" });"#,
            ),
            // A broken file.
            ("j.rhai", "rule("),
        ]);
        let failed: Vec<_> = errors.iter().map(|(f, _)| f.as_str()).collect();
        let mut failed_sorted = failed.clone();
        failed_sorted.sort();
        assert_eq!(
            failed_sorted,
            ["d.rhai", "e.rhai", "g.rhai", "h.rhai", "i.rhai", "j.rhai"],
            "{errors:?}"
        );
        let error = |f: &str| &errors.iter().find(|(n, _)| n == f).unwrap().1;
        assert!(error("d.rhai").contains("no variable \"x\""));
        assert!(error("e.rhai").contains("no enumeration \"T\""));
        assert!(error("g.rhai").contains("also defined in f.rhai"));
        assert!(error("h.rhai").contains("name of a global variable"));
        assert!(error("i.rhai").contains("one of a"));
        assert_eq!(set.file_names(), ["a.rhai", "b.rhai", "c.rhai", "f.rhai"]);
        // Rules using each other in a loop across files are left out too.
        let (set, errors) = RuleSet::compile_files(&[
            (
                "a.rhai",
                r#"rule("A", #{ inputs: #{ b: rule_state("B") }, when: |i| i.b });"#,
            ),
            (
                "b.rhai",
                r#"rule("B", #{ inputs: #{ a: rule_state("A") }, when: |i| i.a });"#,
            ),
            ("c.rhai", &rule("C", "")),
        ]);
        assert_eq!(errors.len(), 2);
        assert!(errors[0].1.contains("loop"), "{errors:?}");
        assert_eq!(set.file_names(), ["c.rhai"]);
    }

    #[test]
    fn variable_mistakes_are_reported() {
        let err = |text: &str| RuleSet::compile(text).unwrap_err();
        let rule = |extra: &str| {
            format!(
                r#"rule("R", #{{ inputs: #{{ a: value("D", "k") }}, when: |i| true, {extra} }});"#
            )
        };
        assert!(err(&rule(r#"set_when_on: #{ x: 1 }"#)).contains("no variable \"x\""));
        assert!(
            err(r#"rule("R", #{ inputs: #{ a: variable("x") }, when: |i| true });"#)
                .contains("no variable \"x\"")
        );
        assert!(err(r#"variable("x", #{});"#).contains("initial value"));
        assert!(err(r#"variable("x", #{ initial: [1] });"#).contains("can't be kept"));
        assert!(
            err(r#"variable("x", #{ initial: 1 }); variable("X", #{ initial: 1 });"#)
                .contains("two variables")
        );
    }

    #[test]
    fn the_clock_gives_time_weekday_and_sun() {
        let get = |m: &Dynamic, k: &str| m.clone().cast::<Map>()[k].clone();
        // A Tuesday evening.
        let m = clock_map("2026-12-15 22:14", None);
        assert_eq!(get(&m, "hour").as_int(), Ok(22));
        assert_eq!(get(&m, "minute").as_int(), Ok(14));
        assert_eq!(get(&m, "minutes").as_int(), Ok(22 * 60 + 14));
        assert_eq!(get(&m, "weekday").as_int(), Ok(2));
        assert_eq!(get(&m, "weekend").as_bool(), Ok(false));
        assert_eq!(get(&m, "time").into_string().unwrap(), "22:14");
        assert_eq!(get(&m, "date").into_string().unwrap(), "2026-12-15");
        assert!(!m.clone().cast::<Map>().contains_key("sun_up"));
        // With home: the sun (in local time, so only roughly checked).
        let m = clock_map("2026-12-19 12:00", Some((59.91, 10.75)));
        assert_eq!(get(&m, "weekend").as_bool(), Ok(true));
        let (rise, set) = (
            get(&m, "sunrise").as_int().unwrap(),
            get(&m, "sunset").as_int().unwrap(),
        );
        assert!(
            rise < set && set - rise > 5 * 60 && set - rise < 7 * 60,
            "{rise} {set}"
        );
        // Polar night and midnight sun (Tromsø).
        let m = clock_map("2026-12-21 12:00", Some((69.65, 18.96)));
        assert_eq!(get(&m, "sun_up").as_bool(), Ok(false));
        let m = clock_map("2026-06-21 01:00", Some((69.65, 18.96)));
        assert_eq!(get(&m, "sun_up").as_bool(), Ok(true));
        // In a rule.
        let set = RuleSet::compile(
            r#"rule("Night", #{ inputs: #{ t: clock() }, when: |i| i.t.hour >= 22 || i.t.hour < 6 });
               trigger("Seven", #{ inputs: #{ t: clock(), b: value("B", "x") },
                                   notify: |i| `at ${i.t.time}` });"#,
        )
        .unwrap();
        assert_eq!(set.infos()[0].inputs[0].source, InputSource::Clock);
        assert_eq!(
            set.evaluate(0, &[Value::Text("2026-12-15 22:14".into())]),
            Ok(true)
        );
        assert_eq!(
            set.evaluate(0, &[Value::Text("2026-12-15 12:00".into())]),
            Ok(false)
        );
        // The clock doesn't fire a trigger unless it is in `on`.
        assert_eq!(set.trigger_infos()[0].on, ["b"]);
    }

    #[test]
    fn cards_hold_widgets_of_the_files_variables_and_buttons() {
        let set = RuleSet::compile(
            r#"
            enumeration("Mode", ["home", "away"]);
            variable("mode", #{ type: "Mode", initial: "home" });
            variable("guests", #{ initial: false });
            variable("level", #{ initial: 50, min: 0, max: 100, step: 10 });
            card("living", #{
                title: "Living room",
                location: "Stue",
                description: "Downstairs",
                widgets: [
                    toggle("Guests", variable("guests")),
                    selector("Mode", variable("mode")),
                    selector("Level", variable("level")),
                    button("Movie", "movie"),
                    display("Temperature", value("Stue/Sensor", "temperature")),
                    display("Light", rule_state("Movie light")),
                    display("Status", #{ m: variable("mode"), l: variable("level") },
                            |i| `${i.m} at ${i.l}`),
                ],
            });
            rule("Movie light", #{
                inputs: #{ b: button("movie") },
                when: |i| i.b,
            });
            "#,
        )
        .unwrap();
        let card = &set.cards()[0];
        assert_eq!(
            (card.id.as_str(), card.title.as_str()),
            ("living", "Living room")
        );
        assert_eq!(card.location.as_deref(), Some("Stue"));
        assert_eq!(card.widgets.len(), 7);
        assert_eq!(
            card.widgets[0].kind,
            WidgetKind::Toggle {
                variable: "test.rhai::guests".into()
            }
        );
        assert_eq!(
            card.widgets[3].kind,
            WidgetKind::Button {
                button: "test.rhai::movie".into()
            }
        );
        let WidgetKind::Display { inputs, script } = &card.widgets[5].kind else {
            panic!()
        };
        assert_eq!(
            inputs[0].source,
            InputSource::Rule("test/Movie light".into())
        );
        assert!(!script);
        assert_eq!(
            set.infos()[0].inputs[0].source,
            InputSource::Button("test.rhai::movie".into())
        );
        let text = set.display_text(0, 6, &[Value::Number(30.0), Value::Text("away".into())]);
        assert_eq!(text.unwrap(), "away at 30.0");
    }

    #[test]
    fn cards_with_mistakes_are_refused() {
        let err = |text: &str| RuleSet::compile(text).unwrap_err();
        let vars = r#"variable("n", #{ initial: 1 }); variable("b", #{ initial: false });"#;
        let card =
            |widgets: &str| format!(r#"{vars} card("Hall", #{{ widgets: [ {widgets} ] }});"#);
        assert!(
            err(&card(r#"toggle("N", variable("n"))"#))
                .contains("a toggle needs a variable of true or false")
        );
        assert!(err(&card(r#"selector("B", variable("b"))"#)).contains("a selector needs"));
        assert!(err(&card(r#"selector("N", variable("n"))"#)).contains("a selector needs"));
        assert!(err(&card(r#"toggle("X", variable("x"))"#)).contains("no variable \"x\""));
        assert!(
            err(&card(r#"toggle("V", value("Hall/Lamp", "state"))"#))
                .contains("give it a variable")
        );
        assert!(err(&card(r#""hello""#)).contains("a widget should be"));
        assert!(
            err(&format!(r#"{vars} card("Hall", #{{ widget: [] }});"#)).contains("unknown field")
        );
        assert!(err(&format!(r#"{vars} card("Hall", #{{}});"#)).contains("widgets or a location"));
        assert!(
            err(r#"card("A", #{ location: "x" }); card("a", #{ location: "y" });"#)
                .contains("two cards")
        );
        assert!(
            err(r#"rule("R", #{ inputs: #{ b: button("nope") }, when: |i| i.b });"#)
                .contains("there is no button \"nope\"")
        );
        // Card names are shared by all files; a button can be another file's.
        let (set, errors) = RuleSet::compile_files(&[
            (
                "a.rhai",
                r#"card("Hall", #{ widgets: [ button("Go", "go") ] });"#,
            ),
            ("b.rhai", r#"card("hall", #{ location: "Hall" });"#),
            (
                "c.rhai",
                r#"trigger("T", #{ inputs: #{ b: button("go") }, notify: "go" });"#,
            ),
        ]);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(
            errors[0]
                .1
                .contains("Card \"hall\" is also defined in a.rhai")
        );
        assert_eq!(set.file_names(), ["a.rhai", "c.rhai"]);
        assert_eq!(
            set.trigger_infos()[0].inputs[0].source,
            InputSource::Button("a.rhai::go".into())
        );
    }

    #[test]
    fn cards_are_laid_out_in_sections_and_rows() {
        let set = RuleSet::compile(
            r#"
            variable("a", #{ initial: false });
            variable("n", #{ initial: 1, step: 1 });
            enumeration("Mode", ["home", "away"]);
            variable("mode", #{ type: "Mode", initial: "home" });
            card("Hall", #{
                widgets: [
                    toggle("A", variable("a"), #{ labels: ["Open", "Closed"], alert: |v| v }),
                    button("Go", "go", #{ size: "wide" }),
                    section("Climate", [
                        row([ display("T", value("Hall/S", "t"), #{ decimals: 1, unit: "°C", size: "large" }),
                              display("H", value("Hall/S", "h")) ]),
                        selector("N", variable("n"), #{ unit: "x" }),
                        selector("M", variable("mode")),
                    ]),
                    display("Text", #{ n: variable("n") }, |i| `${i.n}`, #{ warn: |v| v == "2.0" }),
                ],
            });
            "#,
        )
        .unwrap();
        let card = &set.cards()[0];
        let labels: Vec<&str> = card.widgets.iter().map(|w| w.label.as_str()).collect();
        assert_eq!(labels, ["A", "Go", "T", "H", "N", "M", "Text"]);
        type Layout<'a> = Vec<(Option<&'a str>, Vec<(Vec<usize>, bool)>)>;
        let layout: Layout = card
            .sections
            .iter()
            .map(|s| {
                (
                    s.title.as_deref(),
                    s.rows
                        .iter()
                        .map(|r| (r.widgets.clone(), r.fixed))
                        .collect(),
                )
            })
            .collect();
        assert_eq!(
            layout,
            [
                (None, vec![(vec![0, 1], false)]),
                (
                    Some("Climate"),
                    vec![(vec![2, 3], true), (vec![4, 5], false)]
                ),
                (None, vec![(vec![6], false)]),
            ]
        );
        let o = &card.widgets[2].options;
        assert_eq!(
            (o.decimals, o.unit.as_deref(), o.size),
            (Some(1), Some("°C"), Some(WidgetSize::Large))
        );
        assert_eq!(
            card.widgets[0].options.labels,
            Some(("Open".into(), "Closed".into()))
        );
        assert_eq!(
            set.widget_alarm(0, 0, &Value::Bool(true)).unwrap(),
            Some(Alarm::Alert)
        );
        assert_eq!(set.widget_alarm(0, 0, &Value::Bool(false)).unwrap(), None);
        assert_eq!(
            set.widget_alarm(0, 6, &Value::Text("2.0".into())).unwrap(),
            Some(Alarm::Warn)
        );

        let err = |widgets: &str| {
            RuleSet::compile(&format!(
                r#"variable("a", #{{ initial: false }}); enumeration("E", ["x"]);
                   variable("e", #{{ type: "E", initial: "x" }});
                   card("Hall", #{{ widgets: [ {widgets} ] }});"#
            ))
            .unwrap_err()
        };
        assert!(
            err(r#"button("B", "b", #{ decimals: 1 })"#)
                .contains("unknown option \"decimals\" (use size)")
        );
        assert!(err(r#"toggle("A", variable("a"), #{ size: "huge" })"#).contains("size should be"));
        assert!(
            err(r#"toggle("A", variable("a"), #{ labels: ["x"] })"#)
                .contains("labels should be two texts")
        );
        assert!(
            err(r#"toggle("A", variable("a"), #{ alert: true })"#)
                .contains("alert should be a function")
        );
        assert!(
            err(r#"selector("E", variable("e"), #{ unit: "%" })"#)
                .contains("decimals and unit are for a selector of a number")
        );
        assert!(
            err(r#"section("S", [ section("T", [ toggle("A", variable("a")) ]) ])"#)
                .contains("a section can only be")
        );
        assert!(
            err(r#"row([ row([ toggle("A", variable("a")) ]) ])"#)
                .contains("a row can't hold a row")
        );
        assert!(err(r#"section("S", [])"#).contains("give it widgets"));
    }

    #[test]
    fn sliders_need_a_number_with_min_and_max() {
        let set = RuleSet::compile(
            r#"
            variable("level", #{ initial: 40, min: 0, max: 100, step: 5 });
            variable("warm", #{ initial: 20.5, min: 15, max: 25 });
            card("Hall", #{ widgets: [
                slider("Level", variable("level"), #{ unit: "%", alert: |v| v > 90 }),
                slider("Warm", variable("warm")),
            ] });
            "#,
        )
        .unwrap();
        assert_eq!(
            set.cards()[0].widgets[0].kind,
            WidgetKind::Slider {
                variable: "test.rhai::level".into()
            }
        );
        let level = &set.variables()[0];
        assert_eq!(level.slider_value(0.5), Some(Value::Number(50.0)));
        // On a step: 0.52 of 100 is 52, nearest step 50; 0.53 → 55.
        assert_eq!(level.slider_value(0.52), Some(Value::Number(50.0)));
        assert_eq!(level.slider_value(0.53), Some(Value::Number(55.0)));
        assert_eq!(level.slider_value(2.0), Some(Value::Number(100.0)));
        assert_eq!(level.slider_fraction(&Value::Number(40.0)), Some(0.4));
        assert_eq!(
            level.slid(&Value::Number(40.0), 2.0),
            Some(Value::Number(50.0))
        );
        assert_eq!(level.slid(&Value::Number(100.0), 1.0), None);
        // Without a step it moves by 1.
        let warm = &set.variables()[1];
        assert_eq!(
            warm.slid(&Value::Number(20.5), -1.0),
            Some(Value::Number(19.5))
        );
        assert_eq!(
            warm.slid(&Value::Number(15.5), -1.0),
            Some(Value::Number(15.0))
        );

        let err = |vars: &str| {
            RuleSet::compile(&format!(
                r#"{vars} card("Hall", #{{ widgets: [ slider("S", variable("s")) ] }});"#
            ))
            .unwrap_err()
        };
        assert!(
            err(r#"variable("s", #{ initial: 1, max: 5 });"#)
                .contains("a slider needs a variable of a number with min and max")
        );
        assert!(err(r#"variable("s", #{ initial: "x" });"#).contains("a slider needs"));
        assert!(
            RuleSet::compile(r#"variable("s", #{ initial: 1, min: 0, max: 5 });
                card("Hall", #{ widgets: [ slider("S", variable("s"), #{ labels: ["a", "b"] }) ] });"#)
                .unwrap_err()
                .contains("unknown option \"labels\"")
        );
    }

    #[test]
    fn images_take_a_name_and_their_options() {
        let set = RuleSet::compile(
            r#"
            variable("sky", #{ initial: "cloudy" });
            card("Out", #{ widgets: [
                image("Sky", variable("sky"), #{ size: "large", text: |n| n, warn: |v| v == "fog" }),
                image("Fn", #{ s: variable("sky") }, |i| `weather/${i.s}`),
            ] });
            "#,
        )
        .unwrap();
        let widgets = &set.cards()[0].widgets;
        assert!(
            matches!(&widgets[0].kind, WidgetKind::Image { script: false, inputs } if inputs.len() == 1)
        );
        assert!(matches!(
            &widgets[1].kind,
            WidgetKind::Image { script: true, .. }
        ));
        assert_eq!(widgets[0].options.size, Some(WidgetSize::Large));
        let err = |widget: &str| {
            RuleSet::compile(&format!(
                r#"variable("sky", #{{ initial: "x" }}); card("Out", #{{ widgets: [ {widget} ] }});"#
            ))
            .unwrap_err()
        };
        assert!(
            err(r#"image("S", variable("sky"), #{ unit: "%" })"#)
                .contains("unknown option \"unit\"")
        );
        assert!(
            err(r#"image("S", variable("sky"), #{ text: "x" })"#)
                .contains("text should be a function")
        );
        assert!(err(r#"image("S", #{}, |i| "x")"#).contains("image(\"S\", ...): give it inputs"));
        assert!(err(r#"image("S", variable("nope"))"#).contains("nope"));
    }

    #[test]
    fn cards_may_nest_functions_deeply() {
        RuleSet::compile(
            r#"
            enumeration("Sky", ["fair_night", "heavysnow"]);
            variable("sky", #{ initial: "fair_night", type: "Sky" });
            fn sky(code) { code }
            card("Outside", #{ widgets: [
                section("Weather", [
                    row([
                        image("Now", #{ s: variable("sky") }, |i| `weather/${i.s}`,
                              #{ text: |n| sky(n.split("/")[1]), alert: |v| v.contains("snow") }),
                        display("D", #{ s: variable("sky") }, |i| if i.s == "x" { `a ${i.s}` } else { "b" },
                                #{ warn: |v| if v.len() > 3 { v.contains("b") } else { false } }),
                    ]),
                ]),
            ] });
            "#,
        )
        .unwrap();
    }

    #[test]
    fn the_dashboard_lays_out_the_cards_of_all_files() {
        let cards = |names: &[&str]| {
            names
                .iter()
                .map(|n| format!(r#"card("{n}", #{{ location: "{n}" }});"#))
                .collect::<String>()
        };
        let a = cards(&["A1", "A2"]);
        let b = cards(&["B1", "B2", "B3"]);
        // Without a dashboard: file order, flowing.
        let (set, errors) = RuleSet::compile_files(&[("a.rhai", &a), ("b.rhai", &b)]);
        assert!(errors.is_empty(), "{errors:?}");
        let names = |set: &RuleSet| set.cards().iter().map(|c| c.id.clone()).collect::<Vec<_>>();
        assert_eq!(names(&set), ["A1", "A2", "B1", "B2", "B3"]);
        assert_eq!(set.dashboard(), [DashItem::Flow(vec![0, 1, 2, 3, 4])]);

        let dash = r#"dashboard([
            row(["b2", column(["A2", row(["B1", "a1"])])]),
            "B3",
        ]);"#;
        let (set, errors) =
            RuleSet::compile_files(&[("a.rhai", &a), ("b.rhai", &b), ("dashboard.rhai", dash)]);
        assert!(errors.is_empty(), "{errors:?}");
        // Reading order: rows left to right, columns top to bottom.
        assert_eq!(names(&set), ["B2", "A2", "B1", "A1", "B3"]);
        use DashItem::*;
        assert_eq!(
            set.dashboard(),
            [
                Row(vec![
                    Card(0),
                    Column(vec![Card(1), Row(vec![Card(2), Card(3)])])
                ]),
                Flow(vec![4]),
            ]
        );
        // Cards it doesn't name come last, flowing.
        let (set, _) = RuleSet::compile_files(&[
            ("a.rhai", &a),
            ("b.rhai", &b),
            ("dashboard.rhai", r#"dashboard([ row(["B3", "A1"]) ]);"#),
        ]);
        assert_eq!(names(&set), ["B3", "A1", "A2", "B1", "B2"]);
        assert_eq!(
            set.dashboard(),
            [Row(vec![Card(0), Card(1)]), Flow(vec![2, 3, 4])]
        );

        let refused = |dash: &str| {
            let (set, errors) =
                RuleSet::compile_files(&[("a.rhai", &a), ("b.rhai", &b), ("d.rhai", dash)]);
            assert_eq!(names(&set).len(), 5, "the cards stay");
            errors
                .into_iter()
                .find(|(f, _)| f == "d.rhai")
                .map(|(_, e)| e)
                .unwrap()
        };
        assert!(refused(r#"dashboard(["A1", "Nope"]);"#).contains("there is no card \"Nope\""));
        assert!(refused(r#"dashboard([row(["A1"]), "a1"]);"#).contains("\"A1\" is named twice"));
        assert!(refused(r#"dashboard(["A1"]); dashboard(["A2"]);"#).contains("written twice"));
        assert!(refused(r#"dashboard([]);"#).contains("give it card names"));
        assert!(
            refused(r#"dashboard([toggle("x", variable("v"))]);"#).contains("holds card names")
        );
        assert!(refused(r#"dashboard([column([])]);"#).contains("column(...): give it card names"));
        assert!(
            refused(r#"card("C", #{ widgets: [ row(["A1"]) ] });"#)
                .contains("belong in dashboard(...), not in a card")
        );
        let (_, errors) = RuleSet::compile_files(&[
            ("a.rhai", &format!(r#"{a} dashboard(["A1"]);"#)),
            ("b.rhai", &format!(r#"{b} dashboard(["B1"]);"#)),
        ]);
        assert!(
            errors[0]
                .1
                .contains("dashboard(...) is also written in a.rhai"),
            "{errors:?}"
        );
    }

    #[test]
    fn cards_have_an_id_and_a_title() {
        let (set, errors) = RuleSet::compile_files(&[
            (
                "a.rhai",
                r#"card("bath1", #{ title: "Bad i første etg", location: "Bad" });
                   card("lights_up", #{ title: "Lys", location: "Opp" });
                   card("lights-down", #{ title: "Lys", location: "Ned" });
                   card("Garage", #{ location: "Garage" });"#,
            ),
            (
                "d.rhai",
                r#"dashboard([ row(["LIGHTS_UP", "lights-down"]), "bath1" ]);"#,
            ),
        ]);
        assert!(errors.is_empty(), "{errors:?}");
        let shown: Vec<(&str, &str)> = set
            .cards()
            .iter()
            .map(|c| (c.id.as_str(), c.title.as_str()))
            .collect();
        // Titles needn't be unique; without one, the ID is shown.
        assert_eq!(
            shown,
            [
                ("lights_up", "Lys"),
                ("lights-down", "Lys"),
                ("bath1", "Bad i første etg"),
                ("Garage", "Garage"),
            ]
        );
        let err = |text: &str| RuleSet::compile(text).unwrap_err();
        assert_eq!(
            err(r#"card("Bad i første etg", #{ location: "Bad" });"#),
            "Card \"Bad i første etg\": an ID uses letters, digits, _ and -; give it a title for \
             the rest, e.g. card(\"bad_i_forste_etg\", #{ title: \"Bad i første etg\", ... })"
        );
        assert!(err(r#"card("Vær", #{ location: "x" });"#).contains("card(\"vaer\""));
        assert!(
            err(r#"card("a", #{ location: "x" }); card("A", #{ location: "y" });"#)
                .contains("two cards with the ID \"A\"")
        );
        assert!(
            err(r#"card("a", #{ title: 5, location: "x" });"#).contains("title should be a text")
        );
        let (_, errors) = RuleSet::compile_files(&[
            (
                "a.rhai",
                r#"card("bath1", #{ title: "Bad", location: "Bad" });"#,
            ),
            ("d.rhai", r#"dashboard(["Bad"]);"#),
        ]);
        assert!(
            errors[0].1.contains("there is no card \"Bad\""),
            "titles aren't IDs"
        );
    }
}
