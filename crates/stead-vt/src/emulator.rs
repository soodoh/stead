use std::fmt;
use std::io::Write;
use std::ops::RangeInclusive;

use libghostty_vt::color::Rgb;
use libghostty_vt::fmt::{Extras, Format, Formatter};
use libghostty_vt::grid_ref::GridRef;
use libghostty_vt::mode::Mode;
use libghostty_vt::mouse::{
    self, Action, Button, Encoder, EncoderSize, Event, Position, TrackingMode,
};
use libghostty_vt::point::{Coordinate, Point};
use libghostty_vt::screen::{CellContentTag, CellWide, Screen};
use libghostty_vt::style::StyleColor;
use libghostty_vt::terminal::{CompressionMode, CompressionResult, CursorStyle};
use libghostty_vt::unicode::codepoint_width;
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
/// Below 5 columns it can also hold more, because a block then has more lines than that.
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
        // Ignores kitty graphics, whose images a snapshot couldn't carry. The alternate screen
        // takes the limit over from the primary one.
        terminal.set_kitty_image_storage_limit(Some(0))?;
        Ok(Self { terminal })
    }

    /// Feeds the program's output to the emulator. A chunk can end anywhere, even inside an escape
    /// sequence or a character.
    ///
    /// A program can change the width itself, with `DECCOLM` once it has set mode 40. The emulator
    /// is then no longer the size its owner last gave it.
    pub fn feed(&mut self, bytes: &[u8]) {
        self.terminal.vt_write(bytes);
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
        // Stead has no use for the size of a cell in pixels.
        let resized = self.terminal.resize(cols, rows, 0, 0);
        if !autowrap {
            self.terminal.set_mode(Mode::WRAPAROUND, false)?;
        }
        Ok(resized?)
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
    /// - `OSC 133` prompt marks;
    /// - which characters `DECSCA` protects from erasing;
    /// - that the program sent its output to the status line (`DECSASD`), which hides it.
    ///
    /// A soft-wrapped line that was partly erased since may not reflow after a replay, and joined
    /// emoji may change width in a row where the program turned grapheme clustering on or off
    /// midway.
    ///
    /// Reading the scrollback decompresses it, so call [`Self::compress_step`] again once idle.
    pub fn snapshot(&mut self) -> Result<Vec<u8>, Error> {
        let mut snapshot = self.format_screen()?;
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
        let mut overrides = vec![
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
        let formatted = self.format_rows();
        for &mode in &overridden {
            let value = self.terminal.mode(mode)?;
            self.terminal.set_mode(mode, !value)?;
        }
        let mut formatted = formatted?;
        if overridden.contains(&Mode::WRAPAROUND) {
            formatted.extend_from_slice(b"\x1b[?7l");
        }
        if overridden.contains(&Mode::GRAPHEME_CLUSTER) {
            formatted.extend_from_slice(clustering_sequence(true));
        }
        Ok(formatted)
    }

    /// Formats every row, with all the state around them. Grapheme clustering is off afterwards.
    fn format_rows(&self) -> Result<Vec<u8>, Error> {
        let total = u32::try_from(self.terminal.total_rows()?).unwrap_or(u32::MAX);
        let mut start = 0;
        let mut before = Vec::new();
        let mut clustering = false;
        for row in 0..total {
            let clustered = self.is_clustered(row)?;
            if clustered != clustering {
                if start < row {
                    before.extend_from_slice(&self.format(start..=row - 1, Extras::NONE)?);
                    if !self.cell(0, row - 1)?.row()?.is_wrapped()? {
                        before.extend_from_slice(b"\r\n");
                    }
                    start = row;
                }
                before.extend_from_slice(clustering_sequence(clustered));
                clustering = clustered;
            }
            if row + 1 < total && self.must_cut_after(row)? {
                before.extend_from_slice(&self.format(start..=row, Extras::NONE)?);
                before.extend_from_slice(b"\r\n");
                start = row + 1;
            }
        }
        let rest = start..=total.saturating_sub(1);

        // The formatter would write all 256 palette entries, not only those the program set.
        let extras = Extras::ALL.difference(Extras::PALETTE);
        let mut formatted = self.format(rest.clone(), extras)?;
        if before.is_empty() {
            return Ok(formatted);
        }
        // `formatted` is the modes and tab stops, then the text of `rest`, then all other state.
        let text = self.format(rest.clone(), Extras::NONE)?.len();
        let text_end = self.format(rest, Extras::MODES | Extras::TABSTOPS)?.len();
        // Restoring a cursor that is about to wrap prints the character under it again.
        let screen_top = total - u32::from(self.terminal.rows()?);
        let cursor_row = screen_top + u32::from(self.terminal.cursor_y()?);
        let clustered = self.is_clustered(cursor_row)?;
        if clustered != clustering {
            let mode = clustering_sequence(clustered);
            formatted.splice(text_end..text_end, mode.iter().copied());
        }
        if clustered {
            formatted.extend_from_slice(clustering_sequence(false));
        }
        let text_start = text_end - text;
        formatted.splice(text_start..text_start, before);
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
            let length = match cell.graphemes(&mut characters) {
                Err(libghostty_vt::Error::OutOfSpace { required }) => {
                    characters.resize(required, '\0');
                    cell.graphemes(&mut characters)?
                }
                length => length?,
            };
            // Without clustering, a cell holds one character, as wide as it is on its own, and any
            // that take up no space.
            if let [first, joined @ ..] = &characters[..length]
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

    fn format(&self, rows: RangeInclusive<u32>, extras: Extras) -> Result<Vec<u8>, Error> {
        let terminal = &self.terminal;
        let start = self.cell(0, *rows.start())?;
        let last_column = terminal.cols()? - 1;
        let mut end = self.cell(last_column, *rows.end())?;
        if last_column > 0 && end.cell()?.wide()? == CellWide::SpacerHead {
            // Ending there would include the wide character that wrapped onto the next row.
            end = self.cell(last_column - 1, *rows.end())?;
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

    /// The cell at `x` in the row `y`, counted from the oldest row of the scrollback.
    fn cell(&self, x: u16, y: u32) -> Result<GridRef<'_>, Error> {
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

    fn push_cursor_shape(&self, snapshot: &mut Vec<u8>) -> Result<(), Error> {
        let mut render = RenderState::new()?;
        let blinking_shape = match render.update(&self.terminal)?.cursor_visual_style()? {
            CursorStyle::Underline => 3,
            CursorStyle::Bar => 5,
            // A block is what every emulator starts with.
            _ => return Ok(()),
        };
        // The same sequence sets blinking, so it has to repeat what the formatter restored.
        let steady = u8::from(!self.terminal.mode(Mode::CURSOR_BLINKING)?);
        push(snapshot, format_args!("\x1b[{} q", blinking_shape + steady));
        Ok(())
    }

    /// Sets the mouse tracking mode and format that are in effect again. The one a program set last
    /// wins, while the formatter restores all that are set in the order of their numbers.
    fn push_mouse_modes(&self, snapshot: &mut Vec<u8>) -> Result<(), Error> {
        self.push_mouse_mode_in_effect(
            snapshot,
            [
                (Mode::X10_MOUSE, TrackingMode::X10),
                (Mode::NORMAL_MOUSE, TrackingMode::Normal),
                (Mode::BUTTON_MOUSE, TrackingMode::Button),
                (Mode::ANY_MOUSE, TrackingMode::Any),
            ],
            |encoder, tracking| {
                encoder.set_tracking_mode(tracking);
            },
            |encoder| {
                encoder.set_format(mouse::Format::Sgr);
            },
        )?;
        self.push_mouse_mode_in_effect(
            snapshot,
            [
                (Mode::UTF8_MOUSE, mouse::Format::Utf8),
                (Mode::SGR_MOUSE, mouse::Format::Sgr),
                (Mode::URXVT_MOUSE, mouse::Format::Urxvt),
                (Mode::SGR_PIXELS_MOUSE, mouse::Format::SgrPixels),
            ],
            |encoder, format| {
                encoder.set_format(format);
            },
            |encoder| {
                encoder.set_tracking_mode(TrackingMode::Any);
            },
        )
    }

    /// Sets the one of `modes` that is in effect again, or none of them when none is.
    ///
    /// The terminal doesn't tell which one is, but a mouse encoder can copy it. `set` gives an
    /// encoder one of them to compare with, and `fix_rest` makes the encoders alike otherwise.
    fn push_mouse_mode_in_effect<T: Copy>(
        &self,
        snapshot: &mut Vec<u8>,
        modes: [(Mode, T); 4],
        set: impl Fn(&mut Encoder<'_>, T),
        fix_rest: impl Fn(&mut Encoder<'_>),
    ) -> Result<(), Error> {
        let mut any_on = false;
        let mut off = None;
        for (mode, _) in modes {
            if self.terminal.mode(mode)? {
                any_on = true;
            } else {
                off = Some(mode);
            }
        }
        if !any_on {
            return Ok(());
        }
        let in_effect = mouse_reports(|encoder| {
            encoder.set_options_from_terminal(&self.terminal);
            fix_rest(encoder);
        })?;
        for (mode, value) in modes {
            let reports = mouse_reports(|encoder| {
                set(encoder, value);
                fix_rest(encoder);
            })?;
            if reports == in_effect {
                push(snapshot, format_args!("\x1b[?{}h", mode.value()));
                return Ok(());
            }
        }
        if let Some(mode) = off {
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

/// What a mouse encoder set up by `configure` writes for events that tell every tracking mode apart,
/// at a position that tells every format apart.
fn mouse_reports(configure: impl FnOnce(&mut Encoder<'_>)) -> Result<Vec<u8>, Error> {
    let mut encoder = Encoder::new()?;
    configure(&mut encoder);
    // Columns past 95 differ between X10 and UTF-8, and cells of two pixels between SGR's formats.
    encoder.set_size(EncoderSize {
        screen_width: 400,
        screen_height: 400,
        cell_width: 2,
        cell_height: 2,
        ..EncoderSize::default()
    })?;
    let mut event = Event::new()?;
    event.set_position(Position { x: 300.0, y: 300.0 });
    let mut reports = Vec::new();
    for (action, button) in [
        (Action::Press, Some(Button::Left)),
        (Action::Release, Some(Button::Left)),
        (Action::Motion, Some(Button::Left)),
        (Action::Motion, None),
    ] {
        event.set_action(action).set_button(button);
        encoder.encode_to_vec(&event, &mut reports)?;
    }
    Ok(reports)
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
