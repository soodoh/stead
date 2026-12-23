//! Changes single settings in the text of a `config.toml`, and leaves the rest of it alone.

use std::ops::Range;

use toml_edit::{Document, DocumentMut, Item, Table, TableLike, Value};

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
    if let Err(error) = Document::parse(text) {
        return Err(EditError::Refused(ConfigError::toml(text, error.into())));
    }
    // `toml_edit` drops the first of these and turns the second into `\n`.
    let (mark, body) = match text.strip_prefix('\u{feff}') {
        Some(body) => ("\u{feff}", body),
        None => ("", text),
    };
    let mut new = body.replace("\r\n", "\n");
    for edit in edits {
        let Some((name, tables)) = edit.path.split_last() else {
            continue;
        };
        new = match &edit.value {
            Some(value) => set(&new, tables, name, value)?,
            None => remove(&new, &edit.path),
        };
    }
    if body.contains("\r\n") {
        new = new.replace('\n', "\r\n");
    }
    Ok(format!("{mark}{new}"))
}

fn parse(text: &str) -> Document<&str> {
    Document::parse(text).expect("it was TOML before, and still is")
}

fn set(text: &str, tables: &[String], name: &str, value: &Value) -> Result<String, EditError> {
    let mut document = parse(text).into_mut();
    let addition = || {
        let mut addition = DocumentMut::new();
        let table = table_for(addition.as_table_mut(), tables).expect("it has no values yet");
        table.insert(name, Item::Value(value.clone()));
        addition.to_string()
    };

    // New lines go in as text, because `toml_edit` would put them above comments that belong to
    // what was there before.
    if tables.is_empty()
        && !document
            .iter()
            .any(|(_, item)| is_in_the_table_itself(item))
    {
        let (header, rest) = text.split_at(header_length(text));
        let above = if header.is_empty() || header.ends_with('\n') {
            ""
        } else {
            "\n"
        };
        let below = if rest.is_empty() { "" } else { "\n" };
        return Ok(format!("{header}{above}{}{below}{rest}", addition()));
    }
    if needs_header(document.as_table(), tables) {
        let above = match text {
            "" => "",
            text if text.ends_with('\n') => "\n",
            _ => "\n\n",
        };
        return Ok(format!("{text}{above}{}", addition()));
    }

    let table = table_for(document.as_table_mut(), tables)?;
    let mut value = value.clone();
    match table.get_mut(name) {
        Some(Item::Value(old)) => {
            // The comment behind it is part of this.
            *value.decor_mut() = old.decor().clone();
            *old = value;
        }
        Some(item) => *item = Item::Value(value),
        None => {
            table.insert(name, Item::Value(value));
        }
    }
    Ok(document.to_string())
}

/// Whether `item` is on the lines below its table's header, rather than under a header of its own.
fn is_in_the_table_itself(item: &Item) -> bool {
    item.is_value() || item.as_table().is_some_and(Table::is_dotted)
}

/// How much of `text` is comments about the file as a whole: those at its top with an empty line
/// below them, or all of it if there is nothing else.
fn header_length(text: &str) -> usize {
    let mut length = 0;
    let mut header = 0;
    for line in text.split_inclusive('\n') {
        let content = line.trim();
        if !content.is_empty() && !content.starts_with('#') {
            return header;
        }
        length += line.len();
        if content.is_empty() {
            header = length;
        }
    }
    length
}

/// Whether the table at `path` is missing, and a `[header]` for it at the end of the file can add
/// it. TOML allows none below a table that is inline or made by dotted keys.
fn needs_header(root: &Table, path: &[String]) -> bool {
    let mut table = root;
    for name in path {
        match table.get(name) {
            None => return true,
            Some(Item::Table(next)) if !next.is_dotted() => table = next,
            Some(_) => return false,
        }
    }
    false
}

/// The table at `path`, made if it's missing.
fn table_for<'a>(root: &'a mut Table, path: &[String]) -> Result<&'a mut dyn TableLike, EditError> {
    let mut table: &mut dyn TableLike = root;
    for (depth, name) in path.iter().enumerate() {
        let item = table.entry(name).or_insert_with(|| {
            let mut new = Table::new();
            // Only the last one needs a `[header]`.
            new.set_implicit(depth + 1 < path.len());
            Item::Table(new)
        });
        table = item
            .as_table_like_mut()
            .ok_or_else(|| EditError::NotATable(path[..=depth].join(".")))?;
    }
    Ok(table)
}

/// `text` without what is at `path`.
fn remove(text: &str, path: &[String]) -> String {
    let document = parse(text);
    let mut item = document.as_item();
    let mut is_inline = false;
    for name in path {
        is_inline |= item.is_inline_table();
        let Some(next) = item.as_table_like().and_then(|table| table.get(name)) else {
            return text.to_owned();
        };
        item = next;
    }
    if is_inline {
        let mut document = document.into_mut();
        let (name, tables) = path.split_last().expect("it is in an inline table");
        if let Ok(table) = table_for(document.as_table_mut(), tables) {
            table.remove(name);
        }
        return document.to_string();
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
        let end = text[span.end..].find('\n');
        let end = end.map_or(text.len(), |at| span.end + at + 1);
        rest.push_str(&text[kept_from..start]);
        kept_from = end;
    }
    rest + &text[kept_from..]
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
