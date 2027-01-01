//! Rendering. Each screen has its own module; shared widgets live here.

mod automations;
mod available;
mod dashboard;
mod devices;
pub(crate) mod history;
mod locations;
mod menu;
mod monitors;

use ratatui::Frame;
use ratatui::layout::{Constraint, Flex, Layout, Margin, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Cell, Clear, Paragraph, Row, Table};

use crate::app::{
    App, ConnStatus, DaemonStatus, Naming, NamingField, NamingTarget, Screen, Target,
};
use crate::catalog::{DeviceKind, RecognizedBy};
use crate::node::{Node, Protocol};
use crate::store::SavedDevice;

pub fn draw(f: &mut Frame, app: &App) {
    app.hits.borrow_mut().clear();
    let [main, status] =
        Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(f.area());
    match app.screen {
        Screen::MainMenu => menu::draw(f, main, app),
        Screen::Configuration => menu::draw_config(f, main, app),
        Screen::Available => available::draw(f, main, app),
        Screen::MyDevices => devices::draw(f, main, app),
        Screen::Locations => locations::draw(f, main, app),
        Screen::Monitors => monitors::draw(f, main, app),
        Screen::History => history::draw(f, main, app),
        Screen::Automations => automations::draw(f, main, app),
        Screen::Dashboard => dashboard::draw(f, main, app),
    }
    draw_status(f, status, app);
    automations::draw_choices(f, app);
    automations::draw_confirm_timer(f, app);
    devices::draw_control(f, app);
    if let Some(index) = app.history_devices {
        history::draw_devices(f, app, index);
    }
    if let Some(picker) = &app.picker {
        locations::draw_picker(f, app, picker);
    }
    if let Some(form) = &app.monitor_form {
        monitors::draw_form(f, app, form);
    }
    if let Some(index) = app.notification_filter {
        menu::draw_filter(f, app, index);
    }
    if let Some(naming) = &app.naming {
        draw_naming(f, app, naming);
    }
}

/// The "name this device" dialog, drawn on top of the current screen.
fn draw_naming(f: &mut Frame, app: &App, naming: &Naming) {
    let height = 6 + 2 * naming.fields().len() as u16;
    let [area] = Layout::vertical([Constraint::Length(height)])
        .flex(Flex::Center)
        .areas(f.area());
    let [area] = Layout::horizontal([Constraint::Length(60)])
        .flex(Flex::Center)
        .areas(area);
    let title = match naming.target {
        NamingTarget::Add(_) => " Add to My devices ",
        NamingTarget::Rename(_) => " Rename device ",
        NamingTarget::AddLocation { .. } => " New location ",
        NamingTarget::RenameLocation(_) => " Rename location ",
        NamingTarget::SetLocationId(_) => " Change location ID ",
    };
    let first = match &naming.target {
        NamingTarget::Add(id) | NamingTarget::Rename(id) => {
            let product = app
                .nodes
                .get(id)
                .and_then(|n| n.recognition.product.clone())
                .map(|p| format!(" · {p}"))
                .unwrap_or_default();
            Line::from(vec![
                Span::raw("Device    ").dim(),
                Span::raw(format!("{id}{product}")),
            ])
        }
        NamingTarget::AddLocation { assign: Some(id) } => {
            let name = app
                .selected
                .iter()
                .find(|d| &d.id == id)
                .map_or(id.as_str(), |d| d.display_name());
            Line::from(vec![
                Span::raw("For       ").dim(),
                Span::raw(name.to_string()),
            ])
        }
        NamingTarget::AddLocation { assign: None } => {
            Line::raw("A room or area, e.g. Kitchen or Garage").dim()
        }
        NamingTarget::RenameLocation(id) => Line::from(vec![
            Span::raw("Now       ").dim(),
            Span::raw(app.location_name(Some(id)).unwrap_or_default().to_string()),
            Span::raw(format!(" · {id}")).dim(),
        ]),
        NamingTarget::SetLocationId(id) => Line::from(vec![
            Span::raw("Location  ").dim(),
            Span::raw(app.location_name(Some(id)).unwrap_or_default().to_string()),
            Span::raw(" · scripts' cards use the ID").dim(),
        ]),
    };
    let hint = if naming.fields().len() > 1 {
        "Tab next field · Enter save · Esc cancel · Ctrl+U clear"
    } else if naming.device_id().is_some() {
        "Enter save · Esc cancel · Ctrl+U clear · empty = no name"
    } else {
        "Enter save · Esc cancel · Ctrl+U clear"
    };
    let error = match &naming.error {
        Some(e) => Line::styled(e.clone(), Color::Red),
        None if naming.saving => Line::raw("Saving…").dim(),
        None => Line::raw(""),
    };
    // A field: label (highlighted when edited), value, and the cursor.
    let field = |label: &str, value: &str, editing: bool, note: Span<'static>| {
        let label = if editing {
            Span::styled(format!("{label:<10}"), Style::new().fg(Color::Cyan))
        } else {
            Span::raw(format!("{label:<10}")).dim()
        };
        let cursor = if editing { "_" } else { "" };
        Line::from(vec![
            label,
            Span::styled(value.to_string(), Style::new().bold()),
            Span::styled(cursor, Style::new().add_modifier(Modifier::SLOW_BLINK)),
            note,
        ])
    };
    let label = match naming.target {
        NamingTarget::SetLocationId(_) => "ID",
        _ => "Name",
    };
    let mut lines = vec![
        first,
        Line::raw(""),
        field(
            label,
            &naming.input,
            naming.field == NamingField::Name,
            Span::raw(""),
        ),
    ];
    if let Some(location) = &naming.location {
        let editing = naming.field == NamingField::Location;
        let name = location.trim();
        let note = if name.is_empty() {
            Span::raw(" none").dim()
        } else if app
            .locations
            .iter()
            .any(|l| l.name.eq_ignore_ascii_case(name))
        {
            Span::raw("")
        } else {
            Span::styled(" (new location)", Color::Yellow)
        };
        lines.push(field("Location", location, editing, note));
        let help = if !editing {
            ""
        } else if app.locations.is_empty() {
            "          type a name to create a location"
        } else {
            "          ↑↓ pick a location, or type a new one"
        };
        lines.push(Line::raw(help).dim());
    }
    if let Some(id) = &naming.id {
        let editing = naming.field == NamingField::Id;
        let note = if naming.id_edited || id.is_empty() {
            Span::raw("")
        } else {
            Span::raw(" (from the name)").dim()
        };
        lines.push(field("ID", id, editing, note));
        lines.push(Line::raw("          what scripts call it: letters, digits, _ and -").dim());
    }
    lines.extend([error, Line::raw(hint).dim()]);
    f.render_widget(Clear, area);
    // (A long error wraps onto the spare line above the hint.)
    let text = Paragraph::new(lines).wrap(ratatui::widgets::Wrap { trim: false });
    f.render_widget(text.block(block(title.into(), true)), area);
}

fn draw_status(f: &mut Frame, area: Rect, app: &App) {
    let daemon = match &app.daemon {
        DaemonStatus::Connected if app.synced => None,
        DaemonStatus::Connecting | DaemonStatus::Connected => Some(Span::styled(
            format!(" ◌ Connecting to the daemon at {} ", app.daemon_label),
            Color::Yellow,
        )),
        DaemonStatus::Disconnected(e) => Some(Span::styled(format!(" ○ {e} "), Color::Red)),
    };
    if let Some(daemon) = daemon {
        let mut spans = vec![daemon];
        if let Some(notice) = &app.notice {
            spans.push(Span::styled(format!("│ {notice}"), Color::Cyan));
        }
        f.render_widget(Paragraph::new(Line::from(spans)), area);
        return;
    }
    // One entry per data source; the name is left out when there's only one.
    let mut spans: Vec<Span> = app
        .sources
        .iter()
        .map(|s| {
            let what = if app.sources.len() == 1 {
                s.address.clone()
            } else {
                format!("{} {}", s.name, s.address)
            };
            match &s.status {
                ConnStatus::Connecting => {
                    Span::styled(format!(" ◌ Connecting to {what} "), Color::Yellow)
                }
                ConnStatus::Connected => {
                    Span::styled(format!(" ● Connected to {what} "), Color::Green)
                }
                ConnStatus::Disconnected(e) => Span::styled(format!(" ○ {what}: {e} "), Color::Red),
            }
        })
        .collect();
    spans.extend([Span::raw(format!(
        "│ {} nodes │ {} messages ",
        app.nodes.len(),
        app.message_count
    ))
    .dim()]);
    if let Some(notice) = &app.notice {
        spans.push(Span::styled(format!("│ {notice}"), Color::Cyan));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

pub(crate) fn help(f: &mut Frame, area: Rect, text: &str) {
    f.render_widget(Paragraph::new(text).dim(), area);
}

/// Status dot for a node: online, offline, unknown or never seen.
pub(crate) fn status_icon(node: Option<&Node>) -> Span<'static> {
    match node.map(|n| n.online) {
        Some(Some(true)) => Span::styled("●", Color::Green),
        Some(Some(false)) => Span::styled("○", Color::Red),
        Some(None) => Span::styled("•", Color::Gray),
        None => Span::styled("·", Color::DarkGray),
    }
}

/// The area inside a bordered block.
pub(crate) fn inner(area: Rect) -> Rect {
    area.inner(Margin::new(1, 1))
}

/// Registers one clickable row per visible list/table entry: entry `i` is
/// drawn at `area.y + top + (i - offset)`.
pub(crate) fn register_rows(
    app: &App,
    area: Rect,
    top: u16,
    offset: usize,
    count: usize,
    target: impl Fn(usize) -> Target,
) {
    for i in offset..count {
        let y = area.y + top + (i - offset) as u16;
        if y >= area.bottom() {
            break;
        }
        app.hit(Rect::new(area.x, y, area.width, 1), target(i));
    }
}

/// One list row: status dot, device kind, name, and product (or protocol).
pub(crate) fn device_line(node: Option<&Node>, name: &str, protocol: Protocol) -> Line<'static> {
    let recognition = node.map(|n| &n.recognition);
    let kind = recognition.map_or("?", |r| r.kind.tag());
    let extra = recognition
        .and_then(|r| r.product.clone())
        .unwrap_or_else(|| protocol.label().to_string());
    Line::from(vec![
        status_icon(node),
        Span::styled(format!(" {kind:<8} "), Color::Yellow),
        Span::raw(format!("{name}  ")),
        Span::raw(extra).dim(),
    ])
}

pub(crate) fn block(title: String, focused: bool) -> Block<'static> {
    let style = if focused {
        Style::new().fg(Color::Cyan)
    } else {
        Style::new().fg(Color::DarkGray)
    };
    Block::bordered().title(title).border_style(style)
}

pub(crate) fn highlight(focused: bool) -> Style {
    if focused {
        Style::new().add_modifier(Modifier::REVERSED)
    } else {
        Style::new().add_modifier(Modifier::BOLD)
    }
}

/// Time since `ts` (unix ms), e.g. `5s`, `3m`, `2h`, `4d`.
pub(crate) fn age(ts: i64) -> String {
    let s = (crate::history::now_ms() - ts).max(0) / 1000;
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m", s / 60),
        3600..86400 => format!("{}h", s / 3600),
        _ => format!("{}d", s / 86400),
    }
}

/// The details pane: node info and its key/value properties.
pub(crate) fn details(
    f: &mut Frame,
    area: Rect,
    app: &App,
    node: Option<&Node>,
    saved: Option<&SavedDevice>,
) {
    let Some(node) = node else {
        let text = match saved {
            Some(d) => format!(
                "{} ({}) has not been seen since start.",
                d.name,
                d.protocol.label()
            ),
            None => "Nothing selected.".into(),
        };
        f.render_widget(
            Paragraph::new(text)
                .dim()
                .block(block(" Details ".into(), false)),
            area,
        );
        return;
    };

    let title = match saved.and_then(|d| d.friendly_name.as_deref()) {
        Some(friendly) => format!(" {friendly} ({}) ", node.name),
        None => format!(" {} ", node.name),
    };
    let outer = block(title, false);
    let inner = outer.inner(area);
    f.render_widget(outer, area);

    let (status, status_style) = match node.online {
        Some(true) => ("online", Style::new().fg(Color::Green)),
        Some(false) => ("offline", Style::new().fg(Color::Red)),
        None => ("unknown", Style::new().dim()),
    };
    let r = &node.recognition;
    let kind = match (r.kind, r.by) {
        (DeviceKind::Unknown, _) => "Unknown (not in catalog)".to_string(),
        (kind, Some(by)) if by != RecognizedBy::Catalog => {
            format!("{kind} (guessed from {})", by.label())
        }
        (kind, _) => kind.to_string(),
    };
    let mut info: Vec<(String, Span<'static>)> = vec![
        ("Type".into(), Span::styled(kind, Color::Yellow)),
        (
            "Status".into(),
            Span::styled(
                format!("{status}, last seen {} ago", age(node.last_seen)),
                status_style,
            ),
        ),
    ];
    if let Some(product) = &r.product {
        info.push(("Product".into(), Span::raw(product.clone())));
    }
    if let Some(saved) = saved {
        let location = match app.location_name(saved.location.as_deref()) {
            Some(l) => Span::raw(l.to_string()),
            None => Span::raw("none (press l to set)").dim(),
        };
        info.insert(0, ("Location".into(), location));
    }
    // Vendor/model first, then the rest of the info in alphabetical order.
    let mut keys: Vec<&String> = node.info.keys().collect();
    const FIRST: [&str; 3] = ["vendor", "model", "description"];
    keys.sort_by_key(|k| {
        (
            FIRST.iter().position(|f| f == k).unwrap_or(FIRST.len()),
            k.as_str(),
        )
    });
    for k in keys {
        info.push((info_label(k), Span::raw(node.info[k].clone())));
    }
    if !node.source.is_empty() {
        info.push(("Source".into(), Span::raw(node.source.clone())));
    }
    info.push(("Protocol".into(), Span::raw(node.protocol.name())));
    info.push(("ID".into(), Span::raw(node.id.clone())));
    let mut topics = node.topics.iter();
    if let Some(first) = topics.next() {
        let more = topics.len();
        let text = if more > 0 {
            format!("{first} (+{more} more)")
        } else {
            first.clone()
        };
        info.push(("Topics".into(), Span::raw(text)));
    }

    let [head, values_area] = Layout::vertical([
        Constraint::Length(info.len() as u16 + 1),
        Constraint::Min(0),
    ])
    .areas(inner);
    // Fixed width so the layout doesn't shift between devices.
    let label_width = 14;
    let info_rows = info.into_iter().map(|(label, value)| {
        Row::new(vec![
            Cell::from(label).style(Style::new().dim()),
            Cell::from(Line::from(value)),
        ])
    });
    f.render_widget(
        Table::new(
            info_rows,
            [Constraint::Length(label_width), Constraint::Fill(1)],
        )
        .column_spacing(1),
        head,
    );

    // Values section, separated from the device info by a titled rule.
    // On My devices, Tab gives it the keys to scroll it.
    let focused = app.values_focused && app.screen == Screen::MyDevices && saved.is_some();
    // Only My devices are recorded, so only they get the ⊘ marks.
    let recording = saved.is_some();
    let unrecorded = recording && node.properties.keys().any(|k| !node.recognition.records(k));
    let (keys, rows): (Vec<_>, Vec<_>) = value_rows(node, recording).into_iter().unzip();
    let table_area = Block::new().borders(Borders::TOP).inner(values_area);
    let visible = (table_area.height as usize).saturating_sub(1).max(1);
    let selected = app.values_index.min(rows.len().saturating_sub(1));
    let mut offset = app
        .values_offset
        .get()
        .min(rows.len().saturating_sub(visible));
    if focused {
        if selected < offset {
            offset = selected;
        } else if selected >= offset + visible {
            offset = selected + 1 - visible;
        }
    }
    app.values_offset.set(offset);
    let title = if rows.len() > visible {
        format!(
            " Values ({}–{} of {}) ",
            offset + 1,
            (offset + visible).min(rows.len()),
            rows.len()
        )
    } else {
        " Values ".to_string()
    };
    let hint = match (saved.is_some(), focused) {
        (false, _) => "",
        (true, true) => " ↑↓ move · Enter/h graph · Tab back ",
        (true, false) if app.screen == Screen::MyDevices => {
            " Tab to scroll · click a value for its graph "
        }
        (true, false) => " click a value for its graph ",
    };
    let legend = if unrecorded {
        " ⊘ not in history "
    } else {
        ""
    };
    let section = Block::new()
        .borders(Borders::TOP)
        .border_style(if focused {
            Style::new().fg(Color::Cyan)
        } else {
            Style::new().fg(Color::DarkGray)
        })
        .title(Span::styled(title, Style::new().bold()))
        .title(Span::styled(legend, Style::new().fg(Color::Yellow).dim()))
        .title(Span::styled(hint, Style::new().dim()));
    f.render_widget(section, values_area);

    let specs = node.recognition.values();
    let key_width = specs
        .iter()
        .map(|s| s.key.len())
        .chain(node.properties.keys().map(String::len))
        // Room for the "not in model" heading.
        .chain((!specs.is_empty()).then_some(12))
        .max()
        .unwrap_or(3)
        .clamp(3, 30) as u16;
    let type_width = specs
        .iter()
        .map(|s| s.to_string().len())
        // Room for the "not in model" heading's "M adds them".
        .chain((!specs.is_empty()).then_some(11))
        .max()
        .unwrap_or(0)
        .clamp(4, 24) as u16;
    // Each value row can be clicked to open its graph. Rows start below the header.
    for (i, key) in keys.iter().skip(offset).enumerate() {
        let y = table_area.y + 1 + i as u16;
        if y >= table_area.bottom() {
            break;
        }
        if let Some(key) = key {
            let target = Target::DetailValue {
                device_id: node.id.clone(),
                key: key.clone(),
            };
            app.hit(Rect::new(table_area.x, y, table_area.width, 1), target);
        }
    }
    let rows = rows.into_iter().enumerate().skip(offset).map(|(i, row)| {
        if focused && i == selected {
            row.style(highlight(true))
        } else {
            row
        }
    });
    let table = Table::new(
        rows,
        [
            Constraint::Length(key_width),
            Constraint::Length(1),
            Constraint::Fill(1),
            Constraint::Length(type_width),
            Constraint::Length(4),
        ],
    )
    .column_spacing(1)
    .header(
        Row::new(vec!["Key", "", "Value", "Type", "Age"]).style(Style::new().dim().underlined()),
    );
    f.render_widget(table, table_area);
}

/// Readable labels for device info fields.
fn info_label(key: &str) -> String {
    match key {
        "vendor" => "Vendor".into(),
        "model" => "Model".into(),
        "description" => "Description".into(),
        "ieee_address" => "IEEE address".into(),
        "type" => "Zigbee role".into(),
        "device_name" => "Device name".into(),
        "ip" => "IP address".into(),
        "hostname" => "Hostname".into(),
        "mac" => "MAC".into(),
        "version" => "Firmware".into(),
        other => {
            let mut label = other.replace('_', " ");
            if let Some(first) = label.get_mut(0..1) {
                first.make_ascii_uppercase();
            }
            label
        }
    }
}

/// Rows for the values table: modeled values first (typed and checked),
/// then any other properties the device reports.
/// Each row comes with the property key it shows (`None` for the separator).
/// `recording`: the device's history is recorded (it's in My devices), so
/// values that aren't are marked ⊘.
fn value_rows(node: &Node, recording: bool) -> Vec<(Option<String>, Row<'static>)> {
    let specs = node.recognition.values();
    let mut rows = Vec::new();
    for spec in specs {
        let (value, style, age_text) = if !spec.access.readable() {
            (
                "(command only)".to_string(),
                Style::new().dim(),
                String::new(),
            )
        } else {
            match node.properties.get(&spec.key) {
                None => ("—".to_string(), Style::new().dim(), String::new()),
                Some(p) => {
                    let age_text = age(p.updated_at);
                    match spec.interpret(&p.value) {
                        Ok(v) => (spec.display(&v), Style::new().bold(), age_text),
                        Err(e) => (
                            format!("{} ⚠ {e}", p.value),
                            Style::new().fg(Color::Red),
                            age_text,
                        ),
                    }
                }
            }
        };
        let mark = if recording && !node.recognition.records(&spec.key) {
            "⊘"
        } else {
            ""
        };
        rows.push((
            Some(spec.key.clone()),
            Row::new(vec![
                Cell::from(spec.key.clone()),
                Cell::from(mark).style(Style::new().fg(Color::Yellow).dim()),
                Cell::from(value).style(style),
                Cell::from(spec.to_string()).style(Style::new().fg(Color::Cyan).dim()),
                Cell::from(age_text).style(Style::new().dim()),
            ]),
        ));
    }
    let others: Vec<_> = node
        .properties
        .iter()
        .filter(|(k, _)| !specs.iter().any(|s| &s.key == *k))
        .collect();
    // The values the device sends that its model doesn't list: under a
    // heading naming the model (M on My devices adds them to it).
    if !specs.is_empty() && !others.is_empty() {
        let model = node
            .recognition
            .model
            .as_ref()
            .map(|m| format!("{} {}", m.vendor.as_deref().unwrap_or(""), m.model))
            .unwrap_or_default();
        let count = match others.len() {
            1 => "1 value".to_string(),
            n => format!("{n} values"),
        };
        let style = Style::new().fg(Color::Yellow).italic();
        rows.push((
            None,
            Row::new(vec![
                Cell::from("not in model").style(style),
                Cell::from(""),
                Cell::from(format!("{count} · {}", model.trim())).style(style),
                Cell::from("M adds them").style(style),
            ]),
        ));
    }
    for (k, p) in others {
        // A guess at its type from what was sent, to go on.
        let guess = if specs.is_empty() {
            String::new()
        } else {
            crate::catalog::guess_spec(k, &p.value)
                .map(|g| format!("{}?", g.ty_name()))
                .unwrap_or_default()
        };
        let mark = if recording && !node.recognition.records(k) {
            "⊘"
        } else {
            ""
        };
        let row = Row::new(vec![
            Cell::from(k.clone()),
            Cell::from(mark).style(Style::new().fg(Color::Yellow).dim()),
            Cell::from(p.value.to_string()),
            Cell::from(guess).style(Style::new().fg(Color::Yellow).dim()),
            Cell::from(age(p.updated_at)).style(Style::new().dim()),
        ]);
        rows.push((Some(k.clone()), row));
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::Pane;
    use crate::client::ClientEvent;
    use crate::testkit::{Harness, render};

    #[test]
    fn all_screens_render() {
        let mut t = Harness::new();
        t.message("tele/plug1/LWT", b"Online");
        t.message("tele/plug1/SENSOR", br#"{"ENERGY":{"Power":12}}"#);
        let mut app = std::mem::replace(&mut t.app, App::new(String::new()));

        let menu = render(&app, 100, 30);
        assert!(menu.contains("> 1. Configuration"), "{menu}");
        app.screen = Screen::Configuration;
        let config = render(&app, 100, 30);
        assert!(config.contains("> 1. Available devices"), "{config}");
        assert!(config.contains("3. Locations"), "{config}");

        app.screen = Screen::Available;
        let available = render(&app, 100, 30);
        assert!(available.contains("Available (1)"), "{available}");
        assert!(available.contains("ENERGY.Power"), "{available}");

        // A modeled device: typed values, missing values and bad values.
        t.app = app;
        t.message(
            "zigbee2mqtt/bridge/devices",
            br#"[{"type":"EndDevice","friendly_name":"pir","definition":{"vendor":"Aqara","model":"RTCGQ11LM"}}]"#,
        );
        t.message(
            "zigbee2mqtt/pir",
            br#"{"occupancy":true,"battery":250,"extra":1}"#,
        );
        let mut app = std::mem::replace(&mut t.app, App::new(String::new()));
        app.filter = "pir".into();
        let modeled = render(&app, 140, 30);
        assert!(modeled.contains("number % 0..100"), "{modeled}");
        assert!(modeled.contains("250 ⚠ outside 0..100"), "{modeled}");
        // What isn't in the model: the model's name, and a guessed type.
        assert!(
            modeled.contains("1 value · Aqara RTCGQ11LM") && modeled.contains("M adds them"),
            "{modeled}"
        );
        assert!(modeled.contains("number?"), "{modeled}");
        app.filter.clear();

        app.selected.push(crate::store::SavedDevice {
            id: "plain:gone".into(),
            name: "gone".into(),
            protocol: crate::node::Protocol::Plain,
            source: String::new(),
            friendly_name: Some("Old lamp".into()),
            location: None,
            vendor: None,
            model: None,
        });
        app.focus = Pane::Mine;
        assert!(render(&app, 100, 30).contains("not been seen"));
        app.screen = Screen::MyDevices;
        assert!(render(&app, 100, 30).contains("Old lamp"));
        let mut naming = Naming::new(NamingTarget::Rename("plain:gone".into()), "New lamp".into());
        naming.error = Some("taken".into());
        app.naming = Some(naming);
        let dialog = render(&app, 100, 30);
        assert!(
            dialog.contains("Rename device") && dialog.contains("New lamp"),
            "{dialog}"
        );
        app.naming = None;

        app.screen = Screen::History;
        // History, all values.
        use crate::history::{KeyStats, Sample};
        use crate::node::Value;
        let sample = |key: &str, ts: i64, value: Value| Sample {
            device_id: "plain:gone".into(),
            key: key.into(),
            ts,
            value,
        };
        let mut view = crate::app::HistoryView::new("plain:gone".into(), crate::app::DEFAULT_RANGE);
        view.keys = vec![KeyStats {
            key: "relay/0".into(),
            count: 1,
            last_ts: 1_765_000_000_000,
        }];
        view.rows = vec![sample(
            "relay/0",
            1_765_000_000_000,
            Value::Text("on".into()),
        )];
        view.total = 1;
        app.history_view = Some(view);
        app.screen = Screen::History;
        let history = render(&app, 100, 30);
        assert!(
            history.contains("History: Old lamp (1 changes)"),
            "{history}"
        );
        assert!(
            history.contains("All values") && history.contains("2025-12-"),
            "{history}"
        );

        // One modeled on/off value: a chart plus changes with durations.
        let now = crate::history::now_ms();
        let mut view = crate::app::HistoryView::new("z2m:pir".into(), 0);
        view.keys = vec![KeyStats {
            key: "occupancy".into(),
            count: 2,
            last_ts: now - 60_000,
        }];
        view.key_index = 1;
        view.rows = vec![
            Sample {
                device_id: "z2m:pir".into(),
                ..sample("occupancy", now - 60_000, Value::Bool(false))
            },
            Sample {
                device_id: "z2m:pir".into(),
                ..sample("occupancy", now - 120_000, Value::Bool(true))
            },
        ];
        view.total = 2;
        view.from_ts = now - 3_600_000; // range 0 = 1h
        view.to_ts = now;
        app.history_view = Some(view);
        let chart = render(&app, 120, 40);
        assert!(chart.contains("occupancy, last 1h"), "{chart}");
        assert!(chart.contains("Changes, last 1h (2)"), "{chart}");
        assert!(
            chart.contains(" 1h ") && chart.contains(" 30d ") && chart.contains(" all "),
            "{chart}"
        );

        // Clicking the "6h" button changes the range (the request to the
        // daemon is left unanswered here).
        let hit = app
            .hits
            .borrow()
            .iter()
            .find(|h| h.target == Target::HistoryRange(2))
            .map(|h| h.area)
            .expect("range buttons are clickable");
        app.on_click(hit.x, hit.y);
        assert_eq!(app.history_view.as_ref().unwrap().range, 2);
        assert_eq!(app.history_range, 2);
        app.outbox.clear();
        app.history_view.as_mut().unwrap().range = 0;
        let chart = render(&app, 120, 40);
        assert!(
            chart.contains("Lasted") && chart.contains("1m 0s"),
            "{chart}"
        );
        assert!(chart.contains("(now)"), "{chart}");
        assert!(
            chart.contains('⣿')
                || chart.contains('⡇')
                || chart
                    .chars()
                    .any(|c| ('\u{2801}'..='\u{28ff}').contains(&c)),
            "no chart drawn: {chart}"
        );
        // Without the daemon: the status line says so.
        app.on_daemon(ClientEvent::Disconnected("no daemon on x.sock".into()));
        assert!(render(&app, 100, 30).contains("○ no daemon on x.sock"));

        // Tiny terminals must not panic.
        for screen in [
            Screen::MainMenu,
            Screen::Available,
            Screen::MyDevices,
            Screen::History,
        ] {
            app.screen = screen;
            render(&app, 10, 3);
        }
    }
}
