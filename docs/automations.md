# Automations

Automations are [Rhai](https://rhai.rs) scripts in `scripts/automation/`, next
to the config. Every `.rhai` file there is read. Split your rules over files as
you like, e.g. one per room.

- **Reloading:** new, changed and removed files are picked up while the daemon
  runs. Saving a file is enough.
- **Mistakes:** a file with a mistake is marked ✖ on the Automations screen and
  logged. Its last good version keeps running; the other files go on.
- **First run:** the daemon creates the folder with `examples.rhai`, a file of
  commented examples.

All fields and helpers on one page: [script cheat sheet](scripts.md).

- [Rules](#rules)
- [Timers](#timers)
- [Triggers](#triggers)
- [Variables](#variables)
- [Time of day](#time-of-day)
- [What smarthomed is doing](#what-smarthomed-is-doing)
- [Controlling devices](#controlling-devices)
- [Cards](#cards)
- [Names and files](#names-and-files)

## Rules

A rule is a condition that is on or off. It declares its inputs, so the
Automations screen can draw what it is connected to.

```rust
rule("Freezer warm", #{
    inputs: #{ temp: value("kitchen/Freezer", "temperature") },
    when:   |i| i.temp > -12,
    notify: |i| `Freezer is at ${i.temp} °C`,
});

rule("Door opened while away", #{
    inputs: #{ away: rule_state("Nobody home"),
               back: value("Back door", "contact") },
    when:   |i| i.away && !i.back,
    notify: "The back door opened while nobody is home",
});
```

### Inputs

| Input | Value |
|---|---|
| `value(device, key)` | A device's value. Name the device `"location_id/Name"` as in My devices, or `"Name"` when only one device has that name. A device ID works too. |
| `rule_state(name)` | `true` while that rule is on. Rules can build on each other, but not in a loop. |
| `variable(name)` | A variable's value. See [Variables](#variables). |
| `clock()` | The local time. See [Time of day](#time-of-day). |
| `app_state()` | What smarthomed is doing. See [What smarthomed is doing](#what-smarthomed-is-doing). |
| `button(name)` | A card's button: `true` while it is pressed. See [Cards](#cards). |

- A rule is worked out again whenever one of its inputs changes.
- Until every input has a value, the rule is "waiting" and keeps its
  notification as it was.
- Numbers arrive as decimals (`21.0`), so `${i.temp}` shows `-3.0` for a whole
  number.
- Comparing values of different types (a text with a number) gives `false`.
- A device that is renamed or moved turns the rule into an error, naming what
  it can't find, until the file is fixed.

### Fields

| Field | |
|---|---|
| `inputs` | Required. A map of name → input. |
| `when` | Required. A function from the inputs to `true` (on) or `false` (off). |
| `notify` | `true` (the rule's name), a text, or a function of the inputs giving the text. |
| `level` | The notification's level: `"error"`, `"warn"`, `"info"` (default), `"debug"` or `"trace"`. |
| `description` | Shown on the Automations screen. |
| `delay_on`, `delay_off`, `repeat`, `reset` | See [Timers](#timers). |
| `set_when_on`, `set_when_off` | Set variables. See [Variables](#variables). |
| `control`, `send_when_on`, `send_when_off`, `resend` | Send commands. See [Controlling devices](#controlling-devices). |

### Notifications

- A rule's notification appears when the rule turns on.
- It is marked as ended when the rule turns off. It stays in the log until you
  dismiss it.
- A dismissed notification comes back only after the rule has been off.
- The notification names the device behind it, e.g.
  `Automation · Porch/Motion`. That is the device whose change made the
  condition true, followed through variables and `rule_state`.

## Timers

Times are written `seconds(n)`, `minutes(n)` or `hours(n)`.

| Field | What it does |
|---|---|
| `delay_on` | The condition must hold this long before the rule turns on ("the door has been open 5 minutes"). If it stops holding meanwhile, the wait starts over. |
| `delay_off` | The rule stays on this long after the condition stops holding ("10 minutes after the last motion"). If it holds again meanwhile, the rule just stays on. |
| `repeat` | While the rule is on, its notification is raised again this often, even if it was dismissed. Needs `notify`; at most every 10 s. |
| `reset` | A function of the inputs, like `when`. When it *turns* true, a running delay starts over from the full time. With no delay running, the reminder starts over. |

```rust
rule("Door left open", #{
    inputs:   #{ door: value("hallway/Front door", "contact") },
    when:     |i| !i.door,
    delay_on: minutes(5),
    notify:   "The front door has been open for 5 minutes",
    repeat:   minutes(15),
});
```

- **On the Automations screen** a running delay shows as a countdown next to
  the rule: `⏱ on in 3m 12s`, `⏱ off in 45s`. The rule's timers and next
  reminder are listed below its diagram.
- **Restarts and reloads:** a running delay continues where it was. The
  states are kept in `automation_state.toml`. A delay that ran out while the
  daemon was stopped takes effect at the start, and the log says so: "(its
  delay ran out at 14:43, while the daemon was stopped)".

### By hand

| Key | Where | What it does |
|---|---|---|
| `r` | a rule, Automations screen | Starts its running delay over. With no delay running, starts the reminder over. |
| `c` | a rule, Automations screen | Ends the running delay now, so the rule follows its condition at once. Asks first (`y` ends it). With no delay running, stops the reminders until the rule turns off. |
| `z` | a notification, main menu | Snoozes it: it comes back in an hour if the rule is still on. |

These are logged at `info`, naming the frontend, e.g.
`Automations screen · TUI pts/5 | bathroom/Light: delay ended by hand`.

## Triggers

A rule is on or off. A trigger instead fires at a moment, e.g. when a button is
pressed.

```rust
variable("presses", #{ initial: 0 });

trigger("Button pressed", #{
    inputs:  #{ b: value("hallway/Button", "action"), n: variable("presses") },
    on:      ["b"],                          // optional: the inputs that fire it
    when:    |i, old| i.b == "single",       // optional filter
    set:     #{ presses: |v, i| v + 1 },     // set variables
    notify:  |i| `Pressed ${i.b}`,           // a notification
    restart: ["Hall light"],                 // restart rules' timers
});
```

**What fires it:**

- A **device value** fires it on every message that has the value, also when
  it is the same as before. A button pressed twice fires twice. A message that
  clears the value doesn't.
- A **variable** or **`rule_state`** input fires it when its value changes.
- An **`app_state()`** input fires it when it changes, also at a start or
  reload. Other inputs don't fire it at a start or reload.
- A **`button(name)`** input fires it each time the button is pressed.
- **`on`** names the inputs that fire it; the others are only read. Without
  `on`, every input fires it, except `clock()` and the variables it sets
  itself.
- **`clock()`** fires it only when named in `on`, and then every minute.

**Fields:**

| Field | |
|---|---|
| `when` | Optional. Decides whether it acts this time. Can take the values before the change: `\|i, old\|`. |
| `set` | Set variables: `#{ n: \|v, i, old\| v + 1 }` or a fixed value. All or none are set when one fails. |
| `notify` | A notification for each firing: `true`, a text, or `\|i, old\| …`. |
| `level` | As for rules. |
| `send` | Commands. See [Controlling devices](#controlling-devices). |
| `restart` | Rules whose running delay starts over (else their reminder), as `r` does by hand. |
| `description` | Shown on the Automations screen. |

A trigger needs at least one of `set`, `notify`, `send` or `restart`.

- **`old`:** inputs without a value are `()`. A temperature jump:
  `when: |i, old| old.t != () && i.t - old.t > 2`.
- **On the Automations screen** triggers are listed with `↯` and how often they
  fired, e.g. `↯ Doorbell 3×`. One that just fired is yellow for a few seconds;
  one with a problem is red.
- **Loops:** rules see the variables a trigger set at once. A trigger that
  keeps firing itself through variables is stopped after 10 rounds, like
  rules.

## Variables

Variables hold a value: a number, `true`/`false` or a text. Declare each one
with its initial value, which also fixes its type.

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

- **Reading:** `variable("name")` in `inputs`, like a device value.
- **Setting:** `set_when_on` / `set_when_off` set variables when the rule
  *turns* on or off: not while it stays on, and not when the daemon starts.
  Each entry is a function of the current value and the inputs, or a fixed
  value of the variable's type. Triggers use `set`. You can also set them by
  hand on the Automations screen.
- **Loops:** rules reading the variable are worked out again at once. Rules
  that keep changing variables back and forth are stopped after 10 rounds with
  an error.
- **Saved:** values are kept in `variables.toml`, so they survive a restart. A
  variable whose type changed starts from its initial value.
- **Ranges:** a number can have `min`, `max` and `step`:
  `variable("level", #{ initial: 50, min: 0, max: 100, step: 10 });`. A value
  outside the range is refused, whoever sets it: the rule or trigger shows the
  error and the variable keeps its value. `step` is how much `←→` change it on
  the Automations screen.
- **Scope:** a variable belongs to its file. Other files can't see it and can
  have their own of the same name. In `variables.toml` it is saved as
  `"file.rhai::name"`, so renaming the file starts it over. `global: true`
  shares it with all files.

### Enumerations

An enumeration is a type with a list of values. A variable of it holds one of
them.

```rust
enumeration("Mode", ["home", "away", "night"], #{ global: true });
variable("mode", #{ type: "Mode", initial: "home", global: true });

rule("Night", #{
    inputs: #{ mode: variable("mode") },
    when:   |i| i.mode == "night",
});
```

- In scripts the values are texts: `i.mode == "away"`.
- A value that isn't in the list is refused, and the initial value must be one
  of them.
- An enumeration belongs to its file unless it has `global: true`. A variable
  uses its file's enumeration of that name, else the global one.

### Constants and functions

- `const LIMIT = -12;` at the top of a file can be used by name in its rules.
- Inside your own `fn` functions write `global::LIMIT`: Rhai functions can't
  see outside variables otherwise.
- Constants and `fn` functions belong to their file.

## Time of day

`clock()` is an input with the local time, to the minute.

```rust
rule("Night light", #{
    inputs: #{ m: value("bathroom/Motion", "occupancy"), t: clock() },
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

| Field | |
|---|---|
| `hour`, `minute` | |
| `minutes` | Minutes since midnight: `i.t.minutes >= 22*60 + 30` is 22:30 or later. |
| `time`, `date` | `"22:14"`, `"2026-12-15"` |
| `weekday`, `weekend` | 1 (Monday) to 7 (Sunday); `true` on Saturday and Sunday. |
| `sunrise`, `sunset` | Minutes since midnight, today, local time. Only with `[home]` in `smarthome.toml`. |
| `sun_up` | `true` between sunrise and sunset. Only with `[home]`. |

- Rules with `clock()` are worked out every minute, so a time window opens and
  closes on its own.
- With midnight sun, sunrise is 0 and sunset 1440. In polar night both are 720
  and `sun_up` is `false`.

```toml
[home]
latitude = 59.91
longitude = 10.75
```

## What smarthomed is doing

`app_state()` is an input with what smarthomed is doing, as text:

| Value | When |
|---|---|
| `"start"` | smarthomed has just started: until every source has connected, at most 30 s. |
| `"reload"` | This file has just been saved: one pass of its rules and triggers. |
| `"running"` | The rest of the time. |
| `"stopping"` | smarthomed is stopping: a last pass. Its commands get a second to go out. |

```rust
trigger("Startup", #{
    inputs: #{ s: app_state() },
    when:   |i| i.s == "start",
    notify: "smarthomed started",
});

rule("Basement hall light", #{
    inputs: #{ s: app_state(), m: value("basement_hall/Motion", "occupancy") },
    // On at a start or reload; then off after the delay if nobody is there.
    when:   |i| i.s == "start" || i.s == "reload" || i.m,
    delay_off: minutes(10),
    control: [ device("basement_hall/Light", "relay/0", "on", "off") ],
});
```

- A trigger fires when the value changes, also on its first value.
- At a start, device values are the ones from the history until the devices
  report again.
- Compare with the values you need (`i.s == "start"`): more values may be
  added later.

## Controlling devices

Rules and triggers can send commands to devices.

```rust
rule("Hall light", #{
    inputs:    #{ m: value("hallway/Motion", "occupancy") },
    when:      |i| i.m,
    delay_off: minutes(2),
    // The lamp follows the rule: ON when it turns on, OFF when it turns off.
    control:   [ device("hallway/Lamp", "state", "ON", "OFF") ],
    // Sent once when it turns on (send_when_off: when it turns off).
    send_when_on: [ command("hallway/Lamp", "brightness", |i| 200) ],
});

trigger("Fan button", #{
    inputs: #{ b: value("kitchen/Button", "action") },
    when:   |i, old| i.b == "single",
    send:   [ command("kitchen/Fan", "state", "TOGGLE"),
              publish("shellies/plug/relay/0/command", "on") ],
});
```

| Field | Takes | |
|---|---|---|
| `control` (rules) | `[ device(…) ]` | The device follows the rule: the on value when it turns on, the off value when it turns off. |
| `send_when_on`, `send_when_off` (rules) | `[ command(…), publish(…) ]` | Sent once when the rule turns on or off. |
| `send` (triggers) | `[ command(…), publish(…) ]` | Sent each time the trigger fires. |
| `resend` (rules) | `true` | At a start and a reload, the rule sends its commands for its current state again, even though it didn't change. |

| Helper | |
|---|---|
| `device(dev, key, on, off)` | One value. Leave out `off` to send only when it turns on. |
| `device(dev, #{…}, #{…})` | Several values together, e.g. `device("bathroom/Dimmer", #{ "light/0": "on", brightness: 80, transition: 5000 }, #{ "light/0": "off" })`. The mapper makes one message of them, so the light goes straight to its brightness. |
| `command(dev, key, value)` | Sets one value. `value` may be a function of the inputs: `\|i\| i.level * 2`. |
| `command(dev, values)` | Sets several values together, from a map or a function giving one. |
| `publish(topic, payload)` | Any MQTT message (not retained), for devices no mapper knows. A map payload is sent as JSON. |

- **Mappers:** `device()` and `command()` go through the device's
  [mapper](mappers.md), which makes the MQTT message. The device must have
  been seen. A key that can't be set, or a device no mapper is for, is
  refused with an error.
- **When:** commands go out only when a rule turns on or off, or a trigger
  fires (and with `resend`). A device switched by hand afterwards is left
  alone.
- **On the Automations screen** the diagram shows what the rule wants next to
  the device's value: green when they agree, yellow with `(now …)` when they
  don't.
- **Logged:** each command is logged as debug, e.g.
  "Hall light sent hallway/Lamp state = ON". One that can't be sent is logged
  as an error.
- **Values from functions** show as the last value sent, e.g.
  `Hallway/Lamp brightness = 200 (when on, from the script, sent 21:04)`,
  until then "not sent yet". They are kept across a reload while the rule
  keeps the same commands, not across a restart. In the web frontend, hover
  over the value to see the function.
- **Pausing:** `p` on the Automations screen pauses all automations. They are
  still worked out and logged, but nothing is sent ("paused, didn't send …").
  `p` again resumes. The pause lasts until the daemon restarts.
- **By hand:** `c` on My devices sets a device's values through its mapper,
  also while paused.

## Cards

A card gathers what you want at hand: switches and choices you set, buttons
you press, and values you watch, for a place, the weather, or anything else.
Cards are shown on the Dashboard of the [TUI](tui.md#dashboard) and the
[web page](web.md#dashboard).

```rust
enumeration("Mode", ["home", "away", "night"]);
variable("mode", #{ type: "Mode", initial: "home" });
variable("guests", #{ initial: false });
variable("level", #{ initial: 60, min: 0, max: 100, step: 10 });

card("living", #{
    title: "Living room",
    description: "Downstairs",
    location: "living_room",       // also list this location's devices (its ID)
    widgets: [
        toggle("Guests", variable("guests")),
        selector("Mode", variable("mode")),
        selector("Light level", variable("level")),
        button("Movie", "movie"),
        display("Temperature", value("living_room/Sensor", "temperature")),
        display("Movie light", rule_state("Movie light")),
        display("Status", #{ m: variable("mode"), g: variable("guests") },
                |i| if i.g { `${i.m}, with guests` } else { i.m }),
    ],
});

rule("Movie light", #{
    inputs:    #{ b: button("movie"), level: variable("level") },
    when:      |i| i.b,
    delay_off: hours(2),
    control:   [ device("living_room/Lamp", "state", "ON", "OFF") ],
    send_when_on: [ command("living_room/Lamp", "brightness", |i| i.level * 2.54) ],
});
```

| Widget | Shows | You can |
|---|---|---|
| `toggle(label, variable(name))` | on or off | switch it. The variable must hold `true`/`false`. |
| `selector(label, variable(name))` | the value | choose another: one of an enumeration's values, or −/+ for a number with a `step`. |
| `slider(label, variable(name))` | a slider from the variable's `min` to its `max` | slide it. It moves by the variable's `step` (else 1), and is set when you let go. |
| `button(label, name)` | a button | press it. Rules and triggers read it with `button(name)`. |
| `display(label, input)` | a device value (with its unit), a variable, a rule's on/off, the clock | — |
| `display(label, #{ inputs }, \|i\| …)` | the text a function works out from its inputs | — |
| `image(label, input)` | the image the input's value names, e.g. a weather symbol | — |
| `image(label, #{ inputs }, \|i\| …)` | the image a function names from its inputs | — |

**The first argument is the card's ID:** letters, digits, `_` and `-`, unique
in all files, ignoring case. `dashboard(...)` and the messages use it.

**Card fields:** `title` (what the Dashboard shows; else the ID; titles
needn't be unique), `widgets` (a list), `location` (the ID of a location in
My devices, shown in Locations; renaming the location doesn't change it) and
`description`. A card needs widgets or a location.

### Layout and options

```rust
card("bathroom", #{
    widgets: [
        section("Climate", [
            row([
                display("Temperature", value("bathroom/Sensor", "temperature"),
                        #{ decimals: 1, size: "large" }),
                display("Humidity", value("bathroom/Sensor", "humidity"),
                        #{ decimals: 0, size: "large", warn: |v| v > 60, alert: |v| v > 80 }),
            ]),
        ]),
        section("Light", [
            selector("Brightness", variable("brightness"), #{ unit: "%" }),
            toggle("Night mode", variable("night"), #{ labels: ["Night", "Day"] }),
        ]),
    ],
});
```

| | |
|---|---|
| `section(title, [ … ])` | A heading with its widgets. Widgets outside a section come where they are written, without a heading. A section can't hold a section. |
| `row([ … ])` | Its widgets side by side, sharing the width. Other widgets flow: on the web as many on a line as fit, in the TUI one per line. |

Options are a map after a widget's arguments:

| Option | Widgets | |
|---|---|---|
| `size` | all | `"small"`, `"normal"` (default), `"large"` (a big value) or `"wide"` (the whole width). Only the web page uses it. |
| `decimals` | displays of one input, selectors of a number, sliders | How many decimals a number shows, 0 to 6. Halves round up. |
| `unit` | displays of one input, selectors of a number, sliders | Shown after a number, instead of the device model's unit. |
| `labels` | toggles, displays of one input | What true and false show as: `["Open", "Closed"]`, true first. A toggle shows on/off without it. |
| `text` | images | A function of the image's name giving the text the TUI shows, and the web page's tooltip: `\|name\| sky(name)`. Without it, the name. |
| `warn`, `alert` | all but buttons | A function of the value giving `true` to show it in yellow (`warn`) or red (`alert`). `alert` is asked first. A display with a function gets its text, an image with a function its name. |

An option a widget doesn't take, or a wrong value, is refused when the file
loads, naming the options it does take.

- **Toggles and selectors** set variables, as setting them on the
  Automations screen does. So the rules that read the variable follow at
  once, and the value survives a restart.
- **A button** is `true` for one pass of the rules when pressed, then
  `false` again. A trigger with it fires once per press. A rule with
  `when: |i| i.b` turns on and starts its `delay_off`; without a delay it
  turns off at once. `reset: |i| i.b` restarts a running delay.
- **Button names** belong to their file. `button("movie")` means the file's
  own button, else the one of that name in another file.
- **A display** with a function shows "—" until all its inputs have a value.
  Numbers arrive as decimals; write `${i.n.to_int()}` for a whole number.
- **Card IDs** are shared by all files, ignoring case. The web page shows a
  card's file and ID on the right of its title.
- **Mistakes** are refused when the file is loaded, like other mistakes: a
  toggle on a variable that isn't true/false, a selector on a text or a
  number without a step, a slider on a number without `min` and `max`, an
  unknown variable or button.
- **In the log:** using a widget is logged at `debug`, from
  `Dashboard · TUI pts/5` or `Dashboard · web 192.168.86.37`.

### Images

An image widget shows a file from the `images/` folder next to
`smarthome.toml`. The value, or the function's text, is its name: a file
name, or a folder and a file name (`weather/fair_day`). Without an extension
`.svg` is tried, then `.png`; `.jpg`, `.gif` and `.webp` work when written.

```rust
// images/weather/ holds MET Norway's weather icons, named as the symbol codes.
image("Sky", #{ s: value("Weather", "symbol_code") }, |i| `weather/${i.s}`,
      #{ size: "large", text: |name| name.split("/")[1] }),
```

- **MET Norway's weather icons** are named after the `symbol_code` values,
  so they fit the [weather forecast](devices.md#weather-forecast). They're
  in the `weather/svg` and `weather/png` folders of
  `github.com/metno/weathericons`, under the MIT licence. Copy them into
  `images/weather/`.
- **On the web page** the image fills the tile: 64 pixels, 32 with `size:
  "small"` and 128 with `"large"`. `warn` and `alert` put a yellow or red
  frame around it.
- **In the TUI** a terminal can't show it: its `text`, or else its name.
- **A missing file** shows the name crossed out and why. It's logged once
  as a warning, and again if it comes back after being fixed.
- **Names** use letters, digits, `_`, `-` and `.`, with at most one folder.
  Only files in `images/` can be shown, and only after logging in.

### The Dashboard layout

Without a layout, the cards come in file order (files by name), as many side
by side as fit. `dashboard(...)` places them, best in a file of its own,
e.g. `dashboard.rhai`:

```rust
dashboard([
    row(["weather", column(["hall", "bathroom"])]),
    row(["garage"]),
    "office", "kitchen",
]);
```

| | |
|---|---|
| `row([ … ])` | Cards side by side, sharing the width, lined up at the top. |
| `column([ … ])` | Cards one above the other. |
| a card's ID | In a row or column, that card. Loose in the list, cards flow: as many side by side as fit. |

- **Rows and columns** hold card IDs, and each other, as deep as you
  like. Above: weather on the left, hall above bathroom on the right, then
  garage across the whole width, then office and kitchen side by side.
- **Cards it doesn't name** come last, in file order, flowing. A new card
  shows up without changing the layout.
- **On a narrow screen** (a phone) the cards go in one column, in reading
  order: a row left to right, a column top to bottom.
- **The TUI** lists the cards in the same reading order.
- **Mistakes** are refused when the file loads: an unknown card, a card
  named twice, or a second `dashboard(...)`, in the same file or another.
  `row(...)` in a card holds widgets; in `dashboard(...)` it holds card
  IDs. The two can't be mixed.

## Names and files

- **Names belong to their file.** Rule and trigger names only have to be
  unique within a file, ignoring case. Several files can each have a `Light`.
  A rule and a trigger can't have the same name.
- **In the log** a rule or trigger is named with its file, without `.rhai`:
  `porch/Light turned on`.
- **References:** `rule_state("Light")` and `restart: ["Light"]` mean the rule
  of that name in the same file. Failing that, the one rule of that name in
  another file. If several other files have one, write which:
  `rule_state("bathroom/Light")`.
- **Files that don't fit** with the others are left out and reported: a global
  name another file already has, a reference to something that isn't there or
  means rules in several files, or rules of several files using each other in
  a loop. Files that were already running win over a new one.
- **Limits:** scripts are limited in how much work they may do, so a loop that
  never ends is stopped with an error.
