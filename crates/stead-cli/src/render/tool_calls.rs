//! Tool calls, by what sort of tool they use.

use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use serde_json::Value;
use similar::{Algorithm, DiffOp, capture_diff_slices, group_diff_ops};
use stead_protocol::thread_log::{ItemStatus, ToolKind};
use unicode_width::UnicodeWidthStr;

use super::gutter;
use super::rows::{Piece, Row, cut, plain, wrapped};
use crate::text::{one_line, truncate, truncate_start};

/// How many lines of a call's output show, which are its last.
const OUTPUT_LINES: usize = 5;

/// How many lines of an edit show, which are its first.
const EDIT_LINES: usize = 8;

/// How many lines of each text an edit compares, since a longer one takes too long.
const COMPARED_LINES: usize = 400;

// What the tools of the Harnesses call a command, a path, the text that an edit replaces, the text
// that it writes, and a patch. The names are those in the recorded sessions of `stead-harness`, and
// those of OpenCode's own tools.
const COMMAND: &[&str] = &["command", "cmd", "CommandLine"];
const PATH: &[&str] = &["file_path", "path", "notebook_path", "filePath", "Path"];
const OLD: &[&str] = &[
    "old_string",
    "old_str",
    "oldText",
    "old_text",
    "oldString",
    "Target",
];
const NEW: &[&str] = &[
    "new_string",
    "new_str",
    "newText",
    "new_text",
    "newString",
    "Replacement",
    "content",
    "file_text",
    "new_source",
];
const PATCH: &[&str] = &["patch", "input", "diff", "patchText"];

/// What a tool is called with.
#[derive(Clone, Copy)]
pub(super) struct Call<'a> {
    pub(super) tool_name: &'a str,
    pub(super) tool_kind: ToolKind,
    pub(super) input: &'a Value,
    pub(super) title: &'a str,
}

/// The mark of work that has got this far.
pub(super) fn status_mark(status: ItemStatus) -> Span<'static> {
    let (mark, color) = match status {
        ItemStatus::Pending => ("○", Color::Yellow),
        ItemStatus::InProgress => ("●", Color::Yellow),
        ItemStatus::Completed => ("✓", Color::Green),
        ItemStatus::Failed => ("✗", Color::Red),
    };
    gutter(mark).fg(color)
}

/// The rows of a tool call in the conversation, `width` columns after the gutter.
pub(super) fn tool_call(
    call: Call<'_>,
    output: &str,
    status: ItemStatus,
    width: usize,
) -> Vec<Row> {
    let mut rows = vec![call.summary(width).after(status_mark(status))];
    if call.tool_kind == ToolKind::Edit {
        let changes = call.edit().changes;
        let hidden = changes.len().saturating_sub(EDIT_LINES);
        let shown = changes.iter().take(EDIT_LINES);
        rows.extend(shown.map(|change| change.row(width.saturating_sub(2)).after(rail())));
        rows.extend(more(hidden, "more").map(|row| row.after(rail())));
    }
    let shows_output = match call.tool_kind {
        ToolKind::Command => true,
        ToolKind::Read | ToolKind::Search | ToolKind::Edit => status == ItemStatus::Failed,
        ToolKind::Mcp | ToolKind::Other => status != ItemStatus::Completed,
    };
    let output = output.trim_end();
    if shows_output && !output.trim_start().is_empty() {
        let lines: Vec<&str> = output.rsplit('\n').take(OUTPUT_LINES).collect();
        let hidden = output.matches('\n').count() + 1 - lines.len();
        rows.extend(more(hidden, "earlier").map(|row| row.after(rail())));
        rows.extend(lines.into_iter().rev().map(|line| {
            let line = cut(line, Style::new().dim(), width.saturating_sub(2));
            line.after(rail())
        }));
    }
    rows
}

/// The line down the side of what belongs to a call.
fn rail() -> Span<'static> {
    Span::raw(format!("{}│ ", gutter("").content)).dim()
}

/// Says how many lines don't show, if any don't.
fn more(hidden: usize, which: &str) -> Option<Row> {
    let lines = if hidden == 1 { "line" } else { "lines" };
    (hidden > 0).then(|| Line::from(format!("… {hidden} {which} {lines}").dim()).into())
}

impl Call<'_> {
    /// The call on one row.
    pub(super) fn summary(self, width: usize) -> Row {
        let title = one_line(self.title.trim());
        match self.tool_kind {
            ToolKind::Command => {
                let command = self.command().unwrap_or(title);
                let prompt = "$ ".dim();
                let room = width.saturating_sub(prompt.width());
                cut(command.trim(), Style::new(), room).after(prompt)
            }
            ToolKind::Edit => {
                let changes = self.edit().changes;
                let count = |sign| changes.iter().filter(|it| it.sign == sign).count();
                let counts = [
                    (Sign::Added, "+", Color::Green),
                    (Sign::Removed, "−", Color::Red),
                ];
                let counts: Vec<Span<'_>> = counts
                    .into_iter()
                    .filter(|(sign, ..)| count(*sign) > 0)
                    .map(|(sign, mark, color)| format!(" {mark}{}", count(sign)).fg(color))
                    .collect();
                let used: usize = counts.iter().map(Span::width).sum();
                let row = self.about("Edit", &title, width.saturating_sub(used));
                counts.into_iter().fold(row, Row::then)
            }
            ToolKind::Read => self.about("Read", &title, width),
            ToolKind::Search => self.about("Search", &title, width),
            ToolKind::Mcp | ToolKind::Other => {
                let name = truncate(&self.name(), width);
                // Two spaces go between the name and what the call is about.
                let room = width.saturating_sub(name.width() + 2);
                let row = Row::from(Line::from(name));
                if title.is_empty() || title == self.tool_name || room == 0 {
                    return row;
                }
                row.then("  ".into())
                    .beside(cut(&title, Style::new().dim(), room))
            }
        }
    }

    /// What was done to what, such as a file. A title that says both already stays as it is.
    fn about(self, verb: &str, title: &str, width: usize) -> Row {
        let path = text_in(self.input, PATH).map(|path| one_line(&path));
        // Harnesses give a search the path as well, but what it looks for says more.
        let path = path.filter(|_| self.tool_kind != ToolKind::Search);
        let first_word = title.split(' ').next().unwrap_or_default();
        if path.is_none() && (title.is_empty() || title == self.tool_name) {
            return cut(self.tool_name, Style::new(), width);
        }
        if path.is_none() && first_word.to_lowercase().starts_with(&verb.to_lowercase()) {
            return cut(title, Style::new(), width);
        }
        let verb = format!("{verb} ").dim();
        let room = width.saturating_sub(verb.width());
        match path {
            Some(path) => Row::from(Line::from(truncate_start(&path, room))),
            None => cut(title, Style::new(), room),
        }
        .after(verb)
    }

    /// What the tool is called, for one of an MCP server's with the server.
    fn name(self) -> String {
        let mcp = (self.tool_kind == ToolKind::Mcp).then(|| mcp_tool(self.tool_name, self.input));
        match mcp.flatten() {
            Some((server, tool)) => one_line(&format!("{server} · {tool}")),
            None => one_line(self.tool_name),
        }
    }

    fn command(self) -> Option<String> {
        text_in(self.input, COMMAND).filter(|command| !command.trim().is_empty())
    }

    /// Everything the call would do, for the user to decide on. No field of its input is left out.
    pub(super) fn detail(self, width: usize) -> Vec<Row> {
        let title = self.title.trim();
        let bold = Style::new().bold();
        let command = self.command();
        let command = command.filter(|_| self.tool_kind == ToolKind::Command);
        let edit = (self.tool_kind == ToolKind::Edit).then(|| self.edit());
        let edit = edit.filter(|edit| !edit.changes.is_empty());
        let is_edit = edit.is_some();
        // What the rows say already, so that no field has to repeat it.
        let mut told: Vec<&str> = Vec::new();
        let mut rows = Vec::new();
        if let Some(command) = command {
            if !command.starts_with(title) {
                rows.extend(plain(title, bold, width));
            }
            let prompt = Piece::new("$ ", Style::new().dim());
            let command = Piece::new(command.trim_end(), Style::new());
            rows.extend(wrapped(&[prompt, command], width));
            told.extend(field_in(self.input, COMMAND));
        } else if let Some(edit) = edit {
            let path = text_in(self.input, PATH);
            if path.as_deref() != Some(title) && !title.is_empty() {
                rows.extend(plain(title, Style::new(), width));
            }
            let path = path.map(|path| plain(&path, bold, width));
            rows.extend(path.into_iter().flatten());
            rows.extend(edit.changes.iter().flat_map(|it| it.rows(width)));
            told.extend(field_in(self.input, PATH));
            told.extend(edit.told);
        } else {
            rows.extend(plain(&self.name(), bold, width));
            if !title.is_empty() && title != self.tool_name {
                rows.extend(plain(title, Style::new(), width));
            }
        }
        match self.input {
            Value::Null => {}
            // An edit's whole input can be its patch.
            Value::String(_) if is_edit => {}
            Value::Object(input) => {
                for (name, value) in input {
                    let is_title = value.as_str().is_some_and(|text| text.trim() == title);
                    if !told.contains(&name.as_str()) && !is_title {
                        rows.extend(field(name, value, width));
                    }
                }
            }
            value => rows.extend(plain(&shown(value), Style::new(), width)),
        }
        rows
    }

    /// What an edit changes, as far as its input says.
    fn edit(self) -> Edit {
        if let Some(patch) = self.input.as_str() {
            return Edit {
                changes: patched(patch),
                told: Vec::new(),
            };
        }
        if let Some(patch) = text_in(self.input, PATCH).filter(|text| is_patch(text)) {
            return Edit {
                changes: patched(&patch),
                told: field_in(self.input, PATCH).into_iter().collect(),
            };
        }
        let Some(edits) = self.input.get("edits").and_then(Value::as_array) else {
            return Edit::replacing(self.input);
        };
        let mut whole = Edit {
            changes: Vec::new(),
            told: vec!["edits"],
        };
        for input in edits {
            let edit = Edit::replacing(input);
            // One that also says something else, such as to replace every match, shows as it is.
            if input.as_object().map(serde_json::Map::len) != Some(edit.told.len()) {
                whole.told.clear();
            }
            if !whole.changes.is_empty() && !edit.changes.is_empty() {
                whole.changes.push(Change::skipped());
            }
            whole.changes.extend(edit.changes);
        }
        whole
    }
}

/// What an edit changes.
struct Edit {
    changes: Vec<Change>,
    /// The fields of its input that say nothing but these changes.
    told: Vec<&'static str>,
}

impl Edit {
    /// The edit that replaces the old text in `input` with the new one.
    fn replacing(input: &Value) -> Self {
        let text = |names| text_in(input, names).unwrap_or_default();
        let fields = [field_in(input, OLD), field_in(input, NEW)];
        Self {
            changes: compared(&text(OLD), &text(NEW)),
            told: fields.into_iter().flatten().collect(),
        }
    }
}

/// The text of the first of these fields that `input` has one in.
fn text_in(input: &Value, names: &[&str]) -> Option<String> {
    names.iter().find_map(|name| text_of(input.get(name)?))
}

/// The name of that field.
fn field_in(input: &Value, names: &[&'static str]) -> Option<&'static str> {
    let has_text = |name: &&&str| input.get(name).and_then(text_of).is_some();
    names.iter().find(has_text).copied()
}

/// The text in a field. A command can be a list of its words.
fn text_of(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Array(words) => {
            let words: Option<Vec<&str>> = words.iter().map(Value::as_str).collect();
            Some(words?.join(" "))
        }
        _ => None,
    }
}

/// The server and the tool of an MCP call.
fn mcp_tool<'a>(name: &'a str, input: &'a Value) -> Option<(&'a str, &'a str)> {
    let named = name
        .strip_prefix("mcp__")
        .and_then(|it| it.split_once("__"));
    named.or_else(|| {
        let field = |name| input.get(name).and_then(Value::as_str);
        Some((field("ServerName")?, field("ToolName")?))
    })
}

/// A field of a tool's input, after its name.
fn field(name: &str, value: &Value, width: usize) -> Vec<Row> {
    let name = Piece::new(&format!("{name}: "), Style::new().dim());
    wrapped(&[name, Piece::new(&shown(value), Style::new())], width)
}

fn shown(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        value => value.to_string(),
    }
}

/// What an edit does to a line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sign {
    Added,
    Removed,
    Kept,
    /// It isn't a line of the file, but says where the ones after it are.
    Place,
}

/// A line of an edit.
#[derive(Debug, PartialEq, Eq)]
struct Change {
    sign: Sign,
    text: String,
}

impl Change {
    fn new(sign: Sign, text: &str) -> Self {
        Self {
            sign,
            text: text.to_owned(),
        }
    }

    /// Stands for lines in between that stay as they are.
    fn skipped() -> Self {
        Self::new(Sign::Place, "⋮")
    }

    fn look(&self) -> (&'static str, Style) {
        match self.sign {
            Sign::Added => ("+ ", Style::new().fg(Color::Green)),
            Sign::Removed => ("- ", Style::new().fg(Color::Red)),
            Sign::Kept => ("  ", Style::new().dim()),
            Sign::Place => ("", Style::new().dim()),
        }
    }

    /// It on one row.
    fn row(&self, width: usize) -> Row {
        let (mark, style) = self.look();
        let text = self.text.replace('\t', "  ");
        let mark = Span::styled(mark, style);
        cut(&text, style, width.saturating_sub(mark.width())).after(mark)
    }

    /// All of it.
    fn rows(&self, width: usize) -> Vec<Row> {
        let (mark, style) = self.look();
        let rows = plain(&self.text, style, width.saturating_sub(mark.width()).max(1));
        let after = |row: Row| row.after(Span::styled(mark, style));
        rows.into_iter().map(after).collect()
    }
}

fn is_patch(text: &str) -> bool {
    ["*** Begin Patch", "--- ", "diff ", "@@ "]
        .iter()
        .any(|start| text.trim_start().starts_with(start))
}

/// The lines of a patch.
fn patched(patch: &str) -> Vec<Change> {
    let mut changes = Vec::new();
    // In a hunk, a line that starts with `---` takes away one that starts with `--`.
    let mut in_hunk = false;
    for line in patch.trim().lines() {
        let starts = |starts: &[&str]| starts.iter().any(|start| line.starts_with(start));
        if matches!(line, "*** Begin Patch" | "*** End Patch") {
            continue;
        }
        let is_file = starts(&["***", "diff ", "index "]) || !in_hunk && starts(&["---", "+++"]);
        let is_hunk = starts(&["@@"]);
        if is_file || is_hunk {
            in_hunk = is_hunk;
            changes.push(Change::new(Sign::Place, line));
            continue;
        }
        let sign = match line.chars().next() {
            Some('+') => Sign::Added,
            Some('-') => Sign::Removed,
            Some(' ') => Sign::Kept,
            _ => {
                changes.push(Change::new(Sign::Kept, line));
                continue;
            }
        };
        changes.push(Change::new(sign, &line[1..]));
    }
    changes
}

/// What is different between two texts, with a line around it.
fn compared(old: &str, new: &str) -> Vec<Change> {
    let (old, new): (Vec<&str>, Vec<&str>) = (old.lines().collect(), new.lines().collect());
    let all = |sign, lines: &[&str]| -> Vec<Change> {
        lines.iter().map(|line| Change::new(sign, line)).collect()
    };
    if old.len().max(new.len()) > COMPARED_LINES || old.is_empty() || new.is_empty() {
        let mut changes = all(Sign::Removed, &old);
        changes.extend(all(Sign::Added, &new));
        return changes;
    }
    let mut changes = Vec::new();
    let ops = capture_diff_slices(Algorithm::Myers, &old, &new);
    for group in group_diff_ops(ops, 1) {
        if !changes.is_empty() {
            changes.push(Change::skipped());
        }
        for op in group {
            if let DiffOp::Equal { .. } = op {
                changes.extend(all(Sign::Kept, &new[op.new_range()]));
            } else {
                changes.extend(all(Sign::Removed, &old[op.old_range()]));
                changes.extend(all(Sign::Added, &new[op.new_range()]));
            }
        }
    }
    changes
}
