//! The header over a View, with the Thread's details, and the bottom bar.

use ratatui::Frame;
use ratatui::layout::{Constraint, Flex, Layout, Position, Rect};
use ratatui::style::{Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use super::hyperlink::{self, Link};
use super::sidebar::pull_request_color;
use super::statusline::harness_badge;
use super::{ACCENT, Shell, width_of};
use crate::app::{ConnectionState, Hit, Mark, Notice, NoticeKind, Toggle, ViewState};
use crate::keymap::Action;
use crate::text::{one_line, truncate};

/// How many lines a Thread's details take up, with the blank one under them.
pub(super) const DETAILS_HEIGHT: u16 = 4;

/// The main column has room for the toggles' names from this width.
const ROOM_FOR_NAMES: u16 = 64;

/// How much of the bottom bar an error gets at least.
const ROOM_FOR_ERROR: usize = 24;

/// The columns of its title that the open Tab keeps beside a message that would take more.
const OPEN_TITLE_LEAST: usize = 16;

/// The button that shows or hides the sidebar, at the header's left.
const SIDEBAR_BUTTON: &str = " ≡ ";

/// nf-md-bell: a Terminal of the Tab has rung the bell.
const BELL_MARK: &str = "\u{f009a} ";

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
/// `Project / title / Subagent`, the Thread's git status, and the toggles. Where the git status
/// doesn't fit beside the title, it goes on the `rule` under the header.
pub(super) fn draw_header(
    frame: &mut Frame<'_>,
    view: &ViewState<'_>,
    shell: &Shell,
    area: Rect,
    rule: Rect,
) {
    let toggles = toggles(view, shell);
    let end = toggles.first().map_or(area.right(), |(.., first)| first.x);
    let mut badge_spans = Vec::new();
    if let Some(id) = view.open_thread()
        && let Some(thread) = view.index.thread(id)
    {
        let badge = harness_badge(&view.loaded.config.harness, thread.harness());
        badge_spans.push(Span::styled(format!("{} ", badge.icon), badge.color));
        if let Some(label) = badge.label {
            badge_spans.push(Span::styled(format!("{label} "), badge.color));
        }
    }
    let badge_width = width_of(&badge_spans);
    // The button comes before the badge and names, and a space after them.
    let taken = Span::raw(SIDEBAR_BUTTON).width() + badge_width + 1;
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
    // The git status goes beside the names only if all of them leave it room.
    let git = git_status(view, usize::MAX);
    let beside = git.as_ref().map_or(0, |git| width_of(&git.spans) + 2);
    let wide = |names: &[String]| Span::raw(names.join(" / ")).width();
    let in_header = wide(&names) + beside <= width;
    // Without room for all of it, the title is what counts.
    while names.len() > 1 && wide(&names) > width {
        // A parent Thread gives way first, and else the Project.
        let has_parent = names.len() == 3 && subagent.is_none();
        names.remove(usize::from(has_parent));
    }
    let title = names.pop().unwrap_or_default();
    let before: String = names.iter().map(|name| format!("{name} / ")).collect();
    let room = width.saturating_sub(Span::raw(before.as_str()).width());
    let mut spans = vec![SIDEBAR_BUTTON.dim()];
    spans.extend(badge_spans);
    spans.push(before.dim());
    spans.push(truncate(&title, room).bold());
    match git {
        Some(git) if in_header => {
            spans.push("  ".into());
            let start = width_of(&spans);
            frame.render_widget(
                Line::from(
                    spans
                        .into_iter()
                        .chain(git.spans.clone())
                        .collect::<Vec<_>>(),
                ),
                area,
            );
            git.link(frame, area, start);
        }
        _ => {
            frame.render_widget(Line::from(spans), area);
            // A column of the rule shows at each end, and one around the status.
            if let Some(git) = git_status(view, usize::from(rule.width).saturating_sub(4)) {
                let status = [" ".into()].into_iter().chain(git.spans.clone());
                let status = Line::from(status.chain([" ".into()]).collect::<Vec<_>>());
                let inner = Rect {
                    x: rule.x.saturating_add(1),
                    width: u16::try_from(status.width()).unwrap_or(rule.width),
                    ..rule
                }
                .intersection(rule);
                frame.render_widget(status, inner);
                git.link(frame, inner, 1);
            }
        }
    }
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

/// What the header says of the open Thread's git status.
struct GitSpans {
    spans: Vec<Span<'static>>,
    /// Where the pull request's badge starts in them.
    badge_at: usize,
    /// Its width, and where it leads.
    badge: Option<(usize, String)>,
}

impl GitSpans {
    /// Makes the badge a link, where the spans were drawn `at` columns into `area`.
    fn link(&self, frame: &mut Frame<'_>, area: Rect, at: usize) {
        let link = self.badge.as_ref().and_then(|(width, url)| {
            let start = at + self.badge_at;
            Link::new(start..start + width, url)
        });
        if let Some(link) = link {
            hyperlink::write(frame.buffer_mut(), area, &[link]);
        }
    }
}

/// The branch, how many files are dirty, how far it is ahead and behind its upstream, and the
/// pull request, in at most `room` columns. The branch gives way to the rest.
fn git_status(view: &ViewState<'_>, room: usize) -> Option<GitSpans> {
    let id = view.open_thread()?;
    let status = view.index.git_status(id)?;
    let mut counts = Vec::new();
    if status.dirty_count > 0 {
        counts.push(format!(" ●{}", status.dirty_count).yellow());
    }
    if let Some(ahead) = status.ahead.filter(|ahead| *ahead > 0) {
        counts.push(format!(" ↑{ahead}").green());
    }
    if let Some(behind) = status.behind.filter(|behind| *behind > 0) {
        counts.push(format!(" ↓{behind}").red());
    }
    let badge = status.pull_request.map(|pull_request| {
        let color = pull_request_color(pull_request.state);
        let url = view.index.badge_card(id).map(|card| card.url.clone());
        (format!("#{}", pull_request.number).fg(color), url)
    });
    let badge_width = badge.as_ref().map_or(0, |(badge, _)| badge.width() + 1);
    let taken = width_of(&counts) + badge_width;
    let branch = status
        .branch
        .as_deref()
        .map_or_else(|| "detached".to_owned(), one_line);
    let branch = truncate(&branch, room.saturating_sub(taken));
    let mut spans = vec![branch.dim()];
    spans.extend(counts);
    let mut badge_at = 0;
    let mut link = None;
    if let Some((badge, url)) = badge {
        spans.push(" ".into());
        badge_at = width_of(&spans);
        link = url.map(|url| (badge.width(), url));
        spans.push(badge);
    }
    (width_of(&spans) <= room).then_some(GitSpans {
        spans,
        badge_at,
        badge: link,
    })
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
    badge(" PREFIX ")
}

/// Says which keys the next presses are, and the space after that.
fn badge(mode: &'static str) -> [Span<'static>; 2] {
    [mode.black().on_yellow().bold(), " ".into()]
}

/// How a message of this kind looks.
pub(super) fn notice_style(kind: NoticeKind) -> Style {
    match kind {
        NoticeKind::Error => Style::new().red(),
        NoticeKind::Prompt => Style::new().yellow().bold(),
        NoticeKind::Info => Style::new(),
    }
}

/// A notice as it goes after what else a header says, where the bottom bar is covered.
pub(super) fn notice_in_header(notice: &Notice) -> Span<'static> {
    let text = format!("  {}", one_line(&notice.text));
    Span::styled(text, notice_style(notice.kind))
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
    } else if view.resizing {
        right.push(Segment::new(badge(" RESIZE ").into()));
    }
    // What says that Steady stopped, and how to start it, needs the room of what else is there.
    let is_stopped = view.connection == ConnectionState::Stopped;
    let needs_you = view.index.needs_you().len();
    if needs_you > 0 && !is_stopped {
        let count = format!("◆ {needs_you}  ").magenta();
        right.push(Segment::chip(vec![count], Hit::NeedsYou));
    }
    if let Some(key) = view.loaded.keymap.key_for(view.context, Action::Help) {
        let key = format!("{key} keys ").dim();
        right.push(Segment::chip(vec![key], Hit::Help));
    }

    let mut project = Segment::new(Vec::new());
    if let Some(name) = view.project_name().filter(|_| !is_stopped) {
        // It leaves room for the rest, however long it is.
        let name = truncate(&one_line(&name), usize::from(width / 4).max(8));
        let spans = vec![format!(" {name} ").reversed().bold(), " ".into()];
        project = Segment::chip(spans, Hit::ProjectPill);
    }
    let mut segments = vec![project, Segment::new(environment(view))];
    // The Tabs, and which of the segments is theirs.
    let mut tabs = None;
    if let Some(id) = view.open_thread() {
        let position = view.sidebar().position(id);
        let position =
            position.map_or_else(Vec::new, |(at, of)| vec![format!("  {at}/{of}").dim()]);
        segments.push(Segment::new(position));
        let strip = TabStrip::new(view);
        // Until the messages have their place, only the open one is sure of its own.
        let least = strip.spans_within(strip.least_width());
        tabs = Some((segments.len(), strip));
        segments.push(Segment::new(least));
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
    let wanted: usize = messages.iter().map(|it| 2 + it.width()).sum();
    if let Some((at, strip)) = tabs.filter(|(at, _)| *at < segments.len()) {
        // There can be many, so they give way to any message that doesn't fit beside them.
        if strip.chips.len() > 1 && room(&segments) < wanted {
            segments.pop();
        } else {
            // They get what the messages leave.
            segments[at].spans.clear();
            let free = room(&segments);
            let least = strip.least_width().min(free);
            segments[at].spans = strip.spans_within(free.saturating_sub(wanted).max(least));
        }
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
        ConnectionState::Stopped => vec!["○ ".yellow(), stopped(view).yellow()],
    }
}

/// What a header says while Steady can't be reached, where the bottom bar is covered.
pub(super) fn unreached(view: &ViewState<'_>) -> Option<String> {
    match view.connection {
        ConnectionState::Connected => None,
        ConnectionState::Stopped => Some(stopped(view)),
        ConnectionState::Connecting | ConnectionState::Reconnecting => {
            Some("reconnecting".to_owned())
        }
    }
}

/// That Steady stopped on request, and the key that starts it.
fn stopped(view: &ViewState<'_>) -> String {
    let key = view
        .loaded
        .keymap
        .key_for(view.context, Action::StartSteady);
    let start = key.map(|key| format!(" · {key} starts it"));
    format!("Steady stopped on request{}", start.unwrap_or_default())
}

/// The open Thread's Tabs, as the bottom bar has them: each by its title and mark.
struct TabStrip {
    chips: Vec<TabChip>,
    /// Where the open one is.
    open: usize,
}

/// A Tab in the bottom bar.
struct TabChip {
    title: String,
    mark: &'static str,
}

impl TabChip {
    fn title_width(&self) -> usize {
        Span::raw(self.title.as_str()).width()
    }

    /// The columns around its title: a space at each end, and its mark.
    fn padding_width(&self) -> usize {
        2 + Span::raw(self.mark).width()
    }
}

/// What sets the Tabs apart from what is before them.
const TABS_GAP: &str = "  ";

impl TabStrip {
    fn new(view: &ViewState<'_>) -> Self {
        let others = view.layout().into_iter().flat_map(|layout| &layout.tabs);
        let tabs = std::iter::once(None).chain(others.map(Some));
        let mut open = 0;
        let chips = tabs.enumerate().map(|(at, tab)| {
            let id = tab.map(|tab| &tab.id);
            if id == view.tab_id() {
                open = at;
            }
            let mark = match view.tab_mark(id) {
                Some(Mark::Bell) => BELL_MARK,
                Some(Mark::Activity) => "• ",
                None => "",
            };
            let title = view.tab_title(at + 1, tab);
            TabChip { title, mark }
        });
        let chips = chips.collect();
        Self { chips, open }
    }

    /// The columns that the Tabs from `from` to `to` take, with a sign at each end that others are
    /// beyond.
    fn width_of_range(&self, from: usize, to: usize) -> usize {
        let chips = self.chips.get(from..=to).unwrap_or_default();
        let chips = chips
            .iter()
            .map(|chip| chip.title_width() + chip.padding_width());
        let signs = usize::from(from > 0) + usize::from(to + 1 < self.chips.len());
        TABS_GAP.len() + chips.sum::<usize>() + signs
    }

    /// The columns that the open one needs when no other shows, with a long title cut.
    fn least_width(&self) -> usize {
        let title = self.chips.get(self.open).map_or(0, TabChip::title_width);
        let cut = title.saturating_sub(OPEN_TITLE_LEAST);
        self.width_of_range(self.open, self.open) - cut
    }

    /// As many Tabs around the open one as `room` columns have place for. The open one always
    /// shows, its title cut if it has to be.
    fn spans_within(&self, room: usize) -> Vec<Span<'static>> {
        let (mut from, mut to) = (self.open, self.open);
        loop {
            let before = (from, to);
            if to + 1 < self.chips.len() && self.width_of_range(from, to + 1) <= room {
                to += 1;
            }
            if from > 0 && self.width_of_range(from - 1, to) <= room {
                from -= 1;
            }
            if (from, to) == before {
                break;
            }
        }
        // Only the open one can be too wide by now.
        let excess = self.width_of_range(from, to).saturating_sub(room);
        let mut spans = vec![TABS_GAP.into()];
        if from > 0 {
            spans.push("‹".dim());
        }
        let shown = self.chips.iter().enumerate().take(to + 1).skip(from);
        spans.extend(shown.map(|(at, chip)| {
            let width = chip.title_width().saturating_sub(excess);
            let text = format!(" {} {}", truncate(&chip.title, width), chip.mark);
            if at == self.open {
                text.fg(ACCENT).reversed()
            } else {
                text.dim()
            }
        }));
        if to + 1 < self.chips.len() {
            spans.push("›".dim());
        }
        spans
    }
}
