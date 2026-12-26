//! Copy mode: its lines, in the place of the Terminal or the conversation they are of, and what it
//! says of itself.

use ratatui::Frame;
use ratatui::buffer::{CellDiffOption, CellWidth as _};
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::Span;

use crate::app::Copying;
use crate::copy_mode::Search;

/// How a match looks, like one that find has found.
const MATCH: Style = Style::new().fg(Color::Yellow).reversed();

/// How what is selected looks, whatever its own colours are.
const SELECTED: Style = Style::new().fg(Color::Reset).bg(Color::Reset).reversed();

/// Draws the lines that show in `area`.
pub(super) fn draw(frame: &mut Frame<'_>, copying: &Copying, area: Rect, has_cursor: bool) {
    let Copying { lines, mode, .. } = copying;
    let left = mode.left();
    let buffer = frame.buffer_mut();
    let area = area.intersection(buffer.area);
    for (row, index) in area.rows().zip(mode.top()..lines.line_count()) {
        let line = lines.line(index);
        for (x, cell) in (row.x..row.right()).zip(line.cells.iter().skip(left)) {
            let shown = &mut buffer[(x, row.y)];
            shown.clone_from(cell.drawn());
            if shown.cell_width() > row.right() - x {
                // Half a character would show over what is beside the area.
                shown.set_symbol(" ").set_diff_option(CellDiffOption::None);
            }
        }
        let mut paint = |columns: std::ops::Range<usize>, style: Style| {
            let on_row = |column: usize| {
                let x = column.saturating_sub(left).min(row.width.into());
                row.x + u16::try_from(x).unwrap_or(row.width)
            };
            for x in on_row(columns.start)..on_row(columns.end) {
                buffer[(x, row.y)].set_style(style);
            }
        };
        for (columns, is_current) in mode.matches_on(index) {
            let style = if is_current {
                MATCH.bold().underlined()
            } else {
                MATCH
            };
            paint(columns, style);
        }
        if let Some(columns) = mode.selected_on(index, &line) {
            // An empty line shows that it is selected too.
            let end = columns.end.min(line.width().max(1));
            paint(columns.start..end, SELECTED);
        }
    }
    if has_cursor {
        frame.set_cursor_position(cursor(copying, area));
    }
}

/// Where the cursor is when copy mode is drawn in `area`.
fn cursor(copying: &Copying, area: Rect) -> Position {
    let at = copying.mode.cursor();
    let offset = |at: usize, first: usize, length: u16| {
        let offset = u16::try_from(at.saturating_sub(first)).unwrap_or(u16::MAX);
        offset.min(length.saturating_sub(1))
    };
    Position {
        x: area.x + offset(at.column, copying.mode.left(), area.width),
        y: area.y + offset(at.line, copying.mode.top(), area.height),
    }
}

/// That copy mode is on, what it searches for, and how far along its matches the cursor is.
pub(super) fn status(copying: &Copying) -> Vec<Span<'static>> {
    let mut spans = vec!["copy mode".into()];
    let Some(search) = copying.mode.search() else {
        return spans;
    };
    let caret = if search.is_typing() { "█" } else { "" };
    spans.extend([" · ".dim(), format!("{}{caret}", search.text()).into()]);
    if !search.is_empty() {
        let told = found(search, copying.mode.match_at_cursor());
        spans.extend(["  ".into(), told.dim()]);
    }
    spans
}

fn found(search: &Search, current: Option<usize>) -> String {
    match (search.count(), current) {
        (0, _) => "no matches".to_owned(),
        (count, Some(at)) if !search.is_typing() => format!("{} of {count}", at + 1),
        (1, _) => "1 match".to_owned(),
        (count, _) => format!("{count} matches"),
    }
}
