//! Reading the scrollback and the screen below it as one list of lines.

use std::ops::RangeInclusive;

use libghostty_vt::fmt::{Format, Formatter};
use libghostty_vt::point::{Coordinate, Point};

use crate::screen::read_line;
use crate::{Emulator, Error, Line};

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
    /// the end of the text are left out. A range that goes past the last column or line stops there.
    pub fn text(&self, range: RangeInclusive<Position>) -> Result<String, Error> {
        let (start, end) = range.into_inner();
        let last = Position {
            line: self.line_count()?.saturating_sub(1),
            column: self.terminal.cols()?.saturating_sub(1),
        };
        if start > end || start.line > last.line || start.column > last.column {
            return Ok(String::new());
        }
        let end = if end.line > last.line {
            last
        } else {
            Position {
                column: end.column.min(last.column),
                ..end
            }
        };
        let mut formatter = Formatter::new(&self.terminal)?;
        formatter
            .set_format(Format::Plain)?
            .set_selection(Some(self.select(start, end)?))?
            .set_unwrap(true)?
            .set_trim(true)?;
        Ok(String::from_utf8_lossy(&formatter.format_alloc(None)?).into_owned())
    }
}
