//! Plain-text output: Thread lines and the transcript of a Thread log. There is no colour,
//! and no control character of the content's reaches the terminal.

use std::collections::HashMap;

use serde_json::Value;
use stead_protocol::thread::Thread;
use stead_protocol::thread_log::{
    InterruptReason, Item, ItemId, ItemKind, ItemStatus, TurnOutcome,
};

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

/// How a Turn ended, in words.
pub(super) fn outcome_name(outcome: TurnOutcome) -> &'static str {
    match outcome {
        TurnOutcome::Completed => "completed",
        TurnOutcome::Failed => "failed",
        TurnOutcome::Interrupted { reason } => match reason {
            InterruptReason::User => "interrupted (user)",
            InterruptReason::SteadyRestart => "interrupted (Steady restarted)",
            InterruptReason::HolderLost => "interrupted (holder lost)",
        },
    }
}

/// The name a unit variant has on the wire.
fn wire_name(value: &impl serde::Serialize) -> String {
    match serde_json::to_value(value) {
        Ok(Value::String(name)) => name,
        _ => "unknown".to_owned(),
    }
}

/// `text` without terminal escape sequences and control characters, newlines and tabs
/// apart. A sequence that hasn't finished is left out, so the result for a text that is
/// still streaming only ever grows.
fn printable(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.next() {
                // A control sequence ends at its final byte.
                Some('[') => {
                    chars.find(|c| ('@'..='~').contains(c));
                }
                // A string, such as a window title, ends at BEL or ESC \.
                Some(']' | 'P' | '^' | '_') => {
                    if chars.find(|c| matches!(c, '\u{7}' | '\u{1b}')) == Some('\u{1b}') {
                        chars.next();
                    }
                }
                Some(' '..='/') => {
                    chars.find(|c| ('0'..='~').contains(c));
                }
                _ => {}
            },
            '\n' | '\t' => out.push(c),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

fn one_line(text: &str) -> String {
    printable(text).replace(['\n', '\t'], " ")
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
            ItemKind::TurnStarted => {}
            ItemKind::TurnFinished { outcome } => {
                self.once(&mut out, item, &format!("turn: {}", outcome_name(*outcome)));
            }
            ItemKind::UserMessage { text, .. } => {
                self.stream(&mut out, item, "user", text);
                // A message arrives whole, so its line ends now.
                out.push_str(self.finish());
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
            ItemKind::Unknown { name, .. } => {
                self.once(&mut out, item, &format!("unknown: {}", one_line(name)));
            }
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
        let heading = |status: String| format!("tool: {} ({status})", one_line(title));
        if from == 0 && new_status {
            self.line(
                out,
                &item.id,
                &heading(wire_name(&status).replace('_', " ")),
            );
            out.push_str(self.finish());
        }
        if !added.is_empty() {
            if self.last.as_ref() != Some(&item.id) {
                self.line(out, &item.id, &heading("continued".to_owned()));
                out.push_str(self.finish());
            }
            self.body(out, added);
        }
        if from != 0 && new_status {
            self.line(
                out,
                &item.id,
                &heading(wire_name(&status).replace('_', " ")),
            );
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
