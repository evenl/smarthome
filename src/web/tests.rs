//! The web server against a hub in this process: login, the pages, and
//! the WebSocket relaying the daemon's protocol.

use super::*;
use futures::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite;

const PASSWORD: &str = "correct horse";

/// A hub with one lamp in My devices, and a web server for it on a free
/// port. Returns the server's address.
async fn server() -> (std::net::SocketAddr, daemon::Handle) {
    let mut hub = crate::hub::tests::hub();
    hub.mqtt(
        "zigbee2mqtt/bridge/devices",
        br#"[{"type":"Router","friendly_name":"hall_lamp",
              "definition":{"vendor":"Philips","model":"8718696449691"}}]"#,
    );
    hub.mqtt(
        "zigbee2mqtt/hall_lamp",
        br#"{"state":"OFF","brightness":10}"#,
    );
    hub.request(crate::protocol::Request::AddDevice {
        id: "z2m:hall_lamp".into(),
        name: "Lamp".into(),
        location: None,
    })
    .unwrap();
    let (_tx, rx) = tokio::sync::mpsc::channel(1);
    let handle = daemon::start(hub, rx, vec![]);
    let hash = hash_password(PASSWORD).unwrap();
    let web = Web::new(Daemon::InProcess(handle.clone()), &hash)
        .unwrap()
        .with_images(test_images());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, web.service()).await });
    (addr, handle)
}

/// A folder of images for the tests: `weather/sun.svg`, and a secret next
/// to the folder.
fn test_images() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("smarthome-web-images-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("images/weather")).unwrap();
    std::fs::write(dir.join("images/weather/sun.svg"), "<svg>sun</svg>").unwrap();
    std::fs::write(dir.join("secret.toml"), "password = 1").unwrap();
    dir.join("images")
}

/// A raw HTTP/1.1 request; returns the status line, headers and body.
async fn http(addr: std::net::SocketAddr, request: &str) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    response
}

async fn get(addr: std::net::SocketAddr, path: &str, cookie: Option<&str>) -> String {
    let cookie = cookie.map_or(String::new(), |c| format!("Cookie: {c}\r\n"));
    http(
        addr,
        &format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\n{cookie}Connection: close\r\n\r\n"),
    )
    .await
}

/// Logs in; returns the session cookie (`name=token`).
async fn login(addr: std::net::SocketAddr, password: &str) -> Option<String> {
    let body = format!("password={}", password.replace(' ', "+"));
    let response = http(
        addr,
        &format!(
            "POST /login HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/x-www-form-urlencoded\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ),
    )
    .await;
    response
        .lines()
        .find_map(|l| l.strip_prefix("set-cookie: "))
        .and_then(|c| c.split(';').next())
        .map(str::to_string)
}

#[test]
fn passwords_are_hashed_and_checked() {
    let hash = hash_password("secret").unwrap();
    assert!(hash.starts_with("$argon2id$"));
    assert!(verify_password(&hash, "secret"));
    assert!(!verify_password(&hash, "Secret"));
    assert!(hash_password("").is_err());
    assert!(Web::new(Daemon::Socket("x".into()), "not a hash").is_err());
}

#[test]
fn cross_site_websockets_are_refused() {
    let headers = |origin: Option<&str>| {
        let mut h = HeaderMap::new();
        h.insert(header::HOST, "192.168.86.21:8080".parse().unwrap());
        if let Some(o) = origin {
            h.insert(header::ORIGIN, o.parse().unwrap());
        }
        h
    };
    assert!(same_origin(&headers(Some("http://192.168.86.21:8080"))));
    assert!(same_origin(&headers(None)));
    assert!(!same_origin(&headers(Some("http://evil.example"))));
}

#[tokio::test]
async fn the_app_needs_a_login() {
    let (addr, _hub) = server().await;
    let page = get(addr, "/", None).await;
    assert!(page.starts_with("HTTP/1.1 303"), "{page}");
    assert!(page.contains("location: /login"));
    assert!(get(addr, "/app.js", None).await.starts_with("HTTP/1.1 401"));
    assert!(
        get(addr, "/login", None)
            .await
            .contains("type=\"password\"")
    );

    assert_eq!(login(addr, "wrong").await, None);
    let cookie = login(addr, PASSWORD).await.expect("a session cookie");
    assert!(cookie.starts_with("smarthome_session="));
    let page = get(addr, "/", Some(&cookie)).await;
    assert!(page.starts_with("HTTP/1.1 200"), "{page}");
    assert!(page.contains("/app.js"));
    let script = get(addr, "/app.js", Some(&cookie)).await;
    assert!(script.contains("text/javascript"));
    assert!(
        get(addr, "/", Some("smarthome_session=made-up"))
            .await
            .starts_with("HTTP/1.1 303")
    );
}

#[tokio::test]
async fn the_websocket_relays_the_daemon() {
    let (addr, _hub) = server().await;
    let url = format!("ws://{addr}/ws");
    // Without a login: refused.
    assert!(tokio_tungstenite::connect_async(&url).await.is_err());

    let cookie = login(addr, PASSWORD).await.unwrap();
    let mut request = tungstenite::client::IntoClientRequest::into_client_request(&url).unwrap();
    request
        .headers_mut()
        .insert("Cookie", cookie.parse().unwrap());
    let (mut ws, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    assert_eq!(read_until(&mut ws, |_| true).await["type"], "connected");

    ws.send(tungstenite::Message::Text(
        r#"{"id":1,"request":"Snapshot"}"#.into(),
    ))
    .await
    .unwrap();
    let reply = read_until(&mut ws, |m| m["msg"]["Reply"]["id"] == 1).await;
    let snapshot = &reply["msg"]["Reply"]["result"]["Ok"]["Snapshot"];
    assert_eq!(snapshot["devices"][0]["friendly_name"], "Lamp");
    assert_eq!(snapshot["nodes"][0]["properties"]["state"]["value"], "OFF");

    // A request: renaming, which comes back as an event and a reply.
    ws.send(tungstenite::Message::Text(
        r#"{"id":2,"request":{"RenameDevice":{"id":"z2m:hall_lamp","name":"Hall lamp"}}}"#.into(),
    ))
    .await
    .unwrap();
    let event = read_until(&mut ws, |m| {
        m["msg"]["Event"]["event"]["Devices"].is_array()
    })
    .await;
    assert_eq!(
        event["msg"]["Event"]["event"]["Devices"][0]["friendly_name"],
        "Hall lamp"
    );

    // Changes by hand are logged with the browser's address, whatever the
    // browser says it is.
    ws.send(tungstenite::Message::Text(
        r#"{"id":3,"request":{"PauseAutomations":{"paused":true}},"from":"TUI pts/9"}"#.into(),
    ))
    .await
    .unwrap();
    let event = read_until(&mut ws, |m| {
        m["msg"]["Event"]["event"]["Notifications"].is_array()
    })
    .await;
    let notes = event["msg"]["Event"]["event"]["Notifications"]
        .as_array()
        .unwrap();
    assert!(
        notes
            .iter()
            .any(|n| n["source"] == "Automations · web 127.0.0.1"),
        "{notes:?}"
    );

    // Something that isn't a request: an error, and the socket stays.
    ws.send(tungstenite::Message::Text("nonsense".into()))
        .await
        .unwrap();
    let error = read_until(&mut ws, |m| m["type"] == "error").await;
    assert!(error["error"].is_string());
}

async fn read_until<S>(
    ws: &mut tokio_tungstenite::WebSocketStream<S>,
    wanted: impl Fn(&serde_json::Value) -> bool,
) -> serde_json::Value
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("a message in time")
            .unwrap()
            .unwrap();
        if let tungstenite::Message::Text(text) = msg {
            let value: serde_json::Value = serde_json::from_str(&text).unwrap();
            if wanted(&value) {
                return value;
            }
        }
    }
}

#[tokio::test]
async fn images_are_served_from_their_folder_only() {
    let (addr, _handle) = server().await;
    let path = "/images/weather/sun.svg";
    assert!(get(addr, path, None).await.starts_with("HTTP/1.1 401"));
    let cookie = login(addr, PASSWORD).await.unwrap();
    let r = get(addr, path, Some(&cookie)).await;
    assert!(r.starts_with("HTTP/1.1 200"), "{r}");
    let lower = r.to_lowercase();
    assert!(lower.contains("content-type: image/svg+xml"));
    assert!(lower.contains("content-security-policy: default-src 'none'"));
    assert!(lower.contains("sandbox"));
    assert!(r.ends_with("<svg>sun</svg>"));
    for bad in [
        "/images/../secret.toml",
        "/images/%2e%2e/secret.toml",
        "/images/weather/%2e%2e/%2e%2e/secret.toml",
        "/images/weather/moon.svg",
        "/images/secret.toml",
    ] {
        let r = get(addr, bad, Some(&cookie)).await;
        assert!(
            r.starts_with("HTTP/1.1 404") || r.starts_with("HTTP/1.1 400"),
            "{bad}: {r}"
        );
        assert!(!r.contains("password"), "{bad}");
    }
}
