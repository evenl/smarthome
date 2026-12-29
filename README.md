# smarthome

A smarthome controller written in Rust. It collects device data from data
sources (currently MQTT brokers), discovers devices, and lets you pick the ones to use for automation.

It has these programs:

- **The daemon** (`smarthomed`) does the work: it stays connected to the
  data sources, recognizes devices, keeps My devices and records their history, also
  while no frontend is open.
- **The TUI** (`smarthome`) is a frontend. It connects to the daemon over a Unix
  socket, shows its state live, and sends it your changes.
- **The web frontend** (`smarthome-web`) is another frontend, in the browser.
  It serves the web app itself (no Apache or such) and connects to the daemon
  like the TUI. See [The web frontend](#the-web-frontend).

## Setup

    cp smarthome.example.toml smarthome.toml   # set the broker's host, optional login
    cargo build --release
    ./target/release/smarthomed                # the daemon, in one terminal (or as a service, below)
    ./target/release/smarthome                 # the TUI, in another

Both take `--config path/to/smarthome.toml` (default: `./smarthome.toml`).
The daemon keeps its files next to the config file: `devices.toml` (My devices),
`history.db`, `battery_profiles.rhai`, your optional `catalog.toml` and the
socket `smarthome.sock`
(only your user may connect to it). The config and these files are git-ignored
(the config may contain credentials).

`smarthome --standalone` runs the daemon's work inside the TUI instead, for
a quick look without a daemon. Nothing is recorded once it quits, and it refuses
to start while a daemon is running (both would write the same files).

If the daemon isn't running, the TUI says so in the status line and connects as
soon as it starts. Restarting the daemon is fine; the TUI reconnects.

### Running the daemon as a service

`contrib/smarthome.service` is a systemd user unit. Adjust the paths in it, then:

    cp contrib/smarthome.service ~/.config/systemd/user/
    systemctl --user daemon-reload
    systemctl --user enable --now smarthome
    journalctl --user -u smarthome -f          # its log
    loginctl enable-linger $USER               # optional: keep it running when logged out

### The web frontend

`smarthome-web` serves the app on `[web] listen` (default `0.0.0.0:8080`, all
interfaces) behind a password. Make the password's hash, and put the line it
prints in the `[web]` section of `smarthome.toml`:

    ./target/release/smarthome-web --hash-password   # asks for the password twice
    # [web]
    # password_hash = "$argon2id$v=19$..."
    ./target/release/smarthome-web                   # then open http://<host>:8080

It takes `--config` like the others, and needs the daemon running (it says so on
the page until the daemon is there, and reconnects). A login lasts 30 days, or
until `smarthome-web` restarts. It is plain HTTP, meant for the home network:
don't open the port to the internet.

So far it has:

- **Notifications:** the level and source filter, dismiss and snooze.
- **Configuration**, with three tabs as in the TUI:
  - **Available devices:** the discovered devices not added yet (with a
    filter on ID, type, product, vendor and model), and My devices below.
    Select one to see its values; add it with a name (the product name is
    suggested) and a location (chosen from the list; "New location…" lets
    you type a new one, and "List" goes back to the list).
  - **My devices:** details, values, and setting values; rename, choose the
    location ("New location…" makes one), or remove it (asks first).
  - **Locations:** each location with its devices, and "No location"; add,
    rename, remove (asks first when it has devices).
- **Monitors** (when they are on): the table of the TUI's Monitors screen,
  sorted by clicking a column header, with the level bars, states,
  **Reported** and **Notify**. Click a row to change the monitor in the form
  below it (Save, Cancel, or "Remove monitor", which asks first); "Add
  monitor" opens the form for a new one. The form has the TUI's fields and
  suggestions (the device whose battery isn't monitored yet, the profile
  other monitors of the model use); −/+ step the threshold as `↑↓` do there.
- **History** (when history is on): choose a device of My devices, then
  **All values** (its newest 1000 changes) or one of its values (with how
  many changes are stored and when it last changed). A value shows its graph
  over a range (1h to 30d, or all; the last one is remembered): steps from
  the value in effect at the start, thinned to the low and high of each time
  slice; hovering shows the time and value. Below it its changes, newest
  first, with how long each value lasted (500 at a time). The opened
  value's box is ticked; unticking it goes back to All values. Tick up to 8
  more values, also of different devices, to see their graphs stacked under
  it over the same range (the browser remembers them; Clear removes them).
  The window can end in the past: ◀ and ▶ move it by half its length,
  **Ends at** (with **Show**) picks where it ends, and **Now** goes back to
  the live window. Dragging across a graph zooms in to that part (shown as a
  custom length next to the range buttons; a range button keeps the end).
  All values then shows the 1000 changes up to the end. The window is in the
  address (`?range=2d&end=2026-12-20T18:00`), so back, reload and bookmarks
  keep it. A window that ends now is asked for again when the device
  reports, at most every 5 s. In My devices, a
  value's name (underlined) opens its history, and **History** the device's.
- **Automations:** the rules and triggers by file (foldable), with their
  state; the selected one's inputs with live values, what it does, its
  timers and state, and buttons to restart or end a running delay (ending
  asks first) or its reminder. The variables, set right there: a switch for
  true/false, a list for an enumeration, −/+ for a number with a step, or a
  field. Pause and resume, and the files' errors at the top.

The browser remembers the filter,
the sort order and what is folded (per browser). What you change by hand is
logged with the browser's address, e.g. `Automations screen · web
192.168.86.37`; changes to devices and locations (from any frontend) as debug,
from `Configuration`, e.g. `Configuration · web 192.168.86.37` "Renamed Lamp
to Ceiling".

## Screens

- **Main menu**: Configuration, Monitors (when they are on, see below),
  Automations and Quit; `↑↓`/`Enter` or the entry's number. Below the menu, the **Notifications**
  panel lists what needs your attention, newest first (monitors and
  automation rules that are on). `Tab` moves into it, `d`/`Del` dismisses the selected one, `D`
  all of them shown, `z` snoozes an automation's notification for an hour,
  `Tab`/`Esc` goes back to the menu, `f` filters by level and source (see
  [The notification log](#the-notification-log)). Notifications are kept by
  the daemon, so every frontend sees the same ones; they are not saved, so
  after a daemon restart the ones that still apply are raised again.
- **Configuration**: a menu of the screens for setting up devices:
  Available devices, My devices and Locations (`↑↓`/`Enter` or `1-3`).
  `Esc` from those screens comes back here, and from here to the main menu.
- **Available devices**: discovered devices on the left (Available, the ones
  not added yet, above My devices),
  live key/value properties on the right. `Tab` switch list, `a`/`Enter` add,
  `d`/`Del` remove (press twice), `r` rename, `l` location, `/` filter, `Esc` back to Configuration.
- **My devices**: a table of your selected devices (name, location, type,
  vendor) with the live properties of the selected one. Sort by clicking a
  column header (again to reverse), or `s` next column and `S` reverse; devices
  without a value in that column go last. `r`/`Enter` rename, `l` location,
  `h` history, `d`/`Del` remove (press twice; the device goes back to the
  available devices, its stored history is kept).
- **Locations**: the places you define (rooms, areas such as "Kitchen" or
  "Garage") with the devices in each; "No location" lists the rest. `a` add,
  `r`/`Enter` rename, `d`/`Del` remove (devices in it are left without a
  location; with devices in it, press `d` twice).
- **Monitors**: notifications when a battery runs low or any value of a
  device passes a threshold. Off unless `smarthome.toml` has
  ```toml
  [monitors]
  enabled = true
  ```
  When off, the menu entry is
  hidden, the daemon doesn't check or notify, and `battery_profiles.rhai`
  isn't read; the monitors you set up are kept in `devices.toml` for when
  they are turned on again.

  Each monitor is a value of a device of My devices, of one of two **types**:
  - **battery**: the value (e.g. `battery` or `voltage`) is turned into a
    level in % by a battery profile (see below) and shown as a bar, red at
    the low end, yellow in the middle and green at the high end. It notifies
    below a level.
  - **generic**: any value. A number notifies **below** or **above** a
    threshold (in the value's unit), or when it **is** a value; on/off,
    enum and text values notify when they **is** a value (e.g. a door that is
    open, a mode that is `away`).

  The screen has a row per monitor, lowest battery level first: the bar for
  batteries, the state for generic ones (`ok`, `● notifying` or
  `● silent 26h`), the value now, **Reported**: how long ago the device
  last reported anything (e.g. `3m ago`; `not yet` when it hasn't since the
  daemon started; coloured while silent too long), and when it notifies (`< 20 %`, `> 25 °C`, `is on`), coloured while it
  does. Sort by clicking a column header (again to reverse), or `s` next
  column and `S` reverse, as in My devices; monitors without a level (or
  threshold) stay last. `a` add, `e`/`Enter` change, `d`/`Del` remove (press
  twice). The same value of a device can only be monitored once.

  In the form, `Tab` moves between the fields and `Enter` saves (from any
  field):
  - **Type**: `↑↓` battery or generic. The profile field is only there for
    battery, the Notify field (below/above/is) only for generic.
  - **Device**: `Space` or `↑↓` opens the list of My devices, with each one's
    location and value (`↑↓` and `Enter`, or a click, choose). Adding starts
    at the first device whose battery isn't monitored yet.
  - **Value**: `↑↓` steps through the device's values, or type one. Battery
    monitors offer numbers, voltage first (a measured voltage is more
    reliable than the % some devices report, e.g. Aqara sensors that stay at
    100 %); generic ones offer all values.
  - **Profile** (battery): `Space` or `↑↓` opens the list. The suggested
    profile is the one other monitors of the same device model and value
    use; else the one matching the model's range (e.g. "Percent" for a 0–100
    `battery`); else the first with the value's unit.
  - **Notify** (generic): `↑↓` below, above or is; values that aren't
    numbers can only be compared by what they are.
  - **Threshold**: the level (%) or value to notify at; empty is off. For
    batteries `↑↓` steps by 5 % (starting at 20 %); for numbers by 1
    (starting at the value now); for on/off and enum values `↑↓` chooses
    among them. Or type it.
  - **Level**: `↑↓` error, warn (the default) or info: the notification's
    level.
  - **Margin**: how far back past the threshold the value must be before the
    notification ends, so a value hovering around it doesn't notify over and
    over. Default 5 % for batteries (a replaced battery), 0 for others.
  - **Silent** and its **level**: notify when the device hasn't reported
    anything for that long, e.g. `30m`, `24h`, `2d` or `1d12h` (`↑↓` steps
    through 1h, 6h, 12h, 1d, 2d, 7d and off), at its own level (`↑↓` error,
    warn or info; default warn). Any message from the device with values
    counts, not only the monitor's value (not all values come in every
    message); availability (`availability`, `online`, `LWT`), descriptions
    and retained messages don't, since they don't mean the device sent
    anything just now. A report ends it. After a daemon restart the time is
    counted from the start until the device reports: at worst it notifies
    one period late, never wrongly. It works with or without a threshold;
    a generic monitor can even leave **Value** at `(any)` (the last entry of
    `↑↓`) to watch only for the device going quiet (one per device).
  - **Text**: the notification's text instead of the usual one; `{value}` is
    replaced by the value (the level in % for batteries).

  A notification appears on the main menu when the condition starts to hold,
  once: a dismissed one stays away while it holds. When it stops holding
  (past the margin), the notification is marked as ended (it stays until
  dismissed), and the next time notifies again. Battery notifications come
  from "Battery monitor", others from "Monitor". Monitors are saved in
  `devices.toml` (`[[monitor]]`) and are part of the daemon's state, so other
  frontends see them too. Removing a device from My devices removes its
  monitors.

  The notifications on the main menu are a log: they stay until you dismiss
  them (`d`, or `D` for all shown), also after what they tell about is over;
  those are greyed out with the time it ended in the time column
  (`14:03→14:10`). The newest 100 of each level are kept. See
  [The notification log](#the-notification-log) for levels and the log file.

  An automation's notification names the device behind it in the source
  column, as "Location/Name", e.g. `Automation · Yttergang/Motion`: for a
  trigger the device whose message fired it, for a rule the device whose
  change made its condition true. It is followed through variables and
  `rule_state`, so a rule turned on by a variable a trigger set names the
  trigger's device. A variable you set by hand names none.
- **Automations**: the rules of the automations folder (see below), grouped
  by file, each with a
  dot for its state: green on, grey off, yellow waiting (an input has no
  value yet), red error. Next to the list, a diagram of the selected rule:
  its inputs with their live values on the left, the rules feeding it, and
  what it does when on. Below it, the rule's state, since when, its
  notification text and any error. `r` restarts the rule's timer and `c`
  ends it (see Timers below). `m` shows a map of all rules instead
  (`↑↓` scrolls it); `m` again goes back.
  Each file's name is a row of its own that folds: `Enter`/`Space` (or a
  click) on it collapses or expands it, `←` collapses the file you're in and
  `→` expands it, `-` collapses all and `+` expands all. A collapsed file
  shows how many rules and triggers it holds and a dot for the most
  important state inside (red a problem, green a rule on, yellow a trigger
  that just fired); with its name selected, the right side lists its rules
  and triggers. Which files are collapsed is remembered in `tui_state.toml`
  next to the config.
- **History**: the value changes of one device. The values that have history
  are listed on the left (`All values` first). Pick one to see its graph and its
  changes (with how long each value lasted) over a time range: 1h, 2h, 6h, 12h,
  24h, 2d, 7d, 30d or all. Keys `1`-`9` pick a range, `+`/`-` zoom in/out; the
  last range is remembered. `Tab` switch list, `↑↓` choose/scroll, `Esc` back.

  To compare values, also of different devices, mark them with `Space` (a
  dot shows in the list; `Space` again unmarks). `o` opens a list of My
  devices to switch to another device's values, keeping the marks. While
  values are marked, the right side shows one graph per marked value,
  stacked over the same time range (each with its own scale and unit), and
  the marked values are listed below the values; text values show their
  latest value instead of a graph. `x` clears the marks. Up to 8 values can be
  marked; the marks stay while the app runs, also after leaving the screen.

On My devices, `Tab` moves to the Values box of the selected device's details,
to scroll through values that don't fit: `↑↓` (`j`/`k`), `PgUp`/`PgDn` and
`Home`/`End` move, and `Enter` or `h` opens the selected value's graph. `Tab`
or `Esc` goes back to the list. When not all values fit, the box's title says
which are shown, e.g. "Values (12–30 of 41)".

The mouse works too: click menu entries and list rows, click a value in the
details panel of a device in My devices to open its graph, and click the range
buttons. The scroll wheel moves the selection. To select text in the terminal
while the app runs, hold `Shift` while dragging (most terminals).

Graphs show the value in effect at the start of the range and draw steps, since
only changes are stored. Busy values are thinned to the low and high of each
time slice, so short spikes stay visible.

When you add a device you're asked for a friendly name (e.g. "Hallway motion"),
pre-filled with the product name. Several devices can have the same name
(e.g. "Ceiling light" in different locations), but not two in the same
location (ignoring case); leave it empty to use the discovered name. Friendly names are saved in `devices.toml`.

The add dialog also has a Location field (`Tab` to get there): `↑↓` steps
through your locations, or type a new name to create that location along with
the device. It starts empty (no location) for each new device.

To change a device's location later, press `l` on it in My devices (or in the My devices list of Available devices):
pick a location, "No location", or "New location…" to create one and put the
device there in one go. Locations and each device's location are saved in
`devices.toml` too. Each location has a number (`id`), and a device refers to
its location by that number, so renaming a location (on the Locations screen
or in the file) changes only the location itself:

```toml
[[location]]
id = 1
name = "Kitchen"

[[device]]
id = "z2m:0x00158d0003554f2b"
name = "0x00158d0003554f2b"
protocol = "zigbee2mqtt"
source = "mqtt"
friendly_name = "Motion"
location = 1
```

A device also keeps the `vendor` and `model` it reported (filled in by the
daemon), so it is recognized from the start. A location added by hand needs
a unique `id`. The daemon checks the file
when it starts: unknown fields (e.g. from an older version), duplicate
location IDs or a device in a location that doesn't exist stop it with an
error.

## Battery profiles

The profiles battery monitors use are defined in the
[Rhai](https://rhai.rs) script `battery_profiles.rhai` next to the config. The
daemon creates it with some common profiles (percent, coin cells, AA/AAA,
Li-ion) the first time it runs, and picks up changes while it runs: edit the
file and the bars follow.

A profile is either a straight line from the value when empty to the value
when full, or a script function that turns the value into a percentage, e.g. a
discharge curve:

```rust
profile("Alkaline (mV)", #{
    unit: "mV",                    // optional: suggests it for values in mV
    description: "2×AA",           // optional: shown in the list
    empty: 2000,                   // the value at 0 %
    full: 3000,                    // the value at 100 %
});

// Coin cells stay near 3 V most of their life, then drop quickly.
profile("CR2032 (mV)", #{
    unit: "mV",
    empty: 2500,                   // optional with `percent`: shown, and
    full: 3000,                    // used to suggest the profile
    percent: |mv| curve(mv, [[2500, 0], [2800, 25], [2900, 60], [3000, 100]]),
});
```

`curve(value, [[value, %], ...])` draws straight lines between the points
(sorted by value) and `linear(value, empty, full)` the straight line; `percent`
can be any Rhai code, including your own `fn` functions in the file. Levels are
kept within 0–100 %.

Names must be unique (ignoring case), `empty` below `full`, and a profile needs
either both of them or `percent`. When suggesting, the first profile in the file
with the value's unit wins. A monitor refers to its profile by name, so a change
here changes every monitor using it. If the file has an error, the screen says
so (with the line) and the last good profiles stay in use; if a `percent`
function fails for a value, that monitor shows the error instead of its
profile. Scripts are limited in how much work they may do, so a loop that never
ends is stopped with an error rather than stalling the daemon. A monitor whose
profile was removed from the file shows "no profile" until you choose another
one with `e`.

## Data sources

Device data comes from the `[[source]]` entries in `smarthome.toml`. Each has a
`type`; today that is `mqtt`. Several sources can run at once (e.g. two
brokers); give them different `name`s. The status line shows each one.

```toml
[[source]]
type = "mqtt"
host = "192.168.1.10"
username = "user"        # optional
password = "secret"

[[source]]
type = "mqtt"
name = "garage"
host = "192.168.1.20"
```

### Adding a source type

A source turns what it receives into neutral updates ("device X reported these
values"); the rest of the program doesn't know where they came from. To add one
(e.g. polling a REST API):

1. Implement the `Source` trait in a new module in `src/source/` (see
   `src/source/mqtt/`). Its task reports its connection status and a list of
   `NodeUpdate`s for each message or poll. `payload::parse` turns JSON into
   key/value pairs.
2. Add a variant to `SourceConfig` in `src/source/mod.rs` with its settings.
3. Create it in `source::build`.

Node IDs must be unique across sources, so use a prefix of your own (`rest:`).

### MQTT

A device has two levels: its **source**, the transport it comes over (the
`[[source]]` connection, here an MQTT broker), and its **protocol**, how its
messages are laid out on that broker. An MQTT source hands every message to
its **detectors**, one per protocol, in this order; the first that claims the
topic handles it:

| Detector / protocol | Topics | Node ID |
|---|---|---|
| `zigbee2mqtt` | `zigbee2mqtt/bridge/devices`, `zigbee2mqtt/<name>[/availability]` | `z2m:<name>` |
| `tasmota` | `tasmota/discovery/<mac>/config`, `tele/<t>/...`, `stat/<t>/...` | `tasmota:<t>` |
| `shelly` | Gen1: `shellies/<model>-<id>/...`; Gen2 and later: `<model>-<12 hex digits>/...` | `shelly:<model>-<id>` |
| `plain` (anything else) | first two topic levels, e.g. `home/sensor1/temp` | `plain:home/sensor1` |

All detectors are on by default. To use only some, list them in the
`[[source]]` (`generic` also means `plain`); the order stays the one above:

```toml
detectors = ["zigbee2mqtt", "shelly", "plain"]
```

Without the `shelly` detector, Shelly topics become plain devices.

Both are saved with each device in `devices.toml` (`protocol`, and `source` by
its name) and shown in its details.

Payloads become key/value pairs: JSON is flattened (`ENERGY.Power`, `POWER[0]`),
plain payloads are stored under the rest of the topic (`relay/0 = on`).
Commands (`zigbee2mqtt/<name>/set`, `cmnd/...`, a Shelly's `.../command`) are
not values and are ignored.

#### Shelly

A Shelly is `shelly:<model>-<id>`, with the device's own ID, so changing its
topic prefix keeps it the same device (name, location, history). The model
(`shellydimmer2`, `shellydimmerg3`) is taken from that ID and used to find the
device in the catalog. `<prefix>/online` sets the device online or offline.

- **Gen1** devices publish under `shellies/<model>-<id>/`. Values are keyed by
  the rest of the topic (`relay/0 = on`, `light/0/power`). On connecting, the
  daemon sends `announce` to `shellies/command`; the answers
  (`shellies/announce`) add the product code (`SHDM-2`), IP address, MAC and
  firmware version to the device's details.
- **Gen2 and later** (Plus, Pro, Gen3, ...) publish under a topic prefix: by
  default their device ID, but it can be set to anything, with any number of
  levels. The daemon learns which device a prefix belongs to:
  - from `src` in the device's notifications (`<prefix>/events/rpc`), which is
    always its device ID;
  - by asking: an unknown `<x>/online` with `true`/`false` (retained, so every
    device's arrives right after connecting) is held back for up to 3 seconds
    while `Shelly.GetDeviceInfo` is sent to `<x>/rpc`. If a Shelly answers,
    `<x>` is its prefix; otherwise the message is passed on to the next
    detector. Each prefix is asked once per connection, devices with the
    default prefix too, for their details: product code (`S3DM-0010WW`),
    generation, firmware version, MAC and topic prefix.

  Their values are named `<component>.<field>` (`light:0.output`,
  `light:0.brightness`, `wifi.rssi`), whether they come from
  `status/<component>` ("Generic status update over MQTT") or from RPC
  notifications on `events/rpc`; a button press becomes
  `input:0.event = single_push`. RPC requests and replies (`.../rpc`, the
  daemon's questions included), `<prefix>/command/...` and the debug log are
  not values. Such a device is controlled with JSON-RPC:

  ```rhai
  publish("shellydimmerg3-dcb4d9c25114/rpc", |i| #{
      id: 1, src: "smarthome", method: "Light.Set",
      params: #{ id: 0, on: true, brightness: 80, transition_duration: 5.0 },
  })
  ```

## History

Every value change of the devices in My devices is stored in a history
database, by default `history.db` (SQLite) next to `smarthome.toml`. Only changes are stored: a value that is
reported again unchanged is not written. Raw values are stored (e.g. `ON`), so
model changes also apply to old data. Recording starts when a device is added
(with its current values) and runs while the daemon is running.

- Which values are stored:
  - A device whose catalog entry lists values stores those, except the ones
    marked `history = false`. The built-in catalog does this for noisy values
    such as `linkquality` (signal strength), uptime and memory counters.
  - Values that aren't in its model ("not in model") are **not** stored. Add
    them to the model (`M`, then remove `history = false`) to store them.
  - A device without a catalog entry (a plain topic, an unknown device) stores
    everything: there's no model to choose from.
  - Online state (`availability`, `online`, `LWT`) is always stored.

  In the Values box of My devices, values that aren't stored are marked `⊘`
  ("⊘ not in history" in its title), and opening the graph of one says why;
  values stored before still show.
- Choose the backend and keep the database small in `smarthome.toml`:

  ```toml
  [history]
  backend = "sqlite"       # sqlite (default) | none
  path = "history.db"      # sqlite: database file, relative to smarthome.toml
  retention_days = 365     # default: keep everything
  ```

- Query it with any SQLite tool, e.g. the last day of one device:

  ```sh
  sqlite3 history.db "SELECT datetime(ts/1000, 'unixepoch', 'localtime'), key, coalesce(num, txt)
                      FROM samples WHERE device_id = 'z2m:0x00158d000238b3a1'
                      AND ts > (strftime('%s','now') - 86400) * 1000 ORDER BY ts"
  ```

### Adding a database backend

Storage is behind the `Backend` trait in `src/history/mod.rs`: insert, latest
value per key, recent samples, count and prune. Change detection, batched
background writes and retention are shared, so a backend only stores and
queries. To add one (e.g. PostgreSQL or InfluxDB):

1. Implement `Backend` in a new file in `src/history/` (see `sqlite.rs`).
2. Add a variant to `HistoryBackend` in `src/config.rs`, plus any settings it needs.
3. Add a match arm in `history::open`.
4. Run the shared tests on it: `conformance::run(Box::new(YourBackend::...))`.

`MemoryBackend` (in-memory, used by the tests) is a minimal example.

## Device recognition

Each device gets a type (light, dimmer, switch, plug, fan, motion, climate,
contact, remote, repeater) from its vendor and model:

1. **Catalog**: the built-in list in `src/catalog.toml`, plus your own
   `catalog.toml` next to `smarthome.toml` (your entries win).
2. **Description**: keywords in the Zigbee2MQTT description or model name
   ("Motion sensor", "bulb", "plug", ...).
3. **Properties**: what the device reports (`occupancy`, `contact`, `action`, ...).

Vendor/model come from Zigbee2MQTT's device list, Tasmota's discovery message
(module name) and the Shelly's device ID (`<model>-<id>`, from its topic, notifications or `Shelly.GetDeviceInfo`).

## Device models

A catalog entry can also describe the device's values: which keys it has and
what type each one is. The details panel then shows each value typed, with its
unit, and flags values that don't fit the model (wrong type, outside the range,
unknown enum value). Set `history = false` on a value to keep it out of the
history. Values the device hasn't reported yet show as `—`, and
values the device sends that aren't in the model are listed under "not in model"
(they aren't recorded, see [History](#history)).
That heading names the model that lacks them (vendor and model, e.g.
"2 values · Aqara RTCGQ11LM"), and each such value shows a guessed type
(`number?`, `bool?`, `text?`) from what the device sent.

`M` on My devices adds them to the model: it appends an entry for that vendor
and model to your `catalog.toml` (created if missing) with the model's values
plus the missing ones, typed by that guess and marked `# guessed`. Adding them
doesn't change what's recorded: they come in with `history = false` (remove it
to record one), except in a new entry for a device that had no model, which was
recording everything already. Being later
in the file, it wins over the built-in entry and any earlier one of yours, and
it applies at once to every device of that model. Then refine it by hand: a
unit, a range, an enum's `values`, `access = "readwrite"` for what can be set.
`availability` is left out, and so are values that have only been `null`.

```toml
# catalog.toml (next to smarthome.toml)
[[device]]
vendor = "Aqara"          # optional: omit to match the model from any vendor
model = "MCCGQ11LM"
kind = "contact"
name = "Aqara door & window sensor"

[[device.value]]
key = "contact"           # property key as shown in the app (ENERGY.Power, relay/0, ...)
type = "bool"             # bool | number | enum | text
description = "false = open, true = closed"

[[device.value]]
key = "battery"
type = "number"
unit = "%"                # number only: unit, min, max
min = 0
max = 100

[[device.value]]
key = "state"
type = "bool"
true_value = "ON"         # bool only: what the device sends for true/false
false_value = "OFF"       # (default: on/off, true/false, 1/0)
access = "readwrite"      # read (default) | write | readwrite

[[device.value]]
key = "action"
type = "enum"
values = ["single", "double", "hold"]   # enum only
```

The compact form `value = [ { key = "battery", type = "number", unit = "%" }, ... ]`
works too; the built-in catalog (`src/catalog.toml`) uses it. Mistakes such as
`unit` on a bool, an enum without `values`, or a key listed twice are reported
at startup with the device and value name.

The filter (`/`) in Available devices also matches type, product, vendor and model,
e.g. `/motion`.

## After a restart

The daemon picks up where it was:

- **Device values:** each device of My devices gets its last recorded values
  from the history (with their original time), so values, battery levels and
  rules are there at once instead of waiting for every device to report.
  A device's next message replaces them. Values that aren't recorded (see
  [History](#history)) and devices not in My devices aren't, so they come back only when
  reported. Without a history (`[history] enabled = false`) nothing is restored.
  Each device of My devices is recognized at once by the vendor and model it
  last reported (saved in `devices.toml`), so restored values have their
  units and types before its source reports them again. Monitors don't check
  a restored value against their threshold (it may be old): only a value
  reported since the start notifies.
  Triggers don't fire on restored values: they aren't new messages.
- **Rules and triggers:** their states are kept in `automation_state.toml`
  (next to the config): on or off, running delays, the next reminder, and how
  often each trigger fired. A delay continues where it was. If it ran out
  while the daemon was stopped, it takes effect at start: the rule turns off
  and sends its commands then, and the log says "(its delay ran out at 14:43,
  while the daemon was stopped)". A missed reminder comes once. Delete the
  file to start the rules from scratch.
- **Variables** (`variables.toml`) and the **notification log** were already
  kept.

## The notification log

The notifications are a log with levels, most important first:

| Level | What |
|---|---|
| `error` | Mistakes: a rule or trigger that can't run (and why), an automation file with an error |
| `warn` | Low batteries; monitors, unless they give another level |
| `info` | Notifications from rules and triggers (`notify`), unless they give another `level`; timers reset by hand, automations paused or resumed |
| `debug` | What the automations did: a rule turning on or off, a trigger firing, a variable changing (with the device behind it); variables and device values set by hand; devices and locations added, renamed, moved or removed |
| `trace` | Every time a rule or trigger is worked out, with its input values. A lot: only made when `file_level` or `window_level` is `trace` |

Changes made by hand name the frontend that made them after the screen, e.g.
`Automations screen · TUI pts/5` (the TUI's terminal) or
`My devices · web 192.168.86.37` (the browser's address).

A rule or trigger chooses the level of its own notification with
`level: "warn"` (any of the five; default `info`).

On the main menu, `f` opens the **filter**: a box per level, then one per
kind of source (`Monitor`, `Battery monitor`, `Automation`, `My devices`, …;
`Automation · Hall/Motion` counts as `Automation`), each with how many
notifications it has. `↑↓` and `Space` (or a click) tick and untick, `1`–`5`
tick the levels directly, `a` ticks all, `Esc`/`Enter`/`f` closes. The
panel's title says what is shown, e.g. `error, warn, debug · 1 source
hidden`. Until levels are chosen, it shows error down to `window_level`; the
choice is remembered in `tui_state.toml`. `D` dismisses the notifications
shown, not those filtered out.

The log is also written to a file, one line each, and a line when one ends
or is dismissed:

```text
2026-12-15 14:05:03.120 WARN  #42* Automation · Kitchen/Freezer | Freezer warm
2026-12-15 14:15:03.004 WARN  #42 ended
```

(`*` marks one about something that lasts, like a rule that is on.) When the
daemon starts it reads the file back, so the main menu shows what it did
before the restart; notifications about something lasting that were still
open are marked ended then (a rule still on notifies again). Configure it in
`smarthome.toml`:

```toml
[log]
file = "notifications.log"   # relative to smarthome.toml; "" for no file
file_level = "debug"         # the least important written to the file
window_level = "info"        # the least important the main menu shows at first
max_size_mb = 10             # then it is moved to notifications.log.1
```

## Automations

For a short reference of all fields and helpers, see the
[script cheat sheet](docs/scripts.md).

Automation rules are written in [Rhai](https://rhai.rs) scripts: every
`.rhai` file in the folder `scripts/automation` next to the config. The daemon
creates the folder with `examples.rhai` (commented examples) the first time it
runs, and picks up new, changed and removed files while it runs. Split your
rules over files as you like, e.g. one per room. (An `automations.rhai` next to
the config, from before the folder, is no longer read; the Automations screen
says so until you move it into the folder.)

Rule and trigger names belong to their file, like variables: they only have
to be unique within it, so several files can each have a `Light`, `Day` or
`Movement`. In the log and in notifications a rule or trigger is named with its
file (without `.rhai`), e.g. `yttergang_lys/Light turned on`; on the
Automations screen it's listed by name under its file. `rule_state("Light")`
and `restart: ["Light"]` mean the rule of that name in the same file; failing
that, the one rule of that name in another file; if several other files have
one, write which: `rule_state("bad_1etg/Light")`.

A file with a mistake is reported on the Automations screen
(with a ✖ at its name) and keeps its last good version running; the other files
go on. A file that doesn't fit with the others (a global name that another file
already has, a reference to something that isn't there or that means rules in
several files, rules of several files using each other in a loop) is left out
and reported; files that were already running win over a new one. (A new file
whose rule would make a running file's `rule_state("Light")` mean several rules
is the one left out.)

A rule is a condition that is on or off; it declares its inputs, so the
Automations screen can draw what it is connected to:

```rust
rule("Freezer warm", #{
    inputs: #{ temp: value("Kitchen/Freezer", "temperature") },
    when:   |i| i.temp > -12,
    notify: |i| `Freezer is at ${i.temp} °C`,
});

rule("Nobody home", #{
    description: "No motion in the hallway and the front door shut",
    inputs: #{ hall: value("Hallway/Motion", "occupancy"),
               door: value("Hallway/Front door", "contact") },
    when:   |i| !i.hall && i.door,
});

rule("Door opened while away", #{
    inputs: #{ away: rule_state("Nobody home"),
               back: value("Back door", "contact") },
    when:   |i| i.away && !i.back,
    notify: "The back door opened while nobody is home",
});
```

- `inputs`: `value(device, key)` is a value of a device. Name the device
  `"Location/Name"` as in My devices, or `"Name"` when only one device has
  that name; a device ID works too. `rule_state("name")` is true while that
  rule is on, so rules can build on each other (not in a loop); for a rule of
  another file, see the names above.
- `when`: a function from the inputs to `true` (on) or `false` (off). Numbers
  arrive as decimals (`21.0`), so `${i.temp}` shows `-3.0` for a whole number.
  Comparing values of different types (a text with a number) gives false.
- `notify` (optional): `true` (the rule's name), a text, or a function of the
  inputs giving the text. The notification appears when the rule turns on and
  is marked as ended when it turns off (it stays in the log until dismissed);
  a dismissed one comes back only after the rule has been off.
- `description` (optional): shown on the Automations screen.
- Timers (optional), as `seconds(n)`, `minutes(n)` or `hours(n)`:
  - `delay_on`: the condition must hold this long before the rule turns on
    ("the door has been open 5 minutes"). If it stops holding in the meantime,
    the wait starts over.
  - `delay_off`: the rule stays on this long after the condition stops
    holding ("3 minutes after the last motion"). If it holds again in the
    meantime, the rule just stays on.
  - `repeat`: while the rule is on, its notification is raised again this
    often, even if it was dismissed (needs `notify`, at most every 10 s). The
    new one takes the place of the last one from the same time on, with the
    current text.

  ```rust
  rule("Door left open", #{
      inputs:   #{ door: value("Hallway/Front door", "contact") },
      when:     |i| !i.door,
      delay_on: minutes(5),
      notify:   "The front door has been open for 5 minutes",
      repeat:   minutes(15),
  });
  ```

  - `reset`: a function of the inputs, like `when`. When it turns true, a
    running delay starts over from the full time (or, with no delay running,
    the reminder), e.g. `reset: |i| i.button == "single"` keeps a light's
    `delay_off` going. It acts when it *turns* true: a value that stays the
    same doesn't reset again.
  - `resend: true`: when smarthomed starts (once its sources have
    connected) and when the rule's file is loaded again, the rule sends its
    `control` and `send_when_on`/`send_when_off` commands for its current
    state (on or off) again, even though it didn't change. For a light that
    should match the rule after a restart or an edit, e.g. one that was
    switched by hand.

  On the Automations screen a running delay shows as a countdown next to the
  rule (`⏱ on in 3m 12s`, `⏱ off in 45s`), and the rule's timers and the
  next reminder are listed below its diagram. Timers live in the daemon: a
  restart starts them over.

  Resetting timers by hand:
  - `r` on a rule (Automations screen) starts its running delay over; with
    no delay running, it starts the reminder (repeat or snooze) over.
  - `c` ends the running delay now, so the rule follows its condition at once
    (e.g. turns off without waiting for `delay_off`). It asks first: `y` ends
    it, any other key (or a click) keeps it, so a stray key can't switch a
    light. With no delay running, it stops the reminders until the rule turns
    off (without asking).

  Both are logged at `info`, naming the frontend, e.g.
  `Automations screen · TUI pts/5 | bad_1etg/Light: delay ended by hand`.
  - `z` on an automation's notification (main menu) snoozes it: it goes away
    and comes back in an hour if the rule is still on, without repeats in
    between.

### Variables and constants

Variables hold a value between evaluations: a number, true/false or a text.
Declare each one in the file with its initial value (which also fixes its
type):

```rust
variable("away", #{ initial: false, description: "Set when leaving" });
variable("opened", #{ initial: 0 });

rule("Back door opened", #{
    inputs:      #{ back: value("Back door", "contact") },
    when:        |i| !i.back,
    set_when_on: #{ opened: |v, i| v + 1 },   // v: the variable's value now
});

rule("Opened while away", #{
    inputs: #{ away: variable("away"), n: variable("opened") },
    when:   |i| i.away && i.n > 0,
    notify: |i| `The back door was opened ${i.n} times while away`,
    set_when_off: #{ opened: 0 },             // or just the new value
});
```

- Rules read a variable as an input, `variable("name")`, like a device value.
- `set_when_on` / `set_when_off` set variables when the rule *turns* on or
  off (not when the daemon starts, nor while it stays on). Each entry is a
  function of the variable's current value and the inputs, or a fixed value.
  The new value must be of the variable's type. Rules reading the variable are
  worked out again at once; rules that keep changing variables back and forth
  are stopped after 10 rounds with an error.
- On the Automations screen the variables have a column of their own,
  between the rules and the diagram. It shows the variables in scope of what
  is selected in the rule box: the global ones and the selected file's own
  (a rule or trigger counts as its file), e.g. " Variables · yttergang.rhai
  (3) ". Those the selected rule or trigger reads or sets are marked `◂`.
  `Tab` moves there; `Enter` switches a true/false variable, or lets you type
  a new number or text (`Enter` sets it, `Esc` cancels). The right side then
  shows the variable's value and which rules set and read it. The groups
  fold like the rule box's files: `Enter`/`Space` (or a click) on a group's
  name collapses or expands it, and there `←`/`→` collapse/expand and `-`/`+`
  do all groups (on a variable these keys still step numbers). A selected
  group shows its variables, their values and who sets and reads them. The
  folds are remembered in `tui_state.toml`, apart from the rule box's. In diagrams a
  variable shows which rules set it (`variable opened ← Back door opened`).
- The values are kept in `variables.toml` next to the config, so they survive
  a restart. A variable whose type changed in the file starts from its initial
  value.
- **Ranges**: a number variable can have `min` and `max` (either alone works
  too) and a `step`:
  `variable("level", #{ initial: 50, min: 0, max: 100, step: 10 });`. A value
  outside the range is refused, whether a rule, a trigger or you set it: the
  rule or trigger shows the error ("level must be from 0 to 100, not 110") and
  the variable keeps its value. The initial value must be inside. With a
  `step`, `←→` (or `+`/`-`) on the Automations screen change it by that much,
  stopping at the ends; `Enter` still lets you type a value.
- **Scope**: a variable belongs to its file. Other files can't see it, and can
  have their own variable of the same name (in `variables.toml` it is saved as
  `"file.rhai::name"`, so renaming the file starts it over). Declare it with
  `global: true` to share it with all files; a file's own variable can't have
  the name of a global one. On the Automations screen the variables are listed
  under "Global" and under their file.

### Enumerations

An enumeration is a type with a list of values; a variable of it holds one of
them:

```rust
enumeration("Mode", ["home", "away", "night"], #{ global: true });
variable("mode", #{ type: "Mode", initial: "home", global: true });

rule("Lights off at night", #{
    inputs: #{ mode: variable("mode") },
    when:   |i| i.mode == "night",
});
```

In scripts the values are texts (`i.mode == "away"`). Setting a value that
isn't in the list (by a rule or by hand) is refused with an error, and the
initial value must be one of them. On the Automations screen, `Enter` on the
variable lists its values to pick from. Like variables, an enumeration belongs
to its file unless declared with `#{ global: true }`; a variable uses its
file's enumeration of that name, else the global one.

Constants at the top of a file (`const LIMIT = -12;`) can be used by name in
its rules, and in its own `fn` functions as `global::LIMIT` (Rhai functions
can't see outside variables otherwise). Constants and `fn` functions belong to
their file.

### Triggers

A rule is a condition that is on or off. A trigger instead fires at a moment:
each time one of its inputs changes, e.g. a button is pressed.

```rust
trigger("Button pressed", #{
    inputs:  #{ b: value("Hallway/Button", "action"), n: variable("presses") },
    on:      ["b"],                          // optional: the inputs that fire it
    when:    |i, old| i.b == "single",       // optional filter
    set:     #{ presses: |v, i| v + 1 },     // set variables
    notify:  |i| `Pressed ${i.b}`,           // raise a notification
    restart: ["Hall light"],                 // restart rules' timers
});
```

- **What fires it:** a device value fires it on **every message** that has the
  value, also when it is the same as before (a button pressed twice fires
  twice), but not a message that clears it (no value). A variable or
  `rule_state` input fires it when its value changes. It doesn't fire when the
  daemon starts or a file is reloaded, unless it has an `app_state()` input
  (see [What smarthomed is doing](#what-smarthomed-is-doing)).
- **`on`** names the inputs that fire it; the others are only read. Without
  `on`, every input fires it except the variables it sets itself (so it
  doesn't fire itself).
- **`when`** (optional) decides whether it acts this time. Its functions may
  take the values before the change as a last argument: `|i, old|` for `when`
  and `notify`, `|v, i, old|` for `set`. A temperature jump:
  `when: |i, old| old.t != () && i.t - old.t > 2`. Inputs without a value are
  `()`.
- **What it does** (at least one): `set` variables (as `set_when_on`; all or
  none of them are set when one fails), `notify` (a notification for each firing), and `restart` rules' timers (as `r`
  does on the Automations screen: a running delay starts over, else the
  reminder).
- On the Automations screen triggers are listed under their file with `↯`
  and how often they fired, e.g. `↯ Doorbell 3×`; a trigger that just fired
  is yellow for a few seconds, one with a problem red. The diagram shows
  their inputs and what they do; below, how often they fired since the daemon
  started and when last. A trigger and a rule can't have the same name.
- Rules see the variables a trigger set at once; a trigger that keeps firing
  itself through variables is stopped like rules are (after 10 rounds).

A rule is worked out again when one of its inputs changes. Until every input
has a value it is "waiting" and keeps its notification as it was. Renaming or
moving a device that a rule names turns the rule into an error (saying which
name it can't find) until the file is fixed. Rule names must be unique
(ignoring case). If the file has an error, the screen says so and the last good
rules stay in use; scripts are limited in how much work they may do, like the
battery profiles.

### Time of day

`clock()` is an input with the local time:

```rust
rule("Night light", #{
    inputs: #{ m: value("Bad 1.etg/Motion", "occupancy"), t: clock() },
    when:   |i| i.m && (i.t.hour >= 22 || i.t.hour < 6),
});

rule("Outside light", #{
    inputs: #{ t: clock() },
    when:   |i| i.t.minutes >= i.t.sunset - 30 && i.t.hour < 23,
});

trigger("Morning", #{
    inputs: #{ t: clock() },
    on:     ["t"],
    when:   |i| i.t.time == "07:00" && !i.t.weekend,
    notify: "Good morning",
});
```

- **`i.t` has:**
  - `hour` and `minute`;
  - `minutes`, the minutes since midnight, e.g. `i.t.minutes >= 22*60 + 30` for 22:30;
  - `time` as text (`"22:14"`) and `date` (`"2026-12-15"`);
  - `weekday`, from 1 (Monday) to 7 (Sunday), and `weekend` (true on Saturday and Sunday).
- **The sun:** with `[home]` in `smarthome.toml`, scripts also get `sunrise` and `sunset` (minutes since midnight, local time, for today) and `sun_up` (true between them). With midnight sun, sunrise is 0 and sunset 1440. In polar night both are 720 and `sun_up` is false. Without `[home]` these fields are missing.
- **Rules** using the clock are worked out again every minute, so a time window opens and closes on its own.
- **Triggers:** the clock fires a trigger only when you name it in `on`, and then it fires every minute: use `when` to pick the minute. Without `on`, a trigger fires on its other inputs and can read the time.

### What smarthomed is doing

`app_state()` is an input with what smarthomed is doing, as text:

| Value | When |
|---|---|
| `"start"` | smarthomed has just started: until every source has connected (at most 30 s) |
| `"reload"` | this file has just been loaded again (saved): one pass of its rules and triggers |
| `"running"` | the rest of the time |
| `"stopping"` | smarthomed is stopping: a last pass; its commands get a second to go out |

```rust
trigger("Oppstart", #{
    inputs: #{ s: app_state() },
    when:   |i| i.s == "start",
    notify: "smarthomed startet",
});

rule("Lys kjeller gang", #{
    inputs: #{ s: app_state(), m: value("Kjeller gang/Motion", "occupancy") },
    // On at a start or reload; then off after the delay if nobody is there.
    when:   |i| i.s == "start" || i.s == "reload" || i.m,
    delay_off: minutes(10),
    control: [ device("Kjeller gang/Lys", "relay/0", "on", "off") ],
});
```

A trigger fires when the value changes, also on its first value ("start" or
"reload"). At a start the device values are those from the history until the
devices report again. Compare with the values you need (`i.s == "start"`):
more values may be added later.

### Controlling devices

Rules and triggers can send commands to devices:

```rust
rule("Hall light", #{
    inputs:  #{ m: value("Hallway/Motion", "occupancy") },
    when:    |i| i.m,
    delay_off: minutes(2),
    // The lamp follows the rule: ON when it turns on, OFF when it turns off.
    control: [ device("Hallway/Lamp", "state", "ON", "OFF") ],
    // Commands sent once when it turns on (send_when_off: when it turns off).
    send_when_on: [ command("Hallway/Lamp", "brightness", |i| 200) ],
});

trigger("Fan button", #{
    inputs: #{ b: value("Kitchen/Button", "action") },
    when:   |i, old| i.b == "single",
    send:   [ command("Kitchen/Fan", "state", "TOGGLE"),
              publish("shellies/plug/relay/0/command", "on") ],
});
```

- **`control`** lists `device(device, key, on, off)`: the value the rule sets
  when it turns on and when it turns off. Leave `off` out to send only on.
  To set several values together, give maps instead:
  `device("Bad/Dimmer", #{ "light/0": "on", brightness: 80, transition: 5000 }, #{ "light/0": "off" })`.
  The mapper then makes one message of them, so the light goes straight to
  its brightness, with its transition.
- **`send_when_on`, `send_when_off`** (rules) and **`send`** (triggers) list
  commands. A value may be a function of the inputs, as `notify`:
  `command("Hall/Lamp", "brightness", |i| i.level * 2)`.
- **`command(device, key, value)`** sets a device's value;
  **`command(device, values)`** sets several together, from a map or a
  function giving one:
  `command("Yttergang/Dimmer", |i| #{ "light:0.output": true, "light:0.brightness": i.b, transition: i.t })`.
  The device's
  [mapper](#mappers) makes the MQTT message: for Zigbee2MQTT `{"key": value}`
  to `zigbee2mqtt/<name>/set`, for a Shelly 1 `on` to
  `shellies/<name>/relay/0/command`, and so on. The device has to have been
  seen. A key the mapper (or, if it lists none, the catalog) says can't be set
  is refused with an error, as is a device no mapper is for.
- **`publish(topic, payload)`** publishes any MQTT message (not retained), for
  devices no mapper knows. A map payload is sent as JSON.
- Commands go out only when a rule turns on or off (or a trigger fires). A
  device that is switched by hand afterwards is left alone. The diagram on the
  Automations screen shows what the rule wants next to the device's value:
  green when they agree, yellow with `(now …)` when they don't.
- Each command is logged as debug ("Hall light sent Hallway/Lamp state = ON").
  A command that can't be sent is logged as an error.
- A value given by a function shows on the Automations screens as the last
  value sent, e.g. `Hallway/Lamp brightness = 200 (when on, from the script,
  sent 21:04)`. Until the rule acts it reads "not sent yet". A value worked
  out while paused says "paused, not sent". The last values are kept across a
  reload of the scripts while the rule keeps the same commands, but not across
  a restart of the daemon. In the web frontend, hover over the value to see
  its function as written in the script.
- **Pausing:** `p` on the Automations screen pauses all automations. Rules and
  triggers are still worked out and logged, but their commands aren't sent:
  the log says "paused, didn't send …". `p` again resumes them. The pause is
  for the daemon as a whole and lasts until the daemon restarts.
- **By hand:** `c` on My devices lists the values that can be set (through the
  device's mapper), with their current value. Enter switches an on/off value; for other values
  Enter opens a field (type a number or text, or choose with ←→ for a list),
  and Enter again sends it. This works while paused too.

### Mappers

(Fields and examples in short: [script cheat sheet](docs/scripts.md#mappers).)

Mappers turn "set these values of this device" into the MQTT messages the
device understands. `device(...)` and `command(...)` in rules and triggers,
and setting values by hand in My devices (TUI and web), go through them. They
are Rhai scripts in `scripts/mapper/`: when the folder doesn't exist the
daemon creates it with `zigbee2mqtt.rhai` and `shelly.rhai`. Without a mapper
for them, Zigbee2MQTT devices can't be controlled either, so keep that file
(or one of your own for them). Changes are picked up while the daemon runs; a
file with a mistake is shown at the top of the Automations screen (as
`mapper/<file>`) and logged, and its last good version stays in use.

```rust
mapper("Shelly Gen1 relay", #{
    protocol: "shelly",
    models:   ["shelly1", "shelly1pm", "shellyswitch25", "shellyplug*"],
    command:  |d, key, value| publish(`${d.prefix}/${key}/command`, if value == true || value == "on" { "on" } else { "off" }),
});
```

- **`protocol`** (`zigbee2mqtt`, `shelly`, `tasmota` or `plain`) and
  **`models`** say which devices it is for; give one or both. A model is as
  the device reports it (a Shelly's `shellydimmer2`, a Zigbee device's
  definition model); `*` stands for any text, e.g. `"shellyplus*"`. Files are
  read by name and the first mapper that fits a device is used, so a file
  named e.g. `a_mine.rhai` comes before the starter ones.
- **`command`** gets `d`, `key` and `value` and gives `publish(topic, payload)`
  or a list of them; when several values are set together it is called for
  each. A map payload is sent as JSON; whole numbers go out as `200`, not
  `200.0`. `throw "..."` refuses with that message.
- **`set`**, instead of `command`, gets `d` and `values`, a map of all the
  values set together (one entry when only one is), so it can make one
  message of them.
  - `d` has `id`, `name` (as discovered), `protocol`, `model`, `vendor`,
    `topics`, `values` (the device's values now) and `prefix`: the topic its
    messages are under. That is a Zigbee2MQTT device's own topic
    (`zigbee2mqtt/hall_lamp`), a Gen1 Shelly's `shellies/<name>`, a Gen2+
    Shelly's topic prefix, else what its topics have in common.
- **`keys`** (optional) lists the keys it can set. My devices offers those
  the device has (or its catalog entry lists), typed by the catalog when it
  knows them. Without `keys`, the values the catalog marks writable can be
  set.
- **`options`** (optional, with `set`) lists keys that aren't values of the
  device but go with the others, such as `transition`. They are taken only
  together with a value to set, My devices doesn't offer them, and the
  Automations diagram doesn't compare them with what the device reports. In
  the starter mappers `transition` is in milliseconds: the Zigbee2MQTT one
  sends it in seconds, as Zigbee2MQTT wants.
- The starter `shelly.rhai` covers Gen1 relays (`relay/<n>`), Gen1 dimmers
  (`light/0`, `brightness`, `transition`, together as one message to
  `light/0/set`) and Gen2+ devices (`switch:<n>.output`, `light:<n>.output`,
  `light:<n>.brightness`, `transition`, through the `Switch.Set` and
  `Light.Set` RPC calls on `<prefix>/rpc`, one per component).
- The daemon writes the starter files only when the folder doesn't exist. To
  get newer ones, move yours away (or delete them) and restart the daemon, or
  copy them from `src/mappers/` in the source. So a rule can say
  `device("Ute/Lys", "relay/0", "on", "off")` for a Shelly 1, and
  `device("Yttergang/Dimmer", "light:0.output", true, false)` for a Shelly
  Dimmer Gen3, and the Automations diagram compares what the rule wants with
  what the device reports, as for Zigbee2MQTT.

## Code layout

- Business logic (no UI): `hub.rs` (nodes, My devices, history queries),
  `source/` (data sources; `source/mqtt/` is the MQTT one), `payload.rs`,
  `catalog.rs`, `model.rs`, `history/`, `store.rs`, `monitor.rs` (monitors:
  conditions and margins), `battery.rs` (battery profile scripts;
  `battery_profiles.rhai` there is the starter file), `automation.rs` (automation rules: each file compiled on its own, then linked;
  starter file `automations.rhai`, written as `examples.rhai`), `mapper.rs`
  (mapper scripts; the starter ones in `mappers/`).
- `daemon.rs` runs the hub and serves frontends; `protocol.rs` defines the
  messages; `client.rs` is the frontend's side of the connection.
- The TUI: `app.rs` (state and keys) and `ui/` (drawing).
- The web frontend: `web/mod.rs` (the HTTP server, login, and a WebSocket per
  browser that passes the protocol's messages on) and `web/static/` (the page,
  plain JavaScript without a build step, built into the binary).

The protocol is one JSON object per line over the socket. A frontend asks for a
snapshot of the state, then receives every change as an event; changes and
history queries are requests with a reply. Another frontend (a web page, a
phone app) can use the same messages; see `protocol.rs`.

## Development

    cargo test
    cargo run --example harvest_dump -- 10   # headless: listen 10 s, print all nodes

## License

MIT; see [LICENSE](LICENSE). You may use, change and share the code freely,
also in your own products, as long as the copyright notice comes along.

Patches and improvements are welcome (send them back if you like), but that
is not required: forks are free to go their own way.
