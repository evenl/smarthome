# Development

```sh
cargo test
cargo run --example harvest_dump -- 10   # headless: listen 10 s, print all devices found
```

## Code layout

| Part | Files |
|---|---|
| The core (no UI) | `hub.rs` (devices, My devices, automations, history queries), `payload.rs`, `catalog.rs`, `model.rs`, `store.rs` (`devices.toml`), `monitor.rs`, `battery.rs` (battery profiles), `automation.rs` (automation scripts), `mapper.rs` (mapper scripts) |
| Sources | `source/`, with `source/mqtt/` and its detectors in `source/mqtt/detect/`, and the weather forecast in `source/metno.rs` |
| History | `history/`: the shared part in `mod.rs`, backends in `sqlite.rs` and `memory.rs` |
| The daemon | `daemon.rs` runs the hub and serves the frontends |
| The protocol | `protocol.rs` the messages, `client.rs` the frontend's side |
| The TUI | `app.rs` (state and keys), `ui/` (drawing) |
| The web frontend | `web/mod.rs` (HTTP server, login, a WebSocket per browser), `web/static/` (the page: plain JavaScript, no build step, built into the binary) |

Starter files written on the first run: `battery_profiles.rhai`,
`automations.rhai` (written as `examples.rhai`) and `mappers/`. Automation
files are compiled one by one, then linked.

## The protocol

One JSON object per line over the Unix socket.

- A frontend asks for a **snapshot** of the state, then receives every change
  as an **event**.
- Changes and history queries are **requests** with a reply.
- The daemon says its protocol version first; a frontend refuses another
  version.
- Another frontend (a phone app, say) can use the same messages; see
  `protocol.rs`.

## Adding a source type

A source turns what it receives into neutral updates, "device X reported these
values", and carries commands back. To add one, e.g. polling a web API:

1. Implement the `Source` trait in a new module in `src/source/` (see
   `src/source/mqtt/`, or `src/source/metno.rs` for polling a web API). Its task reports its connection status and a list of
   `NodeUpdate`s for each message or poll. `payload::parse` turns JSON into
   key/value pairs.
2. Add a variant to `SourceConfig` in `src/source/mod.rs`, with its settings.
3. Create it in `source::build`.

Device IDs must be unique across sources, so use a prefix of your own, e.g.
`rest:`.

## Adding a database backend

History storage is behind the `Backend` trait in `src/history/mod.rs`: insert,
the latest value per key, recent samples, samples between two times, count and
prune. Change detection, batched writes in the background and retention are
shared, so a backend only stores and queries. To add one, e.g. PostgreSQL:

1. Implement `Backend` in a new file in `src/history/` (see `sqlite.rs`).
2. Add a variant to `HistoryBackend` in `src/config.rs`, with its settings.
3. Add a match arm in `history::open`.
4. Run the shared tests on it: `conformance::run(Box::new(YourBackend::...))`.

`MemoryBackend`, used by the tests, is a minimal example.
