# The web frontend

`smarthome-web` serves a web page for the browser, behind a password. It
connects to the daemon like the TUI, so both show and change the same state.
How to set it up: [Setup](setup.md#the-web-frontend).

- It needs the daemon running. Until then the page says so; it reconnects by
  itself.
- It is plain HTTP, meant for the home network. Don't open the port to the
  internet.
- The browser remembers the filters, sort orders and what is folded.
- Changes made here are logged with the browser's address, e.g.
  `Automations screen · web 192.168.86.37`.

## Pages

### Notifications

The log, with the level and source filter, dismiss and snooze. See
[Notifications](notifications.md).

### Configuration

Three tabs, as in the TUI:

| Tab | |
|---|---|
| Available devices | The discovered devices not added yet, with a filter (ID, type, product, vendor, model), and My devices below. Select one to see its values. Add it with a name (the product name is suggested) and a location. |
| My devices | Details and values. Set values, rename, choose the location, remove (asks first). A value's name, underlined, opens its history; **History** opens the device's. |
| Locations | Each location with its ID and devices, and "No location". Add (a name, and an ID made from it that you can change), rename, change the ID (refused while a script uses it), remove (asks first when it has devices). |

In a location list, "New location…" lets you type a new one, and "List" goes
back.

### Monitors

Shown when monitors are on. See [Devices](devices.md#monitors).

- The table of all monitors, with level bars, states, **Reported** and
  **Notify**. Click a column header to sort.
- Click a row to change the monitor in the form below it: Save, Cancel, or
  "Remove monitor" (asks first).
- "Add monitor" opens the form for a new one, with the same suggestions as the
  TUI. −/+ step the threshold.

### Dashboard

Shown when there are cards. See [Automations](automations.md#cards).

- The cards placed as `dashboard(...)` says: in rows and columns, or as many
  side by side as fit
  ([Automations](automations.md#the-dashboard-layout)). On a phone, one
  column.
- Every card, with its widgets as tiles: a switch for a toggle, a
  button per value for an enumeration's selector, −/+ for a number's, a
  slider, a button, the displays' values and the images.
- A slider shows its value while you drag it, and sets it when you let go.
- Images come from the `images/` folder next to `smarthome.toml`, and only
  after logging in. Their `text` is the tooltip.
- Sections are headings in the card; a row's tiles share the width. `size`
  makes a tile small, large (a big value) or as wide as the card. `warn` and
  `alert` colour a tile yellow or red.
- The devices of the card's location below; click one to open it in My
  devices.
- A button input on the Automations page links here.

### History

Shown when history is on. See [History](history.md).

- **Choose** a device of My devices, then **All values** (its newest 1000
  changes) or one value. Each value shows how many changes are stored and when
  it last changed.
- **The graph** of a value, with its changes below it, newest first, with how
  long each value lasted (500 at a time). Hovering over the graph shows the
  time and value.
- **Comparing:** the opened value's box is ticked. Tick up to 8 more values,
  also of other devices, to see their graphs stacked under it. Unticking the
  opened value goes back to All values. **Clear** removes the ticks. The
  browser remembers them.
- **The time window:**

  | Control | |
  |---|---|
  | 1h … 30d, all | The length |
  | ◀ ▶ | Move the window by half its length |
  | Ends at, Show | Where the window ends |
  | Now | Back to the window ending now |
  | Drag across a graph | Zoom in to that part (shown as a custom length) |

  A range button keeps the end. All values then shows the 1000 changes up to
  the end.
- **The address** holds the window (`?range=2d&end=2026-12-20T18:00`), so
  back, reload and bookmarks keep it.
- A window that ends now is fetched again when the device reports, at most
  every 5 s.

### Automations

- The rules and triggers by file (foldable), with their state.
- The selected one's inputs with live values, what it does, its timers and
  state.
- Buttons to restart or end a running delay (ending asks first) or its
  reminder.
- The variables, set right there: a switch for true/false, a list for an
  enumeration, −/+ for a number with a step, or a field.
- Pause and resume, and the files' errors at the top.

See [Automations](automations.md).
