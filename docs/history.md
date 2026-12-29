# History

Every value change of the devices in My devices is stored in a database.

- **Only changes** are stored: a value reported again unchanged isn't written.
- **Raw values** are stored (e.g. `ON`), so a changed device model also applies
  to old data.
- **Recording** starts when a device is added, with its current values, and
  runs while the daemon runs.
- **Viewing:** the History screen in the [TUI](tui.md#history) and the
  [web frontend](web.md#history).

## What is stored

| Device | Stored |
|---|---|
| With a model in the catalog | The model's values, except those marked `history = false`. The built-in catalog does this for noisy values such as `linkquality`, uptime and memory counters. |
| Values not in its model | Not stored. Add them to the model (`M`, then remove `history = false`) to store them. |
| Without a model (a plain topic, an unknown device) | Everything. |
| Online state (`availability`, `online`, `LWT`) | Always. |

In My devices, values that aren't stored are marked `⊘`. Values stored before
still show.

## Settings

```toml
[history]
backend = "sqlite"       # sqlite (default) | none (no history)
path = "history.db"      # sqlite: the database file, relative to smarthome.toml
retention_days = 365     # delete older changes; default: keep everything
```

## Querying

Any SQLite tool works. The last day of one device:

```sh
sqlite3 history.db "SELECT datetime(ts/1000, 'unixepoch', 'localtime'), key, coalesce(num, txt)
                    FROM samples WHERE device_id = 'z2m:0x00158d000238b3a1'
                    AND ts > (strftime('%s','now') - 86400) * 1000 ORDER BY ts"
```

Other databases can be added: [Development](development.md#adding-a-database-backend).
