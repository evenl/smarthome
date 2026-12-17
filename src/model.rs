//! Device models: which values a device has and what type each value is.
//!
//! A model is written in the catalog as `[[device.value]]` tables:
//!
//! ```toml
//! [[device.value]]
//! key = "occupancy"          # property key as shown in the app (e.g. ENERGY.Power, relay/0)
//! type = "bool"              # bool | number | enum | text
//! description = "Motion detected"
//!
//! [[device.value]]
//! key = "battery"
//! type = "number"
//! unit = "%"
//! min = 0
//! max = 100
//!
//! [[device.value]]
//! key = "state"
//! type = "bool"
//! true_value = "ON"          # what the device sends for true/false
//! false_value = "OFF"
//! access = "readwrite"       # read (default) | write | readwrite
//!
//! [[device.value]]
//! key = "linkquality"
//! type = "number"
//! history = false            # don't store changes in the history (default true)
//!
//! [[device.value]]
//! key = "action"
//! type = "enum"
//! values = ["single", "double", "hold"]
//! ```

use std::fmt;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::node::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ValueType {
    Bool,
    Number,
    Enum,
    Text,
}

/// Whether the device reports the value, accepts it as a command, or both.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Access {
    #[default]
    Read,
    Write,
    ReadWrite,
}

impl Access {
    pub fn readable(self) -> bool {
        self != Access::Write
    }

    pub fn writable(self) -> bool {
        self != Access::Read
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ValueSpec {
    pub key: String,
    #[serde(rename = "type")]
    pub ty: ValueType,
    pub description: Option<String>,
    #[serde(default)]
    pub access: Access,
    /// number: unit shown after the value.
    pub unit: Option<String>,
    /// number: allowed range.
    pub min: Option<f64>,
    pub max: Option<f64>,
    /// enum: allowed values.
    pub values: Option<Vec<String>>,
    /// bool: text the device sends for true/false (default: on/off, true/false, 1/0).
    pub true_value: Option<String>,
    pub false_value: Option<String>,
    /// Store changes of this value in the history (default true).
    #[serde(default = "default_true")]
    pub history: bool,
}

fn default_true() -> bool {
    true
}

impl ValueSpec {
    /// The type's name as in catalog files: "number", "bool", ...
    pub fn ty_name(&self) -> &'static str {
        match self.ty {
            ValueType::Bool => "bool",
            ValueType::Number => "number",
            ValueType::Enum => "enum",
            ValueType::Text => "text",
        }
    }

    /// Checks that only fields that make sense for the type are set.
    pub fn validate(&self) -> Result<()> {
        let only = |set: bool, field: &str, ty: &str| -> Result<()> {
            if set {
                bail!("`{field}` is only allowed for type = \"{ty}\"");
            }
            Ok(())
        };
        if self.key.trim().is_empty() {
            bail!("`key` must not be empty");
        }
        let number = self.ty == ValueType::Number;
        only(!number && self.unit.is_some(), "unit", "number")?;
        only(!number && self.min.is_some(), "min", "number")?;
        only(!number && self.max.is_some(), "max", "number")?;
        let enum_ = self.ty == ValueType::Enum;
        only(!enum_ && self.values.is_some(), "values", "enum")?;
        let bool_ = self.ty == ValueType::Bool;
        only(!bool_ && self.true_value.is_some(), "true_value", "bool")?;
        only(!bool_ && self.false_value.is_some(), "false_value", "bool")?;

        if let (Some(min), Some(max)) = (self.min, self.max)
            && min > max
        {
            bail!("min ({min}) is larger than max ({max})");
        }
        if enum_ && self.values.as_ref().is_none_or(|v| v.is_empty()) {
            bail!("type = \"enum\" needs a non-empty `values` list");
        }
        if bool_ && self.true_value.is_some() != self.false_value.is_some() {
            bail!("set both `true_value` and `false_value`, or neither");
        }
        Ok(())
    }

    /// Interprets a raw value according to the model.
    ///
    /// Returns the typed value (e.g. `"ON"` → `true`), or an error describing
    /// why the raw value doesn't fit.
    pub fn interpret(&self, raw: &Value) -> Result<Value, String> {
        if *raw == Value::Null {
            return Ok(Value::Null);
        }
        match self.ty {
            ValueType::Bool => self.interpret_bool(raw),
            ValueType::Number => {
                let n = match raw {
                    Value::Number(n) => *n,
                    Value::Text(s) => s
                        .trim()
                        .parse()
                        .map_err(|_| "expected a number".to_string())?,
                    _ => return Err("expected a number".into()),
                };
                if self.min.is_some_and(|min| n < min) || self.max.is_some_and(|max| n > max) {
                    return Err(format!("outside {}", self.range()));
                }
                Ok(Value::Number(n))
            }
            ValueType::Enum => {
                let text = raw.to_string();
                let values = self.values.as_deref().unwrap_or_default();
                values
                    .iter()
                    .find(|v| **v == text)
                    .or_else(|| values.iter().find(|v| v.eq_ignore_ascii_case(&text)))
                    .map(|v| Value::Text(v.clone()))
                    .ok_or_else(|| format!("not one of {}", values.join("|")))
            }
            ValueType::Text => Ok(Value::Text(raw.to_string())),
        }
    }

    fn interpret_bool(&self, raw: &Value) -> Result<Value, String> {
        let text = match raw {
            Value::Bool(b) => return Ok(Value::Bool(*b)),
            other => other.to_string(),
        };
        if let (Some(t), Some(f)) = (&self.true_value, &self.false_value) {
            return if text.eq_ignore_ascii_case(t) {
                Ok(Value::Bool(true))
            } else if text.eq_ignore_ascii_case(f) {
                Ok(Value::Bool(false))
            } else {
                Err(format!("expected {t} or {f}"))
            };
        }
        match text.to_lowercase().as_str() {
            "on" | "true" | "1" | "yes" => Ok(Value::Bool(true)),
            "off" | "false" | "0" | "no" => Ok(Value::Bool(false)),
            _ => Err("expected on/off".into()),
        }
    }

    /// How true/false is shown: the device's own words (`ON`, `on`) if the
    /// model has them, else `true`/`false`.
    pub fn bool_label(&self, value: bool) -> &str {
        match (value, &self.true_value, &self.false_value) {
            (true, Some(t), _) => t,
            (false, _, Some(f)) => f,
            (true, ..) => "true",
            (false, ..) => "false",
        }
    }

    fn range(&self) -> String {
        let fmt = |v: Option<f64>| v.map(|v| Value::Number(v).to_string()).unwrap_or_default();
        format!("{}..{}", fmt(self.min), fmt(self.max))
    }

    /// Typed value with unit, for display.
    pub fn display(&self, value: &Value) -> String {
        match (value, &self.unit) {
            (Value::Null, _) => "—".into(),
            (Value::Bool(b), _) => self.bool_label(*b).to_string(),
            (v, Some(unit)) => format!("{v} {unit}"),
            (v, None) => v.to_string(),
        }
    }
}

impl fmt::Display for ValueSpec {
    /// Short type summary, e.g. `number % 0..100`, `enum (3)`, `bool rw`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.ty {
            ValueType::Bool => write!(f, "bool")?,
            ValueType::Number => {
                write!(f, "number")?;
                if let Some(unit) = &self.unit {
                    write!(f, " {unit}")?;
                }
                if self.min.is_some() || self.max.is_some() {
                    write!(f, " {}", self.range())?;
                }
            }
            ValueType::Enum => write!(f, "enum ({})", self.values.as_ref().map_or(0, Vec::len))?,
            ValueType::Text => write!(f, "text")?,
        }
        match self.access {
            Access::Read => Ok(()),
            Access::Write => write!(f, " w"),
            Access::ReadWrite => write!(f, " rw"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(toml_text: &str) -> ValueSpec {
        let spec: ValueSpec = toml::from_str(toml_text).unwrap();
        spec.validate().unwrap();
        spec
    }

    fn invalid(toml_text: &str) -> String {
        let spec: ValueSpec = toml::from_str(toml_text).unwrap();
        spec.validate().unwrap_err().to_string()
    }

    #[test]
    fn bool_with_and_without_mapping() {
        let s =
            spec("key = \"state\"\ntype = \"bool\"\ntrue_value = \"ON\"\nfalse_value = \"OFF\"\n");
        assert_eq!(
            s.interpret(&Value::Text("ON".into())),
            Ok(Value::Bool(true))
        );
        assert_eq!(
            s.interpret(&Value::Text("off".into())),
            Ok(Value::Bool(false))
        );
        assert!(s.interpret(&Value::Text("1".into())).is_err());
        assert_eq!(s.display(&Value::Bool(true)), "ON");
        assert_eq!(s.display(&Value::Bool(false)), "OFF");

        let s = spec("key = \"relay/0\"\ntype = \"bool\"\n");
        assert_eq!(
            s.interpret(&Value::Text("on".into())),
            Ok(Value::Bool(true))
        );
        assert_eq!(s.interpret(&Value::Number(0.0)), Ok(Value::Bool(false)));
        assert_eq!(s.interpret(&Value::Bool(true)), Ok(Value::Bool(true)));
        assert_eq!(s.display(&Value::Bool(true)), "true");
    }

    #[test]
    fn number_range_and_parsing() {
        let s = spec("key = \"battery\"\ntype = \"number\"\nunit = \"%\"\nmin = 0\nmax = 100\n");
        assert_eq!(s.interpret(&Value::Number(87.0)), Ok(Value::Number(87.0)));
        assert_eq!(
            s.interpret(&Value::Text(" 42 ".into())),
            Ok(Value::Number(42.0))
        );
        assert_eq!(
            s.interpret(&Value::Number(120.0)),
            Err("outside 0..100".into())
        );
        assert!(s.interpret(&Value::Bool(true)).is_err());
        assert_eq!(s.display(&Value::Number(87.0)), "87 %");
        assert_eq!(s.to_string(), "number % 0..100");
    }

    #[test]
    fn enum_values() {
        let s = spec("key = \"action\"\ntype = \"enum\"\nvalues = [\"single\", \"double\"]\n");
        assert_eq!(
            s.interpret(&Value::Text("double".into())),
            Ok(Value::Text("double".into()))
        );
        assert_eq!(
            s.interpret(&Value::Text("Single".into())),
            Ok(Value::Text("single".into()))
        );
        assert_eq!(
            s.interpret(&Value::Text("hold".into())),
            Err("not one of single|double".into())
        );
        assert_eq!(s.interpret(&Value::Null), Ok(Value::Null));
    }

    #[test]
    fn access_is_shown() {
        let s = spec("key = \"effect\"\ntype = \"text\"\naccess = \"write\"\n");
        assert!(!s.access.readable());
        assert_eq!(s.to_string(), "text w");
    }

    #[test]
    fn validation_rejects_mismatched_fields() {
        assert!(invalid("key = \"x\"\ntype = \"bool\"\nunit = \"%\"\n").contains("unit"));
        assert!(invalid("key = \"x\"\ntype = \"enum\"\n").contains("values"));
        assert!(invalid("key = \"x\"\ntype = \"number\"\nmin = 5\nmax = 1\n").contains("larger"));
        assert!(invalid("key = \"x\"\ntype = \"bool\"\ntrue_value = \"ON\"\n").contains("both"));
        assert!(toml::from_str::<ValueSpec>("key = \"x\"\ntype = \"float\"\n").is_err());
        assert!(
            toml::from_str::<ValueSpec>("key = \"x\"\ntype = \"text\"\nuint = \"%\"\n").is_err()
        );
    }
}
