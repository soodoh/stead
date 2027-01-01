//! Tool calls, by what sort of tool they use.

use std::borrow::Cow;

use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use serde_json::Value;
use similar::{Algorithm, DiffOp, capture_diff_slices, group_diff_ops};
use stead_protocol::thread_log::{Item, ItemKind, ItemStatus, ToolAttachment, ToolKind};
use unicode_width::UnicodeWidthStr;

use super::attachment;
use super::folding::has_ended;
use super::gutter;
use super::motion::Pulse;
use super::rows::{Piece, Row, cut, cut_address, in_full, marked, plain, wrapped};
use crate::text::{counted, exact, one_line, truncate, truncate_start};

/// How many lines of an edit show once the call is open, which are its first, unless find went to
/// the call.
const EDIT_LINES: usize = 40;

/// How many lines of its output show then, which are its last, unless the settings say more.
const OPENED_OUTPUT_LINES: usize = 40;

/// How many lines of each text an edit compares, since a longer one takes too long.
const COMPARED_LINES: usize = 400;

// What the tools of the Harnesses call a command, a path, what they look for or fetch, the text
// that an edit replaces, the text that it writes, and a patch. `stead-harness` has recorded sessions
// or readers with only some of these names. The others, such as `file_text` and OpenCode's
// `oldString`, are assumed. A name that no Harness uses does no harm: the input then shows as it is.
const COMMAND: &[&str] = &["command", "cmd", "CommandLine"];
const PATH: &[&str] = &["file_path", "path", "notebook_path", "filePath", "Path"];
const SOUGHT: &[&str] = &["pattern", "query"];
const FETCHED: &[&str] = &["url", "uri"];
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

impl<'a> Call<'a> {
    /// The call that an item is, or that it asks about.
    pub(super) fn of(item: &'a Item) -> Option<Self> {
        match &item.kind {
            ItemKind::ToolCall {
                tool_name,
                tool_kind,
                input,
                title,
                ..
            }
            | ItemKind::ApprovalRequest {
                tool_name,
                tool_kind,
                input,
                title,
                ..
            } => Some(Self {
                tool_name,
                tool_kind: *tool_kind,
                input,
                title,
            }),
            _ => None,
        }
    }
}

/// The mark of work that has got this far.
pub(super) fn status_mark(status: ItemStatus, pulse: Pulse) -> Span<'static> {
    let (mark, color) = match status {
        ItemStatus::Pending => ("○", Color::Yellow),
        ItemStatus::InProgress => (pulse.spinner(), Color::Yellow),
        ItemStatus::Completed => ("✓", Color::Green),
        ItemStatus::Failed => ("✗", Color::Red),
        ItemStatus::Stopped => ("■", Color::Yellow),
    };
    gutter(mark).fg(color)
}

/// How much of a tool call shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Detail {
    /// One row that says what it does.
    Row,
    /// The last lines of its output too, at most this many.
    Output(usize),
    /// The whole command, what it changes, and its output with more lines if the settings have more.
    /// With `usize::MAX` nothing of the changes or the output is left out or cut short, which is for
    /// a call that find went to.
    Open(usize),
}

/// The rows of a tool call in the conversation, `width` columns after the gutter.
pub(super) fn tool_call(
    call: Call<'_>,
    output: &str,
    attachments: &[ToolAttachment],
    status: ItemStatus,
    detail: Detail,
    pulse: Pulse,
    width: usize,
) -> Vec<Row> {
    let changes = call.changes();
    let mut summary = call.summary_with(&changes, width);
    let in_full_lines = detail == Detail::Open(usize::MAX);
    if status == ItemStatus::InProgress && !in_full_lines {
        summary = pulse.shimmer(summary);
    }
    let mut rows = vec![summary];
    let output = output.trim_end();
    let mark = status_mark(status, pulse);
    let output_lines = match detail {
        Detail::Row => return marked(mark, rows),
        Detail::Output(lines) => lines,
        Detail::Open(lines) => {
            let command = call.command();
            if let Some(command) = command.filter(|_| call.tool_kind == ToolKind::Command) {
                rows = in_full_command(&command, width);
            }
            // Without a limit on the output, there is none on the edit either.
            let limit = if lines == usize::MAX {
                usize::MAX
            } else {
                EDIT_LINES
            };
            let hidden = changes.iter().skip(limit);
            let hidden = hidden.filter(|it| it.sign != Sign::NoNewline).count();
            // What is said about the last line that shows has room too.
            let shown = if hidden > 0 { limit } else { changes.len() };
            let shown = changes.iter().take(shown);
            let shown = shown.flat_map(|change| {
                let width = width.saturating_sub(2);
                if in_full_lines {
                    change.wrapped(width)
                } else {
                    vec![change.row(width)]
                }
            });
            let shown = shown.chain(more(hidden, "more"));
            rows.extend(shown.map(beside_rail));
            let is_done = has_ended(status);
            if output.trim_start().is_empty()
                && changes.is_empty()
                && attachments.is_empty()
                && is_done
            {
                let nothing = cut("No output", Style::new().dim(), width.saturating_sub(2));
                rows.push(beside_rail(nothing.label()));
            }
            lines.max(OPENED_OUTPUT_LINES)
        }
    };
    if output_lines > 0 && !output.trim_start().is_empty() {
        let lines: Vec<&str> = output.rsplit('\n').take(output_lines).collect();
        let hidden = output.matches('\n').count() + 1 - lines.len();
        rows.extend(more(hidden, "earlier").map(beside_rail));
        let lines = lines.into_iter().rev().flat_map(|line| {
            let (style, width) = (Style::new().dim(), width.saturating_sub(2));
            if in_full_lines {
                plain(line, style, width.max(1))
            } else {
                vec![cut(line, style, width)]
            }
        });
        rows.extend(lines.map(beside_rail));
    }
    if output_lines > 0 && !attachments.is_empty() {
        let room = width.saturating_sub(2);
        let images = attachments
            .iter()
            .enumerate()
            .map(|(index, attachment)| attachment::tool_row(attachment, index + 1, room));
        rows.extend(images.map(beside_rail));
    }
    marked(mark, rows)
}

/// The whole of a command, after a prompt.
fn in_full_command(command: &str, width: usize) -> Vec<Row> {
    let prompt = Piece::new("$ ", Style::new().dim());
    let command = Piece::exact(command.trim_end_matches([' ', '\n']), Style::new());
    wrapped(&[prompt, command], width)
}

/// What a run of calls did, such as "Read 4 files, ran 2 commands".
pub(super) fn summary_of(calls: &[Call<'_>]) -> String {
    /// What calls are counted together as, and what they are about if only different ones count.
    fn sort(call: Call<'_>) -> (Sort, Option<String>) {
        match call.tool_kind {
            ToolKind::Command => (Sort::Command, None),
            ToolKind::Edit => (Sort::Edit, text_in(call.input, PATH)),
            ToolKind::Read => match text_in(call.input, FETCHED) {
                Some(address) if text_in(call.input, PATH).is_none() => {
                    (Sort::Fetch, Some(address))
                }
                _ => (Sort::Read, text_in(call.input, PATH)),
            },
            ToolKind::Search => (Sort::Search, None),
            ToolKind::Mcp => (Sort::Mcp, None),
            ToolKind::Other => (Sort::Other, None),
        }
    }
    let mut sorts: Vec<(Sort, Vec<Option<String>>)> = Vec::new();
    for call in calls {
        let (sort, about) = sort(*call);
        let at = sorts.iter().position(|(it, _)| *it == sort);
        let at = at.unwrap_or_else(|| {
            sorts.push((sort, Vec::new()));
            sorts.len() - 1
        });
        let ones = &mut sorts[at].1;
        if about.is_none() || !ones.contains(&about) {
            ones.push(about);
        }
    }
    let parts = sorts.iter().map(|(sort, ones)| {
        let count = ones.len();
        match sort {
            Sort::Command => format!("ran {}", counted(count, "command")),
            Sort::Edit => format!("edited {}", counted(count, "file")),
            Sort::Read => format!("read {}", counted(count, "file")),
            Sort::Fetch => format!("fetched {}", counted(count, "page")),
            Sort::Search if count == 1 => "searched once".to_owned(),
            Sort::Search => format!("searched {}", counted(count, "time")),
            Sort::Mcp => format!("called {}", counted(count, "MCP tool")),
            Sort::Other => format!("used {}", counted(count, "other tool")),
        }
    });
    let summary = parts.collect::<Vec<_>>().join(", ");
    let mut letters = summary.chars();
    let first = letters.next().map(|first| first.to_ascii_uppercase());
    first.into_iter().chain(letters).collect()
}

/// What [`summary_of`] counts together.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Sort {
    Command,
    Edit,
    Read,
    Fetch,
    Search,
    Mcp,
    Other,
}

/// The line down the side of what belongs to a call.
pub(super) fn rail() -> Span<'static> {
    "│ ".dim()
}

/// `row` after the line down its side.
pub(super) fn beside_rail(row: Row) -> Row {
    row.framed().after(rail())
}

/// Says how many lines don't show, if any don't.
pub(super) fn more(hidden: usize, which: &str) -> Option<Row> {
    let lines = if hidden == 1 { "line" } else { "lines" };
    (hidden > 0).then(|| Line::from(format!("… {hidden} {which} {lines}").dim()).into())
}

impl Call<'_> {
    /// The call on one row.
    pub(super) fn summary(self, width: usize) -> Row {
        self.summary_with(&self.changes(), width)
    }

    /// The call in plain text: the command it runs or else what its row says, and the lines of
    /// an edit.
    pub(super) fn in_words(self) -> String {
        let command = self.command();
        let command = command.filter(|_| self.tool_kind == ToolKind::Command);
        let head = command.map_or_else(
            || {
                let row = self.summary(usize::MAX);
                row.line.spans.iter().map(|span| &*span.content).collect()
            },
            |command| command.trim().to_owned(),
        );
        let changes = self.changes().into_iter();
        let changes = changes.map(|change| format!("{}{}", change.look().0, change.text));
        let lines = std::iter::once(head).chain(changes);
        lines.collect::<Vec<_>>().join("\n")
    }

    /// The call on one row, where `changes` are those of an edit.
    fn summary_with(self, changes: &[Change], width: usize) -> Row {
        let title = one_line(self.title.trim());
        match self.tool_kind {
            ToolKind::Command => match self.command() {
                Some(command) => {
                    let prompt = "$ ".dim();
                    let room = width.saturating_sub(prompt.width());
                    let row = cut(&exact(command.trim()), Style::new(), room);
                    row.after(prompt).all_said()
                }
                None => self.named(&self.about_unknown(&title), width),
            },
            ToolKind::Edit => {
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
                let room = width.saturating_sub(used);
                let row = match text_in(self.input, PATH) {
                    Some(path) => at_path("Edit", &path, room),
                    // The changes say what it is about.
                    None if !changes.is_empty() && self.is_name(&title) => self.named("", room),
                    None => self.titled("Edit", &title, room),
                };
                counts.into_iter().fold(row, Row::then)
            }
            ToolKind::Read => match (text_in(self.input, PATH), text_in(self.input, FETCHED)) {
                (Some(path), _) => at_path("Read", &path, width),
                (None, Some(fetched)) => labelled("Read", &fetched, true, width),
                (None, None) => self.titled("Read", &title, width),
            },
            // A Harness may name a search after where it looks, but what it looks for says more.
            ToolKind::Search => match text_in(self.input, SOUGHT) {
                Some(sought) => labelled("Search", &sought, true, width),
                None => self.titled("Search", &title, width),
            },
            ToolKind::Mcp | ToolKind::Other => {
                let about = if self.is_name(&title) { "" } else { &title };
                self.named(about, width)
            }
        }
    }

    /// Whether a title says no more than the tool's name.
    fn is_name(self, title: &str) -> bool {
        title.is_empty() || title == self.tool_name
    }

    /// The title after a verb, unless it starts with the verb already. If the title says nothing,
    /// it is the tool's name and its input.
    fn titled(self, verb: &str, title: &str, width: usize) -> Row {
        let first_word = title.split(' ').next().unwrap_or_default();
        if self.is_name(title) {
            self.named(&self.about_unknown(title), width)
        } else if first_word.eq_ignore_ascii_case(verb) {
            cut(title, Style::new(), width)
        } else {
            labelled(verb, title, self.is_given(title), width)
        }
    }

    /// The tool's name, and what the call is about.
    fn named(self, about: &str, width: usize) -> Row {
        let name = truncate(&one_line(&self.name()), width);
        // Two spaces go between the two.
        let room = width.saturating_sub(name.width() + 2);
        let row = Row::from(Line::from(name)).all_said();
        if about.is_empty() || room == 0 {
            return row;
        }
        let cut = if self.is_given(about) {
            cut_address
        } else {
            cut
        };
        row.then("  ".into())
            .beside(cut(about, Style::new().dim(), room))
            .all_said()
    }

    /// Whether `text` is the whole of a field that has what the call fetches or looks for. The call
    /// was given that rather than saying something in it, so a web address there has its
    /// punctuation in it.
    fn is_given(self, text: &str) -> bool {
        FETCHED.iter().chain(SOUGHT).any(|name| {
            let field = self.input.get(name).and_then(Value::as_str);
            field.is_some_and(|field| field.trim() == text)
        })
    }

    /// What a call is about whose input has no field that is known to say so: its title, or else
    /// every field. A key press, such as `C-c`, can be all there is in one.
    fn about_unknown(self, title: &str) -> String {
        if !self.is_name(title) {
            return title.to_owned();
        }
        let about = match self.input {
            Value::Null => String::new(),
            Value::Object(input) => {
                let fields = input.iter().map(|(name, value)| (name, shown(value)));
                let fields = fields.filter(|(_, value)| !value.is_empty());
                let fields = fields.map(|(name, value)| format!("{name}: {value}"));
                fields.collect::<Vec<_>>().join("  ")
            }
            value => shown(value),
        };
        exact(&about)
    }

    /// What the tool is called, for one of an MCP server's with the server.
    fn name(self) -> String {
        let mcp = (self.tool_kind == ToolKind::Mcp).then(|| mcp_tool(self.tool_name, self.input));
        match mcp.flatten() {
            Some((server, tool)) => format!("{server} · {tool}"),
            None => self.tool_name.to_owned(),
        }
    }

    /// The command it runs. A tool that takes nothing else, such as Codex's `exec`, can have it as
    /// its whole input.
    fn command(self) -> Option<String> {
        let whole = self.input.as_str().map(str::to_owned);
        let command = whole.or_else(|| text_in(self.input, COMMAND));
        command.filter(|command| !command.trim().is_empty())
    }

    /// The lines that an edit changes. No other tool has any.
    fn changes(self) -> Vec<Change> {
        match self.tool_kind {
            ToolKind::Edit => self.edit().changes,
            _ => Vec::new(),
        }
    }

    /// Everything the call would do, for the user to decide on. No field of its input is left out,
    /// and neither is anything in one: what a terminal can't show has a stand-in.
    pub(super) fn detail(self, width: usize) -> Vec<Row> {
        let title = self.title.trim();
        let bold = Style::new().bold();
        let command = self.command();
        let command = command.filter(|_| self.tool_kind == ToolKind::Command);
        let edit = (self.tool_kind == ToolKind::Edit).then(|| self.edit());
        let edit = edit.filter(|edit| !edit.changes.is_empty());
        // A string can be a whole command or patch. Then the rows have all of it.
        let is_whole = self.input.is_string() && (command.is_some() || edit.is_some());
        // What the rows say already, so that no field has to repeat it.
        let mut told: Vec<&str> = Vec::new();
        let mut rows = Vec::new();
        if let Some(command) = command {
            if !command.starts_with(title) {
                rows.extend(given_in_full(title, self.is_given(title), bold, width));
            }
            rows.extend(in_full_command(&command, width));
            told.extend(field_in(self.input, COMMAND));
        } else if let Some(edit) = edit {
            let path = text_in(self.input, PATH);
            if path.as_deref() != Some(title) && !title.is_empty() {
                let is_given = self.is_given(title);
                rows.extend(given_in_full(title, is_given, Style::new(), width));
            }
            let path = path.map(|path| in_full(&path, bold, width));
            rows.extend(path.into_iter().flatten());
            rows.extend(edit.changes.iter().flat_map(|it| it.rows(width)));
            told.extend(field_in(self.input, PATH));
            told.extend(edit.told);
        } else {
            let name = self.name();
            if !name.is_empty() {
                rows.extend(in_full(&name, bold, width));
            }
            if !self.is_name(title) {
                let is_given = self.is_given(title);
                let style = if name.is_empty() { bold } else { Style::new() };
                rows.extend(given_in_full(title, is_given, style, width));
            }
        }
        match self.input {
            Value::Null => {}
            Value::Object(input) => {
                for (name, value) in input {
                    // The title shows, but for one that is only the tool's name.
                    let is_title = !self.is_name(title) && value.as_str() == Some(title);
                    if !told.contains(&name.as_str()) && !is_title {
                        rows.extend(field(name, value, width));
                    }
                }
            }
            _ if is_whole => {}
            value => rows.extend(in_full(&shown(value), Style::new(), width)),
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
            // One that also says something else, such as to replace every match, shows as it is, and
            // so does one that changes nothing.
            let fields = input.as_object().map(serde_json::Map::len);
            if fields != Some(edit.told.len()) || edit.changes.is_empty() {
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

/// The text in a field. A command can be a list of its words, which a shell would read as the same
/// ones again.
fn text_of(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Array(words) => {
            let words = words.iter().map(|word| word.as_str().map(quoted));
            Some(words.collect::<Option<Vec<_>>>()?.join(" "))
        }
        _ => None,
    }
}

/// `word` as a shell reads it as one word.
fn quoted(word: &str) -> Cow<'_, str> {
    let is_plain = |c: char| c.is_alphanumeric() || "_@%+=:,./-".contains(c);
    if !word.is_empty() && word.chars().all(is_plain) {
        return word.into();
    }
    format!("'{}'", word.replace('\'', "'\\''")).into()
}

/// What a call is about, after a verb. If the call was given it, all of it can be one web address.
fn labelled(verb: &str, about: &str, is_given: bool, width: usize) -> Row {
    let verb = format!("{verb} ").dim();
    let room = width.saturating_sub(verb.width());
    let cut = if is_given { cut_address } else { cut };
    cut(&exact(about), Style::new(), room)
        .after(verb)
        .all_said()
}

/// The same for a file.
fn at_path(verb: &str, path: &str, width: usize) -> Row {
    let verb = format!("{verb} ").dim();
    let room = width.saturating_sub(verb.width());
    let path = truncate_start(&one_line(&exact(path)), room);
    Row::from(Line::from(path)).after(verb).all_said()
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
    let piece = piece_of(FETCHED.contains(&name) || SOUGHT.contains(&name));
    let name = Piece::exact(&format!("{name}: "), Style::new().dim());
    wrapped(&[name, piece(&shown(value), Style::new())], width)
}

/// How to show all of a text, which the call was given or which says something about it.
fn piece_of(is_given: bool) -> fn(&str, Style) -> Piece {
    if is_given {
        Piece::address
    } else {
        Piece::exact
    }
}

/// All of `text` as rows, like [`piece_of`] shows it.
fn given_in_full(text: &str, is_given: bool, style: Style, width: usize) -> Vec<Row> {
    wrapped(&[piece_of(is_given)(text, style)], width)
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
    /// It isn't a line either, but says that no newline ends the one before it.
    NoNewline,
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
            Sign::Place | Sign::NoNewline => ("", Style::new().dim()),
        }
    }

    /// It on one row.
    fn row(&self, width: usize) -> Row {
        let (mark, style) = self.look();
        let text = self.text.replace('\t', "  ");
        let mark = Span::styled(mark, style);
        cut(&text, style, width.saturating_sub(mark.width())).after(mark)
    }

    /// It on as many rows as it takes, with what a terminal can show of it.
    fn wrapped(&self, width: usize) -> Vec<Row> {
        let (mark, style) = self.look();
        let room = width.saturating_sub(mark.width()).max(1);
        let rows = plain(&self.text, style, room);
        let after = |row: Row| row.after(Span::styled(mark, style));
        rows.into_iter().map(after).collect()
    }

    /// All of it.
    fn rows(&self, width: usize) -> Vec<Row> {
        let (mark, style) = self.look();
        let rows = in_full(&self.text, style, width.saturating_sub(mark.width()).max(1));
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
    // In a hunk, a line that starts with `---` takes away one that starts with `--`. The format with
    // `*** Add File` has no other headers, and doesn't always say where a hunk starts.
    let mut in_hunk = false;
    for line in lines(patch.trim_matches('\n')) {
        let starts = |starts: &[&str]| starts.iter().any(|start| line.starts_with(start));
        if matches!(line, "*** Begin Patch" | "*** End Patch") {
            continue;
        }
        let is_file = starts(&["***", "diff ", "index "]) || !in_hunk && starts(&["---", "+++"]);
        let is_hunk = starts(&["@@"]);
        if is_file || is_hunk {
            in_hunk = is_hunk || line.starts_with("***");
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

/// The lines of `text`. Unlike [`str::lines`], it leaves a carriage return in the line it ends.
fn lines(text: &str) -> impl Iterator<Item = &str> {
    text.split_terminator('\n')
}

/// What is different between two texts, with a line around it. If only one of them has a last line
/// that no newline ends, that is a difference too.
fn compared(old: &str, new: &str) -> Vec<Change> {
    let is_open = |text: &str| !text.is_empty() && !text.ends_with('\n');
    let differ = is_open(old) != is_open(new);
    // Each line, and whether to say that it has no newline.
    let lines_of = |text| -> Vec<(&str, bool)> {
        let mut lines: Vec<_> = lines(text).map(|line| (line, false)).collect();
        if let Some((_, says_so)) = lines.last_mut() {
            *says_so = differ && is_open(text);
        }
        lines
    };
    let (old, new) = (lines_of(old), lines_of(new));
    let all = |sign, lines: &[(&str, bool)]| -> Vec<Change> {
        let changes = lines.iter().flat_map(|(line, says_so)| {
            let note = says_so.then(|| Change::new(Sign::NoNewline, "\\ No newline at the end"));
            std::iter::once(Change::new(sign, line)).chain(note)
        });
        changes.collect()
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

#[cfg(test)]
mod tests {
    use serde_json::json;
    use stead_protocol::thread_log::{ItemStatus, ToolKind};

    use super::{Call, Detail, Row, tool_call};
    use crate::render::motion::STILL_PULSE;

    #[test]
    fn what_a_tool_is_given_links_as_a_whole() {
        let links = |rows: &[Row]| -> Vec<String> {
            let links = rows.iter().flat_map(|row| &row.links);
            links.map(|link| link.url().to_owned()).collect()
        };
        let url = "https://a.dev/東京（区）";
        let fetch = json!({ "url": url });
        // Codex's web search opens a page or looks for something.
        let opened = json!({ "type": "open_page", "url": url });
        let sought = json!({ "type": "search", "query": url });
        let edit = json!({ "url": url, "old_string": "a", "new_string": "b" });
        // A title can be the address, or say something else.
        let calls = [
            ("WebFetch", ToolKind::Read, &fetch, url),
            ("WebFetch", ToolKind::Read, &fetch, "Fetch the page"),
            ("web_search", ToolKind::Search, &opened, url),
            ("web_search", ToolKind::Search, &sought, url),
            ("web_search", ToolKind::Search, &sought, "Search the web"),
            ("browser_open", ToolKind::Other, &fetch, url),
            ("edit_page", ToolKind::Edit, &edit, url),
        ];
        for (tool_name, tool_kind, input, title) in calls {
            let call = Call {
                tool_name,
                tool_kind,
                input,
                title,
            };
            let row = tool_call(
                call,
                "",
                &[],
                ItemStatus::Completed,
                Detail::Row,
                STILL_PULSE,
                60,
            );
            assert_eq!(links(&row), [url], "{tool_name} {title}");
            assert_eq!(links(&call.detail(60)), [url], "{tool_name} {title}");
        }
        // Text that a tool returns is text like any other.
        let call = Call {
            tool_name: "WebFetch",
            tool_kind: ToolKind::Read,
            input: &fetch,
            title: url,
        };
        let said = "https://a.dev/x，然后继续";
        let rows = tool_call(
            call,
            said,
            &[],
            ItemStatus::Completed,
            Detail::Output(1),
            STILL_PULSE,
            60,
        );
        assert_eq!(links(&rows), [url, "https://a.dev/x"]);
    }
}
