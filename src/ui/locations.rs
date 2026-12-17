//! The Locations screen, and the popup that puts a device in a location.

use ratatui::Frame;
use ratatui::layout::{Constraint, Flex, Layout, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, List, ListItem, ListState, Paragraph};

use crate::app::{App, Picker, Target};

pub fn draw(f: &mut Frame, area: Rect, app: &App) {
    let [top, help] = Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(area);
    let [list_area, devices_area] =
        Layout::horizontal([Constraint::Percentage(40), Constraint::Percentage(60)]).areas(top);

    // The locations, then "No location" for devices that aren't in one.
    let width = list_area.width.saturating_sub(10) as usize;
    let entry = |name: &str, count: usize| {
        Line::from(vec![
            Span::raw(format!("{name:<width$}")),
            Span::raw(format!("{count:>4}")).dim(),
        ])
    };
    let mut items: Vec<ListItem> = app
        .locations
        .iter()
        .map(|l| ListItem::new(entry(&l.name, app.devices_in(Some(l.id)).len())))
        .collect();
    items.push(
        ListItem::new(entry("No location", app.devices_in(None).len()))
            .italic()
            .dim(),
    );
    let count = items.len();
    let list = List::new(items)
        .block(super::block(
            format!(" Locations ({}) ", app.locations.len()),
            true,
        ))
        .highlight_style(super::highlight(true));
    let mut state = ListState::default().with_selected(Some(app.locations_index));
    f.render_stateful_widget(list, list_area, &mut state);
    super::register_rows(
        app,
        super::inner(list_area),
        0,
        state.offset(),
        count,
        Target::Location,
    );

    let selected = app.selected_location();
    let location = selected.map(|l| l.name.as_str());
    let devices = app.devices_in(selected.map(|l| l.id));
    let title = format!(
        " {} ({}) ",
        location.unwrap_or("No location"),
        devices.len()
    );
    let block = super::block(title, false);
    if devices.is_empty() || app.locations.is_empty() {
        let text = if app.locations.is_empty() {
            "No locations yet. Press a to add one, e.g. Kitchen."
        } else if location.is_some() {
            "No devices here. Put devices in a location with l in My devices."
        } else {
            "All devices of My devices are in a location."
        };
        f.render_widget(Paragraph::new(text).dim().block(block), devices_area);
    } else {
        let items = devices.iter().map(|d| {
            ListItem::new(super::device_line(
                app.nodes.get(&d.id),
                d.display_name(),
                d.protocol,
            ))
        });
        f.render_widget(List::new(items).block(block), devices_area);
    }

    let text = if location.is_some() {
        "↑↓ move · a add · r/Enter rename · d/Del remove · Esc menu · q quit"
    } else {
        "↑↓ move · a add location · Esc menu · q quit"
    };
    super::help(f, help, text);
}

/// The popup listing "No location", the locations and "New location…".
pub fn draw_picker(f: &mut Frame, app: &App, picker: &Picker) {
    let entries = picker.entries(&app.locations);
    let height = (entries as u16 + 2)
        .min(f.area().height.saturating_sub(2))
        .max(3);
    let [area] = Layout::vertical([Constraint::Length(height)])
        .flex(Flex::Center)
        .areas(f.area());
    let [area] = Layout::horizontal([Constraint::Length(44)])
        .flex(Flex::Center)
        .areas(area);

    let name = app
        .selected
        .iter()
        .find(|d| d.id == picker.device_id)
        .map_or(picker.device_id.as_str(), |d| d.display_name());
    let current = app
        .selected
        .iter()
        .find(|d| d.id == picker.device_id)
        .and_then(|d| d.location);
    let mark = |here: bool| if here { " ✓" } else { "" };
    let mut items = vec![ListItem::new(format!("No location{}", mark(current.is_none()))).italic()];
    items.extend(
        app.locations
            .iter()
            .map(|l| ListItem::new(format!("{}{}", l.name, mark(current == Some(l.id))))),
    );
    items.push(ListItem::new("+ New location…").style(Style::new().fg(Color::Cyan)));

    let list = List::new(items)
        .block(super::block(format!(" Location of {name} "), true))
        .highlight_style(super::highlight(true));
    let mut state = ListState::default().with_selected(Some(picker.index));
    f.render_widget(Clear, area);
    f.render_stateful_widget(list, area, &mut state);
    super::register_rows(
        app,
        super::inner(area),
        0,
        state.offset(),
        entries,
        Target::PickerEntry,
    );
}
