//! Reading the screen: its cells, its cursor, and which rows changed.

use std::sync::Arc;

use libghostty_vt::Terminal;
use libghostty_vt::grid_ref::GridRef;
use libghostty_vt::mode::Mode;
use libghostty_vt::point::{Coordinate, Point};
use libghostty_vt::screen::{CellContentTag, CellSemanticContent, CellWide, RowSemanticPrompt};
use libghostty_vt::style::{StyleColor, Underline};
use libghostty_vt::terminal::{CursorStyle, ScrollViewport};

use crate::{Emulator, Error, Rgb};

/// The screen as of the last [`Emulator::read_screen`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Screen {
    /// Every row, from the top.
    pub rows: Vec<Line>,
    /// The indexes in `rows` of those that differ from the read before, in ascending order. At the
    /// first read that is all of them.
    pub changed: Vec<u16>,
    /// The cursor.
    pub cursor: Cursor,
}

/// One row of cells, on the screen or in the scrollback.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Line {
    /// One cell per column.
    pub cells: Vec<Cell>,
    /// Whether the text goes on in the next line because it didn't fit (a soft wrap).
    pub wrapped: bool,
    /// What a shell with `OSC 133` marks said about the line.
    ///
    /// The output of a command is the unmarked lines between its prompt's lines and the next
    /// [`LineMark::Prompt`].
    pub mark: Option<LineMark>,
}

/// The part a line plays in a shell prompt (`OSC 133`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineMark {
    /// A prompt starts here. The command typed at it is in the cells with [`CellContent::Input`],
    /// on this line or on those with [`Self::PromptContinuation`] after it.
    Prompt,
    /// The prompt or the command typed at it goes on here.
    PromptContinuation,
}

impl LineMark {
    /// The mark that libghostty-vt keeps on a row.
    pub(crate) fn of(prompt: RowSemanticPrompt) -> Option<Self> {
        match prompt {
            RowSemanticPrompt::None => None,
            RowSemanticPrompt::Prompt => Some(Self::Prompt),
            RowSemanticPrompt::Continuation => Some(Self::PromptContinuation),
        }
    }
}

/// One cell of a [`Line`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Cell {
    /// The character, with any that combine with it. Empty when the cell is blank.
    pub grapheme: String,
    /// How many columns the character takes up.
    pub width: CellWidth,
    /// The colour of the text.
    pub foreground: Colour,
    /// The colour behind the text.
    pub background: Colour,
    /// How the text is drawn.
    pub attributes: Attributes,
    /// The address the cell links to (`OSC 8`).
    pub hyperlink: Option<Arc<str>>,
    /// What a shell with `OSC 133` marks said the text is.
    pub content: CellContent,
}

/// The columns a [`Cell`] takes up.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CellWidth {
    /// One column.
    #[default]
    Narrow,
    /// Two columns: this one and the [`Self::SpacerTail`] after it.
    Wide,
    /// The second column of the wide character before it.
    SpacerTail,
    /// A blank last column, because the wide character that wrapped onto the next line didn't fit.
    SpacerHead,
}

/// What the text in a [`Cell`] is, as far as the shell said with `OSC 133` marks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CellContent {
    /// The output of a program, or text that nothing was said about.
    #[default]
    Output,
    /// A shell prompt.
    Prompt,
    /// A command that was typed at a prompt.
    Input,
}

/// A colour as the program asked for it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Colour {
    /// The terminal's default foreground or background.
    #[default]
    Default,
    /// An entry of the 256-colour table. The first 16 are the ANSI colours.
    Palette(u8),
    /// An exact colour.
    Rgb(Rgb),
}

/// How the text in a [`Cell`] is drawn, besides its colours.
#[expect(missing_docs, reason = "the names say it all")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Attributes {
    pub bold: bool,
    pub faint: bool,
    pub italic: bool,
    pub blink: bool,
    pub inverse: bool,
    pub invisible: bool,
    pub strikethrough: bool,
    pub overline: bool,
    pub underline: Underline,
    /// [`Colour::Default`] is the colour of the text.
    pub underline_colour: Colour,
}

impl Default for Attributes {
    fn default() -> Self {
        Self {
            bold: false,
            faint: false,
            italic: false,
            blink: false,
            inverse: false,
            invisible: false,
            strikethrough: false,
            overline: false,
            underline: Underline::None,
            underline_colour: Colour::Default,
        }
    }
}

/// Where the cursor is and how it looks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cursor {
    /// Counted from 0 at the left.
    pub column: u16,
    /// Counted from 0 at the top of the screen.
    pub row: u16,
    /// Its shape.
    pub shape: CursorShape,
    /// Whether it blinks.
    pub blinking: bool,
    /// Whether the program shows it.
    pub visible: bool,
}

/// The shape of the [`Cursor`].
#[expect(missing_docs, reason = "the names say it all")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CursorShape {
    #[default]
    Block,
    Underline,
    Bar,
}

impl Emulator {
    /// Scrolls what [`Self::read_screen`] reads up into the scrollback by a negative number of
    /// lines, or back down. It stops at either end. While it is scrolled up, it stays on the same
    /// lines as output arrives. The cursor's place is still the one on the program's screen.
    pub fn scroll(&mut self, lines: isize) -> Result<(), Error> {
        self.screen_is_stale = true;
        self.terminal
            .scroll_viewport(ScrollViewport::Delta(lines))?;
        Ok(())
    }

    /// How many lines up from the program's screen [`Self::read_screen`] reads.
    pub fn scrolled(&self) -> Result<u32, Error> {
        let bar = self.terminal.scrollbar()?;
        let below = bar.total.saturating_sub(bar.offset.saturating_add(bar.len));
        Ok(u32::try_from(below).unwrap_or(u32::MAX))
    }

    /// Reads the screen, and which of its rows changed since the last read.
    ///
    /// Every row is read when there was output, a resize or a scroll since then, which takes about a
    /// millisecond for a screen of 200 by 60. Otherwise there is nothing to do. So call this once
    /// for each frame, not after each [`Self::feed`].
    pub fn read_screen(&mut self) -> Result<&Screen, Error> {
        if !self.screen_is_stale {
            self.screen.changed.clear();
            return Ok(&self.screen);
        }
        let rows = (0..self.terminal.rows()?)
            .map(|y| {
                read_line(&self.terminal, |x| {
                    Point::Viewport(Coordinate { x, y: y.into() })
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        // libghostty-vt marks changed rows itself, but not for a combining character that joins one
        // on the screen, nor for most `OSC 133` marks.
        let changed = (0..)
            .zip(&rows)
            .filter(|(y, row)| self.screen.rows.get(usize::from(*y)) != Some(row))
            .map(|(y, _)| y)
            .collect();
        let cursor = Cursor {
            column: self.terminal.cursor_x()?,
            row: self.terminal.cursor_y()?,
            shape: self.cursor_shape()?,
            blinking: self.terminal.mode(Mode::CURSOR_BLINKING)?,
            visible: self.terminal.is_cursor_visible()?,
        };
        self.screen = Screen {
            rows,
            changed,
            cursor,
        };
        self.screen_is_stale = false;
        Ok(&self.screen)
    }

    /// The shape of the cursor.
    pub(crate) fn cursor_shape(&mut self) -> Result<CursorShape, Error> {
        // The terminal doesn't tell it, but a render state copies it.
        let copy = self.render.update(&self.terminal)?;
        Ok(copy.cursor_visual_style()?.into())
    }
}

/// Reads the line whose cell in column `x` is at `point(x)`.
pub(crate) fn read_line(
    terminal: &Terminal<'_>,
    point: impl Fn(u16) -> Point,
) -> Result<Line, Error> {
    let columns = terminal.cols()?;
    let row = terminal.grid_ref(point(0))?.row()?;
    let mut line = Line {
        cells: Vec::with_capacity(columns.into()),
        wrapped: row.is_wrapped()?,
        mark: LineMark::of(row.semantic_prompt()?),
    };
    let mut characters = Vec::new();
    let mut address = Vec::new();
    // Neighbouring cells of one link share its address.
    let mut hyperlink: Option<Arc<str>> = None;
    for x in 0..columns {
        let grid_ref = terminal.grid_ref(point(x))?;
        let raw = grid_ref.cell()?;
        let mut cell = Cell {
            width: match raw.wide()? {
                CellWide::Narrow => CellWidth::Narrow,
                CellWide::Wide => CellWidth::Wide,
                CellWide::SpacerTail => CellWidth::SpacerTail,
                CellWide::SpacerHead => CellWidth::SpacerHead,
            },
            content: match raw.semantic_content()? {
                CellSemanticContent::Output => CellContent::Output,
                CellSemanticContent::Input => CellContent::Input,
                CellSemanticContent::Prompt => CellContent::Prompt,
            },
            ..Cell::default()
        };
        if raw.has_styling()? {
            let style = grid_ref.style()?;
            cell.foreground = style.fg_color.into();
            cell.background = style.bg_color.into();
            cell.attributes = Attributes {
                bold: style.bold,
                faint: style.faint,
                italic: style.italic,
                blink: style.blink,
                inverse: style.inverse,
                invisible: style.invisible,
                strikethrough: style.strikethrough,
                overline: style.overline,
                underline: style.underline,
                underline_colour: style.underline_color.into(),
            };
        }
        match raw.content_tag()? {
            CellContentTag::Codepoint => {
                if raw.has_text()? {
                    cell.grapheme.push(raw.codepoint()?);
                }
            }
            CellContentTag::CodepointGrapheme => {
                cell.grapheme = grapheme(&grid_ref, &mut characters)?.iter().collect();
            }
            // An erased cell without text keeps its background here instead of in a style.
            CellContentTag::BgColorPalette => {
                cell.background = Colour::Palette(raw.bg_color_palette()?.0);
            }
            CellContentTag::BgColorRgb => cell.background = Colour::Rgb(raw.bg_rgb_color()?),
        }
        if raw.has_hyperlink()? {
            let length = fill(&mut address, |buffer| grid_ref.hyperlink_uri(buffer))?;
            let address = String::from_utf8_lossy(&address[..length]);
            if hyperlink.as_deref() != Some(&*address) {
                hyperlink = Some(address.into());
            }
            cell.hyperlink.clone_from(&hyperlink);
        }
        line.cells.push(cell);
    }
    Ok(line)
}

/// All characters of the cell at `grid_ref`, read into `buffer`.
pub(crate) fn grapheme<'b>(
    grid_ref: &GridRef<'_>,
    buffer: &'b mut Vec<char>,
) -> Result<&'b [char], Error> {
    let length = fill(buffer, |buffer| grid_ref.graphemes(buffer))?;
    Ok(&buffer[..length])
}

/// Calls `read` with `buffer`, grown to the size it asks for, and returns the length it read.
fn fill<T: Copy + Default>(
    buffer: &mut Vec<T>,
    mut read: impl FnMut(&mut [T]) -> Result<usize, libghostty_vt::Error>,
) -> Result<usize, Error> {
    match read(buffer) {
        Err(libghostty_vt::Error::OutOfSpace { required }) => {
            buffer.resize(required, T::default());
            Ok(read(buffer)?)
        }
        length => Ok(length?),
    }
}

impl From<StyleColor> for Colour {
    fn from(colour: StyleColor) -> Self {
        match colour {
            StyleColor::None => Self::Default,
            StyleColor::Palette(index) => Self::Palette(index.0),
            StyleColor::Rgb(rgb) => Self::Rgb(rgb),
        }
    }
}

impl From<CursorStyle> for CursorShape {
    fn from(style: CursorStyle) -> Self {
        match style {
            CursorStyle::Underline => Self::Underline,
            CursorStyle::Bar => Self::Bar,
            // Programs can't ask for the hollow block.
            _ => Self::Block,
        }
    }
}
