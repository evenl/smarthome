use chrono::{DateTime, Local};
use ratatui::Frame;
use ratatui::layout::{Constraint, Flex, Layout, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Cell, Clear, List, ListItem, ListState, Paragraph, Row, Table, TableState};

use crate::app::{App, CONFIG_MENU, FilterRow, Target};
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
        "↑↓ · d/D dismiss · z snooze 1h · f filter · Tab".to_string()
    } else if app.notification_order().is_empty() {
        format!("↑↓ move · Enter select · 1-{n} · f filter · q quit")
    } else {
        format!("↑↓ · Enter · 1-{n} · Tab notes · f filter · q quit")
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
    let block = super::block(
        format!(" Notifications ({}) · {} ", order.len(), filter_label(app)),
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
/// What the notifications panel shows, e.g. `error, warn, info` or
/// `all levels · 1 source hidden`.
fn filter_label(app: &App) -> String {
    let levels = app.shown_levels();
    let mut label = match levels.len() {
        0 => "no levels".to_string(),
        n if n == Level::ALL.len() => "all levels".to_string(),
        _ => levels
            .iter()
            .map(|l| l.name())
            .collect::<Vec<_>>()
            .join(", "),
    };
    match app.ui_state.hidden_sources.len() {
        0 => {}
        1 => label.push_str(" · 1 source hidden"),
        n => label.push_str(&format!(" · {n} sources hidden")),
    }
    label
}

/// The popup choosing which notifications are shown: a box per level and
/// per kind of source, with how many notifications each has.
pub fn draw_filter(f: &mut Frame, app: &App, index: usize) {
    let rows = app.filter_rows();
    let height = (rows.len() as u16 + 2).min(f.area().height);
    let [area] = Layout::vertical([Constraint::Length(height)])
        .flex(Flex::Center)
        .areas(f.area());
    let [area] = Layout::horizontal([Constraint::Length(44)])
        .flex(Flex::Center)
        .areas(area);
    let first_source = rows.iter().position(|r| matches!(r, FilterRow::Source(_)));
    let table_rows: Vec<Row> = rows
        .iter()
        .enumerate()
        .map(|(i, row)| {
            let mark = if app.filter_shows(row) { "[x]" } else { "[ ]" };
            let (group, name) = match row {
                FilterRow::Level(l) => (if i == 0 { "Level" } else { "" }, level_cell(*l)),
                FilterRow::Source(s) => (
                    if Some(i) == first_source {
                        "Source"
                    } else {
                        ""
                    },
                    Cell::from(s.clone()),
                ),
            };
            Row::new(vec![
                Cell::from(group).dim(),
                Cell::from(mark),
                name,
                Cell::from(format!("{:>6}", app.filter_count(row))).dim(),
            ])
        })
        .collect();
    let widths = [
        Constraint::Length(6),
        Constraint::Length(3),
        Constraint::Fill(1),
        Constraint::Length(6),
    ];
    let count = table_rows.len();
    let table = Table::new(table_rows, widths)
        .column_spacing(1)
        .row_highlight_style(super::highlight(true))
        .block(super::block(
            " Show · Space toggle · a all · Esc ".into(),
            true,
        ));
    let mut state = TableState::default().with_selected(Some(index));
    f.render_widget(Clear, area);
    f.render_stateful_widget(table, area, &mut state);
    super::register_rows(
        app,
        super::inner(area),
        0,
        state.offset(),
        count,
        Target::FilterRow,
    );
}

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
    fn the_filter_chooses_what_is_shown() {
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
        assert!(
            menu.contains("Notifications (1) · error, warn, info"),
            "{menu}"
        );
        assert!(menu.contains("WARN  Automation"), "{menu}");
        assert!(!menu.contains("Opened fired"), "debug isn't shown: {menu}");
        // f opens the filter: the levels, then the sources.
        t.key(KeyCode::Char('f'));
        let screen = t.render(120, 40);
        assert!(screen.contains("[x] WARN"), "{screen}");
        assert!(screen.contains("[ ] DEBUG"), "{screen}");
        assert!(screen.contains("Source [x] Automation"), "{screen}");
        // 4 ticks debug; Space on warn unticks it.
        t.key(KeyCode::Char('4'));
        t.key(KeyCode::Up);
        t.key(KeyCode::Up);
        t.key(KeyCode::Char(' '));
        let shown = t.app.shown_levels();
        assert!(shown.contains(&Level::Debug) && !shown.contains(&Level::Warn));
        t.key(KeyCode::Esc);
        assert_eq!(t.app.notification_filter, None);
        let menu = t.render(120, 40);
        assert!(menu.contains("· error, info, debug "), "{menu}");
        assert!(menu.contains("DEBUG Automation"), "{menu}");
        assert!(!menu.contains("WARN  Automation"), "{menu}");
        // Hiding the source hides them all.
        t.key(KeyCode::Char('f'));
        t.key(KeyCode::End);
        t.app.notification_filter = Some(t.app.filter_rows().len() - 1);
        t.key(KeyCode::Char(' '));
        t.key(KeyCode::Esc);
        assert!(t.app.notification_order().is_empty());
        assert!(t.render(120, 40).contains("1 source hidden"));
        // a shows everything again.
        t.key(KeyCode::Char('f'));
        t.key(KeyCode::Char('a'));
        t.key(KeyCode::Esc);
        assert!(t.render(120, 40).contains("· all levels "));
        // D dismisses only those shown: not the warning.
        t.key(KeyCode::Char('f'));
        t.key(KeyCode::Char('2'));
        t.key(KeyCode::Esc);
        t.key(KeyCode::Tab);
        t.key(KeyCode::Char('D'));
        t.pump();
        assert!(t.app.notification_order().is_empty());
        assert_eq!(t.app.notifications.len(), 1, "the warning stays");
        assert_eq!(t.app.notifications[0].level, Level::Warn);
    }

    #[test]
    fn the_filter_is_remembered() {
        let dir = std::env::temp_dir().join(format!("smarthome-filter-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tui_state.toml");
        let mut t = Harness::new();
        t.app.ui_state_path = Some(path.clone());
        t.key(KeyCode::Char('f'));
        t.key(KeyCode::Char('3')); // info off
        let state = crate::app::UiState::load(&path);
        assert_eq!(
            state.notification_levels,
            Some([Level::Error, Level::Warn].into_iter().collect())
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
