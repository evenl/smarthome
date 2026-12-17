//! Test helper: an [`App`] wired directly to a [`Hub`], without sockets or
//! tasks, so tests can drive both and look at the screen.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;

use crate::app::App;
use crate::catalog::Catalog;
use crate::client::ClientEvent;
use crate::history::{History, MemoryBackend};
use crate::hub::Hub;
use crate::protocol::ServerMsg;

pub struct Harness {
    pub app: App,
    pub hub: Hub,
}

impl Harness {
    /// A connected app and a hub without history.
    pub fn new() -> Self {
        Self::with(None)
    }

    /// With history kept in memory.
    pub fn with_history() -> Self {
        Self::with(Some(
            History::new(Box::new(MemoryBackend::default()), None).unwrap(),
        ))
    }

    fn with(history: Option<History>) -> Self {
        let mut hub = Hub::new(
            crate::hub::test_sources(),
            None,
            crate::store::Saved::default(),
            Catalog::builtin(),
            history,
        );
        hub.set_profiles(
            crate::battery::ProfileSet::compile(crate::battery::STARTER_PROFILES).unwrap(),
        );
        let mut t = Self {
            app: App::new("test".into()),
            hub,
        };
        t.app.on_daemon(ClientEvent::Connected);
        t.pump();
        t
    }

    /// Delivers the hub's events and answers the app's requests until both are quiet.
    pub fn pump(&mut self) {
        loop {
            let events = self.hub.take_events();
            let requests = std::mem::take(&mut self.app.outbox);
            if events.is_empty() && requests.is_empty() {
                return;
            }
            for (seq, event) in events {
                self.app
                    .on_daemon(ClientEvent::Message(ServerMsg::Event { seq, event }));
            }
            for msg in requests {
                // Queries see everything recorded so far.
                if let Some(history) = self.hub.history() {
                    history.flush();
                }
                let result = self.hub.request(msg.request);
                for (seq, event) in self.hub.take_events() {
                    self.app
                        .on_daemon(ClientEvent::Message(ServerMsg::Event { seq, event }));
                }
                self.app.on_daemon(ClientEvent::Message(ServerMsg::Reply {
                    id: msg.id,
                    result,
                }));
            }
        }
    }

    pub fn message(&mut self, topic: &str, payload: &[u8]) {
        self.hub.mqtt(topic, payload);
        self.pump();
    }

    pub fn key(&mut self, code: KeyCode) {
        self.app.on_key(KeyEvent::new(code, KeyModifiers::NONE));
        self.pump();
    }

    pub fn type_text(&mut self, text: &str) {
        for c in text.chars() {
            self.key(KeyCode::Char(c));
        }
    }

    pub fn clear_input(&mut self) {
        self.app
            .on_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    }

    /// Draws the app and returns the screen as text.
    pub fn render(&self, w: u16, h: u16) -> String {
        render(&self.app, w, h)
    }
}

pub fn render(app: &App, w: u16, h: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
    terminal.draw(|f| crate::ui::draw(f, app)).unwrap();
    let buf = terminal.backend().buffer().clone();
    buf.content()
        .iter()
        .map(|c| c.symbol())
        .collect::<Vec<_>>()
        .chunks(w as usize)
        .map(|r| r.concat())
        .collect::<Vec<_>>()
        .join("\n")
}
