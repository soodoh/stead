//! The Pending messages above the composer, one on a line: its state, and then what it says.

use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use super::{ACCENT, NARROW, border, width_of};
use crate::app::{Hit, PendingMessage, PendingState, ViewState};
use crate::keymap::{Action, Context};
use crate::text::{counted, one_line, truncate};

/// The most rows there are, and the most on a terminal lower than [`TALL`].
const MOST: usize = 6;
const MOST_IF_LOW: usize = 3;
const TALL: u16 = 30;

/// The columns that the state has, with the space after it.
const STATE_WIDTH: usize = 16;

/// A note at the right of a row goes where that leaves less room than this for the message.
const LEAST_TEXT: usize = 20;

/// How many bytes of a message are looked at for its row, which is more than any screen shows.
const LONGEST_LINE: usize = 8 * 1024;

/// What shows of the messages.
struct Strip {
    messages: Vec<PendingMessage>,
    /// The place of the first one that shows.
    first: usize,
    /// How many show.
    count: usize,
    /// Whether there is room for the line that counts the others.
    counts_others: bool,
}

impl Strip {
    /// What shows of them in at most `room` rows.
    fn new(view: &ViewState<'_>, room: u16) -> Self {
        let messages = view.pending_rows();
        let most = if view.screen_height < TALL {
            MOST_IF_LOW
        } else {
            MOST
        };
        let room = usize::from(room);
        let fits = messages.len() <= most.min(room);
        // The line that counts the others takes a row too, unless there is only one.
        let counts_others = !fits && room > 1;
        let count = if fits {
            messages.len()
        } else {
            most.min(room - usize::from(counts_others))
        };
        // The one that the user is at shows.
        let selected = view.selected_pending();
        let is_at = |message: &PendingMessage| match selected {
            Some(selected) => message.id == *selected,
            None => message.state == PendingState::Editing,
        };
        let at = messages.iter().position(is_at).unwrap_or(0);
        Self {
            messages,
            first: (at + 1).saturating_sub(count),
            count,
            counts_others,
        }
    }

    fn hidden(&self) -> usize {
        self.messages.len() - self.count
    }

    fn height(&self) -> usize {
        self.count + usize::from(self.counts_others)
    }

    fn shown(&self) -> impl Iterator<Item = (usize, &PendingMessage)> {
        let messages = self.messages.iter().enumerate();
        messages.skip(self.first).take(self.count)
    }
}

/// How many rows they take of the `room` that the conversation and they have. At least half of it
/// is the conversation's.
pub(super) fn height(view: &ViewState<'_>, room: u16) -> u16 {
    let height = Strip::new(view, room / 2).height();
    u16::try_from(height).unwrap_or(u16::MAX)
}

/// Draws them in `area`, which is as high as [`height`] says, and in `marks` at its left which one
/// has the focus.
pub(super) fn draw(frame: &mut Frame<'_>, view: &ViewState<'_>, marks: Rect, area: Rect) {
    let strip = Strip::new(view, area.height);
    let selected = view.selected_pending();
    let mut messages = strip.messages.iter();
    let first_queued = messages.position(|message| message.state == PendingState::Queued);
    let last = strip.first + strip.count;
    let mut rows = marks.rows().zip(area.rows());
    for ((at, message), (mark, area)) in strip.shown().zip(&mut rows) {
        let notes = [
            (first_queued == Some(at) && view.holds_queue()).then(|| held_note(area.width)),
            (at + 1 == last)
                .then(|| edit_note(view, &strip.messages))
                .flatten(),
        ];
        let notes: Vec<String> = notes.into_iter().flatten().collect();
        let mut line = row(view, message, &notes.join(" · "), area.width);
        if let Some(selected) = selected {
            let is_selected = message.id == *selected;
            let shape = if is_selected { "█" } else { "┃" };
            frame.render_widget(Line::from(shape).style(border(true)), mark);
            if is_selected {
                line = line.bold();
            }
        }
        frame.render_widget(line, area);
    }
    if let Some((_, area)) = rows.next().filter(|_| strip.counts_others) {
        let more = format!("… {} more", strip.hidden());
        frame.render_widget(Line::from(more).dim(), area);
    }
}

/// The keys for the selected message.
pub(super) struct SelectedKeys<'a> {
    view: &'a ViewState<'a>,
    message: PendingMessage,
}

impl<'a> SelectedKeys<'a> {
    /// Those of the message that is selected, if one is.
    pub(super) fn new(view: &'a ViewState<'a>) -> Option<Self> {
        let selected = view.selected_pending()?;
        let mut messages = view.pending_messages().into_iter();
        let message = messages.find(|message| message.id == *selected)?;
        Some(Self { view, message })
    }

    /// What they do, with fewer of them where it is tight.
    pub(super) fn hint(&self, is_tight: bool) -> String {
        let is_queued = self.message.state == PendingState::Queued;
        let is_editing = self.message.state == PendingState::Editing;
        let can_change = is_editing || self.view.can_change(&self.message);
        let keymap = &self.view.loaded.keymap;
        let key = |action| keymap.key_for(Context::Pending, action);
        let hint = |action, what: &str| Some(format!("{} {what}", key(action)?));
        let reorder = || {
            let down = key(Action::MoveMessageDown)?;
            Some(format!("{down}/{} move", key(Action::MoveMessageUp)?))
        };
        let hints = [
            can_change.then(|| hint(Action::EditMessage, "edit")),
            can_change.then(|| hint(Action::CancelMessage, "cancel")),
            (is_queued && !is_tight).then(reorder),
            (!is_editing).then(|| hint(Action::SendMessageNow, "send now")),
        ];
        let hints: Vec<String> = hints.into_iter().flatten().flatten().collect();
        hints.join(" · ")
    }
}

fn held_note(width: u16) -> String {
    let note = if width < NARROW {
        "held"
    } else {
        "held until you send a message"
    };
    note.to_owned()
}

/// The key that edits the newest of them, if one can be edited and the user isn't at one already.
fn edit_note(view: &ViewState<'_>, messages: &[PendingMessage]) -> Option<String> {
    let can_edit = messages.iter().any(|message| view.can_change(message));
    if !can_edit || view.is_editing_pending() || view.selected_pending().is_some() {
        return None;
    }
    let key = view
        .loaded
        .keymap
        .key_for(view.context, Action::EditPending)?;
    Some(format!("{key} edit"))
}

fn state(view: &ViewState<'_>, state: PendingState) -> Span<'static> {
    match state {
        PendingState::Sent if view.says_what_is_read() => "↑ sent, unread".fg(ACCENT),
        PendingState::Sent => "↑ sent".fg(ACCENT),
        PendingState::Queued => "◷ queued".fg(Color::Gray),
        PendingState::Editing => "✎ editing".fg(Color::Yellow),
        PendingState::AlreadyRead => "↑ already read".fg(Color::Yellow),
    }
}

fn row(view: &ViewState<'_>, message: &PendingMessage, note: &str, width: u16) -> Line<'static> {
    let state = state(view, message.state);
    let gap = STATE_WIDTH.saturating_sub(state.width()).max(1);
    let mut spans = vec![state, " ".repeat(gap).into()];
    let room = usize::from(width).saturating_sub(width_of(&spans));
    let with_note = room.saturating_sub(note.width() + 2);
    let (room, note) = if note.is_empty() || with_note < LEAST_TEXT {
        (room, "")
    } else {
        (with_note, note)
    };
    let files = match message.attachments.len() {
        0 => String::new(),
        count => format!(" · {}", counted(count, "attachment")),
    };
    let text = truncate(
        &in_one_line(&message.text),
        room.saturating_sub(files.width()),
    );
    let used = text.width() + files.width();
    spans.push(Span::styled(text, Style::new()));
    spans.push(files.dim());
    if !note.is_empty() {
        spans.push(" ".repeat(room.saturating_sub(used) + 2).into());
        spans.push(note.to_owned().dim());
    }
    Line::from(spans)
}

/// A message's text with a mark for each line break, or the start of a long one.
fn in_one_line(text: &str) -> String {
    let text = text.trim();
    let text = text[..text.floor_char_boundary(LONGEST_LINE)].replace("\r\n", "\n");
    let lines: Vec<&str> = text.split(['\n', '\r']).map(str::trim_end).collect();
    one_line(&lines.join(" ⏎ "))
}

/// What a click at this place of `area` is on.
pub(super) fn message_at(view: &ViewState<'_>, area: Rect, at: Position) -> Option<Hit> {
    let strip = Strip::new(view, area.height);
    let row = usize::from(at.y.checked_sub(area.y)?);
    let (_, message) = strip.shown().nth(row)?;
    Some(Hit::Pending(message.id.clone()))
}
