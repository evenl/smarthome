//! The notification log: levels, and the file it is written to.
//!
//! The file has a line for each notification, and for each one ending or
//! being dismissed, so the daemon can read the log back when it starts:
//!
//! ```text
//! 2026-12-15 14:05:03.120 INFO  #42* Automation · Yttergang/Motion | Lys på
//! 2026-12-15 14:15:03.004 INFO  #42 ended
//! 2026-12-15 14:16:00.511 INFO  #42 dismissed
//! ```
//!
//! A `*` after the ID marks a notification about something that lasts (a
//! rule that is on, a low battery) and so can end.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Local, NaiveDateTime, TimeZone};
use serde::{Deserialize, Serialize};

use crate::protocol::Notification;

/// How important a log entry is, most important first.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Error,
    Warn,
    #[default]
    Info,
    Debug,
    Trace,
}

impl Level {
    pub const ALL: [Level; 5] = [
        Level::Error,
        Level::Warn,
        Level::Info,
        Level::Debug,
        Level::Trace,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Level::Error => "error",
            Level::Warn => "warn",
            Level::Info => "info",
            Level::Debug => "debug",
            Level::Trace => "trace",
        }
    }

    pub fn parse(text: &str) -> Option<Level> {
        Level::ALL
            .into_iter()
            .find(|l| l.name().eq_ignore_ascii_case(text.trim()))
    }

    /// The next level to show (one more detailed, then back to error).
    pub fn next(self) -> Level {
        let i = Level::ALL.iter().position(|l| *l == self).unwrap_or(0);
        Level::ALL[(i + 1) % Level::ALL.len()]
    }
}

/// The notification log file, rotated when it grows past `max_bytes` (the
/// old one is kept as `<file>.1`).
#[derive(Debug, Clone)]
pub struct LogFile {
    path: PathBuf,
    /// Entries less important than this aren't written.
    level: Level,
    max_bytes: u64,
    /// Whether a failure to write was reported (once is enough).
    failed: bool,
}

impl LogFile {
    pub fn new(path: PathBuf, level: Level, max_bytes: u64) -> Self {
        Self {
            path,
            level,
            max_bytes,
            failed: false,
        }
    }

    pub fn level(&self) -> Level {
        self.level
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn old_path(&self) -> PathBuf {
        let mut name = self.path.as_os_str().to_owned();
        name.push(".1");
        PathBuf::from(name)
    }

    /// Writes a new notification.
    pub fn added(&mut self, n: &Notification) {
        if n.level > self.level {
            return;
        }
        let text = format!("{} | {}", one_line(&n.source), one_line(&n.text));
        self.write(n.created, n.level, n.id, n.lasting, &text);
    }

    /// Writes that a notification ended.
    pub fn ended(&mut self, n: &Notification) {
        if n.level <= self.level {
            self.write(n.ended.unwrap_or(n.created), n.level, n.id, false, "ended");
        }
    }

    /// Writes that a notification was dismissed (or snoozed).
    pub fn dismissed(&mut self, n: &Notification, now: i64) {
        if n.level <= self.level {
            self.write(now, n.level, n.id, false, "dismissed");
        }
    }

    fn write(&mut self, at: i64, level: Level, id: u64, lasting: bool, rest: &str) {
        let line = format!(
            "{} {:<5} #{id}{} {rest}\n",
            timestamp(at),
            level.name().to_uppercase(),
            if lasting { "*" } else { "" }
        );
        if let Err(e) = self.append(&line) {
            if !self.failed {
                eprintln!(
                    "Can't write the notification log {}: {e}",
                    self.path.display()
                );
            }
            self.failed = true;
        } else {
            self.failed = false;
        }
    }

    fn append(&self, line: &str) -> std::io::Result<()> {
        if fs::metadata(&self.path).is_ok_and(|m| m.len() >= self.max_bytes) {
            fs::rename(&self.path, self.old_path())?;
        }
        if let Some(dir) = self.path.parent()
            && !dir.as_os_str().is_empty()
        {
            fs::create_dir_all(dir)?;
        }
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?
            .write_all(line.as_bytes())
    }

    /// The notifications in the log (the old file, then the current one)
    /// that weren't dismissed, oldest first, with when they ended.
    pub fn read_back(&self) -> Vec<Notification> {
        let mut found: Vec<Notification> = Vec::new();
        for path in [self.old_path(), self.path.clone()] {
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            for line in text.lines() {
                apply_line(line, &mut found);
            }
        }
        found
    }
}

/// Applies a line of the log file to the notifications read so far.
fn apply_line(line: &str, found: &mut Vec<Notification>) {
    let Some(entry) = parse_line(line) else {
        return;
    };
    match entry.rest {
        Rest::Added { source, text } => found.push(Notification {
            id: entry.id,
            created: entry.at,
            source,
            text,
            ended: None,
            level: entry.level,
            lasting: entry.lasting,
        }),
        Rest::Ended => {
            if let Some(n) = found.iter_mut().rev().find(|n| n.id == entry.id) {
                n.ended = Some(entry.at);
            }
        }
        Rest::Dismissed => found.retain(|n| n.id != entry.id),
    }
}

struct Entry {
    at: i64,
    level: Level,
    id: u64,
    lasting: bool,
    rest: Rest,
}

enum Rest {
    Added { source: String, text: String },
    Ended,
    Dismissed,
}

fn parse_line(line: &str) -> Option<Entry> {
    let mut rest = line.trim_end();
    let mut word = || {
        let trimmed = rest.trim_start();
        let (w, r) = trimmed.split_once(' ').unwrap_or((trimmed, ""));
        rest = r;
        w
    };
    let (date, time, level, id) = (word(), word(), word(), word());
    let at = NaiveDateTime::parse_from_str(&format!("{date} {time}"), "%Y-%m-%d %H:%M:%S%.3f")
        .ok()
        .and_then(|t| Local.from_local_datetime(&t).earliest())?
        .timestamp_millis();
    let level = Level::parse(level)?;
    let id = id.strip_prefix('#')?;
    let (id, lasting) = match id.strip_suffix('*') {
        Some(id) => (id, true),
        None => (id, false),
    };
    let id = id.parse().ok()?;
    let rest = match rest.trim_start() {
        "ended" => Rest::Ended,
        "dismissed" => Rest::Dismissed,
        other => {
            let (source, text) = other.split_once(" | ")?;
            Rest::Added {
                source: source.to_string(),
                text: text.to_string(),
            }
        }
    };
    Some(Entry {
        at,
        level,
        id,
        lasting,
        rest,
    })
}

/// "2026-12-15 14:05:03.120", in local time.
fn timestamp(ms: i64) -> String {
    DateTime::from_timestamp_millis(ms)
        .map(|t| {
            t.with_timezone(&Local)
                .format("%Y-%m-%d %H:%M:%S%.3f")
                .to_string()
        })
        .unwrap_or_default()
}

fn one_line(text: &str) -> String {
    text.replace(['\n', '\r'], " ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(id: u64, level: Level, lasting: bool, text: &str) -> Notification {
        Notification {
            id,
            created: 1_765_800_000_123,
            source: "Automation · Hall/Motion".into(),
            text: text.into(),
            ended: None,
            level,
            lasting,
        }
    }

    #[test]
    fn the_log_is_written_and_read_back() {
        let dir = std::env::temp_dir().join(format!("smarthome-log-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut log = LogFile::new(dir.join("notes.log"), Level::Debug, 1_000_000);
        let mut a = note(1, Level::Info, true, "Lys på | with a bar\nand a line");
        log.added(&a);
        log.added(&note(2, Level::Debug, false, "Lys turned on"));
        log.added(&note(3, Level::Trace, false, "not written"));
        log.added(&note(4, Level::Warn, false, "dismissed later"));
        a.ended = Some(a.created + 60_000);
        log.ended(&a);
        log.dismissed(&note(4, Level::Warn, false, ""), a.created + 70_000);
        let text = fs::read_to_string(dir.join("notes.log")).unwrap();
        assert!(
            text.lines()
                .next()
                .unwrap()
                .ends_with("INFO  #1* Automation · Hall/Motion | Lys på | with a bar and a line"),
            "{text}"
        );
        let back = log.read_back();
        let ids: Vec<_> = back.iter().map(|n| n.id).collect();
        assert_eq!(ids, [1, 2]);
        assert_eq!(back[0].text, "Lys på | with a bar and a line");
        assert_eq!(back[0].created, a.created);
        assert_eq!(back[0].ended, a.ended);
        assert!(back[0].lasting);
        assert_eq!(back[1].level, Level::Debug);
        // Past the size, the file is moved to .1, and both are read.
        let mut small = LogFile::new(dir.join("small.log"), Level::Info, 100);
        for i in 1..=3 {
            small.added(&note(
                i,
                Level::Info,
                false,
                "a fairly long text to fill it",
            ));
        }
        assert!(dir.join("small.log.1").exists());
        assert_eq!(small.read_back().len(), 3);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn levels_cycle_and_parse() {
        assert_eq!(Level::parse(" WARN "), Some(Level::Warn));
        assert_eq!(Level::parse("loud"), None);
        assert_eq!(Level::Trace.next(), Level::Error);
        assert!(Level::Error < Level::Debug);
    }
}
