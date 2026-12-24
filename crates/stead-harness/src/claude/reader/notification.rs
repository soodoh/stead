//! The notes Claude Code writes when something in the background ends.
//!
//! Older versions store them in a record that looks like the user's. When several had queued up,
//! they joined them into one, together with what the user had typed meanwhile.

use serde_json::Value;

/// The tag around a note: for anything in the background, or in Claude Code 2.0.60 to 2.0.76, for
/// a Subagent and for a command.
const TAGS: [&str; 3] = [
    "task-notification",
    "agent-notification",
    "bash-notification",
];

/// How the line that can follow a note begins.
const POINTERS: [&str; 2] = [
    "Read the output file to retrieve the result: ",
    "Full transcript available at: ",
];

/// One note, without the tag around it.
pub(super) struct Notification<'a>(&'a str);

impl<'a> Notification<'a> {
    /// The tool call that started what ended. Older versions don't name it.
    pub(super) fn call(&self) -> Option<&'a str> {
        self.field("tool-use-id")
    }

    /// The id of what ended, which is the Subagent's if it was one. A command that has a tag of
    /// its own for it gives none.
    pub(super) fn task(&self) -> Option<&'a str> {
        self.field("task-id").or_else(|| self.field("agent-id"))
    }

    pub(super) fn status(&self) -> Option<&'a str> {
        self.field("status")
    }

    pub(super) fn summary(&self) -> Option<&'a str> {
        self.field("summary")
    }

    /// What the Subagent answered.
    pub(super) fn result(&self) -> Option<&'a str> {
        let (_, result) = self.0.split_once(RESULT)?;
        // The answer can quote the closing tag.
        let (result, _) = result.rsplit_once("</result>")?;
        Some(result.trim()).filter(|result| !result.is_empty())
    }

    fn field(&self, tag: &str) -> Option<&'a str> {
        // The result comes after the fields and can quote any of them.
        let fields = self
            .0
            .split_once(RESULT)
            .map_or(self.0, |(fields, _)| fields);
        let (_, rest) = fields.split_once(&format!("<{tag}>"))?;
        let (value, _) = rest.split_once(&format!("</{tag}>"))?;
        Some(value.trim())
    }
}

const RESULT: &str = "\n<result>";

/// Takes the notes out of a message's content, which is a string or an array of blocks. Returns
/// them and the content that is left, or `None` when nothing is.
pub(super) fn take(content: &Value) -> (Vec<Notification<'_>>, Option<Value>) {
    match content {
        Value::String(text) => {
            let (notes, left) = split(text);
            (notes, left.map(Value::String))
        }
        Value::Array(blocks) => {
            let mut notes = Vec::new();
            let mut left = Vec::new();
            for block in blocks {
                let mut block_left = block.clone();
                if let Some(text) = block["text"].as_str() {
                    let (found, text_left) = split(text);
                    notes.extend(found);
                    let Some(text_left) = text_left else {
                        continue;
                    };
                    block_left["text"] = Value::String(text_left);
                }
                left.push(block_left);
            }
            let left = (notes.is_empty() || !left.is_empty()).then_some(Value::Array(left));
            (notes, left)
        }
        _ => (Vec::new(), Some(content.clone())),
    }
}

/// The notes in `text`, and what the user typed around them, if anything.
fn split(text: &str) -> (Vec<Notification<'_>>, Option<String>) {
    let mut notes = Vec::new();
    let mut typed = Vec::new();
    let mut rest = text;
    while let Some((before, note, after)) = next(rest) {
        typed.push(before);
        notes.push(Notification(note));
        rest = without_pointer(after);
    }
    if notes.is_empty() {
        return (notes, Some(text.to_owned()));
    }
    typed.push(rest);
    let typed: Vec<&str> = typed
        .into_iter()
        .map(|part| part.trim_matches('\n'))
        .filter(|part| !part.trim().is_empty())
        .collect();
    let left = (!typed.is_empty()).then(|| typed.join("\n"));
    (notes, left)
}

/// The text before the first note, the note, and the text after it.
fn next(text: &str) -> Option<(&str, &str, &str)> {
    let mut place = 0;
    let mut lines = text.split_inclusive('\n').map(|line| {
        let start = place;
        place += line.len();
        (start, line)
    });
    let (start, open, close) = lines.find_map(|(start, line)| {
        TAGS.iter()
            .map(|tag| (start, format!("<{tag}>"), format!("</{tag}>")))
            .find(|(_, open, _)| line.starts_with(open))
    })?;
    // A result can quote whole notes. If it quotes a tag alone, the last closing one ends it.
    let mut depth = 1;
    let mut end = None;
    for (place, line) in lines {
        if line.starts_with(&open) {
            depth += 1;
        } else if line.starts_with(&close) {
            depth -= 1;
            end = Some(place);
            if depth == 0 {
                break;
            }
        }
    }
    let end = end?;
    Some((
        &text[..start],
        &text[start + open.len()..end],
        &text[end + close.len()..],
    ))
}

/// Drops the line that says where to find more, if `after` begins with one.
fn without_pointer(after: &str) -> &str {
    let line = after.trim_start_matches('\n');
    if POINTERS.iter().any(|pointer| line.starts_with(pointer)) {
        line.split_once('\n').map_or("", |(_, rest)| rest)
    } else {
        after
    }
}
