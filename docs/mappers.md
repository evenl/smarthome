# Mappers

A mapper turns "set these values of this device" into the messages the device
understands. Everything that sets device values goes through one:

- `device(…)` and `command(…)` in [automations](automations.md#controlling-devices);
- setting values by hand in My devices, in the TUI and on the web page.

Mappers are [Rhai](https://rhai.rs) scripts in `scripts/mapper/`, next to the
config.

- **Starter files:** when the folder doesn't exist, the daemon creates it with
  `zigbee2mqtt.rhai` and `shelly.rhai`. Without a mapper, Zigbee2MQTT devices
  can't be controlled either, so keep that file (or one of your own).
- **Newer starter files:** they are only written when the folder doesn't exist.
  To get newer ones, move yours away and restart the daemon, or copy them from
  `src/mappers/` in the source.
- **Reloading:** changes are picked up while the daemon runs. A file with a
  mistake is shown at the top of the Automations screen (as `mapper/<file>`)
  and logged, and its last good version stays in use.
- **Order:** files are read by name, and the first mapper that fits a device is
  used. A file named e.g. `a_mine.rhai` comes before the starter ones.

All fields on one page: [script cheat sheet](scripts.md#mappers).

## A mapper

```rust
mapper("Shelly Gen1 relay", #{
    protocol: "shelly",
    models:   ["shelly1", "shelly1pm", "shellyswitch25", "shellyplug*"],
    command:  |d, key, value| publish(`${d.prefix}/${key}/command`,
                                      if value == true || value == "on" { "on" } else { "off" }),
});
```

| Field | |
|---|---|
| `protocol` | `"zigbee2mqtt"`, `"shelly"`, `"tasmota"` or `"plain"`. With `models`, or instead of it. |
| `models` | The models it is for, as the device reports them (`shellydimmer2`, a Zigbee definition model). `*` stands for any text: `"shellyplus*"`. |
| `command` | `\|d, key, value\|`: called for each value set. |
| `set` | `\|d, values\|`, instead of `command`: all values set together, as a map, so it can make one message of them. |
| `keys` | Optional: the keys it can set. My devices offers those. Without `keys`, the values the catalog marks writable can be set. |
| `options` | Optional, with `set`: keys that aren't values of the device but go along with them, such as `transition`. |
| `description` | |

- `command` and `set` return `publish(topic, payload)` or a list of them.
- A map payload is sent as JSON. Whole numbers go out as `200`, not `200.0`.
- `throw "…"` refuses with that message.
- **Options** are only taken together with a value to set. My devices doesn't
  offer them, and the Automations diagram doesn't compare them with what the
  device reports.

## The device, `d`

| Field | |
|---|---|
| `id`, `name` | The device ID and discovered name |
| `protocol`, `model`, `vendor` | |
| `prefix` | The topic its messages are under: a Zigbee2MQTT device's own topic (`zigbee2mqtt/hall_lamp`), a Gen1 Shelly's `shellies/<name>`, a Gen2+ Shelly's prefix, else what its topics have in common |
| `topics` | Its topics |
| `values` | Its values now |

## The starter mappers

| File | Covers |
|---|---|
| `zigbee2mqtt.rhai` | All Zigbee2MQTT devices: one JSON message to `<prefix>/set`. `transition` is given in ms and sent in seconds. |
| `shelly.rhai` | Gen1 relays (`relay/<n>`); Gen1 dimmers (`light/0`, `brightness`, `transition`, as one message to `light/0/set`); Gen2+ devices (`switch:<n>.output`, `light:<n>.output`, `light:<n>.brightness`, `transition`, through `Switch.Set` and `Light.Set` on `<prefix>/rpc`) |

In all starter mappers `transition` is in milliseconds. So a rule can say:

```rust
device("Outside/Light", "relay/0", "on", "off")              // a Shelly 1
device("Porch/Dimmer", "light:0.output", true, false)        // a Shelly Dimmer Gen3
device("Bathroom/Dimmer", #{ "light/0": "on", brightness: 80, transition: 5000 },
                          #{ "light/0": "off" })             // a Gen1 dimmer, one message
```

and the Automations diagram compares what the rule wants with what the device
reports.

## Without a mapper

For a device no mapper knows, an automation can send the message itself with
`publish(topic, payload)`. A Gen2+ Shelly, by JSON-RPC:

```rust
publish("shellydimmerg3-dcb4d9c25114/rpc", |i| #{
    id: 1, src: "smarthome", method: "Light.Set",
    params: #{ id: 0, on: true, brightness: 80, transition_duration: 5.0 },
})
```
