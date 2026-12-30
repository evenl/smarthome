# smarthome

A smart home controller written in Rust.

smarthome gathers what your devices report, whatever they are connected
through, and turns it into one picture of your home: devices with typed values,
their history, and automations that react to them.

## How it works

```text
 sources ──▶ devices ──▶ values ──▶ automations ──▶ commands ──▶ devices
                           │             ▲   │
                           ▼             │   ▼
                        history     cards, variables,
                        monitors    time, app state
```

- **Sources** bring in data. A source is anything that can report device
  values and carry commands back: a message broker, a web API, a local bus. The
  rest of the program doesn't know where data came from. Today there are two
  source types, MQTT and a weather forecast; adding others is described in
  [Development](docs/development.md).
- **Devices** are discovered from what the sources report and recognized by
  type: a light, a motion sensor, a plug. A device model gives each value a
  type and unit. You choose which devices you use, and give them names and
  locations: **My devices**.
- **Values** of your devices are recorded in a **history**, and **monitors**
  watch them: a battery running low, a value passing a threshold, a device
  going quiet.
- **Automations** are small scripts of **rules** (conditions that are on or
  off) and **triggers** (that fire at a moment). Their **inputs** can be device
  values, other rules, variables, the time of day and sun, and what the
  controller itself is doing. They notify you, set variables, and send commands.
- **Cards** gather what you want at hand, on the Dashboard: toggles, selectors and
  buttons that act as inputs to the automations, and displays of values and
  texts from the sensors and rules.
- **Mappers** turn a command such as "set brightness to 80" into what a
  particular kind of device understands, so automations don't need to know.
- **Notifications** from monitors and automations are collected in one log,
  with levels.

## The programs

| Program | |
|---|---|
| `smarthomed` | The daemon. It does all the work and keeps running without a frontend. |
| `smarthome` | A terminal frontend (TUI). |
| `smarthome-web` | A web frontend, for the browser. |

The frontends talk to the daemon over a local socket and show the same state
live. Other frontends can use the same [protocol](docs/development.md).

## Documentation

| Page | |
|---|---|
| [Setup](docs/setup.md) | Building, configuring and running |
| [The TUI](docs/tui.md) | Screens and keys |
| [The web frontend](docs/web.md) | The web page |
| [Devices](docs/devices.md) | Sources, recognition, device models, monitors |
| [History](docs/history.md) | What is recorded and how to query it |
| [Notifications](docs/notifications.md) | Levels, filters, the log file |
| [Automations](docs/automations.md) | Rules, triggers, inputs, variables, controlling devices, cards |
| [Mappers](docs/mappers.md) | How commands reach devices |
| [Script cheat sheet](docs/scripts.md) | Every script field and helper on one page |
| [Development](docs/development.md) | Code layout, the protocol, adding a source |

## License

MIT; see [LICENSE](LICENSE). You may use, change and share the code freely,
also in your own products, as long as the copyright notice comes along.

Patches and improvements are welcome (send them back if you like), but that
is not required: forks are free to go their own way.
