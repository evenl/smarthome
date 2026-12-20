//! Any other topics: the device is the first two topic levels, the rest of
//! the topic is the key for plain payloads.

use super::{Detector, update};
use crate::node::Protocol;
use crate::payload;
use crate::source::NodeUpdate;

pub struct Plain;

impl Detector for Plain {
    fn name(&self) -> &'static str {
        "plain"
    }

    fn translate(
        &mut self,
        topic: &str,
        parts: &[&str],
        payload: &[u8],
    ) -> Option<Vec<NodeUpdate>> {
        let n = parts.len().min(2);
        let name = parts[..n].join("/");
        let mut u = update(format!("plain:{name}"), name, Protocol::Plain, topic);
        u.values = payload::parse(payload, &parts[n..].join("/"));
        Some(vec![u])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::Value;

    fn one(topic: &str, payload: &[u8]) -> NodeUpdate {
        let parts: Vec<&str> = topic.split('/').filter(|p| !p.is_empty()).collect();
        Plain.translate(topic, &parts, payload).unwrap().remove(0)
    }

    #[test]
    fn the_first_two_levels_are_the_device() {
        let u = one("home/sensor1/temp", b"21.5");
        assert_eq!(
            (u.id.as_str(), u.protocol),
            ("plain:home/sensor1", Protocol::Plain)
        );
        assert_eq!(u.origin.as_deref(), Some("home/sensor1/temp"));
        assert_eq!(u.values, vec![("temp".into(), Value::Number(21.5))]);
        let u = one("weather", b"sunny");
        assert_eq!(u.id, "plain:weather");
        assert_eq!(
            u.values,
            vec![("value".into(), Value::Text("sunny".into()))]
        );
        assert_eq!(one("/home/a/b/c", b"1").values[0].0, "b/c");
    }
}
