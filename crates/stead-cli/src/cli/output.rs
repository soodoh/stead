//! Plain-text output: Thread lines and the transcript of a Thread log. There is no colour,
//! and no control character of the content's reaches the terminal.

use std::collections::HashMap;

use stead_protocol::thread::Thread;
use stead_protocol::thread_log::{Item, ItemId, ItemKind, ItemStatus, MessageSender};

use crate::text::{kind_name, one_line, outcome_name, printable, status_name, wire_name};

/// One Thread as a line: id, state, directory and title.
pub(super) fn thread_line(thread: &Thread) -> String {
    let mut line = format!(
        "{}  {:<7}  {}",
        one_line(thread.id.as_str()),
        wire_name(&thread.state),
        one_line(&thread.cwd),
    );
    if let Some(title) = &thread.title {
        line.push_str("  ");
        line.push_str(&one_line(title));
    }
    line
}

/// What the transcript has shown of an item.
#[derive(Debug, Default)]
struct Shown {
    /// How many bytes of its streaming text.
    len: usize,
    status: Option<ItemStatus>,
}

/// A Thread log as text that only ever grows: each call to [`update`](Self::update) returns
/// what an item adds to it.
#[derive(Debug, Default)]
pub(super) struct Transcript {
    shown: HashMap<ItemId, Shown>,
    /// The item whose text ends the transcript so far.
    last: Option<ItemId>,
    mid_line: bool,
}

impl Transcript {
    /// What to print for `item`, new or changed. Nothing if it adds nothing to show.
    pub fn update(&mut self, item: &Item) -> String {
        let mut out = String::new();
        match &item.kind {
            ItemKind::TurnStarted { .. } | ItemKind::ContextUsage { .. } => {}
            ItemKind::TurnFinished { outcome } => {
                self.once(&mut out, item, &format!("turn: {}", outcome_name(*outcome)));
            }
            ItemKind::UserMessage {
                text,
                withdrawn,
                sender,
                ..
            } => {
                let label = match sender {
                    None => "user",
                    Some(MessageSender::Stead { .. }) => "stead",
                };
                self.stream(&mut out, item, label, text);
                // A message arrives whole, so its line ends now.
                out.push_str(self.finish());
                let status = withdrawn.then_some(ItemStatus::Stopped);
                let shown = self.shown.entry(item.id.clone()).or_default();
                if status.is_some() && shown.status.replace(ItemStatus::Stopped) != status {
                    self.line(
                        &mut out,
                        &item.id,
                        "withdrawn: the agent never read that message",
                    );
                    out.push_str(self.finish());
                }
            }
            ItemKind::AssistantMessage { text } => {
                self.stream(&mut out, item, "assistant", text);
            }
            ItemKind::Reasoning { text } => self.stream(&mut out, item, "reasoning", text),
            ItemKind::ToolCall {
                title,
                output,
                status,
                ..
            } => self.tool_call(&mut out, item, title, output, *status),
            ItemKind::ApprovalRequest { title, .. } => {
                self.once(&mut out, item, &format!("approval: {}", one_line(title)));
            }
            ItemKind::Question { prompts, .. } => {
                let first = prompts
                    .first()
                    .map(|prompt| one_line(&prompt.text))
                    .unwrap_or_default();
                self.once(&mut out, item, &format!("question: {first}"));
            }
            ItemKind::Plan { .. } => {
                self.once(&mut out, item, "plan");
            }
            ItemKind::TodoList { .. } => {
                self.once(&mut out, item, "todos");
            }
            ItemKind::SubagentStarted {
                description,
                status,
                ..
            } => {
                let shown = self.shown.entry(item.id.clone()).or_default();
                if shown.status.replace(*status) != Some(*status) {
                    let status = status_name(*status);
                    let heading = format!("subagent: {} ({status})", one_line(description));
                    self.line(&mut out, &item.id, &heading);
                    out.push_str(self.finish());
                }
            }
            ItemKind::Notice { level, text } => {
                self.once(
                    &mut out,
                    item,
                    &format!("notice ({}): {}", wire_name(level), one_line(text)),
                );
            }
            ItemKind::Unknown { name, .. } => {
                self.once(&mut out, item, &format!("unknown: {}", one_line(name)));
            }
            kind => self.once(&mut out, item, &format!("item: {}", kind_name(kind))),
        }
        out
    }

    /// The newline that ends the last line, if it needs one.
    pub fn finish(&mut self) -> &'static str {
        if std::mem::take(&mut self.mid_line) {
            "\n"
        } else {
            ""
        }
    }

    /// A line of its own, the first time the item is seen.
    fn once(&mut self, out: &mut String, item: &Item, line: &str) {
        if self.shown.contains_key(&item.id) {
            return;
        }
        self.shown.insert(item.id.clone(), Shown::default());
        self.line(out, &item.id, line);
        out.push_str(self.finish());
    }

    /// Text that may still be streaming in, after its label.
    fn stream(&mut self, out: &mut String, item: &Item, label: &str, text: &str) {
        let text = printable(text);
        let shown = self.shown.get(&item.id).map(|shown| shown.len);
        let added = text.get(shown.unwrap_or(0)..).unwrap_or_default();
        if added.is_empty() {
            return;
        }
        if shown.is_none() {
            self.line(out, &item.id, &format!("{label}: "));
        } else if self.last.as_ref() != Some(&item.id) {
            self.line(out, &item.id, &format!("{label} (continued): "));
        }
        self.body(out, added);
        self.shown.entry(item.id.clone()).or_default().len = text.len();
    }

    /// A tool call: a heading each time its status changes, then its output.
    fn tool_call(
        &mut self,
        out: &mut String,
        item: &Item,
        title: &str,
        output: &str,
        status: ItemStatus,
    ) {
        let output = printable(output);
        let shown = self.shown.entry(item.id.clone()).or_default();
        let new_status = shown.status.replace(status) != Some(status);
        let from = std::mem::replace(&mut shown.len, output.len());
        let added = output.get(from..).unwrap_or_default();
        let heading = |status: &str| format!("tool: {} ({status})", one_line(title));
        let status = status_name(status);
        if from == 0 && new_status {
            self.line(out, &item.id, &heading(&status));
            out.push_str(self.finish());
        }
        if !added.is_empty() {
            if self.last.as_ref() != Some(&item.id) {
                self.line(out, &item.id, &heading("continued"));
                out.push_str(self.finish());
            }
            self.body(out, added);
        }
        if from != 0 && new_status {
            self.line(out, &item.id, &heading(&status));
            out.push_str(self.finish());
        }
    }

    /// Starts a new line with `text`, which belongs to `item`.
    fn line(&mut self, out: &mut String, item: &ItemId, text: &str) {
        out.push_str(self.finish());
        out.push_str(text);
        self.mid_line = true;
        self.last = Some(item.clone());
    }

    /// Appends an item's text, indenting every line after the heading's.
    fn body(&mut self, out: &mut String, text: &str) {
        for line in text.split_inclusive('\n') {
            if !self.mid_line && line != "\n" {
                out.push_str("  ");
            }
            out.push_str(line);
            self.mid_line = !line.ends_with('\n');
        }
    }
}
