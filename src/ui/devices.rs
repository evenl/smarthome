//! The My devices screen: a sortable table of the devices, and the details
//! of the selected one.

use ratatui::Frame;
use ratatui::layout::{Constraint, Flex, Layout, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::Span;
use ratatui::widgets::{Block, Cell, Paragraph, Row, Table, TableState};

use crate::app::{App, SortColumn, Target};
use crate::catalog::DeviceKind;

const COLUMN_SPACING: u16 = 1;

pub fn draw(f: &mut Frame, area: Rect, app: &App) {
    let [top, help] = Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(area);
    let [list_area, details] =
        Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)]).areas(top);
    let block = super::block(format!(" My devices ({}) ", app.selected.len()), true);

    if app.selected.is_empty() {
        let text = Paragraph::new("No devices yet. Add some in Available devices.")
            .dim()
            .block(block);
        f.render_widget(text, list_area);
    } else {
        draw_table(f, list_area, app, block);
    }

    let (node, saved) = app.highlighted();
    super::details(f, details, app, node, saved);
    super::help(
        f,
        help,
        "↑↓ · s/S sort · r/Enter rename · l location · h history · c control · M add to model · Tab values · d remove · Esc",
    );
}

/// Setting the selected device's values by hand: the values that can be
/// set, with their current value, over the screen.
pub fn draw_control(f: &mut Frame, app: &App) {
    let Some(control) = &app.device_control else {
        return;
    };
    let values = app.settable_values(&control.device_id);
    let node = app.nodes.get(&control.device_id);
    let name = app
        .selected
        .iter()
        .find(|d| d.id == control.device_id)
        .map_or(control.device_id.clone(), |d| d.display_name().to_string());
    let key_width = values
        .iter()
        .map(|v| v.key.chars().count())
        .max()
        .unwrap_or(0);
    let rows: Vec<Row> = values
        .iter()
        .enumerate()
        .map(|(i, spec)| {
            let current = node
                .and_then(|n| n.properties.get(&spec.key))
                .map_or("–".to_string(), |p| p.value.to_string());
            let value = match &control.input {
                Some(input) if i == control.index => {
                    let shown = if spec.values.is_some() {
                        format!("◀ {input} ▶")
                    } else {
                        format!("{input}_")
                    };
                    Span::styled(shown, Color::Yellow)
                }
                _ => Span::styled(current, Color::Cyan),
            };
            let kind = match (&spec.values, spec.min, spec.max) {
                (Some(v), _, _) => v.join(" / "),
                (None, Some(min), Some(max)) => format!("{min} – {max}"),
                _ => String::new(),
            };
            Row::new(vec![
                Cell::from(spec.key.clone()),
                Cell::from(value),
                Cell::from(Span::raw(kind).dark_gray()),
            ])
        })
        .collect();
    let help = if control.input.is_some() {
        "Enter send · Esc cancel"
    } else {
        "↑↓ · Enter toggle/set · Esc close"
    };
    let width = (f.area().width.saturating_sub(4)).min(70);
    let height = values.len() as u16 + 4;
    let [area] = Layout::vertical([Constraint::Length(height)])
        .flex(Flex::Center)
        .areas(f.area());
    let [area] = Layout::horizontal([Constraint::Length(width)])
        .flex(Flex::Center)
        .areas(area);
    f.render_widget(ratatui::widgets::Clear, area);
    let block = super::block(format!(" Control {name} "), true);
    let inner = block.inner(area);
    f.render_widget(block, area);
    let [table_area, _, help_area] = Layout::vertical([
        Constraint::Min(0),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(inner);
    let table = Table::new(
        rows,
        [
            Constraint::Length(key_width as u16 + 2),
            Constraint::Length(20),
            Constraint::Fill(1),
        ],
    )
    .row_highlight_style(super::highlight(true));
    let mut state = TableState::default().with_selected(Some(control.index));
    f.render_stateful_widget(table, table_area, &mut state);
    f.render_widget(Paragraph::new(help).dim(), help_area);
}

fn draw_table(f: &mut Frame, area: Rect, app: &App, block: Block<'static>) {
    let inner = block.inner(area);
    // Status dot, then the sortable columns.
    let widths = [
        Constraint::Length(1),
        Constraint::Fill(3),
        Constraint::Fill(2),
        Constraint::Length(8),
        Constraint::Fill(2),
    ];

    let sort = app.devices_sort;
    let mut header = vec![Cell::from("")];
    for column in SortColumn::ALL {
        let label = if column == sort.column {
            let arrow = if sort.ascending { "▲" } else { "▼" };
            Span::styled(
                format!("{} {arrow}", column.label()),
                Style::new().fg(Color::Cyan).bold(),
            )
        } else {
            Span::raw(column.label())
        };
        header.push(Cell::from(label));
    }

    let rows = app.device_order().into_iter().map(|i| {
        let d = &app.selected[i];
        let node = app.nodes.get(&d.id);
        let kind = node
            .map(|n| n.recognition.kind)
            .filter(|k| *k != DeviceKind::Unknown);
        let vendor = node
            .and_then(|n| n.info.get("vendor"))
            .cloned()
            .unwrap_or_default();
        let row = Row::new(vec![
            Cell::from(super::status_icon(node)),
            Cell::from(d.display_name().to_string()),
            Cell::from(
                app.location_name(d.location.as_deref())
                    .unwrap_or_default()
                    .to_string(),
            )
            .style(Style::new().fg(Color::Cyan)),
            Cell::from(kind.map_or("?", |k| k.tag())).style(Style::new().fg(Color::Yellow)),
            Cell::from(vendor).style(Style::new().dim()),
        ]);
        if node.is_none_or(|n| n.online == Some(false)) {
            row.style(Style::new().fg(Color::DarkGray))
        } else {
            row
        }
    });

    let table = Table::new(rows, widths)
        .column_spacing(COLUMN_SPACING)
        .flex(Flex::Start)
        .header(Row::new(header).style(Style::new().underlined()))
        .row_highlight_style(super::highlight(true))
        .block(block);
    let mut state = TableState::default().with_selected(Some(app.devices_index));
    f.render_stateful_widget(table, area, &mut state);

    // Clicking a header sorts by it; rows start below the header.
    let columns = Layout::horizontal(widths)
        .spacing(COLUMN_SPACING)
        .flex(Flex::Start)
        .split(Rect { height: 1, ..inner });
    for (column, cell) in SortColumn::ALL.into_iter().zip(columns.iter().skip(1)) {
        app.hit(*cell, Target::DeviceColumn(column));
    }
    super::register_rows(
        app,
        inner,
        1,
        state.offset(),
        app.selected.len(),
        Target::Device,
    );
}

#[cfg(test)]
mod tests {
    use crossterm::event::KeyCode;

    use crate::app::Screen;
    use crate::automation::RuleSet;
    use crate::protocol::Request;
    use crate::source::SourceCommand;
    use crate::testkit::Harness;

    /// A Philips lamp (state and brightness can be set) and motion sensor,
    /// in My devices as Hall/Lamp and Hall/Motion.
    fn lamp() -> Harness {
        let mut t = Harness::new();
        t.message(
            "zigbee2mqtt/bridge/devices",
            br#"[{"type":"Router","friendly_name":"hall_lamp",
                  "definition":{"vendor":"Philips","model":"8718696449691"}},
                 {"type":"EndDevice","friendly_name":"hall_pir",
                  "definition":{"vendor":"Philips","model":"9290012607"}}]"#,
        );
        t.message(
            "zigbee2mqtt/hall_lamp",
            br#"{"state":"OFF","brightness":10}"#,
        );
        t.message("zigbee2mqtt/hall_pir", br#"{"occupancy":false}"#);
        t.hub
            .request(Request::AddLocation {
                id: None,
                name: "Hall".into(),
                device: None,
            })
            .unwrap();
        for (id, name) in [("z2m:hall_lamp", "Lamp"), ("z2m:hall_pir", "Motion")] {
            t.hub
                .request(Request::AddDevice {
                    id: id.into(),
                    name: name.into(),
                    location: Some("Hall".into()),
                })
                .unwrap();
        }
        t.pump();
        t
    }

    fn published(t: &mut Harness) -> Vec<(String, String)> {
        t.hub
            .take_commands()
            .into_iter()
            .map(|(_, c)| {
                let SourceCommand::Publish { topic, payload } = c;
                (topic, String::from_utf8(payload).unwrap())
            })
            .collect()
    }

    #[test]
    fn tab_scrolls_the_values() {
        let mut t = lamp();
        t.message(
            "zigbee2mqtt/hall_lamp",
            br#"{"effect_speed":4,"zz_last":"x"}"#,
        );
        t.app.screen = Screen::MyDevices;
        t.app.devices_index = t
            .app
            .device_order()
            .iter()
            .position(|&i| t.app.selected[i].id == "z2m:hall_lamp")
            .unwrap();
        let rows = t.app.detail_rows();
        let heading = rows.iter().position(Option::is_none).unwrap();
        let n = rows.len();
        // Too short for all values: the title says which are shown.
        let screen = t.render(150, 21);
        assert!(screen.contains(&format!(" of {n}) ")), "{screen}");
        assert!(screen.contains("Tab to scroll"), "{screen}");
        assert!(!screen.contains("zz_last"), "{screen}");
        t.key(KeyCode::Tab);
        assert!(t.app.values_focused);
        assert_eq!(t.app.values_index, 0);
        // Down moves past the "not in model" heading row.
        t.app.values_index = heading - 1;
        t.key(KeyCode::Down);
        assert_eq!(t.app.values_index, heading + 1);
        t.key(KeyCode::Up);
        assert_eq!(t.app.values_index, heading - 1);
        // End scrolls to the last value.
        t.key(KeyCode::End);
        assert_eq!(t.app.values_index, n - 1);
        let screen = t.render(150, 21);
        assert!(screen.contains("zz_last"), "{screen}");
        assert!(screen.contains(&format!("–{n} of {n}) ")), "{screen}");
        assert!(screen.contains("Enter/h graph"), "{screen}");
        // The list keys are the Values box's now; Tab gives them back.
        let device = t.app.devices_index;
        t.key(KeyCode::Down);
        assert_eq!(t.app.devices_index, device);
        t.key(KeyCode::Tab);
        assert!(!t.app.values_focused);
        // Another device starts at the top.
        t.key(KeyCode::Down);
        t.key(KeyCode::Up);
        assert_eq!(t.app.values_index, 0);
        assert!(!t.render(150, 21).contains("zz_last"));
    }

    #[test]
    fn m_adds_what_the_model_lacks() {
        let mut t = lamp();
        let dir = std::env::temp_dir().join(format!("smarthome-m-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("catalog.toml");
        let _ = std::fs::remove_file(&path);
        t.hub.use_catalog_file(path.clone());
        t.message("zigbee2mqtt/hall_lamp", br#"{"effect_speed":4}"#);
        t.app.screen = Screen::MyDevices;
        t.app.devices_index = t
            .app
            .device_order()
            .iter()
            .position(|&i| t.app.selected[i].id == "z2m:hall_lamp")
            .unwrap();
        // Also from the Values box.
        t.key(KeyCode::Tab);
        assert!(t.app.values_focused);
        t.key(KeyCode::Char('M'));
        t.pump();
        let notice = t.app.notice.clone().unwrap_or_default();
        assert!(
            notice.starts_with("Added 1 value to the model of Philips 8718696449691")
                && notice.ends_with(": effect_speed"),
            "{notice}"
        );
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("effect_speed")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn values_not_recorded_are_marked() {
        let mut t = lamp();
        t.message(
            "zigbee2mqtt/hall_lamp",
            br#"{"brightness":20,"linkquality":90,"effect_speed":4}"#,
        );
        t.app.screen = Screen::MyDevices;
        t.app.devices_index = t
            .app
            .device_order()
            .iter()
            .position(|&i| t.app.selected[i].id == "z2m:hall_lamp")
            .unwrap();
        let screen = t.render(140, 40);
        let line = |key: &str| {
            screen
                .lines()
                .find(|l| l.contains(&format!("│{key} ")) || l.contains(&format!(" {key} ")))
                .unwrap_or_default()
                .to_string()
        };
        assert!(screen.contains("⊘ not in history"), "{screen}");
        // history = false in the model, and not in the model: not recorded.
        assert!(line("linkquality").contains('⊘'), "{screen}");
        assert!(line("effect_speed").contains('⊘'), "{screen}");
        assert!(!line("brightness").contains('⊘'), "{screen}");

        // Its graph says why there are no new values.
        t.app.history_backend = Some("memory".into());
        t.app
            .open_history_for("z2m:hall_lamp", Some("effect_speed"));
        assert_eq!(
            t.app.notice.as_deref(),
            Some("effect_speed isn't in the model of Philips 8718696449691, so it isn't recorded")
        );
    }

    #[test]
    fn devices_can_be_set_by_hand() {
        let mut t = lamp();
        t.app.screen = Screen::MyDevices;
        t.app.devices_index = t
            .app
            .device_order()
            .iter()
            .position(|&i| t.app.selected[i].id == "z2m:hall_lamp")
            .unwrap();
        t.key(KeyCode::Char('c'));
        let screen = t.render(120, 30);
        assert!(screen.contains("Control Lamp"), "{screen}");
        assert!(screen.contains("brightness"), "{screen}");
        // Enter on state switches it.
        t.key(KeyCode::Enter);
        t.pump();
        assert_eq!(
            published(&mut t),
            [(
                "zigbee2mqtt/hall_lamp/set".into(),
                r#"{"state":"ON"}"#.into()
            )]
        );
        assert_eq!(
            t.app.notice.as_deref(),
            Some("Sent state = ON to Hall/Lamp")
        );
        // A number is typed.
        t.key(KeyCode::Down);
        t.key(KeyCode::Enter);
        t.clear_input();
        t.type_text("200");
        t.key(KeyCode::Enter);
        t.pump();
        assert_eq!(
            published(&mut t),
            [(
                "zigbee2mqtt/hall_lamp/set".into(),
                r#"{"brightness":200}"#.into()
            )]
        );
        t.key(KeyCode::Esc);
        assert!(t.app.device_control.is_none());
        // A list of values is chosen with ←→.
        t.key(KeyCode::Char('c'));
        t.key(KeyCode::Down);
        t.key(KeyCode::Down);
        t.key(KeyCode::Enter);
        t.key(KeyCode::Right);
        t.key(KeyCode::Enter);
        t.pump();
        assert_eq!(
            published(&mut t),
            [(
                "zigbee2mqtt/hall_lamp/set".into(),
                r#"{"power_on_behavior":"on"}"#.into()
            )]
        );
    }

    #[test]
    fn the_automations_screen_shows_controls_and_pauses() {
        let mut t = lamp();
        t.hub.use_rules(
            RuleSet::compile(
                r#"rule("Light", #{
                    inputs: #{ m: value("Hall/Motion", "occupancy") },
                    when: |i| i.m,
                    control: [ device("Hall/Lamp", "state", "ON", "OFF") ],
                });"#,
            )
            .unwrap(),
        );
        t.pump();
        t.app.screen = Screen::Automations;
        t.app.rules_index = 1; // the first rule, under its file
        let screen = t.render(140, 30);
        assert!(screen.contains("──▶ Hall/Lamp state OFF"), "{screen}");
        assert!(
            screen.contains("Controls Hall/Lamp state: ON when on, OFF when off (now OFF)"),
            "{screen}"
        );
        t.key(KeyCode::Char('p'));
        t.pump();
        assert!(t.app.automations.paused);
        let screen = t.render(140, 30);
        assert!(
            screen.contains("Paused: commands to devices aren't sent"),
            "{screen}"
        );
        t.message("zigbee2mqtt/hall_pir", br#"{"occupancy":true}"#);
        t.pump();
        assert!(published(&mut t).is_empty());
        let screen = t.render(140, 30);
        assert!(screen.contains("Hall/Lamp state ON (now OFF)"), "{screen}");
    }
}
