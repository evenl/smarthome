// The smarthome web app: the daemon's state over a WebSocket, drawn as
// pages. The protocol is the daemon's own (see src/protocol.rs); the web
// server wraps what the daemon sends as {type: "server", msg}.

const LEVELS = ["error", "warn", "info", "debug", "trace"];
const SORT_COLUMNS = ["Name", "Location", "Type", "Vendor"];
const RETRY_MS = 2000;

// ---- State -----------------------------------------------------------------

const state = {
  ws: null,
  daemon: "connecting", // "connecting" | "connected" | "disconnected"
  daemonError: null,
  synced: false,
  seq: 0,
  sources: [],
  messageCount: 0,
  nodes: new Map(),
  devices: [],
  locations: [],
  notifications: [],
  windowLevel: "info",
  history: null,
  automations: { rules: [], triggers: [], variables: [], files: [], folder: null, error: null, paused: false },
  ruleStates: [],
  triggerStates: [],
  variables: new Map(), // variable ID -> value
  controls: {}, // device ID -> the values that can be set
  monitors: [],
  monitorStates: [],
  batteryProfiles: { profiles: [], file: null, error: null },
  monitorsEnabled: false,
  // The monitor form, when open (see renderMonitorForm).
  monitorForm: null,
  // History pages had, by (device, key, range); the keys each device has
  // history for; how many changes are listed.
  hist: { cache: new Map(), keys: new Map(), shown: 500, view: null, current: {}, windowId: null },
  // When this page saw each trigger fire (so it can stand out a moment).
  triggerSeen: new Map(), // name -> { count, at }
  // What the browser remembers (like the TUI's tui_state.toml).
  ui: loadUi(),
  selectedDevice: null,
  selectedAvailable: null,
  availableFilter: "",
  // The open text field of Configuration (renaming, adding): { key, value }.
  form: null,
  // The Add form of Available devices: { id, name, location }.
  adding: null,
  filterOpen: false,
  nextId: 1,
  pending: new Map(), // request id -> what to do with the reply
};

function loadUi() {
  const defaults = {
    levels: null, hiddenSources: [], sort: { column: "Name", ascending: true },
    monitorSort: { column: "Level", ascending: true },
    historyRange: 4, historyDevice: null, historyMarks: [],
  };
  try {
    return { ...defaults, ...JSON.parse(localStorage.getItem("smarthome-ui") || "{}") };
  } catch {
    return defaults;
  }
}

function saveUi() {
  localStorage.setItem("smarthome-ui", JSON.stringify(state.ui));
}

// ---- Connection ------------------------------------------------------------

function connect() {
  const scheme = location.protocol === "https:" ? "wss" : "ws";
  const ws = new WebSocket(`${scheme}://${location.host}/ws`);
  state.ws = ws;
  ws.onmessage = (e) => onMessage(JSON.parse(e.data));
  ws.onclose = (e) => {
    state.ws = null;
    state.synced = false;
    state.daemon = "disconnected";
    state.daemonError = e.code === 1006 && !state.everOpened
      ? "Can't reach the web server (or the login ran out)"
      : "Lost the connection to the web server";
    render();
    // A login that ran out: the page itself redirects to /login.
    fetch("/app.js", { method: "HEAD", cache: "no-store" })
      .then((r) => { if (r.status === 401) location.href = "/login"; })
      .catch(() => {});
    setTimeout(connect, RETRY_MS);
  };
  ws.onopen = () => { state.everOpened = true; };
}

function send(request, onReply) {
  if (!state.ws || state.ws.readyState !== WebSocket.OPEN) {
    toast("Not connected", true);
    return;
  }
  const id = state.nextId++;
  state.pending.set(id, onReply || ((result) => {
    if ("Ok" in result && result.Ok.Done) toast(result.Ok.Done);
  }));
  state.ws.send(JSON.stringify({ id, request }));
}

function onMessage(m) {
  switch (m.type) {
    case "connected":
      state.daemon = "connected";
      state.daemonError = null;
      state.synced = false;
      send("Snapshot", (result) => {
        if ("Err" in result) return toast(result.Err, true);
        applySnapshot(result.Ok.Snapshot);
      });
      break;
    case "disconnected":
      state.daemon = "disconnected";
      state.daemonError = m.reason;
      state.synced = false;
      break;
    case "error":
      toast(m.error, true);
      break;
    case "server":
      onServer(m.msg);
      break;
  }
  render();
}

function onServer(msg) {
  if (msg.Event) {
    const { seq, event } = msg.Event;
    if (state.synced && seq > state.seq) {
      state.seq = seq;
      applyEvent(event);
    }
  } else if (msg.Reply) {
    const { id, result } = msg.Reply;
    const handler = state.pending.get(id);
    state.pending.delete(id);
    if (!handler) return;
    if ("Err" in result) {
      if (handler.onError) handler.onError(result.Err);
      else toast(result.Err, true);
    } else handler(result);
  }
}

function applySnapshot(s) {
  state.seq = s.seq;
  state.sources = s.sources;
  state.messageCount = s.message_count;
  state.nodes = new Map(s.nodes.map((n) => [n.id, n]));
  state.devices = s.devices;
  state.locations = s.locations;
  state.notifications = s.notifications;
  state.windowLevel = s.window_level;
  state.history = s.history;
  state.automations = s.automations;
  state.ruleStates = s.rule_states;
  setTriggerStates(s.trigger_states, false);
  state.cardStates = s.card_states || [];
  state.variables = new Map(s.variables);
  state.controls = s.controls || {};
  state.monitors = s.monitors || [];
  state.monitorStates = s.monitor_states || [];
  state.batteryProfiles = s.battery_profiles || { profiles: [], file: null, error: null };
  state.monitorsEnabled = !!s.monitors_enabled;
  state.synced = true;
}

function applyEvent(event) {
  const [kind, data] = typeof event === "string" ? [event, null] : Object.entries(event)[0];
  switch (kind) {
    case "SourceStatus":
      if (state.sources[data.source]) state.sources[data.source].status = data.status;
      break;
    case "Node":
      state.nodes.set(data.id, data);
      break;
    case "Values": {
      const node = state.nodes.get(data.id);
      if (!node) break;
      node.last_seen = data.last_seen;
      node.last_report = data.last_report;
      node.online = data.online;
      for (const [key, property] of data.values) {
        node.properties[key] = property;
        if (!node.topics.includes(property.topic)) node.topics.push(property.topic);
      }
      for (const [id, entry] of state.hist.cache) {
        if (JSON.parse(id)[0] === data.id) entry.dirty = true;
      }
      break;
    }
    case "Devices": state.devices = data; break;
    case "Automations": state.automations = data; break;
    case "RuleStates": state.ruleStates = data; break;
    case "TriggerStates": setTriggerStates(data, true); break;
    case "Variables": state.variables = new Map(data); break;
    case "CardStates": state.cardStates = data; break;
    case "Controls": state.controls = data; break;
    case "Monitors": state.monitors = data; break;
    case "MonitorStates": state.monitorStates = data; break;
    case "BatteryProfiles": state.batteryProfiles = data; break;
    case "Locations": state.locations = data; break;
    case "Notifications": state.notifications = data; break;
    case "MessageCount": state.messageCount = data; break;
    // The rest is for pages still to come.
  }
}

// ---- Helpers ---------------------------------------------------------------

/** h("div.class", {attrs}, children...) */
function h(tag, attrs, ...children) {
  const [name, ...classes] = tag.split(".");
  const el = document.createElement(name);
  if (classes.length) el.className = classes.join(" ");
  if (attrs && (typeof attrs !== "object" || attrs instanceof Node || Array.isArray(attrs))) {
    children.unshift(attrs);
    attrs = null;
  }
  for (const [k, v] of Object.entries(attrs || {})) {
    if (v === undefined || v === null || v === false) continue;
    if (k.startsWith("on")) el.addEventListener(k.slice(2), v);
    else if (k === "class") el.className += (el.className ? " " : "") + v;
    else if (k in el && k !== "list") el[k] = v;
    else el.setAttribute(k, v === true ? "" : v);
  }
  for (const c of children.flat(Infinity)) {
    if (c === null || c === undefined || c === false) continue;
    el.append(c instanceof Node ? c : document.createTextNode(String(c)));
  }
  return el;
}

let toastTimer;
function toast(text, error = false) {
  const el = document.getElementById("toast");
  el.textContent = text;
  el.className = "show" + (error ? " error" : "");
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => { el.className = ""; }, error ? 6000 : 3000);
}

/** A value as the daemon prints it (whole numbers without decimals). */
function valueText(v) {
  if (v === null || v === undefined) return "null";
  return String(v);
}

/** Time since `ts` (unix ms), e.g. 5s, 3m, 2h, 4d. */
function age(ts) {
  const s = Math.max(0, Math.floor((Date.now() - ts) / 1000));
  if (s < 60) return `${s}s`;
  if (s < 3600) return `${Math.floor(s / 60)}m`;
  if (s < 86400) return `${Math.floor(s / 3600)}h`;
  return `${Math.floor(s / 86400)}d`;
}

const MONTHS = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
/** 14:03 today, else e.g. Dec 20 14:03. */
function when(ts) {
  const t = new Date(ts);
  const pad = (n) => String(n).padStart(2, "0");
  const time = `${pad(t.getHours())}:${pad(t.getMinutes())}`;
  return t.toDateString() === new Date().toDateString()
    ? time
    : `${MONTHS[t.getMonth()]} ${pad(t.getDate())} ${time}`;
}

function locationName(id) {
  return state.locations.find((l) => l.id === id)?.name ?? null;
}

function displayName(device) {
  return device.friendly_name || device.name;
}

function statusDot(node) {
  const cls = !node ? "never" : node.online === true ? "on" : node.online === false ? "off" : "unknown";
  const title = !node ? "not seen since start" : node.online === true ? "online"
    : node.online === false ? "offline" : "unknown";
  return h("span.dot." + cls, { title });
}

// ---- Values (as the TUI's model.rs) ------------------------------------------

function range(spec) {
  const f = (v) => (v === null || v === undefined ? "" : valueText(v));
  return `${f(spec.min)}..${f(spec.max)}`;
}

/** Short type summary, e.g. `number % 0..100`, `enum (3)`, `bool rw`. */
function typeSummary(spec) {
  let s = spec.type;
  if (spec.type === "number") {
    if (spec.unit) s += ` ${spec.unit}`;
    if (spec.min !== null || spec.max !== null) s += ` ${range(spec)}`;
  } else if (spec.type === "enum") {
    s = `enum (${spec.values ? spec.values.length : 0})`;
  }
  if (spec.access === "write") s += " w";
  if (spec.access === "readwrite") s += " rw";
  return s;
}

/** The typed value, or {error}. */
function interpret(spec, raw) {
  if (raw === null) return { value: null };
  switch (spec.type) {
    case "bool": {
      if (typeof raw === "boolean") return { value: raw };
      const text = String(raw).toLowerCase();
      if (spec.true_value && spec.false_value) {
        if (text === spec.true_value.toLowerCase()) return { value: true };
        if (text === spec.false_value.toLowerCase()) return { value: false };
        return { error: `expected ${spec.true_value} or ${spec.false_value}` };
      }
      if (["on", "true", "1", "yes"].includes(text)) return { value: true };
      if (["off", "false", "0", "no"].includes(text)) return { value: false };
      return { error: "expected on/off" };
    }
    case "number": {
      const n = typeof raw === "number" ? raw
        : typeof raw === "string" && raw.trim() !== "" ? Number(raw.trim()) : NaN;
      if (Number.isNaN(n)) return { error: "expected a number" };
      if ((spec.min !== null && n < spec.min) || (spec.max !== null && n > spec.max)) {
        return { error: `outside ${range(spec)}` };
      }
      return { value: n };
    }
    case "enum": {
      const text = valueText(raw);
      const values = spec.values || [];
      const found = values.find((v) => v === text)
        ?? values.find((v) => v.toLowerCase() === text.toLowerCase());
      return found !== undefined ? { value: found } : { error: `not one of ${values.join("|")}` };
    }
    default:
      return { value: valueText(raw) };
  }
}

function boolLabel(spec, b) {
  return b ? (spec.true_value || "true") : (spec.false_value || "false");
}

function displayValue(spec, v) {
  if (v === null) return "—";
  if (typeof v === "boolean") return boolLabel(spec, v);
  return spec.unit ? `${valueText(v)} ${spec.unit}` : valueText(v);
}

function specs(node) {
  return node?.recognition?.model?.value || [];
}

const AVAILABILITY_KEYS = ["availability", "online", "LWT"];
/** Whether the value is stored in the history (catalog.rs `records`). */
function records(node, key) {
  const values = specs(node);
  if (!values.length) return true;
  const spec = values.find((v) => v.key === key);
  if (spec) return spec.history;
  return AVAILABILITY_KEYS.includes(key);
}

// ---- Status bar --------------------------------------------------------------

function renderStatus() {
  const el = document.getElementById("status");
  el.replaceChildren();
  if (state.daemon !== "connected" || !state.synced) {
    el.append(state.daemon === "disconnected"
      ? h("span.bad", `○ ${state.daemonError || "Disconnected from the daemon"}`)
      : h("span.warn", "◌ Connecting to the daemon…"));
    return;
  }
  for (const s of state.sources) {
    const what = state.sources.length === 1 ? s.address : `${s.name} ${s.address}`;
    if (s.status === "Connected") el.append(h("span.ok", `● Connected to ${what}`));
    else if (s.status === "Connecting") el.append(h("span.warn", `◌ Connecting to ${what}`));
    else el.append(h("span.bad", `○ ${what}: ${s.status.Disconnected}`));
  }
  el.append(h("span", `${state.nodes.size} nodes`), h("span", `${state.messageCount} messages`));
}

// ---- Notifications -----------------------------------------------------------

function sourceKind(source) {
  return source.split(" · ")[0];
}

function shownLevels() {
  if (state.ui.levels) return state.ui.levels;
  const window = LEVELS.indexOf(state.windowLevel);
  return LEVELS.filter((_, i) => i <= window);
}

/** The notifications shown, newest first. */
function shownNotifications() {
  const levels = shownLevels();
  return [...state.notifications]
    .reverse()
    .filter((n) => levels.includes(n.level))
    .filter((n) => !state.ui.hiddenSources.includes(sourceKind(n.source)));
}

function filterLabel() {
  const levels = shownLevels();
  let label = levels.length === 0 ? "no levels"
    : levels.length === LEVELS.length ? "all levels"
    : LEVELS.filter((l) => levels.includes(l)).join(", ");
  const hidden = state.ui.hiddenSources.length;
  if (hidden === 1) label += " · 1 source hidden";
  else if (hidden > 1) label += ` · ${hidden} sources hidden`;
  return label;
}

function renderFilterMenu() {
  const levels = shownLevels();
  const sources = [...new Set([
    ...state.notifications.map((n) => sourceKind(n.source)),
    ...state.ui.hiddenSources,
  ])].sort();
  const count = (f) => state.notifications.filter(f).length;
  const toggleLevel = (level) => {
    const set = new Set(shownLevels());
    set.has(level) ? set.delete(level) : set.add(level);
    state.ui.levels = LEVELS.filter((l) => set.has(l));
    saveUi();
    render();
  };
  const toggleSource = (source) => {
    const hidden = state.ui.hiddenSources;
    state.ui.hiddenSources = hidden.includes(source)
      ? hidden.filter((s) => s !== source)
      : [...hidden, source].sort();
    saveUi();
    render();
  };
  return h("div.filter-menu", { onclick: (e) => e.stopPropagation() },
    h("h3", "Levels"),
    LEVELS.map((level) => h("label",
      h("input", { type: "checkbox", checked: levels.includes(level), onchange: () => toggleLevel(level) }),
      h("span.lvl-" + levelClass(level), level),
      h("span.dim", `(${count((n) => n.level === level)})`))),
    sources.length ? h("h3", "Sources") : null,
    sources.map((source) => h("label",
      h("input", {
        type: "checkbox",
        checked: !state.ui.hiddenSources.includes(source),
        onchange: () => toggleSource(source),
      }),
      source,
      h("span.dim", `(${count((n) => sourceKind(n.source) === source)})`))),
    h("div.row-buttons",
      h("button", {
        onclick: () => {
          state.ui.levels = [...LEVELS];
          state.ui.hiddenSources = [];
          saveUi();
          render();
        },
      }, "Show all"),
      h("button", {
        onclick: () => { state.ui.levels = null; saveUi(); render(); },
        title: `The levels the daemon's [log] window_level shows (${state.windowLevel} and above)`,
      }, "Default levels")));
}

function levelClass(level) {
  return { error: "error", warn: "warning", info: "info", debug: "debug", trace: "debug" }[level];
}

function renderHome() {
  const shown = shownNotifications();
  const filter = h("span.filter",
    h("button", {
      onclick: (e) => { e.stopPropagation(); state.filterOpen = !state.filterOpen; render(); },
    }, "Filter ▾"),
    state.filterOpen ? renderFilterMenu() : null);
  const panel = h("section.panel",
    h("h2",
      `Notifications (${shown.length})`,
      h("span.dim", filterLabel()),
      h("span.spacer"),
      filter,
      h("button", {
        disabled: shown.length === 0,
        onclick: () => {
          const ids = shown.map((n) => n.id);
          if (confirm(`Dismiss the ${ids.length} notifications shown?`)) {
            send({ DismissNotification: { ids } });
          }
        },
      }, "Dismiss shown")));
  if (!shown.length) {
    panel.append(h("div.empty", "No notifications"));
    return [panel];
  }
  panel.append(h("table",
    h("thead", h("tr", h("th", "When"), h("th", "Level"), h("th", "Source"), h("th", "Text"), h("th"))),
    h("tbody", shown.map((n) => h("tr.notification",
      h("td.when", n.ended ? `${when(n.created)}→${when(n.ended)}` : when(n.created)),
      h("td.level.lvl-" + levelClass(n.level), n.level.toUpperCase()),
      h("td.dim", n.source),
      h("td", { class: n.ended ? "dim" : null }, n.text),
      h("td.actions",
        sourceKind(n.source).toLowerCase().startsWith("automation") && !n.ended
          ? h("button", {
            title: "Away for an hour; back then if the rule is still on",
            onclick: () => send({ SnoozeNotification: { id: n.id } }),
          }, "Snooze")
          : null,
        " ",
        h("button", { onclick: () => send({ DismissNotification: { ids: [n.id] } }) }, "Dismiss")))))));
  return [panel];
}

// ---- My devices --------------------------------------------------------------

function sortKey(device, column) {
  const node = state.nodes.get(device.id);
  let key = null;
  switch (column) {
    case "Name": key = displayName(device); break;
    case "Location": key = locationName(device.location); break;
    case "Type": {
      const kind = node?.recognition?.kind;
      key = kind && kind !== "unknown" ? kind : null;
      break;
    }
    case "Vendor": key = node?.info?.vendor ?? null; break;
  }
  return key === null ? null : key.toLowerCase();
}

function deviceOrder() {
  const { column, ascending } = state.ui.sort;
  return [...state.devices].sort((a, b) => {
    const [x, y] = [sortKey(a, column), sortKey(b, column)];
    let c = 0;
    if (x === null && y !== null) c = 1;
    else if (x !== null && y === null) c = -1;
    else if (x !== null && y !== null) c = ascending ? x.localeCompare(y) : y.localeCompare(x);
    return c
      || displayName(a).toLowerCase().localeCompare(displayName(b).toLowerCase())
      || a.id.localeCompare(b.id);
  });
}

function renderDeviceTable() {
  const panel = h("section.panel", h("h2", `My devices (${state.devices.length})`));
  if (!state.devices.length) {
    panel.append(h("div.empty", "No devices yet. Add some in ",
      h("a", { href: "#config/available" }, "Available devices"), "."));
    return panel;
  }
  const { column, ascending } = state.ui.sort;
  const header = SORT_COLUMNS.map((c) => h("th.sort", {
    class: c === column ? "sorted" : null,
    onclick: () => {
      state.ui.sort = c === column ? { column, ascending: !ascending } : { column: c, ascending: true };
      saveUi();
      render();
    },
  }, c === column ? `${c} ${ascending ? "▲" : "▼"}` : c));
  panel.append(h("table",
    h("thead", h("tr", h("th"), header)),
    h("tbody", deviceOrder().map((d) => {
      const node = state.nodes.get(d.id);
      const kind = node?.recognition?.kind;
      const offline = !node || node.online === false;
      return h("tr.row", {
        class: [d.id === state.selectedDevice ? "selected" : "", offline ? "offline" : ""].join(" ").trim() || null,
        onclick: () => { state.selectedDevice = d.id; location.hash = `#config/devices/${encodeURIComponent(d.id)}`; },
      },
      h("td", statusDot(node)),
      h("td", displayName(d)),
      h("td.cyan", locationName(d.location) ?? ""),
      h("td.kind", kind && kind !== "unknown" ? kind : "?"),
      h("td.dim", node?.info?.vendor ?? ""));
    }))));
  return panel;
}

const INFO_LABELS = {
  vendor: "Vendor", model: "Model", description: "Description", ieee_address: "IEEE address",
  type: "Zigbee role", device_name: "Device name", ip: "IP address", hostname: "Hostname",
  mac: "MAC", version: "Firmware",
};

function infoLabel(key) {
  if (INFO_LABELS[key]) return INFO_LABELS[key];
  const label = key.replaceAll("_", " ");
  return label.charAt(0).toUpperCase() + label.slice(1);
}

const PROTOCOL_LABELS = { zigbee2mqtt: "z2m", tasmota: "tasmota", shelly: "shelly", plain: "plain" };

function renderDetails(device) {
  const node = state.nodes.get(device.id);
  if (!node) {
    return h("section.panel.details", h("h2", displayName(device)),
      deviceActions(device),
      h("div.empty", `${displayName(device)} (${PROTOCOL_LABELS[device.protocol] || device.protocol}) has not been seen since start.`));
  }
  const title = device.friendly_name ? `${device.friendly_name} (${node.name})` : node.name;
  const r = node.recognition;
  const kind = r.kind === "unknown" ? "Unknown (not in catalog)"
    : r.by && r.by !== "Catalog" ? `${r.kind} (guessed from ${r.by.toLowerCase()})` : r.kind;
  const status = node.online === true ? ["online", "ok"] : node.online === false ? ["offline", "bad"] : ["unknown", "dim"];
  const info = [
    ["Type", h("span.kind", kind)],
    ["Status", h("span." + status[1], `${status[0]}, last seen ${age(node.last_seen)} ago`)],
  ];
  if (node.last_report) info.push(["Last report", `${age(node.last_report)} ago`]);
  if (r.product) info.push(["Product", r.product]);
  const first = ["vendor", "model", "description"];
  const keys = Object.keys(node.info).sort((a, b) => {
    const [ia, ib] = [first.indexOf(a), first.indexOf(b)].map((i) => (i < 0 ? first.length : i));
    return ia - ib || a.localeCompare(b);
  });
  for (const k of keys) info.push([infoLabel(k), node.info[k]]);
  if (node.source) info.push(["Source", node.source]);
  info.push(["Protocol", node.protocol]);
  info.push(["ID", node.id]);
  if (node.topics.length) {
    const more = node.topics.length - 1;
    info.push(["Topics", more ? `${node.topics[0]} (+${more} more)` : node.topics[0]]);
  }
  const unrecorded = Object.keys(node.properties).some((k) => !records(node, k));
  return h("section.panel.details",
    h("h2", title),
    deviceActions(device),
    h("div.info", info.map(([label, value]) => [h("span.label", label), h("span", value)])),
    h("h3", "Values", unrecorded ? h("span.warn.dim", "⊘ not in history") : null),
    renderValues(node),
    renderControl(device, node));
}

/** A value's name; a link to its history when it has one. */
function valueKey(node, key) {
  if (!state.history || !records(node, key)) return key;
  return h("a.key", { href: historyLink(node.id, key), title: "Show its history" }, key);
}

function renderValues(node) {
  const list = specs(node);
  const rows = [];
  for (const spec of list) {
    let value, cls = "value", ageText = "";
    if (spec.access === "write") {
      value = "(command only)"; cls += " missing";
    } else {
      const p = node.properties[spec.key];
      if (!p) {
        value = "—"; cls += " missing";
      } else {
        ageText = age(p.updated_at);
        const typed = interpret(spec, p.value);
        if ("error" in typed) { value = `${valueText(p.value)} ⚠ ${typed.error}`; cls += " invalid"; }
        else value = displayValue(spec, typed.value);
      }
    }
    rows.push(h("tr",
      h("td", { title: spec.description || "" }, valueKey(node, spec.key)),
      h("td.mark", records(node, spec.key) ? "" : "⊘"),
      h("td." + cls.split(" ").join("."), value),
      h("td.type", typeSummary(spec)),
      h("td.age", ageText)));
  }
  const others = Object.entries(node.properties)
    .filter(([k]) => !list.some((s) => s.key === k))
    .sort(([a], [b]) => a.localeCompare(b));
  if (list.length && others.length) {
    const model = node.recognition.model;
    const name = model ? `${model.vendor || ""} ${model.model}`.trim() : "";
    rows.push(h("tr.heading",
      h("td", "not in model"), h("td"),
      h("td", { colSpan: 3 }, `${others.length === 1 ? "1 value" : `${others.length} values`} · ${name}`)));
  }
  for (const [k, p] of others) {
    rows.push(h("tr",
      h("td", valueKey(node, k)),
      h("td.mark", records(node, k) ? "" : "⊘"),
      h("td.value", valueText(p.value)),
      h("td.type"),
      h("td.age", age(p.updated_at))));
  }
  if (!rows.length) return h("div.empty", "No values yet");
  return h("table.values",
    h("thead", h("tr", h("th", "Key"), h("th"), h("th", "Value"), h("th", "Type"), h("th", "Age"))),
    h("tbody", rows));
}

/** The values that can be set, as the daemon says (through the device's mapper). */
function settable(node) {
  return state.controls[node.id] || [];
}

function setValue(device, key, value) {
  send({ SetDeviceValue: { device_id: device.id, key, value } });
}

function renderControl(device, node) {
  const values = settable(node);
  if (!values.length) return null;
  const rows = values.map((spec) => {
    const raw = node.properties[spec.key]?.value;
    const current = raw === undefined ? "–" : valueText(raw);
    let input;
    if (spec.type === "bool") {
      const on = raw === undefined ? false : interpret(spec, raw).value === true;
      // Labelled with what it does; Now shows the state.
      input = h("button.toggle", {
        class: on ? null : "turn-on",
        onclick: () => {
          // The other one, as the device writes it.
          const value = typeof raw === "boolean" && !spec.true_value
            ? !on
            : on ? (spec.false_value || "OFF") : (spec.true_value || "ON");
          setValue(device, spec.key, value);
        },
      }, on ? "Turn off" : "Turn on");
    } else if (spec.type === "enum") {
      const select = h("select", {
        onchange: () => { select.blur(); setValue(device, spec.key, select.value); },
      }, (spec.values || []).map((v) => h("option", { value: v, selected: v === current }, v)));
      if (!(spec.values || []).includes(current)) {
        select.prepend(h("option", { value: "", selected: true, disabled: true }, current));
      }
      input = select;
    } else {
      const number = spec.type === "number";
      const field = h("input", {
        type: number ? "number" : "text",
        value: raw === undefined || raw === null ? "" : valueText(raw),
        min: spec.min ?? undefined,
        max: spec.max ?? undefined,
        step: "any",
      });
      const go = () => {
        if (number) {
          const n = Number(field.value.trim());
          if (field.value.trim() === "" || Number.isNaN(n)) return toast(`${spec.key} needs a number`, true);
          setValue(device, spec.key, n);
        } else {
          setValue(device, spec.key, field.value);
        }
      };
      field.addEventListener("keydown", (e) => { if (e.key === "Enter") go(); });
      input = h("span", field, " ", h("button", { onclick: go }, "Set"));
    }
    const kind = spec.values ? spec.values.join(" / ")
      : spec.min !== null && spec.max !== null ? `${valueText(spec.min)} – ${valueText(spec.max)}${spec.unit ? " " + spec.unit : ""}` : "";
    return h("tr", h("td", spec.key), h("td.cyan", current), h("td", input), h("td.range", kind));
  });
  return [
    h("h3", "Control"),
    h("table.control", { id: "control" },
      h("thead", h("tr", h("th", "Key"), h("th", "Now"), h("th", "Set"), h("th"))),
      h("tbody", rows)),
  ];
}

function renderDevices() {
  if (state.selectedDevice && !state.devices.some((d) => d.id === state.selectedDevice)) {
    state.selectedDevice = null;
  }
  if (!state.selectedDevice && state.devices.length) state.selectedDevice = deviceOrder()[0].id;
  const device = state.devices.find((d) => d.id === state.selectedDevice);
  return [h("div.devices",
    renderDeviceTable(),
    device ? renderDetails(device) : h("section.panel.details", h("div.empty", "Nothing selected.")))];
}

// ---- Configuration -----------------------------------------------------------

const CONFIG_TABS = [
  ["available", "Available devices"],
  ["devices", "My devices"],
  ["locations", "Locations"],
];

/**
 * A button that opens a text field in its place (`key` names it), with Save
 * and Cancel; Enter saves, Escape cancels. `save(text)` sends the request.
 */
function textEditor(key, label, initial, save, placeholder = "") {
  if (state.form?.key !== key) {
    return h("button", {
      onclick: () => { state.form = { key, value: initial }; render(); },
    }, label);
  }
  // Letting go of the focus first: the page isn't redrawn under typing.
  const close = () => { state.form = null; document.activeElement?.blur(); render(); };
  const field = h("input.name", {
    type: "text", value: state.form.value, placeholder, "data-autofocus": true,
    oninput: () => { state.form.value = field.value; },
  });
  const go = () => {
    const text = field.value.trim();
    if (!text) return toast("Give it a name", true);
    save(text, close);
  };
  field.addEventListener("keydown", (e) => {
    if (e.key === "Enter") go();
    if (e.key === "Escape") close();
  });
  return h("span.editor", field, h("button.primary", { onclick: go }, "Save"), h("button", { onclick: close }, "Cancel"));
}

/** An ID made from a name, as the daemon makes them (`ids::suggested`):
 * lower case, æ ø å … made plain, the rest `_`; free among the locations. */
function suggestedLocationId(name) {
  const plain = { "æ": "ae", "ä": "ae", "ø": "o", "ö": "o", "å": "a", "à": "a", "á": "a", "â": "a",
    "é": "e", "è": "e", "ê": "e", "ë": "e", "ü": "u", "ú": "u" };
  let id = "";
  for (const c of name.trim().toLowerCase()) {
    if (/[a-z0-9]/.test(c)) id += c;
    else if (plain[c]) id += plain[c];
    else if (!id.endsWith("_")) id += "_";
  }
  id = id.replace(/^_+|_+$/g, "") || "location";
  const taken = (x) => state.locations.some((l) => l.id.toLowerCase() === x.toLowerCase());
  if (!taken(id)) return id;
  for (let n = 2; ; n++) if (!taken(`${id}_${n}`)) return `${id}_${n}`;
}

/** Like textEditor, for a new location: its name, and its ID (made from the
 * name until it is edited). `save(name, id, done)`; `id` is null if made. */
function locationEditor(key, label, save, placeholder = "Name") {
  if (state.form?.key !== key) {
    return h("button", {
      onclick: () => { state.form = { key, value: "", id: "", idEdited: false }; render(); },
    }, label);
  }
  const form = state.form;
  const close = () => { state.form = null; document.activeElement?.blur(); render(); };
  const idField = h("input.location-id", {
    type: "text", value: form.id, placeholder: "ID", title: "The ID scripts use: letters, digits, _ and -",
    oninput: () => { form.id = idField.value; form.idEdited = idField.value.trim() !== ""; },
  });
  const field = h("input.name", {
    type: "text", value: form.value, placeholder, "data-autofocus": true,
    oninput: () => {
      form.value = field.value;
      if (!form.idEdited) {
        form.id = field.value.trim() ? suggestedLocationId(field.value) : "";
        idField.value = form.id;
      }
    },
  });
  const go = () => {
    const text = field.value.trim();
    if (!text) return toast("Give it a name", true);
    save(text, form.idEdited ? idField.value.trim() : null, close);
  };
  for (const f of [field, idField]) {
    f.addEventListener("keydown", (e) => {
      if (e.key === "Enter") go();
      if (e.key === "Escape") close();
    });
  }
  return h("span.editor", field, idField, h("button.primary", { onclick: go }, "Save"), h("button", { onclick: close }, "Cancel"));
}

/** Sends `request`; on success shows the reply and runs `then`. */
function change(request, then) {
  send(request, (result) => {
    if (result.Ok?.Done) toast(result.Ok.Done);
    if (then) then();
  });
}

/** The location choice for a device of My devices; "New location…" asks a name. */
function locationPicker(device) {
  const key = `newloc:${device.id}`;
  if (state.form?.key === key) {
    return locationEditor(key, "", (name, id, done) =>
      change({ AddLocation: { name, id, device: device.id } }, done), "New location");
  }
  const select = h("select", {
    title: "Location",
    onchange: () => {
      select.blur();
      if (select.value === "+new") {
        state.form = { key, value: "" };
        render();
        return;
      }
      const location = select.value === "" ? null : select.value;
      change({ SetLocation: { id: device.id, location } });
    },
  },
  h("option", { value: "", selected: device.location === null || device.location === undefined }, "No location"),
  sortedLocations().map((l) => h("option", { value: l.id, selected: l.id === device.location }, l.name)),
  h("option", { value: "+new" }, "New location…"));
  return select;
}

function sortedLocations() {
  return [...state.locations].sort((a, b) => a.name.toLowerCase().localeCompare(b.name.toLowerCase()));
}

/** Rename, location and remove, for a device of My devices: each control
 * labelled with what it changes. */
function deviceActions(device) {
  const name = displayName(device);
  const renaming = state.form?.key === `rename:${device.id}`;
  return h("div.actions",
    h("span.label", "Name"),
    h("span.row",
      renaming ? null : h("span.current", name),
      textEditor(`rename:${device.id}`, "Rename", name, (text, done) =>
        change({ RenameDevice: { id: device.id, name: text } }, done)),
      h("span.spacer"),
      state.history ? h("button", { onclick: () => { location.hash = historyLink(device.id, null); } }, "History") : null,
      h("button.danger", {
        onclick: () => {
          if (!confirm(`Remove ${name} from My devices?\n\nIt goes back to the available devices; its history is kept, its monitors are removed.`)) return;
          change({ RemoveDevice: { id: device.id } });
        },
      }, "Remove device")),
    h("span.label", "Location"),
    h("span.row", locationPicker(device)));
}

/** What the filter of Available devices looks at (as the TUI). */
function matchesFilter(node, filter) {
  const r = node.recognition || {};
  return [node.id, r.kind, r.product, node.info?.vendor, node.info?.model]
    .some((s) => s && s.toLowerCase().includes(filter));
}

function deviceRow(node, name, protocol, selected, onclick) {
  const kind = node?.recognition?.kind;
  const offline = !node || node.online === false;
  return h("tr.row", {
    class: [selected ? "selected" : "", offline ? "offline" : ""].join(" ").trim() || null,
    onclick,
  },
  h("td", statusDot(node)),
  h("td.kind", kind && kind !== "unknown" ? kind : "?"),
  h("td", name),
  h("td.dim", node?.recognition?.product || PROTOCOL_LABELS[protocol] || protocol));
}

function renderAvailable(id) {
  const mine = new Set(state.devices.map((d) => d.id));
  const filter = state.availableFilter.trim().toLowerCase();
  const available = [...state.nodes.values()]
    .filter((n) => !mine.has(n.id))
    .filter((n) => !filter || matchesFilter(n, filter))
    .sort((a, b) => a.id.localeCompare(b.id));
  if (id) state.selectedAvailable = id;
  let selected = state.selectedAvailable;
  if (!selected || !(state.nodes.has(selected) || mine.has(selected))) {
    selected = available[0]?.id ?? null;
  }
  const pick = (to) => () => { location.hash = `#config/available/${encodeURIComponent(to)}`; };
  const filterField = h("input.filter", {
    type: "search", id: "available-filter", placeholder: "Filter", value: state.availableFilter,
    "data-live": true,
    oninput: () => { state.availableFilter = filterField.value; render(); },
  });
  const left = h("div.stack",
    h("section.panel",
      h("h2", `Available (${available.length})`, h("span.spacer"), filterField),
      available.length
        ? h("table.list", h("tbody", available.map((n) =>
          deviceRow(n, n.name, n.protocol, n.id === selected, pick(n.id)))))
        : h("div.empty", filter ? "None match the filter." : "Every device seen is in My devices.")),
    h("section.panel",
      h("h2", `My devices (${state.devices.length})`),
      state.devices.length
        ? h("table.list", h("tbody", state.devices.map((d) =>
          deviceRow(state.nodes.get(d.id), displayName(d), d.protocol, d.id === selected, pick(d.id)))))
        : h("div.empty", "None yet.")));
  const device = state.devices.find((d) => d.id === selected);
  const node = selected ? state.nodes.get(selected) : null;
  const right = device ? renderDetails(device)
    : node ? renderAvailableDetails(node)
    : h("section.panel.details", h("div.empty", "Nothing selected."));
  return [h("div.devices", left, right)];
}

/** A device not in My devices: its values, and the form to add it. */
function renderAvailableDetails(node) {
  if (state.adding?.id !== node.id) {
    // Suggest the product name: more useful than e.g. a Zigbee address.
    state.adding = { id: node.id, name: node.recognition?.product || node.name, location: "", typing: false };
  }
  const form = state.adding;
  const name = h("input.name", {
    type: "text", value: form.name, placeholder: "Name",
    oninput: () => { form.name = name.value; },
  });
  // An existing location from the list, or "New location…" and a name.
  let place;
  if (form.typing) {
    place = h("span.editor",
      h("input.name", {
        type: "text", value: form.location, placeholder: "New location", "data-autofocus": true,
        oninput: (e) => { form.location = e.target.value; },
        onkeydown: (e) => { if (e.key === "Enter") add(); },
      }),
      h("button", {
        title: "Choose from the list",
        onclick: () => { form.typing = false; form.location = ""; document.activeElement?.blur(); render(); },
      }, "List"));
  } else {
    place = h("select", {
      onchange: () => {
        place.blur();
        if (place.value === "\u0000new") {
          form.typing = true;
          form.location = "";
          state.form = { key: "adding-location", focused: false };
        } else {
          form.location = place.value;
        }
        render();
      },
    },
    h("option", { value: "", selected: form.location === "" }, "No location"),
    sortedLocations().map((l) => h("option", { value: l.name, selected: l.name === form.location }, l.name)),
    h("option", { value: "\u0000new" }, "New location…"));
  }
  const add = () => change({
    AddDevice: { id: node.id, name: form.name.trim(), location: form.location.trim() || null },
  }, () => { state.adding = null; });
  name.addEventListener("keydown", (e) => { if (e.key === "Enter") add(); });
  const r = node.recognition || {};
  const kind = !r.kind || r.kind === "unknown" ? "Unknown (not in catalog)" : r.kind;
  const info = [
    ["Type", h("span.kind", kind)],
    ["Status", `last seen ${age(node.last_seen)} ago`],
  ];
  if (r.product) info.push(["Product", r.product]);
  for (const k of ["vendor", "model", "description"]) if (node.info?.[k]) info.push([infoLabel(k), node.info[k]]);
  if (node.source) info.push(["Source", node.source]);
  info.push(["Protocol", node.protocol]);
  info.push(["ID", node.id]);
  return h("section.panel.details",
    h("h2", node.name, h("span.dim", "not in My devices")),
    h("div.add",
      h("label", "Name", name),
      h("label", "Location", place),
      h("button.primary", { onclick: add }, "Add to My devices")),
    h("div.info", info.map(([label, value]) => [h("span.label", label), h("span", value)])),
    h("h3", "Values"),
    renderValues(node));
}

function renderLocations() {
  const groups = sortedLocations().map((l) => [l, state.devices.filter((d) => d.location === l.id)]);
  const none = state.devices.filter((d) => d.location === null || d.location === undefined
    || !state.locations.some((l) => l.id === d.location));
  const count = (n) => (n === 1 ? "1 device" : `${n} devices`);
  const deviceRows = (devices) => {
    if (!devices.length) return [h("tr.none", h("td", { colSpan: 4 }, "No devices"))];
    return [...devices]
      .sort((a, b) => displayName(a).toLowerCase().localeCompare(displayName(b).toLowerCase()))
      .map((d) => {
        const node = state.nodes.get(d.id);
        const kind = node?.recognition?.kind;
        return h("tr.row", {
          class: !node || node.online === false ? "offline" : null,
          onclick: () => { location.hash = `#config/devices/${encodeURIComponent(d.id)}`; },
        },
        h("td", statusDot(node), " ", displayName(d)),
        h("td.kind", kind && kind !== "unknown" ? kind : "?"),
        h("td.dim", node?.recognition?.product || PROTOCOL_LABELS[d.protocol] || d.protocol),
        h("td.dim", node ? `${age(node.last_seen)} ago` : "not seen since start"));
      });
  };
  const header = (name, id, devices, buttons) => h("tr.group",
    h("td", { colSpan: 4 }, h("div.head",
      h("span.name", name), id ? h("code.location-id", { title: "The ID scripts use" }, id) : null,
      h("span.dim", count(devices.length)), h("span.spacer"), buttons)));
  const rows = [];
  for (const [l, devices] of groups) {
    rows.push(header(l.name, l.id, devices, [
      textEditor(`renloc:${l.id}`, "Rename", l.name, (name, done) =>
        change({ RenameLocation: { id: l.id, new_name: name } }, done)),
      textEditor(`locid:${l.id}`, "Change ID", l.id, (newId, done) =>
        change({ SetLocationId: { id: l.id, new_id: newId } }, done), "ID"),
      h("button.danger", {
        onclick: () => {
          if (devices.length && !confirm(`Remove the location ${l.name}?\n\nIts ${count(devices.length)} will have no location.`)) return;
          change({ RemoveLocation: { id: l.id } });
        },
      }, "Remove"),
    ]));
    rows.push(...deviceRows(devices));
  }
  rows.push(header("No location", null, none, null));
  rows.push(...deviceRows(none));
  return [h("section.panel.locations",
    h("h2", `Locations (${state.locations.length})`, h("span.spacer"),
      locationEditor("addloc", "Add location", (name, id, done) =>
        change({ AddLocation: { name, id, device: null } }, done))),
    h("table.grouped",
      h("thead", h("tr", h("th", "Name"), h("th", "Type"), h("th", "Product"), h("th", "Last seen"))),
      h("tbody", rows)))];
}

function renderConfig(sub, id) {
  if (!CONFIG_TABS.some(([key]) => key === sub)) sub = state.ui.configTab || "devices";
  if (state.ui.configTab !== sub) { state.ui.configTab = sub; saveUi(); }
  if (sub === "devices" && id) state.selectedDevice = id;
  const tabs = h("nav.subtabs", CONFIG_TABS.map(([key, label]) =>
    h("a", { href: `#config/${key}`, class: key === sub ? "active" : null }, label)));
  const page = sub === "available" ? renderAvailable(id)
    : sub === "locations" ? renderLocations()
    : renderDevices();
  return [tabs, ...page];
}

// ---- Automations -------------------------------------------------------------

/** How long a trigger that fired stands out (as on the TUI). */
const TRIGGER_HIGHLIGHT_MS = 5000;

function setTriggerStates(states, live) {
  for (const s of states) {
    const seen = state.triggerSeen.get(s.name);
    if (live && seen && s.count > seen.count) seen.at = Date.now();
    state.triggerSeen.set(s.name, { count: s.count, at: seen ? seen.at : 0 });
  }
  state.triggerStates = states;
}

function triggerJustFired(name) {
  const seen = state.triggerSeen.get(name);
  return !!seen && Date.now() - seen.at < TRIGGER_HIGHLIGHT_MS;
}

const ruleState = (name) => state.ruleStates.find((s) => s.name === name);
const triggerState = (name) => state.triggerStates.find((s) => s.name === name);
const variableValue = (v) => (state.variables.has(v.id) ? state.variables.get(v.id) : v.initial);

/** As the daemon's duration_text: 45s, 3m, 3m 05s, 2h, 2h 05m. */
function durationText(ms) {
  const s = Math.floor((Math.max(0, ms) + 999) / 1000);
  const [h, m, sec] = [Math.floor(s / 3600), Math.floor(s / 60) % 60, s % 60];
  const pad = (n) => String(n).padStart(2, "0");
  if (h === 0 && m === 0) return `${sec}s`;
  if (h === 0) return sec === 0 ? `${m}m` : `${m}m ${pad(sec)}s`;
  return m === 0 ? `${h}h` : `${h}h ${pad(m)}m`;
}

/** A rule or trigger by its short name in its own file, else with its file. */
function entryLabel(entry, here) {
  return entry.short && here === entry.file ? entry.short : entry.name;
}

const variableName = (id) => (id.includes("::") ? id.split("::")[1] : id);

function automationFiles() {
  const a = state.automations;
  const names = a.files.map((f) => f.name);
  for (const name of [...a.rules.map((r) => r.file), ...a.triggers.map((t) => t.file),
    ...a.variables.map((v) => v.file).filter(Boolean)]) {
    if (!names.includes(name)) names.push(name);
  }
  return names;
}

const fileError = (name) => state.automations.files.find((f) => f.name === name)?.error ?? null;

function fileCounts(file) {
  const a = state.automations;
  const plural = (n, one) => (n === 1 ? `1 ${one}` : `${n} ${one}s`);
  const parts = [];
  const rules = a.rules.filter((r) => r.file === file).length;
  const triggers = a.triggers.filter((t) => t.file === file).length;
  if (rules) parts.push(plural(rules, "rule"));
  if (triggers) parts.push(plural(triggers, "trigger"));
  return parts.length ? parts.join(" · ") : "empty";
}

/** Red for a problem, green for a rule that's on, yellow for a trigger that just fired. */
function fileColor(file) {
  const a = state.automations;
  const statuses = a.rules.filter((r) => r.file === file).map((r) => ruleState(r.name)?.status);
  const triggers = a.triggers.filter((t) => t.file === file);
  const failed = triggers.some((t) => { const s = triggerState(t.name); return s && (s.error || s.failed); });
  if (fileError(file) || failed || statuses.includes("Error")) return "bad";
  if (statuses.includes("On")) return "ok";
  if (triggers.some((t) => triggerJustFired(t.name))) return "warn";
  return null;
}

const STATUS_DOTS = { On: "●", Off: "○", Waiting: "◌", Error: "✖" };
const STATUS_CLASSES = { On: "ok", Off: "dim", Waiting: "warn", Error: "bad" };

function ruleDot(status) {
  return h("span.status." + (STATUS_CLASSES[status] || "dim"), STATUS_DOTS[status] || "·");
}

function triggerMark(trigger) {
  const s = triggerState(trigger.name);
  const cls = s && (s.error || s.failed) ? "bad" : triggerJustFired(trigger.name) ? "warn" : "dim";
  return h("span.status." + cls, "↯");
}

/** The current value of a device's key, the device named as in scripts. */
function deviceValue(spec, key) {
  const id = deviceId(spec);
  return id ? state.nodes.get(id)?.properties?.[key]?.value : undefined;
}

// Whether key is one of the device's values, to compare with what a rule
// wants: not when its mapper only takes it with others (e.g. transition).
function isDeviceValue(spec, key) {
  const specs = state.controls[deviceId(spec)];
  return specs ? specs.some((s) => s.key === key) : true;
}

// The ID of a device as written in a script: an ID, "Location/Name" or a
// name of one device.
function deviceId(spec) {
  let id = state.nodes.has(spec) ? spec : null;
  if (!id) {
    const wanted = spec.trim().toLowerCase();
    const label = (d) => {
      const location = locationName(d.location);
      return (location ? `${location}/${displayName(d)}` : displayName(d)).toLowerCase();
    };
    const byLabel = state.devices.filter((d) => label(d) === wanted);
    const byName = state.devices.filter((d) => displayName(d).toLowerCase() === wanted);
    const found = byLabel.length === 1 ? byLabel[0] : byLabel.length === 0 && byName.length === 1 ? byName[0] : null;
    id = found?.id;
  }
  return id;
}

/** How an input is labelled; a variable names what sets it. */
function inputLabel(source, here) {
  if (source === "Clock") return "clock";
  if (source === "AppState") return "app state";
  if (source.Button) return `button ${variableName(source.Button)}`;
  if (source.Value) return `${source.Value.device} · ${source.Value.key}`;
  if (source.Rule) {
    const rule = state.automations.rules.find((r) => r.name === source.Rule);
    return rule ? entryLabel(rule, here) : source.Rule;
  }
  const id = source.Variable;
  const a = state.automations;
  const setters = [
    ...a.rules.filter((r) => (r.sets_on || []).includes(id) || (r.sets_off || []).includes(id)),
    ...a.triggers.filter((t) => (t.sets || []).includes(id)),
  ].map((e) => entryLabel(e, here));
  const label = `variable ${variableName(id)}`;
  return setters.length ? `${label} ← ${setters.join(", ")}` : label;
}

function timers(rule) {
  const list = [];
  if (rule.delay_on) list.push(`on after ${durationText(rule.delay_on)}`);
  if (rule.delay_off) list.push(`off after ${durationText(rule.delay_off)}`);
  if (rule.repeat) list.push(`notify again every ${durationText(rule.repeat)}`);
  if (rule.resets) list.push("reset by script");
  if (rule.resend) list.push("resends at start and reload");
  return list;
}

function countdown(s) {
  if (!s?.until) return null;
  const left = durationText(s.until - Date.now());
  return s.status === "On" ? `off in ${left}` : `on in ${left}`;
}

function kindName(v) {
  return typeof v === "number" ? "a number" : typeof v === "boolean" ? "true or false" : "a text";
}

function rangeText(v) {
  const n = (x) => valueText(x);
  const has = (x) => x !== null && x !== undefined;
  if (has(v.min) && has(v.max)) return `from ${n(v.min)} to ${n(v.max)}`;
  if (has(v.min)) return `at least ${n(v.min)}`;
  if (has(v.max)) return `at most ${n(v.max)}`;
  return "";
}

function typeText(v) {
  if (v.enumeration) return `${v.enumeration.name} (${v.enumeration.values.join(", ")})`;
  let text = kindName(v.initial);
  const range = rangeText(v);
  if (range) text += ` ${range}`;
  if (v.step) text += `, in steps of ${valueText(v.step)}`;
  return text;
}

function stepped(v, current, up) {
  if (!v.step || typeof current !== "number") return null;
  let next = up ? current + v.step : current - v.step;
  if (v.max !== null && v.max !== undefined) next = Math.min(next, v.max);
  if (v.min !== null && v.min !== undefined) next = Math.max(next, v.min);
  // Away from float noise, e.g. 0.30000000000000004.
  next = Math.round(next * 1e9) / 1e9;
  return next !== current ? next : null;
}

function setVariable(v, value) {
  send({ SetVariable: { name: v.id, value } });
}

/** The control that sets a variable: a switch, a list, −/+ or a field. */
function variableEditor(v) {
  const current = variableValue(v);
  if (v.enumeration) {
    const select = h("select", {
      onchange: () => { select.blur(); setVariable(v, select.value); },
    }, v.enumeration.values.map((value) => h("option", { value, selected: value === current }, value)));
    return select;
  }
  if (typeof current === "boolean") {
    return h("button.toggle", {
      class: current ? "on" : null,
      title: "Switch it",
      onclick: () => setVariable(v, !current),
    }, current ? "true" : "false");
  }
  const number = typeof current === "number";
  // A plain text field, also for numbers: the browser's own up/down
  // arrows changed the value without sending it. Stepped numbers get
  // the − and + buttons instead; any number can be typed and sent with
  // Enter.
  const field = h("input.value", {
    type: "text",
    inputMode: number ? "decimal" : undefined,
    class: number ? "number" : null,
    value: valueText(current),
  });
  const go = () => {
    const text = field.value.trim();
    if (number) {
      const n = Number(text.replace(",", "."));
      if (text === "" || Number.isNaN(n)) return toast(`${v.name} needs a number`, true);
      if (v.min !== null && v.min !== undefined && n < v.min) return toast(`${v.name} is at least ${valueText(v.min)}`, true);
      if (v.max !== null && v.max !== undefined && n > v.max) return toast(`${v.name} is at most ${valueText(v.max)}`, true);
      setVariable(v, n);
    } else {
      setVariable(v, field.value);
    }
    field.blur();
  };
  field.addEventListener("keydown", (e) => {
    if (e.key === "Enter") go();
    if (e.key === "Escape") { field.value = valueText(current); field.blur(); render(); }
  });
  field.addEventListener("blur", () => setTimeout(render, 0));
  if (!number || !v.step) return h("span.editor", field);
  const step = (up) => {
    const next = stepped(v, current, up);
    return h("button.step", {
      disabled: next === null,
      title: up ? `+${valueText(v.step)}` : `−${valueText(v.step)}`,
      onclick: () => setVariable(v, next),
    }, up ? "+" : "−");
  };
  return h("span.editor", step(false), field, step(true));
}

function selectAuto(kind, name) {
  location.hash = `#automations/${kind}/${encodeURIComponent(name)}`;
}

function selectedAuto() {
  // The hash: #automations/<kind>/<name>.
  const [, rest] = location.hash.replace(/^#/, "").split(/\/(.*)/s);
  if (rest) {
    const [kind, ...name] = rest.split("/");
    return { kind, name: decodeURIComponent(name.join("/")) };
  }
  const a = state.automations;
  if (a.rules.length) return { kind: "rule", name: a.rules[0].name };
  if (a.triggers.length) return { kind: "trigger", name: a.triggers[0].name };
  return null;
}

/** The file of the selected entry, for short names and the variables shown first. */
function selectedFile(sel) {
  const a = state.automations;
  if (!sel) return null;
  if (sel.kind === "file") return sel.name;
  if (sel.kind === "rule") return a.rules.find((r) => r.name === sel.name)?.file ?? null;
  if (sel.kind === "trigger") return a.triggers.find((t) => t.name === sel.name)?.file ?? null;
  if (sel.kind === "variable") return a.variables.find((v) => v.id === sel.name)?.file ?? null;
  return null;
}

/** The variable IDs the selected rule or trigger reads or sets. */
function usedVariables(sel) {
  const a = state.automations;
  const entry = sel?.kind === "rule" ? a.rules.find((r) => r.name === sel.name)
    : sel?.kind === "trigger" ? a.triggers.find((t) => t.name === sel.name) : null;
  if (!entry) return new Set();
  const read = entry.inputs.filter((i) => i.source.Variable).map((i) => i.source.Variable);
  return new Set([...read, ...(entry.sets_on || []), ...(entry.sets_off || []), ...(entry.sets || [])]);
}

function toggleFold(list, name) {
  const folded = state.ui[list] || [];
  state.ui[list] = folded.includes(name) ? folded.filter((n) => n !== name) : [...folded, name];
  saveUi();
  render();
}

function renderProblems() {
  const a = state.automations;
  const out = [];
  if (a.paused) {
    out.push(h("div.banner.paused",
      h("span", "⏸ Paused: commands to devices aren't sent"),
      h("button", { onclick: () => send({ PauseAutomations: { paused: false } }) }, "Resume")));
  }
  if (a.error) out.push(h("div.banner.error", `Automations: ${a.error}`));
  for (const f of a.files.filter((f) => f.error)) {
    out.push(h("div.banner.error", `${f.name}: ${f.error}`));
  }
  for (const f of (a.mappers || []).filter((f) => f.error)) {
    out.push(h("div.banner.error", `mapper/${f.name}: ${f.error}`));
  }
  return out;
}

function renderRuleList(sel) {
  const a = state.automations;
  const folded = state.ui.foldedFiles || [];
  const rows = [];
  const isSel = (kind, name) => sel && sel.kind === kind && sel.name === name;
  for (const file of automationFiles()) {
    const closed = folded.includes(file);
    const color = closed ? fileColor(file) : null;
    rows.push(h("li.file", { class: isSel("file", file) ? "selected" : null },
      h("button.fold", { title: closed ? "Show its rules" : "Fold them away", onclick: () => toggleFold("foldedFiles", file) }, closed ? "▸" : "▾"),
      h("a.name", { href: `#automations/file/${encodeURIComponent(file)}` }, file),
      fileError(file) ? h("span.bad", " ✖") : null,
      closed ? h("span.dim", `  ${fileCounts(file)}`) : null,
      color ? h("span.status." + color, " ●") : null));
    if (closed) continue;
    for (const r of a.rules.filter((r) => r.file === file)) {
      rows.push(h("li.entry", { class: isSel("rule", r.name) ? "selected" : null, onclick: () => selectAuto("rule", r.name) },
        ruleDot(ruleState(r.name)?.status), " ", r.short || r.name));
    }
    for (const t of a.triggers.filter((t) => t.file === file)) {
      const s = triggerState(t.name);
      rows.push(h("li.entry", { class: isSel("trigger", t.name) ? "selected" : null, onclick: () => selectAuto("trigger", t.name) },
        triggerMark(t), " ", t.short || t.name,
        s && s.count ? h("span.dim", ` ${s.count}×`) : null));
    }
  }
  return h("section.panel.rules",
    h("h2", `Rules (${a.rules.length})`, h("span.spacer"),
      a.paused
        ? h("button", { onclick: () => send({ PauseAutomations: { paused: false } }) }, "Resume")
        : h("button", {
          title: "Rules keep running, but no commands go to devices (for trying out scripts)",
          onclick: () => send({ PauseAutomations: { paused: true } }),
        }, "Pause")),
    h("ul.tree", rows));
}

function renderVariables(sel) {
  const a = state.automations;
  if (!a.variables.length) return null;
  const used = usedVariables(sel);
  // As in the TUI: the global variables, then the selected file's own.
  // A global variable selected keeps the file chosen before it; with
  // nothing selected, the first file is in scope.
  const picked = selectedFile(sel);
  if (picked) state.scopeFile = picked;
  const files = automationFiles();
  if (!files.includes(state.scopeFile)) state.scopeFile = files[0] ?? null;
  const here = state.scopeFile;
  const groups = [null, here]
    .filter((g, i, all) => all.indexOf(g) === i)
    .filter((g) => a.variables.some((v) => v.file === g));
  if (!groups.length) return null;
  const count = a.variables.filter((v) => groups.includes(v.file)).length;
  const folded = state.ui.foldedGroups || [];
  const rows = [];
  for (const group of groups) {
    const name = group ?? "Global";
    const closed = folded.includes(name);
    const count = a.variables.filter((v) => v.file === group).length;
    rows.push(h("tr.group", h("td", { colSpan: 2 },
      h("button.fold", { onclick: () => toggleFold("foldedGroups", name) }, closed ? "▸" : "▾"),
      h("span.name", name),
      closed ? h("span.dim", `  ${count === 1 ? "1 variable" : `${count} variables`}`) : null)));
    if (closed) continue;
    for (const v of a.variables.filter((v) => v.file === group)) {
      const selected = sel && sel.kind === "variable" && sel.name === v.id;
      rows.push(h("tr.variable", { class: selected ? "selected" : null },
        h("td.vname",
          h("a", { href: `#automations/variable/${encodeURIComponent(v.id)}`, title: v.description || typeText(v) }, v.name),
          used.has(v.id) ? h("span.warn", { title: "Read or set by the selected rule" }, " ◂") : null),
        h("td", variableEditor(v))));
    }
  }
  return h("section.panel.variables", h("h2", here ? `Variables · ${here} (${count})` : `Variables (${count})`), h("table.vars", h("tbody", rows)));
}

function infoRows(rows) {
  return h("div.info", rows.filter(Boolean).map(([label, value]) => [h("span.label", label), h("span", value)]));
}

function inputsTable(inputs, values, here) {
  if (!inputs.length) return null;
  return h("table.inputs",
    h("thead", h("tr", h("th", "Input"), h("th", "From"), h("th", "Value"))),
    h("tbody", inputs.map((input, n) => {
      const value = values ? values[n] : undefined;
      const source = input.source;
      const from = source.Rule
        ? h("a", { href: `#automations/rule/${encodeURIComponent(source.Rule)}` }, inputLabel(source, here))
        : source.Variable
          ? h("a", { href: `#automations/variable/${encodeURIComponent(source.Variable)}` }, inputLabel(source, here))
          : source.Button
            ? h("a", { href: "#dashboard" }, inputLabel(source, here))
            : inputLabel(source, here);
      return h("tr",
        h("td", input.name),
        h("td", from),
        h("td.value", { class: value === undefined || value === null ? "missing" : null },
          value === undefined || value === null ? "—" : valueText(value)));
    })));
}

/**
 * A command of a rule or trigger: "Hall/Lamp brightness = 200 (when on,
 * from the script, sent 21:04)". Hovering over a value worked out by the
 * script shows its function.
 */
function sendRow(send, sent, whenText) {
  if (send.value !== undefined && send.value !== null) {
    return ["Sends", h("span", `${send.target} ${send.value}`, h("span.dim", ` (${whenText})`))];
  }
  const code = send.code || "(the function couldn't be found in the script)";
  const value = sent?.value ?? null;
  const shown = h("span.code-hover", { title: code }, value ?? "(from the script)");
  let note;
  if (!sent) note = h("span.dim", ` (${whenText}, from the script, not sent yet)`);
  else if (!sent.problem) note = h("span.dim", ` (${whenText}, from the script, sent ${when(sent.at)})`);
  else {
    note = h("span.dim", ` (${whenText}, from the script, ${when(sent.at)}: `,
      h(value !== null && sent.problem.startsWith("paused") ? "span.warn" : "span.bad", sent.problem), ")");
  }
  return ["Sends", h("span", `${send.target} `, shown, note)];
}

function renderRuleDetails(rule) {
  const s = ruleState(rule.name);
  const here = rule.file;
  const sets = [];
  if (rule.sets_on?.length) sets.push(`${rule.sets_on.map(variableName).join(", ")} when on`);
  if (rule.sets_off?.length) sets.push(`${rule.sets_off.map(variableName).join(", ")} when off`);
  const values = (list) => list.map(([k, v]) => `${k} = ${valueText(v)}`).join(", ");
  const controls = (rule.controls || []).map((c) => {
    const on = c.on || [], off = c.off || [];
    const parts = [];
    if (on.length) parts.push(`${values(on)} when on`);
    if (off.length) parts.push(`${values(off)} when off`);
    const keys = [...new Set([...on, ...off].map(([k]) => k))].sort();
    // One key: "Hall/Lamp state: ON when on, OFF when off (now OFF)".
    const single = keys.length === 1 && on.length <= 1 && off.length <= 1;
    let text = `${c.device}: ${parts.join("; ")}`;
    if (single) {
      text = `${c.device} ${keys[0]}:`;
      if (on.length) text += ` ${valueText(on[0][1])} when on`;
      if (off.length) text += `, ${valueText(off[0][1])} when off`;
    }
    const now = keys
      .filter((k) => isDeviceValue(c.device, k) && deviceValue(c.device, k) !== undefined)
      .map((k) => (single ? "" : `${k} = `) + valueText(deviceValue(c.device, k)));
    if (now.length) text += ` (now ${now.join(", ")})`;
    return ["Controls", text];
  });
  const rows = [
    sets.length ? ["Sets", sets.join(" · ")] : null,
    ...controls,
    ...(rule.sends_on || []).map((send, n) => sendRow(send, s?.sent_on?.[n], "when on")),
    ...(rule.sends_off || []).map((send, n) => sendRow(send, s?.sent_off?.[n], "when off")),
    timers(rule).length ? ["Timers", timers(rule).join(" · ")] : null,
  ];
  if (s) {
    rows.push(["State", h("span",
      h("span." + STATUS_CLASSES[s.status], s.status.toLowerCase()),
      h("span.dim", ` since ${when(s.changed)} (${age(s.changed)} ago)`))]);
    const timer = countdown(s);
    if (timer) rows.push(["Timer", h("span.warn", timer)]);
    if (s.next_notice && s.status === "On") {
      rows.push(["Remind", `again at ${when(s.next_notice)} (in ${durationText(s.next_notice - Date.now())})`]);
    }
    if (s.notice && rule.notifies) rows.push(["Notice", h("span.warn", s.notice)]);
    if (s.error) rows.push(["Error", h("span.bad", s.error)]);
  } else {
    rows.push(["State", h("span.dim", "not worked out yet")]);
  }
  // Its timer, by hand (as r and c on the TUI).
  const buttons = [];
  const short = rule.short || rule.name;
  if (s?.until) {
    buttons.push(h("button", {
      title: "Start the delay over from its full time",
      onclick: () => send({ RestartTimer: { rule: rule.name } }),
    }, "Restart delay"));
    const what = s.status === "On" ? "turns off" : "turns on";
    buttons.push(h("button", {
      title: `End the delay now: ${short} ${what} at once`,
      onclick: () => {
        if (confirm(`End the delay of ${short}?\n${short} ${what} now.`)) send({ CancelTimer: { rule: rule.name } });
      },
    }, "End delay"));
  } else if (s?.next_notice && s.status === "On") {
    buttons.push(h("button", { onclick: () => send({ RestartTimer: { rule: rule.name } }) }, "Restart reminder"));
    buttons.push(h("button", { onclick: () => send({ CancelTimer: { rule: rule.name } }) }, "Stop reminders"));
  }
  return h("section.panel.details",
    h("h2", ruleDot(s?.status), rule.short || rule.name, h("span.dim", rule.file)),
    rule.description ? h("p.description", rule.description) : null,
    inputsTable(rule.inputs, s?.inputs, here),
    infoRows(rows),
    buttons.length ? h("div.buttons", buttons) : null);
}

function renderTriggerDetails(trigger) {
  const s = triggerState(trigger.name);
  let on = trigger.on.join(", ");
  if (trigger.filtered) on += ", if its when agrees";
  const does = [];
  if (trigger.sets?.length) does.push(`sets ${trigger.sets.map(variableName).join(", ")}`);
  if (trigger.notifies) does.push("notifies");
  if (trigger.restarts?.length) {
    const names = trigger.restarts.map((key) => {
      const r = state.automations.rules.find((r) => r.name === key);
      return r ? entryLabel(r, trigger.file) : key;
    });
    does.push(`restarts ${names.join(", ")}`);
  }
  if (trigger.sends?.length) does.push("sends");
  const rows = [
    ["Fires", `on every message or change of ${on}`],
    ["Does", does.join(" · ") || "–"],
    ...(trigger.sends || []).map((send, n) => sendRow(send, s?.sent?.[n], "when it fires")),
  ];
  if (s) {
    rows.push(["Fired", s.fired
      ? `${s.count} time${s.count === 1 ? "" : "s"} since the daemon started, last at ${when(s.fired)} (${age(s.fired)} ago)`
      : h("span.dim", "not yet")]);
    if (s.notice) rows.push(["Notice", h("span.warn", s.notice)]);
    for (const e of [s.error, s.failed].filter(Boolean)) rows.push(["Error", h("span.bad", e)]);
  }
  return h("section.panel.details",
    h("h2", triggerMark(trigger), `Trigger ${trigger.short || trigger.name}`, h("span.dim", trigger.file)),
    trigger.description ? h("p.description", trigger.description) : null,
    inputsTable(trigger.inputs, s?.inputs, trigger.file),
    infoRows(rows));
}

function renderFileDetails(file) {
  const a = state.automations;
  const error = fileError(file);
  const rows = [
    ...a.rules.filter((r) => r.file === file).map((r) => {
      const s = ruleState(r.name);
      return h("li.entry", { onclick: () => selectAuto("rule", r.name) },
        ruleDot(s?.status), ` ${r.short}  `,
        h("span." + (STATUS_CLASSES[s?.status] || "dim"), s ? s.status.toLowerCase() : "–"),
        s?.error ? h("span.bad", `  ${s.error}`) : null);
    }),
    ...a.triggers.filter((t) => t.file === file).map((t) => {
      const s = triggerState(t.name);
      return h("li.entry", { onclick: () => selectAuto("trigger", t.name) },
        triggerMark(t), ` ${t.short}`,
        s && s.count ? h("span.dim", `  ${s.count}×`) : null,
        s && (s.error || s.failed) ? h("span.bad", `  ${s.error || s.failed}`) : null);
    }),
  ];
  return h("section.panel.details",
    h("h2", file, h("span.dim", fileCounts(file))),
    error ? h("p.bad.description", error) : null,
    rows.length ? h("ul.tree", rows) : h("div.empty", "Nothing in it yet"));
}

function renderVariableDetails(v) {
  const a = state.automations;
  const reads = (inputs) => inputs.some((i) => i.source.Variable === v.id);
  const here = v.file;
  const names = (rules, triggers) => {
    const list = [...rules.map((r) => entryLabel(r, here)), ...triggers.map((t) => entryLabel(t, here))];
    return list.length ? list.join(", ") : h("span.dim", "–");
  };
  const rows = [
    ["Value", variableEditor(v)],
    ["Type", typeText(v)],
    ["Scope", v.file ? `its file, ${v.file}` : `global (declared in ${v.declared_in})`],
    ["Initial", valueText(v.initial)],
    ["Set when", names(
      a.rules.filter((r) => (r.sets_on || []).includes(v.id) || (r.sets_off || []).includes(v.id)),
      a.triggers.filter((t) => (t.sets || []).includes(v.id)))],
    ["Read by", names(a.rules.filter((r) => reads(r.inputs)), a.triggers.filter((t) => reads(t.inputs)))],
  ];
  return h("section.panel.details",
    h("h2", `Variable ${v.name}`),
    v.description ? h("p.description", v.description) : null,
    infoRows(rows),
    h("p.dim.description", "Rules reading it follow at once."));
}

function renderAutomations() {
  const a = state.automations;
  if (!a.rules.length && !a.triggers.length && !a.variables.length) {
    return [...renderProblems(), h("section.panel", h("div.empty",
      `No rules yet. Write them in .rhai files in ${a.folder || "scripts/automation"}; `
      + "examples.rhai there has examples to start from. The daemon picks up changes while it runs."))];
  }
  const sel = selectedAuto();
  let details = null;
  if (sel?.kind === "rule") {
    const rule = a.rules.find((r) => r.name === sel.name);
    if (rule) details = renderRuleDetails(rule);
  } else if (sel?.kind === "trigger") {
    const trigger = a.triggers.find((t) => t.name === sel.name);
    if (trigger) details = renderTriggerDetails(trigger);
  } else if (sel?.kind === "file") {
    if (automationFiles().includes(sel.name)) details = renderFileDetails(sel.name);
  } else if (sel?.kind === "variable") {
    const v = a.variables.find((v) => v.id === sel.name);
    if (v) details = renderVariableDetails(v);
  }
  details ??= h("section.panel.details", h("div.empty", "Nothing selected (it may have been removed)."));
  return [...renderProblems(), h("div.automations", renderRuleList(sel), renderVariables(sel), details)];
}

// ---- Monitors ----------------------------------------------------------------

const MONITOR_COLUMNS = ["Device", "Location", "Value", "Level", "Notify", "Profile"];
const BATTERY_MARGIN = 5;

const monitorState = (m) =>
  state.monitorStates.find((s) => s.device_id === m.device_id && s.key === m.key);

/** The name shown for a device of My devices. */
function deviceName(id) {
  const d = state.devices.find((x) => x.id === id);
  return d ? displayName(d) : id;
}

function deviceLocation(id) {
  const d = state.devices.find((x) => x.id === id);
  return d ? locationName(d.location) : null;
}

/** The model's description of a device's value, if any. */
function specOf(id, key) {
  return specs(state.nodes.get(id)).find((s) => s.key === key) || null;
}

function findProfile(name) {
  const wanted = (name || "").trim().toLowerCase();
  return state.batteryProfiles.profiles.find((p) => p.name.toLowerCase() === wanted) || null;
}

/** "2.5 – 3", "2500 – 3000 curve" or "script" (battery.rs `summary`). */
function profileSummary(p) {
  const range = p.empty !== null && p.empty !== undefined && p.full !== null && p.full !== undefined
    ? `${valueText(p.empty)} – ${valueText(p.full)}` : null;
  if (!range) return "script";
  return p.scripted ? `${range} curve` : range;
}

/** Low, middle or high, as a colour class (battery.rs `Level::of`). */
function percentClass(p) {
  return p < 100 / 3 ? "bad" : p < 200 / 3 ? "warn" : "ok";
}

/** The colour class of a notification level. */
function noticeClass(level) {
  return level === "error" ? "bad strong" : level === "warn" ? "warn" : "cyan";
}

/** Monitors in display order, lowest level first at the start (as the
 * TUI's `monitor_order`); without a level (or threshold) last. */
function monitorOrder() {
  const { column, ascending } = state.ui.monitorSort;
  const level = (m) => monitorState(m)?.percent ?? null;
  const threshold = (m) => (typeof m.threshold === "number" ? m.threshold : null);
  const name = (m) => deviceName(m.device_id).toLowerCase();
  const text = (m) => ({
    Location: (deviceLocation(m.device_id) || "").toLowerCase(),
    Value: m.key.toLowerCase(),
    Profile: (m.profile || "").toLowerCase(),
  }[column] ?? name(m));
  const numbers = (x, y) => {
    if (x !== null && y !== null) return ascending ? x - y : y - x;
    if (x !== null) return -1;
    if (y !== null) return 1;
    return 0;
  };
  return state.monitors.map((m, i) => [m, i]).sort(([a, i], [b, j]) => {
    let c;
    if (column === "Level") c = numbers(level(a), level(b));
    else if (column === "Notify") c = numbers(threshold(a), threshold(b));
    else c = ascending ? text(a).localeCompare(text(b)) : text(b).localeCompare(text(a));
    return c || name(a).localeCompare(name(b)) || i - j;
  }).map(([m]) => m);
}

/** A bar filled up to `percent`, red at the low end, yellow in the middle
 * and green at the high end. */
function levelBar(percent) {
  const filled = percent > 0 ? Math.max(percent, 3) : 0;
  return h("span.bar", { title: `${Math.round(percent)} %` },
    h("span.rest", { style: `width: ${100 - Math.min(filled, 100)}%` }));
}

/** When the monitor notifies, e.g. `< 20 %` or `is open`. */
function notifyText(m) {
  if (m.threshold === null || m.threshold === undefined) return null;
  const spec = specOf(m.device_id, m.key);
  const t = m.threshold;
  const shown = m.type === "battery" ? `${valueText(t)} %`
    : typeof t === "boolean" ? (spec ? boolLabel(spec, t) : t ? "on" : "off")
    : spec ? displayValue(spec, t) : valueText(t);
  const sign = { below: "<", above: ">", is: "is" }[m.when || "below"];
  return `${sign} ${shown}`;
}

function valueLabel(m) {
  return m.key ? m.key : "(any)";
}

/** The Level column of a generic monitor: its state (ui/monitors.rs). */
function genericStatus(m, s) {
  const silent = s?.silent;
  if (!m.key && !silent) {
    return s?.reported ? h("span.ok", "ok") : h("span.dim", "waiting for a report");
  }
  if (s?.triggered) return h("span", { class: noticeClass(m.level || "warn") }, `● notifying (${m.level || "warn"})`);
  if (silent) {
    return h("span", { class: noticeClass(m.silent_level || "warn") },
      `● silent ${s.reported ? age(s.reported) : "(never reported)"}`);
  }
  if (!s?.shown) return h("span.dim", "no value yet");
  if (m.threshold === null || m.threshold === undefined) return h("span.dim", "not notifying");
  return h("span.ok", "ok");
}

function monitorRow(m) {
  const s = monitorState(m);
  const generic = m.type === "generic";
  let levelCell, now, profileCell;
  if (generic) {
    levelCell = genericStatus(m, s);
    now = m.key ? (s?.shown ?? "–") : "";
    profileCell = m.text ? m.text : h("span.dim", "generic");
  } else {
    const profile = findProfile(m.profile);
    if (s?.error) profileCell = h("span.bad", s.error);
    else if (profile) profileCell = [profile.name, h("span.dim", `  ${profileSummary(profile)}`)];
    else if (!m.profile) profileCell = h("span.bad", "choose a profile");
    else profileCell = h("span.bad", `no profile "${m.profile}"`);
    if (s?.percent !== null && s?.percent !== undefined && s.value !== null && s.value !== undefined) {
      levelCell = h("span.level", levelBar(s.percent),
        h("span.percent", { class: percentClass(s.percent) }, `${Math.round(s.percent)} %`));
      now = valueText(s.value);
    } else {
      levelCell = s?.error ? h("span.bad", "profile script failed")
        : h("span.dim", profile ? "no value yet" : "no profile");
      now = s?.value !== null && s?.value !== undefined ? valueText(s.value) : "–";
    }
  }
  const reported = s?.reported ? `${age(s.reported)} ago` : null;
  const notify = notifyText(m);
  const editing = state.monitorForm?.replace;
  const selected = editing && editing[0] === m.device_id && editing[1] === m.key;
  return h("tr.row", {
    class: selected ? "selected" : null,
    onclick: () => { state.monitorForm = formFor(m); render(); },
  },
  h("td", deviceName(m.device_id)),
  h("td.cyan", deviceLocation(m.device_id) ?? ""),
  h("td", valueLabel(m)),
  h("td", levelCell),
  h("td.now", now),
  h("td", { class: s?.silent ? noticeClass(m.silent_level || "warn") : reported ? null : "dim" }, reported ?? "not yet"),
  h("td", { class: notify === null ? "dim" : s?.triggered ? noticeClass(m.level || "warn") : "dim" }, notify ?? "–"),
  h("td", profileCell));
}

function renderMonitorTable() {
  const add = h("button", { onclick: () => openMonitorForm(null) }, "Add monitor");
  const panel = h("section.panel",
    h("h2", `Monitors (${state.monitors.length})`, h("span.spacer"), add));
  if (!state.monitors.length) {
    panel.append(h("div.empty", "Nothing monitored yet. Add a monitor to watch a value of one of My devices: "
      + "a battery, or any value passing a threshold."));
    return panel;
  }
  const { column, ascending } = state.ui.monitorSort;
  const header = [
    ["Device", "Device"], ["Location", "Location"], ["Value", "Value"], ["Level", "Level"],
    ["Now", null], ["Reported", null], ["Notify", "Notify"], ["Profile / text", "Profile"],
  ].map(([label, key]) => (key === null ? h("th", label) : h("th.sort", {
    class: key === column ? "sorted" : null,
    onclick: () => {
      state.ui.monitorSort = key === column ? { column, ascending: !ascending } : { column: key, ascending: true };
      saveUi();
      render();
    },
  }, key === column ? `${label} ${ascending ? "▲" : "▼"}` : label)));
  panel.append(h("table.monitors",
    h("thead", h("tr", header)),
    h("tbody", monitorOrder().map(monitorRow))));
  return panel;
}

function renderMonitors() {
  if (!state.monitorsEnabled) {
    return [h("section.panel", h("div.empty",
      "Monitors are off. To turn them on, add this to smarthome.toml and restart the daemon:",
      h("pre", "[monitors]\nenabled = true")))];
  }
  const banners = [];
  const p = state.batteryProfiles;
  if (p.error) {
    banners.push(h("div.banner.error", `${p.file || "battery_profiles.rhai"}: ${p.error} (its last good version is used)`));
  }
  const form = state.monitorForm ? [renderMonitorForm(state.monitorForm)] : [];
  return [...banners, renderMonitorTable(), ...form];
}

// ---- The monitor form (as the TUI's) -----------------------------------------

/** My devices by name, then location. */
function formDevices() {
  return [...state.devices].sort((a, b) =>
    displayName(a).toLowerCase().localeCompare(displayName(b).toLowerCase())
    || (locationName(a.location) || "").toLowerCase().localeCompare((locationName(b.location) || "").toLowerCase()))
    .map((d) => d.id);
}

/** A device's value as a number, typed by its model (battery.rs `value_of`). */
function numberOf(node, key) {
  const raw = node.properties[key]?.value;
  if (raw === undefined) return null;
  const spec = specs(node).find((s) => s.key === key);
  const v = spec ? interpret(spec, raw).value : raw;
  if (typeof v === "number") return v;
  if (typeof v === "string" && v.trim() !== "" && !Number.isNaN(Number(v.trim()))) return Number(v.trim());
  return null;
}

/** The value a generic monitor watches, typed by the model (monitor.rs `reading`). */
function readingOf(id, key) {
  const node = state.nodes.get(id);
  const raw = node?.properties[key]?.value;
  if (raw === undefined || raw === null) return null;
  const spec = specOf(id, key);
  if (!spec) return raw;
  const r = interpret(spec, raw);
  return r.error || r.value === null ? null : r.value;
}

const isBatteryKey = (key) => /batt|volt/i.test(key);

/** Number values, voltage first, then battery ones (battery.rs `candidate_keys`). */
function candidateKeys(node) {
  const keys = specs(node).filter((s) => s.type === "number" && s.access !== "write").map((s) => s.key);
  for (const key of Object.keys(node.properties)) {
    if (!keys.includes(key) && numberOf(node, key) !== null) keys.push(key);
  }
  const rank = (k) => (/volt/i.test(k) ? 0 : /batt/i.test(k) ? 1 : 2);
  return keys.sort((a, b) => rank(a) - rank(b) || (a < b ? -1 : a > b ? 1 : 0));
}

/** The keys a device offers for a monitor of `kind`; "" is none (silence only). */
function keysOf(kind, id) {
  const node = state.nodes.get(id);
  if (!node) return [];
  if (kind === "battery") return candidateKeys(node);
  const keys = specs(node).filter((s) => s.access !== "write").map((s) => s.key);
  for (const key of Object.keys(node.properties)) if (!keys.includes(key)) keys.push(key);
  keys.push("");
  return keys;
}

const formSpec = (f) => specOf(f.device, f.key.trim());
const formReading = (f) => readingOf(f.device, f.key.trim());

function isNumeric(spec, current) {
  return spec ? spec.type === "number" : typeof current === "number";
}

/** below/above/is for numbers, is for the rest. */
function formConditions(f) {
  if (f.kind === "battery") return ["below"];
  return isNumeric(formSpec(f), formReading(f)) ? ["below", "above", "is"] : ["is"];
}

/** What "is" can be chosen from (on/off, enum). */
function formOptions(f) {
  const spec = formSpec(f);
  if (spec?.type === "bool") return [true, false];
  if (spec?.type === "enum") return spec.values || [];
  if (!spec && typeof formReading(f) === "boolean") return [true, false];
  return [];
}

function formValueLabel(f, v) {
  if (typeof v === "boolean") {
    const spec = formSpec(f);
    return spec ? boolLabel(spec, v) : v ? "on" : "off";
  }
  return valueText(v);
}

function fitCondition(f) {
  const conditions = formConditions(f);
  const unset = f.when === "is" && f.threshold.trim() === "";
  if (!conditions.includes(f.when) || (unset && conditions[0] !== "is")) {
    f.when = conditions[0];
    f.threshold = "";
  }
}

/** The profile other monitors of the same model and value use, else the
 * one with the model's range, else one for its unit (battery.rs). */
function suggestProfile(f) {
  const profiles = state.batteryProfiles.profiles;
  const model = (id) => {
    const m = state.nodes.get(id)?.recognition?.model;
    return m ? `${m.vendor}\u0000${m.model}` : null;
  };
  const here = model(f.device);
  const used = here === null ? null : state.monitors.find((b) =>
    b.device_id !== f.device && b.key === f.key && findProfile(b.profile) && model(b.device_id) === here)?.profile;
  const spec = formSpec(f);
  const byRange = spec && spec.min !== null && spec.min !== undefined && spec.max !== null && spec.max !== undefined
    ? profiles.find((p) => p.empty === spec.min && p.full === spec.max) : null;
  const byUnit = spec?.unit ? profiles.find((p) => p.unit === spec.unit) : null;
  const p = (used && findProfile(used)) || byRange || byUnit || findProfile(f.profile) || profiles[0];
  if (p) f.profile = p.name;
}

function pickKey(f, index) {
  f.key = keysOf(f.kind, f.device)[index] ?? "";
  if (f.kind === "battery") suggestProfile(f);
  else fitCondition(f);
}

/** For its kind: a battery monitor starts at the first device with a
 * battery value that isn't monitored yet. */
function startKind(f) {
  if (f.kind === "battery") {
    const fits = (id) => {
      const node = state.nodes.get(id);
      return node && candidateKeys(node).some(isBatteryKey)
        && !state.monitors.some((m) => m.device_id === id && m.type === "battery");
    };
    const first = f.devices.find(fits);
    if (first && !f.replace) f.device = first;
    f.when = "below";
    if (Number.isNaN(Number(f.threshold.trim())) || f.threshold.trim() === "") f.threshold = "";
  }
  pickKey(f, 0);
}

function openMonitorForm(m) {
  const devices = formDevices();
  if (!devices.length) return toast("Add devices to My devices first", true);
  state.monitorForm = m ? formFor(m) : (() => {
    const f = {
      replace: null, devices, device: devices[0], kind: "battery", key: "", profile: "",
      when: "below", threshold: "", level: "warn", margin: "", text: "", silent: "", silentLevel: "warn",
    };
    startKind(f);
    return f;
  })();
  render();
}

function formFor(m) {
  const f = {
    replace: [m.device_id, m.key], devices: formDevices(), device: m.device_id, kind: m.type || "battery",
    key: m.key, profile: m.profile || "", when: m.when || "below", threshold: "",
    level: m.level || "warn", margin: m.margin === null || m.margin === undefined ? "" : valueText(m.margin),
    text: m.text || "", silent: m.silent_after || "", silentLevel: m.silent_level || "warn",
  };
  if (m.threshold !== null && m.threshold !== undefined) f.threshold = formValueLabel(f, m.threshold);
  if (f.kind === "battery" && !findProfile(f.profile)) suggestProfile(f);
  return f;
}

/** The typed threshold: {value} (null for off) or {error}. */
function formThreshold(f) {
  const text = f.threshold.trim();
  if (!text) return { value: null };
  const n = Number(text.replace(",", "."));
  if (f.kind === "battery") {
    return Number.isNaN(n) ? { error: "Notify below must be a level from 1 to 99 %" } : { value: n };
  }
  if (f.when !== "is") return Number.isNaN(n) ? { error: `Notify ${f.when} needs a number` } : { value: n };
  const options = formOptions(f);
  const found = options.find((v) =>
    formValueLabel(f, v).toLowerCase() === text.toLowerCase() || valueText(v).toLowerCase() === text.toLowerCase());
  if (found !== undefined) return { value: found };
  if (options.length) return { error: `Choose one of: ${options.map((v) => formValueLabel(f, v)).join(", ")}` };
  return { value: !Number.isNaN(n) && isNumeric(formSpec(f), formReading(f)) ? n : text };
}

/** Checks a time like 30m, 24h, 2d or 1d12h (monitor.rs `Period::parse`). */
function periodError(text) {
  const t = text.replace(/\s+/g, "");
  return /^(\d+[mhdw])+$/i.test(t) && /[1-9]/.test(t) ? null
    : `"${text.trim()}" isn't a time like 30m, 24h, 2d or 1d12h`;
}

/** The next threshold for − and + (as ↑↓ in the TUI). */
function stepThreshold(f, up) {
  const now = Number(f.threshold.trim().replace(",", "."));
  const has = f.threshold.trim() !== "" && !Number.isNaN(now);
  if (f.kind === "battery") {
    let next = !has ? (up ? 20 : null) : up ? (Math.floor(now / 5) + 1) * 5 : (Math.ceil(now / 5) - 1) * 5;
    if (next !== null) next = Math.min(Math.max(next, 0), 95);
    f.threshold = next && next > 0 ? valueText(next) : "";
    return;
  }
  let next;
  if (has) next = up ? Math.floor(now) + 1 : Math.ceil(now) - 1;
  else {
    const r = formReading(f);
    next = typeof r === "number" ? Math.round(r) : 0;
  }
  f.threshold = valueText(next);
}

function saveMonitorForm(f) {
  const fail = (e) => { f.error = e; toast(e, true); render(); };
  const threshold = formThreshold(f);
  if (threshold.error) return fail(threshold.error);
  let margin = null;
  if (f.margin.trim()) {
    margin = Number(f.margin.trim().replace(",", "."));
    if (Number.isNaN(margin)) return fail("The margin must be a number");
  }
  if (f.silent.trim()) {
    const e = periodError(f.silent);
    if (e) return fail(e);
  }
  const monitor = {
    type: f.kind,
    device_id: f.device,
    key: f.key.trim(),
    profile: f.kind === "battery" ? f.profile : "",
    when: f.when,
    level: f.level,
    silent_level: f.silentLevel,
  };
  if (threshold.value !== null) monitor.threshold = threshold.value;
  if (f.text.trim()) monitor.text = f.text.trim();
  if (margin !== null) monitor.margin = margin;
  if (f.silent.trim()) monitor.silent_after = f.silent.replace(/\s+/g, "");
  f.error = null;
  change({ SetMonitor: { monitor, replace: f.replace } }, () => { state.monitorForm = null; });
}

function renderMonitorForm(f) {
  const set = (field, value, then) => { f[field] = value; f.error = null; if (then) then(f); document.activeElement?.blur(); render(); };
  const select = (options, current, onchange, attrs = {}) => {
    const el = h("select", { ...attrs, onchange: () => onchange(el.value) },
      options.map(([value, label]) => h("option", { value, selected: value === current }, label)));
    return el;
  };
  const text = (field, attrs = {}) => {
    const el = h("input", {
      type: "text", value: f[field], ...attrs,
      oninput: () => { f[field] = el.value; },
      onkeydown: (e) => {
        if (e.key === "Enter") { f[field] = el.value; saveMonitorForm(f); }
        if (e.key === "Escape") { state.monitorForm = null; document.activeElement?.blur(); render(); }
      },
    });
    return el;
  };
  const rows = [];
  const row = (label, ...content) => rows.push(h("span.label", label), h("span.row", ...content));

  row("Type", select([["battery", "battery"], ["generic", "generic"]], f.kind,
    (v) => set("kind", v, startKind)));

  const deviceOptions = f.devices.map((id) => {
    const loc = deviceLocation(id);
    return [id, loc ? `${deviceName(id)} · ${loc}` : deviceName(id)];
  });
  if (!f.devices.includes(f.device)) deviceOptions.unshift([f.device, deviceName(f.device)]);
  row("Device", select(deviceOptions, f.device, (v) => set("device", v, (x) => pickKey(x, 0))));

  const keys = keysOf(f.kind, f.device);
  if (keys.length) {
    const node = state.nodes.get(f.device);
    const options = keys.map((k) => {
      if (k === "") return ["", "(any) – only watch for silence"];
      const raw = node?.properties[k]?.value;
      const spec = specOf(f.device, k);
      const now = raw === undefined ? "" : `  (${spec ? displayValue(spec, interpret(spec, raw).value ?? raw) : valueText(raw)})`;
      return [k, k + now];
    });
    if (!keys.includes(f.key)) options.unshift([f.key, f.key || "(any)"]);
    row("Value", select(options, f.key, (v) => set("key", v, (x) => (x.kind === "battery" ? suggestProfile(x) : fitCondition(x)))));
  } else {
    row("Value", text("key", { class: "name", placeholder: "e.g. battery" }),
      h("span.dim", "the device hasn't reported since the daemon started"));
  }

  if (f.kind === "battery") {
    const profiles = state.batteryProfiles.profiles;
    if (!profiles.length) {
      row("Profile", h("span.bad", `No battery profiles yet: add them to ${state.batteryProfiles.file || "battery_profiles.rhai"}`));
    } else {
      const options = profiles.map((p) => [p.name, `${p.name}  (${profileSummary(p)})`]);
      if (f.profile && !findProfile(f.profile)) options.unshift([f.profile, `${f.profile} (doesn't exist)`]);
      const chosen = findProfile(f.profile);
      row("Profile", select(options, chosen ? chosen.name : f.profile, (v) => set("profile", v)),
        chosen?.description ? h("span.dim", chosen.description) : null);
    }
  } else {
    row("Notify", select(formConditions(f).map((c) => [c, c]), f.when, (v) => set("when", v, (x) => { x.threshold = ""; })));
  }

  const options = f.kind === "generic" && f.when === "is" ? formOptions(f) : [];
  if (options.length) {
    const labels = options.map((v) => formValueLabel(f, v));
    const current = labels.find((l) => l.toLowerCase() === f.threshold.trim().toLowerCase()) ?? "";
    row(f.kind === "battery" ? "Notify below" : "Threshold",
      select([["", "off (don't notify)"], ...labels.map((l) => [l, l])], current, (v) => set("threshold", v)));
  } else {
    const unit = f.kind === "battery" ? "%" : formSpec(f)?.unit || "";
    const step = (up) => h("button.step", {
      title: up ? "Up" : "Down",
      onclick: () => { stepThreshold(f, up); f.error = null; render(); },
    }, up ? "+" : "−");
    row(f.kind === "battery" ? "Notify below" : "Threshold",
      step(false), text("threshold", { class: "value", inputMode: "decimal", placeholder: "off" }), step(true),
      unit ? h("span.dim", unit) : null,
      h("span.dim", "empty: don't notify"));
  }
  const levels = [["error", "error"], ["warn", "warn"], ["info", "info"]];
  row("Level", select(levels, f.level, (v) => set("level", v)));
  if (f.kind === "battery" || f.when !== "is") {
    row("Margin", text("margin", { class: "value", inputMode: "decimal", placeholder: f.kind === "battery" ? String(BATTERY_MARGIN) : "0" }),
      h("span.dim", "how far back past the threshold before the notification ends"));
  }
  row("Text", text("text", { class: "wide", placeholder: "the usual one; {value} is replaced by the value" }));
  row("Silent after", text("silent", { class: "value", placeholder: "off" }),
    h("span.dim", "e.g. 24h: notify when the device hasn't reported for that long"));
  row("Silent level", select(levels, f.silentLevel, (v) => set("silentLevel", v)));

  const title = f.replace ? `${deviceName(f.replace[0])} ${f.replace[1] || "(any)"}` : "New monitor";
  return h("section.panel.details.monitor-form",
    h("h2", title, h("span.dim", f.replace ? "change the monitor" : "add a monitor")),
    h("div.actions", rows),
    f.error ? h("p.bad.form-error", f.error) : null,
    h("div.buttons",
      h("button.primary", { onclick: () => saveMonitorForm(f) }, f.replace ? "Save" : "Add monitor"),
      h("button", { onclick: () => { state.monitorForm = null; render(); } }, "Cancel"),
      f.replace ? h("span.spacer") : null,
      f.replace ? h("button.danger", {
        onclick: () => {
          const [id, key] = f.replace;
          if (!confirm(`Stop monitoring ${deviceName(id)} ${key || "(any)"}?`)) return;
          change({ RemoveMonitor: { device_id: id, key } }, () => { state.monitorForm = null; });
        },
      }, "Remove monitor") : null));
}

// ---- History -----------------------------------------------------------------

/** The graph's time ranges (as the TUI's `RANGES`); 24h at first. */
const HISTORY_RANGES = [
  ["1h", 3600e3], ["2h", 7200e3], ["6h", 6 * 3600e3], ["12h", 12 * 3600e3], ["24h", 24 * 3600e3],
  ["2d", 48 * 3600e3], ["7d", 7 * 24 * 3600e3], ["30d", 30 * 24 * 3600e3], ["all", null],
];
const MAX_HISTORY_MARKS = 8;
/** At most this often a shown history is asked for again after new values. */
const HISTORY_REFRESH_MS = 5000;
const CHANGES_STEP = 500;

const historyKey = (device, key, w) => JSON.stringify([device, key, w.len, w.end]);

/** "2026-12-20T18:00" (local time; with seconds when it has them). */
function localIso(ts) {
  const t = new Date(ts);
  const pad = (n) => String(n).padStart(2, "0");
  const s = `${t.getFullYear()}-${pad(t.getMonth() + 1)}-${pad(t.getDate())}T${pad(t.getHours())}:${pad(t.getMinutes())}`;
  return t.getSeconds() ? `${s}:${pad(t.getSeconds())}` : s;
}

/** The shown time window, from the address: {len (ms, null = all), end
 * (ms, null = now), preset (index in HISTORY_RANGES, -1 = custom)}. */
function historyWindow() {
  const { params } = screen();
  let preset = state.ui.historyRange;
  let len = HISTORY_RANGES[preset][1];
  const r = params.get("range");
  if (r !== null) {
    const i = HISTORY_RANGES.findIndex(([label]) => label === r);
    if (i >= 0) { preset = i; len = HISTORY_RANGES[i][1]; }
    else if (Number(r) >= 1000) { preset = -1; len = Math.round(Number(r)); }
  }
  let end = params.has("end") ? new Date(params.get("end")).getTime() : null;
  if (!Number.isFinite(end) || end >= Date.now()) end = null;
  return { len, end, preset };
}

/** "?range=…&end=…" for a window; "" for a preset ending now. */
function windowQuery(w) {
  const parts = [];
  if (w.preset < 0) parts.push(`range=${w.len}`);
  else if (w.end !== null) parts.push(`range=${HISTORY_RANGES[w.preset][0]}`);
  if (w.end !== null) parts.push(`end=${localIso(w.end)}`);
  return parts.length ? `?${parts.join("&")}` : "";
}

/** Shows another window of the opened device/value (a new address). */
function setWindow(w) {
  if (w.end !== null && w.end >= Date.now()) w.end = null;
  const i = HISTORY_RANGES.findIndex(([, len]) => len === w.len);
  w.preset = i >= 0 ? i : -1;
  if (w.preset >= 0 && state.ui.historyRange !== w.preset) { state.ui.historyRange = w.preset; saveUi(); }
  const { device, key } = state.hist.current;
  location.hash = historyLink(device, key, w);
  render(); // also when the address stays the same (another range ending now)
}

/** The history page for (device, key) over the window: asked for when not
 * had yet, and, when it ends now, again when the device reported since (at
 * most every few seconds). Returns {page, loading, error}. */
function historyData(device, key, w) {
  const id = historyKey(device, key, w);
  let entry = state.hist.cache.get(id);
  const stale = entry && entry.dirty && w.end === null && !entry.loading
    && Date.now() - entry.at > HISTORY_REFRESH_MS;
  if (!entry || stale) {
    entry ??= { page: null, error: null };
    entry.loading = true;
    entry.dirty = false;
    state.hist.cache.set(id, entry);
    const done = (result) => {
      entry.loading = false;
      entry.at = Date.now();
      entry.error = null;
      entry.page = result.Ok.History;
      state.hist.keys.set(device, entry.page.keys);
      render();
    };
    done.onError = (error) => {
      entry.loading = false;
      entry.at = Date.now();
      entry.error = error;
      render();
    };
    send({ History: { device_id: device, key, range_ms: w.len, end_ms: w.end } }, done);
  }
  return entry;
}

/** "2026-12-28 14:03:05". */
function fullTime(ts) {
  const t = new Date(ts);
  const pad = (n) => String(n).padStart(2, "0");
  return `${t.getFullYear()}-${pad(t.getMonth() + 1)}-${pad(t.getDate())} `
    + `${pad(t.getHours())}:${pad(t.getMinutes())}:${pad(t.getSeconds())}`;
}

/** A length of time as e.g. `45s`, `12m 5s`, `3h 5m`, `2d 4h` (ui/history.rs). */
function lasted(ms) {
  const s = Math.floor(Math.max(0, ms) / 1000);
  if (s < 60) return `${s}s`;
  if (s < 3600) return `${Math.floor(s / 60)}m ${s % 60}s`;
  if (s < 86400) return `${Math.floor(s / 3600)}h ${Math.floor((s % 3600) / 60)}m`;
  return `${Math.floor(s / 86400)}d ${Math.floor((s % 86400) / 3600)}h`;
}

/** A stored value typed by its model, with its unit; {text, bad}. */
function typedValue(value, spec) {
  if (!spec) return { text: valueText(value) };
  const r = interpret(spec, value);
  return "error" in r ? { text: `${valueText(value)} ⚠ ${r.error}`, bad: true } : { text: displayValue(spec, r.value) };
}

/** Keeps the lowest and highest point of each of `buckets` time slices. */
function thinPoints(ys, from, to, buckets) {
  const span = Math.max(to - from, 1);
  const bucket = (ts) => Math.floor(((ts - from) / span) * buckets);
  const out = [];
  for (let i = 0; i < ys.length;) {
    const b = bucket(ys[i][0]);
    let j = i, lo = i, hi = i;
    while (j < ys.length && bucket(ys[j][0]) === b) {
      if (ys[j][1] < ys[lo][1]) lo = j;
      if (ys[j][1] > ys[hi][1]) hi = j;
      j += 1;
    }
    out.push(ys[Math.min(lo, hi)]);
    if (lo !== hi) out.push(ys[Math.max(lo, hi)]);
    i = j;
  }
  return out;
}

/** The changes to draw, oldest first: [ts, y]; null when a value is text
 * (no graph) or there is nothing (ui/history.rs `chart_points`). */
function graphPoints(page, spec) {
  const yOf = (s) => {
    const v = spec ? interpret(spec, s.value) : { value: s.value };
    if ("error" in v) return undefined; // left out
    if (typeof v.value === "number") return v.value;
    if (typeof v.value === "boolean") return v.value ? 1 : 0;
    if (v.value === null) return undefined;
    return NaN; // text: no graph
  };
  const from = page.from_ts, to = Math.max(page.to_ts, page.from_ts + 1);
  let ys = [];
  for (const s of [page.start, ...[...page.rows].reverse()]) {
    if (!s) continue;
    const y = yOf(s);
    if (Number.isNaN(y)) return null;
    if (y !== undefined) ys.push([Math.max(s.ts, from), y]);
  }
  if (!ys.length) return null;
  if (ys.length > 1600) ys = thinPoints(ys, from, to, 800);
  return { ys, from, to };
}

/** A step graph (only changes are stored: a value holds until the next).
 * Hovering shows the time and value there. */
function historyGraph(page, spec, title) {
  const points = graphPoints(page, spec);
  if (!points) return null;
  const { ys, from, to } = points;
  const isBool = spec?.type === "bool" || ys.every(([, y]) => y === 0 || y === 1) && spec?.type !== "number";
  const W = 1000, H = 220, L = 70, R = 12, T = 12, B = 26;
  let lo = Math.min(...ys.map(([, y]) => y)), hi = Math.max(...ys.map(([, y]) => y));
  if (isBool) { lo = 0; hi = 1; }
  if (lo === hi) { lo -= 1; hi += 1; }
  const pad = isBool ? 0.1 : (hi - lo) * 0.05;
  const [y0, y1] = [lo - pad, hi + pad];
  const x = (ts) => L + ((ts - from) / (to - from)) * (W - L - R);
  const y = (v) => T + (1 - (v - y0) / (y1 - y0)) * (H - T - B);
  let d = "";
  ys.forEach(([ts, v], i) => {
    d += i === 0 ? `M${x(ts).toFixed(1)},${y(v).toFixed(1)}` : `H${x(ts).toFixed(1)}V${y(v).toFixed(1)}`;
  });
  d += `H${x(to).toFixed(1)}`;
  const NS = "http://www.w3.org/2000/svg";
  const el = (tag, attrs, text) => {
    const e = document.createElementNS(NS, tag);
    for (const [k, v] of Object.entries(attrs)) e.setAttribute(k, v);
    if (text !== undefined) e.textContent = text;
    return e;
  };
  const svg = el("svg", { viewBox: `0 0 ${W} ${H}`, class: "graph" });
  const shown = (v) => (isBool ? (spec ? boolLabel(spec, v === 1) : v === 1 ? "on" : "off")
    : spec ? displayValue(spec, Number(v.toPrecision(6))) : valueText(Number(v.toPrecision(6))));
  const yTicks = isBool ? [0, 1] : [lo, (lo + hi) / 2, hi];
  for (const v of yTicks) {
    svg.append(el("line", { x1: L, x2: W - R, y1: y(v), y2: y(v), class: "grid" }));
    svg.append(el("text", { x: L - 6, y: y(v) + 4, "text-anchor": "end", class: "tick" }, shown(v)));
  }
  const long = to - from > 2 * 24 * 3600e3;
  const pad2 = (n) => String(n).padStart(2, "0");
  const tickText = (ts) => {
    const t = new Date(ts);
    const hm = `${pad2(t.getHours())}:${pad2(t.getMinutes())}`;
    if (!long) return hm;
    // Up to a week: the time too, so the labels differ.
    return to - from <= 8 * 24 * 3600e3 ? `${MONTHS[t.getMonth()]} ${t.getDate()} ${hm}` : `${MONTHS[t.getMonth()]} ${t.getDate()}`;
  };
  for (let i = 0; i <= 4; i += 1) {
    const ts = from + ((to - from) * i) / 4;
    svg.append(el("text", { x: x(ts), y: H - 8, "text-anchor": i === 0 ? "start" : i === 4 ? "end" : "middle", class: "tick" }, tickText(ts)));
  }
  svg.append(el("path", { d, class: "line" }));
  const cursor = el("line", { x1: 0, x2: 0, y1: T, y2: H - B, class: "cursor", visibility: "hidden" });
  const label = el("text", { x: 0, y: T + 12, class: "hover", visibility: "hidden" });
  svg.append(cursor, label);
  // Dragging marks a part to zoom in to.
  const band = el("rect", { x: 0, y: T, width: 0, height: H - T - B, class: "band", visibility: "hidden" });
  svg.append(band);
  const area = el("rect", { x: L, y: T, width: W - L - R, height: H - T - B, class: "area" });
  const pxOf = (e) => {
    const box = svg.getBoundingClientRect();
    return Math.min(W - R, Math.max(L, ((e.clientX - box.left) / box.width) * W));
  };
  const tsOf = (px) => from + ((px - L) / (W - L - R)) * (to - from);
  let dragFrom = null;
  const place = (text, px) => {
    label.textContent = text;
    const right = px > W * 0.6;
    label.setAttribute("x", right ? px - 8 : px + 8);
    label.setAttribute("text-anchor", right ? "end" : "start");
    label.setAttribute("visibility", "visible");
  };
  area.addEventListener("pointerdown", (e) => {
    if (e.button !== 0) return;
    dragFrom = pxOf(e);
    try { area.setPointerCapture(e.pointerId); } catch { /* keeps working inside the graph */ }
  });
  area.addEventListener("pointermove", (e) => {
    const px = pxOf(e);
    cursor.setAttribute("x1", px); cursor.setAttribute("x2", px);
    cursor.setAttribute("visibility", "visible");
    if (dragFrom !== null && Math.abs(px - dragFrom) > 3) {
      const [a, b] = [Math.min(px, dragFrom), Math.max(px, dragFrom)];
      band.setAttribute("x", a); band.setAttribute("width", b - a);
      band.setAttribute("visibility", "visible");
      place(`${fullTime(tsOf(a))} – ${fullTime(tsOf(b))} (${lasted(tsOf(b) - tsOf(a))})`, px);
      return;
    }
    const ts = tsOf(px);
    let v = null;
    for (const [t, value] of ys) { if (t <= ts) v = value; else break; }
    place(`${fullTime(ts)}   ${v === null ? "no value" : shown(v)}`, px);
  });
  area.addEventListener("pointerup", (e) => {
    if (dragFrom === null) return;
    const px = pxOf(e);
    const [a, b] = [Math.min(px, dragFrom), Math.max(px, dragFrom)];
    dragFrom = null;
    band.setAttribute("visibility", "hidden");
    const len = Math.round(tsOf(b) - tsOf(a));
    if (b - a > 3 && len >= 10_000) setWindow({ len, end: Math.round(tsOf(b)) });
  });
  area.addEventListener("pointerleave", () => {
    if (dragFrom !== null) return;
    cursor.setAttribute("visibility", "hidden");
    label.setAttribute("visibility", "hidden");
  });
  svg.append(area);
  return h("section.panel.graph-panel", title ? h("h2", title) : null, svg);
}

const isMarked = (device, key) => state.ui.historyMarks.some((m) => m.device_id === device && m.key === key);

function toggleMark(device, key) {
  const marks = state.ui.historyMarks;
  const i = marks.findIndex((m) => m.device_id === device && m.key === key);
  if (i >= 0) marks.splice(i, 1);
  else if (marks.length >= MAX_HISTORY_MARKS) return toast(`At most ${MAX_HISTORY_MARKS} values can be marked`, true);
  else marks.push({ device_id: device, key });
  saveUi();
  render();
}

/** The address of a device's (value's) history; on the History page it
 * keeps the shown window (or uses `w`). */
function historyLink(device, key, w) {
  w ??= screen().name === "history" ? historyWindow() : null;
  return `#history/${encodeURIComponent(device)}${key ? `/${encodeURIComponent(key)}` : ""}${w ? windowQuery(w) : ""}`;
}

function renderHistoryList(device, key) {
  const devices = formDevices();
  const picker = h("select", {
    onchange: () => { picker.blur(); location.hash = historyLink(picker.value, null); },
  }, devices.map((id) => {
    const loc = deviceLocation(id);
    return h("option", { value: id, selected: id === device }, loc ? `${loc}/${deviceName(id)}` : deviceName(id));
  }));
  const keys = state.hist.keys.get(device) || [];
  const item = (k, label, extra) => h("li.entry", { class: (k ?? null) === (key ?? null) ? "selected" : null },
    k ? h("input", {
      type: "checkbox", checked: k === key || isMarked(device, k),
      title: k === key ? "Close its graph" : "Show its graph too, with the other ticked values",
      onclick: (e) => {
        e.stopPropagation();
        if (k !== key) return toggleMark(device, k);
        // The opened value: close it (and stop comparing it).
        const i = state.ui.historyMarks.findIndex((m) => m.device_id === device && m.key === k);
        if (i >= 0) { state.ui.historyMarks.splice(i, 1); saveUi(); }
        location.hash = historyLink(device, null);
      },
    }) : h("span.nobox"),
    h("a", { href: historyLink(device, k) }, label), extra);
  const list = h("ul.tree.keys",
    item(null, "All values", null),
    keys.map((s) => item(s.key, s.key, h("span.dim.stats", `${s.count} · ${age(s.last_ts)} ago`))));
  const marks = state.ui.historyMarks;
  const marked = marks.length ? [
    h("h3", `Compared (${marks.length})`, h("span.spacer"),
      h("button", { onclick: () => { state.ui.historyMarks = []; saveUi(); render(); } }, "Clear")),
    h("ul.tree.marks", marks.map((m) => h("li.entry",
      h("a", { href: historyLink(m.device_id, m.key) }, `${deviceName(m.device_id)} · ${m.key}`),
      h("button.link", { title: "Stop comparing it", onclick: () => toggleMark(m.device_id, m.key) }, "✕")))),
  ] : [];
  return h("section.panel.history-list",
    h("h2", "History"),
    h("div.picker", picker),
    keys.length ? null : h("div.empty", "Loading…"),
    list,
    ...marked);
}

function renderRangeBar(w) {
  const now = Date.now();
  const live = w.end === null;
  const presets = HISTORY_RANGES.map(([label, len], i) => h("button", {
    class: i === w.preset ? "active" : null,
    onclick: () => setWindow({ len, end: w.end }),
  }, label));
  const custom = w.preset < 0 ? h("button.active", { title: "Zoomed in: choose a range to leave it" }, lasted(w.len)) : null;
  const step = w.len === null ? null : Math.round(w.len / 2);
  const back = h("button", {
    title: step ? `Back ${lasted(step)}` : "", disabled: !step,
    onclick: () => setWindow({ len: w.len, end: (w.end ?? now) - step }),
  }, "◀");
  const forward = h("button", {
    title: step ? `Forward ${lasted(step)}` : "", disabled: !step || live,
    onclick: () => setWindow({ len: w.len, end: w.end + step }),
  }, "▶");
  const field = h("input", { type: "datetime-local", step: 1, value: localIso(w.end ?? now), title: "Where the range ends" });
  const go = () => {
    const end = new Date(field.value).getTime();
    if (!Number.isFinite(end)) return toast("Not a date and time", true);
    field.blur();
    setWindow({ len: w.len, end });
  };
  field.addEventListener("keydown", (e) => { if (e.key === "Enter") go(); });
  const to = w.end ?? now;
  const span = w.len === null ? `everything up to ${live ? "now" : fullTime(to)}`
    : `${fullTime(to - w.len)} – ${live ? "now" : fullTime(to)}`;
  return h("div.window",
    h("div.ranges", h("span.dim", "Range"), presets, custom),
    h("div.ranges", back, forward, h("span.dim", "Ends at"), field, h("button", { onclick: go }, "Show"),
      h("button", { class: live ? "active" : null, disabled: live, onclick: () => setWindow({ len: w.len, end: null }) }, "Now"),
      h("span.dim.span", span)));
}

/** The graphs of the ticked values, stacked over the same range; the
 * opened value (`open`) is drawn once, above them. */
function renderMarkedGraphs(open, w) {
  const others = state.ui.historyMarks.filter((m) => !(open && m.device_id === open.device_id && m.key === open.key));
  return others.map((m) => {
    const title = `${deviceName(m.device_id)} · ${m.key}`;
    const e = historyData(m.device_id, m.key, w);
    if (e.error) return h("section.panel", h("h2", title), h("div.empty.bad", `History error: ${e.error}`));
    if (!e.page) return h("section.panel", h("h2", title), h("div.empty", "Loading…"));
    const graph = e.page.key ? historyGraph(e.page, specOf(m.device_id, m.key), title) : null;
    if (graph) return graph;
    const last = e.page.key ? (e.page.rows[0] || e.page.start) : null;
    return h("section.panel", h("h2", title), h("div.empty", last
      ? `${valueText(last.value)}  (since ${fullTime(last.ts)}; text values have no graph)`
      : "No changes in this range. Try a longer one."));
  });
}

function moreButton(total) {
  if (total <= state.hist.shown) return null;
  return h("div.more", h("button", {
    onclick: () => { state.hist.shown += CHANGES_STEP; render(); },
  }, `Show ${Math.min(CHANGES_STEP, total - state.hist.shown)} more (${total - state.hist.shown} not shown)`));
}

function renderChanges(device, page, key, w) {
  const rows = page.rows;
  const shown = rows.slice(0, state.hist.shown);
  if (key) {
    const spec = specOf(device, key);
    const now = Date.now();
    const table = h("table.changes",
      h("thead", h("tr", h("th", "Time"), h("th", "Value"), h("th", "Lasted"))),
      h("tbody", shown.map((s, i) => {
        const v = typedValue(s.value, spec);
        const newer = rows[i - 1];
        return h("tr",
          h("td.dim", fullTime(s.ts)),
          h("td", { class: v.bad ? "bad" : "strong" }, v.text),
          h("td.dim", newer ? lasted(newer.ts - s.ts)
            : w.end === null ? `${lasted(now - s.ts)} (now)` : `${lasted(page.to_ts - s.ts)}+ (to the end)`));
      })));
    const note = page.truncated ? h("span.dim", " (only the newest changes in the range)") : null;
    return h("section.panel",
      h("h2", `Changes of ${key} (${rows.length})`, note),
      rows.length ? table : h("div.empty", "No changes in this range. Try a longer one."),
      moreButton(rows.length));
  }
  const table = h("table.changes",
    h("thead", h("tr", h("th", "Time"), h("th", "Name"), h("th", "Value"))),
    h("tbody", shown.map((s) => {
      const v = typedValue(s.value, specOf(device, s.key));
      return h("tr",
        h("td.dim", fullTime(s.ts)),
        h("td", h("a", { href: historyLink(device, s.key) }, s.key)),
        h("td", { class: v.bad ? "bad" : "strong" }, v.text));
    })));
  return h("section.panel",
    h("h2", `${w.end === null ? "Newest changes" : `Changes up to ${fullTime(w.end)}`} of all values (${rows.length} of ${page.total})`),
    rows.length ? table : h("div.empty", "Nothing stored for this device yet."),
    moreButton(rows.length));
}

function renderHistory(deviceArg, keyArg) {
  if (!state.history) {
    return [h("section.panel", h("div.empty",
      "History is off. Turn it on in the [history] section of smarthome.toml and restart the daemon."))];
  }
  const devices = formDevices();
  if (!devices.length) {
    return [h("section.panel", h("div.empty", "No devices yet. Add some in ",
      h("a", { href: "#config/available" }, "Available devices"), "."))];
  }
  let device = deviceArg && state.devices.some((d) => d.id === deviceArg) ? deviceArg : null;
  device ??= state.devices.some((d) => d.id === state.ui.historyDevice) ? state.ui.historyDevice : devices[0];
  const key = keyArg || null;
  const view = `${device}\u0000${key}`;
  if (state.hist.view !== view) { state.hist.view = view; state.hist.shown = CHANGES_STEP; }
  if (state.ui.historyDevice !== device) { state.ui.historyDevice = device; saveUi(); }
  state.hist.current = { device, key };
  const w = historyWindow();
  // Another window: what was had for the last one isn't needed.
  const windowId = JSON.stringify([w.len, w.end]);
  if (state.hist.windowId !== windowId) {
    state.hist.windowId = windowId;
    state.hist.cache.clear();
    state.hist.shown = CHANGES_STEP;
  }
  const e = historyData(device, key, w);
  const right = [renderRangeBar(w)];
  const marked = renderMarkedGraphs(key ? { device_id: device, key } : null, w);
  if (e.error) right.push(h("div.banner.error", `History error: ${e.error}`));
  else if (!e.page) right.push(h("section.panel", h("div.empty", "Loading…")));
  else {
    const page = e.page;
    if (page.error) right.push(h("div.banner.error", `Writing history failed: ${page.error}`));
    if (key && !page.key) {
      right.push(h("div.banner.error", `No changes of ${key} stored yet`));
    } else {
      if (key) {
        const graph = historyGraph(page, specOf(device, key), `${deviceName(device)} · ${key}`);
        if (graph) right.push(graph);
      }
      right.push(...marked);
      right.push(renderChanges(device, page, page.key, w));
      return [h("div.history", renderHistoryList(device, key), h("div.stack", right))];
    }
  }
  right.push(...marked);
  return [h("div.history", renderHistoryList(device, key), h("div.stack", right))];
}

// ---- Pages -------------------------------------------------------------------

// ---- Cards -------------------------------------------------------------------

function setCardVariable(v, value) {
  send({ SetVariable: { name: v.id, value, dashboard: true } });
}

/** A widget's control or value, from what the daemon worked out. */
function widgetBody(widget, shown) {
  const kind = widget.kind;
  if (kind.Image) {
    if (shown?.image) {
      return h("img.picture", {
        src: "/images/" + shown.image.split("/").map(encodeURIComponent).join("/"),
        alt: shown.text ?? "", title: shown.text ?? "",
      });
    }
    if (shown?.text !== undefined && shown?.text !== null) {
      return h("span.missing", { title: shown.error ?? "" }, h("s", shown.text), shown.error ? h("span.bad.small", shown.error) : null);
    }
  }
  if (shown?.error) return h("span.bad.small", shown.error);
  if (kind.Button) {
    return h("button.primary.press", {
      onclick: () => send({ PressButton: { button: kind.Button.button } }),
    }, widget.label);
  }
  if (kind.Display || kind.Image) {
    const text = shown?.text;
    return h("span.shown", { class: text === undefined || text === null ? "dim" : null }, text ?? "—");
  }
  const id = (kind.Toggle || kind.Selector || kind.Slider).variable;
  const v = state.automations.variables.find((x) => x.id === id);
  if (!v) return h("span.dim", "—");
  const current = variableValue(v);
  if (kind.Slider) {
    // Set when let go ("change"); while dragging only the value shown moves.
    const o = widget.options || {};
    const text = (n) => {
      const number = o.decimals !== undefined && o.decimals !== null ? n.toFixed(o.decimals) : valueText(n);
      return o.unit ? `${number} ${o.unit}` : number;
    };
    const shownValue = h("span.shown", shown?.text ?? text(current));
    const input = h("input.slider", {
      type: "range", min: v.min, max: v.max, step: v.step || 1, value: current,
      oninput: () => { shownValue.textContent = text(Number(input.value)); },
      onchange: () => { const n = Number(input.value); if (n !== current) setCardVariable(v, n); },
    });
    return h("div.slider", input, shownValue);
  }
  if (kind.Toggle) {
    return h("button.toggle", {
      class: current ? "turn-on" : null,
      title: "Switch it",
      onclick: () => setCardVariable(v, !current),
    }, shown?.text ?? (current ? "on" : "off"));
  }
  if (v.enumeration) {
    return h("div.segmented", v.enumeration.values.map((value) => h("button", {
      class: value === current ? "active" : null,
      onclick: () => { if (value !== current) setCardVariable(v, value); },
    }, value)));
  }
  const step = (up) => {
    const next = stepped(v, current, up);
    return h("button.step", {
      disabled: next === null,
      title: up ? `+${valueText(v.step)}` : `−${valueText(v.step)}`,
      onclick: () => setCardVariable(v, next),
    }, up ? "+" : "−");
  };
  return h("div.stepper", step(false), h("span.shown", shown?.text ?? valueText(current)), step(true));
}

function renderCard(card) {
  const states = state.cardStates.find((s) => s.id === card.id)?.widgets || [];
  const tile = (i) => {
    const w = card.widgets[i];
    const shown = states[i];
    const classes = [
      w.kind.Button ? "button" : null,
      `size-${w.options?.size || "normal"}`,
      shown?.alarm === "Alert" ? "alert" : shown?.alarm === "Warn" ? "warning" : null,
    ].filter(Boolean).join(" ");
    return h("div.widget", { class: classes },
      w.kind.Button ? null : h("span.label", w.label),
      widgetBody(w, shown));
  };
  const parts = [h("h2", card.title, h("span.spacer"), h("span.dim.small", `${card.file} · ${card.id}`))];
  if (card.description) parts.push(h("p.description.dim", card.description));
  for (const section of card.sections || []) {
    if (section.title) parts.push(h("h3.section", section.title));
    for (const row of section.rows) {
      parts.push(h(row.fixed ? "div.widgets.fixed" : "div.widgets", row.widgets.map(tile)));
    }
  }
  if (card.location) {
    const place = state.locations.find((l) => l.id.toLowerCase() === card.location.toLowerCase());
    if (!place) {
      // A location's name written instead of its ID: say the ID.
      const named = state.locations.find((l) => l.name.toLowerCase() === card.location.trim().toLowerCase());
      parts.push(h("p.description.bad", named
        ? `There is no location "${card.location}"; its ID is "${named.id}"`
        : `There is no location "${card.location}"`));
    } else {
      const devices = state.devices.filter((d) => d.location === place.id)
        .sort((a, b) => displayName(a).toLowerCase().localeCompare(displayName(b).toLowerCase()));
      parts.push(h("h3", `Devices in ${place.name}`));
      parts.push(devices.length
        ? h("table.card-devices", h("tbody", devices.map((d) => {
          const node = state.nodes.get(d.id);
          const kind = node?.recognition?.kind;
          return h("tr.row", {
            class: !node || node.online === false ? "offline" : null,
            onclick: () => { location.hash = `#config/devices/${encodeURIComponent(d.id)}`; },
          },
          h("td", statusDot(node), " ", displayName(d)),
          h("td.kind", kind && kind !== "unknown" ? kind : "?"),
          h("td.dim", node ? `${age(node.last_seen)} ago` : "not seen since start"));
        })))
        : h("p.description.dim", "No devices"));
    }
  }
  return h("section.panel.card", parts);
}

function renderDashboard() {
  const cards = state.automations.cards || [];
  if (!cards.length) {
    return [h("div.empty", "No cards yet. Add one to an automation file with card(\"Name\", #{ widgets: [ ... ] }).")];
  }
  const layout = state.automations.dashboard?.length
    ? state.automations.dashboard
    : [{ Flow: cards.map((_, i) => i) }];
  // dashboard(...): rows side by side, columns one above the other, and
  // loose cards as many on a line as fit.
  const place = (item) => {
    if (item.Card !== undefined) return cards[item.Card] ? renderCard(cards[item.Card]) : null;
    if (item.Row) return h("div.dash-row", item.Row.map(place));
    if (item.Column) return h("div.dash-column", item.Column.map(place));
    if (item.Flow) return h("div.cards", item.Flow.map((i) => cards[i]).filter(Boolean).map(renderCard));
    return null;
  };
  return [h("div.dashboard", layout.map(place))];
}

function screen() {
  // "#history/<device>/<key>?range=2d&end=2026-12-20T18:00"
  const [path, query = ""] = location.hash.replace(/^#/, "").split("?");
  const params = new URLSearchParams(query);
  const [name, arg, more] = path.split("/");
  const decode = (x) => (x ? decodeURIComponent(x) : null);
  return { name: name || "home", arg: decode(arg), more: decode(more), params };
}

let renderQueued = false;
function render() {
  if (renderQueued) return;
  renderQueued = true;
  requestAnimationFrame(() => {
    renderQueued = false;
    draw();
  });
}

/** Whether the user is typing in a field or has a list open. */
function editing() {
  const active = document.activeElement;
  if (!active || !active.closest("#main")) return false;
  if (active.dataset.live !== undefined) return false;
  return active.tagName === "SELECT"
    || (active.tagName === "INPUT" && ["text", "number", "password", "datetime-local"].includes(active.type));
}

function draw() {
  renderStatus();
  const { name, arg, more } = screen();
  for (const a of document.querySelectorAll("header nav a")) {
    a.classList.toggle("active", a.dataset.screen === name);
  }
  // Monitors only when they are on (as the TUI's menu).
  document.querySelector('header nav a[data-screen="monitors"]')?.toggleAttribute("hidden", !state.monitorsEnabled);
  document.querySelector('header nav a[data-screen="dashboard"]')?.toggleAttribute("hidden", !(state.automations?.cards || []).length);
  document.querySelector('header nav a[data-screen="history"]')?.toggleAttribute("hidden", state.synced && !state.history);
  // Don't redraw under the user's typing or an open list, nor between
  // pressing and releasing a button (the click would be lost).
  if (editing() || pointerDown) return;
  const main = document.getElementById("main");
  if (!state.synced) {
    main.replaceChildren(h("div.empty", state.daemon === "disconnected"
      ? "Waiting for the daemon…" : "Loading…"));
    return;
  }
  const scroll = window.scrollY;
  // A live field (the filter) keeps its focus and caret over the redraw.
  const active = document.activeElement;
  const keep = active?.dataset?.live !== undefined && active.id
    ? { id: active.id, start: active.selectionStart, end: active.selectionEnd } : null;
  const page = name === "config" ? () => renderConfig(arg, more)
    : name === "automations" ? renderAutomations
    : name === "monitors" ? renderMonitors
    : name === "dashboard" ? renderDashboard
    : name === "history" ? () => renderHistory(arg, more)
    : renderHome;
  main.replaceChildren(...page());
  window.scrollTo(0, scroll);
  if (keep) {
    const field = document.getElementById(keep.id);
    if (field) { field.focus(); field.setSelectionRange(keep.start, keep.end); }
  }
  // A text field just opened.
  const opened = main.querySelector("[data-autofocus]");
  if (opened && state.form && !state.form.focused) {
    state.form.focused = true;
    opened.focus();
    opened.select();
  }
}

let pointerDown = false;
// Not on a list: its own popup gets the release, so it would stay "down"
// (an open list holds the redraw by itself, see editing()).
document.addEventListener("pointerdown", (e) => { pointerDown = !e.target.closest?.("select"); });
document.addEventListener("change", () => { pointerDown = false; setTimeout(render, 0); });
for (const end of ["pointerup", "pointercancel"]) {
  // After the click it makes has run.
  document.addEventListener(end, () => { pointerDown = false; setTimeout(render, 0); });
}
window.addEventListener("hashchange", render);
document.addEventListener("click", () => {
  if (state.filterOpen) { state.filterOpen = false; render(); }
});
document.addEventListener("keydown", (e) => {
  if (e.key === "Escape" && state.filterOpen) { state.filterOpen = false; render(); }
});
// Ages ("3m ago") and countdowns move on: each second on Automations.
let ticks = 0;
setInterval(() => {
  ticks += 1;
  if (screen().name === "automations" || ticks % 5 === 0) render();
}, 1000);

connect();
render();
