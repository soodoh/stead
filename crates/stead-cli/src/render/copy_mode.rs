//! Copy mode and quick select: their lines, in the place of the Terminal or the conversation they
//! are of, and what they say of themselves.

use ratatui::Frame;
use ratatui::buffer::{Buffer, CellDiffOption, CellWidth as _};
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::Span;
use unicode_width::UnicodeWidthStr;

use super::{match_style, matches_told, quick_select, width_of};
use crate::app::{Copying, Mode};
use crate::copy_mode::{CopyMode, LineSource};
use crate::text::truncate_start;

/// How what is selected looks, whatever its own colours are.
const SELECTED: Style = Style::new().fg(Color::Reset).bg(Color::Reset).reversed();

/// Draws the lines that show in `area`, with what copy mode or quick select marks on them.
pub(super) fn draw(frame: &mut Frame<'_>, copying: &Copying, area: Rect, has_cursor: bool) {
    let lines = &*copying.lines;
    let buffer = frame.buffer_mut();
    let area = area.intersection(buffer.area);
    let mode = match &copying.mode {
        Mode::Copy(mode) => mode,
        Mode::QuickSelect(quick) => {
            draw_lines(buffer, lines, (quick.top(), 0), area);
            return quick_select::draw(buffer, lines, quick, area);
        }
    };
    let left = mode.left();
    draw_lines(buffer, lines, (mode.top(), left), area);
    for (row, index) in area.rows().zip(mode.top()..lines.line_count()) {
        let line = lines.line(index);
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
            paint(columns, match_style(is_current));
        }
        if let Some(columns) = mode.selected_on(index, &line) {
            // An empty line shows that it is selected too.
            let end = columns.end.min(line.width().max(1));
            paint(columns.start..end, SELECTED);
        }
    }
    if has_cursor && !area.is_empty() {
        frame.set_cursor_position(cursor(mode, area));
    }
}

/// Draws the lines from `top` on in `area`, from the column `left` of each.
fn draw_lines(
    buffer: &mut Buffer,
    lines: &dyn LineSource,
    (top, left): (usize, usize),
    area: Rect,
) {
    for (row, index) in area.rows().zip(top..lines.line_count()) {
        let line = lines.line(index);
        for (x, cell) in (row.x..row.right()).zip(line.cells.iter().skip(left)) {
            let shown = &mut buffer[(x, row.y)];
            shown.clone_from(cell.drawn());
            if shown.cell_width() > row.right() - x {
                // Half a character would show over what is beside the area.
                shown.set_symbol(" ").set_diff_option(CellDiffOption::None);
            }
        }
    }
}

/// Where the cursor is when copy mode is drawn in `area`.
fn cursor(mode: &CopyMode, area: Rect) -> Position {
    let at = mode.cursor();
    let offset = |at: usize, first: usize, length: u16| {
        let offset = u16::try_from(at.saturating_sub(first)).unwrap_or(u16::MAX);
        offset.min(length.saturating_sub(1))
    };
    Position {
        x: area.x + offset(at.column, mode.left(), area.width),
        y: area.y + offset(at.line, mode.top(), area.height),
    }
}

/// That copy mode or quick select is on. For copy mode also what it searches for, and how far along
/// its matches the cursor is, in at most `width` columns. What goes after it in them is `after`
/// columns wide, and a long query leaves that as much as half of the query's own room.
pub(super) fn status(copying: &Copying, width: usize, after: usize) -> Vec<Span<'static>> {
    let mode = match &copying.mode {
        Mode::Copy(mode) => mode,
        Mode::QuickSelect(_) => return vec!["quick select".into()],
    };
    let mut spans = vec!["copy mode".into()];
    let Some(search) = mode.search() else {
        return spans;
    };
    let caret = if search.is_typing() { "█" } else { "" };
    let told = if search.is_empty() {
        String::new()
    } else {
        let at = mode.match_at_cursor();
        let at = at.filter(|_| !search.is_typing());
        format!("  {}", matches_told(search.count(), at, false))
    };
    spans.push(" · ".dim());
    let room = width.saturating_sub(width_of(&spans) + caret.width() + told.width());
    let room = room - after.min(room / 2);
    // The end of a long query is what is being typed.
    let query = truncate_start(&search.text(), room);
    spans.extend([format!("{query}{caret}").into(), told.dim()]);
    spans
}
