//! Draws the Thread options popup (`Popup::ThreadOptions`) and resolves mouse clicks inside it.

use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr;

use super::popup::{draw_frame, frame_of, inside, mark};
use super::statusline::{choice_display_name, option_display_name};
use super::{ACCENT, gutter, spread};
use crate::app::{
    Choice, OptionEditor, ThreadOptionField, ThreadOptionHit, ThreadOptionsState, ViewState,
    access_level_label, default_effort, effort_choices, effort_levels, format_option_value,
    profile_candidates, profile_switch_warnings, supported_access_levels, thread_option_fields,
};
use crate::text::{one_line, truncate, truncate_start, wrap};

const WIDTH: u16 = 76;

struct LaidOut {
    outer: Rect,
    title: String,
    footer: &'static str,
    lines: Vec<(Line<'static>, Option<ThreadOptionHit>)>,
    header_count: usize,
    first: usize,
    cursor: Option<(u16, u16)>,
}

/// Draws the Thread options popup over `area`.
pub(super) fn draw(
    frame: &mut Frame<'_>,
    view: &ViewState<'_>,
    state: &ThreadOptionsState,
    area: Rect,
) {
    let laid = layout(view, state, area);
    draw_frame(frame, laid.outer, &laid.title, laid.footer);
    let inner = inside(laid.outer);
    let mut lines = laid.lines;
    let pinned = laid.header_count.min(inner.height.into());
    let header_end = laid.header_count.min(lines.len());
    let body = lines.split_off(header_end);
    lines.truncate(pinned);
    let choice_room = usize::from(inner.height).saturating_sub(pinned);
    let visible_lines: Vec<Line<'static>> = lines
        .into_iter()
        .chain(body.into_iter().skip(laid.first).take(choice_room))
        .map(|(line, _)| line)
        .collect();
    frame.render_widget(Paragraph::new(visible_lines), inner);
    if let Some((col, row)) = laid.cursor
        && inner.height > row
    {
        frame.set_cursor_position(Position {
            x: inner
                .x
                .saturating_add(col)
                .min(inner.right().saturating_sub(1)),
            y: inner.y.saturating_add(row),
        });
    }
}

/// Returns `(outer_rect, hit)` for mouse hit-testing inside the Thread options popup.
pub(super) fn hit(
    view: &ViewState<'_>,
    state: &ThreadOptionsState,
    area: Rect,
    at: Position,
) -> (Rect, Option<ThreadOptionHit>) {
    let laid = layout(view, state, area);
    let inner = inside(laid.outer);
    if inner.contains(at) {
        let row = usize::from(at.y - inner.y);
        let pinned = laid.header_count.min(inner.height.into());
        let idx = if row < pinned {
            row
        } else {
            laid.header_count + laid.first + (row - pinned)
        };
        if let Some((_, Some(target))) = laid.lines.get(idx) {
            return (laid.outer, Some(target.clone()));
        }
    }
    (laid.outer, None)
}

fn layout(view: &ViewState<'_>, state: &ThreadOptionsState, area: Rect) -> LaidOut {
    let inner_width = area.width.min(WIDTH).saturating_sub(2);
    match &state.editing {
        None => overview(view, state, area, inner_width),
        Some(editor) => edit_view(view, editor, area, inner_width),
    }
}

fn overview(view: &ViewState<'_>, state: &ThreadOptionsState, area: Rect, width: u16) -> LaidOut {
    let Some((_, record)) = view.open_thread_record() else {
        let outer = frame_of(area, 1);
        return LaidOut {
            outer,
            title: "Thread options".to_owned(),
            footer: "Esc closes",
            lines: vec![(Line::from(" No Thread is open").dim(), None)],
            header_count: 0,
            first: 0,
            cursor: None,
        };
    };
    let fields = thread_option_fields(view);
    let mut lines: Vec<(Line<'static>, Option<ThreadOptionHit>)> = Vec::new();
    let mut focus_range = (0usize, 0usize);
    let desc_room = usize::from(width).saturating_sub(3).max(1);

    for field in fields {
        let is_focused = field == state.focused;
        let hit = ThreadOptionHit::Row(field.clone());
        let start = lines.len();
        match &field {
            ThreadOptionField::Profile => {
                let value = match view.settings.profile_info(&record.profile) {
                    Some((harness, Some(name))) if !name.trim().is_empty() => {
                        format!(
                            "{} · {} ({harness})",
                            one_line(&record.profile),
                            one_line(name)
                        )
                    }
                    Some((harness, _)) => format!("{} ({harness})", one_line(&record.profile)),
                    None => one_line(&record.profile),
                };
                lines.push((kv_line("Profile", &value, is_focused, width), Some(hit)));
            }
            ThreadOptionField::Model => {
                let value = match record.model.as_deref().filter(|m| !m.trim().is_empty()) {
                    Some(model) => one_line(model),
                    None => match view.default_model_id() {
                        Some(def) => format!("default ({})", one_line(def)),
                        None => "default".to_owned(),
                    },
                };
                lines.push((kv_line("Model", &value, is_focused, width), Some(hit)));
            }
            ThreadOptionField::Effort => {
                let value = match record.effort.as_deref().filter(|e| !e.trim().is_empty()) {
                    Some(effort) => one_line(effort),
                    None => match default_effort(view) {
                        Some(def) => format!("default ({})", one_line(def)),
                        None => "default".to_owned(),
                    },
                };
                lines.push((kv_line("Effort", &value, is_focused, width), Some(hit)));
            }
            ThreadOptionField::AccessLevel => {
                let value = access_level_label(record.access_level);
                lines.push((kv_line("Access level", value, is_focused, width), Some(hit)));
            }
            ThreadOptionField::PlanMode => {
                let value = if record.plan_mode { "on" } else { "off" };
                lines.push((kv_line("Plan mode", value, is_focused, width), Some(hit)));
            }
            ThreadOptionField::ModelOption(id) => {
                let Some(option) = record
                    .offered_model_options
                    .iter()
                    .find(|opt| opt.id == *id)
                else {
                    continue;
                };
                let name = option_display_name(option);
                let chosen = record.model_options.get(&option.id);
                let in_force = option.value.as_ref();
                let held_back = option
                    .held_back
                    .as_deref()
                    .filter(|r| !r.trim().is_empty())
                    .map(one_line);
                let mut status_notes: Vec<(String, Color)> = Vec::new();
                let value_text = match (in_force, chosen) {
                    (Some(force), Some(ch)) if force != ch => {
                        let f = format_option_value(option, force);
                        let c = format_option_value(option, ch);
                        if let Some(reason) = held_back {
                            status_notes.push((format!("held back: {reason}"), Color::Yellow));
                        } else {
                            status_notes.push(("from the next message".to_owned(), Color::Yellow));
                        }
                        format!("{f} → {c}")
                    }
                    (Some(force), _) => {
                        if let Some(reason) = held_back {
                            status_notes.push((format!("held back: {reason}"), Color::Yellow));
                        }
                        format_option_value(option, force)
                    }
                    (None, Some(ch)) => {
                        status_notes
                            .push(("not checked for this model".to_owned(), Color::DarkGray));
                        if let Some(reason) = held_back {
                            status_notes.push((format!("held back: {reason}"), Color::Yellow));
                        }
                        format_option_value(option, ch)
                    }
                    (None, None) => {
                        status_notes
                            .push(("not checked for this model".to_owned(), Color::DarkGray));
                        if let Some(reason) = held_back {
                            status_notes.push((format!("held back: {reason}"), Color::Yellow));
                        }
                        if option.choices.is_empty() {
                            "off".to_owned()
                        } else {
                            choice_display_name(option, &option.choices[0].value)
                        }
                    }
                };
                lines.push((
                    kv_line(&name, &value_text, is_focused, width),
                    Some(hit.clone()),
                ));
                for (note, color) in status_notes {
                    for wrapped in wrap(&note, desc_room) {
                        lines.push((
                            Line::from(vec![
                                gutter(""),
                                Span::styled(wrapped, Style::new().fg(color)),
                            ]),
                            Some(hit.clone()),
                        ));
                    }
                }
                if !option.description.trim().is_empty() {
                    let desc = one_line(&option.description);
                    for wrapped in wrap(&desc, desc_room) {
                        lines.push((
                            Line::from(vec![gutter(""), wrapped.dim()]),
                            Some(hit.clone()),
                        ));
                    }
                }
            }
        }
        if is_focused {
            focus_range = (start, lines.len().saturating_sub(1));
        }
    }

    let outer = frame_of(area, lines.len());
    let visible = usize::from(inside(outer).height);
    let first = scroll_for(focus_range.0, focus_range.1, visible);
    LaidOut {
        outer,
        title: "Thread options".to_owned(),
        footer: "Enter edits · Space toggles · Esc closes",
        lines,
        header_count: 0,
        first,
        cursor: None,
    }
}

fn edit_view(view: &ViewState<'_>, editor: &OptionEditor, area: Rect, width: u16) -> LaidOut {
    let room = usize::from(width).saturating_sub(3).max(1);
    let Some((_, record)) = view.open_thread_record() else {
        let outer = frame_of(area, 1);
        return LaidOut {
            outer,
            title: "Thread options".to_owned(),
            footer: "Esc back",
            lines: vec![(Line::from(" No Thread is open").dim(), None)],
            header_count: 0,
            first: 0,
            cursor: None,
        };
    };

    let mut lines: Vec<(Line<'static>, Option<ThreadOptionHit>)> = Vec::new();
    let mut header_count = 0usize;
    let mut cursor = None;
    let mut selected_line = 0usize;
    let (title, footer): (String, &'static str) = match editor {
        OptionEditor::Profile { query, selected } => {
            let shown_query = truncate_start(query, room);
            lines.push((
                Line::from(vec![gutter("›").fg(ACCENT), shown_query.clone().into()]),
                None,
            ));
            cursor = Some((
                2 + u16::try_from(shown_query.width()).unwrap_or(u16::MAX),
                0,
            ));
            let candidates = profile_candidates(view, query);
            let at = (*selected).min(candidates.len().saturating_sub(1));
            if let Some(target) = candidates.get(at) {
                for warning in profile_switch_warnings(view, &record.profile, target) {
                    for wrapped in wrap(warning, room) {
                        lines.push((Line::from(vec![gutter(""), wrapped.yellow()]), None));
                    }
                }
            }
            lines.push((Line::default(), None));
            header_count = lines.len();
            if candidates.is_empty() {
                let empty = if view.settings.is_loading_harnesses() {
                    "Loading profiles…"
                } else {
                    "No matching profiles"
                };
                lines.push((Line::from(format!("  {empty}")).dim(), None));
            } else {
                for (index, slug) in candidates.iter().enumerate() {
                    let is_selected = index == at;
                    if is_selected {
                        selected_line = lines.len();
                    }
                    let info = view.settings.profile_info(slug);
                    let name = match info.and_then(|(_, n)| n).filter(|n| !n.trim().is_empty()) {
                        Some(n) => format!("{slug} · {}", one_line(n)),
                        None => one_line(slug),
                    };
                    let harness = info.map_or("", |(h, _)| h);
                    let right = match (harness, *slug == record.profile) {
                        ("", true) => "current".to_owned(),
                        (h, true) => format!("{h} · current"),
                        (h, false) => h.to_owned(),
                    };
                    lines.push((
                        choice_line(&name, &right, is_selected, width),
                        Some(ThreadOptionHit::Choice(index)),
                    ));
                }
            }
            (
                "Thread options · Profile".to_owned(),
                "Enter selects · Esc back",
            )
        }
        OptionEditor::Model { query, selected } => {
            let shown_query = truncate_start(query, room);
            lines.push((
                Line::from(vec![gutter("›").fg(ACCENT), shown_query.clone().into()]),
                None,
            ));
            cursor = Some((
                2 + u16::try_from(shown_query.width()).unwrap_or(u16::MAX),
                0,
            ));
            if let Some((status, is_warning)) = model_status(view) {
                let text = truncate(&status, room);
                let line = Line::from(format!(" {text}"));
                lines.push((
                    if is_warning {
                        line.yellow()
                    } else {
                        line.dim()
                    },
                    None,
                ));
            }
            lines.push((Line::default(), None));
            header_count = lines.len();
            let choices = view.model_choices(query);
            let at = (*selected).min(choices.len().saturating_sub(1));
            let current = record.model.as_deref().unwrap_or_default();
            for (index, choice) in choices.iter().enumerate() {
                let is_selected = index == at;
                if is_selected {
                    selected_line = lines.len();
                }
                let (label, right) = match choice {
                    Choice::Model(id) if id.is_empty() => {
                        let right = match (view.default_model_id(), current.is_empty()) {
                            (Some(def), true) => format!("{def} · current"),
                            (Some(def), false) => def.to_owned(),
                            (None, true) => "current".to_owned(),
                            (None, false) => "harness default".to_owned(),
                        };
                        ("Default".to_owned(), right)
                    }
                    Choice::Model(id) => {
                        let info = view.model_info(id);
                        let mut name = info.map_or_else(|| one_line(id), |i| one_line(&i.name));
                        if info.is_some_and(|i| i.favorite) {
                            name = format!("★ {name}");
                        }
                        let mut tags = Vec::new();
                        if info.is_some_and(|i| i.custom) {
                            tags.push("custom");
                        }
                        if id == current {
                            tags.push("current");
                        }
                        let right = if tags.is_empty() {
                            one_line(id)
                        } else {
                            format!("{} · {}", one_line(id), tags.join(" · "))
                        };
                        (name, right)
                    }
                    Choice::ModelCustom(id) => {
                        (format!("Use \"{}\"", one_line(id)), "custom".to_owned())
                    }
                    _ => continue,
                };
                lines.push((
                    choice_line(&label, &right, is_selected, width),
                    Some(ThreadOptionHit::Choice(index)),
                ));
            }
            (
                "Thread options · Model".to_owned(),
                "Enter picks · type any model · Esc back",
            )
        }
        OptionEditor::Effort { query, selected } => {
            let levels = effort_levels(view);
            let free_text = levels.is_none();
            let shown_query = truncate_start(query, room);
            lines.push((
                Line::from(vec![gutter("›").fg(ACCENT), shown_query.clone().into()]),
                None,
            ));
            cursor = Some((
                2 + u16::try_from(shown_query.width()).unwrap_or(u16::MAX),
                0,
            ));
            if free_text {
                lines.push((
                    Line::from(" Effort levels unknown; type a value (empty for default)").dim(),
                    None,
                ));
            } else if matches!(levels, Some([])) {
                lines.push((Line::from(" This model takes no effort level").dim(), None));
            }
            lines.push((Line::default(), None));
            header_count = lines.len();
            let choices = effort_choices(view, query);
            let at = (*selected).min(choices.len().saturating_sub(1));
            let current = record.effort.as_deref().unwrap_or_default();
            let default = default_effort(view);
            if choices.is_empty() {
                lines.push((Line::from("  No matching effort levels").dim(), None));
            } else {
                for (index, level) in choices.iter().enumerate() {
                    let is_selected = index == at;
                    if is_selected {
                        selected_line = lines.len();
                    }
                    let (label, right) = if level.is_empty() {
                        let right = match (default, current.is_empty()) {
                            (Some(def), true) => format!("{def} · current"),
                            (Some(def), false) => def.to_owned(),
                            (None, true) => "current".to_owned(),
                            (None, false) => "harness default".to_owned(),
                        };
                        ("Default".to_owned(), right)
                    } else {
                        let mut tags = Vec::new();
                        if default == Some(level.as_str()) {
                            tags.push("default");
                        }
                        if level == current {
                            tags.push("current");
                        }
                        let label = if free_text {
                            format!("Use \"{}\"", one_line(level))
                        } else {
                            one_line(level)
                        };
                        (label, tags.join(" · "))
                    };
                    lines.push((
                        choice_line(&label, &right, is_selected, width),
                        Some(ThreadOptionHit::Choice(index)),
                    ));
                }
            }
            let footer = if free_text {
                "Enter sets · Esc back"
            } else {
                "Enter picks · Esc back"
            };
            ("Thread options · Effort".to_owned(), footer)
        }
        OptionEditor::ModelOptionChoice { id, selected } => {
            let Some(option) = record
                .offered_model_options
                .iter()
                .find(|opt| opt.id == *id)
            else {
                let outer = frame_of(area, 1);
                return LaidOut {
                    outer,
                    title: "Thread options".to_owned(),
                    footer: "Esc back",
                    lines: vec![(Line::from(" Option is no longer offered").dim(), None)],
                    header_count: 0,
                    first: 0,
                    cursor: None,
                };
            };
            if !option.description.trim().is_empty() {
                for wrapped in wrap(&one_line(&option.description), room) {
                    lines.push((Line::from(format!(" {wrapped}")).dim(), None));
                }
                lines.push((Line::default(), None));
            }
            header_count = lines.len();
            let at = (*selected).min(option.choices.len().saturating_sub(1));
            let active = record
                .model_options
                .get(&option.id)
                .or(option.value.as_ref());
            for (index, choice) in option.choices.iter().enumerate() {
                let is_selected = index == at;
                if is_selected {
                    selected_line = lines.len();
                }
                let is_current = matches!(
                    active,
                    Some(stead_protocol::thread::ModelOptionValue::Choice(val))
                        if *val == choice.value
                );
                let mut tags = Vec::new();
                if index == 0 {
                    tags.push("first");
                }
                if is_current {
                    tags.push("current");
                }
                let label = choice_display_name(option, &choice.value);
                lines.push((
                    choice_line(&label, &tags.join(" · "), is_selected, width),
                    Some(ThreadOptionHit::Choice(index)),
                ));
            }
            let title = option_display_name(option);
            (
                format!("Thread options · {title}"),
                "Enter selects · Esc back",
            )
        }
        OptionEditor::AccessLevel { selected } => {
            let levels = supported_access_levels(record);
            let at = (*selected).min(levels.len().saturating_sub(1));
            for (index, &level) in levels.iter().enumerate() {
                let is_selected = index == at;
                if is_selected {
                    selected_line = lines.len();
                }
                let right = if level == record.access_level {
                    "current"
                } else {
                    ""
                };
                lines.push((
                    choice_line(access_level_label(level), right, is_selected, width),
                    Some(ThreadOptionHit::Choice(index)),
                ));
            }
            (
                "Thread options · Access level".to_owned(),
                "Enter selects · Esc back",
            )
        }
    };

    let outer = frame_of(area, lines.len());
    let visible = usize::from(inside(outer).height);
    let pinned = header_count.min(visible);
    let choice_room = visible.saturating_sub(pinned);
    let total_choices = lines.len().saturating_sub(header_count);
    let first = if selected_line < header_count || choice_room == 0 || total_choices <= choice_room
    {
        0
    } else {
        let selected_choice = selected_line - header_count;
        (selected_choice + 1)
            .saturating_sub(choice_room)
            .min(total_choices.saturating_sub(choice_room))
    };
    LaidOut {
        outer,
        title,
        footer,
        lines,
        header_count,
        first,
        cursor,
    }
}

fn kv_line(label: &str, value: &str, is_focused: bool, width: u16) -> Line<'static> {
    let label_span = if is_focused {
        one_line(label).bold()
    } else {
        one_line(label).into()
    };
    let value_text = truncate(&one_line(value), usize::from(width) / 2);
    let right = vec![Span::raw(format!(" {value_text} ")).dim()];
    let line = spread(vec![mark(is_focused), label_span], right, width);
    if is_focused { line.reversed() } else { line }
}

fn choice_line(label: &str, right: &str, is_selected: bool, width: u16) -> Line<'static> {
    let right = truncate(&one_line(right), usize::from(width) / 2);
    let right_spans = if right.is_empty() {
        Vec::new()
    } else {
        vec![Span::raw(format!(" {right} ")).dim()]
    };
    let line = spread(
        vec![mark(is_selected), one_line(label).into()],
        right_spans,
        width,
    );
    if is_selected { line.reversed() } else { line }
}

fn model_status(view: &ViewState<'_>) -> Option<(String, bool)> {
    let profile = view
        .open_thread_record()
        .map(|(_, thread)| thread.profile.as_str())
        .unwrap_or_default();
    match view.model_list_state(profile) {
        Some(state) if state.loading => Some(("Loading models…".to_owned(), false)),
        Some(state) if let Some(error) = &state.error => Some((one_line(error), true)),
        Some(state) if state.models.iter().any(|model| !model.hidden) => None,
        _ => Some(("No models listed; type a model id".to_owned(), false)),
    }
}

fn scroll_for(start: usize, end: usize, visible: usize) -> usize {
    if visible == 0 || end < visible {
        0
    } else if end.saturating_sub(start) >= visible {
        start
    } else {
        (end + 1).saturating_sub(visible)
    }
}
