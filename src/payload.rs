//! Turns MQTT payloads into key/value pairs.

use crate::node::Value;

/// Payloads larger than this are not parsed.
pub const MAX_PAYLOAD: usize = 4096;

/// Parses `payload` into key/value pairs.
///
/// JSON objects and arrays are flattened (`ENERGY.Power`, `POWER[0]`); any other
/// payload becomes a single value under `key` (or `value` if `key` is empty).
pub fn parse(payload: &[u8], key: &str) -> Vec<(String, Value)> {
    let key = if key.is_empty() { "value" } else { key };
    let Ok(text) = std::str::from_utf8(payload) else {
        return vec![(
            key.into(),
            Value::Text(format!("<binary {} bytes>", payload.len())),
        )];
    };
    if payload.len() > MAX_PAYLOAD {
        return vec![(
            key.into(),
            Value::Text(format!("<{} bytes, not parsed>", payload.len())),
        )];
    }
    let text = text.trim();
    if text.is_empty() {
        return vec![(key.into(), Value::Null)];
    }
    match serde_json::from_str::<serde_json::Value>(text) {
        Ok(json @ serde_json::Value::Object(_)) => {
            let mut out = Vec::new();
            flatten("", &json, &mut out);
            out
        }
        Ok(json @ serde_json::Value::Array(_)) => {
            let mut out = Vec::new();
            flatten(key, &json, &mut out);
            out
        }
        Ok(scalar) => vec![(key.into(), scalar_value(&scalar))],
        Err(_) => vec![(key.into(), Value::Text(text.to_string()))],
    }
}

/// Like [`parse`], but the keys of a JSON object are put under `prefix`
/// (`light:0` + `{"output":true}` → `light:0.output`).
pub fn parse_under(payload: &[u8], prefix: &str) -> Vec<(String, Value)> {
    match serde_json::from_slice::<serde_json::Value>(payload) {
        Ok(json @ serde_json::Value::Object(_)) if payload.len() <= MAX_PAYLOAD => {
            flattened(prefix, &json)
        }
        _ => parse(payload, prefix),
    }
}

/// A JSON value as key/value pairs, its keys under `prefix`.
pub fn flattened(prefix: &str, json: &serde_json::Value) -> Vec<(String, Value)> {
    let mut out = Vec::new();
    flatten(prefix, json, &mut out);
    out
}

fn flatten(prefix: &str, json: &serde_json::Value, out: &mut Vec<(String, Value)>) {
    match json {
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                let child = if prefix.is_empty() {
                    k.clone()
                } else {
                    format!("{prefix}.{k}")
                };
                flatten(&child, v, out);
            }
        }
        serde_json::Value::Array(items) => {
            for (i, v) in items.iter().enumerate() {
                flatten(&format!("{prefix}[{i}]"), v, out);
            }
        }
        scalar => out.push((prefix.to_string(), scalar_value(scalar))),
    }
}

fn scalar_value(json: &serde_json::Value) -> Value {
    match json {
        serde_json::Value::Number(n) => {
            n.as_f64().map_or(Value::Text(n.to_string()), Value::Number)
        }
        serde_json::Value::Bool(b) => Value::Bool(*b),
        serde_json::Value::String(s) => Value::Text(s.clone()),
        serde_json::Value::Null => Value::Null,
        // Objects and arrays are handled by `flatten`.
        other => Value::Text(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kv(payload: &str, key: &str) -> Vec<(String, Value)> {
        parse(payload.as_bytes(), key)
    }

    #[test]
    fn nested_json_is_flattened() {
        let out = kv(
            r#"{"ENERGY":{"Power":12,"Voltage":230.5},"Time":"2026-12-09T20:00:00"}"#,
            "SENSOR",
        );
        assert_eq!(
            out,
            vec![
                ("ENERGY.Power".into(), Value::Number(12.0)),
                ("ENERGY.Voltage".into(), Value::Number(230.5)),
                ("Time".into(), Value::Text("2026-12-09T20:00:00".into())),
            ]
        );
    }

    #[test]
    fn z2m_state() {
        let out = kv(
            r#"{"state":"ON","brightness":200,"color":{"x":0.3},"occupancy":false,"x":null}"#,
            "",
        );
        assert!(out.contains(&("state".into(), Value::Text("ON".into()))));
        assert!(out.contains(&("brightness".into(), Value::Number(200.0))));
        assert!(out.contains(&("color.x".into(), Value::Number(0.3))));
        assert!(out.contains(&("occupancy".into(), Value::Bool(false))));
        assert!(out.contains(&("x".into(), Value::Null)));
    }

    #[test]
    fn arrays_use_indexes() {
        assert_eq!(
            kv(r#"{"POWER":["ON","OFF"]}"#, "STATE"),
            vec![
                ("POWER[0]".into(), Value::Text("ON".into())),
                ("POWER[1]".into(), Value::Text("OFF".into())),
            ]
        );
        assert_eq!(
            kv("[1,2]", "list")[1],
            ("list[1]".into(), Value::Number(2.0))
        );
    }

    #[test]
    fn values_under_a_prefix() {
        assert_eq!(
            parse_under(br#"{"output":true,"temperature":{"tC":41.5}}"#, "light:0"),
            vec![
                ("light:0.output".into(), Value::Bool(true)),
                ("light:0.temperature.tC".into(), Value::Number(41.5)),
            ]
        );
        assert_eq!(
            parse_under(b"7", "x"),
            vec![("x".into(), Value::Number(7.0))]
        );
    }

    #[test]
    fn plain_values_use_topic_key() {
        assert_eq!(
            kv("21.5", "temp"),
            vec![("temp".into(), Value::Number(21.5))]
        );
        assert_eq!(
            kv(" ON\n", "POWER"),
            vec![("POWER".into(), Value::Text("ON".into()))]
        );
        assert_eq!(
            kv("true", "motion"),
            vec![("motion".into(), Value::Bool(true))]
        );
        assert_eq!(
            kv("\"hi\"", "msg"),
            vec![("msg".into(), Value::Text("hi".into()))]
        );
        assert_eq!(
            kv("Online", "LWT"),
            vec![("LWT".into(), Value::Text("Online".into()))]
        );
        assert_eq!(kv("42", ""), vec![("value".into(), Value::Number(42.0))]);
        assert_eq!(kv("", "x"), vec![("x".into(), Value::Null)]);
    }

    #[test]
    fn binary_and_large_payloads_are_not_parsed() {
        let out = parse(&[0xff, 0x00, 0xfe], "img");
        assert_eq!(
            out,
            vec![("img".into(), Value::Text("<binary 3 bytes>".into()))]
        );
        let big = "a".repeat(MAX_PAYLOAD + 1);
        let out = parse(big.as_bytes(), "blob");
        assert_eq!(
            out,
            vec![(
                "blob".into(),
                Value::Text(format!("<{} bytes, not parsed>", MAX_PAYLOAD + 1))
            )]
        );
    }
}
