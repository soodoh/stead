//! Draws an [`Outline`] page or a [`Sheet`] of it, and says which of its parts is where.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::Stylize;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr;

use super::hyperlink::{self, Link};
use super::{ACCENT, GUTTER, filter_bar, gutter, spread, width_of};
use crate::app::outline::{Group, Hint, Outline, Part, Row, Sheet, Target};
use crate::text::{one_line, wrap};

/// How far a row is set in from its group's line.
const INDENT: u16 = 2;

/// The column that a row's title starts in.
const TITLE: u16 = GUTTER + INDENT + GUTTER;

/// A line of a page, its links, and what a click on it is on.
#[derive(Default)]
struct Shown {
    line: Line<'static>,
    links: Vec<Link>,
    part: Option<Part>,
}

/// Draws `lines` in `area`, with their links.
fn draw_lines(frame: &mut Frame<'_>, lines: Vec<Shown>, area: Rect) {
    let rows = area.rows().zip(&lines);
    let links: Vec<_> = rows.map(|(row, it)| (row, it.links.clone())).collect();
    let lines: Vec<_> = lines.into_iter().map(|it| it.line).collect();
    frame.render_widget(Paragraph::new(lines), area);
    for (row, links) in links {
        hyperlink::write(frame.buffer_mut(), row, &links);
    }
}

/// Draws `outline` in `area`, with `selection` selected, as far as it is still there.
pub fn draw(frame: &mut Frame<'_>, outline: &Outline, selection: Option<&Target>, area: Rect) {
    let selected = outline.selected(selection);
    let hints = hints(outline, selected.as_ref(), area.width);
    let areas = Areas::new(outline, &hints, area);
    let tabs: Vec<Span<'static>> = tabs(outline).into_iter().map(|(span, _)| span).collect();
    frame.render_widget(Line::from(tabs), areas.tabs);
    filter_bar::draw(frame, &outline.filter_bar, areas.filter_bar);
    let lines = body(outline, selected.as_ref(), areas.body);
    draw_lines(frame, lines, areas.body);
    frame.render_widget(Paragraph::new(hints), areas.hints);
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
        title,
        right,
        detail,
        url,
        ..
    } = &sheet.row;
    let mut lines = Vec::new();
    for (at, mut shown) in wrapped(&one_line(title), GUTTER, width)
        .into_iter()
        .enumerate()
    {
        let columns = usize::from(GUTTER)..shown.line.width();
        shown.links.extend(title_link(url.as_deref(), columns));
        if at == 0 {
            shown.line.spans[0] = row_mark(&sheet.row);
        }
        shown.line = shown.line.bold();
        lines.push(shown);
    }
    let dimmed = |shown: Shown| Shown {
        line: shown.line.dim(),
        ..shown
    };
    if !right.is_empty() {
        lines.extend(
            wrapped(&one_line(right), GUTTER, width)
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
    let areas = Areas::new(outline, &hints, area);
    if areas.tabs.contains(at) {
        let mut x = areas.tabs.x;
        return tabs(outline).into_iter().find_map(|(span, tab)| {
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
    fn new(outline: &Outline, hints: &[Line<'_>], area: Rect) -> Self {
        let has_tabs = outline.tabs.len() > 1;
        // However many filters there are, the rows stay in sight.
        let filter_bar = filter_bar::height(&outline.filter_bar, area.width).min(area.height / 3);
        let [tabs, _, filter_bar, _, body, hints] = Layout::vertical([
            Constraint::Length(u16::from(has_tabs)),
            Constraint::Length(u16::from(has_tabs)),
            Constraint::Length(filter_bar),
            Constraint::Length(u16::from(filter_bar > 0)),
            Constraint::Fill(1),
            Constraint::Length(hints_height(hints, area.height)),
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

/// The tab line, with the tab that each span is for.
fn tabs(outline: &Outline) -> Vec<(Span<'static>, Option<Part>)> {
    if outline.tabs.len() < 2 {
        return Vec::new();
    }
    let tabs = outline.tabs.iter().enumerate().flat_map(|(at, tab)| {
        let name = if outline.is_narrow {
            &tab.short
        } else {
            &tab.name
        };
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
            let start = lines.len();
            let part = Some(Part::Row(row.id.clone()));
            lines.push(Shown {
                part: part.clone(),
                ..title(row, is_selected, area.width)
            });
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

fn title(row: &Row, is_selected: bool, width: u16) -> Shown {
    let (text, right) = (one_line(&row.title), one_line(&row.right));
    let start = usize::from(TITLE);
    let right_links = hyperlink::in_line(&right);
    let right = format!(" {right} ").dim();
    // The title gets what the right side leaves.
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
        " ".repeat(INDENT.into()).into(),
        row_mark(row),
        text.into(),
    ];
    let line = spread(left, vec![right], width);
    Shown {
        line: if is_selected { line.reversed() } else { line },
        links,
        part: None,
    }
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
