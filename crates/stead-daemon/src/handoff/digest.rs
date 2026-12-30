//! The digest of a Thread log that a Handoff gives the new Harness session.
//!
//! It is a pure function of the log's items. It has the user's and the agent's messages in full,
//! plans, todo lists, and a line for each tool call. When that doesn't fit the budget, the newest
//! items are kept.

use stead_protocol::thread_log::{
    Attachment, Item, ItemKind, ItemStatus, StoredAttachment, Todo, TodoStatus,
};

/// The most tokens that a digest takes. It is a small part of any model's context window.
pub const BUDGET: u64 = 16_000;

/// About how many characters a token has.
const CHARS_PER_TOKEN: usize = 4;

/// How every digest starts.
const INTRO: &str = "[Stead] This conversation began in another agent session, which you can't see. \
     This is what was said and done there, as background. Don't do again what is done.";

/// Follows the [`INTRO`] when the digest doesn't have everything. From M4 on, it is to name
/// `thread_read` as the way to get the rest (#292).
const LEFT_OUT: &str = "Earlier history was left out.";

/// How every digest ends, since the message that starts the session comes right after it.
const END: &str = "[Stead] That was the earlier conversation. The next message follows.";

const SEPARATOR: &str = "\n\n";
const CUT: &str = "… (cut short)";

/// The longest title of a tool call, in characters.
const MAX_TITLE: usize = 200;

/// What a Harness session is told of the ones before it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Digest {
    /// The text for the agent.
    pub text: String,
    /// The estimated size of the text, in tokens.
    pub tokens: u64,
}

/// The digest of `items`, which are in the log's order, in at most `budget` tokens. It is `None`
/// when they have nothing to tell the agent. Rewound items, messages that were taken back unread and
/// what Subagents did are left out.
///
/// Items are kept whole. Only one that doesn't fit is cut short when the digest would otherwise have
/// nothing but tool calls.
pub fn build<'a, I>(items: I, budget: u64) -> Option<Digest>
where
    I: IntoIterator<Item = &'a Item, IntoIter: DoubleEndedIterator>,
{
    let fixed = [INTRO, LEFT_OUT, END].map(chars).iter().sum::<usize>() + 2 * chars(SEPARATOR);
    let budget = usize::try_from(budget).unwrap_or(usize::MAX);
    let mut room = budget.saturating_mul(CHARS_PER_TOKEN).saturating_sub(fixed);
    let mut newest_first = Vec::new();
    let mut has_text = false;
    let mut is_cut = false;
    for item in items.into_iter().rev() {
        if item.rewound_by.is_none()
            && item.scope.is_none()
            && matches!(item.kind, ItemKind::FreshSession)
        {
            break;
        }
        let Some(mut section) = section(item) else {
            continue;
        };
        let is_text = !matches!(item.kind, ItemKind::ToolCall { .. });
        let available = room.saturating_sub(chars(SEPARATOR));
        if chars(&section) > available {
            is_cut = true;
            if is_text && !has_text && available > chars(CUT) {
                section = section.chars().take(available - chars(CUT)).collect();
                section.push_str(CUT);
                newest_first.push(section);
            }
            break;
        }
        room = available - chars(&section);
        has_text |= is_text;
        newest_first.push(section);
    }
    if newest_first.is_empty() {
        return None;
    }
    let mut parts = vec![INTRO];
    if is_cut {
        parts.push(LEFT_OUT);
    }
    parts.extend(newest_first.iter().rev().map(String::as_str));
    parts.push(END);
    let text = parts.join(SEPARATOR);
    let tokens = chars(&text).div_ceil(CHARS_PER_TOKEN) as u64;
    Some(Digest { text, tokens })
}

/// Whether `text` is a digest.
pub fn is_digest(text: &str) -> bool {
    text.starts_with(INTRO)
}

/// What a digest says of `item`, if anything.
fn section(item: &Item) -> Option<String> {
    if item.rewound_by.is_some() || item.scope.is_some() {
        return None;
    }
    let (heading, body) = match &item.kind {
        ItemKind::UserMessage {
            text,
            attachments,
            withdrawn: false,
            sender,
        } => {
            let heading = if sender.is_some() { "Stead" } else { "User" };
            (heading, with_attachments(text, attachments))
        }
        ItemKind::AssistantMessage { text } => ("Assistant", text.clone()),
        ItemKind::Plan { text } => ("Plan", text.clone()),
        ItemKind::TodoList { todos } => {
            let todos: Vec<String> = todos.iter().map(todo_line).collect();
            ("Todo list", todos.join("\n"))
        }
        ItemKind::ToolCall {
            tool_name,
            title,
            status,
            ..
        } => return Some(call_line(tool_name, title, *status)),
        _ => return None,
    };
    let body = body.trim_end();
    (!body.trim().is_empty()).then(|| format!("{heading}:\n{}", neutralized(body)))
}

fn with_attachments(text: &str, attachments: &[Attachment]) -> String {
    let mut lines = vec![text.to_owned()];
    lines.extend(attachments.iter().map(|attachment| match attachment {
        Attachment::Path { path } => format!("Attached: {path}"),
        Attachment::Content(StoredAttachment { name, .. }) => format!("Attached: {name}"),
    }));
    lines.join("\n")
}

fn todo_line(Todo { text, status }: &Todo) -> String {
    let text = one_line(text);
    match status {
        TodoStatus::Pending => format!("- [ ] {text}"),
        TodoStatus::InProgress => format!("- [ ] {text} (in progress)"),
        TodoStatus::Completed => format!("- [x] {text}"),
    }
}

fn call_line(tool_name: &str, title: &str, status: ItemStatus) -> String {
    let (tool_name, mut title) = (one_line(tool_name), one_line(title));
    let status = match status {
        ItemStatus::Pending => "not started",
        ItemStatus::InProgress => "not finished",
        ItemStatus::Completed => "completed",
        ItemStatus::Failed => "failed",
        ItemStatus::Stopped => "stopped",
    };
    if let Some((end, _)) = title.char_indices().nth(MAX_TITLE) {
        title.truncate(end);
        title.push('…');
    }
    if title.is_empty() || title == tool_name {
        format!("Tool {tool_name} ({status})")
    } else {
        format!("Tool {tool_name}: {title} ({status})")
    }
}

/// `text` with every line indented that a Harness could take for a command or a skill.
fn neutralized(text: &str) -> String {
    let lines = text.split('\n').map(|line| {
        if line.starts_with(['/', '$']) {
            format!("  {line}")
        } else {
            line.to_owned()
        }
    });
    lines.collect::<Vec<_>>().join("\n")
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn chars(text: &str) -> usize {
    text.chars().count()
}
