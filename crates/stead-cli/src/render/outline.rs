//! Draws an [`Outline`] page or a [`Sheet`] of it, and says which of its parts is where.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::Stylize;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr;

use super::hyperlink::{self, Link};
use super::{ACCENT, GUTTER, filter_bar, gutter, spread, usage, width_of};
use crate::app::outline::{Group, Hint, Outline, Part, Row, Sheet, Target, with_after};
use crate::text::{one_line, truncate, truncate_start, wrap};

/// How far a row is set in from its group's line.
const INDENT: u16 = 2;

/// The column that a row's title starts in.
const TITLE: u16 = GUTTER + INDENT + GUTTER;

/// The columns that a title keeps at least, before more than a row's `right` is left out.
const LEAST_TITLE: usize = 6;

/// A line of a page, its links, and what a click on it is on.
#[derive(Default)]
struct Shown {
    line: Line<'static>,
    links: Vec<Link>,
    part: Option<Part>,
}

/// Draws `lines` in `area`, with their links.
fn draw_lines(frame: &mut Frame<'_>, lines: Vec<Shown>, area: Rect) {
    let lines = lines.into_iter().map(|it| (it.line, it.links));
    hyperlink::draw_lines(frame, lines, area);
}

/// Draws `outline` in `area`, with `selection` selected, as far as it is still there.
pub fn draw(frame: &mut Frame<'_>, outline: &Outline, selection: Option<&Target>, area: Rect) {
    let selected = outline.selected(selection);
    let hints = hints(outline, selected.as_ref(), area.width);
    let areas = Areas::new(outline, selected.as_ref(), &hints, area);
    let tabs = tabs(outline, areas.tabs.width).into_iter();
    let tabs: Vec<Span<'static>> = tabs.map(|(span, _)| span).collect();
    frame.render_widget(Line::from(tabs), areas.tabs);
    filter_bar::draw(frame, &outline.filter_bar, areas.filter_bar);
    match &outline.figures {
        Some(figures) => {
            let lines = usage::lines(figures, areas.body.width);
            let last = lines.len().saturating_sub(areas.body.height.into());
            let shown = lines.into_iter().skip(figures.scroll.min(last));
            frame.render_widget(Paragraph::new(shown.collect::<Vec<_>>()), areas.body);
        }
        None => {
            let lines = body(outline, selected.as_ref(), areas.body);
            draw_lines(frame, lines, areas.body);
        }
    }
    frame.render_widget(Paragraph::new(hints), areas.hints);
}

/// How far `outline`'s figures scroll in `area`.
pub(crate) fn max_figures_scroll(outline: &Outline, area: Rect) -> usize {
    let Some(figures) = &outline.figures else {
        return 0;
    };
    // Nothing is selected among figures.
    let hints = hints(outline, None, area.width);
    let body = Areas::new(outline, None, &hints, area).body;
    let lines = usage::lines(figures, body.width).len();
    lines.saturating_sub(body.height.into())
}

/// Draws `sheet` in `area`.
pub fn draw_sheet(frame: &mut Frame<'_>, sheet: &Sheet, area: Rect) {
    let areas = SheetAreas::new(sheet, area);
    let back = Line::from(vec!["‹ ".fg(ACCENT), one_line(&sheet.back).dim()]);
    frame.render_widget(back, areas.back);
    let lines = sheet_lines(sheet, areas.body.width);
    let first = sheet.scroll.min(max_scroll(&lines, areas.body));
    let lines = lines.into_iter().skip(first).collect();
    draw_lines(frame, lines, areas.body);
    let hints = hint_lines(&sheet.hints, area.width);
    frame.render_widget(Paragraph::new(hints), areas.hints);
}

/// Whether the line that closes `sheet`, in `area`, was drawn at `at`.
pub(crate) fn is_back(sheet: &Sheet, area: Rect, at: Position) -> bool {
    SheetAreas::new(sheet, area).back.contains(at)
}

/// How far `sheet` scrolls in `area`.
pub(crate) fn sheet_max_scroll(sheet: &Sheet, area: Rect) -> usize {
    let body = SheetAreas::new(sheet, area).body;
    max_scroll(&sheet_lines(sheet, body.width), body)
}

fn max_scroll(lines: &[Shown], area: Rect) -> usize {
    lines.len().saturating_sub(area.height.into())
}

/// Where a sheet's parts go.
struct SheetAreas {
    back: Rect,
    body: Rect,
    hints: Rect,
}

impl SheetAreas {
    fn new(sheet: &Sheet, area: Rect) -> Self {
        let hints = hints_height(&hint_lines(&sheet.hints, area.width), area.height);
        let [back, _, body, hints] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Fill(1),
            Constraint::Length(hints),
        ])
        .areas(area);
        Self { back, body, hints }
    }
}

/// The row's whole line and its detail, in `width` columns.
fn sheet_lines(sheet: &Sheet, width: u16) -> Vec<Shown> {
    let Row {
        title, detail, url, ..
    } = &sheet.row;
    let right = sheet.row.whole_right();
    let mut lines = Vec::new();
    let dim = sheet.row.dim;
    for (at, mut shown) in wrapped(&one_line(title), GUTTER, width)
        .into_iter()
        .enumerate()
    {
        let columns = usize::from(GUTTER)..shown.line.width();
        shown.links.extend(title_link(url.as_deref(), columns));
        if at == 0 {
            shown.line.spans[0] = row_mark(&sheet.row);
        }
        shown.line = if dim {
            shown.line.dim()
        } else {
            shown.line.bold()
        };
        lines.push(shown);
    }
    let dimmed = |shown: Shown| Shown {
        line: shown.line.dim(),
        ..shown
    };
    if !right.is_empty() {
        lines.extend(
            wrapped(&one_line(&right), GUTTER, width)
                .into_iter()
                .map(dimmed),
        );
    }
    if !detail.is_empty() {
        lines.push(Shown::default());
    }
    lines.extend(detail.iter().flat_map(|text| wrapped(text, GUTTER, width)));
    lines
}

/// `text` on lines that are `indent` columns in, in `width` columns, with its links.
fn wrapped(text: &str, indent: u16, width: u16) -> Vec<Shown> {
    let room = usize::from(width.saturating_sub(indent + 1)).max(1);
    let lines = wrap(text, room);
    let links = hyperlink::in_lines(&lines, text);
    let indent = usize::from(indent);
    let shown = lines.into_iter().zip(links).map(|(line, links)| Shown {
        line: Line::from(vec![" ".repeat(indent).into(), line.into()]),
        links: links.into_iter().map(|it| it.shifted(indent)).collect(),
        part: None,
    });
    shown.collect()
}

/// The row's own mark, which takes up its columns even if there is none.
fn row_mark(row: &Row) -> Span<'static> {
    Span::styled(gutter(&row.mark.content).content, row.mark.style)
}

/// The link from a row's title to its web address.
fn title_link(url: Option<&str>, columns: std::ops::Range<usize>) -> Option<Link> {
    Link::new(columns, url?)
}

/// The part of the page that was drawn at `at`.
pub fn part_at(
    outline: &Outline,
    selection: Option<&Target>,
    area: Rect,
    at: Position,
) -> Option<Part> {
    let selected = outline.selected(selection);
    let hints = hints(outline, selected.as_ref(), area.width);
    let areas = Areas::new(outline, selected.as_ref(), &hints, area);
    if areas.tabs.contains(at) {
        let mut x = areas.tabs.x;
        return tabs(outline, areas.tabs.width)
            .into_iter()
            .find_map(|(span, tab)| {
                let start = x;
                x = x.saturating_add(u16::try_from(span.width()).unwrap_or(u16::MAX));
                (start..x).contains(&at.x).then_some(tab).flatten()
            });
    }
    if areas.filter_bar.contains(at) {
        return Some(Part::FilterBar);
    }
    if !areas.body.contains(at) {
        return None;
    }
    let lines = body(outline, selected.as_ref(), areas.body);
    lines
        .into_iter()
        .nth(usize::from(at.y - areas.body.y))?
        .part
}

/// Where the page's parts go.
struct Areas {
    tabs: Rect,
    filter_bar: Rect,
    body: Rect,
    hints: Rect,
}

impl Areas {
    fn new(outline: &Outline, selected: Option<&Target>, hints: &[Line<'_>], area: Rect) -> Self {
        let has_tabs = outline.tabs.len() > 1;
        // However many filters there are, the rows stay in sight.
        let filter_bar = filter_bar::height(&outline.filter_bar, area.width).min(area.height / 3);
        // What is held isn't covered by its own keys, where they take more lines than the ones
        // that were there when it was clicked.
        let under_held = held_line(outline, selected)
            .map(|line| area.bottom().saturating_sub(line.saturating_add(1)))
            .filter(|under| *under > 0);
        let hints = hints_height(hints, area.height).min(under_held.unwrap_or(u16::MAX));
        let [tabs, _, filter_bar, _, body, hints] = Layout::vertical([
            Constraint::Length(u16::from(has_tabs)),
            Constraint::Length(u16::from(has_tabs)),
            Constraint::Length(filter_bar),
            Constraint::Length(u16::from(filter_bar > 0)),
            Constraint::Fill(1),
            Constraint::Length(hints),
        ])
        .areas(area);
        Self {
            tabs,
            filter_bar,
            body,
            hints,
        }
    }
}

/// The tab line in `width` columns, with the tab that each span is for. Where they don't all fit, it
/// is scrolled so that all of the open one shows, and an arrow at an end says that there are more.
fn tabs(outline: &Outline, width: u16) -> Vec<(Span<'static>, Option<Part>)> {
    if outline.tabs.len() < 2 {
        return Vec::new();
    }
    let labels: Vec<String> = outline
        .tabs
        .iter()
        .map(|tab| {
            let name = if outline.is_narrow {
                &tab.short
            } else {
                &tab.name
            };
            format!(" {} ", one_line(name))
        })
        .collect();
    let width = usize::from(width);
    // Each has a space behind it, except the last.
    let span_of = |tabs: &[String]| tabs.iter().map(|it| it.width() + 1).sum::<usize>();
    let is_cut = span_of(&labels) > width + 1;
    // An arrow takes a column at each end.
    let room = if is_cut {
        width.saturating_sub(2)
    } else {
        width
    };
    let mut first = 0;
    while is_cut && first < outline.tab && span_of(&labels[first..=outline.tab]) > room + 1 {
        first += 1;
    }

    let mut line = Vec::new();
    if is_cut {
        let arrow = if first > 0 { "‹" } else { " " };
        let previous = (first > 0).then(|| Part::Tab(first - 1));
        line.push((arrow.fg(ACCENT), previous));
    }
    let mut left = room;
    let mut next = labels.len();
    for (at, label) in labels.into_iter().enumerate().skip(first) {
        if left == 0 {
            next = next.min(at);
            break;
        }
        if label.width() > left {
            next = at;
        }
        let label = Span::raw(truncate(&label, left));
        left -= label.width();
        let label = if at == outline.tab {
            label.fg(ACCENT).reversed()
        } else {
            label.dim()
        };
        line.push((label, Some(Part::Tab(at))));
        if left > 0 {
            line.push((Span::raw(" "), None));
            left -= 1;
        }
    }
    if is_cut && next < outline.tabs.len() {
        line.push((Span::raw(" ".repeat(left)), None));
        line.push(("›".fg(ACCENT), Some(Part::Tab(next))));
    }
    line
}

/// The groups' lines that show in `area`, with what a click on each is on. They are the ones that
/// put what is [held](Outline::held) on its line, under empty lines if there are too few over it.
/// With nothing held, they are the first ones, or enough further down for the selected row and its
/// detail.
fn body(outline: &Outline, selected: Option<&Target>, area: Rect) -> Vec<Shown> {
    if outline.groups.is_empty() {
        return vec![Shown {
            line: Line::from(outline.empty.clone()).dim(),
            ..Shown::default()
        }];
    }
    let mut lines = Vec::new();
    // The selected line, and the line after its detail.
    let mut selection = (0, 0);
    for group in &outline.groups {
        if !lines.is_empty() {
            lines.push(Shown::default());
        }
        let is_selected = selected == Some(&Target::Group(group.name.clone()));
        if is_selected {
            selection = (lines.len(), lines.len() + 1);
        }
        lines.push(Shown {
            line: heading(group, is_selected, area.width),
            links: Vec::new(),
            part: Some(Part::Group(group.name.clone())),
        });
        for row in group.rows.iter().filter(|_| !group.folded) {
            let is_selected = selected == Some(&Target::Row(row.id.clone()));
            if let Some(heading) = &row.heading {
                let heading = wrapped(&one_line(heading), TITLE, area.width);
                lines.extend(heading.into_iter().map(|shown| Shown {
                    line: shown.line.dim(),
                    ..shown
                }));
            }
            let start = lines.len();
            let part = Some(Part::Row(row.id.clone()));
            lines.push(Shown {
                part: part.clone(),
                ..title(row, is_selected, area.width)
            });
            let note_at = TITLE + if row.nested { INDENT } else { 0 };
            if let Some(note) = &row.note {
                let note = wrapped(&one_line(note), note_at, area.width);
                lines.extend(note.into_iter().map(|shown| Shown {
                    line: shown.line.dim(),
                    links: shown.links,
                    part: part.clone(),
                }));
            }
            if is_selected {
                let detail = row.detail.iter().filter(|_| !outline.is_narrow);
                let detail = detail.flat_map(|text| wrapped(text, TITLE, area.width));
                lines.extend(detail.map(|shown| Shown {
                    line: shown.line.dim(),
                    links: shown.links,
                    part: part.clone(),
                }));
                selection = (start, lines.len());
            }
        }
    }
    let height = usize::from(area.height);
    // How far down `area` the selection is held, if it is held within it.
    let down = held_line(outline, selected)
        .filter(|line| (area.y..area.bottom()).contains(line))
        .map(|line| usize::from(line - area.y));
    let (above, first) = match down {
        Some(down) => (
            down.saturating_sub(selection.0),
            selection.0.saturating_sub(down),
        ),
        None => (0, selection.1.saturating_sub(height).min(selection.0)),
    };
    let above = std::iter::repeat_with(Shown::default).take(above);
    above
        .chain(lines.into_iter().skip(first))
        .take(height)
        .collect()
}

/// The screen's line that the selection is held on, if it is what is [held](Outline::held).
fn held_line(outline: &Outline, selected: Option<&Target>) -> Option<u16> {
    let held = outline.held.as_ref()?;
    (selected == Some(&held.target)).then_some(held.line)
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
    let count = group.rows.iter().filter(|row| !row.nested).count();
    let count = format!("{count} ").dim();
    let title = one_line(&group.title).bold();
    let left = vec![mark(is_selected), chevron.dim(), title];
    let line = spread(left, vec![count], width);
    if is_selected { line.reversed() } else { line }
}

fn title(row: &Row, is_selected: bool, width: u16) -> Shown {
    let (text, right) = (one_line(&row.title), one_line(&row.right));
    let indent = if row.nested { INDENT * 2 } else { INDENT };
    let start = usize::from(TITLE - INDENT + indent);
    let (text, right) = match &row.after_right {
        // The title keeps as much as it needs of the left half. The end of the right side says
        // the most, such as where a setting comes from.
        None => {
            let kept = (start + text.width()).min(usize::from(width) / 2);
            let room = usize::from(width).saturating_sub(kept + 2);
            (text, truncate_start(&right, room))
        }
        Some(after) => {
            let room = usize::from(width).saturating_sub(start + 2);
            keeping_right(&text, &right, after, room)
        }
    };
    let right_links = hyperlink::in_line(&right);
    let right = format!(" {right} ").dim();
    // It also gets what the right side leaves.
    let room = usize::from(width).saturating_sub(right.width());
    let mut links: Vec<Link> = hyperlink::in_line(&text)
        .into_iter()
        .map(|link| link.shifted(start))
        .chain(title_link(row.url.as_deref(), start..start + text.width()))
        .map(|link| link.within(room))
        .collect();
    links.extend(right_links.into_iter().map(|link| link.shifted(room + 1)));
    let left = vec![
        mark(is_selected),
        " ".repeat(indent.into()).into(),
        row_mark(row),
        text.into(),
    ];
    let line = spread(left, vec![right], width);
    let line = if row.dim { line.dim() } else { line };
    Shown {
        line: if is_selected { line.reversed() } else { line },
        links,
        part: None,
    }
}

/// The title and the right side of a row that [keeps its right side](Row::after_right), which
/// have `room` columns together.
fn keeping_right(title: &str, right: &str, after: &[String], room: usize) -> (String, String) {
    let least = title.width().min(LEAST_TITLE);
    let fits = |right: &String| right.width() + least <= room;
    let whole = (0..after.len()).map(|from| with_after(right, &after[from..]));
    let right = whole
        .into_iter()
        .find(fits)
        .unwrap_or_else(|| right.to_owned());
    // Only a right side that is wider than the line is cut.
    let right = truncate_start(&right, room);
    let title = truncate_start(title, room.saturating_sub(right.width()));
    (title, right)
}

/// The keys that act on what is selected and then those of the whole page, on as many lines as
/// they need.
fn hints(outline: &Outline, selected: Option<&Target>, width: u16) -> Vec<Line<'static>> {
    let own: &[Hint] = match selected {
        Some(Target::Group(_)) => &outline.fold_hints,
        Some(Target::Row(_)) => outline.selected_row(selected).map_or(&[], |it| &it.hints),
        None => &[],
    };
    hint_lines(own.iter().chain(&outline.hints), width)
}

/// These keys, on as many lines as they need, but at least one.
fn hint_lines<'a>(hints: impl IntoIterator<Item = &'a Hint>, width: u16) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let mut spans = vec![gutter("")];
    for hint in hints {
        let shown = [
            hint.key.clone().fg(ACCENT),
            format!(" {}", hint.label).dim(),
        ];
        let is_first = spans.len() == 1;
        let separator: Span<'static> = " · ".dim();
        let wanted = width_of(&spans) + separator.width() + width_of(&shown);
        if !is_first && wanted > usize::from(width) {
            lines.push(Line::from(std::mem::replace(&mut spans, vec![gutter("")])));
        } else if !is_first {
            spans.push(separator);
        }
        spans.extend(shown);
    }
    lines.push(Line::from(spans));
    lines
}

/// How many lines at the bottom `hints` get of an area this high. The page needs the rest.
fn hints_height(hints: &[Line<'_>], height: u16) -> u16 {
    let lines = u16::try_from(hints.len()).unwrap_or(u16::MAX);
    lines.min((height / 3).max(1))
}
