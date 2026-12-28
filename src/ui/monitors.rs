//! The Monitors screen: one row per monitored value (a level bar for
//! batteries), and the form to add or change a monitor.

use ratatui::Frame;
use ratatui::layout::{Constraint, Flex, Layout, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Cell, Clear, Paragraph, Row, Table, TableState};

use crate::app::{App, FormList, MonitorColumn, MonitorField, MonitorForm, Target};
use crate::battery::Level;
use crate::monitor::{Condition, Monitor, MonitorKind};
use crate::node::Value;

/// Width of the level bar, in cells.
const BAR: usize = 30;

pub fn draw(f: &mut Frame, area: Rect, app: &App) {
    let [top, help] = Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(area);
    let block = super::block(format!(" Monitors ({}) ", app.monitors.len()), true);
    if app.monitors.is_empty() {
        let text = "Nothing monitored yet. Press a to monitor a value of one of My devices: \
                    a battery, or any value passing a threshold.";
        f.render_widget(
            Paragraph::new(text)
                .wrap(ratatui::widgets::Wrap { trim: true })
                .dim()
                .block(block),
            top,
        );
    } else {
        let rows = app.monitor_order().into_iter().map(|i| {
            let m = &app.monitors[i];
            let location = app
                .device_location(&m.device_id)
                .unwrap_or_default()
                .to_string();
            if m.kind == MonitorKind::Generic {
                return generic_row(app, m, location);
            }
            let profile = match app.battery_profile(&m.profile) {
                Some(p) => Line::from(vec![
                    Span::raw(p.name.clone()),
                    Span::raw(format!("  {}", p.summary())).dim(),
                ]),
                None if m.profile.is_empty() => Line::styled("choose a profile (e)", Color::Red),
                None => Line::styled(format!("no profile \"{}\"", m.profile), Color::Red),
            };
            let state = app.monitor_state(m);
            let error = state.and_then(|s| s.error.clone());
            // A script error is shown in place of the profile.
            let profile = match &error {
                Some(e) => Line::styled(e.clone(), Color::Red),
                None => profile,
            };
            let (bar, percent, value) = match app.monitor_level(m) {
                Some((value, p)) => (
                    bar(p),
                    Line::styled(format!("{p:>3.0} %"), level_color(Level::of(p))),
                    number(value),
                ),
                None if error.is_some() => (
                    Line::styled(format!("{:<BAR$}", "profile script failed"), Color::Red),
                    Line::raw("  ? %").dim(),
                    state.and_then(|s| s.value).map_or("–".into(), number),
                ),
                None => (
                    Line::raw(format!(
                        "{:<BAR$}",
                        if app.battery_profile(&m.profile).is_some() {
                            "no value yet"
                        } else {
                            "no profile"
                        }
                    ))
                    .dim(),
                    Line::raw("  ? %").dim(),
                    "–".into(),
                ),
            };
            let row = vec![
                Cell::from(app.device_name(&m.device_id)),
                Cell::from(location),
                Cell::from(m.value_label().to_string()),
                Cell::from(bar),
                Cell::from(percent),
                Cell::from(value),
                Cell::from(reported_cell(app, m)),
                Cell::from(notify_cell(app, m)),
                Cell::from(profile),
            ];
            Row::new(row)
        });
        let widths = [
            Constraint::Fill(2),
            Constraint::Fill(1),
            Constraint::Length(12),
            Constraint::Length(BAR as u16),
            Constraint::Length(5),
            Constraint::Length(12),
            Constraint::Length(10),
            Constraint::Length(16),
            Constraint::Fill(3),
        ];
        // The column each header sorts by ("Now" with the level).
        let columns = [
            Some(MonitorColumn::Device),
            Some(MonitorColumn::Location),
            Some(MonitorColumn::Value),
            Some(MonitorColumn::Level),
            None,
            Some(MonitorColumn::Level),
            None,
            Some(MonitorColumn::Notify),
            Some(MonitorColumn::Profile),
        ];
        let sort = app.monitors_sort;
        let header = [
            "Device",
            "Location",
            "Value",
            "Level",
            "",
            "Now",
            "Reported",
            "Notify",
            "Profile / text",
        ]
        .into_iter()
        .zip(columns)
        .enumerate()
        .map(|(n, (label, column))| {
            // The arrow goes on the Level header, not on Now.
            if column == Some(sort.column) && n != 5 {
                let arrow = if sort.ascending { "▲" } else { "▼" };
                Cell::from(Span::styled(
                    format!("{label} {arrow}"),
                    Style::new().fg(Color::Cyan).bold(),
                ))
            } else {
                Cell::from(label)
            }
        });
        let table = Table::new(rows, widths)
            .column_spacing(1)
            .header(Row::new(header).style(Style::new().underlined()))
            .row_highlight_style(super::highlight(true))
            .block(block);
        let mut state = TableState::default().with_selected(Some(app.monitors_index));
        f.render_stateful_widget(table, top, &mut state);
        // Clicking a header sorts by its column.
        let inner = super::inner(top);
        let cells = Layout::horizontal(widths)
            .spacing(1)
            .flex(Flex::Start)
            .split(Rect { height: 1, ..inner });
        for (column, cell) in columns.into_iter().zip(cells.iter()) {
            if let Some(column) = column {
                app.hit(*cell, Target::MonitorColumn(column));
            }
        }
        super::register_rows(
            app,
            super::inner(top),
            1,
            state.offset(),
            app.monitors.len(),
            Target::Monitor,
        );
    }
    // A broken profiles file is shown instead of the keys, until fixed.
    match &app.battery_profiles.error {
        Some(e) => f.render_widget(
            Paragraph::new(format!("Battery profiles: {e} (using the last good ones)")).red(),
            help,
        ),
        None => super::help(
            f,
            help,
            "↑↓ move · s/S sort · a add · e/Enter change · d/Del remove · Esc menu · q quit",
        ),
    }
}

/// A generic monitor's row: its state in place of the bar, the value now.
fn generic_row<'a>(app: &App, m: &Monitor, location: String) -> Row<'a> {
    let state = app.monitor_state(m);
    let shown = state.and_then(|s| s.shown.clone());
    let silent = state.filter(|s| s.silent);
    let status = match (state.is_some_and(|s| s.triggered), &shown) {
        // Watching for silence only.
        (_, _) if m.key.is_empty() && silent.is_none() => match state.and_then(|s| s.reported) {
            Some(_) => Line::raw("ok").green(),
            None => Line::raw("waiting for a report").dim(),
        },
        (true, _) => Line::styled(format!("● notifying ({})", m.level.name()), level_style(m)),
        (false, _) if silent.is_some() => Line::styled(
            format!("● silent {}", silent_for(app, m)),
            style_of(m.silent_level),
        ),
        (false, None) => Line::raw("no value yet").dim(),
        (false, Some(_)) if m.threshold.is_none() => Line::raw("not notifying").dim(),
        (false, Some(_)) => Line::raw("ok").green(),
    };
    let text = match &m.text {
        Some(t) => Line::raw(t.clone()),
        None => Line::raw("generic").dim(),
    };
    Row::new(vec![
        Cell::from(app.device_name(&m.device_id)),
        Cell::from(location),
        Cell::from(m.value_label().to_string()),
        Cell::from(status),
        Cell::from(""),
        Cell::from(match m.key.is_empty() {
            true => "".to_string(),
            false => shown.unwrap_or_else(|| "–".into()),
        }),
        Cell::from(reported_cell(app, m)),
        Cell::from(notify_cell(app, m)),
        Cell::from(text),
    ])
}

/// How long ago the device last reported (e.g. `3m ago`), or that it
/// hasn't since the daemon started; in the silence level's colour while it
/// has been silent too long.
fn reported_cell(app: &App, m: &Monitor) -> Line<'static> {
    let state = app.monitor_state(m);
    let line = match state.and_then(|s| s.reported) {
        Some(t) => Line::raw(format!("{} ago", super::age(t))),
        // Not since the daemon started.
        None => Line::raw("not yet").dim(),
    };
    if state.is_some_and(|s| s.silent) {
        line.style(style_of(m.silent_level))
    } else {
        line
    }
}

/// How long a silent monitor's value hasn't been reported, e.g. `26h`.
fn silent_for(app: &App, m: &Monitor) -> String {
    match app.monitor_state(m).and_then(|s| s.reported) {
        Some(t) => super::age(t),
        None => "(never reported)".into(),
    }
}

/// The colour of a monitor's notification level.
fn level_style(m: &Monitor) -> Style {
    style_of(m.level)
}

/// The colour of a notification level.
fn style_of(level: crate::log::Level) -> Style {
    match level {
        crate::log::Level::Error => Style::new().red().bold(),
        crate::log::Level::Warn => Style::new().yellow(),
        _ => Style::new().cyan(),
    }
}

/// When the monitor notifies, e.g. `< 20 %` or `is open`; coloured while
/// it does.
fn notify_cell(app: &App, m: &Monitor) -> Line<'static> {
    let spec = app
        .nodes
        .get(&m.device_id)
        .and_then(|n| n.recognition.model.as_ref())
        .and_then(|model| model.value(&m.key));
    let Some(t) = &m.threshold else {
        return Line::raw("–").dark_gray();
    };
    let shown = match (m.kind, t, spec) {
        (MonitorKind::Battery, t, _) => format!("{t} %"),
        (_, Value::Bool(b), Some(spec)) => spec.bool_label(*b).to_string(),
        (_, Value::Bool(b), None) => if *b { "on" } else { "off" }.to_string(),
        (_, t, Some(spec)) => spec.display(t),
        (_, t, None) => t.to_string(),
    };
    let sign = match m.when {
        Condition::Below => "<",
        Condition::Above => ">",
        Condition::Is => "is",
    };
    let text = format!("{sign} {shown}");
    if app.monitor_state(m).is_some_and(|s| s.triggered) {
        Line::styled(text, level_style(m))
    } else {
        Line::raw(text).dim()
    }
}

fn number(n: f64) -> String {
    Value::Number(n).to_string()
}

fn level_color(level: Level) -> Color {
    match level {
        Level::Low => Color::Red,
        Level::Middle => Color::Yellow,
        Level::High => Color::Green,
    }
}

/// A bar filled up to `percent`: red at the low end, yellow in the middle
/// and green at the high end. The empty part is a dim track.
fn bar(percent: f64) -> Line<'static> {
    let filled = ((percent / 100.0 * BAR as f64).round() as usize).min(BAR);
    // Show a sliver for anything above 0 %.
    let filled = if percent > 0.0 { filled.max(1) } else { 0 };
    let mut spans: Vec<Span> = (0..filled)
        .map(|i| {
            let at = (i as f64 + 0.5) / BAR as f64 * 100.0;
            Span::styled("█", level_color(Level::of(at)))
        })
        .collect();
    spans.push(Span::raw("░".repeat(BAR - filled)).dark_gray());
    Line::from(spans)
}

/// The form to add or change a monitor.
pub fn draw_form(f: &mut Frame, app: &App, form: &MonitorForm) {
    let fields = MonitorField::all(form.kind);
    let [area] = Layout::vertical([Constraint::Length(fields.len() as u16 + 8)])
        .flex(Flex::Center)
        .areas(f.area());
    let [area] = Layout::horizontal([Constraint::Length(72)])
        .flex(Flex::Center)
        .areas(area);
    let title = if form.replace.is_some() {
        " Change monitor "
    } else {
        " Add a monitor "
    };
    let field = |label: &str, value: String, which: MonitorField, note: Span<'static>| {
        let editing = form.field == which;
        let label = if editing {
            Span::styled(format!("{label:<10}"), Color::Cyan)
        } else {
            Span::raw(format!("{label:<10}")).dim()
        };
        let cursor = match (editing, which.is_text()) {
            (false, _) => "",
            (true, true) => "_",
            (true, false) => " ▾",
        };
        Line::from(vec![
            label,
            Span::raw(value).bold(),
            Span::raw(cursor).cyan(),
            note,
        ])
    };
    let device = form.device_id();
    let location = match app.device_location(device) {
        Some(l) => Span::raw(format!("  in {l}")).dim(),
        None => Span::raw("  no location").dim().italic(),
    };
    let spec = app.form_spec(form);
    let reading = app.form_reading(form);
    let current = reading
        .as_ref()
        .map(|v| {
            let shown = match (v, spec) {
                (Value::Bool(_), _) => app.value_label(form, v),
                (v, Some(spec)) => spec.display(v),
                (v, None) => v.to_string(),
            };
            Span::raw(format!("  now {shown}")).dim()
        })
        .unwrap_or_else(|| Span::raw(""));
    let keys = app.monitor_keys(form);
    let options: Vec<String> = app
        .form_options(form)
        .iter()
        .map(|v| app.value_label(form, v))
        .collect();
    let help = match form.field {
        MonitorField::Type => {
            "↑↓ battery (a level in % by a profile) or generic (any value)".to_string()
        }
        MonitorField::Device => "Space or ↑↓ choose from My devices".to_string(),
        MonitorField::Key if keys.is_empty() => "type the name of the value".to_string(),
        MonitorField::Key if form.kind == MonitorKind::Generic => format!(
            "↑↓ choose ({} value{}, or (any) for silence only), or type one",
            keys.len() - 1,
            if keys.len() == 2 { "" } else { "s" }
        ),
        MonitorField::Key => format!(
            "↑↓ choose ({} value{}), or type one",
            keys.len(),
            if keys.len() == 1 { "" } else { "s" }
        ),
        MonitorField::Profile => "Space or ↑↓ choose a battery profile".to_string(),
        MonitorField::When if app.form_conditions(form).len() == 1 => {
            "this value can only be compared by what it is".to_string()
        }
        MonitorField::When => "↑↓ below, above or is".to_string(),
        MonitorField::Threshold if form.kind == MonitorKind::Battery => {
            "↑↓ or type a %, empty = off (notifies on the menu)".to_string()
        }
        MonitorField::Threshold if form.when == Condition::Is && !options.is_empty() => {
            format!("↑↓ choose: {}; empty = off", options.join(", "))
        }
        MonitorField::Threshold if form.when == Condition::Is => {
            "type the value to notify at; empty = off".to_string()
        }
        MonitorField::Threshold => "↑↓ or type a number; empty = off".to_string(),
        MonitorField::Level => "↑↓ error, warn or info".to_string(),
        MonitorField::Margin => format!(
            "how far back the value must be before it notifies again ({})",
            if form.kind == MonitorKind::Battery {
                "default 5 %"
            } else {
                "default 0"
            }
        ),
        MonitorField::Text => "instead of the usual text; {value} is the value".to_string(),
        MonitorField::Silent => {
            "↑↓ or type e.g. 30m, 24h, 2d: notify when the device reports nothing that long"
                .to_string()
        }
        MonitorField::SilentLevel => "↑↓ error, warn or info, for the silence".to_string(),
    };
    let (profile, range) = match app.battery_profile(&form.profile) {
        Some(p) => (
            p.name.clone(),
            Span::raw(format!("  {}", p.summary())).dim(),
        ),
        None if form.profile.is_empty() => ("–".into(), Span::raw("")),
        None => (form.profile.clone(), Span::raw("  not in the file").red()),
    };
    let unit = match (form.kind, form.when, spec.and_then(|s| s.unit.clone())) {
        (MonitorKind::Battery, ..) => " %".to_string(),
        (_, Condition::Is, _) => String::new(),
        (_, _, Some(unit)) => format!(" {unit}"),
        _ => String::new(),
    };
    let status = match &form.error {
        Some(e) => Line::styled(e.clone(), Color::Red),
        None if form.saving => Line::raw("Saving…").dim(),
        None => Line::raw(""),
    };
    let mut lines: Vec<Line> = fields
        .iter()
        .map(|&which| match which {
            MonitorField::Type => field("Type", form.kind.name().into(), which, Span::raw("")),
            MonitorField::Device => {
                field("Device", app.device_name(device), which, location.clone())
            }
            MonitorField::Key if form.key.is_empty() && form.kind == MonitorKind::Generic => field(
                "Value",
                "(any)".into(),
                which,
                Span::raw("  watches the device for silence only").dim(),
            ),
            MonitorField::Key => field("Value", form.key.clone(), which, current.clone()),
            MonitorField::Profile => field("Profile", profile.clone(), which, range.clone()),
            MonitorField::When => field("Notify", form.when.name().into(), which, Span::raw("")),
            MonitorField::Threshold => match form.threshold.trim() {
                "" => field("Threshold", "off".into(), which, Span::raw("")),
                t if form.kind == MonitorKind::Battery => field(
                    "Threshold",
                    format!("below {t}"),
                    which,
                    Span::raw(unit.clone()),
                ),
                t => field("Threshold", t.to_string(), which, Span::raw(unit.clone())),
            },
            MonitorField::Level => field("Level", form.level.name().into(), which, Span::raw("")),
            MonitorField::Margin => match form.margin.trim() {
                "" => field("Margin", String::new(), which, Span::raw("default").dim()),
                m => field("Margin", m.to_string(), which, Span::raw(unit.clone())),
            },
            MonitorField::Silent => match form.silent.trim() {
                "" => field("Silent", "off".into(), which, Span::raw("")),
                s => field("Silent", format!("after {s}"), which, Span::raw("")),
            },
            MonitorField::SilentLevel => field(
                "  level",
                form.silent_level.name().into(),
                which,
                Span::raw(""),
            ),
            MonitorField::Text => match form.text.as_str() {
                "" if form.field != which => {
                    field("Text", String::new(), which, Span::raw("usual").dim())
                }
                t => field("Text", t.to_string(), which, Span::raw("")),
            },
        })
        .collect();
    lines.extend([
        Line::raw(""),
        Line::raw(format!("          {help}")).dim(),
        Line::raw(""),
        status,
        Line::raw("Tab next field · Enter save · Esc cancel").dim(),
    ]);
    f.render_widget(Clear, area);
    let block = super::block(title.into(), form.list.is_none());
    f.render_widget(
        Paragraph::new(lines)
            .wrap(ratatui::widgets::Wrap { trim: false })
            .block(block),
        area,
    );
    match form.list {
        Some(FormList {
            field: MonitorField::Device,
            index,
        }) => draw_device_list(f, app, form, index),
        Some(FormList {
            field: MonitorField::Profile,
            index,
        }) => draw_profile_list(f, app, form, index),
        _ => {}
    }
}

/// A centered popup table of `count` rows with a header.
fn draw_list(
    f: &mut Frame,
    app: &App,
    title: &str,
    header: [&'static str; 3],
    widths: [Constraint; 3],
    rows: Vec<Row<'static>>,
    index: usize,
) {
    let count = rows.len();
    let height = (count as u16 + 3)
        .min(f.area().height.saturating_sub(2))
        .max(4);
    let [area] = Layout::vertical([Constraint::Length(height)])
        .flex(Flex::Center)
        .areas(f.area());
    let [area] = Layout::horizontal([Constraint::Length(76)])
        .flex(Flex::Center)
        .areas(area);
    let table = Table::new(rows, widths)
        .column_spacing(1)
        .header(Row::new(header).style(Style::new().underlined()))
        .row_highlight_style(super::highlight(true))
        .block(super::block(
            format!(" {title} · Enter choose · Esc back "),
            true,
        ));
    let mut state = TableState::default().with_selected(Some(index));
    f.render_widget(Clear, area);
    f.render_stateful_widget(table, area, &mut state);
    super::register_rows(
        app,
        super::inner(area),
        1,
        state.offset(),
        count,
        Target::MonitorListEntry,
    );
}

/// The popup listing the battery profiles: name, range and description.
fn draw_profile_list(f: &mut Frame, app: &App, form: &MonitorForm, index: usize) {
    let rows = app
        .battery_profiles
        .profiles
        .iter()
        .map(|p| {
            let mark = if p.name.eq_ignore_ascii_case(&form.profile) {
                " ✓"
            } else {
                ""
            };
            Row::new(vec![
                Cell::from(format!("{}{mark}", p.name)),
                Cell::from(p.summary()),
                Cell::from(p.description.clone().unwrap_or_default()).dim(),
            ])
        })
        .collect();
    let widths = [
        Constraint::Fill(2),
        Constraint::Length(18),
        Constraint::Fill(3),
    ];
    let title = "Choose a battery profile";
    draw_list(
        f,
        app,
        title,
        ["Profile", "Empty – full", "Description"],
        widths,
        rows,
        index,
    );
}

/// The popup listing the devices of My devices: name, location and the
/// value they would be monitored by.
fn draw_device_list(f: &mut Frame, app: &App, form: &MonitorForm, index: usize) {
    let rows = form
        .devices
        .iter()
        .map(|id| {
            let location = match app.device_location(id) {
                Some(l) => Cell::from(l.to_string()),
                None => Cell::from("–").dark_gray(),
            };
            let node = app.nodes.get(id);
            let keys = app.keys_of(form.kind, id);
            let value = match (form.kind, keys.first()) {
                (MonitorKind::Battery, Some(key)) => {
                    let now = node
                        .and_then(|n| crate::battery::value_of(n, key))
                        .map(|v| format!(" {}", number(v)))
                        .unwrap_or_default();
                    Line::raw(format!("{key}{now}"))
                }
                (MonitorKind::Battery, None) => Line::raw("no numbers").dark_gray(),
                (MonitorKind::Generic, _) if keys.len() <= 1 => {
                    Line::raw("no values yet").dark_gray()
                }
                (MonitorKind::Generic, _) => Line::raw(format!("{} values", keys.len() - 1)),
            };
            Row::new(vec![
                Cell::from(app.device_name(id)),
                location,
                Cell::from(value),
            ])
        })
        .collect();
    let widths = [
        Constraint::Fill(3),
        Constraint::Fill(2),
        Constraint::Length(20),
    ];
    let header = ["Device", "Location", "Value"];
    draw_list(f, app, "Choose a device", header, widths, rows, index);
}
