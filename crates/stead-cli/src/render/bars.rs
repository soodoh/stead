//! The header over a View, with the Thread's details, and the bottom bar.

use ratatui::Frame;
use ratatui::layout::{Constraint, Flex, Layout, Rect};
use ratatui::style::Stylize;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use super::{ACCENT, Shell, page_name, spread, width_of};
use crate::app::{ConnectionState, Toggle, ViewState};
use crate::keymap::Action;
use crate::text::{one_line, truncate};

/// How many lines a Thread's details take up, with the blank one under them.
pub(super) const DETAILS_HEIGHT: u16 = 4;

/// The main column has room for the toggles' names from this width.
const ROOM_FOR_NAMES: u16 = 64;

/// How much of the bottom bar an error gets at least.
const ROOM_FOR_ERROR: usize = 24;

/// nf-md-message_text_outline: the conversation Tab.
const CONVERSATION_TAB: &str = "\u{f036a}";

/// The header's toggles, with what each says and where it is.
pub(super) fn toggles(view: &ViewState<'_>, shell: &Shell) -> Vec<(Toggle, &'static str, Rect)> {
    let Some(main) = &shell.main else {
        return Vec::new();
    };
    if view.open_thread().is_none() {
        return Vec::new();
    }
    let has_room = main.header.width >= ROOM_FOR_NAMES;
    let labels = [
        (Toggle::Details, " details ", " i "),
        (Toggle::Terminal, " terminal ", " >_ "),
        (Toggle::Diff, " diff ", " ± "),
    ]
    .map(|(toggle, name, sign)| (toggle, if has_room { name } else { sign }));
    let lengths = labels.map(|(_, label)| Constraint::Length(Span::raw(label).width() as u16));
    let [details, terminal, diff] = Layout::horizontal(lengths)
        .spacing(1)
        .flex(Flex::End)
        .areas(main.header);
    let areas = [details, terminal, diff];
    let toggles = labels.into_iter().zip(areas);
    toggles
        .map(|((toggle, label), area)| (toggle, label, area))
        .collect()
}

/// `Project / parent Thread / title`, and the toggles.
pub(super) fn draw_header(frame: &mut Frame<'_>, view: &ViewState<'_>, shell: &Shell, area: Rect) {
    let toggles = toggles(view, shell);
    let end = toggles.first().map_or(area.right(), |(.., first)| first.x);
    let width = usize::from(end.saturating_sub(area.x)).saturating_sub(2);
    let mut names = Vec::new();
    if let Some(id) = view.open_thread() {
        let thread = view.index.thread(id);
        let project = thread.and_then(|thread| view.index.project_id(thread));
        names.extend(project.map(|id| view.index.project_name(id)));
        let parent = thread.and_then(|thread| thread.parent_id.as_ref());
        let parent = parent.and_then(|id| view.index.thread(id));
        names.extend(parent.map(|parent| parent.name().to_owned()));
        names.push(thread.map_or("", |thread| thread.name()).to_owned());
    } else {
        names.extend(view.project_name());
        names.extend(view.view.map(|page| page_name(page).to_owned()));
    }
    let mut names: Vec<String> = names.iter().map(|name| one_line(name)).collect();
    // Without room for all of it, the title is what counts.
    let wide = |names: &[String]| Span::raw(names.join(" / ")).width() > width;
    if names.len() == 3 && wide(&names) {
        names.remove(1);
    }
    if names.len() == 2 && wide(&names) {
        names.remove(0);
    }
    let title = names.pop().unwrap_or_default();
    let before: String = names.iter().map(|name| format!("{name} / ")).collect();
    let room = width.saturating_sub(Span::raw(before.as_str()).width());
    let line = Line::from(vec![
        " ".into(),
        before.dim(),
        truncate(&title, room).bold(),
    ]);
    frame.render_widget(line, area);
    for (toggle, label, area) in toggles {
        let is_on = match toggle {
            Toggle::Details => view.details,
            // It comes with Terminals (#261).
            Toggle::Terminal => false,
            Toggle::Diff => shell.panel.is_some(),
        };
        let label = if is_on {
            label.fg(ACCENT).reversed()
        } else {
            label.dim()
        };
        frame.render_widget(label, area);
    }
}

/// Where the open Thread runs.
pub(super) fn draw_details(frame: &mut Frame<'_>, view: &ViewState<'_>, area: Rect) {
    let thread = view.open_thread().and_then(|id| view.index.thread(id));
    let Some(thread) = thread else {
        return;
    };
    let environment = view.environment.to_string();
    let lines = [
        ("Directory", thread.cwd.as_str()),
        ("Environment", &environment),
        ("Harness profile", &thread.profile),
    ];
    let lines = lines.map(|(name, value)| {
        let width = usize::from(area.width).saturating_sub(18);
        Line::from(vec![
            format!(" {name:<17}").dim(),
            truncate(&one_line(value), width).into(),
        ])
    });
    frame.render_widget(Paragraph::new(lines.to_vec()), area);
}

/// The Project and Environment, the Thread's place and Tabs, what there is to say, and at the
/// right the prefix key's badge, how much needs the user, and the help key.
pub(super) fn draw_bottom(frame: &mut Frame<'_>, view: &ViewState<'_>, area: Rect) {
    let mut right = Vec::new();
    if view.after_prefix {
        right.extend([" PREFIX ".black().on_yellow().bold(), " ".into()]);
    }
    let needs_you = view.index.needs_you().len();
    if needs_you > 0 {
        right.push(format!("◆ {needs_you}  ").magenta());
    }
    if let Some(key) = view.loaded.keymap.key_for(view.context, Action::Help) {
        right.push(format!("{key} keys ").dim());
    }

    let mut project = Vec::new();
    if let Some(name) = view.project_name() {
        // It leaves room for the rest, however long it is.
        let name = truncate(&one_line(&name), usize::from(area.width / 4).max(8));
        project.extend([format!(" {name} ").reversed().bold(), " ".into()]);
    }
    let mut segments = vec![project, environment(view)];
    if let Some(id) = view.open_thread() {
        let position = view.sidebar().position(id);
        segments
            .push(position.map_or_else(Vec::new, |(at, of)| vec![format!("  {at}/{of}").dim()]));
        segments.push(tabs());
    }

    let mut messages = Vec::new();
    if let Some(notice) = view.notice.filter(|notice| notice.is_error) {
        messages.push(one_line(&notice.text).red());
    }
    if let Some(error) = view.config_error {
        messages.push(format!("config.toml: {}", one_line(error)).red());
    }
    let has_error = !messages.is_empty();
    if let Some(notice) = view.notice.filter(|notice| !notice.is_error) {
        messages.push(one_line(&notice.text).into());
    }

    let room = |segments: &[Vec<Span<'_>>]| {
        let used: usize = segments.iter().map(|segment| width_of(segment)).sum();
        usize::from(area.width).saturating_sub(used + width_of(&right) + 1)
    };
    // An error has to be read, so where it is tight the segments give way to it, the last first.
    while has_error && segments.len() > 1 && room(&segments) < ROOM_FOR_ERROR {
        segments.pop();
    }
    // Each message gets what the ones before it leave.
    let mut room = room(&segments);
    let mut left = segments.concat();
    for message in messages {
        if room < 6 {
            break;
        }
        let text = truncate(&message.content, room - 2);
        let text = Span::styled(text, message.style);
        room -= 2 + text.width();
        left.extend(["  ".into(), text]);
    }
    frame.render_widget(spread(left, right, area.width), area);
}

/// The Environment, and whether it can be reached.
fn environment(view: &ViewState<'_>) -> Vec<Span<'static>> {
    let name = view.environment.to_string();
    match view.connection {
        ConnectionState::Connected => vec!["● ".green(), name.dim()],
        ConnectionState::Connecting => vec!["○ ".yellow(), format!("{name} connecting").yellow()],
        ConnectionState::Reconnecting => {
            vec!["○ ".yellow(), format!("{name} reconnecting").yellow()]
        }
    }
}

/// The open Thread's Tabs. The conversation is the only one until there are Terminals (#130).
fn tabs() -> Vec<Span<'static>> {
    vec![
        "  ".into(),
        format!(" 1 {CONVERSATION_TAB} ").fg(ACCENT).reversed(),
    ]
}
