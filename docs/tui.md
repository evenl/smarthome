# The TUI

`smarthome` is the terminal frontend. It connects to the daemon and shows its
state live. If the daemon isn't running, the status line says so, and the TUI
connects as soon as it starts.

- [Everywhere](#everywhere)
- [Main menu and notifications](#main-menu-and-notifications)
- [Configuration](#configuration)
- [Monitors](#monitors)
- [Dashboard](#dashboard)
- [Automations](#automations)
- [History](#history)

## Everywhere

| Key | |
|---|---|
| `↑↓` (`j`/`k`) | Move |
| `Enter` | Open, choose |
| `Tab` | Next box |
| `Esc` | Back |
| `1`–`9` | Choose a menu entry by number |

- **Mouse:** click menu entries, list rows and buttons. The scroll wheel moves
  the selection.
- **Selecting text:** hold `Shift` while dragging (in most terminals).
- **Remembered** in `tui_state.toml` next to the config: the notification
  filter and which groups are folded.

## Main menu and notifications

The menu has Configuration, Monitors (when they are on), Dashboard (when
there are cards), Automations and Quit.
Below it, the **Notifications** panel lists what needs your attention, newest
first.

| Key | |
|---|---|
| `Tab` | Into the notifications, and back |
| `d` / `Del` | Dismiss the selected one |
| `D` | Dismiss all that are shown (not those filtered out) |
| `z` | Snooze an automation's notification for an hour |
| `f` | The filter |

**The filter** has a box per level, then one per kind of source (`Monitor`,
`Battery monitor`, `Automation`, `My devices`, …), each with its count.

| Key | |
|---|---|
| `↑↓`, `Space` | Tick and untick (or click) |
| `1`–`5` | Tick a level directly |
| `a` | Tick all |
| `Esc`, `Enter`, `f` | Close |

The panel's title says what is shown, e.g. `error, warn, debug · 1 source
hidden`. See [Notifications](notifications.md) for the levels.

## Configuration

A menu of Available devices, My devices and Locations. `Esc` from them comes
back here.

### Available devices

Discovered devices on the left (the ones not added yet, above My devices), the
selected one's live values on the right.

| Key | |
|---|---|
| `Tab` | Switch list |
| `a` / `Enter` | Add the device |
| `d` / `Del` | Remove it (press twice) |
| `r` | Rename |
| `l` | Location |
| `/` | Filter, also on type, product, vendor and model (`/motion`) |

**Adding** asks for a name, filled in with the product name, and a location
(`Tab` to get there):

- Several devices can have the same name, but not two in the same location
  (ignoring case). Empty uses the discovered name.
- In the location field, `↑↓` steps through your locations, or type a new name
  to create it.

### My devices

A table of your devices (name, location, type, vendor), with the selected
one's details and values.

| Key | |
|---|---|
| `r` / `Enter` | Rename |
| `l` | Location: pick one, "No location", or "New location…" |
| `h` | History |
| `c` | Set a value (see below) |
| `M` | Add the values that aren't in the model to your catalog (see [Devices](devices.md#device-models)) |
| `d` / `Del` | Remove (press twice). It goes back to Available; its history is kept. |
| `s` / `S` | Sort by the next column / reverse (or click a header) |
| `Tab` | Into the Values box |

- **Sorting:** devices without a value in the sort column go last.
- **The Values box:** `↑↓`, `PgUp`/`PgDn` and `Home`/`End` scroll. `Enter` or
  `h` opens the value's graph; clicking a value does too. When not all fit,
  the title says which are shown: "Values (12–30 of 41)". Values marked `⊘`
  aren't recorded.
- **Setting values:** `c` lists the values that can be set, with their current
  value. `Enter` switches an on/off value. For others, `Enter` opens a field:
  type a number or text, or choose with `←→` from a list. `Enter` sends it.
  This works while automations are paused, too.

### Locations

Your places (rooms, areas) with their IDs and the devices in each. "No
location" lists the rest.

| Key | |
|---|---|
| `a` | Add: a name, and the ID scripts use (made from the name; `Tab` to type your own) |
| `r` / `Enter` | Rename; the ID stays |
| `i` | Change the ID. Refused while a script uses it: change the script first. |
| `d` / `Del` | Remove. Its devices are left without a location; with devices in it, press twice. |

## Monitors

A row per monitor, lowest battery level first. Shown only when monitors are
on; see [Devices](devices.md#monitors) for what they do.

| Column | |
|---|---|
| Level / state | A bar for batteries, red at the low end to green at the high end. For generic monitors: `ok`, `● notifying` or `● silent 26h`. |
| Value | The value now |
| Reported | How long ago the device last reported anything: `3m ago`, or `not yet` since the start. Coloured while silent too long. |
| Notify | When it notifies: `< 20 %`, `> 25 °C`, `is on`. Coloured while it does. |

Monitors without a level or threshold stay last when sorting.

| Key | |
|---|---|
| `a` | Add |
| `e` / `Enter` | Change |
| `d` / `Del` | Remove (press twice) |
| `s` / `S` | Sort (or click a header) |

**The form:** `Tab` moves between the fields; `Enter` saves from any field.

| Field | Keys |
|---|---|
| Type | `↑↓`: battery or generic |
| Device | `Space` or `↑↓` opens the list of My devices |
| Value | `↑↓` steps through the device's values, or type one. `(any)` (generic, last entry) watches only for silence. |
| Profile (battery) | `Space` or `↑↓` opens the list |
| Notify (generic) | `↑↓`: below, above or is |
| Threshold | `↑↓` steps (5 % for batteries, 1 for numbers, the choices for on/off and lists), or type it. Empty is off. |
| Level | `↑↓`: error, warn, info |
| Margin | type it |
| Silent, and its level | `↑↓` steps through 1h, 6h, 12h, 1d, 2d, 7d and off, or type e.g. `1d12h` |
| Text | type it; `{value}` is replaced by the value |

## Dashboard

The cards on the left, in the Dashboard layout's reading order
([Automations](automations.md#the-dashboard-layout)); the selected card's widgets on
the right, and below them the devices of its location. How to make cards:
[Automations](automations.md#cards).

| Key | |
|---|---|
| `↑↓` | Choose a card |
| `Tab` / `Enter` / `→` | Into the widgets |
| `↑↓` | Choose a widget |
| `Enter` / `Space` | Switch a toggle, press a button, a selector's next value (or click the widget) |
| `←→`, `-`/`+` | A selector's previous or next value; a slider a step |
| `PgUp` / `PgDn` | A slider a tenth of its range (or click on its bar) |
| `Tab` / `Esc` | Back to the cards |

A selector of an enumeration lists all its values, the current one marked. A
display shows its value, or `—` until it has one, or its error in red. An
image shows its `text`, or else its name.

Sections are headings; a row's widgets share one line. A value is yellow or
red when its `warn` or `alert` says so. `size` is only used on the web page.

## Automations

The rules and triggers of the automation files, grouped by file. A dot shows
each rule's state: green on, grey off, yellow waiting for an input, red error.
Triggers are marked `↯` with how often they fired. Next to the list, a diagram
of the selected one: its inputs with live values, the rules feeding it, and
what it does.

| Key | |
|---|---|
| `r` | Restart the rule's running delay (else its reminder) |
| `c` | End the running delay now (asks first; `y` ends it) |
| `p` | Pause or resume all automations |
| `m` | A map of all rules (`↑↓` scrolls); `m` again goes back |
| `Tab` | To the variables column |

**Folding files:** each file name is a row of its own.

| Key | |
|---|---|
| `Enter` / `Space` | Fold or unfold the file (or click its name) |
| `←` / `→` | Fold / unfold the file you're in |
| `-` / `+` | Fold / unfold all |

A folded file shows how many rules and triggers it holds and a dot for the most
important state inside. With its name selected, the right side lists them.

**The variables column** shows the variables in scope of what is selected: the
global ones and the selected file's own. Those the selected rule or trigger
reads or sets are marked `◂`.

| Key | |
|---|---|
| `Enter` | Switch a true/false variable; pick from an enumeration's values; or type a number or text (`Enter` sets, `Esc` cancels) |
| `←→`, `+`/`-` | Change a number by its `step` |

Groups fold as files do. In diagrams a variable shows which rules set it:
`variable opened ← Back door opened`. See [Automations](automations.md) for
writing rules.

## History

The value changes of one device. Its values that have history are listed on the
left, `All values` first. Pick one to see its graph and its changes, with how
long each value lasted.

| Key | |
|---|---|
| `1`–`9` | Range: 1h, 2h, 6h, 12h, 24h, 2d, 7d, 30d, all |
| `+` / `-` | Zoom in / out |
| `Space` | Mark the value to compare (again to unmark) |
| `o` | Another device of My devices, keeping the marks |
| `x` | Clear the marks |
| `Tab` | Switch list |

- **The graph** draws steps from the value in effect at the start of the
  range, since only changes are stored. Busy values are thinned to the low and
  high of each time slice, so short spikes stay visible.
- **Comparing:** up to 8 marked values, also of different devices, are shown
  as graphs stacked over the same range, each with its own scale. Text values
  show their latest value instead. Marks stay while the TUI runs.
- The last range is remembered.
