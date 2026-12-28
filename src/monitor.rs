//! Monitors: one value of a device of My devices, watched for a condition
//! that raises a notification.
//!
//! - A **battery** monitor turns the value (e.g. `battery` or `voltage`)
//!   into a level in % with a battery profile (see [`crate::battery`]) and
//!   notifies when it falls below a level.
//! - A **generic** monitor watches any value: a number below or above a
//!   threshold, or an on/off, enum or text value that *is* something.
//!
//! The notification lasts while the condition holds, and ends when it
//! stops; with a margin, only once the value is back past the threshold by
//! that much, so a value hovering around it doesn't notify over and over.
//!
//! Either type can also notify when the device hasn't reported anything for
//! a while (`silent_after`), at a level of its own, until it does again. A
//! generic monitor without a value (empty `key`) watches only for that.

use serde::{Deserialize, Serialize};

use crate::log::Level;
use crate::model::{ValueSpec, ValueType};
use crate::node::{Node, Value};

/// How far (in %) a low battery must rise above its notify level before it
/// counts as replaced, unless the monitor gives a margin: a new drop then
/// notifies again.
pub const BATTERY_MARGIN: f64 = 5.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MonitorKind {
    #[default]
    Battery,
    Generic,
}

impl MonitorKind {
    pub const ALL: [MonitorKind; 2] = [MonitorKind::Battery, MonitorKind::Generic];

    pub fn name(self) -> &'static str {
        match self {
            MonitorKind::Battery => "battery",
            MonitorKind::Generic => "generic",
        }
    }
}

/// When a monitor notifies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Condition {
    /// A number (or battery level) below the threshold.
    #[default]
    Below,
    /// A number above the threshold.
    Above,
    /// The value is the threshold (on/off, enum or text).
    Is,
}

impl Condition {
    pub fn name(self) -> &'static str {
        match self {
            Condition::Below => "below",
            Condition::Above => "above",
            Condition::Is => "is",
        }
    }
}

fn is_warn(level: &Level) -> bool {
    *level == Level::Warn
}

fn warn() -> Level {
    Level::Warn
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Monitor {
    #[serde(rename = "type", default)]
    pub kind: MonitorKind,
    /// A device of My devices.
    pub device_id: String,
    /// The value to watch, e.g. `battery`, `voltage` or `temperature`;
    /// empty for a generic monitor that only watches for silence.
    #[serde(default)]
    pub key: String,
    /// Battery monitors: the name of the battery profile.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub profile: String,
    #[serde(default)]
    pub when: Condition,
    /// The level (%) or value to notify at; `None`: don't notify.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub threshold: Option<Value>,
    /// The notification's level.
    #[serde(default = "warn", skip_serializing_if = "is_warn")]
    pub level: Level,
    /// The notification's text, instead of the usual one; `{value}` is
    /// replaced by the value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// How far back past the threshold the value must be for the
    /// notification to end (below and above only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub margin: Option<f64>,
    /// Notify when the device hasn't reported anything for this long.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub silent_after: Option<Period>,
    /// The level of that notification.
    #[serde(default = "warn", skip_serializing_if = "is_warn")]
    pub silent_level: Level,
}

/// A length of time, written e.g. `90m`, `24h`, `2d` or `1d12h`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Period {
    pub minutes: u32,
}

impl Period {
    pub fn ms(self) -> i64 {
        i64::from(self.minutes) * 60_000
    }

    /// Reads `90m`, `24h`, `2d`, `1d12h` (spaces allowed); at least a minute.
    pub fn parse(text: &str) -> Result<Period, String> {
        let bad = || {
            format!(
                "\"{}\" isn't a time like 30m, 24h, 2d or 1d12h",
                text.trim()
            )
        };
        let text: String = text.chars().filter(|c| !c.is_whitespace()).collect();
        let mut minutes: u64 = 0;
        let mut number = String::new();
        for c in text.chars() {
            if c.is_ascii_digit() {
                number.push(c);
                continue;
            }
            let unit = match c.to_ascii_lowercase() {
                'm' => 1,
                'h' => 60,
                'd' => 24 * 60,
                'w' => 7 * 24 * 60,
                _ => return Err(bad()),
            };
            let n: u64 = number.parse().map_err(|_| bad())?;
            minutes = minutes.saturating_add(n.saturating_mul(unit));
            number.clear();
        }
        if !number.is_empty() || minutes == 0 {
            return Err(bad());
        }
        let minutes = u32::try_from(minutes).map_err(|_| bad())?;
        Ok(Period { minutes })
    }

    /// Ready-made periods, for ↑↓ in the form.
    pub const STEPS: [u32; 6] = [60, 6 * 60, 12 * 60, 24 * 60, 2 * 24 * 60, 7 * 24 * 60];
}

impl std::fmt::Display for Period {
    /// The shortest form: `90m` → `1h30m`, `1440m` → `1d`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (d, h, m) = (
            self.minutes / 1440,
            self.minutes / 60 % 24,
            self.minutes % 60,
        );
        if d > 0 {
            write!(f, "{d}d")?;
        }
        if h > 0 {
            write!(f, "{h}h")?;
        }
        if m > 0 {
            write!(f, "{m}m")?;
        }
        Ok(())
    }
}

impl Serialize for Period {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for Period {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let text = String::deserialize(d)?;
        Period::parse(&text).map_err(serde::de::Error::custom)
    }
}

/// Whether a monitor's device has been silent too long: nothing reported
/// for `silent_after`, counted from `last` (when it last reported), or from
/// `started` if it hasn't since.
pub fn is_silent(monitor: &Monitor, last: Option<i64>, started: i64, now: i64) -> bool {
    let Some(period) = monitor.silent_after else {
        return false;
    };
    let since = last.unwrap_or(started).max(started);
    now - since >= period.ms()
}

impl Monitor {
    /// A battery monitor as the old `[[battery]]` entries were: a profile,
    /// and a level (%) to notify below.
    pub fn battery(
        device_id: impl Into<String>,
        key: impl Into<String>,
        profile: impl Into<String>,
        below: Option<f64>,
    ) -> Self {
        Self {
            kind: MonitorKind::Battery,
            device_id: device_id.into(),
            key: key.into(),
            profile: profile.into(),
            when: Condition::Below,
            threshold: below.map(Value::Number),
            level: Level::Warn,
            text: None,
            margin: None,
            silent_after: None,
            silent_level: Level::Warn,
        }
    }

    /// The margin in effect: the monitor's, else for batteries
    /// [`BATTERY_MARGIN`], else none.
    pub fn margin(&self) -> f64 {
        match (self.margin, self.kind) {
            (Some(m), _) => m,
            (None, MonitorKind::Battery) => BATTERY_MARGIN,
            (None, MonitorKind::Generic) => 0.0,
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.key.trim().is_empty() {
            match (self.kind, &self.threshold, self.silent_after) {
                (MonitorKind::Battery, ..) => return Err("Choose the value to monitor".into()),
                (_, Some(_), _) => return Err("A threshold needs a value to compare".into()),
                (_, None, None) => {
                    return Err(
                        "Choose a value, or set Silent to watch the device for silence".into(),
                    );
                }
                (_, None, Some(_)) => {}
            }
        }
        if let Some(m) = self.margin
            && !(m >= 0.0 && m.is_finite())
        {
            return Err("The margin must be 0 or more".into());
        }
        match self.kind {
            MonitorKind::Battery => {
                if self.profile.trim().is_empty() {
                    return Err("Choose a battery profile".into());
                }
                if self.when != Condition::Below {
                    return Err("A battery monitor notifies below a level".into());
                }
                match &self.threshold {
                    None => {}
                    Some(Value::Number(t)) if *t > 0.0 && *t < 100.0 => {}
                    Some(_) => return Err("Notify below must be a level from 1 to 99 %".into()),
                }
            }
            MonitorKind::Generic => match (self.when, &self.threshold) {
                (_, None) => {}
                (Condition::Below | Condition::Above, Some(Value::Number(t))) if t.is_finite() => {}
                (Condition::Below | Condition::Above, Some(_)) => {
                    return Err(format!("Notify {} needs a number", self.when.name()));
                }
                (Condition::Is, Some(Value::Null)) => {
                    return Err("Choose the value to notify at".into());
                }
                (Condition::Is, Some(Value::Text(t))) if t.trim().is_empty() => {
                    return Err("Choose the value to notify at".into());
                }
                (Condition::Is, Some(_)) => {}
            },
        }
        Ok(())
    }

    /// The value it watches, as shown: its key, or `(any)` when it only
    /// watches the device for silence.
    pub fn value_label(&self) -> &str {
        if self.key.is_empty() {
            "(any)"
        } else {
            &self.key
        }
    }

    /// "below 20 %", "above 70 °C", "is open"; `None` without a threshold.
    pub fn condition_text(&self, spec: Option<&ValueSpec>) -> Option<String> {
        let t = self.threshold.as_ref()?;
        let shown = match (self.kind, spec) {
            (MonitorKind::Battery, _) => format!("{t} %"),
            (MonitorKind::Generic, Some(spec)) => spec.display(t),
            (MonitorKind::Generic, None) => t.to_string(),
        };
        Some(format!("{} {shown}", self.when.name()))
    }
}

/// The value a generic monitor watches, typed by the device's model if it
/// has one.
pub fn reading(node: &Node, key: &str) -> Option<Value> {
    let raw = &node.properties.get(key)?.value;
    let value = match node.recognition.model.as_ref().and_then(|m| m.value(key)) {
        Some(spec) => spec.interpret(raw).ok()?,
        None => raw.clone(),
    };
    (value != Value::Null).then_some(value)
}

/// Whether the monitor's condition holds, given what it measures now (the
/// level in % for batteries, else the value) and whether it held before.
/// A missing reading keeps the state; so does a number within the margin.
pub fn holds(monitor: &Monitor, reading: Option<&Value>, before: bool) -> bool {
    let Some(threshold) = &monitor.threshold else {
        return false;
    };
    let Some(value) = reading else {
        return before;
    };
    match monitor.when {
        Condition::Below | Condition::Above => {
            let (Value::Number(x), Value::Number(t)) = (value, threshold) else {
                return before;
            };
            let margin = if before { monitor.margin() } else { 0.0 };
            match monitor.when {
                Condition::Below => *x < *t + margin,
                _ => *x > *t - margin,
            }
        }
        Condition::Is => same(value, threshold),
    }
}

/// Two values the same, text without regard to case.
pub fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Text(x), Value::Text(y)) => x.trim().eq_ignore_ascii_case(y.trim()),
        (Value::Number(x), Value::Number(y)) => x == y,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (x, y) => x.to_string().eq_ignore_ascii_case(&y.to_string()),
    }
}

/// What "is" can be chosen from for a value: on/off for a bool, the
/// values of an enum; none for others (typed).
pub fn is_options(spec: Option<&ValueSpec>, current: Option<&Value>) -> Vec<Value> {
    match spec {
        Some(s) if s.ty == ValueType::Bool => vec![Value::Bool(true), Value::Bool(false)],
        Some(s) if s.ty == ValueType::Enum => s
            .values
            .iter()
            .flatten()
            .map(|v| Value::Text(v.clone()))
            .collect(),
        Some(_) => Vec::new(),
        None => match current {
            Some(Value::Bool(_)) => vec![Value::Bool(true), Value::Bool(false)],
            _ => Vec::new(),
        },
    }
}

/// Whether a value is compared as a number (below/above) or by what it is.
pub fn is_numeric(spec: Option<&ValueSpec>, current: Option<&Value>) -> bool {
    match spec {
        Some(s) => s.ty == ValueType::Number,
        None => matches!(current, Some(Value::Number(_))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn generic(when: Condition, threshold: Value, margin: Option<f64>) -> Monitor {
        Monitor {
            kind: MonitorKind::Generic,
            when,
            threshold: Some(threshold),
            margin,
            ..Monitor::battery("d", "k", "", None)
        }
    }

    /// The states one after another for the readings.
    fn run(m: &Monitor, readings: &[f64]) -> Vec<bool> {
        let mut state = false;
        readings
            .iter()
            .map(|&x| {
                state = holds(m, Some(&Value::Number(x)), state);
                state
            })
            .collect()
    }

    #[test]
    fn above_with_a_margin() {
        let m = generic(Condition::Above, Value::Number(70.0), Some(2.0));
        // Over 70 notifies; it ends only at 68 or less.
        assert_eq!(
            run(&m, &[65.0, 70.0, 71.0, 69.0, 68.5, 68.0, 70.5]),
            [false, false, true, true, true, false, true]
        );
        let m = generic(Condition::Above, Value::Number(70.0), None);
        assert_eq!(run(&m, &[71.0, 70.0, 71.0]), [true, false, true]);
    }

    #[test]
    fn batteries_recover_by_five_percent_unless_told_otherwise() {
        let m = Monitor::battery("d", "battery", "Percent", Some(20.0));
        assert_eq!(
            run(&m, &[30.0, 19.0, 22.0, 24.9, 25.0]),
            [false, true, true, true, false]
        );
        let m = Monitor {
            margin: Some(0.0),
            ..m
        };
        assert_eq!(run(&m, &[19.0, 20.0]), [true, false]);
    }

    #[test]
    fn is_compares_values() {
        let m = generic(Condition::Is, Value::Text("Open".into()), None);
        assert!(holds(&m, Some(&Value::Text("open".into())), false));
        assert!(!holds(&m, Some(&Value::Text("closed".into())), true));
        let m = generic(Condition::Is, Value::Bool(true), None);
        assert!(holds(&m, Some(&Value::Bool(true)), false));
        assert!(!holds(&m, Some(&Value::Bool(false)), true));
        // No reading: as before.
        assert!(holds(&m, None, true));
        // No threshold: never.
        let m = Monitor {
            threshold: None,
            ..m
        };
        assert!(!holds(&m, Some(&Value::Bool(true)), true));
    }

    #[test]
    fn periods() {
        let p = |t: &str| Period::parse(t).map(|p| p.minutes);
        assert_eq!(p("90m"), Ok(90));
        assert_eq!(p("24h"), Ok(1440));
        assert_eq!(p("1d 12h"), Ok(2160));
        assert_eq!(p("2W"), Ok(20160));
        assert!(p("").is_err() && p("12").is_err() && p("0h").is_err() && p("3x").is_err());
        assert_eq!(Period { minutes: 90 }.to_string(), "1h30m");
        assert_eq!(Period { minutes: 2160 }.to_string(), "1d12h");
        let m = Monitor {
            silent_after: Some(Period { minutes: 60 }),
            silent_level: Level::Error,
            ..Monitor::battery("d", "battery", "P", None)
        };
        let text = toml::to_string(&m).unwrap();
        assert!(
            text.contains("silent_after = \"1h\"") && text.contains("silent_level = \"error\""),
            "{text}"
        );
        assert_eq!(toml::from_str::<Monitor>(&text).unwrap(), m);
        // Counted from the last report, but not from before the start.
        let h = 3_600_000;
        assert!(!is_silent(&m, Some(0), 0, h - 1));
        assert!(is_silent(&m, Some(0), 0, h));
        assert!(
            !is_silent(&m, Some(0), 10 * h, 10 * h + h / 2),
            "since the start"
        );
        assert!(is_silent(&m, None, 10 * h, 11 * h), "never reported");
        let off = Monitor {
            silent_after: None,
            ..m
        };
        assert!(!is_silent(&off, None, 0, 100 * h));
    }

    #[test]
    fn checks() {
        let ok = |m: &Monitor| m.validate().is_ok();
        let any = Monitor {
            kind: MonitorKind::Generic,
            silent_after: Some(Period { minutes: 60 }),
            ..Monitor::battery("d", "", "", None)
        };
        assert!(ok(&any), "silence only");
        assert!(!ok(&Monitor {
            silent_after: None,
            ..any.clone()
        }));
        assert!(!ok(&Monitor {
            threshold: Some(Value::Number(1.0)),
            ..any.clone()
        }));
        assert!(!ok(&Monitor {
            kind: MonitorKind::Battery,
            profile: "P".into(),
            ..any
        }));
        assert!(ok(&Monitor::battery("d", "battery", "Percent", Some(20.0))));
        assert!(!ok(&Monitor::battery("d", "battery", "", Some(20.0))));
        assert!(!ok(&Monitor::battery(
            "d",
            "battery",
            "Percent",
            Some(120.0)
        )));
        assert!(ok(&generic(
            Condition::Above,
            Value::Number(70.0),
            Some(2.0)
        )));
        assert!(!ok(&generic(
            Condition::Above,
            Value::Text("x".into()),
            None
        )));
        assert!(!ok(&generic(
            Condition::Below,
            Value::Number(1.0),
            Some(-1.0)
        )));
        assert!(ok(&generic(
            Condition::Is,
            Value::Text("open".into()),
            None
        )));
        assert!(!ok(&generic(Condition::Is, Value::Text(" ".into()), None)));
    }

    #[test]
    fn saved_form() {
        let m = generic(Condition::Above, Value::Number(70.0), Some(2.0));
        let text = toml::to_string(&m).unwrap();
        assert!(text.contains("type = \"generic\""), "{text}");
        assert!(
            !text.contains("profile") && !text.contains("level"),
            "{text}"
        );
        assert_eq!(toml::from_str::<Monitor>(&text).unwrap(), m);
        // Defaults: battery, below, warn.
        let m: Monitor =
            toml::from_str("device_id = \"d\"\nkey = \"battery\"\nprofile = \"P\"\n").unwrap();
        assert_eq!(m, Monitor::battery("d", "battery", "P", None));
    }
}
