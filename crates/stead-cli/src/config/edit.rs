//! Changes single settings in the text of a `config.toml`, and leaves the rest of it alone.

use toml_edit::{Decor, DocumentMut, Item, Table, TableLike, Value};

use super::{ConfigError, EditError, LoadedConfig};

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

    /// Takes the setting at `path` out of the file, so that it has its default again. The
    /// comments above it stay.
    pub fn remove(path: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            path: path.into_iter().map(Into::into).collect(),
            value: None,
        }
    }
}

/// `text` with `edits` made to it.
pub(super) fn apply(text: &str, edits: &[Edit]) -> Result<String, EditError> {
    let mut document: DocumentMut = match text.parse() {
        Ok(document) => document,
        Err(error) => {
            // The same error, as a reload has it.
            let error = match text.parse::<LoadedConfig>() {
                Err(error) => error,
                Ok(_) => ConfigError::Toml {
                    line: None,
                    error: error.into(),
                },
            };
            return Err(EditError::Refused(error));
        }
    };
    // A setting outside any table goes to the top of the file. The file may open with comments
    // about itself, and without this they would end up below it.
    let mut on_top = String::new();
    if !document.iter().any(|(_, item)| item.is_value()) {
        let (header, rest) = text.split_at(header_length(text));
        if let Ok(rest) = rest.parse() {
            document = rest;
            on_top.push_str(header);
            if !header.is_empty() && !header.ends_with('\n') {
                on_top.push('\n');
            }
        }
    }
    for edit in edits {
        let Some((name, tables)) = edit.path.split_last() else {
            continue;
        };
        match &edit.value {
            Some(value) => {
                let is_new = tables.first().is_some_and(|it| !document.contains_key(it));
                let table = table_for(document.as_table_mut(), tables)?;
                set(table, name, value.clone());
                if is_new {
                    keep_trailing_comments_above(&mut document, tables);
                }
            }
            None => {
                let mut item = Some(document.as_item_mut());
                for name in tables {
                    item = item.and_then(|item| item.as_table_like_mut()?.get_mut(name));
                }
                let Some(item) = item else {
                    continue;
                };
                let Some(comments) = item.as_table_like_mut().and_then(|it| remove(it, name))
                else {
                    continue;
                };
                match item.as_table_mut() {
                    Some(table) if !tables.is_empty() && !table.is_dotted() => {
                        below(table.decor_mut(), &comments);
                    }
                    _ => on_top.push_str(&comments),
                }
            }
        }
    }
    Ok(on_top + &document.to_string())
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

/// Moves the comments at the end of the file above the table at `path`, which was just added
/// there. They belong with what was last before it.
fn keep_trailing_comments_above(document: &mut DocumentMut, path: &[String]) {
    let trailing = document.trailing().as_str().unwrap_or_default().to_owned();
    if !trailing.contains('#') {
        return;
    }
    let mut item = Some(document.as_item_mut());
    for name in path {
        item = item.and_then(|item| item.get_mut(name));
    }
    if let Some(table) = item.and_then(Item::as_table_mut) {
        let end = if trailing.ends_with('\n') { "" } else { "\n" };
        table.decor_mut().set_prefix(format!("{trailing}{end}\n"));
        document.set_trailing("");
    }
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

fn set(table: &mut dyn TableLike, name: &str, mut value: Value) {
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
}

/// Removes `name` from `table`, and leaves the comments above it where they were. If nothing in
/// the table is left to carry them, it returns them.
fn remove(table: &mut dyn TableLike, name: &str) -> Option<String> {
    let comments = table
        .key(name)
        .and_then(|key| key.leaf_decor().prefix()?.as_str())
        .filter(|comments| comments.contains('#'))
        .map(str::to_owned);
    let next = table
        .iter()
        .skip_while(|(other, _)| *other != name)
        .skip(1)
        .find(|(_, item)| item.is_value())
        .map(|(other, _)| other.to_owned());
    let was_value = table.remove(name).is_some_and(|item| item.is_value());
    let comments = comments.filter(|_| was_value)?;

    if let Some(mut key) = next.as_deref().and_then(|next| table.key_mut(next)) {
        let own = prefix(key.leaf_decor());
        key.leaf_decor_mut().set_prefix(comments + &own);
        return None;
    }
    let last = table.iter().filter(|(_, item)| item.is_value()).last();
    let last = last.map(|(other, _)| other.to_owned());
    let last = last.and_then(|last| table.get_mut(&last)?.as_value_mut());
    match last {
        Some(value) => {
            below(value.decor_mut(), &comments);
            None
        }
        None => Some(comments),
    }
}

fn prefix(decor: &Decor) -> String {
    let prefix = decor.prefix().and_then(|it| it.as_str());
    prefix.unwrap_or_default().to_owned()
}

/// Puts `comments` on the lines below what `decor` belongs to.
fn below(decor: &mut Decor, comments: &str) {
    let suffix = decor.suffix().and_then(|it| it.as_str());
    let suffix = suffix.unwrap_or_default().to_owned();
    decor.set_suffix(format!("{suffix}\n{}", comments.trim_end()));
}
