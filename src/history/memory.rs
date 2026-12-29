//! In-memory history backend: nothing is written to disk.
//!
//! Clones share the same storage, so a test can keep a handle and start a
//! new `History` on it to simulate a restart.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use anyhow::{Result, anyhow};

use super::{Backend, KeyStats, Sample};

#[derive(Debug, Clone, Default)]
pub struct MemoryBackend {
    samples: Arc<Mutex<Vec<Sample>>>,
}

impl MemoryBackend {
    fn with<T>(&self, f: impl FnOnce(&mut Vec<Sample>) -> T) -> Result<T> {
        let mut samples = self
            .samples
            .lock()
            .map_err(|_| anyhow!("memory history is unavailable"))?;
        Ok(f(&mut samples))
    }
}

impl Backend for MemoryBackend {
    fn name(&self) -> &'static str {
        "memory"
    }

    fn insert(&mut self, samples: &[Sample]) -> Result<()> {
        self.with(|all| all.extend_from_slice(samples))
    }

    fn latest(&mut self) -> Result<Vec<Sample>> {
        self.with(|all| {
            let mut latest: HashMap<(&str, &str), &Sample> = HashMap::new();
            for s in all.iter() {
                let entry = latest.entry((&s.device_id, &s.key)).or_insert(s);
                // Later inserts win ties.
                if s.ts >= entry.ts {
                    *entry = s;
                }
            }
            latest.into_values().cloned().collect()
        })
    }

    fn recent(&mut self, device_id: &str, until: i64, limit: usize) -> Result<Vec<Sample>> {
        self.with(|all| {
            // Reverse insertion order, then a stable sort keeps that order for equal ts.
            let mut rows: Vec<Sample> = all
                .iter()
                .rev()
                .filter(|s| s.device_id == device_id && s.ts <= until)
                .cloned()
                .collect();
            rows.sort_by_key(|s| std::cmp::Reverse(s.ts));
            rows.truncate(limit);
            rows
        })
    }

    fn between(
        &mut self,
        device_id: &str,
        key: &str,
        from: i64,
        to: i64,
        limit: usize,
    ) -> Result<Vec<Sample>> {
        let mut rows = self.recent(device_id, i64::MAX, usize::MAX)?;
        rows.retain(|s| s.key == key && (from..=to).contains(&s.ts));
        rows.truncate(limit);
        Ok(rows)
    }

    fn before(&mut self, device_id: &str, key: &str, before: i64) -> Result<Option<Sample>> {
        let rows = self.recent(device_id, i64::MAX, usize::MAX)?;
        Ok(rows.into_iter().find(|s| s.key == key && s.ts < before))
    }

    fn keys(&mut self, device_id: &str) -> Result<Vec<KeyStats>> {
        self.with(|all| {
            let mut keys: HashMap<&str, KeyStats> = HashMap::new();
            for s in all.iter().filter(|s| s.device_id == device_id) {
                let k = keys.entry(&s.key).or_insert_with(|| KeyStats {
                    key: s.key.clone(),
                    count: 0,
                    last_ts: s.ts,
                });
                k.count += 1;
                k.last_ts = k.last_ts.max(s.ts);
            }
            keys.into_values().collect()
        })
    }

    fn count(&mut self, device_id: &str) -> Result<u64> {
        self.with(|all| all.iter().filter(|s| s.device_id == device_id).count() as u64)
    }

    fn prune(&mut self, before_ts: i64) -> Result<()> {
        self.with(|all| all.retain(|s| s.ts >= before_ts))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::conformance;

    #[test]
    fn conforms() {
        conformance::run(Box::new(MemoryBackend::default()));
    }
}
