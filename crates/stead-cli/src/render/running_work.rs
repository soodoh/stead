//! The list of what runs for the open Thread: one line for each entry, with its kind, what it
//! does and how long it has run.

use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use stead_protocol::thread::{BackgroundWork, BackgroundWorkKind};
use unicode_width::UnicodeWidthStr;

use super::popup::{draw_frame, frame_of, inside};
use super::{ACCENT, gutter, spread};
use crate::app::{RunningWork, ViewState, WorkList};
use crate::keymap::{Action, Context};
use crate::text::{duration, one_line, truncate, wrap};

/// The widest that a kind's name is, with the gap after it.
const KIND_WIDTH: usize = 10;

fn kind_name(kind: BackgroundWorkKind) -> &'static str {
    match kind {
        BackgroundWorkKind::Command => "Command",
        BackgroundWorkKind::Monitor => "Monitor",
        BackgroundWorkKind::Subagent => "Subagent",
        _ => "Other",
    }
}

/// The Background work that a question is about, on at most `most` lines `width` columns wide.
pub(super) fn listed(work: &[BackgroundWork], width: usize, most: usize) -> Vec<Line<'static>> {
    let most = most.max(1);
    // The line that counts the others takes a place too.
    let shown = if work.len() > most {
        most.saturating_sub(1)
    } else {
        work.len()
    };
    let mut lines: Vec<_> = work
        .iter()
        .take(shown)
        .map(|work| {
            let kind = format!("{:<KIND_WIDTH$}", kind_name(work.kind));
            let room = width.saturating_sub(KIND_WIDTH + 3);
            let description = truncate(&one_line(&work.description), room);
            Line::from(vec!["  ".into(), kind.dim(), description.into()])
        })
        .collect();
    if shown < work.len() {
        lines.push(Line::from(format!("  and {} more", work.len() - shown)).dim());
    }
    lines
}

/// What the list says over `area`: its lines, and for each the entry that it is of.
struct List {
    outer: Rect,
    lines: Vec<(Line<'static>, Option<usize>)>,
    /// Whether the selected entry can be stopped.
    can_stop: bool,
}

impl List {
    fn new(view: &ViewState<'_>, list: &WorkList, area: Rect) -> Self {
        let entries = view.running_work();
        let selected = list.selected_in(&entries);
        let room = usize::from(frame_of(area, 0).width.saturating_sub(2));
        let mut lines = Vec::new();
        let mut selected_line = 0;
        for (at, entry) in entries.iter().enumerate() {
            let is_selected = selected == Some(at);
            if is_selected {
                selected_line = lines.len();
            }
            lines.push((row(view, entry, is_selected, room), Some(at)));
            if list.expanded.as_ref().is_some_and(|key| entry.is(key)) {
                let indent = " ".repeat(2 + KIND_WIDTH);
                let width = room.saturating_sub(indent.width() + 1).max(1);
                for part in wrap(&one_line(&entry.description), width) {
                    let line = Line::from(vec![indent.clone().into(), part.dim()]);
                    lines.push((line, Some(at)));
                }
            }
        }
        if lines.is_empty() {
            lines.push((Line::from(" Nothing more is reported running."), None));
        }
        let note = view
            .stop_ends_background_work()
            .then(|| Line::from(" Stopping a Turn also ends its Background work.").dim());
        let outer = frame_of(area, lines.len() + usize::from(note.is_some()));
        // What doesn't fit scrolls, with the selected entry in sight.
        let height = usize::from(inside(outer).height).saturating_sub(usize::from(note.is_some()));
        let first = (selected_line + 1).saturating_sub(height.max(1));
        let mut lines: Vec<_> = lines.into_iter().skip(first).take(height).collect();
        lines.extend(note.map(|note| (note, None)));
        let can_stop = selected
            .and_then(|at| entries.get(at))
            .is_some_and(|entry| view.stop_request(entry).is_some());
        Self {
            outer,
            lines,
            can_stop,
        }
    }
}

fn row(view: &ViewState<'_>, entry: &RunningWork, is_selected: bool, room: usize) -> Line<'static> {
    let mark = if is_selected {
        gutter("›").fg(ACCENT)
    } else {
        gutter("")
    };
    let kind = format!("{:<KIND_WIDTH$}", kind_name(entry.kind));
    let time = entry.started_at.zip(view.now);
    let time = time.map(|(started, now)| duration(now.unix_millis() - started));
    let time = time.map(|time| format!(" {time} "));
    let time_width = time.as_deref().map_or(0, UnicodeWidthStr::width);
    let taken = mark.width() + kind.width() + time_width + 1;
    let description = truncate(&one_line(&entry.description), room.saturating_sub(taken));
    let style = if is_selected {
        Style::new().bold()
    } else {
        Style::new()
    };
    let left = vec![mark, kind.dim(), Span::styled(description, style)];
    let right = time.map(Stylize::dim).into_iter().collect();
    spread(left, right, u16::try_from(room).unwrap_or(u16::MAX))
}

pub(super) fn draw(frame: &mut Frame<'_>, view: &ViewState<'_>, list: &WorkList, area: Rect) {
    let shown = List::new(view, list, area);
    let key = |action| view.loaded.keymap.key_for(Context::Popup, action);
    let opens = key(Action::Open).map(|key| format!("{key} opens"));
    let stops = shown.can_stop.then(|| "x stops".to_owned());
    let closes = key(Action::Close).map(|key| format!("{key} closes"));
    let parts: Vec<_> = [opens, stops, closes].into_iter().flatten().collect();
    draw_frame(frame, shown.outer, "Running work", &parts.join(" · "));
    let lines: Vec<_> = shown.lines.into_iter().map(|(line, _)| line).collect();
    frame.render_widget(Paragraph::new(lines), inside(shown.outer));
}

/// Where the popup is, and the entry that `at` is on, if it is on one.
pub(super) fn hit(
    view: &ViewState<'_>,
    list: &WorkList,
    area: Rect,
    at: Position,
) -> (Rect, Option<usize>) {
    let shown = List::new(view, list, area);
    let inner = inside(shown.outer);
    let entry = inner.contains(at).then(|| usize::from(at.y - inner.y));
    let entry = entry.and_then(|line| shown.lines.get(line)?.1);
    (shown.outer, entry)
}
