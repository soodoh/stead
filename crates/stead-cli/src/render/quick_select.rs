//! What quick select marks on the lines it is on: its matches, and the label of each.

use std::ops::Range;

use ratatui::buffer::{Buffer, Cell, CellDiffOption};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};

use crate::copy_mode::LineSource;
use crate::quick_select::QuickSelect;

/// How a match looks, over its own colours.
const MATCH: Style = Style::new()
    .fg(Color::Yellow)
    .add_modifier(Modifier::UNDERLINED);
/// How a label looks, whatever it covers.
const LABEL: Style = Style::new()
    .fg(Color::Black)
    .bg(Color::Yellow)
    .add_modifier(Modifier::BOLD);
/// How the keys of a label that are typed already look.
const TYPED: Style = Style::new()
    .fg(Color::Yellow)
    .bg(Color::DarkGray)
    .add_modifier(Modifier::BOLD);

/// Marks the matches whose labels go on from what is typed, on the lines drawn in `area`.
pub(super) fn draw(buffer: &mut Buffer, lines: &dyn LineSource, quick: &QuickSelect, area: Rect) {
    let typed = quick.typed();
    let row_of = |line: usize| {
        let row = u16::try_from(line.checked_sub(quick.top())?).ok()?;
        (row < area.height).then(|| area.y + row)
    };
    let column_of = |column: usize| {
        let column = u16::try_from(column).unwrap_or(area.width);
        area.x + column.min(area.width)
    };
    let shown = || {
        let matches = quick.matches().iter();
        matches.filter(|it| it.label().starts_with(typed))
    };
    for found in shown() {
        for (line, columns) in found.parts() {
            let Some(y) = row_of(line) else {
                continue;
            };
            for x in column_of(columns.start)..column_of(columns.end) {
                buffer[(x, y)].set_style(MATCH);
            }
        }
    }
    // Over every match, so that none hides a label.
    for found in shown() {
        let at = found.at();
        let Some(y) = row_of(at.line) else {
            continue;
        };
        let length = u16::try_from(found.label().len()).unwrap_or(area.width);
        // At the end of a row, it moves left to show all of it.
        let start = column_of(at.column).min(area.right().saturating_sub(length).max(area.x));
        let end = area.right().min(start.saturating_add(length));
        blank_cut_characters(buffer, lines, at.line, (area, y), start..end);
        for (nth, (x, key)) in (start..end).zip(found.label().chars()).enumerate() {
            let cell = &mut buffer[(x, y)];
            *cell = Cell::default();
            cell.set_char(key)
                .set_style(if nth < typed.len() { TYPED } else { LABEL });
        }
    }
}

/// Blanks, in the row at `y`, the rest of the wide characters that a label over `columns` of this
/// line covers only a part of.
fn blank_cut_characters(
    buffer: &mut Buffer,
    lines: &dyn LineSource,
    line: usize,
    (area, y): (Rect, u16),
    columns: Range<u16>,
) {
    let cells = &lines.line(line).cells;
    let is_tail = |x: u16| {
        let cell = cells.get(usize::from(x - area.x));
        cell.is_some_and(|it| it.is_tail())
    };
    let mut first = columns.start;
    while first > area.x && is_tail(first) {
        first -= 1;
    }
    let mut end = columns.end;
    while end < area.right() && is_tail(end) {
        end += 1;
    }
    for x in (first..columns.start).chain(columns.end..end) {
        buffer[(x, y)]
            .set_symbol(" ")
            .set_diff_option(CellDiffOption::None);
    }
}
