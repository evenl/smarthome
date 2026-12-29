//! Value history for My devices.
//!
//! This module holds the logic that is the same for every database:
//! - only changes are stored: a sample is written when a value differs from the
//!   last stored value for the same device and key;
//! - writes go through a background thread that writes in batches, so the UI
//!   never waits on the database;
//! - old samples are pruned when a retention period is set.
//!
//! Storage itself is behind the [`Backend`] trait. Backends:
//! - [`SqliteBackend`]: a local SQLite file (default);
//! - [`MemoryBackend`]: kept in memory only (tests, or no persistence wanted).
//!
//! To add a backend: implement [`Backend`], add a variant to
//! [`crate::config::HistoryBackend`] and a match arm in [`open`].
//!
//! Raw values are stored (as parsed from the payload, e.g. "ON"), so model
//! changes apply to old data too.

mod memory;
mod sqlite;

use std::collections::HashMap;
use std::path::Path;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Result, anyhow};

pub use memory::MemoryBackend;
pub use sqlite::SqliteBackend;

use crate::config::{HistoryBackend, HistoryConfig};
use crate::node::Value;

const BATCH_SIZE: usize = 500;
const FLUSH_INTERVAL: Duration = Duration::from_secs(1);
const PRUNE_INTERVAL: Duration = Duration::from_secs(3600);

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Sample {
    pub device_id: String,
    pub key: String,
    /// Unix time in milliseconds.
    pub ts: i64,
    pub value: Value,
}

/// Storage for history samples.
///
/// Implementations only store and query; deduplication, batching and the
/// retention schedule are handled by [`History`]. Calls come from both the UI
/// thread and the writer thread, one at a time (behind a mutex).
pub trait Backend: Send {
    /// Short name for messages, e.g. "sqlite".
    fn name(&self) -> &'static str;

    /// Stores samples, all or none.
    fn insert(&mut self, samples: &[Sample]) -> Result<()>;

    /// The most recently stored sample of every (device, key).
    fn latest(&mut self) -> Result<Vec<Sample>>;

    /// The newest samples of a device with `ts <= until`, newest first.
    /// Samples with the same timestamp come in reverse insertion order.
    fn recent(&mut self, device_id: &str, until: i64, limit: usize) -> Result<Vec<Sample>>;

    /// Samples of one key with `from <= ts <= to` (unix ms), newest first,
    /// at most `limit`.
    fn between(
        &mut self,
        device_id: &str,
        key: &str,
        from: i64,
        to: i64,
        limit: usize,
    ) -> Result<Vec<Sample>>;

    /// The newest sample of one key with `ts < before`: the value in effect
    /// at that time.
    fn before(&mut self, device_id: &str, key: &str, before: i64) -> Result<Option<Sample>>;

    /// The keys of a device that have samples, with count and newest timestamp.
    fn keys(&mut self, device_id: &str) -> Result<Vec<KeyStats>>;

    /// Number of stored samples of a device.
    fn count(&mut self, device_id: &str) -> Result<u64>;

    /// Deletes samples older than `ts` (unix ms).
    fn prune(&mut self, before_ts: i64) -> Result<()>;
}

/// Summary of one key's history.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct KeyStats {
    pub key: String,
    pub count: u64,
    /// Newest sample, unix ms.
    pub last_ts: i64,
}

type SharedBackend = Arc<Mutex<Box<dyn Backend>>>;

enum Msg {
    Sample(Sample),
    /// Write everything queued so far, then reply.
    Flush(mpsc::Sender<()>),
}

pub struct History {
    backend: SharedBackend,
    tx: Option<mpsc::Sender<Msg>>,
    writer: Option<JoinHandle<()>>,
    /// Last stored value per (device, key), to store only changes.
    last: HashMap<(String, String), Value>,
    error: Arc<Mutex<Option<String>>>,
}

/// Opens the backend selected in the config. Relative paths are relative to
/// `dir` (the config file's folder). Returns `None` when history is disabled.
pub fn open(cfg: &HistoryConfig, dir: &Path) -> Result<Option<History>> {
    let backend: Box<dyn Backend> = match cfg.backend {
        HistoryBackend::None => return Ok(None),
        HistoryBackend::Sqlite => {
            let path = dir.join(cfg.path.as_deref().unwrap_or(Path::new("history.db")));
            Box::new(SqliteBackend::open(&path)?)
        }
    };
    Ok(Some(History::new(backend, cfg.retention())?))
}

pub fn now_ms() -> i64 {
    to_ms(SystemTime::now())
}

pub fn to_ms(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

fn lock(backend: &SharedBackend) -> Result<MutexGuard<'_, Box<dyn Backend>>> {
    backend
        .lock()
        .map_err(|_| anyhow!("history backend is unavailable after an earlier crash"))
}

impl History {
    /// Starts the history on `backend`. Samples older than `retention` are
    /// deleted at start and every hour; `None` keeps everything.
    pub fn new(mut backend: Box<dyn Backend>, retention: Option<Duration>) -> Result<Self> {
        let last = backend
            .latest()?
            .into_iter()
            .map(|s| ((s.device_id, s.key), s.value))
            .collect();
        let backend: SharedBackend = Arc::new(Mutex::new(backend));
        let error = Arc::new(Mutex::new(None));
        let (tx, rx) = mpsc::channel();
        let writer = {
            let (backend, error) = (backend.clone(), error.clone());
            std::thread::spawn(move || writer(backend, rx, retention, error))
        };
        Ok(Self {
            backend,
            tx: Some(tx),
            writer: Some(writer),
            last,
            error,
        })
    }

    pub fn backend_name(&self) -> &'static str {
        lock(&self.backend).map_or("?", |b| b.name())
    }

    /// Stores the value if it changed since the last stored value.
    /// Returns true if it was stored.
    pub fn record(&mut self, device_id: &str, key: &str, value: &Value, ts: i64) -> bool {
        let cache_key = (device_id.to_string(), key.to_string());
        if self.last.get(&cache_key) == Some(value) {
            return false;
        }
        self.last.insert(cache_key, value.clone());
        if let Some(tx) = &self.tx {
            let _ = tx.send(Msg::Sample(Sample {
                device_id: device_id.to_string(),
                key: key.to_string(),
                ts,
                value: value.clone(),
            }));
        }
        true
    }

    /// The most recent changes for a device, newest first.
    pub fn recent(&self, device_id: &str, limit: usize) -> Result<Vec<Sample>> {
        self.recent_until(device_id, i64::MAX, limit)
    }

    /// The most recent changes for a device at or before `until`, newest first.
    pub fn recent_until(&self, device_id: &str, until: i64, limit: usize) -> Result<Vec<Sample>> {
        lock(&self.backend)?.recent(device_id, until, limit)
    }

    /// Changes of one value in a time range (unix ms), newest first.
    pub fn between(
        &self,
        device_id: &str,
        key: &str,
        from: i64,
        to: i64,
        limit: usize,
    ) -> Result<Vec<Sample>> {
        lock(&self.backend)?.between(device_id, key, from, to, limit)
    }

    /// The value in effect just before `ts`.
    pub fn before(&self, device_id: &str, key: &str, ts: i64) -> Result<Option<Sample>> {
        lock(&self.backend)?.before(device_id, key, ts)
    }

    /// The values of a device that have history, sorted by key.
    pub fn keys(&self, device_id: &str) -> Result<Vec<KeyStats>> {
        let mut keys = lock(&self.backend)?.keys(device_id)?;
        keys.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(keys)
    }

    /// Number of stored changes for a device.
    pub fn count(&self, device_id: &str) -> Result<u64> {
        lock(&self.backend)?.count(device_id)
    }

    /// The last error from the background writer, if any.
    pub fn error(&self) -> Option<String> {
        self.error.lock().ok()?.clone()
    }

    /// Waits until everything recorded so far is written.
    pub fn flush(&self) {
        if let Some(tx) = &self.tx {
            let (done_tx, done_rx) = mpsc::channel();
            if tx.send(Msg::Flush(done_tx)).is_ok() {
                let _ = done_rx.recv();
            }
        }
    }

    /// Writes everything recorded so far and stops the writer. Reads still work.
    pub fn close(&mut self) {
        self.tx = None;
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
    }
}

impl Drop for History {
    fn drop(&mut self) {
        self.close();
    }
}

fn writer(
    backend: SharedBackend,
    rx: mpsc::Receiver<Msg>,
    retention: Option<Duration>,
    error: Arc<Mutex<Option<String>>>,
) {
    let report = |result: Result<()>| {
        if let Err(e) = result
            && let Ok(mut slot) = error.lock()
        {
            *slot = Some(format!("{e:#}"));
        }
    };
    let write = |batch: &mut Vec<Sample>| {
        if !batch.is_empty() {
            report(lock(&backend).and_then(|mut b| b.insert(batch)));
            batch.clear();
        }
    };
    let mut batch = Vec::new();
    // When the first sample of the current batch arrived: a batch is written
    // at most FLUSH_INTERVAL later, even if samples keep coming.
    let mut batch_started: Option<Instant> = None;
    let mut last_prune: Option<Instant> = None;
    loop {
        if let Some(retention) = retention
            && last_prune.is_none_or(|t| t.elapsed() >= PRUNE_INTERVAL)
        {
            let before = now_ms() - retention.as_millis() as i64;
            report(lock(&backend).and_then(|mut b| b.prune(before)));
            last_prune = Some(Instant::now());
        }
        let timeout = batch_started.map_or(FLUSH_INTERVAL, |t| {
            FLUSH_INTERVAL.saturating_sub(t.elapsed())
        });
        match rx.recv_timeout(timeout) {
            Ok(Msg::Sample(sample)) => {
                batch_started.get_or_insert_with(Instant::now);
                batch.push(sample);
                if batch.len() >= BATCH_SIZE
                    || batch_started.is_some_and(|t| t.elapsed() >= FLUSH_INTERVAL)
                {
                    write(&mut batch);
                    batch_started = None;
                }
            }
            Ok(Msg::Flush(done)) => {
                write(&mut batch);
                batch_started = None;
                let _ = done.send(());
            }
            Err(RecvTimeoutError::Timeout) => {
                write(&mut batch);
                batch_started = None;
            }
            Err(RecvTimeoutError::Disconnected) => {
                write(&mut batch);
                break;
            }
        }
    }
}

/// Tests every backend must pass.
#[cfg(test)]
pub(crate) mod conformance {
    use super::*;

    fn s(device: &str, key: &str, ts: i64, value: Value) -> Sample {
        Sample {
            device_id: device.into(),
            key: key.into(),
            ts,
            value,
        }
    }

    pub fn run(mut b: Box<dyn Backend>) {
        assert!(b.latest().unwrap().is_empty());
        assert_eq!(b.count("d").unwrap(), 0);

        b.insert(&[
            s("d", "temp", 1000, Value::Number(21.5)),
            s("d", "state", 1000, Value::Text("ON".into())),
            s("d", "motion", 2000, Value::Bool(true)),
            s("d", "x", 3000, Value::Null),
            s("e", "temp", 1500, Value::Number(-3.0)),
        ])
        .unwrap();
        b.insert(&[s("d", "temp", 4000, Value::Number(22.0))])
            .unwrap();

        // All value types survive a round trip.
        let recent = b.recent("d", i64::MAX, 10).unwrap();
        let keys: Vec<_> = recent.iter().map(|s| (s.key.as_str(), s.ts)).collect();
        assert_eq!(
            keys,
            vec![
                ("temp", 4000),
                ("x", 3000),
                ("motion", 2000),
                ("state", 1000),
                ("temp", 1000)
            ]
        );
        assert_eq!(recent[1].value, Value::Null);
        assert_eq!(recent[2].value, Value::Bool(true));
        // Up to a time (inclusive).
        let until: Vec<_> = b
            .recent("d", 2000, 10)
            .unwrap()
            .iter()
            .map(|s| s.ts)
            .collect();
        assert_eq!(until, vec![2000, 1000, 1000]);
        assert_eq!(recent[3].value, Value::Text("ON".into()));
        assert_eq!(b.recent("d", i64::MAX, 2).unwrap().len(), 2);

        // One key in a time range; both ends are included.
        let ts = |rows: Vec<Sample>| rows.into_iter().map(|s| s.ts).collect::<Vec<_>>();
        assert_eq!(
            ts(b.between("d", "temp", 0, i64::MAX, 10).unwrap()),
            vec![4000, 1000]
        );
        assert_eq!(
            ts(b.between("d", "temp", 1000, 4000, 10).unwrap()),
            vec![4000, 1000]
        );
        assert_eq!(
            ts(b.between("d", "temp", 1001, 4000, 10).unwrap()),
            vec![4000]
        );
        assert_eq!(ts(b.between("d", "temp", 0, 3999, 10).unwrap()), vec![1000]);
        assert_eq!(
            ts(b.between("d", "temp", 0, i64::MAX, 1).unwrap()),
            vec![4000]
        );
        assert!(b.between("d", "nope", 0, i64::MAX, 10).unwrap().is_empty());
        assert!(b.between("e", "state", 0, i64::MAX, 10).unwrap().is_empty());

        // The value in effect before a time.
        assert_eq!(b.before("d", "temp", 4000).unwrap().unwrap().ts, 1000);
        assert_eq!(
            b.before("d", "temp", 4001).unwrap().unwrap().value,
            Value::Number(22.0)
        );
        assert!(b.before("d", "temp", 1000).unwrap().is_none());
        assert!(b.before("d", "nope", i64::MAX).unwrap().is_none());

        // Keys with stats.
        let mut keys = b.keys("d").unwrap();
        keys.sort_by(|a, b| a.key.cmp(&b.key));
        let summary: Vec<_> = keys
            .iter()
            .map(|k| (k.key.as_str(), k.count, k.last_ts))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("motion", 1, 2000),
                ("state", 1, 1000),
                ("temp", 2, 4000),
                ("x", 1, 3000)
            ]
        );
        assert!(b.keys("nobody").unwrap().is_empty());
        assert_eq!(b.count("d").unwrap(), 5);
        assert_eq!(b.count("e").unwrap(), 1);

        // Latest per (device, key).
        let mut latest = b.latest().unwrap();
        latest.sort_by(|a, b| (&a.device_id, &a.key).cmp(&(&b.device_id, &b.key)));
        assert_eq!(latest.len(), 5);
        assert_eq!(latest[2], s("d", "temp", 4000, Value::Number(22.0)));

        b.prune(2000).unwrap();
        let keys: Vec<_> = b
            .recent("d", i64::MAX, 10)
            .unwrap()
            .into_iter()
            .map(|s| s.key)
            .collect();
        assert_eq!(keys, vec!["temp", "x", "motion"]);
        assert_eq!(b.count("e").unwrap(), 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stores_only_changes_and_survives_restart() {
        let storage = MemoryBackend::default();
        let mut h = History::new(Box::new(storage.clone()), None).unwrap();
        assert!(h.record("d", "temp", &Value::Number(21.0), 1000));
        assert!(!h.record("d", "temp", &Value::Number(21.0), 2000));
        assert!(h.record("d", "temp", &Value::Number(21.5), 3000));
        assert!(h.record("e", "temp", &Value::Number(21.5), 3000));
        h.flush();
        assert_eq!(h.count("d").unwrap(), 2);
        h.close();

        // A new History on the same storage knows the last values.
        let mut h = History::new(Box::new(storage), None).unwrap();
        assert!(!h.record("d", "temp", &Value::Number(21.5), 4000));
        assert!(h.record("d", "temp", &Value::Number(22.0), 5000));
        h.flush();
        let values: Vec<_> = h
            .recent("d", 10)
            .unwrap()
            .into_iter()
            .map(|s| s.value)
            .collect();
        assert_eq!(
            values,
            vec![
                Value::Number(22.0),
                Value::Number(21.5),
                Value::Number(21.0)
            ]
        );
        assert_eq!(h.error(), None);
        assert_eq!(h.backend_name(), "memory");
    }

    #[test]
    fn steady_trickle_is_written_within_a_second() {
        // A sample every 200 ms never lets the writer go idle; batches must
        // still be written about once a second, not only when 500 have queued.
        let storage = MemoryBackend::default();
        let mut h = History::new(Box::new(storage.clone()), None).unwrap();
        let mut probe = storage.clone();
        for i in 0..10 {
            h.record("d", "n", &Value::Number(i as f64), i);
            std::thread::sleep(Duration::from_millis(200));
        }
        // 2 s have passed: at least the first second's samples are stored.
        assert!(
            probe.count("d").unwrap() >= 4,
            "{}",
            probe.count("d").unwrap()
        );
    }

    #[test]
    fn retention_prunes_on_start() {
        let storage = MemoryBackend::default();
        let day = 24 * 3600 * 1000;
        let mut h = History::new(Box::new(storage.clone()), None).unwrap();
        h.record("d", "old", &Value::Number(1.0), now_ms() - 10 * day);
        h.record("d", "new", &Value::Number(2.0), now_ms());
        h.close();
        let h = History::new(Box::new(storage), Some(Duration::from_secs(7 * 24 * 3600))).unwrap();
        h.flush(); // the writer prunes before handling the flush
        let keys: Vec<_> = h
            .recent("d", 10)
            .unwrap()
            .into_iter()
            .map(|s| s.key)
            .collect();
        assert_eq!(keys, vec!["new"]);
    }

    #[test]
    fn open_follows_config() {
        let dir =
            std::env::temp_dir().join(format!("smarthome-history-open-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let none = HistoryConfig {
            backend: HistoryBackend::None,
            ..Default::default()
        };
        assert!(open(&none, &dir).unwrap().is_none());

        let sqlite = HistoryConfig {
            path: Some("data/h.db".into()),
            ..Default::default()
        };
        std::fs::create_dir_all(dir.join("data")).unwrap();
        let h = open(&sqlite, &dir).unwrap().unwrap();
        assert_eq!(h.backend_name(), "sqlite");
        assert!(dir.join("data/h.db").exists());
        drop(h);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
