//! Weather forecasts from MET Norway (the data behind yr.no), through its
//! Locationforecast 2.0 API: one device per configured place, whose values
//! are the weather now and in 1, 3, 6, 12 and 24 hours.
//!
//! MET Norway's terms (https://docs.api.met.no/doc/TermsOfService) are
//! followed: an identifying User-Agent with a contact, gzip, coordinates
//! with at most 4 decimals, no request before the reply's `Expires` (and at
//! most every 30 minutes, a few random minutes off the hour), and
//! `If-Modified-Since` so an unchanged forecast isn't sent again. A 403 or
//! 429 stops the requests for hours. The data is CC BY 4.0: the device's
//! details credit MET Norway.

use std::time::Duration;

use anyhow::{Result, bail};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::Value as Json;

use super::{NodeUpdate, Source, SourceCommand, SourceEvent, SourceSender};
use crate::node::{Protocol, Value};
use crate::protocol::ConnStatus;

const API: &str = "https://api.met.no/weatherapi/locationforecast/2.0/compact";
/// The fewest minutes between two requests (the terms: 30 for the Nordic
/// region).
const MIN_INTERVAL: Duration = Duration::from_secs(30 * 60);
/// After a 403 (refused, maybe blocked) or 429 (too many requests).
const REFUSED_WAIT: Duration = Duration::from_secs(6 * 3600);
const THROTTLED_WAIT: Duration = Duration::from_secs(3600);
/// How often the values are worked out again from the stored forecast.
const REFRESH: Duration = Duration::from_secs(5 * 60);
/// After other failures: doubling from the first, up to the last.
const RETRY_FIRST: Duration = Duration::from_secs(5 * 60);
const RETRY_MAX: Duration = Duration::from_secs(3600);
/// The hours ahead that get values of their own (`+3h.air_temperature`).
pub const HOURS_AHEAD: [i64; 5] = [1, 3, 6, 12, 24];

/// `[[source]] type = "metno"`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetnoConfig {
    /// Name of the source (default "metno"); also the device's ID:
    /// `metno:<name>`.
    pub name: Option<String>,
    /// An email address or website, sent in the User-Agent: MET Norway
    /// requires a way to reach whoever runs the program.
    pub contact: String,
    /// The place (degrees); default from `[home]`.
    pub latitude: Option<f64>,
    pub longitude: Option<f64>,
    /// Metres above the sea, for a more accurate temperature.
    pub altitude: Option<i32>,
}

impl MetnoConfig {
    pub fn validate(&self) -> Result<()> {
        let contact = self.contact.trim();
        if contact.is_empty() || !(contact.contains('@') || contact.contains('.')) {
            bail!(
                "contact must be an email address or a website: MET Norway requires one \
                 in every request"
            );
        }
        if contact.chars().any(|c| c.is_control()) {
            bail!("contact must be on one line");
        }
        match (self.latitude, self.longitude) {
            (Some(lat), Some(lon))
                if (-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lon) =>
            {
                Ok(())
            }
            (Some(_), Some(_)) => {
                bail!("latitude must be -90 to 90 and longitude -180 to 180 (degrees)")
            }
            _ => bail!("give it latitude and longitude, or set them in [home]"),
        }
    }

    /// The place from `[home]` where the entry doesn't give one.
    pub fn default_place(&mut self, home: Option<(f64, f64)>) {
        if let (None, None, Some((lat, lon))) = (self.latitude, self.longitude, home) {
            self.latitude = Some(lat);
            self.longitude = Some(lon);
        }
    }

    fn name(&self) -> &str {
        self.name.as_deref().unwrap_or("metno")
    }

    /// The request's address: coordinates with at most 4 decimals.
    pub fn url(&self) -> String {
        let four = |x: f64| {
            let text = format!("{:.4}", (x * 1e4).round() / 1e4);
            text.trim_end_matches('0').trim_end_matches('.').to_string()
        };
        let mut url = format!(
            "{API}?lat={}&lon={}",
            four(self.latitude.unwrap_or_default()),
            four(self.longitude.unwrap_or_default())
        );
        if let Some(altitude) = self.altitude {
            url.push_str(&format!("&altitude={altitude}"));
        }
        url
    }

    fn user_agent(&self) -> String {
        format!(
            "smarthome/{} {}",
            env!("CARGO_PKG_VERSION"),
            self.contact.trim()
        )
    }
}

pub struct MetnoSource {
    cfg: MetnoConfig,
}

impl MetnoSource {
    pub fn new(cfg: MetnoConfig) -> Self {
        Self { cfg }
    }
}

impl Source for MetnoSource {
    fn kind(&self) -> &'static str {
        "metno"
    }

    fn address(&self) -> String {
        format!(
            "api.met.no {}, {}",
            self.cfg.latitude.unwrap_or_default(),
            self.cfg.longitude.unwrap_or_default()
        )
    }

    fn start(
        self: Box<Self>,
        events: SourceSender,
        mut commands: tokio::sync::mpsc::UnboundedReceiver<SourceCommand>,
    ) {
        // A forecast can't be controlled.
        tokio::spawn(async move { while commands.recv().await.is_some() {} });
        tokio::spawn(run(self.cfg, events));
    }
}

/// What a request gave.
enum Fetched {
    New {
        body: String,
        last_modified: Option<String>,
        expires: Option<DateTime<Utc>>,
        deprecated: bool,
    },
    NotModified {
        expires: Option<DateTime<Utc>>,
    },
    /// A status that means: stop asking for this long.
    Stop(String, Duration),
    Failed(String),
}

async fn fetch(client: &reqwest::Client, url: &str, last_modified: Option<&str>) -> Fetched {
    let mut request = client.get(url);
    if let Some(lm) = last_modified {
        request = request.header(reqwest::header::IF_MODIFIED_SINCE, lm);
    }
    let response = match request.send().await {
        Ok(r) => r,
        Err(e) => return Fetched::Failed(format!("can't reach api.met.no: {e}")),
    };
    let header = |name: reqwest::header::HeaderName| {
        response
            .headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    };
    let expires = header(reqwest::header::EXPIRES)
        .and_then(|t| DateTime::parse_from_rfc2822(&t).ok())
        .map(|t| t.with_timezone(&Utc));
    let last_modified = header(reqwest::header::LAST_MODIFIED);
    let status = response.status().as_u16();
    match status {
        200 | 203 => match response.text().await {
            Ok(body) => Fetched::New {
                body,
                last_modified,
                expires,
                deprecated: status == 203,
            },
            Err(e) => Fetched::Failed(format!("reading the reply failed: {e}")),
        },
        304 => Fetched::NotModified { expires },
        403 => Fetched::Stop(
            "refused (403): check `contact`; MET Norway may have blocked this program".into(),
            REFUSED_WAIT,
        ),
        429 => Fetched::Stop("too many requests (429)".into(), THROTTLED_WAIT),
        422 => Fetched::Stop("this place isn't covered (422)".into(), REFUSED_WAIT),
        other => Fetched::Failed(format!("api.met.no answered {other}")),
    }
}

/// A few random minutes (1 to 5), so requests don't all come on the hour.
fn jitter() -> Duration {
    use std::hash::{BuildHasher, RandomState};
    let n = RandomState::new().hash_one(std::time::SystemTime::now());
    Duration::from_secs(60 + n % 240)
}

/// Asks for the forecast, as often as the terms allow, and reports it.
async fn run(cfg: MetnoConfig, events: SourceSender) {
    let client = match reqwest::Client::builder()
        .user_agent(cfg.user_agent())
        .timeout(Duration::from_secs(30))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            events
                .send(SourceEvent::Status(ConnStatus::Disconnected(format!(
                    "can't make an HTTP client: {e}"
                ))))
                .await;
            return;
        }
    };
    let url = cfg.url();
    let id = format!("metno:{}", cfg.name());
    let mut stored: Option<Json> = None;
    let mut last_modified: Option<String> = None;
    let mut retry = RETRY_FIRST;
    if !events
        .send(SourceEvent::Status(ConnStatus::Connecting))
        .await
    {
        return;
    }
    loop {
        let (status, wait) = match fetch(&client, &url, last_modified.as_deref()).await {
            Fetched::New {
                body,
                last_modified: lm,
                expires,
                deprecated,
            } => match serde_json::from_str::<Json>(&body) {
                Ok(json) if json.pointer("/properties/timeseries").is_some() => {
                    if deprecated {
                        eprintln!(
                            "api.met.no: this version of Locationforecast is deprecated (203)"
                        );
                    }
                    stored = Some(json);
                    last_modified = lm;
                    retry = RETRY_FIRST;
                    (ConnStatus::Connected, until(expires))
                }
                _ => {
                    retry = (retry * 2).min(RETRY_MAX);
                    (
                        ConnStatus::Disconnected(
                            "api.met.no sent a reply that isn't a forecast".into(),
                        ),
                        retry,
                    )
                }
            },
            Fetched::NotModified { expires } => {
                retry = RETRY_FIRST;
                (ConnStatus::Connected, until(expires))
            }
            Fetched::Stop(why, wait) => (ConnStatus::Disconnected(why), wait),
            Fetched::Failed(why) => {
                let wait = retry;
                retry = (retry * 2).min(RETRY_MAX);
                (ConnStatus::Disconnected(why), wait)
            }
        };
        if !events.send(SourceEvent::Status(status)).await {
            return;
        }
        // Until the next request, the stored forecast's values every few
        // minutes, so "now" moves on with the hour.
        let next = tokio::time::Instant::now() + wait + jitter();
        loop {
            if let Some(json) = &stored {
                let update = forecast_update(&id, cfg.name(), &url, json, Utc::now());
                if !events
                    .send(SourceEvent::Received(update.into_iter().collect()))
                    .await
                {
                    return;
                }
            }
            let now = tokio::time::Instant::now();
            if now >= next {
                break;
            }
            tokio::time::sleep_until(next.min(now + REFRESH)).await;
            if tokio::time::Instant::now() >= next {
                break;
            }
        }
    }
}

/// How long until the next request: until `expires`, at least 30 minutes.
fn until(expires: Option<DateTime<Utc>>) -> Duration {
    let left = expires
        .and_then(|t| (t - Utc::now()).to_std().ok())
        .unwrap_or_default();
    left.max(MIN_INTERVAL)
}

/// A forecast reply as the device's values, as of `now`.
pub fn forecast_update(
    id: &str,
    name: &str,
    origin: &str,
    json: &Json,
    now: DateTime<Utc>,
) -> Option<NodeUpdate> {
    let series: Vec<(DateTime<Utc>, &Json)> = json
        .pointer("/properties/timeseries")?
        .as_array()?
        .iter()
        .filter_map(|e| {
            let t = DateTime::parse_from_rfc3339(e.get("time")?.as_str()?).ok()?;
            Some((t.with_timezone(&Utc), e.get("data")?))
        })
        .collect();
    // "Now": the last time step that has begun (else the first).
    let at = series.iter().rposition(|(t, _)| *t <= now).unwrap_or(0);
    let (start, current) = *series.get(at)?;
    let mut update = NodeUpdate::new(id.to_string(), name.to_string(), Protocol::Metno);
    update.origin = Some(origin.to_string());
    update.online = Some(true);
    update.info = vec![
        ("vendor".into(), "MET Norway".into()),
        ("model".into(), "Locationforecast 2.0".into()),
        ("credit".into(), "Data from MET Norway (CC BY 4.0)".into()),
        (
            "licence".into(),
            "https://creativecommons.org/licenses/by/4.0/".into(),
        ),
    ];
    if let Some(updated) = json
        .pointer("/properties/meta/updated_at")
        .and_then(Json::as_str)
    {
        update
            .info
            .push(("forecast made".into(), updated.to_string()));
    }
    let number = |data: &Json, path: &str| data.pointer(path).and_then(Json::as_f64);
    let instant = |data: &Json, field: &str| number(data, &format!("/instant/details/{field}"));
    // The weather symbol and precipitation of the hour (else the 6 hours)
    // from a time step.
    let symbol = |data: &Json| {
        ["next_1_hours", "next_6_hours", "next_12_hours"]
            .iter()
            .find_map(|p| data.pointer(&format!("/{p}/summary/symbol_code"))?.as_str())
            .map(str::to_string)
    };
    let mut values: Vec<(String, Value)> = Vec::new();
    for field in [
        "air_temperature",
        "relative_humidity",
        "wind_speed",
        "wind_speed_of_gust",
        "wind_from_direction",
        "air_pressure_at_sea_level",
        "cloud_area_fraction",
    ] {
        if let Some(n) = instant(current, field) {
            values.push((field.into(), Value::Number(n)));
        }
    }
    if let Some(s) = symbol(current) {
        values.push(("symbol_code".into(), Value::Text(s)));
    }
    if let Some(p) = number(current, "/next_1_hours/details/precipitation_amount") {
        values.push(("precipitation".into(), Value::Number(p)));
    }
    // The next 6 hours: from their summary, else from the hourly steps.
    let next: Vec<&Json> = series[at..]
        .iter()
        .filter(|(t, _)| *t > start && *t <= start + chrono::Duration::hours(6))
        .map(|(_, d)| *d)
        .collect();
    let temps: Vec<f64> = std::iter::once(current)
        .chain(next.iter().copied())
        .filter_map(|d| instant(d, "air_temperature"))
        .collect();
    let min = number(current, "/next_6_hours/details/air_temperature_min")
        .or_else(|| temps.iter().copied().reduce(f64::min));
    let max = number(current, "/next_6_hours/details/air_temperature_max")
        .or_else(|| temps.iter().copied().reduce(f64::max));
    if let Some(min) = min {
        values.push(("next_6h.air_temperature_min".into(), Value::Number(min)));
    }
    if let Some(max) = max {
        values.push(("next_6h.air_temperature_max".into(), Value::Number(max)));
    }
    if let Some(p) = number(current, "/next_6_hours/details/precipitation_amount") {
        values.push(("next_6h.precipitation".into(), Value::Number(p)));
    }
    // Hours ahead: the time step that hour, else the nearest after it.
    for hours in HOURS_AHEAD {
        let when = start + chrono::Duration::hours(hours);
        let Some((_, data)) = series[at..].iter().find(|(t, _)| *t >= when) else {
            continue;
        };
        let key = |field: &str| format!("+{hours}h.{field}");
        for field in ["air_temperature", "wind_speed"] {
            if let Some(n) = instant(data, field) {
                values.push((key(field), Value::Number(n)));
            }
        }
        if let Some(s) = symbol(data) {
            values.push((key("symbol_code"), Value::Text(s)));
        }
        if let Some(p) = number(data, "/next_1_hours/details/precipitation_amount") {
            values.push((key("precipitation"), Value::Number(p)));
        }
    }
    update.values = values;
    Some(update)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(contact: &str) -> MetnoConfig {
        MetnoConfig {
            name: Some("weather".into()),
            contact: contact.into(),
            latitude: Some(59.913_868),
            longitude: Some(10.752_245),
            altitude: Some(23),
        }
    }

    #[test]
    fn the_request_follows_the_terms() {
        let c = config("me@example.com");
        assert!(c.validate().is_ok());
        assert_eq!(
            c.url(),
            "https://api.met.no/weatherapi/locationforecast/2.0/compact?lat=59.9139&lon=10.7522&altitude=23"
        );
        assert!(c.user_agent().starts_with("smarthome/"));
        assert!(c.user_agent().ends_with(" me@example.com"));
        assert!(
            config("")
                .validate()
                .unwrap_err()
                .to_string()
                .contains("contact")
        );
        assert!(config("someone").validate().is_err());
        assert!(config("example.com").validate().is_ok());
        let mut c = config("me@example.com");
        c.latitude = None;
        c.longitude = None;
        assert!(c.validate().unwrap_err().to_string().contains("[home]"));
        c.default_place(Some((60.0, 11.0)));
        assert!(c.validate().is_ok());
        assert_eq!(c.latitude, Some(60.0));
        assert!(until(None) >= MIN_INTERVAL);
        let j = jitter();
        assert!(j >= Duration::from_secs(60) && j < Duration::from_secs(300));
    }

    /// A shortened reply, in the format of the API's documentation.
    fn sample() -> Json {
        let hour = |h: i64, temp: f64, symbol: &str, rain: f64| {
            serde_json::json!({
                "time": (DateTime::parse_from_rfc3339("2026-12-30T12:00:00Z").unwrap()
                    + chrono::Duration::hours(h)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                "data": {
                    "instant": { "details": {
                        "air_temperature": temp, "relative_humidity": 81.5, "wind_speed": 3.2,
                        "wind_from_direction": 200.0, "air_pressure_at_sea_level": 1012.3,
                        "cloud_area_fraction": 90.0 } },
                    "next_1_hours": { "summary": { "symbol_code": symbol },
                                      "details": { "precipitation_amount": rain } },
                    "next_6_hours": { "summary": { "symbol_code": "rain" },
                                      "details": { "precipitation_amount": 4.2 } }
                }
            })
        };
        let mut series: Vec<Json> = (0..20)
            .map(|h| {
                hour(
                    h,
                    -2.0 + h as f64 * 0.5,
                    if h < 2 { "cloudy" } else { "lightrain" },
                    0.1 * h as f64,
                )
            })
            .collect();
        // Later steps are 6-hourly, without next_1_hours.
        series.push(serde_json::json!({
            "time": "2026-12-31T18:00:00Z",
            "data": { "instant": { "details": { "air_temperature": 1.0 } },
                      "next_6_hours": { "summary": { "symbol_code": "snow" } } }
        }));
        serde_json::json!({
            "type": "Feature",
            "properties": { "meta": { "updated_at": "2026-12-30T11:20:00Z" }, "timeseries": series }
        })
    }

    #[test]
    fn a_forecast_becomes_the_values_of_now_and_ahead() {
        let now = DateTime::parse_from_rfc3339("2026-12-30T13:25:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let u = forecast_update("metno:weather", "weather", "url", &sample(), now).unwrap();
        assert_eq!(u.id, "metno:weather");
        assert_eq!(u.protocol, Protocol::Metno);
        assert!(
            u.info
                .contains(&("credit".into(), "Data from MET Norway (CC BY 4.0)".into()))
        );
        let get = |k: &str| {
            u.values
                .iter()
                .find(|(key, _)| key == k)
                .map(|(_, v)| v.clone())
        };
        // 13:25 is in the 13:00 step (h = 1).
        assert_eq!(get("air_temperature"), Some(Value::Number(-1.5)));
        assert_eq!(get("symbol_code"), Some(Value::Text("cloudy".into())));
        assert_eq!(get("precipitation"), Some(Value::Number(0.1)));
        assert_eq!(get("relative_humidity"), Some(Value::Number(81.5)));
        assert_eq!(
            get("+1h.symbol_code"),
            Some(Value::Text("lightrain".into()))
        );
        assert_eq!(get("+3h.air_temperature"), Some(Value::Number(0.0)));
        assert_eq!(get("next_6h.precipitation"), Some(Value::Number(4.2)));
        assert_eq!(
            get("next_6h.air_temperature_min"),
            Some(Value::Number(-1.5))
        );
        assert_eq!(get("next_6h.air_temperature_max"), Some(Value::Number(1.5)));
        // 24 h ahead is past the hourly steps: the next 6-hourly one.
        assert_eq!(get("+24h.air_temperature"), Some(Value::Number(1.0)));
        assert_eq!(get("+24h.symbol_code"), Some(Value::Text("snow".into())));
        assert_eq!(get("+24h.precipitation"), None);
        // Before the first step: the first.
        let early = DateTime::parse_from_rfc3339("2026-12-30T08:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let u = forecast_update("metno:weather", "weather", "url", &sample(), early).unwrap();
        assert!(
            u.values
                .contains(&("air_temperature".into(), Value::Number(-2.0)))
        );
        assert!(forecast_update("x", "x", "u", &serde_json::json!({}), now).is_none());
    }

    /// A local server answering each request with the next reply, and
    /// what it was asked.
    async fn serve(replies: Vec<String>) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/compact?lat=1&lon=2",
            listener.local_addr().unwrap()
        );
        let task = tokio::spawn(async move {
            let mut asked = Vec::new();
            for reply in replies {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = vec![0; 4096];
                let n = socket.read(&mut request).await.unwrap();
                asked.push(String::from_utf8_lossy(&request[..n]).to_lowercase());
                socket.write_all(reply.as_bytes()).await.unwrap();
            }
            asked
        });
        (url, task)
    }

    fn reply(status: &str, headers: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\nconnection: close\r\ncontent-length: {}\r\n{headers}\r\n{body}",
            body.len()
        )
    }

    #[tokio::test]
    async fn requests_identify_themselves_and_ask_only_for_changes() {
        let body = sample().to_string();
        let (url, server) = serve(vec![
            reply(
                "200 OK",
                "last-modified: Wed, 30 Dec 2026 11:20:00 GMT\r\nexpires: Wed, 30 Dec 2026 12:01:00 GMT\r\n",
                &body,
            ),
            reply("304 Not Modified", "expires: Wed, 30 Dec 2026 12:31:00 GMT\r\n", ""),
            reply("429 Too Many Requests", "", ""),
            reply("403 Forbidden", "", ""),
        ])
        .await;
        let cfg = config("me@example.com");
        let client = reqwest::Client::builder()
            .user_agent(cfg.user_agent())
            .build()
            .unwrap();

        let Fetched::New {
            body: got,
            last_modified,
            expires,
            deprecated,
        } = fetch(&client, &url, None).await
        else {
            panic!("not new");
        };
        assert_eq!(got, body);
        assert!(!deprecated);
        assert_eq!(
            last_modified.as_deref(),
            Some("Wed, 30 Dec 2026 11:20:00 GMT")
        );
        assert_eq!(expires.unwrap().to_rfc3339(), "2026-12-30T12:01:00+00:00");
        assert!(matches!(
            fetch(&client, &url, last_modified.as_deref()).await,
            Fetched::NotModified { expires: Some(_) }
        ));
        assert!(matches!(
            fetch(&client, &url, None).await,
            Fetched::Stop(_, THROTTLED_WAIT)
        ));
        let Fetched::Stop(why, REFUSED_WAIT) = fetch(&client, &url, None).await else {
            panic!("not stopped");
        };
        assert!(why.contains("contact"));

        let asked = server.await.unwrap();
        assert!(asked[0].contains("user-agent: smarthome/"));
        assert!(asked[0].contains(" me@example.com\r\n"));
        assert!(asked[0].contains("accept-encoding: gzip"));
        assert!(!asked[0].contains("if-modified-since"));
        assert!(asked[1].contains("if-modified-since: wed, 30 dec 2026 11:20:00 gmt"));
    }
}
