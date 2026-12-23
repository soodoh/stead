use std::fmt;
use std::io::Write;
use std::ops::RangeInclusive;

use libghostty_vt::color::Rgb;
use libghostty_vt::fmt::{Extras, Format, Formatter};
use libghostty_vt::mode::Mode;
use libghostty_vt::point::{Coordinate, Point};
use libghostty_vt::screen::{CellContentTag, CellWide, Screen};
use libghostty_vt::style::StyleColor;
use libghostty_vt::terminal::{CompressionMode, CompressionResult, CursorStyle};
use libghostty_vt::{RenderState, Terminal};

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

/// A terminal emulator: a program's output goes in, and a snapshot of its Terminal comes out.
///
/// It keeps up to 10,000 lines of scrollback. The oldest lines are dropped a block at a time, so it
/// can hold a few hundred fewer, or a few thousand fewer when the screen is very narrow.
///
/// Queries in the output, such as for the cursor's position, get no answer.
///
/// libghostty-vt isn't thread-safe, so an emulator stays on the thread that created it.
#[derive(Debug)]
pub struct Emulator {
    terminal: Terminal<'static>,
}

impl Emulator {
    /// Creates an emulator with an empty screen. Fails when `cols` or `rows` is 0.
    pub fn new(cols: u16, rows: u16) -> Result<Self, Error> {
        let mut terminal = Terminal::new(cols, rows)?;
        // Without a byte limit, which would otherwise be reached long before the line limit.
        terminal.set_scrollback_max_bytes(Some(usize::MAX))?;
        terminal.set_scrollback_max_lines(Some(MAX_SCROLLBACK_LINES))?;
        terminal.set_continuation_max_bytes(MAX_UNFINISHED_BYTES)?;
        Ok(Self { terminal })
    }

    /// Feeds the program's output to the emulator. A chunk can end anywhere, even inside an escape
    /// sequence or a character.
    pub fn feed(&mut self, bytes: &[u8]) {
        self.terminal.vt_write(bytes);
    }

    /// Changes the size of the screen. Soft-wrapped lines on the primary screen wrap again at the
    /// new width. Fails, and changes nothing, when `cols` or `rows` is 0.
    pub fn resize(&mut self, cols: u16, rows: u16) -> Result<(), Error> {
        // Stead has no use for the size of a cell in pixels.
        Ok(self.terminal.resize(cols, rows, 0, 0)?)
    }

    /// Takes a snapshot: opaque bytes that give a fresh emulator of the same size the same screen.
    /// Feed them to it, then feed it the output that follows the snapshot.
    ///
    /// The scrollback comes first, then the screen, then the state around it: the cursor, modes,
    /// margins, tab stops, the title, the working directory and the colours the program set. A
    /// snapshot taken inside an escape sequence or a character ends with its unfinished part.
    ///
    /// While a program is on the alternate screen, the snapshot holds only that screen, so the
    /// primary screen and its scrollback are missing when the program leaves it. The cursor saved
    /// by `DECSC`, modes saved by `XTSAVE` and `OSC 133` prompt marks are always missing. A
    /// soft-wrapped line that was partly erased since may not reflow after a replay.
    ///
    /// Reading the scrollback decompresses it, so call [`Self::compress_step`] again once idle.
    pub fn snapshot(&mut self) -> Result<Vec<u8>, Error> {
        let mut snapshot = self.format_screen()?;
        self.push_colours(&mut snapshot)?;
        self.push_title(&mut snapshot)?;
        self.push_cursor_shape(&mut snapshot)?;
        // Last, because the bytes fed next must carry on from it.
        self.push_unfinished_sequence(&mut snapshot)?;
        Ok(snapshot)
    }

    /// Compresses part of the scrollback, in well under a millisecond, and returns whether there is
    /// more to compress.
    ///
    /// The emulator has no clock, so its owner calls this once the program has been quiet for a
    /// while, until it returns `false`, and then again after the next output or snapshot has been
    /// followed by a quiet spell. It never changes what a snapshot holds.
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
    fn format_screen(&mut self) -> Result<Vec<u8>, Error> {
        // The formatter restores modes before text, so some would change how the text replays.
        // With autowrap off, every soft-wrapped line would be cut at the right margin.
        let mut overrides = vec![(Mode::WRAPAROUND, true)];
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
                overridden.push((mode, !value));
            }
        }
        let formatted = self.format_rows_in_place();
        for &(mode, value) in &overridden {
            self.terminal.set_mode(mode, value)?;
        }
        let mut formatted = formatted?;
        if overridden.contains(&(Mode::WRAPAROUND, false)) {
            formatted.extend_from_slice(b"\x1b[?7l");
        }
        Ok(formatted)
    }

    /// Formats every row, with all the state around them.
    fn format_rows_in_place(&self) -> Result<Vec<u8>, Error> {
        let total = u32::try_from(self.terminal.total_rows()?).unwrap_or(u32::MAX);
        let mut start = 0;
        let mut before = Vec::new();
        for row in 0..total.saturating_sub(1) {
            if self.must_cut_after(row)? {
                before.extend_from_slice(&self.format(start..=row, Extras::NONE)?);
                before.extend_from_slice(b"\r\n");
                start = row + 1;
            }
        }
        let rest = start..=total.saturating_sub(1);

        // The formatter would write all 256 palette entries, not only those the program set.
        let extras = Extras::ALL.difference(Extras::PALETTE);
        let mut formatted = self.format(rest.clone(), extras)?;
        if !before.is_empty() {
            // `formatted` starts with the modes and tab stops, and the text follows them.
            let text = self.format(rest.clone(), Extras::NONE)?.len();
            let state_and_text = self.format(rest, Extras::MODES | Extras::TABSTOPS)?.len();
            let state = state_and_text - text;
            formatted.splice(state..state, before);
        }
        Ok(formatted)
    }

    /// Whether the line that continues from `row` onto the next one has to be cut there, because
    /// printing it wouldn't give both rows the same cells again. Then it no longer reflows.
    ///
    /// Programs that redraw part of a wrapped line leave such rows behind.
    fn must_cut_after(&self, row: u32) -> Result<bool, Error> {
        let terminal = &self.terminal;
        let cell = |x, y| terminal.grid_ref(Point::Screen(Coordinate { x, y }));
        let next_first = cell(0, row + 1)?;
        let wrapped = cell(0, row)?.row()?.is_wrapped()?;
        if !wrapped && !next_first.row()?.is_wrap_continuation()? {
            return Ok(false);
        }
        // Only text that runs up to the right margin and on past it wraps. A wide character that
        // doesn't fit in the last column leaves a spacer there.
        let last_column = terminal.cols()? - 1;
        let next = next_first.cell()?;
        let mut last = cell(last_column, row)?.cell()?;
        let mut wraps = wrapped && next.has_text()?;
        if last_column > 0 && last.wide()? == CellWide::SpacerHead {
            last = cell(last_column - 1, row)?.cell()?;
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
                let cell = cell(x, row + 1)?.cell()?;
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

    fn format(&self, rows: RangeInclusive<u32>, extras: Extras) -> Result<Vec<u8>, Error> {
        let terminal = &self.terminal;
        let start = terminal.grid_ref(Point::Screen(Coordinate {
            x: 0,
            y: *rows.start(),
        }))?;
        let last_column = terminal.cols()? - 1;
        let mut end = terminal.grid_ref(Point::Screen(Coordinate {
            x: last_column,
            y: *rows.end(),
        }))?;
        if last_column > 0 && end.cell()?.wide()? == CellWide::SpacerHead {
            // Ending there would include the wide character that wrapped onto the next row.
            end = terminal.grid_ref(Point::Screen(Coordinate {
                x: last_column - 1,
                y: *rows.end(),
            }))?;
        }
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

    fn push_cursor_shape(&self, snapshot: &mut Vec<u8>) -> Result<(), Error> {
        let mut render = RenderState::new()?;
        let blinking = match render.update(&self.terminal)?.cursor_visual_style()? {
            CursorStyle::Underline => 3,
            CursorStyle::Bar => 5,
            // A block is what every emulator starts with.
            _ => return Ok(()),
        };
        // The same sequence sets blinking, so it has to repeat what the formatter restored.
        let steady = u8::from(!self.terminal.mode(Mode::CURSOR_BLINKING)?);
        push(snapshot, format_args!("\x1b[{} q", blinking + steady));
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
