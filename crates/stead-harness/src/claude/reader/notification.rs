//! The notes Claude Code writes when something in the background ends.
//!
//! Each is in a record that says it holds only notes. Claude can join several into one record.

use serde_json::Value;

/// The tag around a note.
const OPEN: &str = "<task-notification>";
const CLOSE: &str = "</task-notification>";

/// What Claude Code told Claude.
pub(super) enum Note<'a> {
    /// Something in the background ended.
    Ended(Notification<'a>),
    /// The user stopped Subagents.
    Stopped(Stopped<'a>),
}

/// The notes in the content of a record that holds only them, which is a string or an array of
/// blocks. What is around the tags only says where to find more.
pub(super) fn notes(content: &Value) -> Vec<Note<'_>> {
    let texts: Vec<&str> = match content {
        Value::String(text) => vec![text],
        Value::Array(blocks) => blocks.iter().filter_map(|it| it["text"].as_str()).collect(),
        _ => Vec::new(),
    };
    texts.into_iter().flat_map(notes_in).collect()
}

fn notes_in(text: &str) -> Vec<Note<'_>> {
    // The text inside a note is escaped, so it can't hold a tag.
    let notes: Vec<Note<'_>> = text
        .split(OPEN)
        .skip(1)
        .filter_map(|rest| rest.split_once(CLOSE))
        .map(|(text, _)| Note::Ended(Notification(text)))
        .collect();
    if notes.is_empty() {
        return Stopped::parse(text)
            .map(Note::Stopped)
            .into_iter()
            .collect();
    }
    notes
}

/// The sentences that say which Subagents the user stopped at once, or parked so that a message
/// sets them to work again. They name each by its description, and none gets a notification.
///
/// Claude Code 2.1.346 and 2.1.347 write them for stopped ones, such as
/// `2 background agents were stopped by the user: "A", "B".`. Newer ones still can for parked ones.
pub(super) struct Stopped<'a>(&'a str);

impl<'a> Stopped<'a> {
    fn parse(text: &'a str) -> Option<Self> {
        let starts = text.starts_with("Background agent \"")
            || text.starts_with(|first: char| first.is_ascii_digit());
        let stops = [" stopped by the user", " interrupted by the user"]
            .iter()
            .any(|how| text.contains(how));
        (starts && stops).then_some(Self(text))
    }

    /// Whether the Subagent with this description is one of them.
    pub(super) fn names(&self, description: &str) -> bool {
        self.0.contains(&format!("\"{description}\""))
    }
}

/// A note in a tag, which tells how something ended. This is the text in the tag.
pub(super) struct Notification<'a>(&'a str);

impl<'a> Notification<'a> {
    /// The tool call that started what ended. A Subagent that went on with a message that had
    /// waited for it names none.
    pub(super) fn call(&self) -> Option<&'a str> {
        self.field("tool-use-id")
    }

    /// The id of what ended, which is the Subagent's if it was one.
    pub(super) fn task(&self) -> Option<&'a str> {
        self.field("task-id")
    }

    pub(super) fn status(&self) -> Option<&'a str> {
        self.field("status")
    }

    pub(super) fn summary(&self) -> Option<String> {
        self.field("summary").map(as_written)
    }

    /// What the Subagent answered.
    pub(super) fn result(&self) -> Option<String> {
        let result = self.field("result").map(as_written);
        result.filter(|result| !result.is_empty())
    }

    fn field(&self, tag: &str) -> Option<&'a str> {
        let (_, rest) = self.0.split_once(&format!("<{tag}>"))?;
        let (value, _) = rest.split_once(&format!("</{tag}>"))?;
        Some(value.trim())
    }
}

/// Undoes the escaping of a note's summary and result.
fn as_written(text: &str) -> String {
    // `&` comes last, so that an entity in the text itself stays one.
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}
