//! The header over a View, with the Thread's details, and the bottom bar.

use ratatui::Frame;
use ratatui::layout::{Constraint, Flex, Layout, Position, Rect};
use ratatui::style::{Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use super::{ACCENT, Shell, width_of};
use crate::app::{ConnectionState, Hit, Mark, NoticeKind, Toggle, ViewState};
use crate::keymap::Action;
use crate::text::{one_line, truncate};

/// How many lines a Thread's details take up, with the blank one under them.
pub(super) const DETAILS_HEIGHT: u16 = 4;

/// The main column has room for the toggles' names from this width.
const ROOM_FOR_NAMES: u16 = 64;

/// How much of the bottom bar an error gets at least.
const ROOM_FOR_ERROR: usize = 24;

/// The button that shows or hides the sidebar, at the header's left.
const SIDEBAR_BUTTON: &str = " ≡ ";

/// How many parts the bottom bar's left side has when it shows the Tabs, which come last.
const WITH_TABS: usize = 4;

/// The most that the bottom bar shows of a Tab's title.
const TAB_TITLE_WIDTH: usize = 16;

/// nf-md-message_text_outline: the conversation Tab.
const CONVERSATION_TAB: &str = "\u{f036a}";

/// nf-md-bell: a Terminal of the Tab has rung the bell.
const BELL: &str = "\u{f009a}";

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

/// What a click in the header at `at` is on.
pub(super) fn hit_header(
    view: &ViewState<'_>,
    shell: &Shell,
    area: Rect,
    at: Position,
) -> Option<Hit> {
    let button = Span::raw(SIDEBAR_BUTTON).width();
    if usize::from(at.x - area.x) < button {
        return Some(Hit::SidebarButton);
    }
    let mut toggles = toggles(view, shell).into_iter();
    toggles.find_map(|(toggle, _, area)| area.contains(at).then_some(Hit::Toggle(toggle)))
}

/// The button, `Project / parent Thread / title` or in a Subagent View
/// `Project / title / Subagent`, and the toggles.
pub(super) fn draw_header(frame: &mut Frame<'_>, view: &ViewState<'_>, shell: &Shell, area: Rect) {
    let toggles = toggles(view, shell);
    let end = toggles.first().map_or(area.right(), |(.., first)| first.x);
    // The button comes before the names, and a space after them.
    let taken = Span::raw(SIDEBAR_BUTTON).width() + 1;
    let width = usize::from(end.saturating_sub(area.x)).saturating_sub(taken);
    let mut names = Vec::new();
    let subagent = view.open_subagent();
    if let Some(id) = view.open_thread() {
        let thread = view.index.thread(id);
        let project = thread.and_then(|thread| view.index.project_id(thread));
        names.extend(project.map(|id| view.index.project_name(id)));
        let parent = thread.and_then(|thread| thread.parent_id.as_ref());
        let parent = parent.and_then(|id| view.index.thread(id));
        // In a Subagent View, the Thread is what the Subagent belongs to.
        let parent = parent.filter(|_| subagent.is_none());
        names.extend(parent.map(|parent| parent.name().to_owned()));
        names.push(thread.map_or("", |thread| thread.name()).to_owned());
        names.extend(subagent.as_ref().map(|it| it.description.to_owned()));
    } else {
        names.extend(view.project_name());
        names.extend(view.view.map(|page| page.title().to_owned()));
    }
    let mut names: Vec<String> = names.iter().map(|name| one_line(name)).collect();
    // Without room for all of it, the title is what counts.
    let wide = |names: &[String]| Span::raw(names.join(" / ")).width() > width;
    while names.len() > 1 && wide(&names) {
        // A parent Thread gives way first, and else the Project.
        let has_parent = names.len() == 3 && subagent.is_none();
        names.remove(usize::from(has_parent));
    }
    let title = names.pop().unwrap_or_default();
    let before: String = names.iter().map(|name| format!("{name} / ")).collect();
    let room = width.saturating_sub(Span::raw(before.as_str()).width());
    let line = Line::from(vec![
        SIDEBAR_BUTTON.dim(),
        before.dim(),
        truncate(&title, room).bold(),
    ]);
    frame.render_widget(line, area);
    for (toggle, label, area) in toggles {
        let is_on = match toggle {
            Toggle::Details => view.details,
            Toggle::Terminal => {
                let panes = shell.main.as_ref().map(|main| !main.panes.is_empty());
                view.tab_id().is_none() && panes == Some(true)
            }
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

/// Says that the prefix key was pressed, and the space after that.
pub(super) fn prefix_badge() -> [Span<'static>; 2] {
    [" PREFIX ".black().on_yellow().bold(), " ".into()]
}

/// How a message of this kind looks.
pub(super) fn notice_style(kind: NoticeKind) -> Style {
    match kind {
        NoticeKind::Error => Style::new().red(),
        NoticeKind::Prompt => Style::new().yellow().bold(),
        NoticeKind::Info => Style::new(),
    }
}

/// A part of the bottom bar, and what a click on it does.
struct Segment {
    spans: Vec<Span<'static>>,
    hit: Option<Hit>,
}

impl Segment {
    fn new(spans: Vec<Span<'static>>) -> Self {
        Self { spans, hit: None }
    }

    fn chip(spans: Vec<Span<'static>>, hit: Hit) -> Self {
        Self {
            spans,
            hit: Some(hit),
        }
    }
}

/// The Project and Environment, the Thread's place and Tabs, what there is to say, and at the
/// right the prefix key's badge, how much needs the user, and the help key.
fn bottom(view: &ViewState<'_>, width: u16) -> Vec<Segment> {
    let mut right = Vec::new();
    if view.after_prefix {
        right.push(Segment::new(prefix_badge().into()));
    }
    let needs_you = view.index.needs_you().len();
    if needs_you > 0 {
        let count = format!("◆ {needs_you}  ").magenta();
        right.push(Segment::chip(vec![count], Hit::NeedsYou));
    }
    if let Some(key) = view.loaded.keymap.key_for(view.context, Action::Help) {
        let key = format!("{key} keys ").dim();
        right.push(Segment::chip(vec![key], Hit::Help));
    }

    let mut project = Segment::new(Vec::new());
    if let Some(name) = view.project_name() {
        // It leaves room for the rest, however long it is.
        let name = truncate(&one_line(&name), usize::from(width / 4).max(8));
        let spans = vec![format!(" {name} ").reversed().bold(), " ".into()];
        project = Segment::chip(spans, Hit::ProjectPill);
    }
    let mut segments = vec![project, Segment::new(environment(view))];
    if let Some(id) = view.open_thread() {
        let position = view.sidebar().position(id);
        let position =
            position.map_or_else(Vec::new, |(at, of)| vec![format!("  {at}/{of}").dim()]);
        segments.push(Segment::new(position));
        segments.push(Segment::new(tabs(view)));
    }

    let notice = |kind| view.notice.filter(|notice| notice.kind == kind);
    let mut messages = Vec::new();
    let said = |kind| notice(kind).map(|it| Span::styled(one_line(&it.text), notice_style(kind)));
    messages.extend(said(NoticeKind::Error));
    messages.extend(said(NoticeKind::Prompt));
    if let Some(error) = view.config_error {
        messages.push(format!("config.toml: {}", one_line(error)).red());
    }
    let has_to_be_read = !messages.is_empty();
    messages.extend(said(NoticeKind::Info));

    let used =
        |segments: &[Segment]| -> usize { segments.iter().map(|it| width_of(&it.spans)).sum() };
    let room =
        |segments: &[Segment]| usize::from(width).saturating_sub(used(segments) + used(&right) + 1);
    // Where it is tight, the segments give way to what has to be read, the last first.
    while has_to_be_read && segments.len() > 1 && room(&segments) < ROOM_FOR_ERROR {
        segments.pop();
    }
    // There can be many Tabs, so more than the conversation's give way to any message that doesn't
    // fit beside them.
    let has_more = view.layout().is_some_and(|layout| !layout.tabs.is_empty());
    let wanted: usize = messages.iter().map(|it| 2 + it.width()).sum();
    if has_more && segments.len() == WITH_TABS && room(&segments) < wanted {
        segments.pop();
    }
    // Each message gets what the ones before it leave.
    let mut room = room(&segments);
    for message in messages {
        if room < 6 {
            break;
        }
        let text = truncate(&message.content, room - 2);
        let text = Span::styled(text, message.style);
        room -= 2 + text.width();
        segments.push(Segment::new(vec!["  ".into(), text]));
    }
    // What doesn't fit beside the right side is cut off the end of the left.
    let mut left = usize::from(width).saturating_sub(used(&right));
    for span in segments.iter_mut().flat_map(|it| &mut it.spans) {
        if span.width() > left {
            span.content = truncate(&span.content, left).into();
        }
        left -= span.width();
    }
    // What is left between the two sides.
    let gap = usize::from(width).saturating_sub(used(&segments) + used(&right));
    segments.push(Segment::new(vec![" ".repeat(gap).into()]));
    segments.extend(right);
    segments
}

pub(super) fn draw_bottom(frame: &mut Frame<'_>, view: &ViewState<'_>, area: Rect) {
    let segments = bottom(view, area.width).into_iter();
    let spans: Vec<Span<'_>> = segments.flat_map(|it| it.spans).collect();
    frame.render_widget(Line::from(spans), area);
}

/// What a click in the bottom bar at `at` is on.
pub(super) fn hit_bottom(view: &ViewState<'_>, area: Rect, at: Position) -> Option<Hit> {
    let mut x = 0;
    let column = usize::from(at.x - area.x);
    bottom(view, area.width).into_iter().find_map(|segment| {
        let start = x;
        x += width_of(&segment.spans);
        (start..x)
            .contains(&column)
            .then_some(segment.hit)
            .flatten()
    })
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

/// The open Thread's Tabs, each by its number and title, with the open one marked.
fn tabs(view: &ViewState<'_>) -> Vec<Span<'static>> {
    let others = view.layout().into_iter().flat_map(|layout| &layout.tabs);
    let others = others.map(|tab| (Some(&tab.id), one_line(&view.tab_title(tab))));
    let tabs = std::iter::once((None, CONVERSATION_TAB.to_owned())).chain(others);
    let mut spans = vec!["  ".into()];
    spans.extend(tabs.enumerate().map(|(at, (id, title))| {
        let mark = match view.tab_mark(id) {
            Some(Mark::Bell) => format!("{BELL} "),
            Some(Mark::Activity) => "• ".to_owned(),
            None => String::new(),
        };
        let title = truncate(&title, TAB_TITLE_WIDTH);
        let tab = format!(" {} {title} {mark}", at + 1);
        if id == view.tab_id() {
            tab.fg(ACCENT).reversed()
        } else {
            tab.dim()
        }
    }));
    spans
}
