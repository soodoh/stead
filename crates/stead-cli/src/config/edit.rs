//! Changes single settings in the text of a `config.toml`, and leaves the rest of it alone.
//!
//! `toml_edit` says where things are and how to write new ones. The changes are made to the text
//! itself, because `toml_edit` would write the dotted keys of one table next to each other, away
//! from the comments they were below.

use std::ops::Range;

use toml_edit::{Document, Item, Key, Table, TableLike, Value};

use super::{ConfigError, EditError};

/// One change to a `config.toml`.
#[derive(Clone, Debug)]
pub struct Edit {
    path: Vec<String>,
    /// Without one, the setting goes.
    value: Option<Value>,
}

impl Edit {
    /// Sets the setting at `path`, such as `["usage", "show"]`. Its table is made if it's missing.
    pub fn set(path: impl IntoIterator<Item = impl Into<String>>, value: impl Into<Value>) -> Self {
        Self {
            path: path.into_iter().map(Into::into).collect(),
            value: Some(value.into()),
        }
    }

    /// Takes the setting or table at `path` out of the file, so that it has its default again.
    /// Comments on lines of their own stay, unless they are inside an inline table.
    pub fn remove(path: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            path: path.into_iter().map(Into::into).collect(),
            value: None,
        }
    }
}

/// `text` with `edits` made to it.
pub(super) fn apply(text: &str, edits: &[Edit]) -> Result<String, EditError> {
    // `toml_edit` doesn't count this where it says where things are.
    let (mark, text) = match text.strip_prefix('\u{feff}') {
        Some(text) => ("\u{feff}", text),
        None => ("", text),
    };
    let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut new = text.to_owned();
    for edit in edits.iter().filter(|edit| !edit.path.is_empty()) {
        new = match &edit.value {
            Some(value) => {
                let value = value.clone().decorated("", "").to_string();
                set(&new, &edit.path, &value, newline)?
            }
            None => remove(&new, &edit.path)?,
        };
    }
    Ok(format!("{mark}{new}"))
}

fn parse(text: &str) -> Result<Document<&str>, EditError> {
    Document::parse(text).map_err(|error| EditError::Refused(ConfigError::toml(text, error.into())))
}

/// `text` with `value` at `path`.
fn set(text: &str, path: &[String], value: &str, newline: &str) -> Result<String, EditError> {
    let document = parse(text)?;
    let mut item = document.as_item();
    // The innermost header or pair of braces around the setting, and how much of `path` it covers.
    let (mut outer, mut covered) = (item, 0);
    for (depth, name) in path.iter().enumerate() {
        let table = item
            .as_table_like()
            .ok_or_else(|| EditError::NotATable(path[..depth].join(".")))?;
        if !table.is_dotted() {
            (outer, covered) = (item, depth);
        }
        let Some(next) = table.get(name) else {
            let line = format!("{} = {value}", dotted(&path[covered..]));
            let last = values_in(table).last().map(|it| it.end);
            if let Some(braces) = outer.as_inline_table().and_then(|it| it.span()) {
                return Ok(add_in_braces(text, &braces, last, &line));
            }
            if let Some(last) = last
                && (table.is_dotted() || depth + 1 == path.len())
            {
                return Ok(add_line(text, end_of_line(text, last), &line, newline));
            }
            // From here on, nothing below the header or at the top of the file is a value.
            let (name, tables) = path.split_last().expect("it has this name");
            if tables.is_empty() {
                return Ok(add_at_top(text, &line, newline));
            }
            let header = item.as_table().filter(|it| !it.is_implicit());
            return Ok(match header.and_then(Table::span) {
                Some(header) if depth + 1 == path.len() => {
                    add_line(text, below_header(text, header.end), &line, newline)
                }
                _ => {
                    let above = if text.is_empty() { "" } else { newline };
                    let header = format!("{above}[{}]", dotted(tables));
                    let text = add_line(text, text.len(), &header, newline);
                    let line = format!("{} = {value}", dotted(std::slice::from_ref(name)));
                    add_line(&text, text.len(), &line, newline)
                }
            });
        };
        item = next;
    }
    match item.span() {
        // The comment behind it is about the setting, so it stays.
        Some(old) if item.is_value() && !is_dotted(item) => Ok(replaced(text, old, value)),
        _ => set(&remove(text, path)?, path, value, newline),
    }
}

/// `text` without what is at `path`.
fn remove(text: &str, path: &[String]) -> Result<String, EditError> {
    let document = parse(text)?;
    let mut item = document.as_item();
    let mut braces = None;
    for name in path {
        if item.is_inline_table() && !is_dotted(item) {
            braces = Some(item);
        }
        let Some(next) = item.as_table_like().and_then(|table| table.get(name)) else {
            return Ok(text.to_owned());
        };
        item = next;
    }

    if let Some(braces) = braces
        && let (Some(around), Some(table)) = (braces.span(), braces.as_table_like())
    {
        let Some(value) = values_of(item).into_iter().next() else {
            return Ok(text.to_owned());
        };
        let before = values_in(table)
            .into_iter()
            .take_while(|it| it.start < value.start)
            .last();
        let range = match before {
            Some(before) => before.end..value.end,
            None => around.start + 1..after_comma(text, value.end),
        };
        // A table of dotted keys has more than one value.
        return remove(&replaced(text, range, ""), path);
    }

    // Outside inline tables, a setting and a header each have their lines to themselves. Without
    // those lines, everything around them is exactly as it was.
    let mut spans = Vec::new();
    collect_spans(item, &mut spans);
    let mut rest = String::new();
    let mut kept_from = 0;
    spans.sort_by_key(|span| span.start);
    for span in spans {
        let start = text[..span.start].rfind('\n').map_or(0, |at| at + 1);
        rest.push_str(&text[kept_from..start]);
        kept_from = end_of_line(text, span.end);
    }
    Ok(rest + &text[kept_from..])
}

/// Where the values and headers of `item` are.
fn collect_spans(item: &Item, spans: &mut Vec<Range<usize>>) {
    let mut of_table = |table: &Table| {
        if !table.is_implicit() && !table.is_dotted() {
            spans.extend(table.span());
        }
        for (_, item) in table {
            collect_spans(item, spans);
        }
    };
    match item {
        Item::None => {}
        Item::Value(value) => spans.extend(value.span()),
        Item::Table(table) => of_table(table),
        Item::ArrayOfTables(tables) => tables.iter().for_each(of_table),
    }
}

/// Where the values are that `table` has under its own header or in its own braces, from the first
/// to the last.
fn values_in(table: &dyn TableLike) -> Vec<Range<usize>> {
    let mut values: Vec<_> = table.iter().flat_map(|(_, item)| values_of(item)).collect();
    values.sort_by_key(|value| value.start);
    values
}

/// Where `item` is, or where its values are if dotted keys made it.
fn values_of(item: &Item) -> Vec<Range<usize>> {
    match item.as_table_like() {
        Some(table) if table.is_dotted() => values_in(table),
        _ if item.is_value() => item.span().into_iter().collect(),
        _ => Vec::new(),
    }
}

fn is_dotted(item: &Item) -> bool {
    item.as_table_like().is_some_and(TableLike::is_dotted)
}

/// `path` as TOML writes it.
fn dotted(path: &[String]) -> String {
    let names: Vec<String> = path
        .iter()
        .map(|name| Key::new(name).display_repr().into_owned())
        .collect();
    names.join(".")
}

fn replaced(text: &str, range: Range<usize>, new: &str) -> String {
    format!("{}{new}{}", &text[..range.start], &text[range.end..])
}

/// Where the line that `at` is on ends, with its line ending.
fn end_of_line(text: &str, at: usize) -> usize {
    text[at..].find('\n').map_or(text.len(), |end| at + end + 1)
}

/// `text` with `line` at `at`, where a line starts or the file ends.
fn add_line(text: &str, at: usize, line: &str, newline: &str) -> String {
    let (above, below) = text.split_at(at);
    let end = if above.is_empty() || above.ends_with('\n') {
        ""
    } else {
        newline
    };
    format!("{above}{end}{line}{newline}{below}")
}

/// `text`, which has only comments and headers, with `line` below the comments about the file as
/// a whole. Those are the ones at its top with an empty line below them, or all of it if there is
/// nothing else.
fn add_at_top(text: &str, line: &str, newline: &str) -> String {
    let mut length = 0;
    let mut about_the_file = 0;
    for line in text.split_inclusive('\n') {
        let content = line.trim();
        if content.starts_with('[') {
            break;
        }
        length += line.len();
        if content.is_empty() || length == text.len() {
            about_the_file = length;
        }
    }
    let below = if about_the_file == text.len() {
        ""
    } else {
        newline
    };
    add_line(text, about_the_file, &format!("{line}{below}"), newline)
}

/// Where a first setting goes below the header that ends at `header`: under the comments there,
/// unless they belong to what comes next.
fn below_header(text: &str, header: usize) -> usize {
    let start = end_of_line(text, header);
    let comments: usize = text[start..]
        .split_inclusive('\n')
        .take_while(|line| line.trim_start().starts_with('#'))
        .map(str::len)
        .sum();
    let next = text[start + comments..].lines().next();
    match next {
        Some(next) if !next.trim().is_empty() => start,
        _ => start + comments,
    }
}

/// `text` with `setting` added to the inline table at `braces`, behind the value that ends at
/// `last` if there is one.
fn add_in_braces(text: &str, braces: &Range<usize>, last: Option<usize>, setting: &str) -> String {
    let (at, new) = match last {
        Some(last) => (last, format!(", {setting}")),
        None => {
            let at = braces.start + 1;
            let end = if text[at..].starts_with('}') { " " } else { "" };
            (at, format!(" {setting}{end}"))
        }
    };
    replaced(text, at..at, &new)
}

/// Where the comma behind the value that ends at `end` ends, or `end` if it has none.
fn after_comma(text: &str, end: usize) -> usize {
    let mut rest = text[end..].trim_start();
    while rest.starts_with('#') {
        rest = rest[end_of_line(rest, 0)..].trim_start();
    }
    match rest.strip_prefix(',') {
        Some(rest) => text.len() - rest.len(),
        None => end,
    }
}
