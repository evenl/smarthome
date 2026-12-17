use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style};
use ratatui::widgets::{List, ListItem, ListState};

use crate::app::{App, Pane, Target};

pub fn draw(f: &mut Frame, area: Rect, app: &App) {
    let [top, help] = Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(area);
    let [lists, details] =
        Layout::horizontal([Constraint::Percentage(40), Constraint::Percentage(60)]).areas(top);
    let [avail_area, mine_area] =
        Layout::vertical([Constraint::Percentage(60), Constraint::Percentage(40)]).areas(lists);

    // Available
    let available = app.available();
    let mut title = format!(" Available ({}) ", available.len());
    if app.filtering || !app.filter.is_empty() {
        title.push_str(&format!(
            "filter: {}{} ",
            app.filter,
            if app.filtering { "_" } else { "" }
        ));
    }
    let items = available
        .iter()
        .map(|n| ListItem::new(super::device_line(Some(n), &n.name, n.protocol)));
    let focused = app.focus == Pane::Available;
    let list = List::new(items)
        .block(super::block(title, focused))
        .highlight_style(super::highlight(focused));
    let mut state =
        ListState::default().with_selected((!available.is_empty()).then_some(app.avail_index));
    f.render_stateful_widget(list, avail_area, &mut state);
    super::register_rows(
        app,
        super::inner(avail_area),
        0,
        state.offset(),
        available.len(),
        Target::Available,
    );

    // My devices
    let items = app.selected.iter().map(|d| {
        let node = app.nodes.get(&d.id);
        let dim = node.is_none_or(|n| n.online == Some(false));
        let line = super::device_line(node, d.display_name(), d.protocol);
        let item = ListItem::new(line);
        if dim {
            item.style(Style::new().fg(Color::DarkGray))
        } else {
            item
        }
    });
    let focused = app.focus == Pane::Mine;
    let list = List::new(items)
        .block(super::block(
            format!(" My devices ({}) ", app.selected.len()),
            focused,
        ))
        .highlight_style(super::highlight(focused));
    let mut state =
        ListState::default().with_selected((!app.selected.is_empty()).then_some(app.mine_index));
    f.render_stateful_widget(list, mine_area, &mut state);
    super::register_rows(
        app,
        super::inner(mine_area),
        0,
        state.offset(),
        app.selected.len(),
        Target::Mine,
    );

    let (node, saved) = app.highlighted();
    super::details(f, details, app, node, saved);

    let text = if app.filtering {
        "Type to filter · Enter keep filter · Esc clear filter"
    } else {
        match app.focus {
            Pane::Available => {
                "Tab switch list · ↑↓ move · a/Enter add · / filter · Esc menu · q quit"
            }
            Pane::Mine => {
                "Tab switch list · ↑↓ move · r rename · l location · d/Del remove · Esc menu · q quit"
            }
        }
    };
    super::help(f, help, text);
}
