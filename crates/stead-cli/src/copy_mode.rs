//! Copy mode as a state machine: keys and places the mouse is at go in; the cursor, what of the
//! lines is on the screen, the selection, the search and [`Outcome`]s come out.
//!
//! It works on any [`LineSource`], such as a Terminal's scrollback and screen or the rows of a
//! conversation. The lines must stay as they are while it is on. Nothing here touches a terminal
//! or the app.

use std::borrow::Cow;
use std::fmt;
use std::ops::{Range, RangeInclusive};

use ratatui::buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Size;
use stead_vt::LineMark;

use crate::keymap::{HelpEntry, canonical};
use crate::text::{matches_of, one_line};

/// What its keys do, for the help. They are vi's, and have no names in `config.toml`.
const KEYS: &[(&[&str], &str)] = &[
    (&["h", "j", "k", "l"], "Left, down, up, right"),
    (&["w", "b", "e"], "Next word, start or end of the word"),
    (&["W", "B", "E"], "The same, with words up to a blank"),
    (&["0", "^", "$"], "Start, text or end of the line"),
    (&["g g", "G"], "To the top, to the bottom"),
    (&["H", "M", "L"], "Top, middle or bottom of the screen"),
    (&["C-u", "C-d"], "Half a page up or down"),
    (&["C-b", "C-f"], "A page up or down"),
    (&["v", "V", "C-v"], "Select characters, lines or a block"),
    (&["o"], "To the other end of the selection"),
    (&["y", "Enter"], "Copy the selection and leave"),
    (&["/", "?"], "Search down or up"),
    (&["n", "N"], "Next match, previous match"),
    (&["[", "]"], "Previous prompt, next prompt"),
    (&["Y"], "Copy the last command's output and leave"),
    (&["q", "Esc"], "Leave"),
];

pub(crate) fn help() -> Vec<HelpEntry> {
    let entries = KEYS.iter().map(|(keys, description)| HelpEntry {
        keys: keys.iter().map(|key| (*key).to_owned()).collect(),
        description: (*description).to_owned(),
    });
    entries.collect()
}

/// Lines to move through, search and copy from, counted from 0 for the first one.
pub trait LineSource: fmt::Debug {
    /// How many lines there are.
    fn line_count(&self) -> usize;

    /// The line at `index`, which is less than [`line_count`](Self::line_count).
    fn line(&self, index: usize) -> Cow<'_, Line>;
}

/// One line as it shows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Line {
    /// One cell per column. The blank ones at the end may be missing, unless the line wraps.
    pub cells: Vec<Cell>,
    /// How its text goes on in the next line, if it does because it didn't fit (a soft wrap).
    pub wraps: Option<Wrap>,
    /// The columns inside the frame around it, such as a box or a gutter, if it has one. In a line
    /// that is all frame they are empty, and in a part of a wrapped line without text of its own.
    /// Characters and lines are copied without their frames, unless there is nothing else to them. A
    /// block is copied as it shows.
    pub inside: Option<Range<usize>>,
    /// What a shell with `OSC 133` marks said about it. A command's output is the lines without a
    /// mark that follow those of its prompt.
    pub mark: Option<LineMark>,
}

/// How the text of a line goes on in the next one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Wrap {
    /// Right after its last cell.
    Direct,
    /// After these blanks, which wrapping left out.
    AtBlanks(Box<str>),
}

/// One column of a [`Line`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Cell {
    drawn: buffer::Cell,
    /// Its text, where that isn't just the symbol it is drawn with.
    text: Option<Box<str>>,
}

impl Cell {
    /// A cell that says what it shows.
    pub fn new(drawn: buffer::Cell) -> Self {
        Self { drawn, text: None }
    }

    /// A cell that says `text`, such as one that is drawn with escape sequences. The second column
    /// of a wide character says nothing.
    pub fn saying(drawn: buffer::Cell, text: &str) -> Self {
        let text = (drawn.symbol() != text).then(|| text.into());
        Self { drawn, text }
    }

    /// The cell as ratatui draws it.
    pub fn drawn(&self) -> &buffer::Cell {
        &self.drawn
    }

    fn text(&self) -> &str {
        self.text.as_deref().unwrap_or(self.drawn.symbol())
    }

    /// Whether it belongs to the character before it.
    pub(crate) fn is_tail(&self) -> bool {
        self.text().is_empty()
    }

    fn is_blank(&self) -> bool {
        !self.is_tail() && self.text().trim().is_empty()
    }
}

impl Line {
    /// A line of `cells` without the blank ones at its end that show nothing.
    pub fn new(mut cells: Vec<Cell>) -> Self {
        let plain = buffer::Cell::default();
        let shows = |cell: &Cell| {
            let drawn = &cell.drawn;
            !cell.is_blank() || drawn.bg != plain.bg || drawn.modifier != plain.modifier
        };
        cells.truncate(cells.iter().rposition(shows).map_or(0, |at| at + 1));
        Self {
            cells,
            ..Self::default()
        }
    }

    /// How many columns it has up to its last character.
    pub fn width(&self) -> usize {
        let last = self.cells.iter().rposition(|cell| !cell.is_blank());
        last.map_or(0, |at| at + 1)
    }

    /// The column of its first character, which isn't that of a frame if it has more than that.
    pub fn first_character(&self) -> usize {
        let first = |columns: Range<usize>| {
            let mut columns = columns.start..columns.end.min(self.cells.len());
            columns.find(|at| !self.cells[*at].is_blank())
        };
        let inside = self.inside.clone().and_then(first);
        inside.or_else(|| first(0..usize::MAX)).unwrap_or(0)
    }

    /// The first column of the character at `column`, or of the last one. Where the line wraps, that
    /// can be a blank.
    fn snap(&self, column: usize) -> usize {
        let end = if self.wraps.is_some() {
            self.cells.len()
        } else {
            self.width()
        };
        let mut column = column.min(end.saturating_sub(1));
        while column > 0 && self.cells[column].is_tail() {
            column -= 1;
        }
        column
    }

    /// The column after the character at `column`.
    fn after(&self, column: usize) -> usize {
        let rest = self.cells.get(column + 1..).unwrap_or_default();
        column + 1 + rest.iter().take_while(|cell| cell.is_tail()).count()
    }

    /// What it says in `columns`.
    fn text_in(&self, columns: Range<usize>) -> String {
        let end = columns.end.min(self.cells.len());
        let cells = self.cells.get(columns.start..end).unwrap_or_default();
        cells.iter().map(Cell::text).collect()
    }

    /// The columns of the text that lines are joined by. `goes_on` says whether it goes on from the
    /// line before.
    fn flow(&self, goes_on: bool) -> Range<usize> {
        let inside = self.inside.clone().unwrap_or(0..self.cells.len());
        let start = if goes_on { inside.start } else { 0 };
        let end = if self.wraps.is_some() {
            inside.end.min(self.cells.len())
        } else {
            self.width()
        };
        start..end.max(start)
    }
}

/// The place of a character: the first of its columns, in a line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Position {
    /// The index of the line.
    pub line: usize,
    /// Counted from 0 at the left.
    pub column: usize,
}

/// What is on the screen when copy mode starts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Start {
    /// The line at the top.
    pub top: usize,
    /// Where the cursor goes.
    pub cursor: Position,
}

/// What a selection takes in between its two ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shape {
    /// Every character.
    Characters,
    /// Whole lines.
    Lines,
    /// The columns between them, of each line.
    Block,
}

/// What is selected, from where it began up to the cursor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Selection {
    anchor: Position,
    /// The column after the character there.
    anchor_end: usize,
    shape: Shape,
}

/// What a mouse press selects: the character there, the word it is in, or its line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unit {
    /// One character, from which a drag goes on.
    Character,
    /// The word, as `w` tells words apart.
    Word,
    /// The line, with all of what wraps onto other rows.
    Line,
}

/// What is searched for.
#[derive(Clone, Debug)]
pub struct Search {
    query: String,
    /// Whether it goes to later lines.
    forward: bool,
    typing: bool,
    /// Where each match starts.
    starts: Vec<Position>,
    /// The matches by line. One that goes on where a line wraps has several parts.
    parts: Vec<Part>,
}

#[derive(Clone, Debug)]
struct Part {
    /// Which of the matches it is of.
    nth: usize,
    line: usize,
    columns: Range<usize>,
}

impl Search {
    /// The query, after the key that began it.
    pub fn text(&self) -> String {
        let key = if self.forward { '/' } else { '?' };
        format!("{key}{}", self.query)
    }

    /// Whether the query is empty.
    pub fn is_empty(&self) -> bool {
        self.query.is_empty()
    }

    /// Whether the query is still being typed.
    pub fn is_typing(&self) -> bool {
        self.typing
    }

    /// How many matches there are.
    pub fn count(&self) -> usize {
        self.starts.len()
    }

    /// Finds the matches anew, once the query has changed.
    fn find(&mut self, source: &dyn LineSource) {
        self.starts.clear();
        self.parts.clear();
        if self.query.is_empty() {
            return;
        }
        let mut index = 0;
        while index < source.line_count() {
            let line = Unwrapped::new(source, index);
            for found in matches_of(&line.text, &self.query) {
                let nth = self.starts.len();
                let mut parts = line.parts(&found).peekable();
                let Some((first, columns)) = parts.peek() else {
                    continue;
                };
                self.starts.push(Position {
                    line: *first,
                    column: columns.start,
                });
                self.parts
                    .extend(parts.map(|(line, columns)| Part { nth, line, columns }));
            }
            index = line.next;
        }
    }

    /// The first match in this direction from `from`, around the ends.
    fn next(&self, from: Position, forward: bool) -> Option<Position> {
        let next = if forward {
            let after = self.starts.partition_point(|start| *start <= from);
            self.starts.get(after).or(self.starts.first())
        } else {
            let before = self.starts.partition_point(|start| *start < from);
            let before = before.checked_sub(1).map(|at| &self.starts[at]);
            before.or(self.starts.last())
        };
        next.copied()
    }
}

/// A line as it was before it wrapped.
#[derive(Debug)]
pub(crate) struct Unwrapped {
    pub(crate) text: String,
    characters: Vec<Placed>,
    /// The index of the line after it.
    pub(crate) next: usize,
}

/// A character of an [`Unwrapped`] line, as its bytes there and its columns in a line.
#[derive(Debug)]
struct Placed {
    bytes: Range<usize>,
    line: usize,
    columns: Range<usize>,
}

impl Unwrapped {
    /// The one that starts at `first`, which is less than the source's line count.
    pub(crate) fn new(source: &dyn LineSource, first: usize) -> Self {
        let mut text = String::new();
        let mut characters = Vec::new();
        let mut index = first;
        let mut goes_on = false;
        loop {
            let line = source.line(index);
            for column in line.flow(goes_on) {
                let cell = &line.cells[column];
                if cell.is_tail() {
                    continue;
                }
                let start = text.len();
                text.push_str(cell.text());
                characters.push(Placed {
                    bytes: start..text.len(),
                    line: index,
                    columns: column..line.after(column),
                });
            }
            index += 1;
            match line.wraps.as_ref().filter(|_| index < source.line_count()) {
                None => break,
                Some(Wrap::Direct) => {}
                Some(Wrap::AtBlanks(blanks)) => text.push_str(blanks),
            }
            goes_on = true;
        }
        Self {
            text,
            characters,
            next: index,
        }
    }

    /// Where these bytes of the text are: the columns they have in each line they are on.
    pub(crate) fn parts(
        &self,
        bytes: &Range<usize>,
    ) -> impl Iterator<Item = (usize, Range<usize>)> + '_ {
        let characters = &self.characters;
        let from = characters.partition_point(|it| it.bytes.end <= bytes.start);
        let to = characters.partition_point(|it| it.bytes.start < bytes.end);
        let characters = characters.get(from..to).unwrap_or_default();
        let on_lines = characters.chunk_by(|a, b| a.line == b.line);
        on_lines.map(|on_line| {
            let columns = on_line[0].columns.start..on_line[on_line.len() - 1].columns.end;
            (on_line[0].line, columns)
        })
    }
}

/// Something that copy mode or quick select wants done.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Put this on the user's clipboard.
    Copy(String),
    /// Paste this into the Terminal, or for a conversation into the composer. Only a capital label
    /// of quick select does.
    Paste(String),
    /// Leave copy mode or quick select.
    Leave,
    /// Tell the user why a key did nothing.
    Tell(&'static str),
}

/// Copy mode over a [`LineSource`], which every call has to be given again.
#[derive(Clone, Debug)]
pub struct CopyMode {
    size: Size,
    cursor: Position,
    /// The column after the character at the cursor.
    cursor_end: usize,
    /// The column that the cursor goes back to in lines that have it.
    goal: usize,
    /// The line at the top of the screen, and the column at its left.
    top: usize,
    left: usize,
    selection: Option<Selection>,
    search: Option<Search>,
    /// Whether `g` was pressed, which another one completes.
    after_g: bool,
}

/// The goal of a cursor that stays at the end of each line.
const LINE_END: usize = usize::MAX;

impl CopyMode {
    /// Copy mode on a screen of this size.
    pub fn new(source: &dyn LineSource, size: Size, start: Start) -> Self {
        let mut mode = Self {
            size,
            cursor: Position::default(),
            cursor_end: 1,
            goal: 0,
            top: start.top.min(last_line(source)),
            left: 0,
            selection: None,
            search: None,
            after_g: false,
        };
        mode.go_to(source, start.cursor);
        mode
    }

    /// Where the cursor is.
    pub fn cursor(&self) -> Position {
        self.cursor
    }

    /// The line at the top of the screen.
    pub fn top(&self) -> usize {
        self.top
    }

    /// The column at the left of the screen, which is only past the first one where the cursor
    /// would be off it.
    pub fn left(&self) -> usize {
        self.left
    }

    /// What is searched for, if something is.
    pub fn search(&self) -> Option<&Search> {
        self.search.as_ref()
    }

    /// Which of the matches the cursor is on, counted from 0.
    pub fn match_at_cursor(&self) -> Option<usize> {
        self.search
            .as_ref()?
            .starts
            .binary_search(&self.cursor)
            .ok()
    }

    /// The matches on the line at `index`: the columns of each, and whether the cursor is on it.
    pub fn matches_on(&self, index: usize) -> impl Iterator<Item = (Range<usize>, bool)> {
        let current = self.match_at_cursor();
        let parts = self.search.iter().flat_map(move |search| {
            let from = search.parts.partition_point(|part| part.line < index);
            let rest = search.parts[from..].iter();
            rest.take_while(move |part| part.line == index)
        });
        parts.map(move |part| (part.columns.clone(), Some(part.nth) == current))
    }

    /// The columns that are selected of `line`, which is the one at `index`. They may go on past
    /// its end.
    pub fn selected_on(&self, index: usize, line: &Line) -> Option<Range<usize>> {
        let selection = self.selection?;
        let anchor = selection.anchor;
        let (start, end) = (anchor.min(self.cursor), anchor.max(self.cursor));
        if !(start.line..=end.line).contains(&index) {
            return None;
        }
        Some(match selection.shape {
            Shape::Lines => 0..LINE_END,
            Shape::Characters => {
                let from = if index == start.line { start.column } else { 0 };
                let is_last = index == end.line;
                from..if is_last {
                    line.after(end.column)
                } else {
                    LINE_END
                }
            }
            Shape::Block => {
                let mut from = anchor.column.min(self.cursor.column);
                let end = selection.anchor_end.max(self.cursor_end);
                // Half of a wide character is all of it.
                while from > 0 && line.cells.get(from).is_some_and(Cell::is_tail) {
                    from -= 1;
                }
                from..if self.goal == LINE_END {
                    LINE_END
                } else {
                    line.after(end - 1)
                }
            }
        })
    }

    /// Takes over a new size of the screen, on which the cursor stays.
    pub fn resize(&mut self, source: &dyn LineSource, size: Size) {
        if self.size != size {
            self.size = size;
            // A higher one shows more lines above rather than nothing below.
            self.top = self.top.min(self.last_top(source));
            self.show_cursor(false);
        }
    }

    /// Scrolls down by this many lines, or up. The cursor only moves to stay on the screen.
    pub fn scroll(&mut self, source: &dyn LineSource, lines: isize) {
        self.scroll_view(source, lines);
        let line = self.cursor.line.clamp(self.top, self.bottom(source));
        self.go_to_line(source, line);
    }

    /// The place on the lines of what is at this row and column of the screen.
    pub fn place(&self, row: u16, column: u16) -> Position {
        Position {
            line: self.top + usize::from(row),
            column: self.left + usize::from(column),
        }
    }

    /// Whether `at` is on nothing: below the last line, or right of the text of its line.
    pub fn is_blank_at(&self, source: &dyn LineSource, at: Position) -> bool {
        at.line >= source.line_count() || {
            let line = source.line(at.line);
            line.wraps.is_none() && at.column >= line.width()
        }
    }

    /// Selects this much of what is at `at`, which takes the cursor to its end. Nothing is there
    /// for a word right of a line's text, nor for a line below the last one.
    pub fn select_at(&mut self, source: &dyn LineSource, at: Position, unit: Unit) {
        let is_nothing = match unit {
            Unit::Character => false,
            Unit::Word => self.is_blank_at(source, at),
            Unit::Line => at.line >= source.line_count(),
        };
        self.go_to(source, at);
        self.selection = None;
        if is_nothing {
            return;
        }
        match unit {
            Unit::Character => self.select(Shape::Characters),
            Unit::Word => {
                let at = self.cursor;
                let mut walk = Walk::new(source, at);
                walk.edge(false, Walk::previous);
                let start = walk.at;
                let mut walk = Walk::new(source, at);
                walk.edge(false, Walk::next);
                let end = walk.at;
                self.go_to(source, start);
                self.select(Shape::Characters);
                self.go_to(source, end);
            }
            Unit::Line => {
                let wraps = |line: usize| line_at(source, line).wraps.is_some();
                let mut start = self.cursor.line;
                while start > 0 && wraps(start - 1) {
                    start -= 1;
                }
                let mut end = self.cursor.line;
                while end < last_line(source) && wraps(end) {
                    end += 1;
                }
                self.go_to_line(source, start);
                self.select(Shape::Lines);
                self.go_to_line(source, end);
            }
        }
    }

    /// Takes the selection's end, which is the cursor, to `to`.
    pub fn drag_to(&mut self, source: &dyn LineSource, to: Position) {
        self.go_to(source, to);
    }

    /// Takes a key press.
    pub fn key(&mut self, source: &dyn LineSource, key: KeyEvent) -> Vec<Outcome> {
        let key = canonical(key);
        if self.search.as_ref().is_some_and(Search::is_typing) {
            self.search_key(source, key);
            return Vec::new();
        }
        let after_g = std::mem::take(&mut self.after_g);
        let page = usize::from(self.size.height);
        let half = (page / 2).max(1).cast_signed();
        // Two lines stay on the screen.
        let page = page.saturating_sub(2).max(1).cast_signed();
        match (key.code, key.modifiers) {
            (KeyCode::Char('u'), KeyModifiers::CONTROL) => self.page(source, -half),
            (KeyCode::Char('d'), KeyModifiers::CONTROL) => self.page(source, half),
            (KeyCode::Char('b'), KeyModifiers::CONTROL) | (KeyCode::PageUp, _) => {
                self.page(source, -page);
            }
            (KeyCode::Char('f'), KeyModifiers::CONTROL) | (KeyCode::PageDown, _) => {
                self.page(source, page);
            }
            (KeyCode::Char('v'), KeyModifiers::CONTROL) => self.select(Shape::Block),
            (KeyCode::Esc, _) => return vec![Outcome::Leave],
            (KeyCode::Enter, _) => return self.copy_selection(source),
            (KeyCode::Left, _) => self.left_by_one(source),
            (KeyCode::Right, _) => self.right_by_one(source),
            (KeyCode::Up, _) => self.go_to_line(source, self.cursor.line.saturating_sub(1)),
            (KeyCode::Down, _) => self.go_to_line(source, self.cursor.line + 1),
            (KeyCode::Char(typed), KeyModifiers::NONE) => {
                return self.typed(source, typed, after_g);
            }
            _ => {}
        }
        Vec::new()
    }

    fn typed(&mut self, source: &dyn LineSource, typed: char, after_g: bool) -> Vec<Outcome> {
        let line = self.cursor.line;
        match typed {
            'h' => self.left_by_one(source),
            'l' => self.right_by_one(source),
            'j' => self.go_to_line(source, line + 1),
            'k' => self.go_to_line(source, line.saturating_sub(1)),
            'w' | 'W' => self.walk(source, |walk| walk.next_word(typed == 'W')),
            'b' | 'B' => self.walk(source, |walk| walk.word_start(typed == 'B')),
            'e' | 'E' => self.walk(source, |walk| walk.word_end(typed == 'E')),
            '0' => self.go_to(source, Position { line, column: 0 }),
            '^' => self.go_to_text(source, line),
            '$' => {
                self.goal = LINE_END;
                self.go_to_line(source, line);
            }
            'g' if after_g => self.go_to_text(source, 0),
            'g' => self.after_g = true,
            'G' => self.go_to_text(source, last_line(source)),
            'H' => self.go_to_text(source, self.top),
            'M' => self.go_to_text(source, self.top.midpoint(self.bottom(source))),
            'L' => self.go_to_text(source, self.bottom(source)),
            'v' => self.select(Shape::Characters),
            'V' => self.select(Shape::Lines),
            'o' => {
                if let Some(selection) = &mut self.selection {
                    let to = std::mem::replace(&mut selection.anchor, self.cursor);
                    selection.anchor_end = self.cursor_end;
                    self.go_to(source, to);
                }
            }
            '/' | '?' => {
                self.search = Some(Search {
                    query: String::new(),
                    forward: typed == '/',
                    typing: true,
                    starts: Vec::new(),
                    parts: Vec::new(),
                });
            }
            'n' => self.go_to_match(source, false),
            'N' => self.go_to_match(source, true),
            '[' | ']' => return self.go_to_prompt(source, typed == ']'),
            'y' => return self.copy_selection(source),
            'Y' => return self.copy_output(source),
            'q' => return vec![Outcome::Leave],
            _ => {}
        }
        Vec::new()
    }

    /// Writes `text` in the query, if one is being typed.
    pub fn paste(&mut self, source: &dyn LineSource, text: &str) {
        if let Some(search) = self.search.as_mut().filter(|search| search.typing) {
            search.query.push_str(one_line(text).trim());
            search.find(source);
        }
    }

    fn search_key(&mut self, source: &dyn LineSource, key: KeyEvent) {
        let Some(search) = &mut self.search else {
            return;
        };
        match (key.code, key.modifiers) {
            (KeyCode::Char(typed), KeyModifiers::NONE) => search.query.push(typed),
            (KeyCode::Char('u'), KeyModifiers::CONTROL) => search.query.clear(),
            (KeyCode::Backspace, _) if !search.query.is_empty() => {
                search.query.pop();
            }
            (KeyCode::Enter, _) if !search.query.is_empty() => {
                search.typing = false;
                return self.go_to_match(source, false);
            }
            (KeyCode::Enter | KeyCode::Esc | KeyCode::Backspace, _)
            | (KeyCode::Char('c'), KeyModifiers::CONTROL) => {
                self.search = None;
                return;
            }
            _ => return,
        }
        search.find(source);
    }

    /// Goes to the next match in the direction of the search, or in the opposite one.
    fn go_to_match(&mut self, source: &dyn LineSource, back: bool) {
        let to = self.search.as_ref().and_then(|search| {
            let forward = search.forward != back;
            search.next(self.cursor, forward)
        });
        if let Some(to) = to {
            self.jump_to(source, to);
        }
    }

    fn go_to_prompt(&mut self, source: &dyn LineSource, forward: bool) -> Vec<Outcome> {
        let line = self.cursor.line;
        let prompt = if forward {
            next_prompt(source, line + 1)
        } else {
            last_prompt(source, line)
        };
        match prompt {
            Some(line) => {
                let column = source.line(line).first_character();
                self.jump_to(source, Position { line, column });
                Vec::new()
            }
            None if forward => vec![Outcome::Tell("No marked prompt further down")],
            None => vec![Outcome::Tell("No marked prompt further up")],
        }
    }

    /// Copies what the last command at or above the cursor printed.
    fn copy_output(&self, source: &dyn LineSource) -> Vec<Outcome> {
        let Some(prompt) = last_prompt(source, self.cursor.line + 1) else {
            return vec![Outcome::Tell("No marked command here or further up")];
        };
        let output = |prompt| {
            let end = next_prompt(source, prompt + 1).unwrap_or(source.line_count());
            let mut lines = prompt + 1..end;
            let start = lines.find(|at| source.line(*at).mark.is_none());
            start.map(|start| joined(source, start..=end - 1, |_, _| 0..LINE_END, true))
        };
        // Once a command runs, there is a line after its prompt. Without one, the last prompt still
        // waits for its command.
        let waits = |prompt| next_prompt(source, prompt + 1).is_none() && output(prompt).is_none();
        let command = if waits(prompt) {
            last_prompt(source, prompt).unwrap_or(prompt)
        } else {
            prompt
        };
        match output(command).filter(|text| !text.is_empty()) {
            Some(text) => vec![Outcome::Copy(text), Outcome::Leave],
            None => vec![Outcome::Tell("That command printed nothing")],
        }
    }

    /// Copies what is selected, if anything is, and leaves.
    pub fn copy_selection(&self, source: &dyn LineSource) -> Vec<Outcome> {
        let Some(Selection { anchor, shape, .. }) = self.selection else {
            return vec![Outcome::Leave];
        };
        let ends = [anchor.line, self.cursor.line];
        let lines = ends[0].min(ends[1])..=ends[0].max(ends[1]);
        let selected = |index, line: &Line| self.selected_on(index, line).unwrap_or(0..0);
        let text = if shape == Shape::Block {
            let rows = lines.map(|index| {
                let line = source.line(index);
                let text = line.text_in(selected(index, &line));
                text.trim_end().to_owned()
            });
            let text = rows.collect::<Vec<_>>().join("\n");
            text.trim_end().to_owned()
        } else {
            let text = joined(source, lines.clone(), selected, true);
            if text.is_empty() {
                // It is of frames only, so those are what the user wants.
                joined(source, lines, selected, false)
            } else {
                text
            }
        };
        if text.is_empty() {
            return vec![Outcome::Tell("There is nothing to copy there")];
        }
        vec![Outcome::Copy(text), Outcome::Leave]
    }

    /// Selects from the cursor on. What is selected takes this shape, or if it has it already is let
    /// go.
    fn select(&mut self, shape: Shape) {
        self.selection = match self.selection {
            Some(selection) if selection.shape == shape => None,
            Some(selection) => Some(Selection { shape, ..selection }),
            None => Some(Selection {
                anchor: self.cursor,
                anchor_end: self.cursor_end,
                shape,
            }),
        };
    }

    fn left_by_one(&mut self, source: &dyn LineSource) {
        let Position { line, column } = self.cursor;
        let column = column.saturating_sub(1);
        self.go_to(source, Position { line, column });
    }

    fn right_by_one(&mut self, source: &dyn LineSource) {
        let Position { line, column } = self.cursor;
        let column = line_at(source, line).after(column);
        self.go_to(source, Position { line, column });
    }

    fn walk(&mut self, source: &dyn LineSource, walk: impl FnOnce(&mut Walk<'_>)) {
        let mut walker = Walk::new(source, self.cursor);
        walk(&mut walker);
        self.go_to(source, walker.at);
    }

    /// Scrolls the screen and the cursor by this many lines.
    fn page(&mut self, source: &dyn LineSource, lines: isize) {
        self.scroll_view(source, lines);
        self.go_to_line(source, self.cursor.line.saturating_add_signed(lines));
    }

    fn scroll_view(&mut self, source: &dyn LineSource, lines: isize) {
        // It may have started further down than it scrolls.
        let last = self.last_top(source).max(self.top);
        self.top = self.top.saturating_add_signed(lines).min(last);
    }

    /// How many lines the screen has, where the cursor's always counts as one: a window can be too
    /// low for any.
    fn height(&self) -> usize {
        usize::from(self.size.height).max(1)
    }

    /// The line at the top once the last one is at the bottom.
    fn last_top(&self, source: &dyn LineSource) -> usize {
        source.line_count().saturating_sub(self.height())
    }

    /// The last line on the screen.
    fn bottom(&self, source: &dyn LineSource) -> usize {
        (self.top + self.height() - 1).min(last_line(source))
    }

    /// Moves to the first character of a line.
    fn go_to_text(&mut self, source: &dyn LineSource, line: usize) {
        let column = line_at(source, line).first_character();
        self.go_to(source, Position { line, column });
    }

    /// Moves to another line, as near to the goal as it gets.
    fn go_to_line(&mut self, source: &dyn LineSource, line: usize) {
        let line = line.min(last_line(source));
        let text = line_at(source, line);
        let column = text.snap(self.goal);
        self.cursor = Position { line, column };
        self.cursor_end = text.after(column);
        self.show_cursor(false);
    }

    fn go_to(&mut self, source: &dyn LineSource, to: Position) {
        self.goal = to.column;
        self.go_to_line(source, to.line);
        self.goal = self.cursor.column;
    }

    /// Moves to a place that may be far away. If it isn't on the screen, it comes to its middle.
    fn jump_to(&mut self, source: &dyn LineSource, to: Position) {
        self.goal = to.column;
        self.cursor = to;
        self.cursor_end = line_at(source, to.line).after(to.column);
        self.show_cursor(true);
        self.go_to(source, to);
    }

    /// Scrolls as far as it takes for the cursor to be on the screen.
    fn show_cursor(&mut self, in_middle: bool) {
        let height = self.height();
        let Position { line, column } = self.cursor;
        let end = self.cursor_end;
        let is_above = line < self.top;
        if is_above || line >= self.top + height {
            self.top = if in_middle {
                line.saturating_sub(height / 2)
            } else if is_above {
                line
            } else {
                line + 1 - height
            };
        }
        let width = usize::from(self.size.width).max(1);
        if end <= width {
            self.left = 0;
        } else if column < self.left {
            self.left = column;
        } else if end > self.left + width {
            self.left = end - width;
        }
    }
}

fn last_line(source: &dyn LineSource) -> usize {
    source.line_count().saturating_sub(1)
}

/// The line at `index`, or an empty one if there are none.
fn line_at(source: &dyn LineSource, index: usize) -> Cow<'_, Line> {
    if index < source.line_count() {
        source.line(index)
    } else {
        Cow::Owned(Line::default())
    }
}

fn is_prompt(source: &dyn LineSource, index: usize) -> bool {
    source.line(index).mark == Some(LineMark::Prompt)
}

/// The first line from `from` on that a prompt starts in.
fn next_prompt(source: &dyn LineSource, from: usize) -> Option<usize> {
    (from..source.line_count()).find(|at| is_prompt(source, *at))
}

/// The last line before `before` that a prompt starts in.
fn last_prompt(source: &dyn LineSource, before: usize) -> Option<usize> {
    let before = before.min(source.line_count());
    (0..before).rfind(|at| is_prompt(source, *at))
}

/// What `lines` say in these columns of each. The lines that wrap are joined, and the blanks at the
/// end of the others and the blank lines at the end are left out. So are the frames, unless
/// `without_frames` is off.
fn joined(
    source: &dyn LineSource,
    lines: RangeInclusive<usize>,
    columns: impl Fn(usize, &Line) -> Range<usize>,
    without_frames: bool,
) -> String {
    let trim = |text: &mut String| text.truncate(text.trim_end_matches(' ').len());
    let mut text = String::new();
    let mut goes_on = false;
    for index in lines {
        let line = source.line(index);
        // Where a line wraps, a row can have no text of its own, such as one of only indentation.
        let is_part = goes_on || line.wraps.is_some();
        goes_on = line.wraps.is_some();
        let mut columns = columns(index, &line);
        if let Some(inside) = line.inside.as_ref().filter(|_| without_frames) {
            if inside.is_empty() && !is_part {
                continue;
            }
            columns = columns.start.max(inside.start)..columns.end.min(inside.end);
        }
        text.push_str(&line.text_in(columns));
        match line.wraps.as_ref().filter(|_| without_frames) {
            Some(Wrap::Direct) => {}
            Some(Wrap::AtBlanks(blanks)) => text.push_str(blanks),
            None => {
                trim(&mut text);
                text.push('\n');
            }
        }
    }
    text.truncate(text.trim_end_matches([' ', '\n']).len());
    text
}

/// What `w`, `b` and `e` tell apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Class {
    Blank,
    Punctuation,
    Word,
}

/// A walk from character to character, over the ends of lines.
struct Walk<'a> {
    source: &'a dyn LineSource,
    line: Cow<'a, Line>,
    /// The columns of the line that it goes through.
    flow: Range<usize>,
    at: Position,
}

impl<'a> Walk<'a> {
    fn new(source: &'a dyn LineSource, at: Position) -> Self {
        let mut walk = Self {
            source,
            line: Cow::Owned(Line::default()),
            flow: 0..0,
            at,
        };
        walk.enter(at.line);
        walk
    }

    fn enter(&mut self, index: usize) {
        let before = index.checked_sub(1);
        let goes_on = before.is_some_and(|it| line_at(self.source, it).wraps.is_some());
        self.line = line_at(self.source, index);
        self.flow = self.line.flow(goes_on);
        self.at.line = index;
    }

    /// Goes to the next character, or the next empty line. Returns whether there is something
    /// between it and the one before, or `None` at the end.
    fn next(&mut self) -> Option<bool> {
        let next = self.line.after(self.at.column).max(self.flow.start);
        if next < self.flow.end {
            self.at.column = next;
            return Some(false);
        }
        if self.at.line >= last_line(self.source) {
            return None;
        }
        let is_apart = self.line.wraps != Some(Wrap::Direct);
        self.enter(self.at.line + 1);
        self.at.column = self.flow.start;
        Some(is_apart)
    }

    /// Goes to the character before, like [`next`](Self::next).
    fn previous(&mut self) -> Option<bool> {
        if self.at.column > self.flow.start {
            let before = self.at.column.min(self.flow.end).saturating_sub(1);
            self.at.column = self.line.snap(before);
            return Some(false);
        }
        self.enter(self.at.line.checked_sub(1)?);
        let last = self.flow.end.saturating_sub(1).max(self.flow.start);
        self.at.column = self.line.snap(last);
        Some(self.line.wraps != Some(Wrap::Direct))
    }

    /// The class of the character it is on. To a big word, all but blanks belong.
    fn class(&self, big: bool) -> Class {
        let cell = self.line.cells.get(self.at.column);
        let character = cell.and_then(|cell| cell.text().chars().next());
        match character {
            None => Class::Blank,
            Some(it) if it.is_whitespace() => Class::Blank,
            Some(it) if big || it.is_alphanumeric() || it == '_' => Class::Word,
            Some(_) => Class::Punctuation,
        }
    }

    fn is_on_empty_line(&self) -> bool {
        self.flow.is_empty()
    }

    fn next_word(&mut self, big: bool) {
        let class = self.class(big);
        let mut is_apart = false;
        while !is_apart && self.class(big) == class {
            match self.next() {
                Some(apart) => is_apart = apart,
                None => return,
            }
        }
        while self.class(big) == Class::Blank && !self.is_on_empty_line() {
            if self.next().is_none() {
                return;
            }
        }
    }

    fn word_end(&mut self, big: bool) {
        loop {
            if self.next().is_none() {
                return;
            }
            if self.class(big) != Class::Blank {
                break;
            }
        }
        self.edge(big, Self::next);
    }

    fn word_start(&mut self, big: bool) {
        loop {
            if self.previous().is_none() {
                return;
            }
            if self.class(big) != Class::Blank {
                break;
            }
            if self.is_on_empty_line() {
                return;
            }
        }
        self.edge(big, Self::previous);
    }

    /// Goes on with `step` up to where the word it is in starts or ends.
    fn edge(&mut self, big: bool, step: impl Fn(&mut Self) -> Option<bool>) {
        let class = self.class(big);
        loop {
            let at = self.at;
            if step(self) == Some(false) && self.class(big) == class {
                continue;
            }
            if self.at.line != at.line {
                self.enter(at.line);
            }
            self.at = at;
            return;
        }
    }
}
