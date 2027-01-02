# Devices

- [Sources](#sources)
- [Recognition](#recognition)
- [Device models](#device-models)
- [My devices and locations](#my-devices-and-locations)
- [Monitors](#monitors)
- [Battery profiles](#battery-profiles)

## Sources

Device data comes from the `[[source]]` entries in `smarthome.toml`. A source
turns what it receives into neutral updates, "device X reported these values",
and carries commands back. The rest of the program doesn't know where the data
came from.

- Each source has a `type`: `mqtt` (a broker) or `metno` (a weather
  forecast).
- Several sources can run at once, e.g. two brokers. Give them different
  `name`s.
- The status line shows each source's connection.
- Adding a source type: [Development](development.md#adding-a-source-type).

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

All settings are in `smarthome.example.toml`.

### MQTT

A device has a **source** (the connection it comes over) and a **protocol**
(how its messages are laid out). An MQTT source hands each message to its
**detectors**, one per protocol, in this order. The first that claims the topic
handles it.

| Protocol | Topics | Device ID |
|---|---|---|
| `zigbee2mqtt` | `zigbee2mqtt/bridge/devices`, `zigbee2mqtt/<name>[/availability]` | `z2m:<name>` |
| `tasmota` | `tasmota/discovery/<mac>/config`, `tele/<t>/...`, `stat/<t>/...` | `tasmota:<t>` |
| `shelly` | Gen1 `shellies/<model>-<id>/...`; Gen2+ `<model>-<12 hex>/...` | `shelly:<model>-<id>` |
| `teslamate` | `teslamate/[<namespace>/]cars/<id>/...` ([TeslaMate](#teslamate)) | `teslamate:<id>` |
| `plain` | anything else: the first two topic levels, e.g. `home/sensor1/temp` | `plain:home/sensor1` |

- **Choosing detectors:** all are on by default. To use only some, list them:
  `detectors = ["zigbee2mqtt", "shelly", "plain"]` (`generic` also means
  `plain`). The order stays the one above. Without `shelly`, Shelly topics
  become plain devices.
- **Values:** JSON payloads are flattened (`ENERGY.Power`, `POWER[0]`). Plain
  payloads are stored under the rest of the topic (`relay/0 = on`).
- **Commands** on the broker (`zigbee2mqtt/<name>/set`, `cmnd/...`, a Shelly's
  `.../command`) are not values and are ignored.
- The source and protocol are saved with each device and shown in its details.

### Shelly

A Shelly is `shelly:<model>-<id>`, from the device's own ID. Changing its topic
prefix keeps it the same device: name, location, history. The model
(`shellydimmer2`, `shellydimmerg3`) finds it in the catalog.
`<prefix>/online` sets it online or offline.

- **Gen1** devices publish under `shellies/<model>-<id>/`. Values are keyed by
  the rest of the topic: `relay/0 = on`, `light/0/power`. On connecting the
  daemon sends `announce` to `shellies/command`; the answers on
  `shellies/announce` add the product code (`SHDM-2`), IP address, MAC and
  firmware to the details.
- **Gen2 and later** (Plus, Pro, Gen3) publish under a topic prefix that can be
  anything. The daemon learns which device a prefix belongs to:
  - from `src` in the device's notifications on `<prefix>/events/rpc`;
  - by asking: an unknown `<x>/online` is held back up to 3 seconds while
    `Shelly.GetDeviceInfo` is sent to `<x>/rpc`. If a Shelly answers, `<x>` is
    its prefix; otherwise the message goes to the next detector. The answer
    also gives the product code, generation, firmware, MAC and prefix.
- **Gen2+ values** are named `<component>.<field>`: `light:0.output`,
  `light:0.brightness`, `wifi.rssi`. They come from `status/<component>` and
  from the notifications on `events/rpc`. A button press becomes
  `input:0.event = single_push`. RPC traffic, `<prefix>/command/...` and the
  debug log are not values.

### TeslaMate

[TeslaMate](https://docs.teslamate.org) logs Tesla cars and publishes their
status over MQTT. Pointed at your broker, each car becomes a device,
`teslamate:1` (with `MQTT_NAMESPACE`: `teslamate:<namespace>/1`), of kind
`car`, named after the car.

- **Values:** every topic, e.g. `battery_level`, `est_battery_range_km`,
  `plugged_in`, `charging_state`, `state` (online, asleep, charging,
  driving, …), `locked`, `inside_temp`, `odometer`, `geofence` (a TeslaMate
  geofence such as "Home"), `location.latitude`/`location.longitude` and
  `active_route.…`. The catalog gives their units; distances are in km.
- **Info:** the car's name, model ("Model Y"), trim, colour, VIN and software
  version are shown in its details, not as values.
- **Online** while TeslaMate reports `healthy` as true: it is logging the
  car, whether the car drives, sleeps or can't be reached (`state` is
  `offline`, a value like any other). `healthy` false, e.g. when Tesla
  refuses TeslaMate's tokens, makes it offline. If TeslaMate itself stops,
  its last `healthy` stays on the broker.
- **Empty messages** clear a value: speed and gear show "—" while the car is
  off.
- **History:** battery, ranges, state, charging, plugged in, locked, doors,
  windows, temperatures, odometer and geofence are recorded. Speed, power,
  heading, location and the charger's current and voltage aren't.
- TeslaMate keeps its messages on the broker (retained), so the car shows
  up in Available devices as soon as TeslaMate has run once.

Running TeslaMate for smarthome needs only TeslaMate and its database, not
Grafana or a broker of its own. A minimal `docker-compose.yml`, following
TeslaMate's own (check its docs for the current versions):

```yaml
services:
  teslamate:
    image: teslamate/teslamate:latest
    restart: always
    environment:
      - ENCRYPTION_KEY=...          # a long random text; keeps your Tesla tokens safe
      - DATABASE_USER=teslamate
      - DATABASE_PASS=...
      - DATABASE_NAME=teslamate
      - DATABASE_HOST=database
      - MQTT_HOST=192.168.1.10      # your broker
      # - MQTT_USERNAME=...
      # - MQTT_PASSWORD=...
    ports:
      - 4000:4000                   # TeslaMate's page: log in to Tesla, geofences
    volumes:
      - ./import:/opt/app/import
    cap_drop:
      - all
  database:
    image: postgres:19-trixie
    restart: always
    environment:
      - POSTGRES_USER=teslamate
      - POSTGRES_PASSWORD=...       # the same as DATABASE_PASS
      - POSTGRES_DB=teslamate
    volumes:
      - teslamate-db:/var/lib/postgresql
volumes:
  teslamate-db:
```

It is TeslaMate's [Docker example](https://docs.teslamate.org/docs/installation/docker)
without `grafana` and `mosquitto` (and their volumes), with `MQTT_HOST`
pointing at your broker. Then open port 4000 and sign in with an access and a
refresh token, as TeslaMate's docs describe; skip their Grafana steps. Keep
port 4000 on your home network: it has no login of its own. TeslaMate uses
Tesla's owner API, which Tesla doesn't document and could change; TeslaMate's
updates follow such changes.

```rust
rule("Car needs charging", #{
    inputs: #{ b: value("teslamate:1", "battery_level"), p: value("teslamate:1", "plugged_in"),
               at: value("teslamate:1", "geofence"), t: clock() },
    when: |i| i.b < 40 && !i.p && i.at == "Home" && i.t.hour >= 20,
    notify: |i| `The car is at ${i.b} % and not plugged in`,
});
```

### Weather forecast

A `metno` source fetches the weather forecast for a place from MET Norway, the
forecast behind yr.no. The place becomes a device, `metno:<name>`, of kind
`weather`. Add it to My devices like any other device, and use its values in
history, monitors, automations and cards.

```toml
[[source]]
type = "metno"
name = "weather"               # the device: metno:weather (default "metno")
contact = "you@example.com"    # required: an email address or a website
# latitude = 59.91             # default: from [home]
# longitude = 10.75
# altitude = 120               # metres above the sea; a better temperature
```

- **`contact` is required.** MET Norway asks every program to say who runs
  it, and refuses (403) or blocks generic ones. It goes in the User-Agent:
  `smarthome/0.1 you@example.com`.
- **How often:** the forecast is fetched when MET Norway says it may have
  changed (its `Expires`), at most every 30 minutes, a few random minutes off
  the hour. An unchanged forecast isn't sent again (`If-Modified-Since`).
  Between fetches, "now" moves on with the hour from the stored forecast.
- **Refusals:** after a 403 (refused) the source waits 6 hours, after a 429
  (too many requests) an hour. The status line shows why.
- **Credit:** the data is MET Norway's, licensed CC BY 4.0. The device's
  details say "Data from MET Norway (CC BY 4.0)", with the licence's address.

| Value | Unit | |
|---|---|---|
| `air_temperature` | °C | now |
| `relative_humidity` | % | now |
| `wind_speed`, `wind_speed_of_gust` | m/s | now |
| `wind_from_direction` | ° | where the wind comes from: 0 north, 90 east |
| `air_pressure_at_sea_level` | hPa | now |
| `cloud_area_fraction` | % | cloud cover now |
| `symbol_code` | | the weather symbol, e.g. `partlycloudy_day`, `lightrain` |
| `precipitation` | mm | in the coming hour |
| `next_6h.air_temperature_min`, `next_6h.air_temperature_max` | °C | the next 6 hours |
| `next_6h.precipitation` | mm | the next 6 hours |
| `+1h.…`, `+3h.…`, `+6h.…`, `+12h.…`, `+24h.…` | | `air_temperature`, `wind_speed`, `symbol_code` and `precipitation` that many hours ahead |

- Only the values of now are recorded in the history; the forecast ahead
  changes every hour.
- Far ahead the forecast has 6-hour steps, so `+24h.…` may be a little later
  than 24 hours, and has no `precipitation` there.

```rust
// Close the awning when gusts are on their way.
rule("Windy", #{
    inputs: #{ gust: value("metno:weather", "+3h.wind_speed") },
    when: |i| i.gust > 10,
});
```

## Recognition

Each device gets a type (light, dimmer, switch, plug, fan, motion, climate,
contact, remote, repeater) from its vendor and model, tried in this order:

1. **Catalog:** the built-in list in `src/catalog.toml`, plus your own
   `catalog.toml` next to the config. Yours win.
2. **Description:** keywords in the Zigbee2MQTT description or model name:
   "Motion sensor", "bulb", "plug".
3. **Values:** what the device reports: `occupancy`, `contact`, `action`.

Vendor and model come from Zigbee2MQTT's device list, Tasmota's discovery
message, and the Shelly's device ID.

## Device models

A catalog entry can describe a device's values: which keys it has and their
types. The details then show each value typed, with its unit, and flag values
that don't fit (wrong type, out of range, unknown list value).

```toml
# catalog.toml, next to smarthome.toml
[[device]]
vendor = "Aqara"          # optional: omit to match the model from any vendor
model = "MCCGQ11LM"
kind = "contact"
name = "Aqara door & window sensor"

[[device.value]]
key = "contact"           # as shown in the app: ENERGY.Power, relay/0, ...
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
true_value = "ON"         # bool only: what the device sends (default: on/off, true/false, 1/0)
false_value = "OFF"
access = "readwrite"      # read (default) | write | readwrite

[[device.value]]
key = "action"
type = "enum"
values = ["single", "double", "hold"]   # enum only
```

- `history = false` on a value keeps it out of the history. The built-in
  catalog does this for noisy values such as `linkquality`.
- `access = "readwrite"` marks a value that can be set.
- The compact form `value = [ { key = "battery", type = "number", unit = "%" }, … ]`
  works too; the built-in catalog uses it.
- Mistakes (a `unit` on a bool, an enum without `values`, a key listed twice)
  are reported at startup, naming the device and value.
- Values not reported yet show as `—`.

**Values that aren't in the model** are listed under "not in model", with the
model that lacks them ("2 values · Aqara RTCGQ11LM") and a guessed type
(`number?`, `bool?`, `text?`). They aren't recorded.

`M` on My devices adds them:

- It appends an entry for that vendor and model to your `catalog.toml`, with
  the model's values plus the missing ones, typed by the guess and marked
  `# guessed`.
- They come in with `history = false`; remove it to record one. A new entry
  for a device that had no model records everything, as before.
- Being later in the file, the entry wins and applies at once to every device
  of that model. Refine it by hand: a unit, a range, `values`, `access`.
- `availability` is left out, and so are values that have only been `null`.

## My devices and locations

You choose which discovered devices to use. They get a name and a location.

- **Names:** several devices can have the same name, but not two in the same
  location (ignoring case).
- **Locations** are your rooms and areas. Each has an ID: letters, digits,
  `_` and `-`, unique ignoring case, made from the name when you add it
  (`Bad 1.etg` → `bad_1_etg`) unless you type one. Devices and scripts refer
  to it: cards as `location: "kitchen"`, rules and widgets name devices as
  `"kitchen/Freezer"`. So renaming a location changes only its name.
  Changing an ID is refused while a script uses it.
- **Removing** a device puts it back among the available ones. Its history is
  kept; its monitors are removed.
- **Saved** in `devices.toml`, with the vendor and model each device last
  reported:

```toml
[[location]]
id = "kitchen"
name = "Kitchen"

[[device]]
id = "z2m:0x00158d0003554f2b"
name = "0x00158d0003554f2b"
protocol = "zigbee2mqtt"
source = "mqtt"
friendly_name = "Motion"
location = "kitchen"
```

The daemon checks the file at start. Unknown fields, duplicate location IDs, or
a device in a location that doesn't exist stop it with an error. A location
added by hand needs a unique `id`. Locations numbered as before (`id = 1`)
get IDs from their names when the daemon starts; the file as it was is kept
as `devices.toml.bak`, and the log lists the IDs given.

## Monitors

A monitor watches a value of a device and notifies you. Monitors are off unless
`smarthome.toml` has:

```toml
[monitors]
enabled = true
```

When off, nothing is checked and `battery_profiles.rhai` isn't read. Monitors
you set up are kept in `devices.toml` (`[[monitor]]`) for when they're turned
on again.

**Types:**

| Type | |
|---|---|
| battery | The value (e.g. `battery` or `voltage`) becomes a level in % through a [battery profile](#battery-profiles). Notifies below a level. |
| generic | Any value. A number notifies below or above a threshold, or when it is a value. Other values notify when they are a value: a door that is open, a mode that is `away`. |

**Settings:**

| Setting | |
|---|---|
| Threshold | The level or value to notify at. Empty is off. |
| Level | The notification's level: error, warn (default) or info. |
| Margin | How far back past the threshold the value must go before the notification ends, so a value hovering around it doesn't notify over and over. Default 5 % for batteries, 0 for others. |
| Silent | Notify when the device hasn't reported anything for this long, e.g. `24h`, at its own level. Works with or without a threshold. |
| Text | Instead of the usual text. `{value}` is replaced by the value (the level for batteries). |

- **Notifying:** once, when the condition starts to hold. A dismissed one
  stays away while it holds. When it stops holding (past the margin), the
  notification is marked as ended; the next time notifies again.
- **Silent** counts any message from the device with values, not only the
  monitor's value. Availability messages, descriptions and retained messages
  don't count. After a restart the time counts from the start until the device
  reports, so at worst it notifies one period late.
- **Suggestions** when adding: voltage before %, since a measured voltage is
  more reliable (some sensors stay at 100 %). The profile other monitors of
  the same model use, else one matching the value's range or unit.
- One monitor per value of a device.
- Notifications come from "Battery monitor" or "Monitor".

Setting them up: [TUI](tui.md#monitors), [web](web.md#monitors).

## Battery profiles

A profile turns a battery value into a level in %. Profiles are in
`battery_profiles.rhai` next to the config, a [Rhai](https://rhai.rs) script.
The daemon creates it with common profiles (percent, coin cells, AA/AAA,
Li-ion) on the first run, and picks up changes while it runs.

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

| Helper | |
|---|---|
| `linear(value, empty, full)` | A straight line |
| `curve(value, [[value, %], …])` | Straight lines between the points |

- A profile needs `empty` and `full`, or `percent` (any Rhai code, also your
  own `fn` functions). `empty` must be below `full`.
- Levels are kept within 0–100 %.
- Names must be unique, ignoring case. A monitor refers to its profile by
  name, so a change applies to every monitor using it.
- A file with a mistake is shown with the line, and the last good profiles
  stay in use. A `percent` function that fails shows its error on the monitor.
- A monitor whose profile was removed shows "no profile" until you choose
  another.
