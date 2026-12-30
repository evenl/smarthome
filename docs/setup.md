# Setup

## Build and run

```sh
cp smarthome.example.toml smarthome.toml   # then edit it, see below
cargo build --release
./target/release/smarthomed                # the daemon
./target/release/smarthome                 # the TUI, in another terminal
```

- All programs take `--config path/to/smarthome.toml`; the default is
  `./smarthome.toml`.
- The daemon keeps its files next to the config (see [Files](#files)).
- `smarthome --standalone` runs the daemon's work inside the TUI, for a quick
  look without a daemon. Nothing is recorded once it quits, and it refuses to
  start while a daemon is running.

Then, in the TUI:

1. **Configuration → Available devices:** pick a device and press `a` to add
   it to My devices, with a name and a location.
2. **Configuration → My devices:** its values, setting them, and their history
   (`h`).
3. **Automations:** write rules in `scripts/automation/*.rhai`; they load when
   you save. See [Automations](automations.md).

## Configuration

`smarthome.toml` has a section per part. `smarthome.example.toml` lists every
setting with its default.

| Section | | More |
|---|---|---|
| `[[source]]` | A data source, one entry each: `type = "mqtt"` or `"metno"` (weather). | [Devices](devices.md#sources) |
| `[history]` | Where value changes are stored, and for how long. | [History](history.md#settings) |
| `[daemon]` | `socket`: where frontends connect (default `smarthome.sock`). | |
| `[monitors]` | `enabled = true` turns monitors on (off by default). | [Devices](devices.md#monitors) |
| `[home]` | `latitude` and `longitude`, for sunrise and sunset in automations, and the weather forecast. | [Automations](automations.md#time-of-day) |
| `[web]` | `listen` and `password_hash` for the web frontend. | [below](#the-web-frontend) |
| `[log]` | The notification log file and levels. | [Notifications](notifications.md#the-log-file) |

The config can contain passwords, so it is git-ignored.

## Running the daemon as a service

`contrib/smarthome.service` is a systemd user unit. Adjust the paths in it,
then:

```sh
cp contrib/smarthome.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now smarthome
journalctl --user -u smarthome -f          # its log
loginctl enable-linger $USER               # optional: keep it running when logged out
```

## The web frontend

Make a password hash and put the line it prints in `[web]`:

```sh
./target/release/smarthome-web --hash-password   # asks for the password twice
./target/release/smarthome-web                   # then open http://<host>:8080
```

```toml
[web]
listen = "0.0.0.0:8080"          # default: all interfaces; "127.0.0.1:8080" for this machine only
password_hash = "$argon2id$v=19$..."
```

- It won't start without a password.
- A login lasts 30 days, or until `smarthome-web` restarts.
- What the page has: [The web frontend](web.md).

## Files

All next to the config. They are git-ignored.

| File | |
|---|---|
| `devices.toml` | My devices, locations and monitors |
| `history.db` | The history (SQLite) |
| `notifications.log` | The notification log |
| `variables.toml` | The automations' variables |
| `automation_state.toml` | Rules' and triggers' states, running delays |
| `tui_state.toml` | What the TUI remembers: filter, folds |
| `catalog.toml` | Optional: your own device models |
| `battery_profiles.rhai` | Battery profiles (created on first run) |
| `scripts/automation/` | Automation scripts (created on first run) |
| `images/` | Images that cards show (your own; see [Automations](automations.md#images)) |
| `scripts/mapper/` | Mapper scripts (created on first run) |
| `smarthome.sock` | The daemon's socket. Only your user may connect. |

## After a restart

The daemon picks up where it was.

- **Device values** of My devices come back from the history, with their
  original time, so values and rules are there at once. A device's next
  message replaces them. Values that aren't recorded come back only when
  reported. Without history nothing is restored.
- **Devices** are recognized at once by the vendor and model they last
  reported (saved in `devices.toml`).
- **Monitors** don't check restored values against their threshold: only a
  value reported since the start notifies.
- **Triggers** don't fire on restored values, which aren't new messages.
- **Rules and triggers** keep their state in `automation_state.toml`: on or
  off, running delays, the next reminder, how often each trigger fired. A
  delay continues where it was; one that ran out meanwhile takes effect at the
  start. Delete the file to start the rules from scratch.
- **Variables** and the **notification log** are kept too.
- **Notifications** that still apply are raised again.
