//! History screen: a device's values on the left; for the selected value a
//! graph over a chosen time range (1h ... all) and its changes.

use chrono::{DateTime, Local};
use ratatui::Frame;
use ratatui::layout::Flex;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::symbols::Marker;
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Axis, Cell, Chart, Clear, Dataset, GraphType, List, ListItem, ListState, Paragraph, Row, Table,
    TableState,
};

use crate::app::{App, HistoryMark, HistoryPane, HistoryView, RANGES, Target};
use crate::history::{Sample, now_ms};
use crate::hub::{HISTORY_ROWS, MAX_GRAPH_SAMPLES};
use crate::model::{ValueSpec, ValueType};
use crate::node::Value;

pub fn draw(f: &mut Frame, area: Rect, app: &App) {
    let [top, help] = Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(area);
    let Some(view) = &app.history_view else {
        return;
    };
    let help_text = match view.focus {
        _ if !app.history_marks.is_empty() => {
            "↑↓ choose · Space mark · o other device · x clear marks · 1-9 or +/- range · Esc back"
        }
        HistoryPane::Values => {
            "↑↓ choose value · Enter/Tab to changes · 1-9 or +/- range · click to select · Esc back"
        }
        HistoryPane::Changes => {
            "↑↓ PgUp PgDn scroll · 1-9 or +/- range · Tab to values · click to select · Esc back"
        }
    };
    super::help(f, help, help_text);

    let name = app
        .selected
        .iter()
        .find(|d| d.id == view.device_id)
        .map_or(view.device_id.as_str(), |d| d.display_name());
    let outer = super::block(format!(" History: {name} ({} changes) ", view.total), false);
    let inner = outer.inner(top);
    f.render_widget(outer, top);

    if let Some(error) = &view.error {
        f.render_widget(
            Paragraph::new(format!("History error: {error}")).fg(Color::Red),
            inner,
        );
        return;
    }
    if !view.loaded {
        f.render_widget(Paragraph::new("Loading…").dim(), inner);
        return;
    }
    if view.keys.is_empty() && app.history_marks.is_empty() {
        let text = "No changes stored yet. Changes are recorded while the app runs.";
        f.render_widget(Paragraph::new(text).dim(), inner);
        return;
    }

    let model = app
        .nodes
        .get(&view.device_id)
        .and_then(|n| n.recognition.model.clone());
    let spec_of = |key: &str| model.as_ref().and_then(|m| m.value(key)).cloned();

    let values_width = view
        .keys
        .iter()
        .map(|k| k.key.len())
        .max()
        .unwrap_or(0)
        .clamp(10, 30) as u16
        + 12;
    let [values_area, right] =
        Layout::horizontal([Constraint::Length(values_width), Constraint::Fill(1)]).areas(inner);
    if app.history_marks.is_empty() {
        draw_values(f, values_area, app, view);
    } else {
        let height = (app.history_marks.len() as u16 + 2).min(values_area.height / 2);
        let [values_area, marks_area] =
            Layout::vertical([Constraint::Fill(1), Constraint::Length(height)]).areas(values_area);
        draw_values(f, values_area, app, view);
        draw_marks(f, marks_area, app);
        let [range_area, graphs] =
            Layout::vertical([Constraint::Length(1), Constraint::Fill(1)]).areas(right);
        draw_range_bar(f, range_area, app, view);
        draw_marked_graphs(f, graphs, app);
        return;
    }

    let Some(selected) = view.selected_key() else {
        draw_all_changes(f, right, app, view, &spec_of);
        return;
    };
    let spec = spec_of(&selected.key);
    let [range_area, right] =
        Layout::vertical([Constraint::Length(1), Constraint::Fill(1)]).areas(right);
    draw_range_bar(f, range_area, app, view);

    let range = RANGES[view.range].0;
    let period = if RANGES[view.range].1.is_some() {
        format!("last {range}")
    } else {
        "all".into()
    };
    let cut = if view.truncated {
        format!(", newest {MAX_GRAPH_SAMPLES} shown")
    } else {
        String::new()
    };
    let changes_title = format!(" Changes, {period} ({}{cut}) ", view.rows.len());

    // Room for about two points per chart column.
    let max_points = right.width.saturating_sub(12) as usize * 2;
    match cached_chart_points(view, spec.as_ref(), max_points.max(2)) {
        Some(points) => {
            let [chart_area, table_area] =
                Layout::vertical([Constraint::Percentage(55), Constraint::Min(5)]).areas(right);
            let title = format!(" {}, {period} ", selected.key);
            draw_chart(f, chart_area, &points, spec.as_ref(), &title);
            draw_value_changes(f, table_area, app, view, spec.as_ref(), changes_title);
        }
        None if view.rows.is_empty() => {
            let text = format!(
                "No changes of {} in the {period}. Try a longer range (-).",
                selected.key
            );
            let block = super::block(format!(" {} ", selected.key), false);
            f.render_widget(Paragraph::new(text).dim().block(block), right);
        }
        None => draw_value_changes(f, right, app, view, spec.as_ref(), changes_title),
    }
}

fn draw_values(f: &mut Frame, area: Rect, app: &App, view: &HistoryView) {
    let width = area.width.saturating_sub(10) as usize;
    let entry = |name: &str, count: u64, marked: bool| {
        let width = width.saturating_sub(2);
        Line::from(vec![
            if marked {
                Span::styled("● ", Color::Yellow)
            } else {
                Span::raw("  ")
            },
            Span::raw(format!("{name:<width$}")),
            Span::raw(format!("{count:>6}")).dim(),
        ])
    };
    let mut items = vec![ListItem::new(entry("All values", view.total, false)).italic()];
    items.extend(view.keys.iter().map(|k| {
        ListItem::new(entry(
            &k.key,
            k.count,
            app.is_marked(&view.device_id, &k.key),
        ))
    }));
    let count = items.len();
    let focused = view.focus == HistoryPane::Values;
    let list = List::new(items)
        .block(super::block(" Values ".into(), focused))
        .highlight_style(super::highlight(focused));
    let mut state = ListState::default().with_selected(Some(view.key_index));
    f.render_stateful_widget(list, area, &mut state);
    super::register_rows(
        app,
        super::inner(area),
        0,
        state.offset(),
        count,
        Target::HistoryValue,
    );
}

/// The marked values of all devices, as "Device · key".
fn draw_marks(f: &mut Frame, area: Rect, app: &App) {
    let items = app.history_marks.iter().map(|m| {
        ListItem::new(Line::from(vec![
            Span::styled("● ", Color::Yellow),
            Span::raw(mark_label(app, m)),
        ]))
    });
    let title = format!(" Marked ({}) ", app.history_marks.len());
    f.render_widget(List::new(items).block(super::block(title, false)), area);
}

fn mark_label(app: &App, mark: &HistoryMark) -> String {
    format!("{} · {}", app.device_name(&mark.device_id), mark.key)
}

/// One graph per marked value, stacked, over the same time range. Values
/// without a graph (text, nothing yet) get a line each; the graphs share
/// the rest.
fn draw_marked_graphs(f: &mut Frame, area: Rect, app: &App) {
    let max_points = (area.width.saturating_sub(12) as usize * 2).max(2);
    let graphs: Vec<_> = app
        .history_marks
        .iter()
        .map(|mark| {
            let spec = app
                .nodes
                .get(&mark.device_id)
                .and_then(|n| n.recognition.model.as_ref())
                .and_then(|m| m.value(&mark.key))
                .cloned();
            let points = match (&mark.view.error, mark.view.loaded) {
                (None, true) => cached_chart_points(&mark.view, spec.as_ref(), max_points),
                _ => None,
            };
            (mark, spec, points)
        })
        .collect();
    let constraints = graphs.iter().map(|(_, _, points)| match points {
        Some(_) => Constraint::Fill(1),
        None => Constraint::Length(3),
    });
    let areas = Layout::vertical(constraints).split(area);
    for ((mark, spec, points), &area) in graphs.iter().zip(areas.iter()) {
        let title = format!(" {} ", mark_label(app, mark));
        let view = &mark.view;
        if let Some(points) = points {
            draw_chart(f, area, points, spec.as_ref(), &title);
            continue;
        }
        let text = if let Some(error) = &view.error {
            Span::styled(format!("History error: {error}"), Color::Red)
        } else if !view.loaded {
            Span::raw("Loading…").dim()
        } else {
            match view.rows.first().or(view.start.as_ref()) {
                Some(s) => Span::raw(format!(
                    "{}  (since {}; text values have no graph)",
                    s.value,
                    time(s.ts)
                )),
                None => Span::raw("No changes in this range. Try a longer one (-).").dim(),
            }
        };
        f.render_widget(
            Paragraph::new(Line::from(text)).block(super::block(title, false)),
            area,
        );
    }
}

/// The History screen's device list (`o`): pick a device of My devices to
/// show its values (marked values stay marked).
pub fn draw_devices(f: &mut Frame, app: &App, index: usize) {
    let devices = app.history_device_list();
    let height = (devices.len() as u16 + 2).min(f.area().height.saturating_sub(4));
    let [area] = Layout::vertical([Constraint::Length(height)])
        .flex(Flex::Center)
        .areas(f.area());
    let [area] = Layout::horizontal([Constraint::Length(50)])
        .flex(Flex::Center)
        .areas(area);
    f.render_widget(Clear, area);
    let items = devices.iter().map(|d| {
        let location = app
            .location_name(d.location.as_deref())
            .map(|l| format!("  {l}"))
            .unwrap_or_default();
        ListItem::new(Line::from(vec![
            Span::raw(d.display_name().to_string()),
            Span::raw(location).dim(),
        ]))
    });
    let list = List::new(items)
        .highlight_style(super::highlight(true))
        .block(super::block(" History of… (Enter, Esc) ".into(), true));
    let mut state = ListState::default().with_selected(Some(index));
    f.render_stateful_widget(list, area, &mut state);
    super::register_rows(
        app,
        super::inner(area),
        0,
        state.offset(),
        devices.len(),
        Target::HistoryDevice,
    );
}

/// ` Range  1h  2h  6h ... all `, each clickable; the current one highlighted.
fn draw_range_bar(f: &mut Frame, area: Rect, app: &App, view: &HistoryView) {
    let mut spans = vec![Span::raw(" Range ").dim()];
    let mut x = area.x + 7;
    for (i, (label, _)) in RANGES.iter().enumerate() {
        let text = format!(" {label} ");
        let width = text.len() as u16;
        let style = if i == view.range {
            Style::new().fg(Color::Black).bg(Color::Yellow).bold()
        } else {
            Style::new().fg(Color::Yellow)
        };
        if x + width <= area.right() {
            app.hit(Rect::new(x, area.y, width, 1), Target::HistoryRange(i));
        }
        spans.push(Span::styled(text, style));
        spans.push(Span::raw(" "));
        x += width + 1;
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// All values mixed: time, key, value.
fn draw_all_changes(
    f: &mut Frame,
    area: Rect,
    app: &App,
    view: &HistoryView,
    spec_of: &dyn Fn(&str) -> Option<ValueSpec>,
) {
    let key_width = view
        .rows
        .iter()
        .map(|s| s.key.len())
        .max()
        .unwrap_or(3)
        .clamp(3, 30) as u16;
    // Only the rows that fit are built: there can be many.
    let first = window(view, area);
    let rows = visible(view, area, first).iter().map(|s| {
        let (value, style) = typed(&s.value, spec_of(&s.key).as_ref());
        Row::new(vec![
            Cell::from(time(s.ts)).style(Style::new().dim()),
            Cell::from(s.key.clone()),
            Cell::from(value).style(style),
        ])
    });
    let focused = view.focus == HistoryPane::Changes;
    let shown = if view.total as usize > view.rows.len() {
        format!(", newest {HISTORY_ROWS} shown")
    } else {
        String::new()
    };
    let title = format!(" All values{shown} · pick a value for its graph ");
    let table = Table::new(
        rows,
        [
            Constraint::Length(19),
            Constraint::Length(key_width),
            Constraint::Fill(1),
        ],
    )
    .column_spacing(2)
    .header(Row::new(vec!["Time", "Key", "Value"]).style(Style::new().dim().underlined()))
    .row_highlight_style(super::highlight(focused))
    .block(super::block(title, focused));
    let mut state = TableState::default().with_selected(view.scroll.checked_sub(first));
    f.render_stateful_widget(table, area, &mut state);
    super::register_rows(
        app,
        super::inner(area),
        1,
        first,
        view.rows.len(),
        Target::HistoryChange,
    );
}

/// One value: time, value, and how long the value lasted.
fn draw_value_changes(
    f: &mut Frame,
    area: Rect,
    app: &App,
    view: &HistoryView,
    spec: Option<&ValueSpec>,
    title: String,
) {
    let now = now_ms();
    // Only the rows that fit are built: there can be 20 000.
    let first = window(view, area);
    let rows = visible(view, area, first).iter().enumerate().map(|(j, s)| {
        let i = first + j;
        let (value, style) = typed(&s.value, spec);
        // Rows are newest first: the value lasted until the next newer change.
        let lasted = match i.checked_sub(1).and_then(|j| view.rows.get(j)) {
            Some(newer) => duration(newer.ts - s.ts),
            None => format!("{} (now)", duration(now - s.ts)),
        };
        Row::new(vec![
            Cell::from(time(s.ts)).style(Style::new().dim()),
            Cell::from(value).style(style),
            Cell::from(lasted).style(Style::new().dim()),
        ])
    });
    let focused = view.focus == HistoryPane::Changes;
    let table = Table::new(
        rows,
        [
            Constraint::Length(19),
            Constraint::Fill(1),
            Constraint::Length(18),
        ],
    )
    .column_spacing(2)
    .header(Row::new(vec!["Time", "Value", "Lasted"]).style(Style::new().dim().underlined()))
    .row_highlight_style(super::highlight(focused))
    .block(super::block(title, focused));
    let mut state = TableState::default().with_selected(view.scroll.checked_sub(first));
    f.render_stateful_widget(table, area, &mut state);
    super::register_rows(
        app,
        super::inner(area),
        1,
        first,
        view.rows.len(),
        Target::HistoryChange,
    );
}

/// Rows of a changes table that fit in `area` (inside its border, below the
/// header).
fn table_height(area: Rect) -> usize {
    (area.height as usize).saturating_sub(3).max(1)
}

/// The first row to show in a changes table: the one shown before, moved
/// just enough to keep the selected row (`view.scroll`) in sight.
fn window(view: &HistoryView, area: Rect) -> usize {
    let height = table_height(area);
    let len = view.rows.len();
    let mut first = view.cache.offset.get().min(len.saturating_sub(height));
    if view.scroll < first {
        first = view.scroll;
    } else if view.scroll >= first + height {
        first = view.scroll + 1 - height;
    }
    view.cache.offset.set(first);
    first
}

/// The rows from `first` that fit in `area`.
fn visible(view: &HistoryView, area: Rect, first: usize) -> &[Sample] {
    let end = (first + table_height(area)).min(view.rows.len());
    &view.rows[first.min(end)..end]
}

/// [`chart_points`], worked out once per view, width and value model: the
/// screen is drawn several times a second, and there can be 20 000 changes.
fn cached_chart_points(
    view: &HistoryView,
    spec: Option<&ValueSpec>,
    max_points: usize,
) -> Option<Points> {
    let key = format!("{max_points}|{spec:?}");
    if let Some((cached, points)) = &*view.cache.chart.borrow()
        && *cached == key
    {
        return points.clone();
    }
    let points = chart_points(view, spec, max_points);
    *view.cache.chart.borrow_mut() = Some((key, points.clone()));
    points
}

/// A value typed by its model (with unit), or raw; red when it doesn't fit.
fn typed(value: &Value, spec: Option<&ValueSpec>) -> (String, Style) {
    match spec {
        Some(spec) => match spec.interpret(value) {
            Ok(v) => (spec.display(&v), Style::new().bold()),
            Err(e) => (format!("{value} ⚠ {e}"), Style::new().fg(Color::Red)),
        },
        None => (value.to_string(), Style::new()),
    }
}

/// Chart data: (seconds since `from_ts`, y), oldest first.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Points {
    data: Vec<(f64, f64)>,
    is_bool: bool,
    from_ts: i64,
    to_ts: i64,
}

/// The graph of the selected value over the view's time range, or `None` if
/// the value isn't a number or on/off, or there is nothing to draw.
/// More than `max_points` changes are thinned to the low and high of each
/// time slice, so short spikes stay visible.
fn chart_points(view: &HistoryView, spec: Option<&ValueSpec>, max_points: usize) -> Option<Points> {
    let is_bool = spec.is_some_and(|s| s.ty == ValueType::Bool);
    let y_of = |s: &Sample| -> Option<Option<f64>> {
        let v = match spec {
            Some(spec) => spec.interpret(&s.value).ok()?,
            None => s.value.clone(),
        };
        match v {
            Value::Number(n) => Some(Some(n)),
            Value::Bool(b) => Some(Some(f64::from(u8::from(b)))),
            Value::Null => Some(None),
            Value::Text(_) => None,
        }
    };
    let (from_ts, to_ts) = (view.from_ts, view.to_ts.max(view.from_ts + 1));

    // The value in effect when the range starts, then the changes in it.
    let mut ys: Vec<(i64, f64)> = Vec::new();
    if let Some(start) = &view.start
        && let Some(y) = y_of(start)?
    {
        ys.push((from_ts, y));
    }
    for s in view.rows.iter().rev() {
        if let Some(y) = y_of(s)? {
            ys.push((s.ts.max(from_ts), y));
        }
    }
    if ys.is_empty() {
        return None;
    }
    if ys.len() > max_points {
        ys = thin(&ys, from_ts, to_ts, max_points / 2);
    }

    let x = |ts: i64| (ts - from_ts) as f64 / 1000.0;
    let mut data = Vec::with_capacity(ys.len() * 2 + 1);
    for (i, &(ts, y)) in ys.iter().enumerate() {
        // Only changes are stored, so a value holds until the next change:
        // draw steps (a sloped line would show values that never occurred).
        if i > 0 {
            data.push((x(ts), ys[i - 1].1));
        }
        data.push((x(ts), y));
    }
    // The last value holds until the end of the range.
    let &(_, last_y) = ys.last()?;
    data.push((x(to_ts), last_y));
    Some(Points {
        data,
        is_bool,
        from_ts,
        to_ts,
    })
}

/// Keeps the lowest and highest point of each of `buckets` equal time slices.
fn thin(ys: &[(i64, f64)], from_ts: i64, to_ts: i64, buckets: usize) -> Vec<(i64, f64)> {
    let span = (to_ts - from_ts).max(1) as f64;
    let bucket_of = |ts: i64| (((ts - from_ts) as f64 / span) * buckets as f64) as usize;
    let mut out = Vec::new();
    let mut i = 0;
    while i < ys.len() {
        let b = bucket_of(ys[i].0);
        let mut j = i;
        let (mut lo, mut hi) = (i, i);
        while j < ys.len() && bucket_of(ys[j].0) == b {
            if ys[j].1 < ys[lo].1 {
                lo = j;
            }
            if ys[j].1 > ys[hi].1 {
                hi = j;
            }
            j += 1;
        }
        // Keep time order within the slice.
        out.push(ys[lo.min(hi)]);
        if lo != hi {
            out.push(ys[lo.max(hi)]);
        }
        i = j;
    }
    out
}

fn draw_chart(f: &mut Frame, area: Rect, points: &Points, spec: Option<&ValueSpec>, title: &str) {
    let span_ms = points.to_ts - points.from_ts;
    let fmt = if span_ms <= 24 * 3_600_000 {
        "%H:%M"
    } else if span_ms <= 3 * 24 * 3_600_000 {
        "%a %H:%M"
    } else {
        "%d.%m"
    };
    let at = |ts: i64| {
        DateTime::from_timestamp_millis(ts)
            .map(|t| t.with_timezone(&Local).format(fmt).to_string())
            .unwrap_or_default()
    };
    let x_labels: Vec<Span> = (0..=4)
        .map(|i| Span::raw(at(points.from_ts + span_ms * i / 4)))
        .collect();

    let (y_bounds, y_labels) = if points.is_bool {
        let label = |b: bool| {
            spec.map_or(if b { "true" } else { "false" }, |s| s.bool_label(b))
                .to_string()
        };
        (
            [-0.1, 1.1],
            vec![Span::raw(label(false)), Span::raw(label(true))],
        )
    } else {
        let (min, max) = points
            .data
            .iter()
            .fold((f64::MAX, f64::MIN), |(lo, hi), &(_, y)| {
                (lo.min(y), hi.max(y))
            });
        let pad = if max > min { (max - min) * 0.05 } else { 1.0 };
        let unit = spec
            .and_then(|s| s.unit.as_deref())
            .map(|u| format!(" {u}"))
            .unwrap_or_default();
        let label = |v: f64| {
            Span::raw(format!(
                "{}{unit}",
                Value::Number((v * 100.0).round() / 100.0)
            ))
        };
        // A flat line gets the padded bounds as labels, not the same number three times.
        let (lo, hi) = if max > min {
            (min, max)
        } else {
            (min - pad, max + pad)
        };
        (
            [min - pad, max + pad],
            vec![label(lo), label((lo + hi) / 2.0), label(hi)],
        )
    };

    let dataset = Dataset::default()
        .marker(Marker::Braille)
        .graph_type(GraphType::Line)
        .style(Style::new().fg(Color::Yellow))
        .data(&points.data);
    let chart = Chart::new(vec![dataset])
        .block(super::block(title.to_string(), false))
        .x_axis(
            Axis::default()
                .bounds([0.0, (span_ms as f64 / 1000.0).max(1.0)])
                .labels(x_labels)
                .style(Style::new().dim()),
        )
        .y_axis(
            Axis::default()
                .bounds(y_bounds)
                .labels(y_labels)
                .style(Style::new().dim()),
        );
    f.render_widget(chart, area);
}

fn time(ts: i64) -> String {
    DateTime::from_timestamp_millis(ts)
        .map(|t| {
            t.with_timezone(&Local)
                .format("%Y-%m-%d %H:%M:%S")
                .to_string()
        })
        .unwrap_or_default()
}

/// A duration in ms as e.g. `45s`, `12m 5s`, `3h 5m`, `2d 4h`.
pub(crate) fn duration(ms: i64) -> String {
    let s = ms.max(0) / 1000;
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m {}s", s / 60, s % 60),
        3600..86400 => format!("{}h {}m", s / 3600, s % 3600 / 60),
        _ => format!("{}d {}h", s / 86400, s % 86400 / 3600),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(ts: i64, value: Value) -> Sample {
        Sample {
            device_id: "d".into(),
            key: "k".into(),
            ts,
            value,
        }
    }

    /// A view of one value from 0 to 10 s, rows newest first.
    fn view(rows: Vec<Sample>, start: Option<Sample>) -> HistoryView {
        let mut v = HistoryView::new("d".into(), 0);
        v.rows = rows;
        v.start = start;
        v.from_ts = 0;
        v.to_ts = 10_000;
        v
    }

    #[test]
    fn many_changes_draw_only_what_fits() {
        let now = now_ms();
        let mut app = App::new(String::new());
        app.screen = crate::app::Screen::History;
        let mut v = HistoryView::new("d".into(), 0);
        v.keys = vec![crate::history::KeyStats {
            key: "k".into(),
            count: 20_000,
            last_ts: now,
        }];
        v.key_index = 1;
        // Newest first, one a second.
        v.rows = (0..20_000)
            .map(|i| sample(now - i * 1000, Value::Number((i % 7) as f64)))
            .collect();
        v.from_ts = now - 20_000_000;
        v.to_ts = now;
        v.total = 20_000;
        let (newest, oldest) = (v.rows[0].ts, v.rows[19_999].ts);
        app.history_view = Some(v);

        let screen = crate::testkit::render(&app, 120, 40);
        assert!(screen.contains("(20000)"), "{screen}");
        assert!(screen.contains(&time(newest)), "{screen}");
        assert!(screen.contains("(now)"), "{screen}");
        let view = app.history_view.as_ref().unwrap();
        assert!(view.cache.chart.borrow().is_some(), "the graph is kept");

        // The end of the list: the oldest change, which lasted a second.
        app.history_view.as_mut().unwrap().scroll = 19_999;
        let screen = crate::testkit::render(&app, 120, 40);
        let last = screen
            .lines()
            .find(|l| l.contains(&time(oldest)))
            .unwrap_or_else(|| panic!("{screen}"));
        assert!(last.contains("1s"), "{last}");
        assert!(!screen.contains(&time(newest)), "{screen}");

        // Drawing again is cheap; print what it costs, and what building
        // everything every time would cost, to compare.
        let frames = 20;
        let started = std::time::Instant::now();
        for _ in 0..frames {
            crate::testkit::render(&app, 120, 40);
        }
        let per_frame = started.elapsed() / frames;
        let view = app.history_view.as_ref().unwrap();
        let started = std::time::Instant::now();
        for _ in 0..frames {
            let _ = chart_points(view, None, 216);
            let rows: Vec<_> = view
                .rows
                .iter()
                .map(|s| (time(s.ts), typed(&s.value, None)))
                .collect();
            assert_eq!(rows.len(), 20_000);
        }
        let everything = started.elapsed() / frames;
        eprintln!("per frame: {per_frame:?}; building all rows and the graph: {everything:?}");
    }

    #[test]
    fn durations() {
        assert_eq!(duration(45_000), "45s");
        assert_eq!(duration(725_000), "12m 5s");
        assert_eq!(duration(3 * 3_600_000 + 300_000), "3h 5m");
        assert_eq!(duration(2 * 86_400_000 + 4 * 3_600_000), "2d 4h");
        assert_eq!(duration(-5), "0s");
    }

    #[test]
    fn numbers_start_with_the_value_before_the_range_and_hold_to_the_end() {
        let v = view(
            vec![
                sample(6000, Value::Number(22.0)),
                sample(2000, Value::Number(21.0)),
            ],
            Some(sample(-50_000, Value::Number(20.0))),
        );
        let p = chart_points(&v, None, 100).unwrap();
        assert_eq!(
            p.data,
            vec![
                (0.0, 20.0),
                (2.0, 20.0),
                (2.0, 21.0),
                (6.0, 21.0),
                (6.0, 22.0),
                (10.0, 22.0)
            ]
        );
        assert!(!p.is_bool);
    }

    #[test]
    fn on_off_values_are_steps() {
        let spec: ValueSpec = toml::from_str(
            "key = \"k\"\ntype = \"bool\"\ntrue_value = \"ON\"\nfalse_value = \"OFF\"\n",
        )
        .unwrap();
        let v = view(
            vec![
                sample(4000, Value::Text("OFF".into())),
                sample(1000, Value::Text("ON".into())),
            ],
            None,
        );
        let p = chart_points(&v, Some(&spec), 100).unwrap();
        assert!(p.is_bool);
        assert_eq!(
            p.data,
            vec![(1.0, 1.0), (4.0, 1.0), (4.0, 0.0), (10.0, 0.0)]
        );
    }

    #[test]
    fn only_the_value_before_the_range_gives_a_flat_line() {
        let v = view(vec![], Some(sample(-1, Value::Number(5.0))));
        let p = chart_points(&v, None, 100).unwrap();
        assert_eq!(p.data, vec![(0.0, 5.0), (10.0, 5.0)]);
        assert!(chart_points(&view(vec![], None), None, 100).is_none());
    }

    #[test]
    fn text_values_have_no_chart() {
        let v = view(vec![sample(1000, Value::Text("white".into()))], None);
        assert!(chart_points(&v, None, 100).is_none());
    }

    #[test]
    fn thinning_keeps_spikes() {
        // 1000 points of 1.0 with one spike of 50 and one dip of -7.
        let mut ys: Vec<(i64, f64)> = (0..1000).map(|i| (i * 10, 1.0)).collect();
        ys[500].1 = 50.0;
        ys[700].1 = -7.0;
        let thinned = thin(&ys, 0, 10_000, 20);
        assert!(thinned.len() <= 40, "{}", thinned.len());
        assert!(thinned.iter().any(|&(_, y)| y == 50.0));
        assert!(thinned.iter().any(|&(_, y)| y == -7.0));
        assert!(
            thinned.windows(2).all(|w| w[0].0 <= w[1].0),
            "time order kept"
        );
    }
}

#[cfg(test)]
mod marked_tests {
    use crossterm::event::KeyCode;

    use crate::app::Screen;
    use crate::protocol::Request;
    use crate::testkit::Harness;

    #[test]
    fn values_of_several_devices_are_graphed_together() {
        let mut t = Harness::with_history();
        for (topic, name) in [("home/a/temp", "Alpha"), ("home/b/power", "Beta")] {
            t.message(topic, b"1");
            let id = format!("plain:{}", topic.rsplit_once('/').unwrap().0);
            t.hub
                .request(Request::AddDevice {
                    id,
                    name: name.into(),
                    location: None,
                })
                .unwrap();
            t.pump();
        }
        t.message("home/a/temp", b"21.5");
        t.message("home/a/temp", b"22");
        t.message("home/a/mode", b"eco");
        t.message("home/b/power", b"40");
        t.app.screen = Screen::MyDevices;
        t.app.open_history_for("plain:home/a", Some("temp"));
        t.pump();
        // Mark temp of Alpha (and mode, a text value).
        t.key(KeyCode::Tab); // back to the values
        t.key(KeyCode::Char(' '));
        t.key(KeyCode::Up);
        t.key(KeyCode::Char(' '));
        assert_eq!(t.app.history_marks.len(), 2);
        // Switch to Beta with o and mark its power.
        t.key(KeyCode::Char('o'));
        assert!(t.render(120, 40).contains("History of…"));
        t.key(KeyCode::Down);
        t.key(KeyCode::Enter);
        assert_eq!(
            t.app.history_view.as_ref().unwrap().device_id,
            "plain:home/b"
        );
        t.key(KeyCode::Down);
        t.key(KeyCode::Char(' '));
        let screen = t.render(120, 40);
        assert!(screen.contains("Marked (3)"), "{screen}");
        assert!(screen.contains(" Alpha · temp "), "{screen}");
        assert!(screen.contains(" Beta · power "), "{screen}");
        assert!(screen.contains("eco  (since"), "text values: {screen}");
        assert!(screen.contains("22"), "{screen}");
        // Space again unmarks; x clears.
        t.key(KeyCode::Char(' '));
        assert_eq!(t.app.history_marks.len(), 2);
        t.key(KeyCode::Char('x'));
        assert!(t.app.history_marks.is_empty());
        assert!(!t.render(120, 40).contains("Marked"));
    }
}
