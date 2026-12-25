//! The box above the composer for the output of the Turn's commands, with `output = "panel"`.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Paragraph};
use stead_protocol::thread_log::{Item, ItemKind, ToolKind};
use unicode_width::UnicodeWidthStr;

use super::folding::{between, created, has_ended, is_done, running_turn};
use super::rows::{Row, cut};
use super::tool_calls::{Call, status_mark};
use crate::app::ViewState;
use crate::config::CommandOutput;
use crate::text::duration;

/// The rows that the border takes.
const BORDERS: u16 = 2;

/// With less room than this for the box and the conversation, there is no box.
const LEAST_ROOM: u16 = 8;

/// The command whose output shows: the last one that runs, or else the last one, of the Turn that
/// is running or of the Subagent whose View is open. Without one there is no box.
fn command<'a>(view: &ViewState<'a>) -> Option<&'a Item> {
    if view.loaded.config.conversation.output != CommandOutput::Panel {
        return None;
    }
    let items = view.items.as_slice();
    let (start, scope) = match view.open_subagent() {
        Some(subagent) if has_ended(subagent.status) => return None,
        Some(subagent) => (0, Some(subagent.id)),
        None => (running_turn(items, view.has_older)?, None),
    };
    let is_command = |item: &&Item| {
        let kind = ToolKind::Command;
        let is_command =
            matches!(item.kind, ItemKind::ToolCall { tool_kind, .. } if tool_kind == kind);
        is_command && item.scope.as_ref() == scope
    };
    let mut commands = items[start..].iter().rev().filter(is_command);
    let last = commands.next()?;
    let runs = std::iter::once(last)
        .chain(commands)
        .find(|it| !is_done(it));
    Some(runs.unwrap_or(last))
}

/// How many of the `room` rows for it and the conversation the box takes. It is as high for every
/// command, so that the conversation doesn't move, and where there is little room about a quarter
/// of it.
pub(super) fn height(view: &ViewState<'_>, room: u16) -> u16 {
    let lines = view.loaded.config.conversation.output_lines;
    if lines == 0 || room < LEAST_ROOM || command(view).is_none() {
        return 0;
    }
    lines.min((room / 5).max(2)) + BORDERS
}

/// Draws the box, if there is room for it in `area`.
pub(super) fn draw(frame: &mut Frame<'_>, view: &ViewState<'_>, area: Rect) {
    let Some(item) = command(view).filter(|_| area.height > BORDERS) else {
        return;
    };
    let (Some(call), ItemKind::ToolCall { output, status, .. }) = (Call::of(item), &item.kind)
    else {
        return;
    };
    let pulse = view.pulse();
    let border = Style::new().fg(Color::DarkGray);
    // A border and a space on each side.
    let width = usize::from(area.width.saturating_sub(4));

    let ended = view.folds.ended.get(&item.id).copied();
    let until = if is_done(item) { ended } else { view.now };
    let time = between(created(item), until.map(|it| it.unix_millis()));
    let time = time.map_or_else(String::new, |time| format!(" {} ", duration(time)));
    let mark = status_mark(*status, pulse);
    let summary = call.summary(width.saturating_sub(time.width() + mark.width()));
    let summary = if is_done(item) {
        summary.styled(Style::new().dim())
    } else {
        pulse.shimmer(summary)
    };
    let title: Row = summary.after(mark).then(" ".into());
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(border)
        .title(title.line)
        .title(Line::from(time.dim()).right_aligned());
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let lines = output.trim_end().rsplit('\n').take(inner.height.into());
    let lines: Vec<Line<'_>> = lines
        .map(|line| {
            cut(line, Style::new().dim(), width)
                .after(Span::raw(" "))
                .line
        })
        .collect();
    let lines: Vec<Line<'_>> = lines.into_iter().rev().collect();
    frame.render_widget(Paragraph::new(lines), inner);
}
