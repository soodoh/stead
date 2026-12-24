//! Draws the TUI: the shell and the View that is open in it. Everything here is a pure function
//! of the [`ViewState`] and the size.
//!
//! The focus shows where it is, in the line at the edge of the region that has it: the sidebar's
//! border, the conversation's or the page's gutter, the composer's top border or the right
//! panel's edge. That line is heavy and coloured, so it also shows without colours.

mod bars;
pub(crate) mod conversation;
mod sidebar;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Margin, Position, Rect, Size};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use stead_protocol::Timestamp;
use unicode_width::UnicodeWidthStr;

use crate::app::{ConnectionState, Focus, ThreadStatus, Toggle, ViewState};
use crate::composer::Composer;
use crate::config::View;
use crate::keymap::Action;
use crate::text::{one_line, truncate};

/// The column that marks what a block of text is, and the space after it.
const GUTTER: u16 = 2;

/// Under this width, one region shows at a time.
const NARROW: u16 = 80;

const SIDEBAR_WIDTH: u16 = 34;

/// How wide the main column has to be for the right panel to go beside the conversation. In a
/// smaller one it goes over it.
const ROOM_FOR_PANEL: u16 = 80;

/// What the status line shows while a Turn runs, one after the other.
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// The colour of the region that has the focus, and of what is open.
const ACCENT: Color = Color::Cyan;

/// Whether a screen of this size shows one region at a time.
pub(crate) fn is_narrow(size: Size) -> bool {
    size.width < NARROW
}

/// Where the shell's parts go. A part that doesn't show has no place.
struct Shell {
    sidebar: Option<Rect>,
    main: Option<MainColumn>,
    panel: Option<Rect>,
    bar: Rect,
}

/// The main column, without the right panel.
struct MainColumn {
    header: Rect,
    /// The line under the header.
    rule: Rect,
    details: Rect,
    /// The View, unless the panel is over it.
    body: Option<Rect>,
}

impl Shell {
    fn new(view: &ViewState<'_>, area: Rect) -> Self {
        let [area, bar] =
            Layout::vertical([Constraint::Fill(1), Constraint::Length(1)]).areas(area);
        let has_panel = view.panel && view.is_thread();
        let sidebar_has_focus = view.focus == Focus::Sidebar;
        let panel_has_focus = has_panel && view.focus == Focus::Panel;

        if is_narrow(area.as_size()) {
            let main = !sidebar_has_focus && !panel_has_focus;
            return Self {
                sidebar: sidebar_has_focus.then_some(area),
                main: main.then(|| {
                    let (column, body) = MainColumn::new(view, area);
                    column.with_body(Some(body))
                }),
                panel: panel_has_focus.then_some(area),
                bar,
            };
        }

        let shows_sidebar = !view.sidebar_hidden || sidebar_has_focus;
        let sidebar_width = if shows_sidebar { SIDEBAR_WIDTH } else { 0 };
        let [sidebar, column] =
            Layout::horizontal([Constraint::Length(sidebar_width), Constraint::Fill(1)])
                .areas(area);
        let (main, below) = MainColumn::new(view, column);
        let (body, panel) = if has_panel && column.width >= ROOM_FOR_PANEL {
            let halves = [Constraint::Percentage(55), Constraint::Percentage(45)];
            let [body, panel] = Layout::horizontal(halves).areas(below);
            (Some(body), Some(panel))
        } else if panel_has_focus {
            (None, Some(below))
        } else {
            (Some(below), None)
        };
        Self {
            sidebar: shows_sidebar.then_some(sidebar),
            main: Some(main.with_body(body)),
            panel,
            bar,
        }
    }
}

impl MainColumn {
    /// The column in `area`, and what is left for the body and the panel.
    fn new(view: &ViewState<'_>, area: Rect) -> (Self, Rect) {
        let details = if view.details && view.open_thread().is_some() {
            bars::DETAILS_HEIGHT
        } else {
            0
        };
        let [header, rule, details, below] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(details),
            Constraint::Fill(1),
        ])
        .areas(area);
        let column = Self {
            header,
            rule,
            details,
            body: None,
        };
        (column, below)
    }

    fn with_body(self, body: Option<Rect>) -> Self {
        Self { body, ..self }
    }
}

/// Where the parts of a Thread's View go.
struct ThreadAreas {
    /// The line at the left of the conversation.
    edge: Rect,
    conversation: Rect,
    /// The composer's top border.
    border: Rect,
    composer: Rect,
    status: Rect,
}

impl ThreadAreas {
    fn new(composer: &Composer, area: Rect) -> Self {
        let [edge, inner] =
            Layout::horizontal([Constraint::Length(1), Constraint::Fill(1)]).areas(area);
        let rows = composer.rows(composer_width(inner)).rows.len();
        // The composer grows to a third of the View, then scrolls.
        let composer = u16::try_from(rows)
            .unwrap_or(u16::MAX)
            .min((area.height / 3).max(1));
        let [conversation, border, composer, status] = Layout::vertical([
            Constraint::Fill(1),
            Constraint::Length(1),
            Constraint::Length(composer),
            Constraint::Length(1),
        ])
        .areas(inner);
        Self {
            edge: Rect {
                height: conversation.height,
                ..edge
            },
            conversation,
            border: Rect {
                x: area.x,
                width: area.width,
                ..border
            },
            composer,
            status,
        }
    }
}

fn composer_width(area: Rect) -> usize {
    // After a full row, the cursor needs a column too.
    area.width.saturating_sub(GUTTER + 1).into()
}

fn whole(size: Size) -> Rect {
    Rect::from((Position::ORIGIN, size))
}

/// How big the conversation is on a screen of this size. While something is over it, that is how
/// big it will be again.
pub(crate) fn conversation_size(view: &ViewState<'_>, size: Size) -> Size {
    let body = |view: &ViewState<'_>| Shell::new(view, whole(size)).main.and_then(|it| it.body);
    let body = body(view).or_else(|| {
        let mut view = *view;
        view.focus = Focus::Composer;
        body(&view)
    });
    let body = body.unwrap_or_default();
    ThreadAreas::new(view.composer, body).conversation.as_size()
}

/// Whether the right panel shows on a screen of this size.
pub(crate) fn shows_panel(view: &ViewState<'_>, size: Size) -> bool {
    Shell::new(view, whole(size)).panel.is_some()
}

/// The header's toggle at this place on a screen of this size.
pub(crate) fn toggle_at(view: &ViewState<'_>, size: Size, at: Position) -> Option<Toggle> {
    let shell = Shell::new(view, whole(size));
    let toggles = bars::toggles(view, &shell);
    let mut toggles = toggles.into_iter();
    toggles.find_map(|(toggle, _, area)| area.contains(at).then_some(toggle))
}

/// Draws the whole screen.
pub fn draw(frame: &mut Frame<'_>, view: &ViewState<'_>) {
    let shell = Shell::new(view, frame.area());
    if let Some(area) = shell.sidebar {
        sidebar::draw(frame, view, area);
    }
    if let Some(main) = &shell.main {
        bars::draw_header(frame, view, &shell, main.header);
        frame.render_widget(horizontal(main.rule, false), main.rule);
        bars::draw_details(frame, view, main.details);
        if let Some(body) = main.body {
            match view.view {
                None | Some(View::Thread { .. }) => draw_thread(frame, view, body),
                Some(page) => draw_page(frame, view, page, body),
            }
        }
    }
    if let Some(area) = shell.panel {
        draw_panel(frame, view, area);
    }
    bars::draw_bottom(frame, view, shell.bar);
}

fn draw_thread(frame: &mut Frame<'_>, view: &ViewState<'_>, area: Rect) {
    let areas = ThreadAreas::new(view.composer, area);
    draw_edge(frame, areas.edge, view.focus == Focus::Conversation);
    draw_conversation(frame, view, areas.conversation);
    let has_focus = view.focus == Focus::Composer;
    frame.render_widget(horizontal(areas.border, has_focus), areas.border);
    draw_composer(frame, view.composer, has_focus, areas.composer);
    draw_status(frame, view, areas.status);
}

fn draw_conversation(frame: &mut Frame<'_>, view: &ViewState<'_>, area: Rect) {
    let height = usize::from(area.height);
    let mut lines = conversation::tail(view.items, area.width, view.scroll + height);
    let end = lines.len().saturating_sub(view.scroll).max(height);
    lines.truncate(end);
    lines.drain(..lines.len().saturating_sub(height));
    frame.render_widget(Paragraph::new(lines), area);
}

fn draw_composer(frame: &mut Frame<'_>, composer: &Composer, has_focus: bool, area: Rect) {
    if area.is_empty() {
        return;
    }
    let shown = composer.rows(composer_width(area));
    let height = usize::from(area.height);
    let first = (shown.cursor_row + 1).saturating_sub(height);
    let rows = shown.rows.into_iter().enumerate();
    let lines: Vec<Line<'_>> = rows
        .skip(first)
        .take(height)
        .map(|(at, row)| {
            Line::from(vec![
                gutter(if at == 0 { "›" } else { "" }).fg(ACCENT),
                row.into(),
            ])
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), area);
    if !has_focus {
        return;
    }
    let column = u16::try_from(shown.cursor_column).unwrap_or(u16::MAX);
    let row = u16::try_from(shown.cursor_row - first).unwrap_or(u16::MAX);
    frame.set_cursor_position(Position {
        x: area.x.saturating_add(GUTTER).saturating_add(column),
        y: area.y.saturating_add(row),
    });
}

/// `mark`, which is at most one column wide, as wide as the [`GUTTER`].
fn gutter(mark: &str) -> Span<'static> {
    Span::raw(format!("{mark:<width$}", width = usize::from(GUTTER)))
}

fn draw_status(frame: &mut Frame<'_>, view: &ViewState<'_>, area: Rect) {
    let connection = match view.connection {
        ConnectionState::Connecting => "connecting".yellow(),
        ConnectionState::Connected => "connected".green(),
        ConnectionState::Reconnecting => "reconnecting".yellow(),
    };
    let spinner = SPINNER[view.ticks % SPINNER.len()];
    let status = match view.status {
        ThreadStatus::Opening => "opening".to_owned(),
        ThreadStatus::Idle => "idle".to_owned(),
        ThreadStatus::Working => format!("{spinner} working"),
        ThreadStatus::Interrupting => format!("{spinner} interrupting"),
    };
    let mut spans = vec![connection, " · ".dim(), status.into()];
    if view.sending > 0 && view.connection != ConnectionState::Connected {
        spans.extend([" · ".dim(), format!("{} sending", view.sending).yellow()]);
    }
    let hint = if view.scroll > 0 {
        Some("↓ more below".to_owned())
    } else {
        key_hint(view)
    };
    let hint = hint.map(|hint| hint.dim()).into_iter().collect();
    frame.render_widget(spread(spans, hint, area.width), area);
}

/// The key that interrupts the running Turn, or else the one that quits, if there is one where the
/// focus is.
fn key_hint(view: &ViewState<'_>) -> Option<String> {
    let key_for = |action| view.loaded.keymap.key_for(view.context, action);
    let cancel = key_for(Action::Cancel);
    if view.status == ThreadStatus::Working {
        let key = cancel.or_else(|| key_for(Action::StopTurn))?;
        return Some(format!("{key} interrupt"));
    }
    let quit = cancel.or_else(|| key_for(Action::Quit));
    let quit_if_empty = || {
        let is_empty = view.composer.text().is_empty();
        is_empty.then(|| key_for(Action::QuitIfEmpty)).flatten()
    };
    Some(format!("{} quit", quit.or_else(quit_if_empty)?))
}

/// A page. Each gets its own content later, so for now all but Needs you only say what they are.
fn draw_page(frame: &mut Frame<'_>, view: &ViewState<'_>, page: &View, area: Rect) {
    let [edge, inner] =
        Layout::horizontal([Constraint::Length(1), Constraint::Fill(1)]).areas(area);
    draw_edge(frame, edge, view.focus == Focus::Page);
    let inner = inner.inner(Margin::new(1, 0));
    let width = usize::from(inner.width);
    let lines = if *page == View::NeedsYou {
        needs_you(view, width)
    } else {
        vec![Line::from("This page isn't built yet.").dim()]
    };
    frame.render_widget(Paragraph::new(lines), inner);
}

/// Everything that needs the user, a line for its title and one for its summary.
fn needs_you(view: &ViewState<'_>, width: usize) -> Vec<Line<'static>> {
    let records = view.index.needs_you();
    if records.is_empty() {
        return vec![Line::from("Nothing needs you.").dim()];
    }
    let mut lines = Vec::new();
    for record in records {
        let age = age(record.created_at, view.now);
        let title = fit(
            &one_line(&record.title),
            width.saturating_sub(GUTTER.into()).saturating_sub(4),
        );
        lines.push(Line::from(vec![
            gutter("◆").magenta(),
            title.into(),
            format!("{age:>4}").dim(),
        ]));
        if let Some(summary) = &record.summary {
            let summary = truncate(
                &one_line(summary),
                width.saturating_sub(GUTTER.into()).saturating_sub(4),
            );
            lines.push(Line::from(vec![gutter(""), summary.dim()]));
        }
    }
    lines
}

/// What a View that isn't a Thread is called.
fn page_name(page: &View) -> &'static str {
    match page {
        View::Thread { .. } => "Thread",
        View::NeedsYou => "Needs you",
        View::Workflows => "Workflows",
        View::PullRequests => "Pull requests",
        View::Issues => "Issues",
        View::Usage => "Usage",
        View::Settings => "Settings",
    }
}

/// The right panel, which is the diff's place.
fn draw_panel(frame: &mut Frame<'_>, view: &ViewState<'_>, area: Rect) {
    let [edge, inner] =
        Layout::horizontal([Constraint::Length(1), Constraint::Fill(1)]).areas(area);
    let has_focus = view.focus == Focus::Panel;
    draw_vertical(frame, edge, has_focus);
    let inner = inner.inner(Margin::new(1, 0));
    let hint = if has_focus { "Esc closes" } else { "" };
    let lines = vec![
        spread(vec!["Diff".bold()], vec![hint.dim()], inner.width),
        Line::default(),
        Line::from("Diffs aren't built yet.").dim(),
    ];
    frame.render_widget(Paragraph::new(lines), inner);
}

/// How a border is drawn.
fn border(has_focus: bool) -> Style {
    if has_focus {
        Style::new().fg(ACCENT)
    } else {
        Style::new().dim()
    }
}

/// A border along the top of a region.
fn horizontal(area: Rect, has_focus: bool) -> Line<'static> {
    let mark = if has_focus { "━" } else { "─" };
    Line::from(mark.repeat(area.width.into())).style(border(has_focus))
}

/// A border along the side of a region.
fn draw_vertical(frame: &mut Frame<'_>, area: Rect, has_focus: bool) {
    let mark = if has_focus { "┃" } else { "│" };
    let lines = vec![Line::from(mark); area.height.into()];
    frame.render_widget(Paragraph::new(lines).style(border(has_focus)), area);
}

/// The gutter at the left of a region, which is empty unless the region has the focus.
fn draw_edge(frame: &mut Frame<'_>, area: Rect, has_focus: bool) {
    if has_focus {
        draw_vertical(frame, area, true);
    }
}

fn width_of(spans: &[Span<'_>]) -> usize {
    spans.iter().map(Span::width).sum()
}

/// A line of this width with `left` at its left and `right` at its right. What doesn't fit is cut
/// off the end of `left`.
fn spread(left: Vec<Span<'static>>, right: Vec<Span<'static>>, width: u16) -> Line<'static> {
    let room = usize::from(width).saturating_sub(width_of(&right));
    let mut spans = Vec::new();
    let mut used = 0;
    for mut span in left {
        let fits = room - used;
        if span.width() > fits {
            span.content = truncate(&span.content, fits).into();
        }
        used += span.width();
        spans.push(span);
    }
    spans.push(" ".repeat(room - used).into());
    spans.extend(right);
    Line::from(spans)
}

/// `text` in exactly `width` columns.
fn fit(text: &str, width: usize) -> String {
    let mut text = truncate(text, width);
    text.push_str(&" ".repeat(width.saturating_sub(text.width())));
    text
}

/// How long ago `then` was, such as `5m` or `3d`. It is blank if either time isn't known.
fn age(then: Option<Timestamp>, now: Option<Timestamp>) -> String {
    let (Some(then), Some(now)) = (then, now) else {
        return String::new();
    };
    // Steady's clock may be a little ahead of this one.
    let minutes = (now.unix_millis() - then.unix_millis()).max(0) / 60_000;
    match (minutes, minutes / 60, minutes / (60 * 24)) {
        (0, ..) => "now".to_owned(),
        (minutes, 0, _) => format!("{minutes}m"),
        (_, hours, 0) => format!("{hours}h"),
        (.., days @ ..14) => format!("{days}d"),
        (.., days @ ..365) => format!("{}w", days / 7),
        (.., days) => format!("{}y", days / 365),
    }
}

#[cfg(test)]
mod tests {
    use super::age;
    use stead_protocol::Timestamp;

    #[test]
    fn an_age_has_one_unit() {
        const MINUTE: i64 = 60_000;
        const DAY: i64 = 24 * 60 * MINUTE;
        let shown = |ago| {
            let at = |millis| Timestamp::from_unix_millis(millis);
            age(at(1_000 * DAY - ago), at(1_000 * DAY))
        };
        assert_eq!(shown(MINUTE - 1), "now");
        assert_eq!(shown(MINUTE), "1m");
        assert_eq!(shown(59 * MINUTE), "59m");
        assert_eq!(shown(60 * MINUTE), "1h");
        assert_eq!(shown(DAY - 1), "23h");
        assert_eq!(shown(DAY), "1d");
        assert_eq!(shown(13 * DAY), "13d");
        assert_eq!(shown(14 * DAY), "2w");
        assert_eq!(shown(364 * DAY), "52w");
        assert_eq!(shown(800 * DAY), "2y");
        assert_eq!(shown(-MINUTE), "now", "Steady's clock is ahead");
        assert_eq!(age(None, Timestamp::from_unix_millis(0)), "");
    }
}
