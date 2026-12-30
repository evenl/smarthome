//! The Rooms screen: the rooms of the automations, and the selected room's
//! widgets (toggles, selectors, buttons, displays) to see and use.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{List, ListItem, ListState, Paragraph};

use crate::app::{App, Target};
use crate::automation::{Alarm, RoomInfo, Widget, WidgetKind, WidgetState};
use crate::node::Value;

/// The width of a slider's bar.
const SLIDER_WIDTH: u16 = 21;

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
        "↑↓ move · Enter/Space use · ←→ choose · PgUp/PgDn slide · Tab/Esc rooms · q quit"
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
    let mut lines: Vec<Line> = Vec::new();
    // Where each widget was drawn: (line, x from, width), for the mouse.
    let mut places: Vec<(usize, usize, u16, u16)> = Vec::new();
    // Where each slider's bar is: (widget, line, x).
    let mut bars: Vec<(usize, usize, u16)> = Vec::new();
    if let Some(d) = &room.description {
        lines.push(Line::from(d.clone()).dim());
        lines.push(Line::default());
    }
    for (n, section) in room.sections.iter().enumerate() {
        // A blank line between sections.
        if n > 0 && !lines.last().is_some_and(|l| l.width() == 0) {
            lines.push(Line::default());
        }
        if let Some(title) = &section.title {
            lines.push(Line::from(title.clone()).bold().fg(Color::Cyan));
        }
        // Labels of the widgets on lines of their own line up.
        let width = section
            .rows
            .iter()
            .filter(|r| !r.fixed)
            .flat_map(|r| &r.widgets)
            .filter_map(|&i| room.widgets.get(i))
            .filter(|w| !matches!(w.kind, WidgetKind::Button { .. }))
            .map(|w| w.label.chars().count())
            .max()
            .unwrap_or(0)
            .min(30);
        for row in &section.rows {
            let groups: Vec<Vec<usize>> = if row.fixed {
                vec![row.widgets.clone()]
            } else {
                row.widgets.iter().map(|&i| vec![i]).collect()
            };
            for group in groups {
                let selected_here = app.widgets_focused && group.contains(&app.widget_index);
                let mut spans = vec![Span::raw(if selected_here { "▸ " } else { "  " })];
                for (k, &i) in group.iter().enumerate() {
                    let Some(widget) = room.widgets.get(i) else {
                        continue;
                    };
                    if k > 0 {
                        spans.push(Span::raw("    "));
                    }
                    let from: u16 = spans.iter().map(|s| s.width() as u16).sum();
                    let shown = state.and_then(|s| s.widgets.get(i));
                    let selected = app.widgets_focused && i == app.widget_index;
                    if !matches!(widget.kind, WidgetKind::Button { .. }) {
                        let label = if row.fixed {
                            format!("{}  ", widget.label)
                        } else {
                            format!("{:<width$}  ", widget.label)
                        };
                        let mut span = Span::raw(label);
                        if selected && row.fixed {
                            span = span.add_modifier(Modifier::REVERSED);
                        }
                        spans.push(span);
                    }
                    if let WidgetKind::Slider { .. } = widget.kind {
                        // The bar starts after its "├".
                        let x: u16 = spans.iter().map(|s| s.width() as u16).sum::<u16>() + 1;
                        bars.push((i, lines.len(), x));
                    }
                    spans.extend(widget_spans(app, widget, shown));
                    let to: u16 = spans.iter().map(|s| s.width() as u16).sum();
                    places.push((i, lines.len(), from, to - from));
                }
                let mut line = Line::from(spans);
                if selected_here {
                    line = line.style(Style::new().add_modifier(Modifier::BOLD));
                }
                lines.push(line);
            }
        }
    }
    for (i, line, x, width) in places {
        let y = inner.y + line as u16;
        if y < inner.bottom() {
            let width = width.min(inner.width.saturating_sub(x));
            app.hit(Rect::new(inner.x + x, y, width, 1), Target::Widget(i));
        }
    }

    // Registered after the widgets, so a click on the bar finds it first.
    for (i, line, x) in bars {
        let y = inner.y + line as u16;
        if y < inner.bottom() && x + SLIDER_WIDTH <= inner.width {
            app.hit(
                Rect::new(inner.x + x, y, SLIDER_WIDTH, 1),
                Target::SliderBar {
                    widget: i,
                    x: inner.x + x,
                    width: SLIDER_WIDTH,
                },
            );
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

/// How a widget shows its value: in yellow or red when its `warn` or
/// `alert` says so.
fn widget_spans(app: &App, widget: &Widget, shown: Option<&WidgetState>) -> Vec<Span<'static>> {
    // A terminal can't show an image: its text, and what's wrong with it.
    if let (WidgetKind::Image { .. }, Some(text)) =
        (&widget.kind, shown.and_then(|s| s.text.clone()))
    {
        let colour = match shown.and_then(|s| s.alarm) {
            Some(Alarm::Alert) => Color::Red,
            Some(Alarm::Warn) => Color::Yellow,
            None => Color::Reset,
        };
        let mut spans = vec![Span::raw(text).bold().fg(colour)];
        if let Some(e) = shown.and_then(|s| s.error.as_ref()) {
            spans.push(Span::raw(format!("  {e}")).red());
        }
        return spans;
    }
    if let Some(e) = shown.and_then(|s| s.error.as_ref()) {
        return vec![Span::raw(e.clone()).red()];
    }
    let value = shown.and_then(|s| s.value.clone());
    let text = shown.and_then(|s| s.text.clone());
    let colour = match shown.and_then(|s| s.alarm) {
        Some(Alarm::Alert) => Some(Color::Red),
        Some(Alarm::Warn) => Some(Color::Yellow),
        None => None,
    };
    let paint = |span: Span<'static>| match colour {
        Some(c) => span.fg(c),
        None => span,
    };
    let none = || vec![Span::raw("—").dim()];
    match &widget.kind {
        WidgetKind::Toggle { .. } => match (value, text) {
            (Some(Value::Bool(true)), Some(t)) => {
                vec![paint(Span::raw(format!("◉ {t}")).green().bold())]
            }
            (Some(Value::Bool(false)), Some(t)) => vec![paint(Span::raw(format!("○ {t}")).dim())],
            _ => none(),
        },
        WidgetKind::Selector { variable } => {
            let info = app.variable_info(variable);
            match (info.and_then(|i| i.enumeration.as_ref()), &value) {
                // All the choices, the current one marked.
                (Some(e), Some(Value::Text(current))) => e
                    .values
                    .iter()
                    .map(|v| {
                        if v == current {
                            let bg = colour.unwrap_or(Color::Cyan);
                            Span::styled(format!(" {v} "), Style::new().fg(Color::Black).bg(bg))
                        } else {
                            Span::raw(format!(" {v} ")).dim()
                        }
                    })
                    .collect(),
                (_, Some(_)) => vec![
                    Span::raw("◂ ").dim(),
                    paint(Span::raw(text.unwrap_or_default()).bold()),
                    Span::raw(" ▸").dim(),
                ],
                _ => none(),
            }
        }
        WidgetKind::Slider { variable } => {
            let fraction = app
                .variable_info(variable)
                .zip(value.as_ref())
                .and_then(|(info, v)| info.slider_fraction(v));
            let Some(fraction) = fraction else {
                return none();
            };
            let width = SLIDER_WIDTH as usize;
            let at = (fraction * (width - 1) as f64).round() as usize;
            let track: String = (0..width)
                .map(|n| if n == at { '●' } else { '─' })
                .collect();
            vec![
                Span::raw("├").dim(),
                paint(Span::raw(track).fg(colour.unwrap_or(Color::Cyan))),
                Span::raw("┤ ").dim(),
                paint(Span::raw(text.unwrap_or_default()).bold()),
            ]
        }
        WidgetKind::Button { .. } => vec![Span::styled(
            format!("[ {} ]", widget.label),
            Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD),
        )],
        WidgetKind::Display { .. } | WidgetKind::Image { .. } => match text {
            Some(text) => vec![paint(Span::raw(text).bold())],
            None => none(),
        },
    }
}
