# Script cheat sheet

Short reference for automation and mapper scripts. The longer explanations
are in [Automations](automations.md) and [Mappers](mappers.md).

Scripts are [Rhai](https://rhai.rs). Each `.rhai` file in the folder is read;
saving a file reloads it while smarthomed runs. A file with a mistake is shown
on the Automations screen and logged, and its last good version keeps running.

| Folder | What |
|---|---|
| `scripts/automation/*.rhai` | rules, triggers, variables, enumerations, cards |
| `scripts/mapper/*.rhai` | mappers: how to send values to a kind of device |

## Automations

### Inputs

What a rule or trigger reads. Declared in `inputs: #{ name: … }`, read as
`i.name`.

| Input | Value |
|---|---|
| `value(device, key)` | a device's value, e.g. `value("hall/Motion", "occupancy")`. Device as `"location_id/Name"`, `"Name"` or a device ID |
| `variable(name)` | a variable's value |
| `rule_state(name)` | `true` while that rule is on (`"file/Name"` for another file's rule if the name is ambiguous) |
| `clock()` | the local time, to the minute (see below) |
| `app_state()` | `"start"`, `"reload"`, `"running"` or `"stopping"` (see below) |
| `button(name)` | a card's button: `true` for one pass when pressed (see `card` below) |

Numbers arrive as decimals (`21.0`). An input without a value is `()`; a rule
waits until all its inputs have one.

**`clock()`** fields:

| Field | Example | |
|---|---|---|
| `hour`, `minute` | `22`, `14` | |
| `minutes` | `1334` | minutes since midnight: `i.t.minutes >= 22*60 + 30` |
| `time`, `date` | `"22:14"`, `"2026-12-15"` | |
| `weekday` | `1`…`7` | Monday = 1 |
| `weekend` | `true` | Saturday and Sunday |
| `sunrise`, `sunset` | `512`, `935` | minutes since midnight (needs `[home]` in `smarthome.toml`) |
| `sun_up` | `false` | between sunrise and sunset |

Rules with `clock()` are worked out every minute. A trigger fires on the clock
only when it is named in `on` (then every minute).

**`app_state()`** values:

| Value | When |
|---|---|
| `"start"` | smarthomed just started, until every source has connected (at most 30 s) |
| `"reload"` | this file was just saved: one pass |
| `"running"` | the rest of the time |
| `"stopping"` | smarthomed is stopping: a last pass, its commands get 1 s to go out |

### `rule(name, #{ … })`

A condition that is on or off. Commands go out when it *turns* on or off.

| Field | Takes | |
|---|---|---|
| `inputs` | `#{ m: value(…), … }` | required |
| `when` | `\|i\| i.m == true` | required: on (`true`) or off |
| `notify` | `true`, `"text"` or `\|i\| `…`` | notification while on (`true`: the rule's name) |
| `level` | `"error"`, `"warn"`, `"info"`, `"debug"`, `"trace"` | the notification's level (default `"info"`) |
| `delay_on` | `minutes(5)` | the condition must hold this long first |
| `delay_off` | `minutes(10)` | stays on this long after the condition stops |
| `repeat` | `minutes(15)` | raise the notification again this often (needs `notify`, at least 10 s) |
| `reset` | `\|i\| i.motion` | turning true restarts a running delay |
| `control` | `[ device(…), … ]` | devices that follow the rule: on value when on, off value when off |
| `send_when_on` | `[ command(…), publish(…) ]` | sent once when it turns on |
| `send_when_off` | `[ command(…), publish(…) ]` | sent once when it turns off |
| `set_when_on` | `#{ n: \|v, i\| v + 1 }` or `#{ n: 0 }` | set variables when it turns on (`v`: the value now) |
| `set_when_off` | as `set_when_on` | when it turns off |
| `resend` | `true` | at a start and a reload, send `control`/`send_when_*` again for its current state |
| `description` | `"text"` | shown on the Automations screen |

### `trigger(name, #{ … })`

Fires at a moment, e.g. a button press. A device value fires it on every
message that has the value (also the same value again); a variable,
`rule_state` or `app_state()` input when its value changes; a `button(name)`
input on each press.

| Field | Takes | |
|---|---|---|
| `inputs` | `#{ b: value(…), … }` | required |
| `on` | `["b"]` | the inputs that fire it (default: all but `clock()` and the variables it sets) |
| `when` | `\|i, old\| i.b == "single"` | optional filter; `old`: the values before |
| `set` | `#{ n: \|v, i, old\| v + 1 }` or `#{ n: true }` | set variables |
| `notify` | `true`, `"text"` or `\|i, old\| `…`` | a notification for each firing |
| `level` | as for rules | |
| `send` | `[ command(…), publish(…) ]` | commands |
| `restart` | `["Rule name"]` | restart those rules' delays |
| `description` | `"text"` | |

At least one of `set`, `notify`, `send` or `restart`.

### `variable(name, #{ … })` and `enumeration(…)`

```rust
variable("level", #{ initial: 50, min: 0, max: 100, step: 10 });
enumeration("Mode", ["home", "away", "night"], #{ global: true });
variable("mode", #{ type: "Mode", initial: "home", global: true });
```

| Field | |
|---|---|
| `initial` | required; also sets the type (number, `true`/`false` or text) |
| `type` | an enumeration's name: the value must be one of its values |
| `min`, `max`, `step` | for numbers: allowed range, and the step for ←→ on the Automations screen |
| `global` | `true`: shared by all files (else the file's own) |
| `description` | shown on the Automations screen |

Values are kept in `variables.toml`. Read with `variable("name")` in
`inputs`; set with `set`, `set_when_on`/`set_when_off`, or by hand on the
Automations screen. `const NAME = …;` at the top of a file is a constant
(`global::NAME` inside `fn` functions).

### `card(id, #{ … })`

```rust
card("living", #{
    title: "Living room",
    location: "living_room",
    widgets: [
        toggle("Guests", variable("guests")),
        selector("Mode", variable("mode")),
        button("Movie", "movie"),
        display("Temperature", value("living_room/Sensor", "temperature")),
        display("Status", #{ m: variable("mode") }, |i| `Mode: ${i.m}`),
    ],
});
```

| Field | Takes | |
|---|---|---|
| `title` | `"Living room"` | shown on the Dashboard (else the ID); needn't be unique |
| `widgets` | `[ toggle(…), … ]` | the widgets, in order |
| `location` | `"living_room"` | also list that location's devices, by its ID |
| `description` | `"text"` | shown under the title |

| Widget | |
|---|---|
| `toggle(label, variable(name))` | switches a `true`/`false` variable |
| `selector(label, variable(name))` | chooses an enumeration's value, or steps a number with `step` |
| `slider(label, variable(name))` | slides a number with `min` and `max`, by its `step` (else 1); set when let go |
| `button(label, name)` | a button; read it with the input `button(name)` |
| `display(label, input)` | shows an input's value: `value(…)`, `variable(…)`, `rule_state(…)`, `clock()`, … |
| `display(label, #{ inputs }, \|i\| …)` | shows the text a function works out |
| `image(label, input)` | shows the file in `images/` the value names (`.svg`, else `.png`, added) |
| `image(label, #{ inputs }, \|i\| …)` | shows the file a function names, e.g. `` `weather/${i.s}` `` |

Layout: `section(title, [ … ])` is a heading with its widgets; `row([ … ])`
puts widgets side by side.

Options, as a map after a widget's arguments, e.g.
`display("Humidity", value(…), #{ decimals: 0, alert: |v| v > 80 })`:

| Option | Takes | Widgets |
|---|---|---|
| `size` | `"small"`, `"normal"`, `"large"`, `"wide"` | all (web only) |
| `decimals` | `0`…`6` | displays of one input, number selectors, sliders |
| `unit` | `"°C"` | displays of one input, number selectors, sliders |
| `labels` | `["Open", "Closed"]` (true first) | toggles, displays of one input |
| `text` | `\|name\| sky(name)` | images: the TUI's text and the tooltip |
| `warn`, `alert` | `\|v\| v > 60` | all but buttons: yellow / red |

The ID: letters, digits, `_`, `-`, unique in all files (ignoring case). A
card needs widgets or a location.

### `dashboard([ … ])`

Where the cards go on the Dashboard, once in all files:

```rust
dashboard([
    row(["weather", column(["hall", "bathroom"])]),   // side by side; one above the other
    "garage", "office",                                // loose: as many side by side as fit
]);
```

Cards it doesn't name come last, in file order. On a phone, and in the TUI's
list, the cards go in reading order.

### Helpers

| Helper | Use |
|---|---|
| `device(dev, key, on, off)` | in `control`: `device("hall/Light", "relay/0", "on", "off")` |
| `device(dev, key, on)` | in `control`: only sent when it turns on |
| `device(dev, #{…}, #{…})` | several values, on and off: `device("bathroom/Dimmer", #{ "light/0": "on", brightness: 80, transition: 5000 }, #{ "light/0": "off" })` |
| `device(dev, #{…})` | several values, only when on |
| `command(dev, key, value)` | in `send*`: `command("hall/Lamp", "state", "TOGGLE")`; `value` may be `\|i\| …` |
| `command(dev, #{…})` | several values in one message; or `command(dev, \|i\| #{ … })` |
| `publish(topic, payload)` | any MQTT message (not retained); a map payload is sent as JSON |
| `seconds(n)`, `minutes(n)`, `hours(n)` | times for `delay_on`, `delay_off`, `repeat` |

`device(…)` and `command(…)` go through the device's mapper. In `send` of a
trigger, functions take `|i, old|`.

### Examples

Motion light, for a sensor that repeats "occupied" while someone is there:

```rust
rule("Upstairs hall light", #{
    inputs:    #{ motion: value("upstairs_hall/Motion", "occupancy") },
    when:      |i| i.motion == true,
    delay_off: minutes(10),
    control:   [ device("upstairs_hall/Ceiling switch", "relay/0", "on", "off") ],
});
```

For a sensor that only reports changes, a short pulse restarts the delay on
each new movement:

```rust
variable("motion", #{ initial: false });

trigger("Movement", #{
    inputs: #{ m: value("hobby_room/Motion", "occupancy") },
    when:   |i, old| i.m && old.m != true,
    set:    #{ motion: true },
});

trigger("Strobe", #{
    inputs: #{ m: variable("motion") },
    on:     ["m"],
    when:   |i| i.m,
    set:    #{ motion: false },
});

rule("Hobby room light", #{
    inputs:    #{ motion: variable("motion") },
    when:      |i| i.motion,
    delay_off: minutes(10),
    reset:     |i| i.motion,
    control:   [ device("hobby_room/Light", "state", "ON", "OFF") ],
});
```

Dimmer with a level by time of day, and a transition:

```rust
rule("Bathroom light", #{
    inputs:    #{ m: value("bathroom/Motion", "occupancy"), t: clock() },
    when:      |i| i.m,
    delay_off: minutes(5),
    send_when_on:  [ command("bathroom/Dimmer", |i| #{ "light/0": "on",
                         brightness: if i.t.hour >= 22 || i.t.hour < 6 { 10 } else { 80 },
                         transition: 2000 }) ],
    send_when_off: [ command("bathroom/Dimmer", "light/0", "off") ],
});
```

Button:

```rust
trigger("Button", #{
    inputs: #{ b: value("living_room/Button", "action") },
    when:   |i, old| i.b == "single",
    send:   [ command("living_room/Lamp", "state", "TOGGLE") ],
});
```

Time of day, and sending the state again after a restart or edit:

```rust
rule("Outside light", #{
    inputs:  #{ t: clock() },
    when:    |i| i.t.minutes >= i.t.sunset - 30 && i.t.hour < 23,
    resend:  true,
    control: [ device("outside/Light", "relay/0", "on", "off") ],
});
```

Notification when smarthomed starts:

```rust
trigger("Startup", #{
    inputs: #{ s: app_state() },
    when:   |i| i.s == "start",
    notify: "smarthomed started",
});
```

A temperature jump (`old` has the value before):

```rust
trigger("Freezer", #{
    inputs: #{ t: value("kitchen/Freezer", "temperature") },
    when:   |i, old| old.t != () && i.t - old.t > 2,
    notify: |i, old| `The freezer rose to ${i.t} °C`,
    level:  "warn",
});
```

## Mappers

### `mapper(name, #{ … })`

Turns "set these values of this device" into MQTT messages. Files are read by
name; the first mapper that fits a device is used (so `a_mine.rhai` comes
before the starter files).

| Field | Takes | |
|---|---|---|
| `protocol` | `"zigbee2mqtt"`, `"shelly"`, `"tasmota"` or `"plain"` | which devices (with or instead of `models`) |
| `models` | `["shelly1", "shellyplus*"]` | as the device reports its model; `*` is any text |
| `command` | `\|d, key, value\| publish(…)` | called for each value set |
| `set` | `\|d, values\| publish(…)` | instead of `command`: all values set together, as a map |
| `keys` | `["relay/0"]` | optional: the keys it can set (default: what the catalog marks writable) |
| `options` | `["transition"]` | optional, with `set`: extra keys that only go along with a value |
| `description` | `"text"` | |

`command` and `set` give `publish(topic, payload)` or a list of them.
`throw "text"` refuses with that message.

**`d`**, the device:

| Field | |
|---|---|
| `id`, `name` | e.g. `"z2m:hall_lamp"`, `"hall_lamp"` (as discovered) |
| `protocol`, `model`, `vendor` | |
| `prefix` | the topic its messages are under: `zigbee2mqtt/hall_lamp`, `shellies/shelly1-5BA810`, … |
| `topics` | its topics |
| `values` | its values now, e.g. `d.values.brightness` |

A map payload is sent as JSON; whole numbers go out as `200`, not `200.0`.

### Examples

A relay, one value at a time:

```rust
mapper("Shelly Gen1 relay", #{
    protocol: "shelly",
    models:   ["shelly1", "shelly1pm", "shellyplug*"],
    command:  |d, key, value| {
        if !key.starts_with("relay/") { throw `${key} can't be set`; }
        publish(`${d.prefix}/${key}/command`, if value == true || value == "on" { "on" } else { "off" })
    },
});
```

A dimmer, all values in one message, with a transition in ms:

```rust
mapper("Zigbee2MQTT", #{
    protocol: "zigbee2mqtt",
    options:  ["transition"],
    set:      |d, values| {
        let payload = values;
        if payload.contains("transition") { payload.transition = payload.transition / 1000.0; }
        publish(`${d.prefix}/set`, payload)
    },
});
```
