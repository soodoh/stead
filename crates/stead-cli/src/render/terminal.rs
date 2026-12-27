//! The Terminal View: a [`Mirror`] of a Terminal, and the widget that draws it.
//!
//! The outer terminal's theme colours a Terminal: the 16 ANSI colours reach it as indexes, and the
//! default colours as its own.
//!
//! What ratatui has no word for (the styles and colour of an underline, an overline, a hyperlink)
//! is written as escape sequences around the text of the cell that has it. Each cell carries all of
//! its own, since ratatui only redraws the ones that change.

use std::borrow::Cow;
use std::cell::{Ref, RefCell};
use std::num::NonZeroU16;

use ratatui::buffer::{Buffer, Cell, CellDiffOption, CellWidth as _};
use ratatui::crossterm::cursor::SetCursorStyle;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier};
use ratatui::widgets::Widget;
use stead_protocol::terminal::TerminalSize;
use stead_vt::{
    CellWidth, ClipboardTarget, Colour, Cursor, CursorShape, Emulator, Error, Event, Line, Modes,
    Underline,
};

use super::hyperlink;
use crate::copy_mode::{self, LineSource, Position as LinePosition, Start, Wrap};

/// What a program wrote to the clipboard.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClipboardWrite {
    /// Which clipboard.
    pub target: ClipboardTarget,
    /// The text, which need not be UTF-8. Empty to clear the clipboard.
    pub text: Vec<u8>,
}

/// What some output did besides changing the screen.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Fed {
    /// What it wrote to the clipboard, in order.
    pub copies: Vec<ClipboardWrite>,
    /// How many times it rang the bell.
    pub bells: usize,
}

/// A client's copy of a Terminal, which its snapshot and then its live output are fed to.
///
/// It has the Terminal's size, which isn't always the Pane's, and up to 10,000 lines of scrollback.
/// It never answers the program's queries: the Terminal's holder does.
#[derive(Debug)]
pub struct Mirror {
    size: TerminalSize,
    /// Read from the emulator only when it is drawn.
    screen: RefCell<Screen>,
}

/// The emulator, and its screen as it was last read.
#[derive(Debug)]
struct Screen {
    emulator: Emulator,
    /// Every row, as ratatui draws it.
    rows: Vec<Vec<Cell>>,
    cursor: Cursor,
}

impl Mirror {
    /// A mirror of a Terminal of `size`, from its snapshot.
    pub fn new(size: TerminalSize, snapshot: &[u8]) -> Result<Self, Error> {
        let mut emulator = Emulator::new(size.columns.get(), size.rows.get())?;
        emulator.set_query_replies(false);
        emulator.feed(snapshot);
        // The title and the directory, which the Terminal's index record has too.
        emulator.take_events();
        Ok(Self {
            size,
            screen: RefCell::new(Screen {
                emulator,
                rows: Vec::new(),
                cursor: Cursor::default(),
            }),
        })
    }

    /// The Terminal's size.
    pub fn size(&self) -> TerminalSize {
        self.size
    }

    /// Takes live output, and returns what it did besides changing the screen.
    pub fn feed(&mut self, output: &[u8]) -> Fed {
        let emulator = &mut self.screen.get_mut().emulator;
        emulator.feed(output);
        let mut fed = Fed::default();
        for event in emulator.take_events() {
            match event {
                Event::ClipboardWrite { target, text } => {
                    fed.copies.push(ClipboardWrite { target, text });
                }
                Event::Bell => fed.bells += 1,
                // The Terminal's index record has them.
                Event::Title(_) | Event::WorkingDirectory(_) => {}
            }
        }
        fed
    }

    /// Scrolls what it shows back into the scrollback by a negative number of lines, or on towards
    /// the program's screen. Scrolled back, it stays on the same lines as output arrives.
    pub(crate) fn scroll(&mut self, lines: isize) -> Result<(), Error> {
        self.screen.get_mut().emulator.scroll(lines)
    }

    /// How many lines back from the program's screen what it shows is.
    pub(crate) fn scrolled(&self) -> u32 {
        // It fails only for lack of memory, and then there's nothing to scroll back from.
        self.screen.borrow().emulator.scrolled().unwrap_or(0)
    }

    /// The modes that the program has set.
    pub(crate) fn modes(&self) -> Result<Modes, Error> {
        self.screen.borrow().emulator.modes()
    }

    /// The emulator, to encode input for the program's modes with.
    pub(crate) fn emulator(&mut self) -> &mut Emulator {
        &mut self.screen.get_mut().emulator
    }

    /// The first of its rows that shows in a View of this height.
    pub(crate) fn first_row(&self, height: u16) -> u16 {
        self.screen().first_row(height)
    }

    /// All of its lines as they are now, for copy mode to start on in a View of this height, with
    /// the program's cursor. Where the View is scrolled back past that, the cursor is on the last
    /// line that shows.
    pub fn lines(&self, height: u16) -> Result<(TerminalLines, Start), Error> {
        self.lines_around(height, u32::MAX)
    }

    /// The same with only the lines that show and up to `margin` before and after them, which take
    /// less time than a long scrollback.
    pub(crate) fn lines_around(
        &self,
        height: u16,
        margin: u32,
    ) -> Result<(TerminalLines, Start), Error> {
        let scrolled = self.scrolled();
        let screen = self.screen();
        let emulator = &screen.emulator;
        let scrollback = emulator.scrollback_len()?;
        let total = emulator.line_count()?;
        // The line at the top of the View.
        let shown = scrollback.saturating_sub(scrolled) + u32::from(screen.first_row(height));
        let from = shown.saturating_sub(margin);
        let to = shown.saturating_add(height.into()).saturating_add(margin);
        let mut lines = Vec::new();
        for index in from..to.min(total) {
            lines.extend(emulator.line(index)?.map(|line| copy_line(&line)));
        }
        let top = (shown - from) as usize;
        let at = |row: u16| (scrollback - from) as usize + usize::from(row);
        let mut cursor = LinePosition {
            line: at(screen.cursor.row),
            column: screen.cursor.column.into(),
        };
        let bottom = top + usize::from(height.max(1)) - 1;
        if scrolled > 0 && cursor.line > bottom {
            cursor = LinePosition {
                line: bottom,
                column: 0,
            };
        }
        // The rest of the screen, which the program hasn't got to.
        let is_empty = |line: &copy_mode::Line| line.cells.is_empty() && line.mark.is_none();
        while lines.len() > cursor.line + 1 && lines.last().is_some_and(is_empty) {
            lines.pop();
        }
        Ok((TerminalLines(lines), Start { top, cursor }))
    }

    /// All of its lines as plain text, the soft-wrapped ones joined, without the blank ones at the
    /// end.
    pub(crate) fn text(&self) -> Result<String, Error> {
        let screen = self.screen.borrow();
        let last = screen.emulator.line_count()?.saturating_sub(1);
        let end = stead_vt::Position {
            line: last,
            column: u16::MAX,
        };
        screen.emulator.text(stead_vt::Position::default()..=end)
    }

    /// The screen as it is now.
    fn screen(&self) -> Ref<'_, Screen> {
        self.screen.borrow_mut().read();
        self.screen.borrow()
    }
}

impl Screen {
    /// Catches up with the emulator. Only the rows that changed are made anew.
    fn read(&mut self) {
        // It fails only for lack of memory. Then the screen stays as it was.
        let Ok(screen) = self.emulator.read_screen() else {
            return;
        };
        self.rows.resize_with(screen.rows.len(), Vec::new);
        for &row in &screen.changed {
            let row = usize::from(row);
            self.rows[row] = cells(&screen.rows[row]);
        }
        self.cursor = screen.cursor;
    }

    /// The first row that shows in an area of this height: the top one, unless the cursor would be
    /// below the area.
    fn first_row(&self, height: u16) -> u16 {
        self.cursor.row.saturating_sub(height.saturating_sub(1))
    }
}

/// The scrollback and the screen of a Terminal as they were at one moment, for copy mode.
#[derive(Debug)]
pub struct TerminalLines(Vec<copy_mode::Line>);

impl LineSource for TerminalLines {
    fn line_count(&self) -> usize {
        self.0.len()
    }

    fn line(&self, index: usize) -> Cow<'_, copy_mode::Line> {
        Cow::Borrowed(&self.0[index])
    }
}

/// `line` for copy mode.
fn copy_line(line: &Line) -> copy_mode::Line {
    let cells = line.cells.iter().map(|it| {
        let text = match it.width {
            CellWidth::Narrow | CellWidth::Wide => text(it),
            CellWidth::SpacerTail | CellWidth::SpacerHead => "",
        };
        copy_mode::Cell::saying(cell(it), text)
    });
    let cells: Vec<_> = cells.collect();
    let shown = if line.wrapped {
        // The blanks at its end are between two words.
        copy_mode::Line {
            cells,
            ..copy_mode::Line::default()
        }
    } else {
        copy_mode::Line::new(cells)
    };
    copy_mode::Line {
        wraps: line.wrapped.then_some(Wrap::Direct),
        mark: line.mark,
        ..shown
    }
}

/// Draws a [`Mirror`]. Where the Terminal is larger than the area, its right side is cut off, and
/// as many rows as it takes to keep the cursor's in the area. Around a smaller one it is blank.
#[derive(Clone, Copy, Debug)]
pub struct TerminalView<'a> {
    mirror: &'a Mirror,
}

impl<'a> TerminalView<'a> {
    /// The View of `mirror`.
    pub fn new(mirror: &'a Mirror) -> Self {
        Self { mirror }
    }

    /// Where the cursor is when this is drawn in `area`, and its shape, unless the program hides
    /// it or it is on a part that is cut off.
    pub fn cursor(self, area: Rect) -> Option<(Position, SetCursorStyle)> {
        let screen = self.mirror.screen();
        let cursor = screen.cursor;
        // Scrolled back, the program's screen is further down.
        let row = u16::try_from(self.mirror.scrolled())
            .ok()
            .and_then(|scrolled| cursor.row.checked_add(scrolled))?;
        let row = row.checked_sub(screen.first_row(area.height))?;
        let is_there = cursor.visible && cursor.column < area.width && row < area.height;
        let style = match (cursor.shape, cursor.blinking) {
            (CursorShape::Block, true) => SetCursorStyle::BlinkingBlock,
            (CursorShape::Block, false) => SetCursorStyle::SteadyBlock,
            (CursorShape::Underline, true) => SetCursorStyle::BlinkingUnderScore,
            (CursorShape::Underline, false) => SetCursorStyle::SteadyUnderScore,
            (CursorShape::Bar, true) => SetCursorStyle::BlinkingBar,
            (CursorShape::Bar, false) => SetCursorStyle::SteadyBar,
        };
        is_there.then(|| {
            let at = Position::new(area.x + cursor.column, area.y + row);
            (at, style)
        })
    }
}

impl Widget for TerminalView<'_> {
    fn render(self, area: Rect, buffer: &mut Buffer) {
        let screen = self.mirror.screen();
        let first = screen.first_row(area.height);
        let mut rows = screen.rows.iter().skip(first.into());
        for line in area.intersection(buffer.area).rows() {
            let row = rows.next().map_or(&[][..], Vec::as_slice);
            for (at, x) in (line.x..line.right()).enumerate() {
                let cell = &mut buffer[(x, line.y)];
                match row.get(at) {
                    Some(shown) => cell.clone_from(shown),
                    None => cell.reset(),
                }
                if cell.cell_width() > line.right() - x {
                    // Half a character would show over what is beside the area.
                    cell.set_symbol(" ").set_diff_option(CellDiffOption::None);
                }
            }
        }
    }
}

/// The cells of `line`, as ratatui draws them.
fn cells(line: &Line) -> Vec<Cell> {
    line.cells.iter().map(cell).collect()
}

/// The character that shows in `cell`.
fn text(cell: &stead_vt::Cell) -> &str {
    // A control character would act on the outer terminal.
    let is_blank = cell.grapheme.is_empty() || cell.grapheme.contains(char::is_control);
    if is_blank { " " } else { &cell.grapheme }
}

fn cell(cell: &stead_vt::Cell) -> Cell {
    let attributes = &cell.attributes;
    let mut drawn = Cell::default();
    drawn.fg = colour(cell.foreground);
    drawn.bg = colour(cell.background);
    let modifiers = [
        (attributes.bold, Modifier::BOLD),
        (attributes.faint, Modifier::DIM),
        (attributes.italic, Modifier::ITALIC),
        (attributes.blink, Modifier::SLOW_BLINK),
        (attributes.inverse, Modifier::REVERSED),
        (attributes.invisible, Modifier::HIDDEN),
        (attributes.strikethrough, Modifier::CROSSED_OUT),
        (
            attributes.underline != Underline::None,
            Modifier::UNDERLINED,
        ),
    ];
    let modifiers = modifiers.into_iter().filter(|(is_on, _)| *is_on);
    drawn.modifier = modifiers.map(|(_, modifier)| modifier).collect();

    let text = text(cell);
    let mut shown = text.to_owned();
    for (on, off) in unnamed_attributes(cell) {
        shown = format!("{on}{shown}{off}");
    }
    if let Some(address) = &cell.hyperlink {
        shown = hyperlink::linked(&shown, address);
    }
    let width = if cell.width == CellWidth::Wide {
        const { NonZeroU16::new(2).unwrap() }
    } else {
        NonZeroU16::MIN
    };
    // The emulator says how wide it is, also where ratatui would say something else.
    if shown.len() != text.len() || text.cell_width() != width.get() {
        drawn.set_diff_option(CellDiffOption::ForcedWidth(width));
    }
    drawn.set_symbol(&shown);
    drawn
}

/// The sequences that turn on what ratatui has no word for, each with the one that ends it.
fn unnamed_attributes(cell: &stead_vt::Cell) -> Vec<(String, &'static str)> {
    let attributes = &cell.attributes;
    let mut sequences = Vec::new();
    let style = match attributes.underline {
        Underline::Double => Some(2),
        Underline::Curly => Some(3),
        Underline::Dotted => Some(4),
        Underline::Dashed => Some(5),
        _ => None,
    };
    if let Some(style) = style {
        // ratatui takes the next cell for underlined already, so it goes back to a plain one.
        sequences.push((format!("\x1b[4:{style}m"), "\x1b[4m"));
    }
    let colour = match attributes.underline_colour {
        Colour::Default => None,
        Colour::Palette(index) => Some(format!("\x1b[58:5:{index}m")),
        Colour::Rgb(rgb) => Some(format!("\x1b[58:2::{}:{}:{}m", rgb.r, rgb.g, rgb.b)),
    };
    sequences.extend(colour.map(|colour| (colour, "\x1b[59m")));
    if attributes.overline {
        sequences.push(("\x1b[53m".to_owned(), "\x1b[55m"));
    }
    sequences
}

fn colour(colour: Colour) -> Color {
    match colour {
        Colour::Default => Color::Reset,
        Colour::Palette(index) => Color::Indexed(index),
        Colour::Rgb(rgb) => Color::Rgb(rgb.r, rgb.g, rgb.b),
    }
}
