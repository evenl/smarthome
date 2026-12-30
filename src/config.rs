//! Loading of the user's `smarthome.toml`.

use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::log::Level;
use crate::source::SourceConfig;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Where device data comes from; see `crate::source`.
    #[serde(default, rename = "source")]
    sources: Vec<SourceConfig>,
    #[serde(default)]
    pub history: HistoryConfig,
    #[serde(default)]
    pub daemon: DaemonConfig,
    #[serde(default)]
    pub log: LogConfig,
    /// Where home is, for sunrise and sunset in automations.
    pub home: Option<HomeConfig>,
    #[serde(default)]
    pub monitors: MonitorsConfig,
    /// `[web]`: the web frontend (`smarthome-web`).
    #[serde(default)]
    pub web: WebConfig,
}

/// `[web]`: where `smarthome-web` listens, and the password to log in.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebConfig {
    /// Address and port, e.g. `0.0.0.0:8080` (all interfaces) or
    /// `127.0.0.1:8080` (this machine only).
    #[serde(default = "default_web_listen")]
    pub listen: String,
    /// The password's Argon2 hash, from `smarthome-web --hash-password`.
    pub password_hash: Option<String>,
}

impl Default for WebConfig {
    fn default() -> Self {
        Self {
            listen: default_web_listen(),
            password_hash: None,
        }
    }
}

fn default_web_listen() -> String {
    "0.0.0.0:8080".into()
}

/// `[monitors]`: the monitors (off unless turned on).
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MonitorsConfig {
    #[serde(default)]
    pub enabled: bool,
}

/// `[home]`: where the house is (degrees; north and east positive).
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HomeConfig {
    pub latitude: f64,
    pub longitude: f64,
}

/// The notification log: `[log]`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LogConfig {
    /// The log file, relative to the config file; "" writes none.
    #[serde(default = "default_log_file")]
    pub file: std::path::PathBuf,
    /// The least important entries written to the file.
    #[serde(default = "default_file_level")]
    pub file_level: Level,
    /// The least important notifications the main menu shows until levels
    /// are chosen in its filter (`f`).
    #[serde(default)]
    pub window_level: Level,
    /// The file is moved to `<file>.1` when it is this big.
    #[serde(default = "default_max_size_mb")]
    pub max_size_mb: u64,
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            file: default_log_file(),
            file_level: default_file_level(),
            window_level: Level::Info,
            max_size_mb: default_max_size_mb(),
        }
    }
}

impl LogConfig {
    /// The log file, if one is written; relative to `dir`, the config
    /// file's folder.
    pub fn file_path(&self, dir: &Path) -> Option<std::path::PathBuf> {
        (!self.file.as_os_str().is_empty()).then(|| dir.join(&self.file))
    }
}

fn default_log_file() -> std::path::PathBuf {
    "notifications.log".into()
}

fn default_file_level() -> Level {
    Level::Debug
}

fn default_max_size_mb() -> u64 {
    10
}

/// Where the daemon listens for frontends.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DaemonConfig {
    /// Unix socket path, relative to the config file (default smarthome.sock).
    pub socket: Option<std::path::PathBuf>,
}

impl DaemonConfig {
    /// The socket path; relative paths are relative to `dir`, the config file's folder.
    pub fn socket_path(&self, dir: &Path) -> std::path::PathBuf {
        dir.join(
            self.socket
                .as_deref()
                .unwrap_or(Path::new("smarthome.sock")),
        )
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HistoryConfig {
    /// Where value changes are stored.
    #[serde(default)]
    pub backend: HistoryBackend,
    /// sqlite: the database file, relative to the config file (default history.db).
    pub path: Option<std::path::PathBuf>,
    /// Delete value changes older than this many days. Not set: keep everything.
    pub retention_days: Option<u32>,
}

/// History storage backends; see `crate::history`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HistoryBackend {
    /// A local SQLite file.
    #[default]
    Sqlite,
    /// Don't store history.
    None,
}

impl HistoryConfig {
    pub fn retention(&self) -> Option<std::time::Duration> {
        self.retention_days
            .map(|d| std::time::Duration::from_secs(u64::from(d) * 24 * 3600))
    }
}

impl Config {
    pub fn parse(text: &str) -> Result<Self> {
        let mut cfg: Config = toml::from_str(text)?;
        let home = cfg.home.as_ref().map(|h| (h.latitude, h.longitude));
        for source in &mut cfg.sources {
            if let SourceConfig::Metno(c) = source {
                c.default_place(home);
            }
        }
        if cfg.sources.is_empty() {
            bail!("no data source configured; add a [[source]] (see smarthome.example.toml)");
        }
        if let Some(home) = &cfg.home
            && !((-90.0..=90.0).contains(&home.latitude)
                && (-180.0..=180.0).contains(&home.longitude))
        {
            bail!("[home]: latitude must be -90 to 90 and longitude -180 to 180 (degrees)");
        }
        let mut names = std::collections::HashSet::new();
        for (i, source) in cfg.sources.iter().enumerate() {
            let name = cfg.source_name(i);
            source
                .validate()
                .with_context(|| format!("source \"{name}\""))?;
            if !names.insert(name.clone()) {
                bail!("two sources are named \"{name}\"; give them different `name`s");
            }
        }
        Ok(cfg)
    }

    pub fn sources(&self) -> &[SourceConfig] {
        &self.sources
    }

    /// The source's name: its `name`, or its kind (e.g. "mqtt").
    pub fn source_name(&self, i: usize) -> String {
        let source = &self.sources[i];
        source.name().unwrap_or(source.kind()).to_string()
    }

    pub fn load(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path).with_context(|| {
            format!(
                "could not read config file {} (copy smarthome.example.toml to smarthome.toml and edit it)",
                path.display()
            )
        })?;
        Self::parse(&text).with_context(|| format!("invalid config file {}", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::mqtt::MqttConfig;

    #[test]
    fn minimal_config_uses_defaults() {
        let cfg = Config::parse("[[source]]\ntype = \"mqtt\"\nhost = \"broker.local\"\n").unwrap();
        let mqtt = mqtt(&cfg);
        assert_eq!(mqtt.port, 1883);
        assert_eq!(mqtt.client_id, None);
        assert!(mqtt.username.is_none());
        assert_eq!(mqtt.zigbee2mqtt_base, "zigbee2mqtt");
        assert_eq!(cfg.source_name(0), "mqtt");
        assert!(cfg.history.retention().is_none());
        assert_eq!(cfg.history.backend, HistoryBackend::Sqlite);
        assert_eq!(
            cfg.daemon.socket_path(Path::new("/etc/sh")),
            Path::new("/etc/sh/smarthome.sock")
        );
    }

    #[test]
    fn credentials_are_read() {
        let cfg = Config::parse(
            "[[source]]\ntype = \"mqtt\"\nhost = \"h\"\nport = 1884\nusername = \"u\"\npassword = \"p\"\n",
        )
        .unwrap();
        assert_eq!(mqtt(&cfg).port, 1884);
        assert_eq!(mqtt(&cfg).username.as_deref(), Some("u"));
        assert_eq!(mqtt(&cfg).password.as_deref(), Some("p"));
    }

    fn mqtt(cfg: &Config) -> &MqttConfig {
        match &cfg.sources()[0] {
            SourceConfig::Mqtt(m) => m,
            other => panic!("not MQTT: {other:?}"),
        }
    }

    #[test]
    fn sources_need_unique_names() {
        let two = "[[source]]\ntype = \"mqtt\"\nhost = \"a\"\n[[source]]\ntype = \"mqtt\"\nhost = \"b\"\n";
        assert!(
            Config::parse(two)
                .unwrap_err()
                .to_string()
                .contains("named")
        );
        let named = format!("{two}name = \"garage\"\n");
        let cfg = Config::parse(&named).unwrap();
        assert_eq!(
            (cfg.source_name(0), cfg.source_name(1)),
            ("mqtt".into(), "garage".into())
        );
        assert!(
            Config::parse("[history]\n")
                .unwrap_err()
                .to_string()
                .contains("no data source")
        );
        assert!(Config::parse("[[source]]\ntype = \"carrier-pigeon\"\n").is_err());
        let bad = "[[source]]\ntype = \"mqtt\"\nhost = \"h\"\npassword = \"p\"\n";
        assert!(format!("{:#}", Config::parse(bad).unwrap_err()).contains("source \"mqtt\""));
    }

    #[test]
    fn password_without_username_is_rejected() {
        assert!(
            Config::parse("[[source]]\ntype = \"mqtt\"\nhost = \"h\"\npassword = \"p\"\n").is_err()
        );
    }

    #[test]
    fn history_backend_is_selectable() {
        let cfg = Config::parse(
            "[[source]]\ntype = \"mqtt\"\nhost = \"h\"\n[history]\nbackend = \"none\"\nretention_days = 30\n",
        )
        .unwrap();
        assert_eq!(cfg.history.backend, HistoryBackend::None);
        assert_eq!(cfg.history.retention().unwrap().as_secs(), 30 * 24 * 3600);
        assert!(
            Config::parse(
                "[[source]]\ntype = \"mqtt\"\nhost = \"h\"\n[history]\nbackend = \"mongo\"\n"
            )
            .is_err()
        );
    }

    #[test]
    fn the_log_is_configurable() {
        let c = Config::parse("[[source]]\ntype = \"mqtt\"\nhost = \"h\"\n").unwrap();
        let dir = Path::new("/etc/sh");
        assert_eq!(c.log.file_path(dir), Some(dir.join("notifications.log")));
        assert_eq!(c.log.file_level, Level::Debug);
        assert_eq!(c.log.window_level, Level::Info);
        let c = Config::parse(
            "[[source]]\ntype = \"mqtt\"\nhost = \"h\"\n[log]\nfile = \"/var/log/sh.log\"\nfile_level = \"trace\"\nwindow_level = \"warn\"\nmax_size_mb = 2\n",
        )
        .unwrap();
        assert_eq!(c.log.file_path(dir), Some("/var/log/sh.log".into()));
        assert_eq!(c.log.file_level, Level::Trace);
        assert_eq!(c.log.window_level, Level::Warn);
        assert_eq!(c.log.max_size_mb, 2);
        let c = Config::parse("[[source]]\ntype = \"mqtt\"\nhost = \"h\"\n[log]\nfile = \"\"\n")
            .unwrap();
        assert_eq!(c.log.file_path(dir), None);
        assert!(
            Config::parse(
                "[[source]]\ntype = \"mqtt\"\nhost = \"h\"\n[log]\nfile_level = \"loud\"\n"
            )
            .is_err()
        );
    }

    #[test]
    fn the_web_frontend_is_configured_in_web() {
        let c = Config::parse("[[source]]\ntype = \"mqtt\"\nhost = \"h\"\n").unwrap();
        assert_eq!(c.web.listen, "0.0.0.0:8080");
        assert_eq!(c.web.password_hash, None);
        let c = Config::parse(
            "[[source]]\ntype = \"mqtt\"\nhost = \"h\"\n[web]\nlisten = \"127.0.0.1:9000\"\npassword_hash = \"$argon2id$x\"\n",
        )
        .unwrap();
        assert_eq!(c.web.listen, "127.0.0.1:9000");
        assert_eq!(c.web.password_hash.as_deref(), Some("$argon2id$x"));
    }

    #[test]
    fn monitors_are_off_unless_turned_on() {
        assert!(
            !Config::parse("[[source]]\ntype = \"mqtt\"\nhost = \"h\"\n")
                .unwrap()
                .monitors
                .enabled
        );
        let c = Config::parse(
            "[[source]]\ntype = \"mqtt\"\nhost = \"h\"\n[monitors]\nenabled = true\n",
        )
        .unwrap();
        assert!(c.monitors.enabled);
    }

    #[test]
    fn home_is_optional_and_checked() {
        assert_eq!(
            Config::parse("[[source]]\ntype = \"mqtt\"\nhost = \"h\"\n")
                .unwrap()
                .home,
            None
        );
        let c = Config::parse("[[source]]\ntype = \"mqtt\"\nhost = \"h\"\n[home]\nlatitude = 59.9\nlongitude = 10.7\n")
            .unwrap();
        assert_eq!(
            c.home,
            Some(HomeConfig {
                latitude: 59.9,
                longitude: 10.7
            })
        );
        assert!(
            Config::parse("[[source]]\ntype = \"mqtt\"\nhost = \"h\"\n[home]\nlatitude = 159.9\nlongitude = 10.7\n")
                .is_err()
        );
    }

    #[test]
    fn unknown_fields_are_rejected() {
        assert!(
            Config::parse("[[source]]\ntype = \"mqtt\"\nhost = \"h\"\nusrname = \"u\"\n").is_err()
        );
        assert!(
            Config::parse("[[source]]\ntype = \"mqtt\"\nhost = \"h\"\nusrname = \"u\"\n").is_err()
        );
    }

    #[test]
    fn example_config_parses() {
        let text = include_str!("../smarthome.example.toml");
        Config::parse(text).unwrap();
    }
}
