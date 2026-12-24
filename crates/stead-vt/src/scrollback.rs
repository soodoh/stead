//! Reading the scrollback and the screen below it as one list of lines.

use std::ops::RangeInclusive;

use libghostty_vt::point::{Coordinate, Point};

use crate::screen::read_line;
use crate::{CellWidth, Emulator, Error, Line};

/// The place of a cell in the scrollback and the screen.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Position {
    /// The index of the line, as [`Emulator::line`] takes it.
    pub line: u32,
    /// Counted from 0 at the left.
    pub column: u16,
}

/// Lines are counted from 0 for the oldest line of the scrollback, and go on through the screen, so
/// the top row of the screen is line [`Self::scrollback_len`]. The index of a line goes down when
/// the scrollback is full and drops older ones, and a resize can change it too.
///
/// On the alternate screen there is no scrollback, and the primary screen's can't be read.
///
/// Reading the scrollback decompresses it, so call [`Self::compress_step`] again once idle.
impl Emulator {
    /// The number of lines in the scrollback, without the screen.
    pub fn scrollback_len(&self) -> Result<u32, Error> {
        Ok(u32::try_from(self.terminal.scrollback_rows()?).unwrap_or(u32::MAX))
    }

    /// The number of lines in the scrollback and on the screen.
    pub fn line_count(&self) -> Result<u32, Error> {
        Ok(u32::try_from(self.terminal.total_rows()?).unwrap_or(u32::MAX))
    }

    /// The line at `index`, or `None` when there are fewer lines.
    pub fn line(&self, index: u32) -> Result<Option<Line>, Error> {
        if index >= self.line_count()? {
            return Ok(None);
        }
        let line = read_line(&self.terminal, |x| {
            Point::Screen(Coordinate { x, y: index })
        })?;
        Ok(Some(line))
    }

    /// The plain text from the start of `range` up to and including its end.
    ///
    /// Soft-wrapped lines are joined, and the blanks at the end of each line and the blank lines at
    /// the end of the text are left out. A start past the last column is the start of the next line,
    /// and an end past the last column or line stops there.
    pub fn text(&self, range: RangeInclusive<Position>) -> Result<String, Error> {
        let (mut start, end) = range.into_inner();
        if start.column >= self.terminal.cols()? {
            start = Position {
                line: start.line.saturating_add(1),
                column: 0,
            };
        }
        let mut text = String::new();
        if start > end {
            return Ok(text);
        }
        // libghostty-vt's formatter isn't used, because it ends the line at a soft-wrapped row
        // without text.
        for index in start.line..=end.line {
            let Some(line) = self.line(index)? else {
                break;
            };
            let mut cells = line.cells.as_slice();
            if index == end.line {
                cells = &cells[..cells.len().min(usize::from(end.column) + 1)];
            }
            if index == start.line {
                let mut first = usize::from(start.column);
                if cells[first].width == CellWidth::SpacerTail {
                    // The wide character is in the cell before it.
                    first -= 1;
                }
                cells = &cells[first..];
            }
            for cell in cells {
                match cell.width {
                    CellWidth::SpacerTail | CellWidth::SpacerHead => {}
                    _ if cell.grapheme.is_empty() => text.push(' '),
                    _ => text.push_str(&cell.grapheme),
                }
            }
            if !line.wrapped {
                text.truncate(text.trim_end_matches(' ').len());
                text.push('\n');
            }
        }
        text.truncate(text.trim_end_matches([' ', '\n']).len());
        Ok(text)
    }
}
