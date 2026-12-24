//! The conversation: Thread log items in, rows out.
//!
//! Every item is a block of rows, most with a mark in the first column. A long Thread is drawn
//! many times a second while a Turn streams, so only the blocks that show are built.

use ratatui::layout::Size;
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::Span;
use stead_protocol::thread_log::{
    HandoffReason, Item, ItemId, ItemKind, NoticeLevel, Origin, ProfileSwitch, ThreadId,
    ThreadRelation, TurnOutcome,
};

use super::highlight::Code;
use super::rows::{LINK, Row, cut, divider, marked, plain};
use super::tool_calls::{Call, status_mark, tool_call};
use super::{GUTTER, cards, gutter, markdown};
use crate::app::{Hit, ViewState};
use crate::keymap::{Action, Context};
use crate::text::{one_line, outcome_name};

/// The rows of the conversation that show in an area of this size, from its top. Only their code
/// gets its colours, which take the longest to find.
pub(crate) fn window(view: &ViewState<'_>, size: Size) -> Vec<Row> {
    let conversation = Conversation::new(view, size.width);
    let height = usize::from(size.height);
    let (rows, total) = conversation.window(view.scroll, height);
    if rows.len() < height && total > rows.len() {
        // It is scrolled up past its first row.
        return conversation.window(total.saturating_sub(height), height).0;
    }
    rows
}

/// How many rows the conversation has at this width, but no more than it takes to count to
/// `enough`.
pub(crate) fn height(view: &ViewState<'_>, width: u16, enough: usize) -> usize {
    let conversation = Conversation::new(view, width);
    let mut count = 0;
    for at in (0..conversation.items.len()).rev() {
        if count >= enough {
            break;
        }
        count += conversation.height_at(at);
    }
    count
}

/// How many rows the item with this id takes up, which is none if there is no such item.
pub(crate) fn height_of(view: &ViewState<'_>, id: &ItemId, width: u16) -> usize {
    let conversation = Conversation::new(view, width);
    let at = conversation.position(id);
    at.map_or(0, |at| conversation.height_at(at))
}

/// How many rows come after the item with this id, which is none if there is no such item.
pub(crate) fn rows_after(view: &ViewState<'_>, id: &ItemId, width: u16) -> usize {
    let conversation = Conversation::new(view, width);
    let Some(at) = conversation.position(id) else {
        return 0;
    };
    let after = at + 1..conversation.items.len();
    after.map(|at| conversation.height_at(at)).sum()
}

/// What the items are drawn from.
struct Conversation<'a> {
    view: &'a ViewState<'a>,
    items: &'a [Item],
    width: usize,
}

impl<'a> Conversation<'a> {
    fn new(view: &'a ViewState<'a>, width: u16) -> Self {
        Self {
            view,
            items: view.items.as_slice(),
            width: width.into(),
        }
    }

    /// The `height` rows above the last `scroll` ones, and how many rows it went through for them.
    fn window(&self, scroll: usize, height: usize) -> (Vec<Row>, usize) {
        let end = scroll.saturating_add(height);
        let mut blocks = Vec::new();
        let mut count = 0;
        for at in (0..self.items.len()).rev() {
            if count >= end {
                break;
            }
            let below = count;
            count += self.height_at(at);
            if count > scroll {
                let mut block = self.block(at, Code::Colored);
                block.truncate(count - scroll.max(below));
                blocks.push(block);
            }
        }
        let mut rows: Vec<Row> = blocks.into_iter().rev().flatten().collect();
        rows.drain(..rows.len().saturating_sub(height));
        (rows, count)
    }

    fn height_at(&self, at: usize) -> usize {
        self.block(at, Code::Plain).len()
    }

    fn position(&self, id: &ItemId) -> Option<usize> {
        // It is nearly always among the last.
        self.items.iter().rposition(|item| item.id == *id)
    }

    /// The rows of the item at `at`, with the blank one that sets it apart from the items before
    /// it, and the marks of where it came from and what became of it.
    fn block(&self, at: usize, code: Code) -> Vec<Row> {
        let item = &self.items[at];
        let bar = origin_bar();
        let origin = origin_name(item.origin);
        let width = match origin {
            Some(_) => self.width.saturating_sub(bar.width()),
            None => self.width,
        };
        let mut rows = self.rows(item, code, width);
        if rows.is_empty() {
            return rows;
        }
        if item.rewound_by.is_some() {
            rows = rows.into_iter().map(left_behind).collect();
        }
        let previous = self.items[..at].iter().rfind(|item| shows(item));
        let goes_on = previous.is_some_and(|previous| previous.origin == item.origin);
        let is_apart = previous.is_some_and(|previous| !(is_compact(previous) && is_compact(item)));
        if goes_on && is_apart {
            rows.insert(0, Row::default());
        }
        if let Some(origin) = origin {
            if !goes_on {
                rows.insert(0, cut(origin, Style::new().magenta(), width));
            }
            rows = rows.into_iter().map(|row| row.after(bar.clone())).collect();
        }
        if previous.is_some() && !goes_on {
            rows.insert(0, Row::default());
        }
        rows
    }

    /// The rows of `item`, which are none if it doesn't show.
    fn rows(&self, item: &Item, code: Code, width: usize) -> Vec<Row> {
        if !shows(item) {
            return Vec::new();
        }
        let text_width = width.saturating_sub(GUTTER.into());
        let in_gutter = |mark: Span<'static>, rows| marked(gutter_of(mark), rows);
        let dim = Style::new().dim();
        match &item.kind {
            // The statusline has the place for the context window.
            ItemKind::TurnStarted | ItemKind::ContextUsage { .. } => Vec::new(),
            ItemKind::TurnFinished { outcome } => {
                let color = match outcome {
                    TurnOutcome::Completed => Color::Reset,
                    TurnOutcome::Failed => Color::Red,
                    TurnOutcome::Interrupted { .. } => Color::Yellow,
                };
                let label = format!("Turn {}", outcome_name(*outcome));
                vec![divider(&label, color, width)]
            }
            ItemKind::UserMessage { text, attachments } => cards::bubble(text, attachments, width),
            ItemKind::AssistantMessage { text } => {
                in_gutter("".into(), markdown::render(text, code, text_width))
            }
            ItemKind::Reasoning { text } => {
                let text = format!("Reasoning: {}", text.trim());
                vec![cut(&text, dim, text_width).after(gutter_of("·".dim()))]
            }
            ItemKind::ToolCall {
                tool_name,
                tool_kind,
                input,
                title,
                output,
                status,
                ..
            } => {
                let call = Call {
                    tool_name,
                    tool_kind: *tool_kind,
                    input,
                    title,
                };
                tool_call(call, output, *status, text_width)
            }
            ItemKind::ApprovalRequest {
                tool_name,
                tool_kind,
                input,
                title,
                ..
            } => {
                let call = Call {
                    tool_name,
                    tool_kind: *tool_kind,
                    input,
                    title,
                };
                cards::approval(call, item.resolution.as_ref(), width)
            }
            ItemKind::Question { prompts, .. } => {
                let resolution = item.resolution.as_ref();
                let by = resolution.and_then(|resolution| resolution.thread_id.as_ref());
                let by = by.map(|id| self.thread_name(id));
                cards::question(prompts, resolution, by.as_deref(), width)
            }
            ItemKind::Plan { text } => {
                let is_open = self.view.proposed_plan() == Some(&item.id);
                let key = is_open.then(|| {
                    let keymap = &self.view.loaded.keymap;
                    let key = keymap.key_for(Context::Conversation, Action::ImplementPlan);
                    key.unwrap_or_default()
                });
                cards::plan(text, code, key.as_deref(), width)
            }
            ItemKind::TodoList { todos } => cards::todo_list(todos, width),
            ItemKind::TurnDiff { .. } => {
                let text = "Changes of this Turn";
                let row = cut(text, LINK, text_width).on_click(Some(Hit::TurnDiff));
                vec![row.after(gutter_of("±".cyan()))]
            }
            ItemKind::SubagentStarted {
                description,
                status,
                ..
            } => {
                let label = "Subagent  ".dim();
                let room = text_width.saturating_sub(label.width());
                let row = cut(description, Style::new(), room).after(label);
                vec![row.after(status_mark(*status))]
            }
            ItemKind::Handoff { reason, .. } => {
                let label = match reason {
                    HandoffReason::ProfileSwitch => "Handoff to the new Harness profile",
                    HandoffReason::Fork => "Handoff for the Fork",
                    HandoffReason::Rewind => "Handoff for the Rewind",
                    HandoffReason::Recovery => "Handoff, since the session couldn't be resumed",
                };
                vec![divider(label, Color::Blue, width)]
            }
            ItemKind::Rewind { .. } => {
                let label = "Rewind: what is struck through was left behind";
                vec![divider(label, Color::Yellow, width)]
            }
            ItemKind::FreshSession => {
                let label = "Fresh session: the agent knows nothing from before";
                vec![divider(label, Color::Yellow, width)]
            }
            ItemKind::ProfileChanged {
                from_profile,
                to_profile,
                switch,
            } => {
                let how = match switch {
                    ProfileSwitch::Native => "",
                    ProfileSwitch::Handoff => ", with a Handoff",
                };
                let label = format!("Harness profile: {from_profile} → {to_profile}{how}");
                vec![divider(&label, Color::Blue, width)]
            }
            ItemKind::ExternalCatchUp => {
                let label = "Another program wrote to this session";
                vec![divider(label, Color::Magenta, width)]
            }
            ItemKind::ForkOrigin {
                parent_thread_id, ..
            } => vec![self.thread_link("⇠", "Forked from ", parent_thread_id, text_width)],
            ItemKind::ThreadLink {
                thread_id,
                relation: ThreadRelation::Delegated,
            } => vec![self.thread_link("⇢", "Delegated to ", thread_id, text_width)],
            ItemKind::Notice { level, text } => {
                let (mark, style) = match level {
                    NoticeLevel::Info => ("i".blue(), dim),
                    NoticeLevel::Warning => ("!".yellow().bold(), Style::new().yellow()),
                    NoticeLevel::Error => ("✗".red().bold(), Style::new().red()),
                };
                in_gutter(mark, plain(text.trim(), style, text_width))
            }
            ItemKind::Unknown { name, .. } => {
                let text = format!("Unknown item: {name}");
                vec![cut(&text, dim, text_width).after(gutter_of("?".dim()))]
            }
        }
    }

    /// A link to another Thread, which opens it as long as there is one.
    fn thread_link(&self, mark: &str, what: &'static str, id: &ThreadId, width: usize) -> Row {
        let is_there = self.view.index.thread(id).is_some();
        let style = if is_there { LINK } else { Style::new() };
        let what = what.dim();
        let room = width.saturating_sub(what.width());
        cut(&self.thread_name(id), style, room)
            .after(what)
            .on_click(is_there.then(|| Hit::Thread(id.clone())))
            .after(gutter(mark).magenta())
    }

    /// What a Thread is called.
    fn thread_name(&self, id: &ThreadId) -> String {
        let thread = self.view.index.thread(id);
        let name = thread.map(|thread| one_line(thread.name()));
        name.unwrap_or_else(|| "a Thread that isn't here".to_owned())
    }
}

/// Whether an item shows at all. Text that hasn't started streaming doesn't.
fn shows(item: &Item) -> bool {
    match &item.kind {
        ItemKind::TurnStarted | ItemKind::ContextUsage { .. } => false,
        ItemKind::AssistantMessage { text }
        | ItemKind::Reasoning { text }
        | ItemKind::Plan { text } => !text.trim().is_empty(),
        ItemKind::TodoList { todos } => !todos.is_empty(),
        _ => true,
    }
}

/// Whether an item needs no space between it and another such item.
fn is_compact(item: &Item) -> bool {
    matches!(
        item.kind,
        ItemKind::Reasoning { .. }
            | ItemKind::ToolCall { .. }
            | ItemKind::SubagentStarted { .. }
            | ItemKind::ThreadLink { .. }
            | ItemKind::TurnDiff { .. }
            | ItemKind::Notice { .. }
            | ItemKind::Unknown { .. }
    )
}

/// `mark` as wide as the [`GUTTER`].
fn gutter_of(mark: Span<'static>) -> Span<'static> {
    Span::styled(gutter(&mark.content).content, mark.style)
}

/// Where an item came from, if Steady didn't record it as it happened.
fn origin_name(origin: Origin) -> Option<&'static str> {
    match origin {
        Origin::Live => None,
        Origin::External => Some("External: from another program"),
        Origin::Migrated => Some("Migrated: from before Stead"),
    }
}

/// What is down the side of every row that Steady didn't record as it happened.
fn origin_bar() -> Span<'static> {
    "┆ ".magenta()
}

/// A row of an item that a Rewind left behind: its text is dimmed and struck through.
fn left_behind(mut row: Row) -> Row {
    row.click = None;
    for span in &mut row.line.spans {
        span.style = span.style.dim();
        if span.content.chars().any(char::is_alphanumeric) {
            span.style = span.style.add_modifier(Modifier::CROSSED_OUT);
        }
    }
    row
}
