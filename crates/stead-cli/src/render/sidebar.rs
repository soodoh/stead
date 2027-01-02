//! The sidebar: the entries on top, the Threads in the middle and the pages at the bottom.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use stead_protocol::thread_log::ThreadId;
use unicode_width::UnicodeWidthStr;

use super::statusline::{badge_spans, harness_badge};
use super::{ACCENT, age, draw_vertical, horizontal, spread};
use crate::app::idle_running;
use crate::app::{
    Activity, Entry, Focus, Hit, PAGES, PullRequestState, Row, Sidebar, ThreadRecord, ViewState,
};
use crate::config::{ProjectKey, View};
use crate::keymap::Action;
use crate::text::{one_line, truncate};

/// nf-md-pin.
const PIN: &str = "\u{f0403}";
/// nf-md-file_document_edit_outline.
const DRAFT: &str = "\u{f0dc9}";

/// The button that closes the sidebar where it is a sheet, with no header to have it.
const BUTTON: &str = " ≡";
const SEP: &str = " · ";

/// A line of the sidebar, and what a click on it is on.
type Shown = (Line<'static>, Option<Hit>);

/// Where the sidebar's parts go, with their lines.
struct Parts {
    edge: Rect,
    rule: Rect,
    parts: Vec<(Rect, Vec<Shown>)>,
}

/// The sidebar in `area`. Its border is the area's last column, unless it is a sheet, which takes
/// up the whole width.
fn parts(view: &ViewState<'_>, area: Rect, is_sheet: bool) -> Parts {
    let border = u16::from(!is_sheet);
    let [area, edge] =
        Layout::horizontal([Constraint::Fill(1), Constraint::Length(border)]).areas(area);
    let has_focus = view.focus == Focus::Sidebar;

    let sidebar = view.sidebar();
    let selected = has_focus.then(|| view.selected(&sidebar)).flatten();
    let painter = Painter {
        view,
        selected,
        width: area.width,
    };
    let top = u16::try_from(sidebar.top.len()).unwrap_or(u16::MAX);
    let [pill, entries, list, rule, pages] = Layout::vertical([
        Constraint::Length(2),
        Constraint::Length(top.saturating_add(1)),
        Constraint::Fill(1),
        Constraint::Length(1),
        Constraint::Length(PAGES.len() as u16),
    ])
    .areas(area);
    let entry = |entry: &Entry| (painter.entry(entry), Some(Hit::Sidebar(entry.clone())));
    let parts = vec![
        (
            Rect {
                height: 1.min(pill.height),
                ..pill
            },
            vec![(painter.pill(is_sheet), Some(Hit::ProjectPill))],
        ),
        (entries, sidebar.top.iter().map(entry).collect()),
        (list, painter.list(&sidebar, list.height.into())),
        (pages, PAGES.map(|page| entry(&Entry::View(page))).into()),
    ];
    Parts { edge, rule, parts }
}

/// Draws the sidebar in `area`.
pub(super) fn draw(frame: &mut Frame<'_>, view: &ViewState<'_>, area: Rect) {
    let parts = parts(view, area, area.width == frame.area().width);
    draw_vertical(frame, parts.edge, view.focus == Focus::Sidebar);
    frame.render_widget(horizontal(parts.rule, false), parts.rule);
    for (area, lines) in parts.parts {
        let lines: Vec<_> = lines.into_iter().map(|(line, _)| line).collect();
        frame.render_widget(Paragraph::new(lines), area);
    }
}

/// What a click at `at` is on, in the sidebar in `area`.
pub(super) fn hit(view: &ViewState<'_>, area: Rect, is_sheet: bool, at: Position) -> Option<Hit> {
    let parts = parts(view, area, is_sheet).parts.into_iter();
    let (area, lines) = parts.into_iter().find(|(area, _)| area.contains(at))?;
    let (line, hit) = lines.into_iter().nth(usize::from(at.y - area.y))?;
    // The Project's pill is only as wide as its name, after the button where there is one.
    if hit != Some(Hit::ProjectPill) {
        return hit;
    }
    let mut x = area.x;
    let span = line.spans.iter().position(|span| {
        x = x.saturating_add(u16::try_from(span.width()).unwrap_or(u16::MAX));
        at.x < x
    })?;
    match (is_sheet, span) {
        (true, 0) => Some(Hit::SidebarButton),
        (true, 1) | (false, 0) => hit,
        _ => None,
    }
}

struct Painter<'a> {
    view: &'a ViewState<'a>,
    /// What is selected, while the sidebar has the focus.
    selected: Option<Entry>,
    width: u16,
}

/// A row of the list, with its lines.
struct Block {
    lines: Vec<Line<'static>>,
    /// Whether a blank line sets it apart from the row before it.
    is_apart: bool,
    is_thread: bool,
}

impl Block {
    /// How many lines it takes up, as the first row that shows or a later one.
    fn height(&self, is_first: bool) -> usize {
        self.lines.len() + usize::from(self.is_apart && !is_first)
    }
}

impl Painter<'_> {
    /// The open Project and its Environment, after the button where there is one.
    fn pill(&self, has_button: bool) -> Line<'static> {
        let environment = format!(" ● {} ", self.view.environment);
        let button = has_button.then(|| Span::raw(BUTTON).dim());
        let taken = environment.chars().count() + button.as_ref().map_or(0, Span::width);
        let room = usize::from(self.width).saturating_sub(taken + 4);
        let name = self.view.project_name().unwrap_or_default();
        let name = truncate(&one_line(&name), room);
        let pill = format!(" {name} ▾ ").reversed().bold();
        spread(
            button.into_iter().chain([pill]).collect(),
            vec![environment.dim()],
            self.width,
        )
    }

    fn entry(&self, entry: &Entry) -> Line<'static> {
        let key = |action| {
            let key = self.view.loaded.keymap.key_for(self.view.context, action);
            vec![format!("{} ", key.unwrap_or_default()).dim()]
        };
        let (sign, name, right) = match entry {
            Entry::Palette => ("⌕".dim(), "Command Palette", Vec::new()),
            Entry::NewThread => ("+".fg(ACCENT), "New thread", key(Action::NewThread)),
            Entry::View(View::NeedsYou) => {
                let count = self.view.index.needs_you().len();
                let count = if count == 0 {
                    "0 ".dim()
                } else {
                    format!("{count} ").magenta().bold()
                };
                ("◆".magenta(), View::NeedsYou.title(), vec![count])
            }
            Entry::View(page) => {
                let sign = match page {
                    View::Workflows => "▶",
                    View::PullRequests => "⇅",
                    View::Issues => "◎",
                    View::Usage => "▤",
                    _ => "⚙",
                };
                (sign.dim(), page.title(), Vec::new())
            }
            Entry::Archived => (" ".into(), "Archived", Vec::new()),
        };
        let left = vec![self.mark(entry), sign, " ".into(), name.into()];
        self.select(entry, spread(left, right, self.width))
    }

    /// The first column of an entry: whether it is selected, or open.
    fn mark(&self, entry: &Entry) -> Span<'static> {
        if self.selected.as_ref() == Some(entry) {
            "›".fg(ACCENT).bold()
        } else if matches!(entry, Entry::View(view) if self.view.view == Some(view)) {
            "▌".fg(ACCENT)
        } else {
            " ".into()
        }
    }

    fn select(&self, entry: &Entry, line: Line<'static>) -> Line<'static> {
        if self.selected.as_ref() == Some(entry) {
            line.reversed()
        } else {
            line
        }
    }

    /// The rows of Threads that fit in `height` lines, whole. They are the first ones, or the ones
    /// up to the selected Thread, or else the open one. What is left out is counted.
    fn list(&self, sidebar: &Sidebar, height: usize) -> Vec<Shown> {
        if sidebar.rows.is_empty() {
            // The Threads may not be known yet, or the settings may leave them out.
            let project = self.view.project;
            let has_none = project.is_some_and(|it| self.view.index.threads_of(it).is_empty());
            let line = Line::from("  No threads yet").dim();
            return has_none.then_some((line, None)).into_iter().collect();
        }
        let blocks: Vec<Block> = sidebar
            .rows
            .iter()
            .enumerate()
            .map(|(at, row)| self.row(row, at.checked_sub(1).map(|before| &sidebar.rows[before])))
            .collect();
        let entry_of = |row: &Row| row.entry(|id| self.view.view_of(id));
        let open = self.view.view.cloned().map(Entry::View);
        let anchor = self.selected.as_ref().or(open.as_ref());
        let anchor = sidebar
            .rows
            .iter()
            .position(|row| Some(&entry_of(row)) == anchor);
        let shown = window(&blocks, anchor.unwrap_or(0), height);

        let threads = |blocks: &[Block]| blocks.iter().filter(|it| it.is_thread).count();
        let more = |arrow: &str, blocks: &[Block]| {
            let text = match threads(blocks) {
                0 => format!("{arrow} more"),
                1 => format!("{arrow} 1 more thread"),
                count => format!("{arrow} {count} more threads"),
            };
            let line = Line::from(truncate(&text, self.width.into()));
            (line.dim().centered(), None)
        };
        let (above, below) = (&blocks[..shown.start], &blocks[shown.end..]);
        let mut lines = Vec::new();
        if !above.is_empty() {
            lines.push(more("↑", above));
        }
        for (at, block) in blocks[shown.clone()].iter().enumerate() {
            if block.is_apart && at > 0 {
                lines.push((Line::default(), None));
            }
            let hit = Some(Hit::Sidebar(entry_of(&sidebar.rows[shown.start + at])));
            lines.extend(block.lines.iter().map(|line| (line.clone(), hit.clone())));
        }
        if !below.is_empty() {
            // It stays at the bottom, whatever the rows leave over.
            let filled = height.saturating_sub(1).max(lines.len());
            lines.resize(filled, (Line::default(), None));
            lines.push(more("↓", below));
        }
        lines
    }

    fn row(&self, row: &Row, before: Option<&Row>) -> Block {
        let lines = match row {
            Row::Card(id) => self.with_thread(id, |thread| self.card(id, thread)),
            Row::ArchivedThread(id) => {
                self.with_thread(id, |thread| vec![self.archived_thread(id, thread)])
            }
            Row::Archived { count, folded } => vec![self.archived(*count, *folded)],
        };
        let is_quiet = |row: &Row| !matches!(row, Row::Card(_));
        Block {
            lines,
            is_apart: before.is_some_and(|before| !(is_quiet(before) && is_quiet(row))),
            is_thread: row.thread().is_some(),
        }
    }

    fn with_thread(
        &self,
        id: &ThreadId,
        draw: impl Fn(&ThreadRecord) -> Vec<Line<'static>>,
    ) -> Vec<Line<'static>> {
        self.view.index.thread(id).map_or_else(Vec::new, draw)
    }

    /// The Archived group's own row.
    fn archived(&self, count: usize, folded: bool) -> Line<'static> {
        let chevron = if folded { "▸ " } else { "▾ " };
        let left = vec![
            self.mark(&Entry::Archived),
            chevron.dim(),
            "Archived".bold(),
        ];
        let right = vec![format!("{count} ").dim()];
        self.select(&Entry::Archived, spread(left, right, self.width))
    }

    fn project_chip_name(&self, thread: &ThreadRecord) -> Option<String> {
        (self.view.project == Some(&ProjectKey::All))
            .then(|| self.view.index.project_id(thread))
            .flatten()
            .map(|project| one_line(&self.view.index.project_name(project)))
    }

    fn project_chip(&self, thread: &ThreadRecord) -> Option<String> {
        self.project_chip_name(thread)
            .map(|name| format!("{SEP}{name}"))
    }

    /// An archived Thread. It is quiet unless it has a Draft.
    fn archived_thread(&self, id: &ThreadId, thread: &ThreadRecord) -> Line<'static> {
        let entry = Entry::View(self.view.view_of(id));
        let is_draft = self.view.is_draft(id, thread);
        let mut left = vec![self.mark(&entry)];
        if is_draft {
            left.push(format!("{DRAFT} ").yellow());
        }
        let badge = self.badge(thread);
        let quiet = if is_draft {
            Style::new()
        } else {
            Style::new().add_modifier(Modifier::DIM)
        };
        left.extend(badge_spans(&badge, quiet));
        let right = vec![self.age(thread)];
        let title = one_line(thread.name());
        if let Some(chip) = self.project_chip(thread) {
            let prefix_width: usize = left.iter().map(Span::width).sum();
            let right_width: usize = right.iter().map(Span::width).sum();
            let room = usize::from(self.width).saturating_sub(prefix_width + right_width);
            let chip_max = room.saturating_sub(title.width()).max(room / 2);
            let chip = truncate(&chip, chip_max);
            let title = truncate(&title, room.saturating_sub(chip.width()));
            left.push(Span::styled(title, quiet));
            left.push(Span::styled(chip, quiet.add_modifier(Modifier::DIM)));
        } else {
            left.push(Span::styled(title, quiet));
        }
        let line = spread(left, right, self.width);
        self.select(&entry, line)
    }

    /// A Thread on two lines: its Harness, title and age, then its status, Environment and badges.
    fn card(&self, id: &ThreadId, thread: &ThreadRecord) -> Vec<Line<'static>> {
        let entry = Entry::View(self.view.view_of(id));
        let badge = self.badge(thread);
        let mut right = Vec::new();
        if thread.pinned {
            right.push(format!(" {PIN}").red());
        }
        right.push(self.age(thread));
        let title = one_line(thread.name());
        let mut left = vec![self.mark(&entry)];
        left.extend(badge_spans(&badge, Style::new()));
        left.push(title.bold());
        let first = spread(left, right, self.width);

        let activity = self.view.activity(id, thread);
        let (sign, word, color) = if self.view.is_draft(id, thread) {
            (DRAFT, "Draft", Color::Yellow)
        } else {
            status(activity)
        };
        let word = state_of(word, idle_running(activity, thread));
        let mut left = vec![self.mark(&entry), "  ".into()];
        let badges = self.badges(id);
        let (word, env, project) = if let Some(project) = self.project_chip_name(thread) {
            let env = one_line(&self.view.environment.to_string());
            let prefix_width: usize = left.iter().map(Span::width).sum();
            let badges_width: usize = badges.iter().map(Span::width).sum();
            let overhead = prefix_width + badges_width + sign.width() + 1 + SEP.width() * 2;
            let budget = usize::from(self.width).saturating_sub(overhead);
            let (word_w, env_w, project_w) =
                fit_card_widths(word.width(), env.width(), project.width(), budget);
            (
                truncate(&word, word_w),
                truncate(&env, env_w),
                Some(truncate(&project, project_w)),
            )
        } else {
            (word, self.view.environment.to_string(), None)
        };
        left.push(Span::styled(format!("{sign} {word}"), color));
        left.push(format!("{SEP}{env}").dim());
        if let Some(project) = project {
            left.push(format!("{SEP}{project}").dim());
        }
        let second = spread(left, badges, self.width);
        let lines = vec![first, second];
        lines
            .into_iter()
            .map(|line| self.select(&entry, line))
            .collect()
    }

    fn badges(&self, id: &ThreadId) -> Vec<Span<'static>> {
        let mut badges = Vec::new();
        if let Some(pull_request) = self.view.index.pull_request(id) {
            let color = pull_request_color(pull_request.state);
            badges.push(format!(" #{}", pull_request.number).fg(color));
        }
        match self.view.index.needs_you_in(id) {
            0 => {}
            1 => badges.push(" ◆".magenta()),
            count => badges.push(format!(" ◆{count}").magenta()),
        }
        badges.push(" ".into());
        badges
    }

    /// A Harness's icon, optional label, and color resolved from `[harness.<name>]`.
    fn badge(&self, thread: &ThreadRecord) -> super::statusline::HarnessBadge {
        harness_badge(&self.view.loaded.config.harness, thread.harness())
    }

    fn age(&self, thread: &ThreadRecord) -> Span<'static> {
        format!(" {} ", age(thread.updated_at, self.view.now)).dim()
    }
}

/// A Thread's state, with how much runs for it while it is idle.
pub(super) fn state_of(word: &str, running: Option<String>) -> String {
    match running {
        Some(running) => format!("{word} · {running}"),
        None => word.to_owned(),
    }
}

/// What a Thread's status shows as.
pub(super) fn status(activity: Activity) -> (&'static str, &'static str, Color) {
    match activity {
        Activity::Idle => ("○", "Idle", Color::DarkGray),
        Activity::Working => ("●", "Working", Color::Yellow),
        Activity::WaitingOnUser => ("◆", "Needs you", Color::Magenta),
        Activity::WaitingForReset => ("◷", "Limited", Color::LightRed),
        Activity::SetupFailed => ("✗", "Setup failed", Color::Red),
        Activity::Interrupted => ("◌", "Interrupted", Color::Yellow),
        Activity::Unknown => ("?", "Unknown", Color::DarkGray),
    }
}

/// The blocks that show in `height` lines, with the one at `anchor` among them. A line is kept for
/// the count of what is left out above, and one for what is left out below.
fn window(blocks: &[Block], anchor: usize, height: usize) -> std::ops::Range<usize> {
    let lines = |shown: std::ops::Range<usize>| {
        let is_cut = usize::from(shown.start > 0) + usize::from(shown.end < blocks.len());
        let blocks = blocks[shown].iter().enumerate();
        is_cut + blocks.map(|(at, it)| it.height(at == 0)).sum::<usize>()
    };
    let first = (0..=anchor).find(|first| lines(*first..anchor + 1) <= height);
    // Where not even one fits, the anchor shows as far as it can.
    let first = first.unwrap_or(anchor);
    let last = (anchor + 1..=blocks.len())
        .rev()
        .find(|last| lines(first..*last) <= height);
    first..last.unwrap_or(anchor + 1)
}

/// Fits status, Environment, and Project display widths within `budget`, shrinking the widest
/// first. On ties, trims Environment, then status, then Project.
fn fit_card_widths(
    status: usize,
    env: usize,
    project: usize,
    budget: usize,
) -> (usize, usize, usize) {
    // Clamp up front so huge names don't spin the loop past `budget`.
    let mut status = status.min(budget);
    let mut env = env.min(budget);
    let mut project = project.min(budget);
    while status + env + project > budget {
        if env >= status && env >= project {
            env -= 1;
        } else if status >= project {
            status -= 1;
        } else {
            project -= 1;
        }
    }
    (status, env, project)
}

/// The color of a pull request's badge.
pub(super) fn pull_request_color(state: PullRequestState) -> Color {
    match state {
        PullRequestState::Open => Color::Green,
        PullRequestState::Merged => Color::Magenta,
        PullRequestState::Closed => Color::Red,
        PullRequestState::Draft | PullRequestState::Unknown => Color::DarkGray,
    }
}
