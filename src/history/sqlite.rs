//! SQLite history backend: one local database file.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use rusqlite::{Connection, params};

use super::{Backend, KeyStats, Sample};
use crate::node::Value;

const SCHEMA: &str = "
    PRAGMA journal_mode = WAL;
    CREATE TABLE IF NOT EXISTS samples (
        device_id TEXT    NOT NULL,
        key       TEXT    NOT NULL,
        ts        INTEGER NOT NULL,  -- unix time in milliseconds
        vtype     TEXT    NOT NULL,  -- 'number' | 'bool' | 'text' | 'null'
        num       REAL,              -- number, or bool as 0/1
        txt       TEXT
    );
    CREATE INDEX IF NOT EXISTS samples_device_ts ON samples (device_id, ts);
    CREATE INDEX IF NOT EXISTS samples_device_key_ts ON samples (device_id, key, ts);
";

pub struct SqliteBackend {
    conn: Connection,
}

impl SqliteBackend {
    /// Opens or creates the database file.
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)
            .with_context(|| format!("could not open history database {}", path.display()))?;
        Self::with_connection(conn)
            .with_context(|| format!("could not set up history database {}", path.display()))
    }

    /// A private database that lives in memory (for tests).
    pub fn open_in_memory() -> Result<Self> {
        Self::with_connection(Connection::open_in_memory()?)
    }

    fn with_connection(conn: Connection) -> Result<Self> {
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.execute_batch(SCHEMA)?;
        Ok(Self { conn })
    }
}

fn sample(
    device_id: String,
    key: String,
    row: &rusqlite::Row<'_>,
    first: usize,
) -> rusqlite::Result<Sample> {
    Ok(Sample {
        device_id,
        key,
        ts: row.get(first)?,
        value: decode(
            &row.get::<_, String>(first + 1)?,
            row.get(first + 2)?,
            row.get(first + 3)?,
        ),
    })
}

impl Backend for SqliteBackend {
    fn name(&self) -> &'static str {
        "sqlite"
    }

    fn insert(&mut self, samples: &[Sample]) -> Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO samples (device_id, key, ts, vtype, num, txt)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?;
            for s in samples {
                let (vtype, num, txt) = encode(&s.value);
                stmt.execute(params![s.device_id, s.key, s.ts, vtype, num, txt])?;
            }
        }
        tx.commit().context("could not write history")?;
        Ok(())
    }

    fn latest(&mut self) -> Result<Vec<Sample>> {
        // SQLite takes the bare columns from the row with MAX(ts), and the
        // (device_id, key, ts) index makes this one pass.
        let mut stmt = self.conn.prepare(
            "SELECT device_id, key, MAX(ts), vtype, num, txt FROM samples
             GROUP BY device_id, key",
        )?;
        let rows = stmt.query_map([], |row| sample(row.get(0)?, row.get(1)?, row, 2))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    fn recent(&mut self, device_id: &str, until: i64, limit: usize) -> Result<Vec<Sample>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT key, ts, vtype, num, txt FROM samples
             WHERE device_id = ?1 AND ts <= ?2 ORDER BY ts DESC, rowid DESC LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![device_id, until, limit as i64], |row| {
            sample(device_id.to_string(), row.get(0)?, row, 1)
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    fn between(
        &mut self,
        device_id: &str,
        key: &str,
        from: i64,
        to: i64,
        limit: usize,
    ) -> Result<Vec<Sample>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT ts, vtype, num, txt FROM samples
             WHERE device_id = ?1 AND key = ?2 AND ts BETWEEN ?3 AND ?4
             ORDER BY ts DESC, rowid DESC LIMIT ?5",
        )?;
        let rows = stmt.query_map(params![device_id, key, from, to, limit as i64], |row| {
            sample(device_id.to_string(), key.to_string(), row, 0)
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    fn before(&mut self, device_id: &str, key: &str, before: i64) -> Result<Option<Sample>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT ts, vtype, num, txt FROM samples
             WHERE device_id = ?1 AND key = ?2 AND ts < ?3
             ORDER BY ts DESC, rowid DESC LIMIT 1",
        )?;
        let mut rows = stmt.query_map(params![device_id, key, before], |row| {
            sample(device_id.to_string(), key.to_string(), row, 0)
        })?;
        Ok(rows.next().transpose()?)
    }

    fn keys(&mut self, device_id: &str) -> Result<Vec<KeyStats>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT key, COUNT(*), MAX(ts) FROM samples WHERE device_id = ?1 GROUP BY key",
        )?;
        let rows = stmt.query_map([device_id], |row| {
            Ok(KeyStats {
                key: row.get(0)?,
                count: row.get::<_, i64>(1)? as u64,
                last_ts: row.get(2)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    fn count(&mut self, device_id: &str) -> Result<u64> {
        let n: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM samples WHERE device_id = ?1",
            [device_id],
            |row| row.get(0),
        )?;
        Ok(n as u64)
    }

    fn prune(&mut self, before_ts: i64) -> Result<()> {
        self.conn
            .execute("DELETE FROM samples WHERE ts < ?1", [before_ts])
            .context("could not delete old history")?;
        Ok(())
    }
}

fn encode(value: &Value) -> (&'static str, Option<f64>, Option<&str>) {
    match value {
        Value::Number(n) => ("number", Some(*n), None),
        Value::Bool(b) => ("bool", Some(if *b { 1.0 } else { 0.0 }), None),
        Value::Text(s) => ("text", None, Some(s)),
        Value::Null => ("null", None, None),
    }
}

fn decode(vtype: &str, num: Option<f64>, txt: Option<String>) -> Value {
    match (vtype, num, txt) {
        ("number", Some(n), _) => Value::Number(n),
        ("bool", Some(n), _) => Value::Bool(n != 0.0),
        ("text", _, Some(s)) => Value::Text(s),
        _ => Value::Null,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::{History, conformance};

    #[test]
    fn conforms() {
        conformance::run(Box::new(SqliteBackend::open_in_memory().unwrap()));
    }

    #[test]
    fn data_survives_reopening_the_file() {
        let dir = std::env::temp_dir().join(format!("smarthome-sqlite-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("history.db");

        let mut h = History::new(Box::new(SqliteBackend::open(&path).unwrap()), None).unwrap();
        h.record("d", "temp", &Value::Number(21.0), 1000);
        h.record("d", "state", &Value::Text("ON".into()), 1000);
        drop(h);

        let mut h = History::new(Box::new(SqliteBackend::open(&path).unwrap()), None).unwrap();
        assert!(!h.record("d", "temp", &Value::Number(21.0), 2000));
        assert_eq!(h.count("d").unwrap(), 2);
        drop(h);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
