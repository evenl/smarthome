//! The web frontend (`smarthome-web`): serves the browser app, and bridges
//! each browser's WebSocket to the daemon's protocol.
//!
//! The browser speaks the daemon's own protocol (`crate::protocol`): it
//! sends [`ClientMsg`] requests and gets the daemon's messages, wrapped as
//! `{"type":"server","msg":...}`, plus `{"type":"connected"}` and
//! `{"type":"disconnected","reason":...}` for the daemon connection. Each
//! WebSocket gets its own daemon connection, like a TUI would.
//!
//! Only a logged-in browser gets the app: the password's Argon2 hash is in
//! `[web] password_hash`; a login gives a session cookie (HttpOnly,
//! SameSite=Strict) that lasts [`SESSION_DAYS`] days or until the web
//! server restarts.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use argon2::Argon2;
use argon2::password_hash::{PasswordHasher, PasswordVerifier, phc::PasswordHash};
use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, Form, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};

use crate::client::{self, ClientEvent};
use crate::config::Config;
use crate::daemon;
use crate::protocol::ClientMsg;

const COOKIE: &str = "smarthome_session";
/// How long a login lasts.
pub const SESSION_DAYS: u64 = 30;
/// A wrong password waits this long, so guessing is slow.
const FAILED_LOGIN_DELAY: Duration = Duration::from_secs(1);

const INDEX_HTML: &str = include_str!("static/index.html");
const LOGIN_HTML: &str = include_str!("static/login.html");
const APP_JS: &str = include_str!("static/app.js");
const STYLE_CSS: &str = include_str!("static/style.css");

/// Where the daemon is.
#[derive(Clone)]
pub enum Daemon {
    Socket(PathBuf),
    /// A hub in this process (tests).
    InProcess(daemon::Handle),
}

impl Daemon {
    fn target(&self) -> client::Target {
        match self {
            Daemon::Socket(path) => client::Target::Socket(path.clone()),
            Daemon::InProcess(handle) => client::Target::InProcess(handle.clone()),
        }
    }
}

#[derive(Clone)]
pub struct Web {
    daemon: Daemon,
    password_hash: Arc<String>,
    /// Session tokens and when they run out.
    sessions: Arc<Mutex<HashMap<String, Instant>>>,
    /// The rooms' images (`images/` next to `smarthome.toml`).
    images: Option<Arc<PathBuf>>,
}

impl Web {
    /// `password_hash` must be an Argon2 PHC string (`$argon2id$...`).
    pub fn new(daemon: Daemon, password_hash: &str) -> Result<Self> {
        PasswordHash::new(password_hash)
            .map_err(|e| anyhow::anyhow!("[web] password_hash isn't a valid hash: {e}"))?;
        Ok(Self {
            daemon,
            password_hash: Arc::new(password_hash.to_string()),
            sessions: Arc::default(),
            images: None,
        })
    }

    /// Serving the rooms' images from `dir`.
    pub fn with_images(mut self, dir: PathBuf) -> Self {
        self.images = Some(Arc::new(dir));
        self
    }

    /// The server, knowing each browser's address (for the daemon's log).
    pub fn service(
        self,
    ) -> axum::extract::connect_info::IntoMakeServiceWithConnectInfo<Router, std::net::SocketAddr>
    {
        self.router()
            .into_make_service_with_connect_info::<std::net::SocketAddr>()
    }

    pub fn router(self) -> Router {
        Router::new()
            .route("/", get(index))
            .route("/app.js", get(app_js))
            .route("/style.css", get(style_css))
            .route("/login", get(login_page).post(login))
            .route("/logout", post(logout))
            .route("/ws", get(ws))
            .route("/images/{*name}", get(image))
            .with_state(self)
    }

    /// Whether the request carries a session cookie of a login.
    fn logged_in(&self, headers: &HeaderMap) -> bool {
        let Some(token) = session_token(headers) else {
            return false;
        };
        let mut sessions = self.sessions.lock().unwrap();
        let now = Instant::now();
        sessions.retain(|_, until| *until > now);
        sessions.contains_key(&token)
    }

    fn new_session(&self) -> String {
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes).expect("the system has no random numbers");
        let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let until = Instant::now() + Duration::from_secs(SESSION_DAYS * 24 * 3600);
        self.sessions.lock().unwrap().insert(token.clone(), until);
        token
    }
}

/// Runs the web frontend from the config, until Ctrl-C or SIGTERM.
pub async fn run(config: &Config, dir: &Path) -> Result<()> {
    let Some(hash) = &config.web.password_hash else {
        bail!(
            "set [web] password_hash in smarthome.toml first; make one with \
             `smarthome-web --hash-password`"
        );
    };
    let socket = config.daemon.socket_path(dir);
    let web = Web::new(Daemon::Socket(socket.clone()), hash)?
        .with_images(dir.join(crate::images::IMAGES_DIR));
    let listener = tokio::net::TcpListener::bind(&config.web.listen)
        .await
        .with_context(|| format!("could not listen on {}", config.web.listen))?;
    eprintln!(
        "smarthome-web on http://{}, for the daemon at {}",
        listener.local_addr()?,
        socket.display()
    );
    axum::serve(listener, web.service())
        .with_graceful_shutdown(shutdown())
        .await?;
    Ok(())
}

async fn shutdown() {
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("can't listen for SIGTERM");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
}

/// The Argon2 hash of a password, for `[web] password_hash`.
pub fn hash_password(password: &str) -> Result<String> {
    if password.is_empty() {
        bail!("the password is empty");
    }
    let hash = Argon2::default()
        .hash_password(password.as_bytes())
        .map_err(|e| anyhow::anyhow!("could not hash the password: {e}"))?;
    Ok(hash.to_string())
}

fn verify_password(hash: &str, password: &str) -> bool {
    PasswordHash::new(hash).is_ok_and(|h| {
        Argon2::default()
            .verify_password(password.as_bytes(), &h)
            .is_ok()
    })
}

fn session_token(headers: &HeaderMap) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|c| c.trim().split_once('='))
        .find(|(name, _)| *name == COOKIE)
        .map(|(_, value)| value.to_string())
}

/// A WebSocket from another site (a page elsewhere using your login) is
/// refused: its Origin must be this server.
fn same_origin(headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) else {
        return true; // not a browser
    };
    let Some(host) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    origin == format!("http://{host}") || origin == format!("https://{host}")
}

fn page(html: &'static str) -> Response {
    ([(header::CACHE_CONTROL, "no-store")], Html(html)).into_response()
}

fn asset(web: &Web, headers: &HeaderMap, kind: &'static str, body: &'static str) -> Response {
    if !web.logged_in(headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    (
        [
            (header::CONTENT_TYPE, kind),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        body,
    )
        .into_response()
}

async fn index(State(web): State<Web>, headers: HeaderMap) -> Response {
    if web.logged_in(&headers) {
        page(INDEX_HTML)
    } else {
        Redirect::to("/login").into_response()
    }
}

async fn app_js(State(web): State<Web>, headers: HeaderMap) -> Response {
    asset(&web, &headers, "text/javascript; charset=utf-8", APP_JS)
}

async fn style_css(State(web): State<Web>, headers: HeaderMap) -> Response {
    asset(&web, &headers, "text/css; charset=utf-8", STYLE_CSS)
}

/// A room's image, from the images folder. An SVG may hold scripts, so
/// it's sandboxed: opened on its own, it can't run them.
async fn image(
    State(web): State<Web>,
    headers: HeaderMap,
    axum::extract::Path(name): axum::extract::Path<String>,
) -> Response {
    if !web.logged_in(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Some((path, kind)) = web
        .images
        .as_deref()
        .and_then(|dir| crate::images::path(dir, &name))
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match tokio::fs::read(&path).await {
        Ok(body) => (
            [
                (header::CONTENT_TYPE, kind),
                (header::CACHE_CONTROL, "private, max-age=300"),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
                (
                    header::CONTENT_SECURITY_POLICY,
                    "default-src 'none'; style-src 'unsafe-inline'; img-src data:; sandbox",
                ),
            ],
            body,
        )
            .into_response(),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn login_page() -> Response {
    page(LOGIN_HTML)
}

#[derive(serde::Deserialize)]
struct LoginForm {
    password: String,
}

async fn login(State(web): State<Web>, Form(form): Form<LoginForm>) -> Response {
    let hash = web.password_hash.clone();
    // Argon2 takes a moment of CPU: not on the async threads.
    let ok = tokio::task::spawn_blocking(move || verify_password(&hash, &form.password))
        .await
        .unwrap_or(false);
    if !ok {
        tokio::time::sleep(FAILED_LOGIN_DELAY).await;
        return Redirect::to("/login?failed").into_response();
    }
    let token = web.new_session();
    let cookie = format!(
        "{COOKIE}={token}; HttpOnly; SameSite=Strict; Path=/; Max-Age={}",
        SESSION_DAYS * 24 * 3600
    );
    ([(header::SET_COOKIE, cookie)], Redirect::to("/")).into_response()
}

async fn logout(State(web): State<Web>, headers: HeaderMap) -> Response {
    if let Some(token) = session_token(&headers) {
        web.sessions.lock().unwrap().remove(&token);
    }
    let cookie = format!("{COOKIE}=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0");
    ([(header::SET_COOKIE, cookie)], Redirect::to("/login")).into_response()
}

async fn ws(
    State(web): State<Web>,
    ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    if !web.logged_in(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if !same_origin(&headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let daemon = web.daemon.clone();
    let from = format!("web {}", peer.ip());
    upgrade.on_upgrade(move |socket| bridge(daemon, from, socket))
}

/// Passes the daemon's messages to the browser and its requests back, until
/// either side closes.
/// `from` names the browser in the daemon's log; what the browser says it
/// is isn't used.
async fn bridge(daemon: Daemon, from: String, mut ws: WebSocket) {
    let (requests, mut events) = client::spawn(daemon.target(), Some(from.clone()));
    loop {
        tokio::select! {
            event = events.recv() => {
                let Some(event) = event else { break };
                let msg = match event {
                    ClientEvent::Connected => serde_json::json!({ "type": "connected" }),
                    ClientEvent::Disconnected(reason) => {
                        serde_json::json!({ "type": "disconnected", "reason": reason })
                    }
                    ClientEvent::Message(msg) => serde_json::json!({ "type": "server", "msg": msg }),
                };
                if ws.send(Message::Text(msg.to_string().into())).await.is_err() {
                    break;
                }
            }
            msg = ws.recv() => match msg {
                Some(Ok(Message::Text(text))) => match serde_json::from_str::<ClientMsg>(&text) {
                    Ok(mut request) => {
                        request.from = Some(from.clone());
                        let _ = requests.send(request);
                    }
                    Err(e) => {
                        let error = serde_json::json!({ "type": "error", "error": e.to_string() });
                        if ws.send(Message::Text(error.to_string().into())).await.is_err() {
                            break;
                        }
                    }
                },
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                Some(Ok(_)) => {}
            },
        }
    }
}

#[cfg(test)]
mod tests;
