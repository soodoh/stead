//! Draws an [`Outline`] page, and says which of its parts is where.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::Stylize;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use super::{ACCENT, GUTTER, gutter, spread};
use crate::app::outline::{Group, Hint, Outline, Part, Row, Target};
use crate::text::{one_line, wrap};

/// How far a row is set in from its group's line.
const INDENT: u16 = 2;

/// Draws `outline` in `area`, with `selection` selected, as far as it is still there.
pub fn draw(frame: &mut Frame<'_>, outline: &Outline, selection: Option<&Target>, area: Rect) {
    let selected = outline.selected(selection);
    let areas = Areas::new(outline, area);
    let tabs: Vec<Span<'static>> = tabs(outline).into_iter().map(|(span, _)| span).collect();
    frame.render_widget(Line::from(tabs), areas.tabs);
    let lines = body(outline, selected.as_ref(), areas.body);
    let lines: Vec<_> = lines.into_iter().map(|(line, _)| line).collect();
    frame.render_widget(Paragraph::new(lines), areas.body);
    frame.render_widget(hints(outline, selected.as_ref()), areas.hints);
}

/// The part of the page that was drawn at `at`.
pub fn part_at(
    outline: &Outline,
    selection: Option<&Target>,
    area: Rect,
    at: Position,
) -> Option<Part> {
    let areas = Areas::new(outline, area);
    if areas.tabs.contains(at) {
        let mut x = areas.tabs.x;
        return tabs(outline).into_iter().find_map(|(span, tab)| {
            let start = x;
            x = x.saturating_add(u16::try_from(span.width()).unwrap_or(u16::MAX));
            (start..x).contains(&at.x).then_some(tab).flatten()
        });
    }
    if !areas.body.contains(at) {
        return None;
    }
    let selected = outline.selected(selection);
    let lines = body(outline, selected.as_ref(), areas.body);
    let (_, part) = lines.into_iter().nth(usize::from(at.y - areas.body.y))?;
    part
}

/// Where the page's parts go.
struct Areas {
    tabs: Rect,
    body: Rect,
    hints: Rect,
}

impl Areas {
    fn new(outline: &Outline, area: Rect) -> Self {
        let has_tabs = outline.tabs.len() > 1;
        let [tabs, _, body, hints] = Layout::vertical([
            Constraint::Length(u16::from(has_tabs)),
            Constraint::Length(u16::from(has_tabs)),
            Constraint::Fill(1),
            Constraint::Length(1),
        ])
        .areas(area);
        Self { tabs, body, hints }
    }
}

/// The tab line, with the tab that each span is for.
fn tabs(outline: &Outline) -> Vec<(Span<'static>, Option<Part>)> {
    if outline.tabs.len() < 2 {
        return Vec::new();
    }
    let tabs = outline.tabs.iter().enumerate().flat_map(|(at, name)| {
        let label = Span::raw(format!(" {} ", one_line(name)));
        let label = if at == outline.tab {
            label.fg(ACCENT).reversed()
        } else {
            label.dim()
        };
        [(label, Some(Part::Tab(at))), (Span::raw(" "), None)]
    });
    tabs.collect()
}

/// The groups' lines that show in `area`, with what a click on each is on. They are the first
/// ones, or enough further down for the selected row and its detail.
fn body(
    outline: &Outline,
    selected: Option<&Target>,
    area: Rect,
) -> Vec<(Line<'static>, Option<Part>)> {
    if outline.groups.is_empty() {
        return vec![(Line::from(outline.empty.clone()).dim(), None)];
    }
    let mut lines = Vec::new();
    // The selected line, and the line after its detail.
    let mut selection = (0, 0);
    for group in &outline.groups {
        if !lines.is_empty() {
            lines.push((Line::default(), None));
        }
        let is_selected = selected == Some(&Target::Group(group.name.clone()));
        if is_selected {
            selection = (lines.len(), lines.len() + 1);
        }
        lines.push((
            heading(group, is_selected, area.width),
            Some(Part::Group(group.name.clone())),
        ));
        for row in group.rows.iter().filter(|_| !group.folded) {
            let is_selected = selected == Some(&Target::Row(row.id.clone()));
            let start = lines.len();
            let part = Some(Part::Row(row.id.clone()));
            lines.push((title(row, is_selected, area.width), part.clone()));
            if is_selected {
                let detail = detail(row, area.width).into_iter();
                lines.extend(detail.map(|line| (line, part.clone())));
                selection = (start, lines.len());
            }
        }
    }
    let height = usize::from(area.height);
    let first = selection.1.saturating_sub(height).min(selection.0);
    lines.into_iter().skip(first).take(height).collect()
}

fn mark(is_selected: bool) -> Span<'static> {
    if is_selected {
        gutter("›").fg(ACCENT).bold()
    } else {
        gutter("")
    }
}

fn heading(group: &Group, is_selected: bool, width: u16) -> Line<'static> {
    let chevron = if group.folded { "▸ " } else { "▾ " };
    let count = format!("{} ", group.rows.len()).dim();
    let title = one_line(&group.title).bold();
    let left = vec![mark(is_selected), chevron.dim(), title];
    let line = spread(left, vec![count], width);
    if is_selected { line.reversed() } else { line }
}

fn title(row: &Row, is_selected: bool, width: u16) -> Line<'static> {
    let right = format!(" {} ", one_line(&row.right)).dim();
    let left = vec![
        mark(is_selected),
        " ".repeat(INDENT.into()).into(),
        row.mark.clone(),
        " ".into(),
        one_line(&row.title).into(),
    ];
    let line = spread(left, vec![right], width);
    if is_selected { line.reversed() } else { line }
}

/// The row's detail, wrapped under its title.
fn detail(row: &Row, width: u16) -> Vec<Line<'static>> {
    let indent = GUTTER + INDENT + GUTTER;
    let room = usize::from(width.saturating_sub(indent + 1)).max(1);
    let lines = row.detail.iter().flat_map(|text| wrap(text, room));
    lines
        .map(|line| Line::from(vec![" ".repeat(indent.into()).into(), line.dim()]))
        .collect()
}

/// The keys that act on what is selected.
fn hints(outline: &Outline, selected: Option<&Target>) -> Line<'static> {
    let hints: &[Hint] = match selected {
        Some(Target::Group(_)) => &outline.fold_hints,
        Some(Target::Row(id)) => {
            let mut rows = outline.groups.iter().flat_map(|group| &group.rows);
            let row = rows.find(|row| row.id == *id);
            row.map_or(&[], |row| &row.hints)
        }
        None => &[],
    };
    let mut spans = vec![gutter("")];
    for (at, hint) in hints.iter().enumerate() {
        if at > 0 {
            spans.push(" · ".dim());
        }
        spans.push(hint.key.clone().fg(ACCENT));
        spans.push(format!(" {}", hint.label).dim());
    }
    Line::from(spans)
}
