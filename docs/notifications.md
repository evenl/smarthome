# Notifications

Monitors, automations and the daemon itself report to one log of notifications.
Every frontend sees the same log.

## Levels

Most important first:

| Level | What |
|---|---|
| `error` | Mistakes: a rule or trigger that can't run, a script file with an error |
| `warn` | Low batteries; monitors, unless they choose another level |
| `info` | Notifications from rules and triggers (`notify`), unless they choose another `level`; timers reset by hand; automations paused or resumed |
| `debug` | What the automations did: a rule turning on or off, a trigger firing, a variable changing, a command sent; values set by hand; devices and locations added, renamed, moved or removed |
| `trace` | Every time a rule or trigger is worked out, with its input values. A lot: only made when `file_level` or `window_level` is `trace`. |

## How they behave

- **A log:** notifications stay until you dismiss them, also after what they
  tell about is over. Those are greyed out with the time it ended:
  `14:03→14:10`.
- **The newest 100** of each level are kept.
- **Source:** each says where it came from, e.g. `Battery monitor`, or
  `Automation · Porch/Motion` with the device behind it. Changes made by hand
  name the screen and frontend: `My devices · web 192.168.86.37`,
  `Automations screen · TUI pts/5`.
- **Filter** by level and source, **dismiss**, and **snooze** an automation's
  notification for an hour: [TUI](tui.md#main-menu-and-notifications),
  [web](web.md#notifications).

## The log file

The log is also written to a file, a line each, plus a line when one ends or is
dismissed:

```text
2026-12-15 14:05:03.120 WARN  #42* Automation · Kitchen/Freezer | Freezer warm
2026-12-15 14:15:03.004 WARN  #42 ended
```

- `*` marks one about something that lasts, like a rule that is on.
- At start the daemon reads the file back, so the log shows what happened
  before the restart. Lasting ones that were still open are marked ended; a
  rule still on notifies again.

```toml
[log]
file = "notifications.log"   # relative to smarthome.toml; "" for no file
file_level = "debug"         # the least important written to the file
window_level = "info"        # the least important shown at first
max_size_mb = 10             # then it is moved to notifications.log.1
```
