//! The Battery monitor screen: one bar per monitored value, and the form to
//! add or change a monitor.

use ratatui::Frame;
use ratatui::layout::{Constraint, Flex, Layout, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Cell, Clear, Paragraph, Row, Table, TableState};

use crate::app::{App, BatteryColumn, BatteryField, BatteryForm, FormList, Target};
use crate::battery::Level;
use crate::node::Value;

/// Width of the level bar, in cells.
const BAR: usize = 30;

pub fn draw(f: &mut Frame, area: Rect, app: &App) {
    let [top, help] = Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(area);
    let block = super::block(format!(" Battery monitor ({}) ", app.batteries.len()), true);
    if app.batteries.is_empty() {
        let text = "No batteries monitored yet. Press a to monitor a value of one of My devices, \
                    e.g. battery or voltage.";
        f.render_widget(
            Paragraph::new(text)
                .wrap(ratatui::widgets::Wrap { trim: true })
                .dim()
                .block(block),
            top,
        );
    } else {
        let rows = app.battery_order().into_iter().map(|i| {
            let m = &app.batteries[i];
            let location = app
                .device_location(&m.device_id)
                .unwrap_or_default()
                .to_string();
            let profile = match app.battery_profile(&m.profile) {
                Some(p) => Line::from(vec![
                    Span::raw(p.name.clone()),
                    Span::raw(format!("  {}", p.summary())).dim(),
                ]),
                None if m.profile.is_empty() => Line::styled("choose a profile (e)", Color::Red),
                None => Line::styled(format!("no profile \"{}\"", m.profile), Color::Red),
            };
            let state = app.battery_state(m);
            let error = state.and_then(|s| s.error.clone());
            // A script error is shown in place of the profile.
            let profile = match &error {
                Some(e) => Line::styled(e.clone(), Color::Red),
                None => profile,
            };
            let (bar, percent, value) = match app.battery_level(m) {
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
            // The notify level; red while the battery is below it.
            let notify = match m.notify_below {
                Some(t) => {
                    let text = format!("< {} %", number(t));
                    match app.battery_level(m) {
                        Some((_, p)) if p < t => Line::styled(text, Color::Red),
                        _ => Line::raw(text).dim(),
                    }
                }
                None => Line::raw("–").dark_gray(),
            };
            Row::new(vec![
                Cell::from(app.device_name(&m.device_id)),
                Cell::from(location),
                Cell::from(m.key.clone()),
                Cell::from(bar),
                Cell::from(percent),
                Cell::from(value),
                Cell::from(notify),
                Cell::from(profile),
            ])
        });
        let widths = [
            Constraint::Fill(2),
            Constraint::Fill(1),
            Constraint::Length(12),
            Constraint::Length(BAR as u16),
            Constraint::Length(5),
            Constraint::Length(8),
            Constraint::Length(7),
            Constraint::Fill(3),
        ];
        // The column each header sorts by ("Now" with the level).
        let columns = [
            Some(BatteryColumn::Device),
            Some(BatteryColumn::Location),
            Some(BatteryColumn::Value),
            Some(BatteryColumn::Level),
            None,
            Some(BatteryColumn::Level),
            Some(BatteryColumn::Notify),
            Some(BatteryColumn::Profile),
        ];
        let sort = app.batteries_sort;
        let header = [
            "Device", "Location", "Value", "Level", "", "Now", "Notify", "Profile",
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
        let mut state = TableState::default().with_selected(Some(app.batteries_index));
        f.render_stateful_widget(table, top, &mut state);
        // Clicking a header sorts by its column.
        let inner = super::inner(top);
        let cells = Layout::horizontal(widths)
            .spacing(1)
            .flex(Flex::Start)
            .split(Rect { height: 1, ..inner });
        for (column, cell) in columns.into_iter().zip(cells.iter()) {
            if let Some(column) = column {
                app.hit(*cell, Target::BatteryColumn(column));
            }
        }
        super::register_rows(
            app,
            super::inner(top),
            1,
            state.offset(),
            app.batteries.len(),
            Target::Battery,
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
pub fn draw_form(f: &mut Frame, app: &App, form: &BatteryForm) {
    let [area] = Layout::vertical([Constraint::Length(12)])
        .flex(Flex::Center)
        .areas(f.area());
    let [area] = Layout::horizontal([Constraint::Length(64)])
        .flex(Flex::Center)
        .areas(area);
    let title = if form.replace.is_some() {
        " Change battery monitor "
    } else {
        " Monitor a battery "
    };
    let field = |label: &str, value: String, which: BatteryField, note: Span<'static>| {
        let editing = form.field == which;
        let label = if editing {
            Span::styled(format!("{label:<10}"), Color::Cyan)
        } else {
            Span::raw(format!("{label:<10}")).dim()
        };
        let cursor = match (editing, which) {
            (false, _) => "",
            (true, BatteryField::Key | BatteryField::Notify) => "_",
            (true, _) => " ▾",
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
    let current = app
        .nodes
        .get(device)
        .and_then(|n| crate::battery::value_of(n, form.key.trim()))
        .map(|v| Span::raw(format!("  now {}", number(v))).dim())
        .unwrap_or_else(|| Span::raw(""));
    let keys = app.battery_keys(form);
    let help = match form.field {
        BatteryField::Device => "Space or ↑↓ choose from My devices".to_string(),
        BatteryField::Key if keys.is_empty() => "type the name of the value".to_string(),
        BatteryField::Key => format!(
            "↑↓ choose ({} value{}), or type one",
            keys.len(),
            if keys.len() == 1 { "" } else { "s" }
        ),
        BatteryField::Profile => "Space or ↑↓ choose a battery profile".to_string(),
        BatteryField::Notify => "↑↓ or type a %, empty = off (notifies on the menu)".to_string(),
    };
    let (profile, range) = match app.battery_profile(&form.profile) {
        Some(p) => (
            p.name.clone(),
            Span::raw(format!("  {}", p.summary())).dim(),
        ),
        None if form.profile.is_empty() => ("–".into(), Span::raw("")),
        None => (form.profile.clone(), Span::raw("  not in the file").red()),
    };
    let status = match &form.error {
        Some(e) => Line::styled(e.clone(), Color::Red),
        None if form.saving => Line::raw("Saving…").dim(),
        None => Line::raw(""),
    };
    let lines = vec![
        field(
            "Device",
            app.device_name(device),
            BatteryField::Device,
            location,
        ),
        field("Value", form.key.clone(), BatteryField::Key, current),
        field("Profile", profile, BatteryField::Profile, range),
        match form.notify.trim() {
            "" => field("Notify", "off".into(), BatteryField::Notify, Span::raw("")),
            level => field(
                "Notify",
                format!("below {level}"),
                BatteryField::Notify,
                Span::raw(" %"),
            ),
        },
        Line::raw(""),
        Line::raw(format!("          {help}")).dim(),
        Line::raw(""),
        status,
        Line::raw("Tab next field · Enter save · Esc cancel").dim(),
    ];
    f.render_widget(Clear, area);
    let block = super::block(title.into(), form.list.is_none());
    f.render_widget(Paragraph::new(lines).block(block), area);
    match form.list {
        Some(FormList {
            field: BatteryField::Device,
            index,
        }) => draw_device_list(f, app, form, index),
        Some(FormList {
            field: BatteryField::Profile,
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
        Target::BatteryListEntry,
    );
}

/// The popup listing the battery profiles: name, range and description.
fn draw_profile_list(f: &mut Frame, app: &App, form: &BatteryForm, index: usize) {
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

/// The popup listing the devices of My devices that aren't monitored yet:
/// name, location and the value they would be monitored by.
fn draw_device_list(f: &mut Frame, app: &App, form: &BatteryForm, index: usize) {
    let rows = form
        .devices
        .iter()
        .map(|id| {
            let location = match app.device_location(id) {
                Some(l) => Cell::from(l.to_string()),
                None => Cell::from("–").dark_gray(),
            };
            let node = app.nodes.get(id);
            let keys = node.map(crate::battery::candidate_keys).unwrap_or_default();
            let value = match keys.first() {
                Some(key) => {
                    let now = node
                        .and_then(|n| crate::battery::value_of(n, key))
                        .map(|v| format!(" {}", number(v)))
                        .unwrap_or_default();
                    Line::raw(format!("{key}{now}"))
                }
                None => Line::raw("no numbers").dark_gray(),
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
