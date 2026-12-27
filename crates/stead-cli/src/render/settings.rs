//! Draws what the Settings View opens over itself: the form that a setting is edited in, and the
//! settings of the conversation over that.

use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::Stylize;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::popup::{draw_frame, footer, frame_of, inside, mark};
use super::{ACCENT, GUTTER, outline, spread};
use crate::app::outline::Part;
use crate::app::{Cell, Field, Form, Input, ViewState};
use crate::keymap::{Action, Context};
use crate::text::{one_line, wrap};

/// The fewest lines that the settings over the conversation get, with their frame.
const LEAST: u16 = 8;

/// The most of them, so that the conversation stays in sight.
const MOST: u16 = 18;

/// A form over `area`.
struct Layout {
    outer: Rect,
    /// Its lines, each with the cell that a click on it is on.
    lines: Vec<(Line<'static>, Option<Cell>)>,
    /// Where the cursor is, by line and column, if it is in a text.
    cursor: Option<(usize, u16)>,
    /// The first line that shows.
    first: usize,
}

impl Layout {
    fn new(form: &Form, area: Rect) -> Self {
        let width = inside(frame_of(area, 1)).width;
        let mut lines = Lines {
            width,
            lines: Vec::new(),
            cursor: None,
            focused: 0,
        };
        lines.form(form);
        let outer = frame_of(area, lines.lines.len());
        let height = usize::from(inside(outer).height);
        // What the form says at its top shows for as long as the cursor does too.
        let first = (lines.focused + 1).saturating_sub(height);
        Self {
            outer,
            lines: lines.lines,
            cursor: lines.cursor,
            first,
        }
    }
}

struct Lines {
    width: u16,
    lines: Vec<(Line<'static>, Option<Cell>)>,
    cursor: Option<(usize, u16)>,
    /// The line with the cell that has the cursor.
    focused: usize,
}

impl Lines {
    fn say(&mut self, text: &str, style: impl Fn(String) -> Span<'static>) {
        let room = usize::from(self.width).saturating_sub(3).max(1);
        for line in wrap(text, room) {
            self.lines
                .push((Line::from(vec![" ".into(), style(line)]), None));
        }
    }

    fn space(&mut self) {
        if !self.lines.is_empty() {
            self.lines.push((Line::default(), None));
        }
    }

    fn form(&mut self, form: &Form) {
        if let Some(message) = &form.message {
            self.say(message, |line| line.red());
            self.space();
        }
        if !form.help.is_empty() {
            self.say(&form.help, |line| line.dim());
        }
        let focused = form.focused();
        for (at, field) in form.fields.iter().enumerate() {
            let is_focused = focused.is_some_and(|cell| field_of(cell) == at);
            self.space();
            self.field(form, at, field, is_focused);
            if let Some(error) = &field.error {
                self.say(error, |line| line.red());
            }
        }
    }

    fn field(&mut self, form: &Form, at: usize, field: &Field, is_focused: bool) {
        if !field.name.is_empty() {
            self.say(&one_line(&field.name), |line| line.bold());
            if is_focused {
                self.say(&field.description, |line| line.dim());
            }
        }
        let cells = form.cells().into_iter();
        for cell in cells.filter(|cell| field_of(*cell) == at) {
            self.cell(form, field, cell);
        }
        if let Some(suggestions) = field.suggestions().filter(|_| is_focused) {
            self.say(&suggestions, |line| line.dim());
        }
    }

    fn cell(&mut self, form: &Form, field: &Field, cell: Cell) {
        let is_focused = form.focused() == Some(cell);
        if is_focused {
            self.focused = self.lines.len();
        }
        let mut spans = vec![mark(is_focused)];
        match cell {
            Cell::Choice(_, at) => {
                let Input::Choice { choices, now, .. } = &field.input else {
                    return;
                };
                let choice = &choices[at];
                let sign = if Some(at) == *now { "(•) " } else { "( ) " };
                spans.extend([sign.into(), one_line(&choice.label).into()]);
                if !choice.description.is_empty() {
                    spans.push(format!("  {}", one_line(&choice.description)).dim());
                }
            }
            Cell::Cycle(_) => {
                let (label, description) = match &field.input {
                    Input::Choice { choices, at, .. } => (
                        choices[*at].label.as_str(),
                        choices[*at].description.as_str(),
                    ),
                    Input::Secret { places, at, .. } => (places[*at].title(), ""),
                    _ => return,
                };
                let arrow = |arrow: &str| Span::raw(arrow.to_owned()).fg(ACCENT);
                spans.extend([arrow("‹ "), one_line(label).into(), arrow(" ›")]);
                if is_focused && !description.is_empty() {
                    spans.push(format!("  {}", one_line(description)).dim());
                }
            }
            Cell::Pair(_, pair, side) => {
                // A pair has a line of its own, which its name draws.
                let name = Cell::Pair(field_of(cell), pair, 0);
                if side == 1 {
                    if is_focused {
                        self.focused = self.focused.saturating_sub(1);
                    }
                    return;
                }
                let value = Cell::Pair(field_of(cell), pair, 1);
                let half = (usize::from(self.width) / 2).saturating_sub(3).max(1);
                let is_on_value = form.focused() == Some(value);
                spans[0] = mark(is_focused || is_on_value);
                let start = usize::from(GUTTER);
                let (text, cursor) = self.text(form, field, name, half.min(24));
                let after = start + half.min(24) + 3;
                let pad = " ".repeat(half.min(24).saturating_sub(text.width()));
                spans.extend([text.into(), pad.into(), " = ".dim()]);
                let (text, value_cursor) = self.text(form, field, value, half);
                spans.push(text.into());
                let column = if is_focused {
                    Some(start + cursor)
                } else {
                    is_on_value.then_some(after + value_cursor)
                };
                self.put_cursor(column);
                self.lines.push((Line::from(spans), Some(name)));
                return;
            }
            Cell::Text(_) | Cell::Line(..) => {
                let room = usize::from(self.width).saturating_sub(usize::from(GUTTER) + 1);
                let (text, cursor) = self.text(form, field, cell, room.max(1));
                spans.push(text.into());
                self.put_cursor(is_focused.then_some(usize::from(GUTTER) + cursor));
            }
        }
        let is_choice = matches!(cell, Cell::Choice(..));
        let line = spread(spans, Vec::new(), self.width);
        let line = if is_choice && is_focused {
            line.reversed()
        } else {
            line
        };
        self.lines.push((line, Some(cell)));
    }

    /// Puts the cursor in this column of the next line.
    fn put_cursor(&mut self, column: Option<usize>) {
        if let Some(column) = column {
            let column = u16::try_from(column).unwrap_or(u16::MAX);
            self.cursor = Some((self.lines.len(), column));
        }
    }

    /// The part of a text around its cursor that fits in `room` columns, and the cursor's column in
    /// it.
    fn text(&self, form: &Form, field: &Field, cell: Cell, room: usize) -> (String, usize) {
        let Some(text) = form.text_of(cell) else {
            return (String::new(), 0);
        };
        let mut shown = text.rows(usize::MAX);
        let mut row = shown.rows.swap_remove(shown.cursor_row);
        let mut cursor = shown.cursor_column;
        if field.is_masked() {
            // Nothing of it shows but how long it is.
            let at = row.graphemes(true).scan(0, |column, it| {
                *column += it.width();
                Some(*column)
            });
            cursor = at.filter(|end| *end <= cursor).count();
            row = "•".repeat(row.graphemes(true).count());
        }
        let skipped = cursor.saturating_sub(room.saturating_sub(1));
        let mut column = 0;
        let mut text = String::new();
        let mut start = None;
        for grapheme in row.graphemes(true) {
            if column >= skipped {
                let start = *start.get_or_insert(column);
                if column + grapheme.width() > start + room {
                    break;
                }
                text.push_str(grapheme);
            }
            column += grapheme.width();
        }
        (
            text,
            cursor - start.unwrap_or(cursor.min(skipped)).min(cursor),
        )
    }
}

/// The field that `cell` is of.
fn field_of(cell: Cell) -> usize {
    match cell {
        Cell::Text(field)
        | Cell::Cycle(field)
        | Cell::Choice(field, _)
        | Cell::Line(field, _)
        | Cell::Pair(field, ..) => field,
    }
}

/// Draws `form` over `area`.
pub(super) fn draw_form(frame: &mut Frame<'_>, view: &ViewState<'_>, form: &Form, area: Rect) {
    let layout = Layout::new(form, area);
    let open = if form.fields.is_empty() {
        "removes it"
    } else {
        "saves"
    };
    draw_frame(
        frame,
        layout.outer,
        &one_line(&form.title),
        &footer(view, open, "cancels"),
    );
    let inner = inside(layout.outer);
    let lines = layout.lines.into_iter().skip(layout.first);
    let lines: Vec<_> = lines.map(|(line, _)| line).collect();
    frame.render_widget(Paragraph::new(lines), inner);
    if let Some((line, column)) = layout.cursor
        && let Some(row) = line.checked_sub(layout.first)
        && let Ok(row) = u16::try_from(row)
        && row < inner.height
        && column < inner.width
    {
        frame.set_cursor_position(Position {
            x: inner.x + column,
            y: inner.y + row,
        });
    }
}

/// Where `form` goes over `area`, and which of its cells was drawn at `at`.
pub(super) fn form_at(form: &Form, area: Rect, at: Position) -> (Rect, Option<Cell>) {
    let layout = Layout::new(form, area);
    let inner = inside(layout.outer);
    let cell = inner.contains(at).then(|| {
        let line = layout.first + usize::from(at.y - inner.y);
        layout.lines.get(line).and_then(|(_, cell)| *cell)
    });
    (layout.outer, cell.flatten())
}

/// Where the settings of the conversation go over `area`: at its bottom, over the composer. A short
/// conversation is at the top, and of a long one the upper half shows, so either way a change can be
/// seen as it's made.
fn conversation_frame(area: Rect) -> Rect {
    let height = (area.height / 2).clamp(LEAST, MOST).min(area.height);
    let below = Rect {
        y: area.bottom() - height,
        height,
        ..area
    };
    Rect {
        y: below.y,
        height,
        ..frame_of(below, 0)
    }
}

/// Draws the settings of the conversation over `area`.
pub(super) fn draw_conversation(frame: &mut Frame<'_>, view: &ViewState<'_>, area: Rect) {
    let outer = conversation_frame(area);
    let close = view.loaded.keymap.key_for(Context::Popup, Action::Close);
    let footer = close.map(|key| format!("{key} closes")).unwrap_or_default();
    draw_frame(frame, outer, "Conversation", &footer);
    let page = view.conversation_settings();
    outline::draw(
        frame,
        &page,
        view.selected_over_conversation(),
        inside(outer),
    );
}

/// Where they go over `area`, and what of them was drawn at `at`.
pub(super) fn conversation_at(
    view: &ViewState<'_>,
    area: Rect,
    at: Position,
) -> (Rect, Option<Part>) {
    let outer = conversation_frame(area);
    let page = view.conversation_settings();
    let selection = view.selected_over_conversation();
    let part = outline::part_at(&page, selection, inside(outer), at);
    (outer, part)
}
