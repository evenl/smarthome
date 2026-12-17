use chrono::{DateTime, Local};
use ratatui::Frame;
use ratatui::layout::{Constraint, Flex, Layout, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Cell, List, ListItem, ListState, Paragraph, Row, Table, TableState};

use crate::app::{App, CONFIG_MENU, Target};
use crate::log::Level;

/// Most notifications shown at once (the list scrolls).
const MAX_NOTIFICATION_ROWS: u16 = 10;

pub fn draw(f: &mut Frame, area: Rect, app: &App) {
    let menu = app.menu();
    let height = menu.len() as u16 + 7;
    let rows = (app.notification_order().len() as u16).clamp(1, MAX_NOTIFICATION_ROWS);
    let [menu_area, _, notes_area] = Layout::vertical([
        Constraint::Length(height),
        Constraint::Length(1),
        Constraint::Length(rows + 2),
    ])
    .flex(Flex::Center)
    .areas(area);
    let [area] = Layout::horizontal([Constraint::Length(50)])
        .flex(Flex::Center)
        .areas(menu_area);
    let [notes_area] = Layout::horizontal([Constraint::Max(100)])
        .flex(Flex::Center)
        .areas(notes_area);
    draw_notifications(f, notes_area, app);

    let outer = super::block(" Smarthome ".into(), !app.notifications_focused);
    let inner = outer.inner(area);
    f.render_widget(outer, area);

    let [list_area, _, info, help] = Layout::vertical([
        Constraint::Length(menu.len() as u16),
        Constraint::Length(1),
        Constraint::Length(2),
        Constraint::Length(1),
    ])
    .areas(inner);

    let items = menu
        .iter()
        .enumerate()
        .map(|(i, (label, _))| ListItem::new(format!("{}. {label}", i + 1)));
    let list = List::new(items)
        .highlight_style(super::highlight(!app.notifications_focused))
        .highlight_symbol("> ");
    let mut state = ListState::default().with_selected(Some(app.menu_index));
    f.render_stateful_widget(list, list_area, &mut state);
    super::register_rows(app, list_area, 0, state.offset(), menu.len(), Target::Menu);

    let info_lines = vec![
        Line::from(format!("Daemon: {}", app.daemon_label)).dim(),
        Line::from(format!(
            "Sources: {}",
            app.sources
                .iter()
                .map(|s| format!("{} {}", s.name, s.address))
                .collect::<Vec<_>>()
                .join(", ")
        ))
        .dim(),
    ];
    f.render_widget(Paragraph::new(info_lines), info);
    let n = menu.len();
    let keys = if app.notifications_focused {
        "↑↓ · d/D dismiss · z snooze 1h · l level · Tab".to_string()
    } else if app.notification_order().is_empty() {
        format!("↑↓ move · Enter select · 1-{n} · l level · q quit")
    } else {
        format!("↑↓ · Enter · 1-{n} · Tab notes · l level · q quit")
    };
    super::help(f, help, &keys);
}

/// The Configuration menu: the screens for setting up devices.
pub fn draw_config(f: &mut Frame, area: Rect, app: &App) {
    let [area] = Layout::vertical([Constraint::Length(CONFIG_MENU.len() as u16 + 4)])
        .flex(Flex::Center)
        .areas(area);
    let [area] = Layout::horizontal([Constraint::Length(50)])
        .flex(Flex::Center)
        .areas(area);
    let outer = super::block(" Configuration ".into(), true);
    let inner = outer.inner(area);
    f.render_widget(outer, area);
    let [list_area, _, help] = Layout::vertical([
        Constraint::Length(CONFIG_MENU.len() as u16),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(inner);
    let items = CONFIG_MENU
        .iter()
        .enumerate()
        .map(|(i, item)| ListItem::new(format!("{}. {}", i + 1, item.label)));
    let list = List::new(items)
        .highlight_style(super::highlight(true))
        .highlight_symbol("> ");
    let mut state = ListState::default().with_selected(Some(app.config_index));
    f.render_stateful_widget(list, list_area, &mut state);
    super::register_rows(
        app,
        list_area,
        0,
        state.offset(),
        CONFIG_MENU.len(),
        Target::ConfigMenu,
    );
    super::help(f, help, "↑↓ move · Enter select · 1-3 · Esc menu · q quit");
}

/// The notifications, newest first.
fn draw_notifications(f: &mut Frame, area: Rect, app: &App) {
    let order = app.notification_order();
    let level = match app.notification_level {
        Level::Error => "errors".to_string(),
        Level::Trace => "all levels".to_string(),
        l => format!("{} and up", l.name()),
    };
    let block = super::block(
        format!(" Notifications ({}) · {level} ", order.len()),
        app.notifications_focused,
    );
    if order.is_empty() {
        f.render_widget(Paragraph::new("No notifications").dim().block(block), area);
        return;
    }
    let rows = order.iter().map(|n| {
        Row::new(vec![
            // Over (e.g. the rule turned off): kept as a log entry, with
            // when it ended, e.g. "14:03→14:10".
            match n.ended {
                Some(t) => Cell::from(format!("{}→{}", when(n.created), when(t))).dim(),
                None => Cell::from(when(n.created)).dim(),
            },
            level_cell(n.level),
            Cell::from(n.source.clone()).dim(),
            match n.ended {
                Some(_) => Cell::from(Span::raw(n.text.clone()).dark_gray()),
                None => Cell::from(n.text.clone()),
            },
        ])
    });
    // Wide enough for the sources, e.g. "Automation · Hall/Motion".
    let source_width = order
        .iter()
        .map(|n| n.source.chars().count())
        .max()
        .unwrap_or(0)
        .clamp(15, 40) as u16;
    let widths = [
        Constraint::Length(11),
        Constraint::Length(5),
        Constraint::Length(source_width),
        Constraint::Fill(1),
    ];
    let table = Table::new(rows, widths)
        .column_spacing(1)
        .row_highlight_style(super::highlight(app.notifications_focused))
        .block(block);
    let selected = app.notifications_focused.then_some(app.notifications_index);
    let mut state = TableState::default().with_selected(selected);
    f.render_stateful_widget(table, area, &mut state);
    super::register_rows(
        app,
        super::inner(area),
        0,
        state.offset(),
        order.len(),
        Target::Notification,
    );
}

/// A notification's level, coloured: ERROR red, WARN yellow, and the
/// detail levels grey.
fn level_cell(level: Level) -> Cell<'static> {
    let style = match level {
        Level::Error => Style::new().fg(Color::Red).bold(),
        Level::Warn => Style::new().fg(Color::Yellow),
        Level::Info => Style::new().fg(Color::Cyan),
        Level::Debug => Style::new().fg(Color::Gray),
        Level::Trace => Style::new().fg(Color::DarkGray),
    };
    Cell::from(level.name().to_uppercase()).style(style)
}

/// "14:03" today, else "Dec 11 14:03".
pub(super) fn when(ts: i64) -> String {
    let Some(t) = DateTime::from_timestamp_millis(ts) else {
        return String::new();
    };
    let t = t.with_timezone(&Local);
    if t.date_naive() == Local::now().date_naive() {
        t.format("%H:%M").to_string()
    } else {
        t.format("%b %d %H:%M").to_string()
    }
}

#[cfg(test)]
mod tests {
    use crossterm::event::KeyCode;

    use crate::automation::RuleSet;
    use crate::config::LogConfig;
    use crate::log::Level;
    use crate::testkit::Harness;

    #[test]
    fn l_changes_the_levels_shown() {
        let mut t = Harness::new();
        // Debug entries, but no file.
        let config = LogConfig {
            file: "".into(),
            ..LogConfig::default()
        };
        t.hub.use_log(&config, std::path::Path::new("."));
        t.message("home/a/contact", b"false");
        t.hub.use_rules(
            RuleSet::compile(
                r#"trigger("Opened", #{ inputs: #{ c: value("plain:home/a", "contact") },
                                       notify: "Opened", level: "warn" });"#,
            )
            .unwrap(),
        );
        t.message("home/a/contact", b"true");
        t.pump();
        let menu = t.render(120, 40);
        assert!(menu.contains("Notifications (1) · info and up"), "{menu}");
        assert!(menu.contains("WARN  Automation"), "{menu}");
        assert!(!menu.contains("Opened fired"), "debug isn't shown: {menu}");
        t.key(KeyCode::Char('l'));
        assert_eq!(t.app.notification_level, Level::Debug);
        let menu = t.render(120, 40);
        assert!(menu.contains("· debug and up"), "{menu}");
        assert!(menu.contains("DEBUG Automation"), "{menu}");
        assert!(menu.contains("Opened fired"), "{menu}");
        // D dismisses only those shown.
        t.key(KeyCode::Char('l'));
        t.key(KeyCode::Char('l'));
        assert_eq!(t.app.notification_level, Level::Error);
        t.key(KeyCode::Char('l'));
        t.key(KeyCode::Char('l'));
        assert_eq!(t.app.notification_level, Level::Info);
        t.key(KeyCode::Tab);
        t.key(KeyCode::Char('D'));
        t.pump();
        assert!(t.app.notification_order().is_empty());
        assert!(!t.app.notifications.is_empty(), "the debug ones stay");
    }
}
