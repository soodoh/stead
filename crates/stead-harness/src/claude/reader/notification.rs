//! The notes Claude Code writes when something in the background ends.
//!
//! Older versions store them in a record that looks like the user's. When several had queued up,
//! they joined them into one, together with what the user had typed meanwhile.
//!
//! A record's version is not always the one that wrote it. Many versions put their own on the
//! records that `--fork-session` copies, so a version says only that the writer was no newer.

use serde_json::Value;

use crate::capabilities::HarnessVersion;
use crate::tool_output::output_text;

/// The first version that stores each note in a record of its own.
const APART: HarnessVersion = HarnessVersion::new(2, 1, 14);

/// The first version that says so in plain text when the user stops every Subagent.
const STOPS: HarnessVersion = HarnessVersion::new(2, 1, 53);

/// The first version whose results and summaries have `&`, `<` and `>` escaped.
const ESCAPED: HarnessVersion = HarnessVersion::new(2, 1, 90);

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

/// How what can follow a note, up to the end of the record, begins.
const ENDINGS: [&str; 4] = [
    "Last output:\n",
    "The remote Ultraplan session did not produce a plan",
    "The remote review produced the following findings:",
    "Remote review did not produce output",
];

/// How the other texts begin that Claude Code tells Claude and that can lack an origin.
const REMARKS: [&str; 2] = [
    "<system-reminder>\nStop hook blocking error from command ",
    "Ultraplan completed. Call ExitPlanMode now.",
];

/// How the text begins and ends that says that the user stopped the only Subagent.
const ONE_STOPPED: [(&str, &str); 2] = [
    ("Background agent \"", "\" was killed by the user."),
    ("Background agent \"", "\" was stopped by the user."),
];

/// How the text goes on after the number of Subagents that the user stopped. Newer versions can
/// park them instead, so that a message sets them to work again.
const SOME_STOPPED: [&str; 6] = [
    " background agents were killed by the user: \"",
    " background agents were stopped by the user: \"",
    " background agent was interrupted by the user and parked: \"",
    " background agents were interrupted by the user and parked: \"",
    " background task was stopped by the user: \"",
    " background tasks were stopped by the user: \"",
];

/// How such a text can end.
const SOME_STOPPED_ENDINGS: [&str; 2] = [
    "\".",
    "\". Progress is preserved; resume an agent by sending it a message.",
];

/// What Claude Code told Claude.
pub(super) enum Note<'a> {
    /// Something in the background ended.
    Ended(Notification<'a>),
    /// The user stopped Subagents.
    Stopped(Stopped<'a>),
}

/// The text that says which Subagents the user stopped at once. They get no notification.
pub(super) struct Stopped<'a>(&'a str);

impl<'a> Stopped<'a> {
    fn parse(text: &'a str) -> Option<Self> {
        let is_one = ONE_STOPPED
            .iter()
            .any(|(start, end)| text.starts_with(start) && text.ends_with(end));
        let counted = text.trim_start_matches(|digit: char| digit.is_ascii_digit());
        let is_some = counted.len() < text.len()
            && SOME_STOPPED.iter().any(|start| counted.starts_with(start))
            && SOME_STOPPED_ENDINGS.iter().any(|end| text.ends_with(end));
        (is_one || is_some).then_some(Self(text))
    }

    /// Whether the Subagent with this description is one of them.
    pub(super) fn names(&self, description: &str) -> bool {
        self.0.contains(&format!("\"{description}\""))
    }
}

/// A note in a tag, which tells how something ended.
pub(super) struct Notification<'a> {
    /// Without the tag around it.
    text: &'a str,
    /// Whether its result and summary can be escaped.
    escaped: bool,
}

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

    pub(super) fn summary(&self) -> Option<String> {
        self.field("summary")
            .map(|summary| self.as_written(summary))
    }

    /// What the Subagent answered.
    pub(super) fn result(&self) -> Option<String> {
        let (_, result) = self.text.split_once(RESULT)?;
        // The answer can quote the closing tag.
        let (result, _) = result.rsplit_once("</result>")?;
        let result = result.trim();
        (!result.is_empty()).then(|| self.as_written(result))
    }

    fn as_written(&self, text: &str) -> String {
        // A copied note can be from before the version of its record. Escaping leaves neither.
        if !self.escaped || text.contains(['<', '>']) {
            return text.to_owned();
        }
        // `&` comes last, so that an entity in the text itself stays one.
        text.replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&amp;", "&")
    }

    fn field(&self, tag: &str) -> Option<&'a str> {
        // The result comes after the fields and can quote any of them.
        let fields = self
            .text
            .split_once(RESULT)
            .map_or(self.text, |(fields, _)| fields);
        let (_, rest) = fields.split_once(&format!("<{tag}>"))?;
        let (value, _) = rest.split_once(&format!("</{tag}>"))?;
        Some(value.trim())
    }
}

const RESULT: &str = "\n<result>";

/// How the version that a record names stored notes. A record that names none counts as a new
/// one's.
pub(super) struct Format {
    version: Option<HarnessVersion>,
}

impl Format {
    pub(super) fn of(record: &Value) -> Self {
        let version = record["version"].as_str();
        Self {
            version: version.and_then(|version| HarnessVersion::parse(version).ok()),
        }
    }

    fn is_before(&self, version: &HarnessVersion) -> bool {
        self.version.as_ref().is_some_and(|own| own < version)
    }

    /// The notes in the content of a record that is known to hold only them.
    pub(super) fn notes<'a>(&self, content: &'a Value) -> Vec<Note<'a>> {
        self.split(content).0
    }

    /// Takes the notes out of the content of a record that doesn't say whose it is. Returns them
    /// and what the user said, or `None` when they said nothing.
    ///
    /// Content that is all Claude Code's is taken for its own, whatever the version. Up to
    /// 2.1.109, a session driven over the SDK stored its notes that way, and a Fork made by a
    /// later version can hold a copy. Only from about 2.1.170 on does a record of the user's say
    /// that it is, so an older one in which they pasted a note and nothing else is taken for a
    /// note too.
    ///
    /// From 2.1.14 on, a note with other text beside it is one that the user quotes. A copy of a
    /// record in which an older version joined the two reads that way as well.
    pub(super) fn take<'a>(&self, content: &'a Value) -> (Vec<Note<'a>>, Option<Value>) {
        let text = output_text(content);
        if REMARKS.iter().any(|start| text.starts_with(start)) {
            return (Vec::new(), None);
        }
        let (notes, left) = self.split(content);
        if notes.is_empty() || self.is_before(&APART) {
            return (notes, left);
        }
        // Someone who quotes a note says something about it.
        let is_note = left.is_none_or(|left| {
            let left = output_text(&left);
            ENDINGS.iter().any(|ending| left.starts_with(ending))
        });
        if is_note {
            (notes, None)
        } else {
            (Vec::new(), Some(content.clone()))
        }
    }

    /// Splits a message's content, which is a string or an array of blocks, into the notes in it
    /// and the content that is left, or `None` when nothing is.
    fn split<'a>(&self, content: &'a Value) -> (Vec<Note<'a>>, Option<Value>) {
        match content {
            Value::String(text) => {
                let (notes, left) = self.split_text(text);
                (notes, left.map(Value::String))
            }
            Value::Array(blocks) => {
                let mut notes = Vec::new();
                let mut left = Vec::new();
                for block in blocks {
                    let mut block_left = block.clone();
                    if let Some(text) = block["text"].as_str() {
                        let (found, text_left) = self.split_text(text);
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

    /// The notes in `text`, and the text around them, if any.
    fn split_text<'a>(&self, text: &'a str) -> (Vec<Note<'a>>, Option<String>) {
        if !self.is_before(&STOPS)
            && let Some(stopped) = Stopped::parse(text)
        {
            return (vec![Note::Stopped(stopped)], None);
        }
        let mut notes = Vec::new();
        let mut around = Vec::new();
        let mut rest = text;
        while let Some((before, note, after)) = next(rest) {
            around.push(before);
            notes.push(Note::Ended(Notification {
                text: note,
                escaped: !self.is_before(&ESCAPED),
            }));
            rest = without_pointer(after);
        }
        if notes.is_empty() {
            return (notes, Some(text.to_owned()));
        }
        around.push(rest);
        let around: Vec<&str> = around
            .into_iter()
            .map(|part| part.trim_matches('\n'))
            .filter(|part| !part.trim().is_empty())
            .collect();
        let left = (!around.is_empty()).then(|| around.join("\n"));
        (notes, left)
    }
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
    // An unescaped result can quote whole notes, so the tags are counted. One that quotes a tag
    // alone at the start of a line throws the count off, and the note ends too early or too late.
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
