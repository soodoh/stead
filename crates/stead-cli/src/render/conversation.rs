//! The conversation: Thread log items in, lines out.
//!
//! Every item is a block of lines with a mark in its first column. A long Thread is drawn
//! many times a second while a Turn streams, so only the blocks that show are built.

use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use stead_protocol::thread_log::{
    Attachment, Item, ItemId, ItemKind, ItemStatus, Items, TurnOutcome,
};

use super::{GUTTER, gutter};
use crate::text::{kind_name, one_line, outcome_name, status_name, truncate, wrap};

/// How many lines of a running tool call's output show.
const OUTPUT_LINES: usize = 5;

/// The last lines of the conversation at this width: at least `wanted`, if there are as many.
pub(crate) fn tail(items: &Items, width: u16, wanted: usize) -> Vec<Line<'static>> {
    let mut blocks = Vec::new();
    let mut count = 0;
    let mut rest = items.as_slice();
    while count < wanted
        && let Some((item, before)) = rest.split_last()
    {
        let block = block(item, before, width);
        count += block.len();
        blocks.push(block);
        rest = before;
    }
    blocks.into_iter().rev().flatten().collect()
}

/// How many lines the item with this id takes up, which is none if there is no such item.
pub(crate) fn height_of(items: &Items, id: &ItemId, width: u16) -> usize {
    let items = items.as_slice();
    // It is nearly always among the last.
    let at = items.iter().rposition(|item| item.id == *id);
    at.map_or(0, |at| block(&items[at], &items[..at], width).len())
}

/// How many lines come after the item with this id, which is none if there is no such item.
pub(crate) fn lines_after(items: &Items, id: &ItemId, width: u16) -> usize {
    let items = items.as_slice();
    let Some(at) = items.iter().rposition(|item| item.id == *id) else {
        return 0;
    };
    (at + 1..items.len())
        .map(|at| block(&items[at], &items[..at], width).len())
        .sum()
}

/// The lines of `item`, with the blank one that sets it apart from the items `before` it.
fn block(item: &Item, before: &[Item], width: u16) -> Vec<Line<'static>> {
    let mut lines = lines_of(item, width);
    let previous = before.iter().rfind(|item| shows(item));
    if !lines.is_empty()
        && previous.is_some_and(|previous| !(is_one_liner(previous) && is_one_liner(item)))
    {
        lines.insert(0, Line::default());
    }
    lines
}

/// Whether an item shows at all. Text that hasn't started streaming doesn't.
fn shows(item: &Item) -> bool {
    match &item.kind {
        ItemKind::TurnStarted => false,
        ItemKind::AssistantMessage { text } | ItemKind::Reasoning { text } => {
            !text.trim().is_empty()
        }
        _ => true,
    }
}

/// Whether an item is a line that needs no space around it.
fn is_one_liner(item: &Item) -> bool {
    !matches!(
        item.kind,
        ItemKind::TurnStarted
            | ItemKind::TurnFinished { .. }
            | ItemKind::UserMessage { .. }
            | ItemKind::AssistantMessage { .. }
    )
}

fn lines_of(item: &Item, width: u16) -> Vec<Line<'static>> {
    if !shows(item) {
        return Vec::new();
    }
    let text_width = usize::from(width.saturating_sub(GUTTER));
    match &item.kind {
        ItemKind::TurnStarted => Vec::new(),
        ItemKind::TurnFinished { outcome } => vec![turn_finished(*outcome, width)],
        ItemKind::UserMessage { text, attachments } => {
            let mut lines = text_block("›", Style::new().cyan(), text, text_width);
            lines.extend(attachments.iter().map(|attachment| {
                let name = match attachment {
                    Attachment::Path { path } => path.as_str(),
                    Attachment::Content { content_ref } => content_ref.as_str(),
                };
                one_liner("", &format!("attached: {name}"), text_width).dim()
            }));
            lines
        }
        ItemKind::AssistantMessage { text } => text_block("", Style::new(), text, text_width),
        ItemKind::Reasoning { text } => {
            vec![one_liner("·", &format!("Reasoning: {}", text.trim()), text_width).dim()]
        }
        ItemKind::ToolCall {
            tool_name,
            title,
            output,
            status,
            ..
        } => {
            let title = if title.is_empty() { tool_name } else { title };
            tool_call(title, output, *status, text_width)
        }
        ItemKind::Unknown { name, .. } => {
            vec![one_liner("?", &format!("Unknown item: {name}"), text_width).dim()]
        }
        // Steady writes none of the other kinds yet.
        kind => {
            vec![one_liner("·", &format!("Item: {}", kind_name(kind)), text_width).dim()]
        }
    }
}

/// Wrapped text after a mark.
fn text_block(mark: &str, style: Style, text: &str, width: usize) -> Vec<Line<'static>> {
    let rows = wrap(text.trim_end(), width).into_iter().enumerate();
    rows.map(|(at, row)| {
        let mark = gutter(if at == 0 { mark } else { "" });
        Line::from(vec![mark, row.into()]).style(style)
    })
    .collect()
}

/// Text folded to one line after a mark.
fn one_liner(mark: &str, text: &str, width: usize) -> Line<'static> {
    Line::from(vec![gutter(mark), truncate(&one_line(text), width).into()])
}

/// A tool call's title and status, then the end of its output while it runs.
fn tool_call(title: &str, output: &str, status: ItemStatus, width: usize) -> Vec<Line<'static>> {
    let (mark, color) = match status {
        ItemStatus::Pending => ("○", Color::Yellow),
        ItemStatus::InProgress => ("●", Color::Yellow),
        ItemStatus::Completed => ("✓", Color::Green),
        ItemStatus::Failed => ("✗", Color::Red),
    };
    let status_text = format!(" ({})", status_name(status));
    // The status stays when the title is cut.
    let title_width = width.saturating_sub(Span::raw(status_text.as_str()).width());
    let mut lines = vec![Line::from(vec![
        gutter(mark).fg(color),
        truncate(&one_line(title), title_width).into(),
        status_text.dim(),
    ])];
    if status == ItemStatus::InProgress && !output.trim().is_empty() {
        let tail: Vec<&str> = output.trim_end().rsplit('\n').take(OUTPUT_LINES).collect();
        let tail = tail.into_iter().rev();
        lines.extend(tail.map(|line| {
            let line = truncate(&one_line(line), width.saturating_sub(2));
            Line::from(vec![gutter(""), "│ ".into(), line.into()]).dim()
        }));
    }
    lines
}

/// The boundary at the end of a Turn: a rule that says how it ended.
fn turn_finished(outcome: TurnOutcome, width: u16) -> Line<'static> {
    let color = match outcome {
        TurnOutcome::Completed => Color::Reset,
        TurnOutcome::Failed => Color::Red,
        TurnOutcome::Interrupted { .. } => Color::Yellow,
    };
    let label = format!("── Turn {} ", outcome_name(outcome));
    let label = truncate(&label, width.into());
    let rest = usize::from(width).saturating_sub(Span::raw(label.as_str()).width());
    Line::from(format!("{label}{}", "─".repeat(rest)))
        .fg(color)
        .dim()
}
