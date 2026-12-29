//! The Automations screen: the rules with their state, and a diagram of how
//! each rule is connected to its inputs (device values and other rules).

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{List, ListItem, ListState, Paragraph, Wrap};

use crate::app::{App, Target};
use crate::app::{AutomationEntry, VariableEntry};
use crate::automation::{
    InputSource, RuleInfo, RuleInput, RuleState, RuleStatus, SendInfo, Sent, TriggerInfo,
    duration_text, values_text,
};
use crate::node::Value;

/// Rules nested deeper than this are not drawn (the script can't loop, but
/// keep the drawing bounded anyway).
const MAX_DEPTH: usize = 12;

pub fn draw(f: &mut Frame, area: Rect, app: &App) {
    let problems = problems(app);
    let [top, problems_area, help] = Layout::vertical([
        Constraint::Min(0),
        Constraint::Length(problems.len() as u16),
        Constraint::Length(1),
    ])
    .areas(area);
    f.render_widget(Paragraph::new(problems), problems_area);
    let rules = &app.automations.rules;
    let variables = &app.automations.variables;
    let triggers = &app.automations.triggers;
    if rules.is_empty() && triggers.is_empty() && variables.is_empty() {
        let folder = app
            .automations
            .folder
            .as_deref()
            .unwrap_or("scripts/automation");
        let text = format!(
            "No rules yet. Write them in .rhai files in {folder}; examples.rhai there has \
             examples to start from. The daemon picks up changes while it runs."
        );
        f.render_widget(
            Paragraph::new(text)
                .wrap(Wrap { trim: true })
                .dim()
                .block(super::block(" Automations ".into(), true)),
            top,
        );
    } else if app.rules_map {
        draw_map(f, top, app);
    } else {
        let width = rules
            .iter()
            .map(|r| (r.short.chars().count(), &r.file))
            // Room for a trigger's count, e.g. " 12×".
            .chain(
                triggers
                    .iter()
                    .map(|t| (t.short.chars().count() + 4, &t.file)),
            )
            .map(|(name, file)| name.max(file.chars().count()) + 6)
            // A collapsed file: "▸ name  1 rule · 2 triggers ●".
            .chain(
                app.ui_state
                    .collapsed
                    .iter()
                    .map(|file| file.chars().count() + file_counts(app, file).chars().count() + 9),
            )
            .max()
            .unwrap_or(20)
            .clamp(20, 48) as u16;
        // The variables' column (those in the selected file's scope): as
        // wide as its longest row.
        let groups = app.variable_groups();
        let in_scope: Vec<_> = variables
            .iter()
            .filter(|v| groups.contains(&v.file))
            .collect();
        let variables_width = in_scope
            .iter()
            .map(|v| {
                let value = app.variable(&v.id).unwrap_or(&v.initial);
                v.name.chars().count() + value.to_string().chars().count() + 9
            })
            // The title: " Variables · file (n) ".
            .chain(app.scope_file().map(|f| f.chars().count() + 22))
            .chain(app.variable_groups().iter().map(|g| {
                let name = App::group_name(g);
                name.chars().count() + group_count(app, g).chars().count() + 8
            }))
            .max()
            .unwrap_or(0)
            .clamp(20, 40) as u16;
        let variables_width = if in_scope.is_empty() {
            0
        } else {
            variables_width
        };
        let [list_area, vars_area, diagram_area] = Layout::horizontal([
            Constraint::Length(width),
            Constraint::Length(variables_width),
            Constraint::Min(0),
        ])
        .areas(top);
        draw_list(f, list_area, app);
        if !in_scope.is_empty() {
            draw_variables(f, vars_area, app);
        }
        match app.selected_entry() {
            _ if app.variables_focused => match app.selected_variable() {
                Some(i) => draw_variable(f, diagram_area, app, i),
                None => draw_group(f, diagram_area, app),
            },
            Some(AutomationEntry::Trigger(i)) => draw_trigger(f, diagram_area, app, i),
            Some(AutomationEntry::Rule(i)) => draw_rule(f, diagram_area, app, i),
            Some(AutomationEntry::File(n)) => draw_file(f, diagram_area, app, n),
            None => {}
        }
    }
    let keys = if app.rules_map {
        "↑↓ scroll · m one rule · Esc menu · q quit"
    } else if app.variable_edit.is_some() {
        "type the value · Enter set · Esc cancel"
    } else if app.variable_choice.is_some() {
        "↑↓ choose · Enter set · Esc cancel"
    } else if app.variables_focused {
        "↑↓ · Enter set/fold · ←→ step/fold · -/+ all groups · Tab rules · m map · p pause · Esc"
    } else if !variables.is_empty() {
        "↑↓ · Enter/←→ fold · -/+ all · r/c timer · Tab variables · m map · p pause · Esc"
    } else {
        "↑↓ · Enter/←→ fold · -/+ all · r/c timer · m map · p pause · Esc menu · q quit"
    };
    super::help(f, help, keys);
}

/// Most lines of problems shown above the keys.
const MAX_PROBLEM_LINES: usize = 3;

/// What's wrong (the folder, files with mistakes) and notes, a line each.
fn problems(app: &App) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    if let Some(e) = &app.automations.error {
        lines.push(Line::styled(format!("Automations: {e}"), Color::Red));
    }
    // The automation files' mistakes, then the mapper files'.
    let bad: Vec<_> = app
        .automations
        .files
        .iter()
        .filter_map(|f| Some((f.name.clone(), f.error.clone()?)))
        .chain(
            app.automations
                .mappers
                .iter()
                .filter_map(|f| Some((format!("mapper/{}", f.name), f.error.clone()?))),
        )
        .collect();
    for (i, (name, error)) in bad.iter().enumerate() {
        if lines.len() + 1 == MAX_PROBLEM_LINES && i + 1 < bad.len() {
            lines.push(Line::styled(
                format!("{name}: {error} (and {} more files)", bad.len() - i - 1),
                Color::Red,
            ));
            break;
        }
        lines.push(Line::styled(format!("{name}: {error}"), Color::Red));
    }
    if app.automations.paused {
        lines.insert(
            0,
            Line::styled(
                "⏸ Paused: commands to devices aren't sent (p resumes)",
                Style::new().fg(Color::Yellow).bold(),
            ),
        );
    }
    lines
}

/// A row of a list grouped by file: entry `i` (a group's name or an item).
enum Row {
    Entry(usize, Line<'static>),
}

/// A list grouped by file, as drawn by [`draw_rows`].
struct Grouped {
    title: String,
    rows: Vec<Row>,
    /// The entry highlighted.
    selected: Option<usize>,
    focused: bool,
}

/// Draws grouped rows, with the selected entry highlighted; each entry is
/// clickable as `target(i)`.
fn draw_rows(f: &mut Frame, area: Rect, app: &App, list: Grouped, target: fn(usize) -> Target) {
    let Grouped {
        title,
        rows,
        selected,
        focused,
    } = list;
    let position = selected.and_then(|s| {
        rows.iter()
            .position(|r| matches!(r, Row::Entry(i, _) if *i == s))
    });
    let entries: Vec<Option<usize>> = rows
        .iter()
        .map(|r| match r {
            Row::Entry(i, _) => Some(*i),
        })
        .collect();
    let items = rows.into_iter().map(|r| match r {
        Row::Entry(_, line) => ListItem::new(line),
    });
    let list = List::new(items)
        .highlight_style(super::highlight(focused))
        .block(super::block(title, focused));
    let mut state = ListState::default().with_selected(position);
    f.render_stateful_widget(list, area, &mut state);
    let inner = super::inner(area);
    for (row, entry) in entries.iter().enumerate().skip(state.offset()) {
        let y = inner.y + (row - state.offset()) as u16;
        if y >= inner.bottom() {
            break;
        }
        if let Some(i) = entry {
            app.hit(Rect::new(inner.x, y, inner.width, 1), target(*i));
        }
    }
}

fn file_has_error(app: &App, name: &str) -> bool {
    app.automations
        .files
        .iter()
        .any(|f| f.name == name && f.error.is_some())
}

/// The colour summing up what a collapsed file holds: red for a
/// problem, green for a rule that's on, yellow for a trigger that just
/// fired; none when all is quiet.
fn file_color(app: &App, file: &str) -> Option<Color> {
    let a = &app.automations;
    let rules = a.rules.iter().filter(|r| r.file == file);
    let triggers: Vec<_> = a.triggers.iter().filter(|t| t.file == file).collect();
    let statuses: Vec<_> = rules
        .map(|r| app.rule_state(&r.name).map(|s| s.status))
        .collect();
    let failed = triggers.iter().any(|t| {
        app.trigger_state(&t.name)
            .is_some_and(|s| s.error.is_some() || s.failed.is_some())
    });
    if file_has_error(app, file) || failed || statuses.contains(&Some(RuleStatus::Error)) {
        Some(Color::Red)
    } else if statuses.contains(&Some(RuleStatus::On)) {
        Some(Color::Green)
    } else if triggers.iter().any(|t| app.trigger_just_fired(&t.name)) {
        Some(Color::Yellow)
    } else {
        None
    }
}

/// "2 rules · 3 triggers".
fn file_counts(app: &App, file: &str) -> String {
    let a = &app.automations;
    let rules = a.rules.iter().filter(|r| r.file == file).count();
    let triggers = a.triggers.iter().filter(|t| t.file == file).count();
    let plural = |n: usize, one: &str| {
        if n == 1 {
            format!("1 {one}")
        } else {
            format!("{n} {one}s")
        }
    };
    let mut parts = Vec::new();
    if rules > 0 {
        parts.push(plural(rules, "rule"));
    }
    if triggers > 0 {
        parts.push(plural(triggers, "trigger"));
    }
    if parts.is_empty() {
        "empty".into()
    } else {
        parts.join(" · ")
    }
}

fn draw_list(f: &mut Frame, area: Rect, app: &App) {
    let a = &app.automations;
    let mut rows = Vec::new();
    for (n, (name, entry)) in app.automation_entries().into_iter().enumerate() {
        let (mark, label) = match entry {
            AutomationEntry::File(_) => {
                // The file: ▾ open, ▸ collapsed (with what it holds).
                let collapsed = app.ui_state.collapsed.contains(&name);
                let mut spans = vec![Span::styled(
                    format!("{} {name}", if collapsed { "▸" } else { "▾" }),
                    Style::new().fg(Color::Blue).bold(),
                )];
                if file_has_error(app, &name) {
                    spans.push(Span::styled(" ✖", Color::Red));
                }
                if collapsed {
                    spans.push(Span::styled(
                        format!("  {}", file_counts(app, &name)),
                        Color::DarkGray,
                    ));
                    if let Some(color) = file_color(app, &name) {
                        spans.push(Span::styled(" ●", color));
                    }
                }
                rows.push(Row::Entry(n, Line::from(spans)));
                continue;
            }
            AutomationEntry::Rule(i) => {
                let status = app.rule_state(&a.rules[i].name).map(|s| s.status);
                (status_dot(status), a.rules[i].short.clone())
            }
            AutomationEntry::Trigger(i) => {
                let t = &a.triggers[i];
                (trigger_mark(app, t), t.short.clone())
            }
        };
        let mut spans = vec![Span::raw("   "), mark, Span::raw(" ")];
        if let AutomationEntry::Trigger(i) = entry {
            // Its name lights up when it fires; the count says how often.
            let name = &a.triggers[i].name;
            let style = if app.trigger_just_fired(name) {
                Style::new().fg(Color::Yellow).bold()
            } else {
                Style::new()
            };
            spans.push(Span::styled(label, style));
            if let Some(s) = app.trigger_state(name).filter(|s| s.count > 0) {
                spans.push(Span::styled(format!(" {}×", s.count), Color::DarkGray));
            }
        } else {
            spans.push(Span::raw(label));
        }
        rows.push(Row::Entry(n, Line::from(spans)));
    }
    let focused = !app.variables_focused;
    let title = if a.triggers.is_empty() {
        format!(" Rules ({}) ", a.rules.len())
    } else {
        format!(" Rules ({}) ↯ {} ", a.rules.len(), a.triggers.len())
    };
    let list = Grouped {
        title,
        rows,
        selected: Some(app.rules_index),
        focused,
    };
    draw_rows(f, area, app, list, Target::Rule);
}

/// A file selected in the rule box: its rules and triggers and their
/// states.
fn draw_file(f: &mut Frame, area: Rect, app: &App, n: usize) {
    let Some(file) = app.automation_files().into_iter().nth(n) else {
        return;
    };
    let a = &app.automations;
    let collapsed = app.ui_state.collapsed.contains(&file);
    let mut lines = vec![
        Line::from(vec![
            Span::styled(file.clone(), Style::new().bold()),
            Span::styled(format!("  {}", file_counts(app, &file)), Color::DarkGray),
        ]),
        Line::raw(""),
    ];
    if let Some(e) = a
        .files
        .iter()
        .find(|x| x.name == file)
        .and_then(|x| x.error.as_ref())
    {
        lines.push(Line::styled(e.clone(), Color::Red));
        lines.push(Line::raw(""));
    }
    for r in a.rules.iter().filter(|r| r.file == file) {
        let state = app.rule_state(&r.name);
        let status = state.map(|s| s.status);
        let mut spans = vec![
            status_dot(status),
            Span::raw(format!(" {}  ", r.short)),
            Span::styled(status.map_or("–", |s| s.label()), status_color(status)),
        ];
        if let Some(e) = state.and_then(|s| s.error.as_ref()) {
            spans.push(Span::styled(format!("  {e}"), Color::Red));
        }
        lines.push(Line::from(spans));
    }
    for t in a.triggers.iter().filter(|t| t.file == file) {
        let state = app.trigger_state(&t.name);
        let mut spans = vec![trigger_mark(app, t), Span::raw(format!(" {}", t.short))];
        if let Some(s) = state.filter(|s| s.count > 0) {
            spans.push(Span::styled(format!("  {}×", s.count), Color::DarkGray));
        }
        if let Some(e) = state.and_then(|s| s.error.as_ref().or(s.failed.as_ref())) {
            spans.push(Span::styled(format!("  {e}"), Color::Red));
        }
        lines.push(Line::from(spans));
    }
    lines.push(Line::raw(""));
    lines.push(Line::styled(
        if collapsed {
            "Enter or → shows them in the list"
        } else {
            "Enter or ← folds them away in the list"
        },
        Color::DarkGray,
    ));
    let block = super::block(format!(" {file} "), false);
    f.render_widget(
        Paragraph::new(lines)
            .wrap(ratatui::widgets::Wrap { trim: false })
            .block(block),
        area,
    );
}

/// A trigger's mark in the list: ↯, yellow for a few seconds after it
/// fired, red when it can't run.
fn trigger_mark(app: &App, trigger: &TriggerInfo) -> Span<'static> {
    let state = app.trigger_state(&trigger.name);
    let color = match state {
        Some(s) if s.error.is_some() || s.failed.is_some() => Color::Red,
        _ if app.trigger_just_fired(&trigger.name) => Color::Yellow,
        _ => Color::Gray,
    };
    Span::styled("↯", color)
}

/// "1 variable", "3 variables": how many a group holds.
fn group_count(app: &App, group: &Option<String>) -> String {
    match app
        .automations
        .variables
        .iter()
        .filter(|v| v.file == *group)
        .count()
    {
        1 => "1 variable".into(),
        n => format!("{n} variables"),
    }
}

/// The variable box's rows: each group's name (▾ open, ▸ collapsed),
/// then its variables.
fn variable_rows(app: &App) -> Vec<Row> {
    let variables = &app.automations.variables;
    let groups = app.variable_groups();
    let selected = app.selected_variable();
    let used = app.used_variables();
    app.variable_entries()
        .into_iter()
        .enumerate()
        .map(|(n, entry)| match entry {
            VariableEntry::Group(g) => {
                let group = &groups[g];
                let name = App::group_name(group);
                let collapsed = app.ui_state.collapsed_variables.contains(name);
                let mut spans = vec![Span::styled(
                    format!("{} {name}", if collapsed { "▸" } else { "▾" }),
                    Style::new().fg(Color::Blue).bold(),
                )];
                if group.as_ref().is_some_and(|f| file_has_error(app, f)) {
                    spans.push(Span::styled(" ✖", Color::Red));
                }
                if collapsed {
                    spans.push(Span::styled(
                        format!("  {}", group_count(app, group)),
                        Color::DarkGray,
                    ));
                }
                Row::Entry(n, Line::from(spans))
            }
            VariableEntry::Variable(i) => {
                let v = &variables[i];
                let value = match &app.variable_edit {
                    Some(input) if app.variables_focused && selected == Some(i) => {
                        Span::styled(format!("{input}_"), Color::Yellow)
                    }
                    _ => Span::styled(
                        app.variable(&v.id).unwrap_or(&v.initial).to_string(),
                        Color::Cyan,
                    ),
                };
                let mut spans = vec![Span::raw(format!("   {}  ", v.name)), value];
                // Used by the rule or trigger selected in the rule box.
                if used.contains(&v.id) {
                    spans.push(Span::styled(" ◂", Color::Yellow));
                }
                Row::Entry(n, Line::from(spans))
            }
        })
        .collect()
}

/// A group selected in the variable box: its variables, their values, and
/// who sets and reads them.
fn draw_group(f: &mut Frame, area: Rect, app: &App) {
    let entries = app.variable_entries();
    let Some(VariableEntry::Group(g)) = entries.get(app.variables_index) else {
        return;
    };
    let Some(group) = app.variable_groups().into_iter().nth(*g) else {
        return;
    };
    let name = App::group_name(&group).to_string();
    let a = &app.automations;
    let mut lines = vec![
        Line::from(vec![
            Span::styled(name.clone(), Style::new().bold()),
            Span::styled(format!("  {}", group_count(app, &group)), Color::DarkGray),
        ]),
        Line::raw(""),
    ];
    let users = |id: &str, sets: bool| -> Vec<String> {
        let reads = |inputs: &[RuleInput]| {
            inputs
                .iter()
                .any(|i| matches!(&i.source, InputSource::Variable(n) if n == id))
        };
        a.rules
            .iter()
            .filter(|r| {
                if sets {
                    r.sets_on.iter().chain(&r.sets_off).any(|s| s == id)
                } else {
                    reads(&r.inputs)
                }
            })
            .map(|r| r.label(group.as_deref()).to_string())
            .chain(
                a.triggers
                    .iter()
                    .filter(|t| {
                        if sets {
                            t.sets.iter().any(|s| s == id)
                        } else {
                            reads(&t.inputs)
                        }
                    })
                    .map(|t| t.label(group.as_deref()).to_string()),
            )
            .collect()
    };
    for v in a.variables.iter().filter(|v| v.file == group) {
        let value = app.variable(&v.id).unwrap_or(&v.initial);
        lines.push(Line::from(vec![
            Span::raw(format!("{}  ", v.name)),
            Span::styled(value.to_string(), Color::Cyan),
        ]));
        for (label, names) in [
            ("set by ", users(&v.id, true)),
            ("read by", users(&v.id, false)),
        ] {
            if !names.is_empty() {
                lines.push(Line::from(vec![
                    Span::raw(format!("  {label} ")).dim(),
                    Span::raw(names.join(", ")),
                ]));
            }
        }
    }
    lines.push(Line::raw(""));
    let collapsed = app.ui_state.collapsed_variables.contains(&name);
    lines.push(Line::styled(
        if collapsed {
            "Enter or → shows them in the list"
        } else {
            "Enter or ← folds them away in the list"
        },
        Color::DarkGray,
    ));
    f.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(super::block(format!(" {name} "), false)),
        area,
    );
}

fn draw_variables(f: &mut Frame, area: Rect, app: &App) {
    let focused = app.variables_focused;
    // Those in scope: the global ones and the selected file's.
    let groups = app.variable_groups();
    let count = app
        .automations
        .variables
        .iter()
        .filter(|v| groups.contains(&v.file))
        .count();
    let title = match app.scope_file() {
        Some(file) => format!(" Variables · {file} ({count}) "),
        None => format!(" Variables ({count}) "),
    };
    let list = Grouped {
        title,
        rows: variable_rows(app),
        selected: focused.then_some(app.variables_index),
        focused,
    };
    draw_rows(f, area, app, list, Target::Variable);
}

/// The values of an enumeration variable to choose from, over the screen.
/// "End the delay of Light?": asked before `c` ends a running delay.
pub fn draw_confirm_timer(f: &mut Frame, app: &App) {
    let Some(rule) = &app.confirm_timer else {
        return;
    };
    let info = app.automations.rules.iter().find(|r| &r.name == rule);
    let short = info.map_or(rule.as_str(), |r| r.short.as_str());
    let what = match app.rule_state(rule).map(|s| s.status) {
        Some(RuleStatus::On) => format!("{short} turns off now."),
        _ => format!("{short} turns on now."),
    };
    let lines = vec![
        Line::from(format!("End the delay of {short}?")).bold(),
        Line::from(what),
        Line::from(""),
        Line::from(vec![
            Span::styled("y", Style::new().fg(Color::Yellow).bold()),
            Span::raw(" ends it · any other key keeps it").dim(),
        ]),
    ];
    let width = lines.iter().map(Line::width).max().unwrap_or(0).max(30) as u16 + 4;
    let [area] = Layout::vertical([Constraint::Length(lines.len() as u16 + 2)])
        .flex(ratatui::layout::Flex::Center)
        .areas(f.area());
    let [area] = Layout::horizontal([Constraint::Length(width.min(f.area().width))])
        .flex(ratatui::layout::Flex::Center)
        .areas(area);
    f.render_widget(ratatui::widgets::Clear, area);
    f.render_widget(
        Paragraph::new(lines).block(
            super::block(" Timer ".into(), true).padding(ratatui::widgets::Padding::horizontal(1)),
        ),
        area,
    );
}

pub fn draw_choices(f: &mut Frame, app: &App) {
    let (Some(values), Some(index)) = (app.variable_choices(), app.variable_choice) else {
        return;
    };
    let Some(info) = app
        .selected_variable()
        .and_then(|i| app.automations.variables.get(i))
    else {
        return;
    };
    let width = values
        .iter()
        .map(|v| v.chars().count())
        .chain([info.name.chars().count() + 8])
        .max()
        .unwrap_or(10) as u16
        + 4;
    let [area] = Layout::vertical([Constraint::Length(values.len() as u16 + 2)])
        .flex(ratatui::layout::Flex::Center)
        .areas(f.area());
    let [area] = Layout::horizontal([Constraint::Length(width)])
        .flex(ratatui::layout::Flex::Center)
        .areas(area);
    f.render_widget(ratatui::widgets::Clear, area);
    let items = values.iter().map(|v| ListItem::new(v.clone()));
    let list = List::new(items)
        .highlight_style(super::highlight(true))
        .block(super::block(format!(" Set {} ", info.name), true));
    let mut state = ListState::default().with_selected(Some(index));
    f.render_stateful_widget(list, area, &mut state);
    super::register_rows(
        app,
        super::inner(area),
        0,
        state.offset(),
        values.len(),
        Target::VariableChoice,
    );
}

/// The selected variable: its value, and the rules that set and read it.
fn draw_variable(f: &mut Frame, area: Rect, app: &App, index: usize) {
    let Some(v) = app.automations.variables.get(index) else {
        return;
    };
    let rules = &app.automations.rules;
    let value = app.variable(&v.id).unwrap_or(&v.initial);
    let mut lines = vec![Line::raw("")];
    if let Some(d) = &v.description {
        lines.push(Line::raw(d.clone()).dim());
        lines.push(Line::raw(""));
    }
    let row = |label: &str, text: Span<'static>| {
        Line::from(vec![Span::raw(format!("{label:<10}")).dim(), text])
    };
    lines.push(row("Value", Span::styled(value.to_string(), Color::Cyan)));
    lines.push(row("Type", Span::raw(v.type_text())));
    let scope = match &v.file {
        Some(file) => format!("its file, {file}"),
        None => format!("global (declared in {})", v.declared_in),
    };
    lines.push(row("Scope", Span::raw(scope)));
    lines.push(row("Initial", Span::raw(v.initial.to_string())));
    let triggers = &app.automations.triggers;
    let here = app.scope_file();
    let reads = |inputs: &[RuleInput]| {
        inputs
            .iter()
            .any(|i| matches!(&i.source, InputSource::Variable(n) if *n == v.id))
    };
    let names = |rule: &dyn Fn(&RuleInfo) -> bool, trigger: &dyn Fn(&TriggerInfo) -> bool| {
        let names: Vec<&str> = rules
            .iter()
            .filter(|r| rule(r))
            .map(|r| r.label(here.as_deref()))
            .chain(
                triggers
                    .iter()
                    .filter(|t| trigger(t))
                    .map(|t| t.label(here.as_deref())),
            )
            .collect();
        if names.is_empty() {
            Span::raw("–").dark_gray()
        } else {
            Span::raw(names.join(", "))
        }
    };
    lines.push(row(
        "Set when",
        names(
            &|r| r.sets_on.contains(&v.id) || r.sets_off.contains(&v.id),
            &|t| t.sets.contains(&v.id),
        ),
    ));
    lines.push(row(
        "Read by",
        names(&|r| reads(&r.inputs), &|t| reads(&t.inputs)),
    ));
    lines.push(Line::raw(""));
    let hint = match value {
        _ if v.enumeration.is_some() => "Enter picks a value; rules reading it follow at once.",
        Value::Number(_) if v.step.is_some() => {
            "←→ step it, Enter types a value; rules reading it follow at once."
        }
        Value::Bool(_) => "Enter switches it; rules reading it follow at once.",
        _ => "Enter types a new value; rules reading it follow at once.",
    };
    lines.push(Line::raw(hint).dim());
    let title = format!(" Variable {} ", v.name);
    f.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(super::block(title, false)),
        area,
    );
}

/// The selected rule: its diagram, then its state and any error.
fn draw_rule(f: &mut Frame, area: Rect, app: &App, index: usize) {
    let rule = &app.automations.rules[index];
    let state = app.rule_state(&rule.name);
    let mut lines = vec![Line::raw("")];
    lines.extend(diagram(app, index).into_lines());
    lines.push(Line::raw(""));
    if let Some(d) = &rule.description {
        lines.push(Line::raw(d.clone()).dim());
    }
    let mut sets = Vec::new();
    if !rule.sets_on.is_empty() {
        sets.push(format!("{} when on", rule.sets_on.join(", ")));
    }
    if !rule.sets_off.is_empty() {
        sets.push(format!("{} when off", rule.sets_off.join(", ")));
    }
    if !sets.is_empty() {
        lines.push(Line::from(vec![
            Span::raw("Sets    ").dim(),
            Span::raw(sets.join(" · ")),
        ]));
    }
    for control in &rule.controls {
        let mut parts = Vec::new();
        if !control.on.is_empty() {
            parts.push(format!("{} when on", values_text(&control.on)));
        }
        if !control.off.is_empty() {
            parts.push(format!("{} when off", values_text(&control.off)));
        }
        let mut keys: Vec<&String> = control
            .on
            .iter()
            .chain(&control.off)
            .map(|(k, _)| k)
            .collect();
        keys.sort();
        keys.dedup();
        // One key: "Hall/Lamp state: ON when on, OFF when off (now OFF)".
        let single = keys.len() == 1 && control.on.len() <= 1 && control.off.len() <= 1;
        let mut text = if single {
            let mut text = format!("{} {}:", control.device, keys[0]);
            if let [(_, v)] = control.on.as_slice() {
                text.push_str(&format!(" {v} when on"));
            }
            if let [(_, v)] = control.off.as_slice() {
                text.push_str(&format!(", {v} when off"));
            }
            text
        } else {
            format!("{}: {}", control.device, parts.join("; "))
        };
        let now: Vec<String> = keys
            .iter()
            .filter(|k| app.is_device_value(&control.device, k))
            .filter_map(|k| {
                let v = app.device_value(&control.device, k)?;
                Some(if single {
                    v.to_string()
                } else {
                    format!("{k} = {v}")
                })
            })
            .collect();
        if !now.is_empty() {
            text.push_str(&format!(" (now {})", now.join(", ")));
        }
        lines.push(Line::from(vec![
            Span::raw("Controls").dim(),
            Span::raw(format!(" {text}")),
        ]));
    }
    let none = Vec::new();
    for (sends, sent, when) in [
        (
            &rule.sends_on,
            state.map_or(&none, |s| &s.sent_on),
            "when on",
        ),
        (
            &rule.sends_off,
            state.map_or(&none, |s| &s.sent_off),
            "when off",
        ),
    ] {
        for (n, send) in sends.iter().enumerate() {
            lines.push(Line::from(
                [Span::raw("Sends   ").dim()]
                    .into_iter()
                    .chain(send_spans(send, sent.get(n), when))
                    .collect::<Vec<_>>(),
            ));
        }
    }
    let timers = timers(rule);
    if !timers.is_empty() {
        lines.push(Line::from(vec![
            Span::raw("Timers  ").dim(),
            Span::raw(timers.join(" · ")),
        ]));
    }
    match state {
        Some(s) => {
            lines.push(Line::from(vec![
                Span::raw("State   ").dim(),
                Span::styled(s.status.label(), status_color(Some(s.status))),
                Span::raw(format!(
                    " since {} ({} ago)",
                    super::menu::when(s.changed),
                    super::age(s.changed)
                ))
                .dim(),
            ]));
            if let Some(line) = countdown(s) {
                lines.push(Line::from(vec![
                    Span::raw("Timer   ").dim(),
                    Span::styled(line, Color::Yellow),
                ]));
            }
            if let Some(next) = s.next_notice
                && s.status == RuleStatus::On
            {
                lines.push(Line::from(vec![
                    Span::raw("Remind  ").dim(),
                    Span::raw(format!(
                        "again at {} (in {})",
                        super::menu::when(next),
                        duration_text(next - crate::history::now_ms())
                    )),
                ]));
            }
            if let Some(notice) = &s.notice
                && rule.notifies
            {
                lines.push(Line::from(vec![
                    Span::raw("Notice  ").dim(),
                    Span::styled(notice.clone(), Color::Yellow),
                ]));
            }
            if let Some(e) = &s.error {
                lines.push(Line::from(vec![
                    Span::raw("Error   ").dim(),
                    Span::styled(e.clone(), Color::Red),
                ]));
            }
        }
        None => lines.push(Line::raw("Not worked out yet").dim()),
    }
    let title = format!(" {} ", rule.short);
    // The diagram isn't wrapped (that would break its lines): it is cut at
    // the right edge.
    f.render_widget(
        Paragraph::new(lines).block(super::block(title, false)),
        area,
    );
}

/// The selected trigger: what fires it, what it does, and when it last did.
fn draw_trigger(f: &mut Frame, area: Rect, app: &App, index: usize) {
    let trigger = &app.automations.triggers[index];
    let state = app.trigger_state(&trigger.name);
    let mut lines = vec![Line::raw("")];
    lines.extend(trigger_diagram(app, index).into_lines());
    lines.push(Line::raw(""));
    if let Some(d) = &trigger.description {
        lines.push(Line::raw(d.clone()).dim());
    }
    let row = |label: &str, text: Span<'static>| {
        Line::from(vec![Span::raw(format!("{label:<8}")).dim(), text])
    };
    let mut on = trigger.on.join(", ");
    if trigger.filtered {
        on.push_str(", if its when agrees");
    }
    lines.push(row(
        "Fires",
        Span::raw(format!("on every message or change of {on}")),
    ));
    let mut does = Vec::new();
    if !trigger.sets.is_empty() {
        let names: Vec<_> = trigger
            .sets
            .iter()
            .map(|id| crate::automation::variable_name(id))
            .collect();
        does.push(format!("sets {}", names.join(", ")));
    }
    if trigger.notifies {
        does.push("notifies".into());
    }
    if !trigger.restarts.is_empty() {
        does.push(format!("restarts {}", restart_names(app, trigger)));
    }
    if !trigger.sends.is_empty() {
        does.push("sends".into());
    }
    lines.push(row("Does", Span::raw(does.join(" · "))));
    let none = Vec::new();
    let sent = state.map_or(&none, |s| &s.sent);
    for (n, send) in trigger.sends.iter().enumerate() {
        lines.push(Line::from(
            [Span::raw("Sends   ").dim()]
                .into_iter()
                .chain(send_spans(send, sent.get(n), "when it fires"))
                .collect::<Vec<_>>(),
        ));
    }
    match state {
        Some(s) => {
            let fired = match s.fired {
                Some(t) => Span::raw(format!(
                    "{} time{} since the daemon started, last at {} ({} ago)",
                    s.count,
                    if s.count == 1 { "" } else { "s" },
                    super::menu::when(t),
                    super::age(t)
                )),
                None => Span::raw("not yet").dim(),
            };
            lines.push(row("Fired", fired));
            if let Some(notice) = &s.notice {
                lines.push(row("Notice", Span::styled(notice.clone(), Color::Yellow)));
            }
            for e in s.error.iter().chain(&s.failed) {
                lines.push(row("Error", Span::styled(e.clone(), Color::Red)));
            }
        }
        None => lines.push(Line::raw("Not worked out yet").dim()),
    }
    let title = format!(" Trigger {} ", trigger.short);
    f.render_widget(
        Paragraph::new(lines).block(super::block(title, false)),
        area,
    );
}

/// A command of a rule or trigger in its details, e.g. "Hall/Lamp
/// brightness = 160" and "(when on, from the script, sent 21:04)".
fn send_spans(send: &SendInfo, sent: Option<&Option<Sent>>, when: &str) -> Vec<Span<'static>> {
    if let Some(value) = &send.value {
        return vec![
            Span::raw(format!("{} {value}", send.target)),
            Span::raw(format!(" ({when})")).dim(),
        ];
    }
    let Some(Some(sent)) = sent else {
        return vec![
            Span::raw(send.target.clone()),
            Span::raw(format!(" ({when}, from the script, not sent yet)")).dim(),
        ];
    };
    let at = super::menu::when(sent.at);
    let mut spans = vec![Span::raw(send.target.clone())];
    if let Some(v) = &sent.value {
        spans.push(Span::raw(format!(" {v}")));
    }
    match &sent.problem {
        None => spans.push(Span::raw(format!(" ({when}, from the script, sent {at})")).dim()),
        Some(p) => {
            spans.push(Span::raw(format!(" ({when}, from the script, {at}: ")).dim());
            let color = if sent.value.is_some() && p.starts_with("paused") {
                Color::Yellow
            } else {
                Color::Red
            };
            spans.push(Span::styled(p.clone(), color));
            spans.push(Span::raw(")").dim());
        }
    }
    spans
}

/// A command in a diagram: its last value if it is worked out by the
/// script, e.g. "Hall/Lamp brightness = 160".
fn send_short(send: &SendInfo, sent: Option<&Option<Sent>>) -> String {
    match sent {
        Some(Some(Sent { value: Some(v), .. })) if send.value.is_none() => {
            format!("{} {v}", send.target)
        }
        _ => send.label(),
    }
}

/// The diagram of trigger `index`: its inputs into it, and what it does.
fn trigger_diagram(app: &App, index: usize) -> Block {
    let trigger = &app.automations.triggers[index];
    let state = app.trigger_state(&trigger.name);
    let recent = app.trigger_just_fired(&trigger.name);
    let color = match state {
        Some(s) if s.error.is_some() || s.failed.is_some() => Color::Red,
        _ if recent => Color::Yellow,
        _ => Color::Gray,
    };
    let mut center = vec![
        Span::styled(
            format!("[ {} ]", trigger.short),
            Style::new().fg(color).bold(),
        ),
        Span::styled(" ↯", color),
    ];
    if let Some(s) = state.filter(|s| s.count > 0) {
        center.push(Span::styled(format!(" {}×", s.count), Color::DarkGray));
    }
    let values = state.map_or(&[][..], |s| &s.inputs[..]);
    let mut block = inputs_block(app, &trigger.inputs, values, 0, center, color);
    let mut does = Vec::new();
    if !trigger.sets.is_empty() {
        let names: Vec<_> = trigger
            .sets
            .iter()
            .map(|id| crate::automation::variable_name(id).to_string())
            .collect();
        does.push(format!("set {}", names.join(", ")));
    }
    if trigger.notifies {
        does.push("notify".into());
    }
    if !trigger.restarts.is_empty() {
        does.push(format!("restart {}", restart_names(app, trigger)));
    }
    if !trigger.sends.is_empty() {
        let sent = state.map_or(&[][..], |s| &s.sent[..]);
        let sends: Vec<_> = trigger
            .sends
            .iter()
            .enumerate()
            .map(|(n, send)| send_short(send, sent.get(n)))
            .collect();
        does.push(format!("send {}", sends.join(", ")));
    }
    let spans = &mut block.lines[block.out];
    spans.push(Span::styled(" ──▶ ", color));
    spans.push(Span::styled(does.join(" · "), Color::DarkGray));
    block.width = block.lines.iter().map(|l| width(l)).max().unwrap_or(0);
    block
}

/// Every rule, as the trees of the rules nothing else uses.
fn draw_map(f: &mut Frame, area: Rect, app: &App) {
    let rules = &app.automations.rules;
    let used = |name: &str| {
        rules.iter().any(|r| {
            r.inputs
                .iter()
                .any(|i| matches!(&i.source, InputSource::Rule(n) if n.eq_ignore_ascii_case(name)))
        })
    };
    let mut roots: Vec<usize> = (0..rules.len())
        .filter(|&i| !used(&rules[i].name))
        .collect();
    if roots.is_empty() {
        roots = (0..rules.len()).collect();
    }
    let mut lines = vec![Line::raw("")];
    for (n, &i) in roots.iter().enumerate() {
        if n > 0 {
            lines.push(Line::raw(""));
        }
        lines.extend(diagram(app, i).into_lines());
    }
    for i in 0..app.automations.triggers.len() {
        lines.push(Line::raw(""));
        lines.extend(trigger_diagram(app, i).into_lines());
    }
    let total = lines.len() as u16;
    let scroll = app
        .rules_scroll
        .min(total.saturating_sub(area.height.saturating_sub(2)));
    f.render_widget(
        Paragraph::new(lines)
            .scroll((scroll, 0))
            .block(super::block(
                format!(" Automations: all {} rules ", rules.len()),
                true,
            )),
        area,
    );
}

/// The rules a trigger restarts, by name in their file, else with it.
fn restart_names(app: &App, trigger: &TriggerInfo) -> String {
    let here = Some(trigger.file.as_str());
    trigger
        .restarts
        .iter()
        .map(|key| {
            app.automations
                .rules
                .iter()
                .find(|r| &r.name == key)
                .map_or(key.as_str(), |r| r.label(here))
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// How an input is labelled in the diagram; a variable names the rules
/// that set it, e.g. "variable door_opens ← Door opened".
fn input_label(app: &App, source: &InputSource) -> String {
    let here = app.scope_file();
    let InputSource::Variable(name) = source else {
        return match source {
            // Another rule: by name in its own file, else with its file.
            InputSource::Rule(key) => match app.automations.rules.iter().find(|r| &r.name == key) {
                Some(r) => r.label(here.as_deref()).to_string(),
                None => source.label(),
            },
            _ => source.label(),
        };
    };
    let setters: Vec<&str> = app
        .automations
        .rules
        .iter()
        .filter(|r| r.sets_on.contains(name) || r.sets_off.contains(name))
        .map(|r| r.label(here.as_deref()))
        .chain(
            app.automations
                .triggers
                .iter()
                .filter(|t| t.sets.contains(name))
                .map(|t| t.label(here.as_deref())),
        )
        .collect();
    if setters.is_empty() {
        source.label()
    } else {
        format!("{} ← {}", source.label(), setters.join(", "))
    }
}

/// The rule's timer settings, e.g. "on after 5m", "off after 3m".
fn timers(rule: &RuleInfo) -> Vec<String> {
    let mut timers = Vec::new();
    if let Some(d) = rule.delay_on {
        timers.push(format!("on after {}", duration_text(d)));
    }
    if let Some(d) = rule.delay_off {
        timers.push(format!("off after {}", duration_text(d)));
    }
    if let Some(r) = rule.repeat {
        timers.push(format!("notify again every {}", duration_text(r)));
    }
    if rule.resets {
        timers.push("reset by script".into());
    }
    if rule.resend {
        timers.push("resends at start and reload".into());
    }
    timers
}

/// A running delay, e.g. "on in 3m 12s".
fn countdown(state: &RuleState) -> Option<String> {
    let until = state.until?;
    let left = duration_text(until - crate::history::now_ms());
    Some(match state.status {
        RuleStatus::On => format!("off in {left}"),
        _ => format!("on in {left}"),
    })
}

fn status_color(status: Option<RuleStatus>) -> Color {
    match status {
        Some(RuleStatus::On) => Color::Green,
        Some(RuleStatus::Off) => Color::Gray,
        Some(RuleStatus::Waiting) => Color::Yellow,
        Some(RuleStatus::Error) => Color::Red,
        None => Color::DarkGray,
    }
}

fn status_dot(status: Option<RuleStatus>) -> Span<'static> {
    let dot = match status {
        Some(RuleStatus::On) => "●",
        Some(RuleStatus::Off) => "○",
        Some(RuleStatus::Waiting) => "◌",
        Some(RuleStatus::Error) => "✖",
        None => "·",
    };
    Span::styled(dot, status_color(status))
}

/// A drawn piece of the diagram: lines of spans, its width, the line its
/// outgoing edge leaves from, and the colour of that edge.
struct Block {
    lines: Vec<Vec<Span<'static>>>,
    width: usize,
    out: usize,
    edge: Color,
}

impl Block {
    fn into_lines(self) -> Vec<Line<'static>> {
        self.lines
            .into_iter()
            .map(|mut spans| {
                spans.insert(0, Span::raw(" "));
                Line::from(spans)
            })
            .collect()
    }
}

fn width(spans: &[Span]) -> usize {
    spans.iter().map(|s| s.width()).sum()
}

/// A device value: its label (padded to `label_width`) and current value.
fn leaf(label: String, label_width: usize, value: Option<&Value>) -> Block {
    let (value, edge) = match value {
        Some(v) => (Span::styled(v.to_string(), Color::Cyan), Color::Gray),
        None => (Span::styled("no value", Color::Yellow), Color::Yellow),
    };
    let spans = vec![Span::raw(format!("{label:<label_width$}  ")), value];
    Block {
        width: width(&spans),
        lines: vec![spans],
        out: 0,
        edge,
    }
}

/// The diagram of rule `index` with everything feeding it.
fn diagram(app: &App, index: usize) -> Block {
    let mut block = rule_block(app, index, 0);
    // What the rule does when on.
    let rules = &app.automations.rules;
    let state = app.rule_state(&rules[index].name);
    if rules[index].notifies {
        let spans = &mut block.lines[block.out];
        // The text itself is shown below the diagram.
        if state.is_some_and(|s| s.status == RuleStatus::On) {
            spans.push(Span::styled(" ──▶ ", Color::Green));
            spans.push(Span::styled("notified", Color::Yellow));
        } else {
            spans.push(Span::styled(" ──▶ notify", Color::DarkGray));
        }
        if let Some(r) = rules[index].repeat {
            spans.push(Span::styled(
                format!(" every {}", duration_text(r)),
                Color::DarkGray,
            ));
        }
    }
    // The devices it drives: what it wants now, and what they are.
    let on = state.is_some_and(|s| s.status == RuleStatus::On);
    for control in &rules[index].controls {
        let want = if on { &control.on } else { &control.off };
        if want.is_empty() {
            continue;
        }
        // Compared: the values it wants that are values of the device (not
        // e.g. transition).
        let differ: Vec<String> = want
            .iter()
            .filter(|(k, _)| app.is_device_value(&control.device, k))
            .filter_map(|(k, v)| {
                let now = app.device_value(&control.device, k);
                (now != Some(v)).then(|| {
                    let now = now.map_or("no value".into(), |v| v.to_string());
                    if want.len() == 1 {
                        now
                    } else {
                        format!("{k} {now}")
                    }
                })
            })
            .collect();
        let color = if differ.is_empty() {
            Color::Green
        } else {
            Color::Yellow
        };
        let spans = &mut block.lines[block.out];
        spans.push(Span::styled(" ──▶ ", color));
        let wanted = match want.as_slice() {
            [(k, v)] => format!("{k} {v}"),
            _ => values_text(want),
        };
        spans.push(Span::styled(format!("{} {wanted}", control.device), color));
        if !differ.is_empty() {
            spans.push(Span::styled(
                format!(" (now {})", differ.join(", ")),
                Color::DarkGray,
            ));
        }
    }
    block.width = block.lines.iter().map(|l| width(l)).max().unwrap_or(0);
    block
}

fn rule_block(app: &App, index: usize, depth: usize) -> Block {
    let rule: &RuleInfo = &app.automations.rules[index];
    let state: Option<&RuleState> = app.rule_state(&rule.name);
    let status = state.map(|s| s.status);
    let color = status_color(status);
    let mut center = vec![
        Span::styled(
            format!("[ {} ]", rule.label(app.scope_file().as_deref())),
            Style::new().fg(color).bold(),
        ),
        Span::raw(" "),
        status_dot(status),
        Span::styled(format!(" {}", status.map_or("?", RuleStatus::label)), color),
    ];
    if let Some(text) = state.and_then(countdown) {
        center.push(Span::styled(format!(" ⏱ {text}"), Color::Yellow));
    } else if rule.delay_on.is_some() || rule.delay_off.is_some() {
        center.push(Span::styled(" ⏱", Color::DarkGray));
    }
    let values = state.map_or(&[][..], |s| &s.inputs[..]);
    inputs_block(app, &rule.inputs, values, depth, center, color)
}

/// Inputs (with their values) feeding into `center`, drawn on the middle
/// line in `color`; inputs that are rules show what feeds them too.
fn inputs_block(
    app: &App,
    inputs: &[RuleInput],
    values: &[Option<Value>],
    depth: usize,
    center: Vec<Span<'static>>,
    color: Color,
) -> Block {
    let rules = &app.automations.rules;
    // The inputs, top to bottom.
    let label_width = inputs
        .iter()
        .filter(|i| !matches!(i.source, InputSource::Rule(_)))
        .map(|i| input_label(app, &i.source).chars().count())
        .max()
        .unwrap_or(0);
    let children: Vec<Block> = inputs
        .iter()
        .enumerate()
        .map(|(n, input)| {
            let value = values.get(n).and_then(Option::as_ref);
            match &input.source {
                InputSource::Rule(name) => {
                    let found = rules.iter().position(|r| r.name.eq_ignore_ascii_case(name));
                    match found {
                        Some(i) if depth < MAX_DEPTH => rule_block(app, i, depth + 1),
                        _ => leaf(name.clone(), 0, value),
                    }
                }
                source => leaf(input_label(app, source), label_width, value),
            }
        })
        .collect();
    let widest = children.iter().map(|c| c.width).max().unwrap_or(0);
    // Stack the inputs, padding each to the widest; the edge leaves each
    // one's output line.
    let mut lines: Vec<Vec<Span<'static>>> = Vec::new();
    let mut outs = Vec::new();
    let several = children.len() > 1;
    for (n, child) in children.into_iter().enumerate() {
        // A blank line between inputs leaves room for the rule between them.
        if several && n > 0 {
            lines.push(vec![Span::raw(" ".repeat(widest + 2))]);
        }
        let start = lines.len();
        outs.push((start + child.out, child.edge));
        for (row, mut spans) in child.lines.into_iter().enumerate() {
            let w = width(&spans);
            if row == child.out {
                spans.push(Span::styled(
                    format!(" {}", "─".repeat(widest - w + 1)),
                    child.edge,
                ));
            } else {
                spans.push(Span::raw(" ".repeat(widest - w + 2)));
            }
            lines.push(spans);
        }
    }
    let (first, last) = (outs[0].0, outs[outs.len() - 1].0);
    let mid = (first + last) / 2;
    let dim = Style::new().fg(Color::DarkGray);
    for (row, spans) in lines.iter_mut().enumerate() {
        let out = outs.iter().find(|(r, _)| *r == row);
        let (ch, style) = match out {
            _ if outs.len() == 1 => match out {
                Some((_, edge)) => ("─", Style::new().fg(*edge)),
                None => (" ", dim),
            },
            Some((_, edge)) => (
                if row == first {
                    "┐"
                } else if row == last {
                    "┘"
                } else if row == mid {
                    "┼"
                } else {
                    "┤"
                },
                Style::new().fg(*edge),
            ),
            None if row > first && row < last => (if row == mid { "├" } else { "│" }, dim),
            None => (" ", dim),
        };
        spans.push(Span::styled(ch, style));
    }
    // The rule (or trigger) itself, on the middle line.
    let line = &mut lines[mid];
    line.push(Span::styled("─▶ ", color));
    line.extend(center);
    let width = lines.iter().map(|l| width(l)).max().unwrap_or(0);
    Block {
        lines,
        width,
        out: mid,
        edge: color,
    }
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

    use crate::app::{AutomationEntry, Screen, Target, UiState};
    use crate::automation::RuleSet;
    use crate::protocol::Request;
    use crate::testkit::Harness;

    const RULES: &str = r#"
        rule("Nobody home", #{
            inputs: #{ hall: value("Hallway/Motion", "occupancy"), door: value("Front door", "contact") },
            when: |i| !i.hall && i.door,
        });
        rule("Door while away", #{
            description: "The back door opens while nobody is home",
            inputs: #{ away: rule_state("Nobody home"), back: value("Back door", "contact") },
            when: |i| i.away && !i.back,
            notify: "Back door opened",
        });
    "#;

    fn harness() -> Harness {
        let mut t = Harness::new();
        for (topic, name, location) in [
            ("home/motion/occupancy", "Motion", Some("Hallway")),
            ("home/front/contact", "Front door", None),
            ("home/back/contact", "Back door", None),
        ] {
            t.message(topic, b"false");
            let id = format!("plain:{}", topic.rsplit_once('/').unwrap().0);
            t.hub
                .request(Request::AddDevice {
                    id,
                    name: name.into(),
                    location: location.map(Into::into),
                })
                .unwrap();
        }
        t.hub.use_rules(RuleSet::compile(RULES).unwrap());
        t.pump();
        t
    }

    #[test]
    fn rules_are_drawn_with_their_inputs() {
        let mut t = harness();
        t.app.screen = Screen::MainMenu;
        t.key(KeyCode::Char('3'));
        assert_eq!(t.app.screen, Screen::Automations);
        // The front door is open: nobody home is off.
        let screen = t.render(140, 24);
        assert!(screen.contains("Rules (2)"), "{screen}");
        assert!(screen.contains("○ Nobody home"), "{screen}");
        assert!(
            screen.contains("Hallway/Motion · occupancy  false"),
            "{screen}"
        );
        assert!(screen.contains("[ Nobody home ] ○ off"), "{screen}");
        assert!(screen.contains("State   off"), "{screen}");

        // The second rule shows the first feeding it, and what it does.
        t.message("home/front/contact", b"true");
        t.message("home/back/contact", b"false");
        t.key(KeyCode::Down);
        let screen = t.render(140, 24);
        assert!(screen.contains("[ Nobody home ] ● on"), "{screen}");
        assert!(screen.contains("[ Door while away ] ● on"), "{screen}");
        assert!(screen.contains("● on ──▶ notified"), "{screen}");
        assert!(screen.contains("Notice  Back door opened"), "{screen}");
        assert!(
            screen.contains("The back door opens while nobody is home"),
            "{screen}"
        );
        assert!(screen.contains("Back door · contact"), "{screen}");

        // The map shows the tree of every rule nothing else uses.
        t.key(KeyCode::Char('m'));
        let map = t.render(140, 24);
        assert!(map.contains("all 2 rules"), "{map}");
        assert!(map.contains("[ Door while away ]"), "{map}");
        assert!(map.contains("Hallway/Motion"), "{map}");
        t.key(KeyCode::Esc);
        assert_eq!(t.app.screen, Screen::MainMenu);
    }

    #[test]
    fn no_rules_and_broken_files_are_explained() {
        let mut t = Harness::new();
        t.app.screen = Screen::Automations;
        let screen = t.render(100, 20);
        assert!(screen.contains("No rules yet"), "{screen}");
        t.app.automations.error = Some("line 3: oops".into());
        let screen = t.render(100, 20);
        assert!(screen.contains("Automations: line 3: oops"), "{screen}");
    }

    #[test]
    fn timers_are_shown() {
        let mut t = harness();
        t.hub.use_rules(
            RuleSet::compile(
                r#"rule("Door open long", #{
                    inputs: #{ door: value("Front door", "contact") },
                    when: |i| !i.door,
                    delay_on: minutes(5),
                    notify: true,
                    repeat: minutes(15),
                });"#,
            )
            .unwrap(),
        );
        t.pump();
        t.app.screen = Screen::Automations;
        t.app.rules_index = 1; // the first rule, under its file
        let screen = t.render(140, 24);
        assert!(
            screen.contains("[ Door open long ] ○ off ⏱ on in 5m"),
            "{screen}"
        );
        assert!(screen.contains("──▶ notify every 15m"), "{screen}");
        assert!(
            screen.contains("Timers  on after 5m · notify again every 15m"),
            "{screen}"
        );
        assert!(screen.contains("Timer   on in 5m"), "{screen}");
    }

    #[test]
    fn timers_are_reset_with_keys() {
        let mut t = harness();
        t.hub.use_rules(
            RuleSet::compile(
                r#"rule("Door open long", #{
                    inputs: #{ door: value("Front door", "contact") },
                    when: |i| !i.door,
                    delay_on: minutes(5),
                    reset: |i| false,
                });"#,
            )
            .unwrap(),
        );
        t.pump();
        t.app.screen = Screen::Automations;
        t.app.rules_index = 1; // the first rule, under its file
        assert!(t.render(140, 24).contains("reset by script"));
        t.key(KeyCode::Char('r'));
        assert_eq!(
            t.app.notice.as_deref(),
            Some("Restarted the delay of test/Door open long")
        );
        // Ending a running delay is asked first; any other key keeps it.
        t.key(KeyCode::Char('c'));
        let screen = t.render(140, 24);
        assert!(
            screen.contains("End the delay of Door open long?"),
            "{screen}"
        );
        assert!(screen.contains("Door open long turns on now."), "{screen}");
        t.key(KeyCode::Char('x'));
        assert_eq!(t.app.notice.as_deref(), Some("The delay keeps running"));
        assert!(!t.render(140, 24).contains("End the delay"));
        assert!(t.render(140, 24).contains("[ Door open long ] ○ off"));
        t.key(KeyCode::Char('c'));
        t.key(KeyCode::Char('y'));
        assert_eq!(
            t.app.notice.as_deref(),
            Some("Ended the delay of test/Door open long")
        );
        assert!(t.render(140, 24).contains("[ Door open long ] ● on"));
        t.key(KeyCode::Char('c'));
        assert_eq!(
            t.app.notice.as_deref(),
            Some("test/Door open long has no timer running")
        );
    }

    #[test]
    fn worked_out_commands_show_their_last_value() {
        let mut t = harness();
        t.hub.use_rules(
            RuleSet::compile(
                r#"
                rule("Back door", #{
                    inputs: #{ back: value("Back door", "contact") },
                    when: |i| !i.back,
                    send_when_on: [ publish("x/back", |i| `back=${i.back}`) ],
                });
                "#,
            )
            .unwrap(),
        );
        t.pump();
        t.app.screen = Screen::Automations;
        t.app.rules_index = 1;
        let screen = t.render(140, 24);
        assert!(
            screen.contains("Sends   publish x/back (when on, from the script, not sent yet)"),
            "{screen}"
        );
        t.message("home/back/contact", b"true");
        t.message("home/back/contact", b"false");
        t.pump();
        let screen = t.render(140, 24);
        assert!(
            screen.contains("Sends   publish x/back back=false (when on, from the script, sent "),
            "{screen}"
        );
    }

    #[test]
    fn variables_are_shown_and_set() {
        let mut t = harness();
        t.hub.use_rules(
            RuleSet::compile(
                r#"
                variable("away", #{ initial: false, description: "Nobody is home" });
                variable("limit", #{ initial: 2 });
                variable("opened", #{ initial: 0 });
                rule("Back door", #{
                    inputs: #{ back: value("Back door", "contact") },
                    when: |i| !i.back,
                    set_when_on: #{ opened: |v, i| v + 1 },
                });
                rule("Often", #{
                    inputs: #{ n: variable("opened"), limit: variable("limit"), away: variable("away") },
                    when: |i| i.away && i.n >= i.limit,
                });
                "#,
            )
            .unwrap(),
        );
        t.pump();
        t.app.screen = Screen::Automations;
        t.app.rules_index = 1; // the first rule, under its file
        t.key(KeyCode::Down);
        let screen = t.render(140, 30);
        assert!(screen.contains("Variables · test.rhai (3)"), "{screen}");
        assert!(screen.contains("away  false"), "{screen}");
        assert!(
            screen.contains("variable opened ← Back door"),
            "the diagram names who sets it: {screen}"
        );
        // Tab goes to the variables; Enter switches a true/false one.
        t.key(KeyCode::Tab);
        let screen = t.render(140, 30);
        assert!(screen.contains("Variable away"), "{screen}");
        assert!(screen.contains("Nobody is home"), "{screen}");
        assert!(screen.contains("Read by   Often"), "{screen}");
        t.key(KeyCode::Enter);
        assert_eq!(t.app.notice.as_deref(), Some("Set away to true"));
        // A number is typed.
        t.key(KeyCode::Down);
        t.key(KeyCode::Enter);
        assert_eq!(t.app.variable_edit.as_deref(), Some("2"));
        t.key(KeyCode::Backspace);
        t.type_text("x");
        t.key(KeyCode::Enter);
        assert_eq!(t.app.notice.as_deref(), Some("limit holds a number"));
        t.key(KeyCode::Backspace);
        t.type_text("0,5");
        assert!(t.render(140, 30).contains("limit  0,5_"));
        t.key(KeyCode::Enter);
        assert_eq!(t.app.notice.as_deref(), Some("Set limit to 0.5"));
        assert_eq!(
            t.hub.rule_states()[1].status,
            crate::automation::RuleStatus::Off,
            "opened 0 < 0.5"
        );
        // Opening the back door counts, and the rule follows.
        t.message("home/back/contact", b"true");
        t.message("home/back/contact", b"false");
        assert!(t.render(140, 30).contains("opened  1"));
        assert_eq!(
            t.hub.rule_states()[1].status,
            crate::automation::RuleStatus::On
        );
    }

    #[test]
    fn files_group_rules_and_variables_and_enumerations_are_picked() {
        let mut t = harness();
        let (set, errors) = RuleSet::compile_files(&[
            (
                "home.rhai",
                r#"
                enumeration("Mode", ["home", "away", "night"], #{ global: true });
                variable("mode", #{ type: "Mode", initial: "home", global: true });
                rule("Away", #{ inputs: #{ m: variable("mode") }, when: |i| i.m == "away" });
                "#,
            ),
            (
                "doors.rhai",
                r#"
                variable("opened", #{ initial: 0 });
                rule("Back door", #{
                    inputs: #{ back: value("Back door", "contact"), away: rule_state("Away") },
                    when: |i| i.away && !i.back,
                    set_when_on: #{ opened: |v, i| v + 1 },
                });
                "#,
            ),
        ]);
        assert!(errors.is_empty(), "{errors:?}");
        t.hub.use_rules(set);
        t.pump();
        t.app.screen = Screen::Automations;
        let screen = t.render(140, 30);
        // Rules under their file, variables under Global and their file.
        let at = |text: &str| {
            screen
                .find(text)
                .unwrap_or_else(|| panic!("{text}: {screen}"))
        };
        assert!(at("home.rhai") < at("○ Away"), "{screen}");
        assert!(at("doors.rhai") < at("○ Back door"), "{screen}");
        assert!(at("│▾ Global") < at("│   mode  home"), "{screen}");
        // Only what's in scope of the selected file (home.rhai): not
        // doors.rhai's own variable.
        assert!(!screen.contains("opened  0"), "{screen}");
        // An enumeration variable: Enter lists its values.
        t.key(KeyCode::Tab);
        let screen = t.render(140, 30);
        assert!(screen.contains("Mode (home, away, night)"), "{screen}");
        assert!(
            screen.contains("global (declared in home.rhai)"),
            "{screen}"
        );
        t.key(KeyCode::Enter);
        assert_eq!(t.app.variable_choice, Some(0));
        assert!(t.render(140, 30).contains("Set mode"));
        t.key(KeyCode::Down);
        t.key(KeyCode::Enter);
        assert_eq!(t.app.notice.as_deref(), Some("Set mode to away"));
        assert_eq!(
            t.hub.rule_states()[0].status,
            crate::automation::RuleStatus::On
        );
        // A rule of the other file: its own variable comes into view
        // (marked as used), and shows the rule there following.
        t.key(KeyCode::Tab);
        t.key(KeyCode::Down);
        t.key(KeyCode::Down);
        t.key(KeyCode::Down);
        assert_eq!(t.app.scope_file().as_deref(), Some("doors.rhai"));
        let screen = t.render(140, 30);
        assert!(screen.contains("Variables · doors.rhai (2)"), "{screen}");
        assert!(screen.contains("opened  1 ◂"), "{screen}");
        t.key(KeyCode::Tab);
        t.key(KeyCode::Down);
        t.key(KeyCode::Down);
        let screen = t.render(140, 30);
        assert!(screen.contains("its file, doors.rhai"), "{screen}");
    }

    #[test]
    fn the_same_names_in_two_files() {
        let mut t = harness();
        let light = |when: &str| {
            format!(
                r#"rule("Light", #{{ inputs: #{{ d: value("Front door", "contact") }}, when: |i| {when} }});"#
            )
        };
        let (set, errors) = RuleSet::compile_files(&[
            ("hall.rhai", &light("true")),
            (
                "bath.rhai",
                &format!(
                    "{}\n{}",
                    light("false"),
                    r#"rule("Both", #{ inputs: #{ h: rule_state("hall/Light"), b: rule_state("Light") },
                                       when: |i| i.h && i.b });"#
                ),
            ),
        ]);
        assert!(errors.is_empty(), "{errors:?}");
        t.hub.use_rules(set);
        t.hub.mqtt("tele/front/door", b"x");
        t.pump();
        t.app.screen = Screen::Automations;
        // Each file lists its own Light by name, with its own state.
        let keys: Vec<_> = t
            .app
            .automations
            .rules
            .iter()
            .map(|r| r.name.clone())
            .collect();
        assert_eq!(keys, ["hall/Light", "bath/Light", "bath/Both"]);
        let both = t
            .app
            .automation_entries()
            .iter()
            .position(|(_, e)| *e == AutomationEntry::Rule(2))
            .unwrap();
        t.app.rules_index = both;
        let screen = t.render(160, 30);
        assert_eq!(
            screen.matches("○ Light").count()
                + screen.matches("● Light").count()
                + screen.matches("◌ Light").count(),
            2,
            "{screen}"
        );
        assert!(!screen.contains("│   ○ hall/Light"), "{screen}");
        // In bath.rhai's diagram: its own Light by name, hall's with its file.
        assert!(screen.contains("[ hall/Light ]"), "{screen}");
        assert!(screen.contains("[ Light ]"), "{screen}");
    }

    #[test]
    fn files_fold_and_are_remembered() {
        let mut t = harness();
        let (set, errors) = RuleSet::compile_files(&[
            (
                "a.rhai",
                r#"rule("Away", #{ inputs: #{ d: value("Front door", "contact") }, when: |i| true });
                   trigger("Rang", #{ inputs: #{ d: value("Front door", "contact") }, notify: "x" });"#,
            ),
            (
                "b.rhai",
                r#"rule("Night", #{ inputs: #{ d: value("Front door", "contact") }, when: |i| false });"#,
            ),
        ]);
        assert!(errors.is_empty(), "{errors:?}");
        t.hub.use_rules(set);
        t.pump();
        let dir = std::env::temp_dir().join(format!("smarthome-fold-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(crate::app::UI_STATE_FILE);
        let _ = std::fs::remove_file(&path);
        t.app.ui_state_path = Some(path.clone());
        // From the menu: the first rule is selected, not its file.
        t.app.screen = Screen::MainMenu;
        t.key(KeyCode::Char('3'));
        assert_eq!(t.app.selected_entry(), Some(AutomationEntry::Rule(0)));
        let screen = t.render(140, 24);
        assert!(
            screen.contains("▾ a.rhai") && screen.contains("▾ b.rhai"),
            "{screen}"
        );
        // ← folds the file it's in and selects the file; a summary shows.
        t.key(KeyCode::Left);
        assert_eq!(t.app.selected_entry(), Some(AutomationEntry::File(0)));
        let screen = t.render(140, 24);
        assert!(
            screen.contains("▸ a.rhai  1 rule · 1 trigger ●"),
            "{screen}"
        );
        assert!(!screen.contains("  ● Away"), "{screen}");
        // The right side lists the file's rules and triggers.
        assert!(screen.contains("● Away  on"), "{screen}");
        assert!(screen.contains("↯ Rang"), "{screen}");
        // Enter opens it again; - folds all, + opens all.
        t.key(KeyCode::Enter);
        assert!(!t.app.ui_state.collapsed.contains("a.rhai"));
        t.key(KeyCode::Char('-'));
        assert_eq!(t.app.automation_entries().len(), 2);
        t.key(KeyCode::Char('+'));
        assert_eq!(t.app.automation_entries().len(), 5);
        // A click on a file's row folds it.
        t.render(140, 24);
        let row = t
            .app
            .hits
            .borrow()
            .iter()
            .find(|h| h.target == Target::Rule(3))
            .map(|h| h.area)
            .unwrap();
        t.app.on_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: row.x + 1,
            row: row.y,
            modifiers: KeyModifiers::NONE,
        });
        assert!(t.app.ui_state.collapsed.contains("b.rhai"));
        // Remembered for the next start.
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(UiState::load(&path).collapsed.len(), 1, "{text}");
        assert!(text.contains("b.rhai"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn variable_groups_fold_and_sit_next_to_the_rules() {
        let mut t = harness();
        let (set, errors) = RuleSet::compile_files(&[
            (
                "a.rhai",
                r#"variable("away", #{ initial: false, global: true });
                   variable("level", #{ initial: 50, min: 0, max: 100, step: 10 });
                   rule("Away", #{ inputs: #{ l: variable("level") }, when: |i| i.l > 60 });"#,
            ),
            ("b.rhai", r#"variable("count", #{ initial: 0 });"#),
        ]);
        assert!(errors.is_empty(), "{errors:?}");
        t.hub.use_rules(set);
        t.pump();
        let dir = std::env::temp_dir().join(format!("smarthome-varfold-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(crate::app::UI_STATE_FILE);
        let _ = std::fs::remove_file(&path);
        t.app.ui_state_path = Some(path.clone());
        t.app.screen = Screen::Automations;
        // Rules | Variables | diagram, side by side from the top.
        let screen = t.render(140, 24);
        let top = screen.lines().next().unwrap();
        assert!(
            top.find("Rules").unwrap() < top.find("Variables").unwrap(),
            "{screen}"
        );
        // In scope of a.rhai: Global and a.rhai's own, not b.rhai's.
        assert!(screen.contains("▾ Global"), "{screen}");
        assert!(!screen.contains("count  0"), "{screen}");
        // Tab lands on the first variable; ←→ still step numbers there.
        t.key(KeyCode::Tab); // Global's away, then a.rhai's group, level
        assert_eq!(t.app.selected_variable(), Some(0));
        t.key(KeyCode::Down);
        assert_eq!(t.app.selected_variable(), None, "a.rhai's group");
        t.key(KeyCode::Down);
        t.key(KeyCode::Right);
        t.pump();
        assert_eq!(
            t.app.variable("a.rhai::level"),
            Some(&crate::node::Value::Number(60.0))
        );
        // ← on a variable steps; on its group's row it folds.
        t.key(KeyCode::Up);
        t.key(KeyCode::Left);
        assert!(t.app.ui_state.collapsed_variables.contains("a.rhai"));
        let screen = t.render(140, 24);
        assert!(screen.contains("▸ a.rhai  1 variable"), "{screen}");
        assert!(!screen.contains("   level  60"), "{screen}");
        // The group's summary on the right: values and who uses them.
        assert!(screen.contains("level  60"), "{screen}");
        assert!(screen.contains("read by Away"), "{screen}");
        // Enter opens it; - folds all, + opens all.
        t.key(KeyCode::Enter);
        assert!(t.app.ui_state.collapsed_variables.is_empty());
        t.key(KeyCode::Char('-'));
        assert_eq!(t.app.variable_entries().len(), 2);
        t.key(KeyCode::Char('+'));
        assert_eq!(t.app.variable_entries().len(), 4);
        // A click on a group's row folds it; the rule box's folds are apart.
        t.render(140, 24);
        let row = t
            .app
            .hits
            .borrow()
            .iter()
            .find(|h| h.target == Target::Variable(0))
            .map(|h| h.area)
            .unwrap();
        t.app.on_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: row.x + 1,
            row: row.y,
            modifiers: KeyModifiers::NONE,
        });
        assert!(t.app.ui_state.collapsed_variables.contains("Global"));
        assert!(t.app.ui_state.collapsed.is_empty());
        // Remembered for the next start.
        assert!(UiState::load(&path).collapsed_variables.contains("Global"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn triggers_are_listed_and_drawn() {
        let mut t = harness();
        let set = RuleSet::compile(
            r#"
            variable("opened", #{ initial: 0 });
            rule("Away", #{ inputs: #{ d: value("Front door", "contact") }, when: |i| i.d });
            trigger("Back opened", #{
                inputs: #{ back: value("Back door", "contact") },
                when:   |i, old| !i.back,
                set:    #{ opened: |v, i| v + 1 },
                notify: "Back door opened",
                restart: ["Away"],
            });
            "#,
        )
        .unwrap();
        t.hub.use_rules(set);
        t.pump();
        t.app.screen = Screen::Automations;
        t.app.rules_index = 1; // the first rule, under its file
        let screen = t.render(170, 30);
        assert!(screen.contains("Rules (1) ↯ 1"), "{screen}");
        assert!(screen.contains("↯ Back opened"), "{screen}");
        // Down selects the trigger, under its rule.
        t.key(KeyCode::Down);
        t.message("home/back/contact", b"false");
        t.pump();
        let screen = t.render(170, 30);
        assert!(screen.contains("[ Back opened ] ↯ 1×"), "{screen}");
        assert!(
            screen.contains("set opened · notify · restart Away"),
            "{screen}"
        );
        assert!(
            screen.contains("1 time since the daemon started"),
            "{screen}"
        );
        assert!(
            screen.contains("opened ← Back opened") || screen.contains("opened  1"),
            "{screen}"
        );
        // r and c are for rules only.
        t.key(KeyCode::Char('r'));
        assert_eq!(t.app.notice, None);
    }

    #[test]
    fn a_variable_set_here_fires_triggers_that_stand_out() {
        let mut t = harness();
        let set = RuleSet::compile(
            r#"
            variable("armed", #{ initial: false });
            trigger("Armed changed", #{
                inputs: #{ a: variable("armed") },
                notify: |i| if i.a { "Armed" } else { "Disarmed" },
            });
            "#,
        )
        .unwrap();
        t.hub.use_rules(set);
        t.pump();
        t.app.screen = Screen::Automations;
        assert!(!t.app.trigger_just_fired("test/Armed changed"));
        // Enter on the variable switches it, which fires the trigger.
        t.key(KeyCode::Tab);
        t.key(KeyCode::Enter);
        t.pump();
        assert_eq!(t.hub.trigger_states()[0].count, 1);
        assert!(t.app.trigger_just_fired("test/Armed changed"));
        let screen = t.render(140, 30);
        assert!(screen.contains("↯ Armed changed 1×"), "{screen}");
        t.key(KeyCode::Enter);
        t.pump();
        assert!(t.render(140, 30).contains("↯ Armed changed 2×"));
    }

    #[test]
    fn number_variables_step_with_the_arrows() {
        let mut t = harness();
        let set =
            RuleSet::compile(r#"variable("level", #{ initial: 90, min: 0, max: 100, step: 5 });"#)
                .unwrap();
        t.hub.use_rules(set);
        t.pump();
        t.app.screen = Screen::Automations;
        t.key(KeyCode::Tab);
        let screen = t.render(140, 30);
        assert!(
            screen.contains("a number from 0 to 100, in steps of 5"),
            "{screen}"
        );
        t.key(KeyCode::Right);
        t.pump();
        t.key(KeyCode::Right);
        t.pump();
        assert_eq!(t.hub.variables()[0].1, crate::node::Value::Number(100.0));
        t.key(KeyCode::Right);
        assert_eq!(
            t.app.notice.as_deref(),
            Some("level is at its highest already")
        );
        t.key(KeyCode::Left);
        t.pump();
        assert_eq!(t.hub.variables()[0].1, crate::node::Value::Number(95.0));
        // Typing a value outside the range is refused.
        t.key(KeyCode::Enter);
        t.clear_input();
        t.type_text("150");
        t.key(KeyCode::Enter);
        t.pump();
        assert_eq!(t.hub.variables()[0].1, crate::node::Value::Number(95.0));
        assert!(
            t.app
                .notice
                .as_deref()
                .unwrap_or("")
                .contains("from 0 to 100, not 150"),
            "{:?}",
            t.app.notice
        );
    }
}
