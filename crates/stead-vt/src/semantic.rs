//! The `OSC 133` marks of a snapshot. libghostty-vt's formatter writes none, so
//! [`Emulator::snapshot`] writes them between the text it formats.
//!
//! These sequences don't move the cursor: `P` starts prompt text and marks the cursor's row, `B`
//! starts input, `I` starts input that the next newline ends, and `D` starts output. `C` also
//! starts output, and takes the row's mark off when the cursor is in the first column. `A` isn't
//! used, because it can move to a new line.

use libghostty_vt::mode::Mode;
use libghostty_vt::point::{Coordinate, Point};
use libghostty_vt::screen::{CellContentTag, CellSemanticContent, CellWide, Screen};
use libghostty_vt::snapshot::Decoder;
use libghostty_vt::terminal::Terminal;

use crate::emulator::Rows;
use crate::{Emulator, Error, LineMark};

/// What a terminal makes of the text it prints next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Semantic {
    Output,
    Prompt,
    Input,
    /// Input that the next newline turns into output. Neither that newline nor a wrap marks the row
    /// it goes to.
    InputToEndOfLine,
}

impl Semantic {
    /// Whether text printed now gets the same content as with `other`.
    fn prints_as(self, other: Self) -> bool {
        self == other || (self, other) == (Self::InputToEndOfLine, Self::Input)
    }
}

impl From<CellSemanticContent> for Semantic {
    fn from(content: CellSemanticContent) -> Self {
        match content {
            CellSemanticContent::Output => Self::Output,
            CellSemanticContent::Prompt => Self::Prompt,
            CellSemanticContent::Input => Self::Input,
        }
    }
}

/// The semantic state of the emulator that replays a snapshot, as far as it has been written.
#[derive(Debug)]
pub(crate) struct Pen {
    content: Semantic,
    /// The mark it has on the row being written.
    row_mark: Option<LineMark>,
}

impl Pen {
    pub(crate) fn new() -> Self {
        Self {
            content: Semantic::Output,
            row_mark: None,
        }
    }

    /// Writes `row` up to where its last change of content is, with those changes. `continued` says
    /// whether the row before wraps onto it, and `previous` is that row's mark.
    pub(crate) fn write_row(
        &mut self,
        rows: &mut Rows<'_>,
        row: u32,
        previous: Option<LineMark>,
        continued: bool,
    ) -> Result<(), Error> {
        let emulator = rows.emulator;
        let mark = emulator.row_mark(row)?;
        self.row_mark = None;
        for x in 0..emulator.terminal.cols()? {
            let cell = emulator.cell(x, row)?.cell()?;
            let content = cell.semantic_content()?;
            // Printing the first cell wraps onto the row.
            let wraps = continued && x == 0;
            // Most cells need nothing, and asking a cell more than this takes a while.
            if !wraps && self.content.prints_as(content.into()) {
                continue;
            }
            // The replay prints neither the second half of a wide character nor a blank, and it
            // erases a cell that only has a background colour, whatever the content. Such a cell
            // has no text either.
            if matches!(cell.wide()?, CellWide::SpacerHead | CellWide::SpacerTail)
                || !cell.has_text()?
            {
                continue;
            }
            let mut wanted = Semantic::from(content);
            // A wrap marks the row it goes to, except after `OSC 133;I`.
            if wraps && mark.is_none() && wanted == Semantic::Input {
                wanted = Semantic::InputToEndOfLine;
            }
            if wraps && wanted == Semantic::Prompt && previous.is_none() {
                // `P` would mark the row before, which has no mark. So wrap onto this row as
                // output, and write its first cell again as prompt text.
                rows.write_rows_before(row, continued)?;
                self.set(&mut rows.replay, Semantic::Output, None);
                rows.wrap_onto(row)?;
                self.set(&mut rows.replay, wanted, mark);
                self.row_mark = Some(mark.unwrap_or(LineMark::PromptContinuation));
            } else if !self.content.prints_as(wanted) {
                match emulator.last_printed_before(x, row)? {
                    Some(column) => rows.write_through(row, column)?,
                    None => rows.write_rows_before(row, continued)?,
                }
                // Until the wrap, the cursor is on the row before.
                self.set(
                    &mut rows.replay,
                    wanted,
                    if wraps { previous } else { mark },
                );
                if !wraps && wanted == Semantic::Prompt {
                    self.row_mark = Some(mark.unwrap_or(LineMark::PromptContinuation));
                }
            }
            if wraps && matches!(self.content, Semantic::Prompt | Semantic::Input) {
                self.row_mark = Some(LineMark::PromptContinuation);
            }
        }
        Ok(())
    }

    /// Whether the row just written still needs its mark set or taken off. A mark can't be taken
    /// off a row that goes on into the next one, because that takes a carriage return.
    pub(crate) fn must_fix_mark(&self, mark: Option<LineMark>, continues: bool) -> bool {
        mark != self.row_mark && (mark.is_some() || !continues)
    }

    /// Gives the row just written its mark, once all of its text is written.
    pub(crate) fn fix_mark(&mut self, replay: &mut Vec<u8>, mark: Option<LineMark>) {
        if mark.is_some() {
            push_prompt(replay, mark);
            self.content = Semantic::Prompt;
        } else {
            // In the first column, this takes the mark off.
            replay.extend_from_slice(b"\r\x1b]133;C\x1b\\");
            self.content = Semantic::Output;
        }
    }

    /// Starts output before the newline that ends a row, which would otherwise mark the next row.
    pub(crate) fn end_line(&mut self, replay: &mut Vec<u8>) {
        self.set(replay, Semantic::Output, None);
    }

    /// Whether a newline written now would leave the next row alone.
    pub(crate) fn is_output(&self) -> bool {
        self.content == Semantic::Output
    }

    /// Changes the content, with the cursor on a row marked `mark`.
    fn set(&mut self, replay: &mut Vec<u8>, content: Semantic, mark: Option<LineMark>) {
        if self.content == content {
            return;
        }
        self.content = content;
        match content {
            Semantic::Output => replay.extend_from_slice(b"\x1b]133;D\x1b\\"),
            Semantic::Prompt => push_prompt(replay, mark),
            Semantic::Input => replay.extend_from_slice(b"\x1b]133;B\x1b\\"),
            Semantic::InputToEndOfLine => replay.extend_from_slice(b"\x1b]133;I\x1b\\"),
        }
    }

    /// Writes what has to come before the formatter restores the cursor, which is on the row
    /// `cursor_row` of the scrollback and screen.
    pub(crate) fn prepare_cursor(
        &mut self,
        emulator: &Emulator,
        replay: &mut Vec<u8>,
        cursor_row: u32,
    ) -> Result<CursorSemantic, Error> {
        let cursor = CursorSemantic {
            content: emulator.cursor_semantic()?,
            mark: emulator.row_mark(cursor_row)?,
        };
        // Onto the cursor's row, so that prompt text marks no other row.
        let y = emulator.terminal.cursor_y()?;
        replay.extend_from_slice(format!("\x1b[{};1H", y + 1).as_bytes());
        // Restoring a cursor that is about to wrap prints the character under it again, which has
        // to get the content it had.
        let mut x = emulator.terminal.cursor_x()?;
        if emulator.cell(x, cursor_row)?.cell()?.wide()? == CellWide::SpacerTail {
            x -= 1;
        }
        let cell = emulator.cell(x, cursor_row)?.cell()?;
        let under = if cell.has_text()? {
            Semantic::from(cell.semantic_content()?)
        } else {
            cursor.content
        };
        self.set(replay, under, cursor.mark);
        Ok(cursor)
    }

    /// Writes what comes after the formatter restored the cursor.
    pub(crate) fn restore_cursor(&mut self, replay: &mut Vec<u8>, cursor: &CursorSemantic) {
        self.set(replay, cursor.content, cursor.mark);
    }
}

/// What restores the cursor's semantic state, around the formatter's restoring of the cursor.
pub(crate) struct CursorSemantic {
    content: Semantic,
    mark: Option<LineMark>,
}

/// Starts prompt text, which also marks the cursor's row: as `mark`, or as a continuation when the
/// row has none, which adds no prompt to jump to.
fn push_prompt(replay: &mut Vec<u8>, mark: Option<LineMark>) {
    let kind = if mark == Some(LineMark::Prompt) {
        'i'
    } else {
        'c'
    };
    replay.extend_from_slice(format!("\x1b]133;P;k={kind}\x1b\\").as_bytes());
}

impl Emulator {
    /// The mark of the row `y`, counted from the oldest row of the scrollback.
    pub(crate) fn row_mark(&self, y: u32) -> Result<Option<LineMark>, Error> {
        Ok(LineMark::of(self.cell(0, y)?.row()?.semantic_prompt()?))
    }

    /// The last column before `x` in the row `y` that replaying the row writes to: one with a
    /// character, a space or a background colour.
    fn last_printed_before(&self, x: u16, y: u32) -> Result<Option<u16>, Error> {
        for x in (0..x).rev() {
            let cell = self.cell(x, y)?.cell()?;
            let columns = match cell.wide()? {
                CellWide::Narrow => 1,
                CellWide::Wide => 2,
                CellWide::SpacerHead | CellWide::SpacerTail => continue,
            };
            if cell.content_tag()? != CellContentTag::Codepoint || cell.has_text()? {
                return Ok(Some(x + columns - 1));
            }
        }
        Ok(None)
    }

    /// What the program's next text would be. libghostty-vt doesn't tell, so a copy of the terminal
    /// prints some and is asked what it got.
    fn cursor_semantic(&self) -> Result<Semantic, Error> {
        // On the primary screen, a cursor that isn't at a prompt prints output, which spares the
        // copy.
        if self.terminal.active_screen()? == Screen::Primary
            && !self.terminal.is_cursor_at_prompt()?
        {
            return Ok(Semantic::Output);
        }
        let state = match self.terminal.encode_snapshot_alloc(None) {
            Ok(Some(state)) => state,
            // Inside a sequence over `MAX_UNFINISHED_BYTES`, the terminal can't be copied.
            Ok(None) | Err(libghostty_vt::Error::InvalidValue) => return Ok(Semantic::Output),
            Err(error) => return Err(error.into()),
        };
        let mut copy = Decoder::new_buf(&state)?.ready()?.into_terminal();
        copy.set_mode(Mode::WRAPAROUND, false)?;
        // `CAN` drops an unfinished sequence without acting on it, and `DECSASD` shows output that
        // went to the status line.
        copy.vt_write(b"\x18\x1b[0$}");
        let content = Semantic::from(print(&mut copy)?);
        if content == Semantic::Input {
            copy.vt_write(b"\n");
            if print(&mut copy)? == CellSemanticContent::Output {
                return Ok(Semantic::InputToEndOfLine);
            }
        }
        Ok(content)
    }
}

/// Prints a character at the start of the cursor's row, and returns what content it got.
fn print(terminal: &mut Terminal<'_>) -> Result<CellSemanticContent, Error> {
    terminal.vt_write(b"\r");
    let at = Coordinate {
        x: terminal.cursor_x()?,
        y: terminal.cursor_y()?.into(),
    };
    terminal.vt_write(b"x");
    Ok(terminal
        .grid_ref(Point::Active(at))?
        .cell()?
        .semantic_content()?)
}
