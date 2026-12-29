//! The Rooms screen: the rooms of the automations, and the selected room's
//! widgets (toggles, selectors, buttons, displays) to see and use.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{List, ListItem, ListState, Paragraph};

use crate::app::{App, Target};
use crate::automation::{RoomInfo, WidgetKind, WidgetState};
use crate::node::Value;

pub fn draw(f: &mut Frame, area: Rect, app: &App) {
    let [top, help] = Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(area);
    let [list_area, room_area] =
        Layout::horizontal([Constraint::Percentage(30), Constraint::Percentage(70)]).areas(top);

    let items: Vec<ListItem> = app
        .automations
        .rooms
        .iter()
        .map(|r| ListItem::new(r.name.clone()))
        .collect();
    let count = items.len();
    let list = List::new(items)
        .block(super::block(
            format!(" Rooms ({count}) "),
            !app.widgets_focused,
        ))
        .highlight_style(super::highlight(!app.widgets_focused));
    let mut state = ListState::default().with_selected(Some(app.rooms_index));
    f.render_stateful_widget(list, list_area, &mut state);
    super::register_rows(
        app,
        super::inner(list_area),
        0,
        state.offset(),
        count,
        Target::Room,
    );

    if let Some(room) = app.room() {
        draw_room(f, room_area, app, room);
    }

    let text = if app.widgets_focused {
        "↑↓ move · Enter/Space use · ←→ choose · Tab/Esc rooms · q quit"
    } else {
        "↑↓ room · Tab/Enter widgets · Esc menu · q quit"
    };
    super::help(f, help, text);
}

fn draw_room(f: &mut Frame, area: Rect, app: &App, room: &RoomInfo) {
    let block = super::block(format!(" {} ", room.name), app.widgets_focused);
    let inner = block.inner(area);
    f.render_widget(block, area);

    let state = app.room_state(&room.name);
    let width = room
        .widgets
        .iter()
        .filter(|w| !matches!(w.kind, WidgetKind::Button { .. }))
        .map(|w| w.label.chars().count())
        .max()
        .unwrap_or(0)
        .min(30);
    let mut lines: Vec<Line> = Vec::new();
    if let Some(d) = &room.description {
        lines.push(Line::from(d.clone()).dim());
        lines.push(Line::default());
    }
    let top = lines.len() as u16;
    for (i, widget) in room.widgets.iter().enumerate() {
        let shown = state.and_then(|s| s.widgets.get(i));
        let selected = app.widgets_focused && i == app.widget_index;
        let mut spans = vec![Span::raw(if selected { "▸ " } else { "  " })];
        if !matches!(widget.kind, WidgetKind::Button { .. }) {
            spans.push(Span::raw(format!("{:<width$}  ", widget.label)));
        }
        spans.extend(widget_spans(app, &widget.kind, &widget.label, shown));
        let mut line = Line::from(spans);
        if selected {
            line = line.style(Style::new().add_modifier(Modifier::BOLD));
        }
        lines.push(line);
    }
    for i in 0..room.widgets.len() {
        let y = inner.y + top + i as u16;
        if y < inner.bottom() {
            app.hit(Rect::new(inner.x, y, inner.width, 1), Target::Widget(i));
        }
    }

    // The devices of the room's location.
    if let Some(name) = &room.location {
        lines.push(Line::default());
        match app
            .locations
            .iter()
            .find(|l| l.name.eq_ignore_ascii_case(name))
        {
            Some(location) => {
                let devices = app.devices_in(Some(location.id));
                lines.push(Line::from(format!("Devices in {}", location.name)).bold());
                if devices.is_empty() {
                    lines.push(Line::from("  none").dim());
                }
                for d in devices {
                    let mut line =
                        super::device_line(app.nodes.get(&d.id), d.display_name(), d.protocol);
                    line.spans.insert(0, Span::raw("  "));
                    lines.push(line);
                }
            }
            None => lines.push(Line::from(format!("There is no location \"{name}\"")).red()),
        }
    }
    f.render_widget(Paragraph::new(lines), inner);
}

/// How a widget shows its value.
fn widget_spans(
    app: &App,
    kind: &WidgetKind,
    label: &str,
    shown: Option<&WidgetState>,
) -> Vec<Span<'static>> {
    if let Some(e) = shown.and_then(|s| s.error.as_ref()) {
        return vec![Span::raw(e.clone()).red()];
    }
    let value = shown.and_then(|s| s.value.clone());
    match kind {
        WidgetKind::Toggle { .. } => match value {
            Some(Value::Bool(true)) => vec![Span::raw("◉ on").green().bold()],
            Some(Value::Bool(false)) => vec![Span::raw("○ off").dim()],
            _ => vec![Span::raw("—").dim()],
        },
        WidgetKind::Selector { variable } => {
            let info = app.variable_info(variable);
            match (info.and_then(|i| i.enumeration.as_ref()), &value) {
                // All the choices, the current one marked.
                (Some(e), Some(Value::Text(current))) => {
                    let mut spans = Vec::new();
                    for v in &e.values {
                        if v == current {
                            spans.push(Span::styled(
                                format!(" {v} "),
                                Style::new().fg(Color::Black).bg(Color::Cyan),
                            ));
                        } else {
                            spans.push(Span::raw(format!(" {v} ")).dim());
                        }
                    }
                    spans
                }
                (_, Some(v)) => vec![
                    Span::raw("◂ ").dim(),
                    Span::raw(v.to_string()).bold(),
                    Span::raw(" ▸").dim(),
                ],
                _ => vec![Span::raw("—").dim()],
            }
        }
        WidgetKind::Button { .. } => vec![Span::styled(
            format!("[ {label} ]"),
            Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD),
        )],
        WidgetKind::Display { .. } => match shown.and_then(|s| s.text.clone()) {
            Some(text) => vec![Span::raw(text).bold()],
            None => vec![Span::raw("—").dim()],
        },
    }
}
