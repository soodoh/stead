use std::fmt;
use std::io::Write;
use std::ops::RangeInclusive;

use libghostty_vt::color::Rgb;
use libghostty_vt::fmt::{Extras, Format, Formatter};
use libghostty_vt::grid_ref::GridRef;
use libghostty_vt::mode::Mode;
use libghostty_vt::point::{Coordinate, Point};
use libghostty_vt::screen::{CellContentTag, CellWide, Screen};
use libghostty_vt::style::StyleColor;
use libghostty_vt::terminal::{CompressionMode, CompressionResult};
use libghostty_vt::unicode::codepoint_width;
use libghostty_vt::{RenderState, Terminal};

use crate::Palette;
use crate::events::Effects;
use crate::input::Encoders;
use crate::modes::{MOUSE_FORMAT_MODES, MOUSE_TRACKING_MODES, mouse_format, mouse_tracking};
use crate::screen::{CursorShape, Screen as ScreenRead, grapheme};
use crate::scrollback::Position;
use crate::semantic::Pen;

const MAX_SCROLLBACK_LINES: usize = 10_000;

/// The longest unfinished escape sequence a snapshot can carry on from. Only strings such as
/// clipboard writes get anywhere near it.
const MAX_UNFINISHED_BYTES: usize = 1024 * 1024;

/// A failure inside libghostty-vt, such as running out of memory.
#[derive(Debug)]
pub struct Error(libghostty_vt::Error);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "terminal emulator: {}", self.0)
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

impl From<libghostty_vt::Error> for Error {
    fn from(error: libghostty_vt::Error) -> Self {
        Self(error)
    }
}

/// A terminal emulator: a program's output goes in, and what its Terminal shows comes out.
///
/// The PTY holder's emulator gives snapshots of the Terminal ([`Self::snapshot`]) and answers the
/// program's queries ([`Self::set_query_replies`]). A client's emulator, which starts from such a
/// snapshot, is what the client draws the Terminal from ([`Self::read_screen`]) and encodes input
/// with ([`Self::encode_key`], [`Self::encode_mouse`], [`Self::encode_paste`] and
/// [`Self::encode_focus`]).
///
/// It keeps up to 10,000 lines of scrollback. The oldest lines are dropped a block at a time, so it
/// can hold a few hundred fewer, or a few thousand fewer when the screen is very narrow.
/// Below 5 columns it can also hold more, because a block then has more lines than that.
///
/// libghostty-vt isn't thread-safe, so an emulator stays on the thread that created it.
#[derive(Debug)]
pub struct Emulator {
    pub(crate) terminal: Terminal<'static>,
    /// How many columns wide its owner made it.
    cols: u16,
    /// Only for the shape of the cursor.
    pub(crate) render: RenderState<'static>,
    /// The last read of the screen.
    pub(crate) screen: ScreenRead,
    /// Whether the screen may have changed since `screen` was read.
    pub(crate) screen_is_stale: bool,
    pub(crate) encoders: Encoders,
}

impl Emulator {
    /// Creates an emulator with an empty screen. Fails when `cols` or `rows` is 0.
    pub fn new(cols: u16, rows: u16) -> Result<Self, Error> {
        let mut terminal = Terminal::new(cols, rows)?;
        // Without a byte limit, which would otherwise be reached long before the line limit.
        terminal.set_scrollback_max_bytes(Some(usize::MAX))?;
        terminal.set_scrollback_max_lines(Some(MAX_SCROLLBACK_LINES))?;
        terminal.set_continuation_max_bytes(MAX_UNFINISHED_BYTES)?;
        // Ignores kitty graphics, whose images a snapshot couldn't carry. The alternate screen
        // takes the limit over from the primary one.
        terminal.set_kitty_image_storage_limit(Some(0))?;
        Effects::register(&mut terminal)?;
        let mut emulator = Self {
            terminal,
            cols,
            render: RenderState::new()?,
            screen: ScreenRead::default(),
            screen_is_stale: true,
            encoders: Encoders::new()?,
        };
        emulator.set_palette(&Palette::default())?;
        Ok(emulator)
    }

    /// Feeds the program's output to the emulator. A chunk can end anywhere, even inside an escape
    /// sequence or a character.
    ///
    /// Only its owner changes its size. A program that changes the width (`DECCOLM`, once it has set
    /// mode 40) clears the screen as usual, but the width is back to what it was after this chunk.
    pub fn feed(&mut self, bytes: &[u8]) {
        self.screen_is_stale = true;
        self.terminal.vt_write(bytes);
        if self.terminal.cols().is_ok_and(|cols| cols != self.cols)
            && let Ok(rows) = self.terminal.rows()
        {
            // This can only fail for lack of memory, and then the next chunk tries again.
            let _ = self.resize(self.cols, rows);
        }
    }

    /// Changes the size of the screen. Soft-wrapped lines on the primary screen wrap again at the
    /// new width, also while a program is on the alternate screen or has autowrap off. Fails, and
    /// changes nothing, when `cols` or `rows` is 0.
    pub fn resize(&mut self, cols: u16, rows: u16) -> Result<(), Error> {
        // With autowrap off, libghostty-vt would cut the primary screen and its scrollback at the
        // new width instead of wrapping their lines again.
        let autowrap = self.terminal.mode(Mode::WRAPAROUND)?;
        if !autowrap {
            self.terminal.set_mode(Mode::WRAPAROUND, true)?;
        }
        self.screen_is_stale = true;
        // Stead has no use for the size of a cell in pixels.
        let resized = self.terminal.resize(cols, rows, 0, 0);
        if !autowrap {
            self.terminal.set_mode(Mode::WRAPAROUND, false)?;
        }
        resized?;
        self.cols = cols;
        Ok(())
    }

    /// Takes a snapshot: opaque bytes that give a fresh emulator of the same size the same screen.
    /// Feed them to it, then feed it the output that follows the snapshot.
    ///
    /// The scrollback comes first, then the screen, then the state around it: the cursor, modes,
    /// margins, tab stops, the title, the working directory and the colours the program set. A
    /// snapshot taken inside an escape sequence or a character ends with its unfinished part.
    ///
    /// While a program is on the alternate screen, the snapshot holds only that screen, so the
    /// primary screen and its scrollback are missing when the program leaves it.
    ///
    /// These are always missing:
    /// - the cursor saved by `DECSC` and modes saved by `XTSAVE`;
    /// - kitty keyboard flags under the current ones, which a program that exits goes back to;
    /// - the character that `REP` would repeat;
    /// - the pointer shape (`OSC 22`) and whether the program wants Shift with the mouse
    ///   (`XTSHIFTESCAPE`);
    /// - what `OSC 133;A` said about clicks and about redrawing the prompt after a resize;
    /// - which characters `DECSCA` protects from erasing;
    /// - that the program sent its output to the status line (`DECSASD`), which hides it.
    ///
    /// A soft-wrapped line that was partly erased since may not reflow after a replay, and joined
    /// emoji may change width in a row where the program turned grapheme clustering on or off
    /// midway.
    ///
    /// `OSC 133` marks and the content of each cell are replayed, with these exceptions:
    /// - a row without a mark can come back marked as a continuation when it holds prompt text, or
    ///   when the cursor is on it and would print prompt text. A program gets there by moving the
    ///   cursor while it writes a prompt;
    /// - the blank that a wide character leaves when it wraps can change its content;
    /// - inside an unfinished sequence over 1 MiB, the text that follows counts as output.
    ///
    /// Reading the scrollback decompresses it, so call [`Self::compress_step`] again once idle.
    pub fn snapshot(&mut self) -> Result<Vec<u8>, Error> {
        let marks = self.effects().sent_prompt_marks;
        let mut snapshot = self.format_screen(marks)?;
        self.push_colours(&mut snapshot)?;
        self.push_title(&mut snapshot)?;
        self.push_cursor_shape(&mut snapshot)?;
        self.push_mouse_modes(&mut snapshot)?;
        // Last, because the bytes fed next must carry on from it.
        self.push_unfinished_sequence(&mut snapshot)?;
        Ok(snapshot)
    }

    /// Compresses part of the scrollback, in well under a millisecond, and returns whether there is
    /// more to compress.
    ///
    /// The emulator has no clock, so its owner calls this once the program has been quiet for a
    /// while, until it returns `false`, and then again once new output, a snapshot or a read of the
    /// scrollback has been followed by a quiet spell. It never changes what a snapshot holds.
    pub fn compress_step(&mut self) -> Result<bool, Error> {
        let result = self.terminal.compress(CompressionMode::Incremental)?;
        Ok(result == CompressionResult::Pending)
    }

    /// The memory the screen and scrollback take up, in bytes.
    pub fn memory_bytes(&self) -> Result<u64, Error> {
        let usage = self.terminal.memory_usage()?;
        Ok(usage.primary.resident_bytes + usage.alternate.resident_bytes)
    }

    /// The scrollback, the screen, and the state libghostty-vt's formatter knows how to restore.
    fn format_screen(&mut self, marks: bool) -> Result<Vec<u8>, Error> {
        // The formatter restores modes before text, so some would change how the text replays.
        let mut overrides = vec![
            // `Rows::wrap_onto` writes a cell twice, which would otherwise push the text along.
            (Mode::INSERT, false),
            // With autowrap off, every soft-wrapped line would be cut at the right margin.
            (Mode::WRAPAROUND, true),
            // `format_rows` turns this on for the rows that need it.
            (Mode::GRAPHEME_CLUSTER, false),
        ];
        // Leaving the alternate screen through another mode than the one that entered it leaves the
        // first one set, which would replay the primary screen onto the alternate one.
        if self.terminal.active_screen()? == Screen::Primary {
            overrides.extend([
                (Mode::ALT_SCREEN_LEGACY, false),
                (Mode::ALT_SCREEN, false),
                (Mode::ALT_SCREEN_SAVE, false),
            ]);
        }
        let mut overridden = Vec::new();
        for (mode, value) in overrides {
            if self.terminal.mode(mode)? != value {
                self.terminal.set_mode(mode, value)?;
                overridden.push(mode);
            }
        }
        let formatted = self.format_rows(marks);
        for &mode in &overridden {
            let value = self.terminal.mode(mode)?;
            self.terminal.set_mode(mode, !value)?;
        }
        let mut formatted = formatted?;
        if overridden.contains(&Mode::INSERT) {
            formatted.extend_from_slice(b"\x1b[4h");
        }
        if overridden.contains(&Mode::WRAPAROUND) {
            formatted.extend_from_slice(b"\x1b[?7l");
        }
        if overridden.contains(&Mode::GRAPHEME_CLUSTER) {
            formatted.extend_from_slice(clustering_sequence(true));
        }
        Ok(formatted)
    }

    /// Formats every row, with all the state around them. Grapheme clustering is off afterwards.
    /// With `marks`, the `OSC 133` sequences for the rows, cells and cursor go in between.
    fn format_rows(&self, marks: bool) -> Result<Vec<u8>, Error> {
        let total = self.line_count()?;
        let last_column = self.terminal.cols()? - 1;
        let mut rows = Rows {
            emulator: self,
            replay: Vec::new(),
            start: Position::default(),
        };
        let mut pen = marks.then(Pen::new);
        // What goes between the last of the text and the state after it.
        let mut after_text = Vec::new();
        let mut clustering = false;
        // Whether the row before goes on into this one, and its mark.
        let mut continued = false;
        let mut previous = None;
        for row in 0..total {
            let clustered = self.is_clustered(row)?;
            if clustered != clustering {
                rows.write_rows_before(row, continued)?;
                rows.replay
                    .extend_from_slice(clustering_sequence(clustered));
                clustering = clustered;
            }
            let is_last = row + 1 == total;
            let cut = !is_last && self.must_cut_after(row)?;
            let continues = !is_last && !cut && self.cell(0, row)?.row()?.is_wrapped()?;
            let mark = self.row_mark(row)?;
            let mut fix_mark = false;
            if let Some(pen) = &mut pen {
                pen.write_row(&mut rows, row, previous, continued)?;
                fix_mark = pen.must_fix_mark(mark, continues);
            }
            let ends_content = !continues && pen.as_ref().is_some_and(|pen| !pen.is_output());
            if is_last {
                if let Some(pen) = &mut pen
                    && fix_mark
                {
                    pen.fix_mark(&mut after_text, mark);
                }
            } else if cut || fix_mark || ends_content {
                rows.write_through(row, last_column)?;
                if let Some(pen) = &mut pen {
                    if fix_mark {
                        pen.fix_mark(&mut rows.replay, mark);
                    }
                    if !continues {
                        pen.end_line(&mut rows.replay);
                    }
                }
                if !continues {
                    rows.replay.extend_from_slice(b"\r\n");
                }
            }
            continued = continues;
            previous = mark;
        }
        let Rows {
            replay: before,
            start,
            ..
        } = rows;
        let rest = start..=Position {
            line: total.saturating_sub(1),
            column: last_column,
        };

        let screen_top = total - u32::from(self.terminal.rows()?);
        let cursor_row = screen_top + u32::from(self.terminal.cursor_y()?);
        let cursor = match &mut pen {
            Some(pen) => Some(pen.prepare_cursor(self, &mut after_text, cursor_row)?),
            None => None,
        };

        // The formatter would write all 256 palette entries, not only those the program set.
        let extras = Extras::ALL.difference(Extras::PALETTE);
        let mut formatted = self.format(rest.clone(), extras)?;
        if !before.is_empty() || !after_text.is_empty() {
            // `formatted` is the modes and tab stops, then the text of `rest`, then all other state.
            let text = self.format(rest.clone(), Extras::NONE)?.len();
            let text_end = self.format(rest, Extras::MODES | Extras::TABSTOPS)?.len();
            // Restoring a cursor that is about to wrap prints the character under it again.
            let clustered = self.is_clustered(cursor_row)?;
            if clustered != clustering {
                after_text.extend_from_slice(clustering_sequence(clustered));
            }
            if clustered {
                formatted.extend_from_slice(clustering_sequence(false));
            }
            formatted.splice(text_end..text_end, after_text);
            let text_start = text_end - text;
            formatted.splice(text_start..text_start, before);
        }
        if let Some(pen) = &mut pen
            && let Some(cursor) = cursor
        {
            pen.restore_cursor(&mut formatted, &cursor);
        }
        Ok(formatted)
    }

    /// Whether `row` has a character that only grapheme clustering (mode 2027) could have printed,
    /// such as an emoji joined from several wide ones. A program can turn the mode on and off, so
    /// the mode's current state doesn't tell.
    fn is_clustered(&self, row: u32) -> Result<bool, Error> {
        if !self.cell(0, row)?.row()?.has_grapheme_cluster()? {
            return Ok(false);
        }
        let mut characters = Vec::new();
        for x in 0..self.terminal.cols()? {
            let cell = self.cell(x, row)?;
            // Without clustering, a cell holds one character, as wide as it is on its own, and any
            // that take up no space.
            if let [first, joined @ ..] = grapheme(&cell, &mut characters)?
                && !joined.is_empty()
            {
                let is_wide = cell.cell()?.wide()? == CellWide::Wide;
                if is_wide != (codepoint_width(*first) == 2)
                    || joined.iter().any(|&joined| codepoint_width(joined) > 0)
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Whether the line that continues from `row` onto the next one has to be cut there, because
    /// printing it wouldn't give both rows the same cells again. Then it no longer reflows.
    ///
    /// Programs that redraw part of a wrapped line leave such rows behind.
    fn must_cut_after(&self, row: u32) -> Result<bool, Error> {
        let next_first = self.cell(0, row + 1)?;
        let wrapped = self.cell(0, row)?.row()?.is_wrapped()?;
        if !wrapped && !next_first.row()?.is_wrap_continuation()? {
            return Ok(false);
        }
        // Only text that runs up to the right margin and on past it wraps. A wide character that
        // doesn't fit in the last column leaves a spacer there.
        let last_column = self.terminal.cols()? - 1;
        let next = next_first.cell()?;
        let mut last = self.cell(last_column, row)?.cell()?;
        let mut wraps = wrapped && next.has_text()?;
        if last_column > 0 && last.wide()? == CellWide::SpacerHead {
            last = self.cell(last_column - 1, row)?.cell()?;
            wraps &= next.wide()? == CellWide::Wide;
        }
        wraps &= last.has_text()? || last.wide()? == CellWide::SpacerTail;
        if !wraps {
            return Ok(true);
        }
        // Wrapping at the bottom of the screen scrolls, which fills the new row with the text's
        // background colour. That mustn't show in cells that have none.
        if next_first.style()?.bg_color != StyleColor::None {
            for x in 1..=last_column {
                let cell = self.cell(x, row + 1)?.cell()?;
                if cell.content_tag()? == CellContentTag::Codepoint
                    && cell.wide()? == CellWide::Narrow
                    && !cell.has_text()?
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Formats the cells from the start of `range` to its end.
    fn format(&self, range: RangeInclusive<Position>, extras: Extras) -> Result<Vec<u8>, Error> {
        let terminal = &self.terminal;
        let (from, mut to) = range.into_inner();
        if to.column > 0 && self.cell(to.column, to.line)?.cell()?.wide()? == CellWide::SpacerHead {
            // Ending there would include the wide character that wrapped onto the next row.
            to.column -= 1;
        }
        if from > to {
            // Only that spacer is left.
            return Ok(Vec::new());
        }
        let start = self.cell(from.column, from.line)?;
        let end = self.cell(to.column, to.line)?;
        let mut formatter = Formatter::new(terminal)?;
        formatter
            .set_format(Format::Vt)?
            .set_selection(Some(terminal.select(start, end, false)))?
            // Soft-wrapped lines wrap again on replay, so they can still reflow after it.
            .set_unwrap(true)?
            // Without the blank rows at the end, scrollback would replay onto the screen.
            .set_trim(false)?
            .set_extras(extras)?;
        Ok(formatter.format_alloc(None)?.to_vec())
    }

    /// The cell at `x` in the row `y`, counted from the oldest row of the scrollback.
    pub(crate) fn cell(&self, x: u16, y: u32) -> Result<GridRef<'_>, Error> {
        Ok(self.terminal.grid_ref(Point::Screen(Coordinate { x, y }))?)
    }

    /// The colours the program changed. Those it left alone keep the replaying emulator's default.
    fn push_colours(&self, snapshot: &mut Vec<u8>) -> Result<(), Error> {
        let terminal = &self.terminal;
        let palette = terminal.color_palette()?.0;
        let default_palette = terminal.default_color_palette()?.0;
        for (index, (colour, default)) in palette.iter().zip(&default_palette).enumerate() {
            if colour != default {
                push_colour(snapshot, format_args!("4;{index}"), *colour);
            }
        }
        for (code, colour, default) in [
            (10, terminal.fg_color()?, terminal.default_fg_color()?),
            (11, terminal.bg_color()?, terminal.default_bg_color()?),
            (
                12,
                terminal.cursor_color()?,
                terminal.default_cursor_color()?,
            ),
        ] {
            if let Some(colour) = colour
                && Some(colour) != default
            {
                push_colour(snapshot, format_args!("{code}"), colour);
            }
        }
        Ok(())
    }

    fn push_title(&self, snapshot: &mut Vec<u8>) -> Result<(), Error> {
        let title = self.terminal.title()?;
        if !title.is_empty() {
            snapshot.extend_from_slice(b"\x1b]2;");
            snapshot.extend_from_slice(title);
            snapshot.extend_from_slice(b"\x1b\\");
        }
        Ok(())
    }

    fn push_cursor_shape(&mut self, snapshot: &mut Vec<u8>) -> Result<(), Error> {
        let blinking_shape = match self.cursor_shape()? {
            CursorShape::Underline => 3,
            CursorShape::Bar => 5,
            // A block is what every emulator starts with.
            CursorShape::Block => return Ok(()),
        };
        // The same sequence sets blinking, so it has to repeat what the formatter restored.
        let steady = u8::from(!self.terminal.mode(Mode::CURSOR_BLINKING)?);
        push(snapshot, format_args!("\x1b[{} q", blinking_shape + steady));
        Ok(())
    }

    /// Sets the mouse tracking mode and format that are in effect again. The one a program set last
    /// wins, while the formatter restores all that are set in the order of their numbers.
    fn push_mouse_modes(&self, snapshot: &mut Vec<u8>) -> Result<(), Error> {
        let tracking = mouse_tracking(&self.terminal)?;
        self.push_mouse_mode(snapshot, MOUSE_TRACKING_MODES, tracking)?;
        let format = mouse_format(&self.terminal)?;
        self.push_mouse_mode(snapshot, MOUSE_FORMAT_MODES, format)
    }

    /// Sets the one of `modes` that is `in_effect` again, or none of them when none is.
    fn push_mouse_mode<T: Copy + PartialEq>(
        &self,
        snapshot: &mut Vec<u8>,
        modes: [(Mode, T); 4],
        in_effect: T,
    ) -> Result<(), Error> {
        let mut any_on = false;
        let mut off = None;
        for (mode, value) in modes {
            if value == in_effect {
                push(snapshot, format_args!("\x1b[?{}h", mode.value()));
                return Ok(());
            }
            if self.terminal.mode(mode)? {
                any_on = true;
            } else {
                off = Some(mode);
            }
        }
        if any_on && let Some(mode) = off {
            // Turning any of them off, even one that is off already, leaves none in effect.
            push(snapshot, format_args!("\x1b[?{}l", mode.value()));
        }
        Ok(())
    }

    fn push_unfinished_sequence(&self, snapshot: &mut Vec<u8>) -> Result<(), Error> {
        match self.terminal.continuation_alloc(None) {
            Ok(unfinished) => {
                snapshot.extend_from_slice(unfinished.as_deref().unwrap_or_default());
                Ok(())
            }
            // The unfinished sequence is a string over `MAX_UNFINISHED_BYTES`. Its start is lost,
            // so its rest goes into a string that no emulator acts on, instead of onto the screen.
            Err(libghostty_vt::Error::InvalidValue) => {
                snapshot.extend_from_slice(b"\x1b]!");
                Ok(())
            }
            Err(error) => Err(error.into()),
        }
    }
}

/// The text of a snapshot, as far as it has been written.
pub(crate) struct Rows<'a> {
    pub(crate) emulator: &'a Emulator,
    /// What replays the cells before `start`.
    pub(crate) replay: Vec<u8>,
    start: Position,
}

impl Rows<'_> {
    /// Writes the cells that are left up to `column` of `row`.
    pub(crate) fn write_through(&mut self, row: u32, column: u16) -> Result<(), Error> {
        let end = Position { line: row, column };
        if self.start > end {
            return Ok(());
        }
        let text = self.emulator.format(self.start..=end, Extras::NONE)?;
        self.replay.extend_from_slice(&text);
        self.start = if column + 1 == self.emulator.terminal.cols()? {
            Position {
                line: row + 1,
                column: 0,
            }
        } else {
            Position {
                line: row,
                column: column + 1,
            }
        };
        Ok(())
    }

    /// Writes the first cell of `row`, which the row before wraps onto, and goes back to write
    /// `row` from its start.
    pub(crate) fn wrap_onto(&mut self, row: u32) -> Result<(), Error> {
        self.write_through(row, 0)?;
        self.replay.push(b'\r');
        self.start = Position {
            line: row,
            column: 0,
        };
        Ok(())
    }

    /// Writes the rows that are left before `row`. `continued` says whether the last of them wraps
    /// onto it, and otherwise a newline follows.
    pub(crate) fn write_rows_before(&mut self, row: u32, continued: bool) -> Result<(), Error> {
        if self.start.line < row {
            self.write_through(row - 1, self.emulator.terminal.cols()? - 1)?;
            if !continued {
                self.replay.extend_from_slice(b"\r\n");
            }
        }
        Ok(())
    }
}

/// The sequence that turns grapheme clustering on or off.
fn clustering_sequence(on: bool) -> &'static [u8] {
    if on { b"\x1b[?2027h" } else { b"\x1b[?2027l" }
}

fn push_colour(snapshot: &mut Vec<u8>, target: fmt::Arguments<'_>, Rgb { r, g, b }: Rgb) {
    push(
        snapshot,
        format_args!("\x1b]{target};rgb:{r:02x}/{g:02x}/{b:02x}\x1b\\"),
    );
}

fn push(snapshot: &mut Vec<u8>, sequence: fmt::Arguments<'_>) {
    snapshot
        .write_fmt(sequence)
        .expect("writing to a Vec never fails");
}
