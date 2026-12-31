//! Changes single settings in the text of a `steady.toml`, and leaves the rest of it alone.
//!
//! `toml_edit` says where things are and how to write new ones. The changes are made to the text
//! itself, because `toml_edit` would write the dotted keys of one table next to each other, away
//! from the comments they were below. `stead` edits its `config.toml` in the same way, with code of
//! its own, because it can't depend on this crate (ADR 0014).

use std::ops::Range;

use stead_protocol::request::{ErrorCode, RequestError};
use stead_protocol::settings::{SettingsEdit, SettingsScope};
use toml_edit::{Array, Document, InlineTable, Item, Key, Table, TableLike, Value};

use super::SettingsError;
use super::registry::{PROFILES, PROJECTS, Registry};

/// The settings that name a Harness profile by its slug, for the Environment and for Projects.
const PROFILE_REFERENCES: [&[&str]; 2] = [
    &["threads", "default_model", "profile"],
    &["text_generation", "profile"],
];

/// A relative repository path to append to one `[[projects.roots]]` entry's `exclude` list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RootExclusion {
    /// Zero-based index of the `[[projects.roots]]` entry in `steady.toml`.
    pub root_index: usize,
    /// Repository path relative to that root, joined with `/`.
    pub relative_path: String,
}

impl RootExclusion {
    /// Creates an exclusion for `relative_path` under the `root_index`-th `[[projects.roots]]`
    /// entry.
    pub fn new(root_index: usize, relative_path: impl Into<String>) -> Self {
        Self {
            root_index,
            relative_path: relative_path.into(),
        }
    }
}

impl Registry {
    /// `text`, a `steady.toml`, with `edits` made to it in order. The error is what the client
    /// that asked for them gets.
    ///
    /// The result can be a file that [`load`](Self::load) refuses. `text` can be too, as long as
    /// it is TOML, so that an edit can mend it.
    pub fn edit(&self, text: &str, edits: &[SettingsEdit]) -> Result<String, RequestError> {
        let (mark, text) = split_mark(text);
        let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
        // Refuses what isn't TOML, even without edits.
        parse(text)?;
        let mut new = text.to_owned();
        for edit in edits {
            new = self.edit_once(&new, edit, newline)?;
        }
        Ok(format!("{mark}{new}"))
    }

    /// Rewrites `[projects."<from>"]` overrides in `text` to `[projects."<to>"]`, keeping
    /// comments, key order and formatting. Returns `Ok(None)` when `text` has no overrides for
    /// `from` (or `from == to`), and refuses when `text` already has overrides for `to`.
    pub fn rename_project(
        &self,
        text: &str,
        from: &str,
        to: &str,
    ) -> Result<Option<String>, RequestError> {
        if !from.starts_with('/') || !to.starts_with('/') {
            return Err(cannot("the path of a Project's repository isn't absolute"));
        }
        let (mark, text) = split_mark(text);
        let document = parse(text)?;
        if from == to {
            return Ok(None);
        }
        let Some(projects) = document.get(PROJECTS).and_then(Item::as_table_like) else {
            return Ok(None);
        };
        if projects.get_key_value(from).is_none() {
            return Ok(None);
        }
        if projects.get_key_value(to).is_some() {
            return Err(cannot(format!(
                "steady.toml already has overrides for `{to}`"
            )));
        }
        let new = replace_table_key(text, PROJECTS, from, to)?;
        Ok(Some(format!("{mark}{new}")))
    }

    /// Appends each [`RootExclusion`] to the corresponding `[[projects.roots]]` entry in `text`,
    /// keeping comments, key order and formatting. Returns `Ok(None)` when `exclusions` is empty
    /// or every named root already lists its path.
    pub fn exclude_in_roots(
        &self,
        text: &str,
        exclusions: &[RootExclusion],
    ) -> Result<Option<String>, RequestError> {
        let (mark, text) = split_mark(text);
        let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
        parse(text)?;
        if exclusions.is_empty() {
            return Ok(None);
        }
        let mut new = text.to_owned();
        let mut changed = false;
        for exclusion in exclusions {
            let relative_path = exclusion.relative_path.as_str();
            if relative_path.is_empty() || relative_path.starts_with('/') {
                return Err(cannot(
                    "an excluded path must be relative to its Project root",
                ));
            }
            if let Some(updated) =
                append_root_exclude(&new, exclusion.root_index, relative_path, newline)?
            {
                new = updated;
                changed = true;
            }
        }
        Ok(changed.then(|| format!("{mark}{new}")))
    }

    fn edit_once(
        &self,
        text: &str,
        edit: &SettingsEdit,
        newline: &str,
    ) -> Result<String, RequestError> {
        match edit {
            SettingsEdit::Set { scope, key, value } => {
                let path = path_in(scope, key)?;
                let value = toml_value(value).ok_or_else(|| {
                    let name = dotted(&path);
                    cannot(format!("TOML can't have the value for `{name}`"))
                })?;
                set(text, &path, &written(value), newline)
            }
            SettingsEdit::Clear { scope, key } => {
                let mut new = remove(text, &path_in(scope, key)?)?;
                if let SettingsScope::Profile { slug } = scope {
                    // The last of its settings may have been all there was of it.
                    if has_profile(text, slug)? && !has_profile(&new, slug)? {
                        new = add_profile(&new, slug, newline)?;
                    }
                    return Ok(new);
                }
                // Under its old name, the setting would still apply.
                for (old, current) in &self.renames {
                    if current.names().starts_with(key) {
                        new = remove(&new, &path_in(scope, &old.names())?)?;
                    }
                }
                Ok(new)
            }
            SettingsEdit::AddProfile { slug } => {
                check_new_slug(text, slug)?;
                add_profile(text, slug, newline)
            }
            SettingsEdit::RenameProfile { from, to } => {
                check_slug(text, from)?;
                check_new_slug(text, to)?;
                rename_profile(text, from, to, newline)
            }
            SettingsEdit::RemoveProfile { slug } => {
                check_slug(text, slug)?;
                remove(text, &profile(slug))
            }
            _ => Err(cannot("this Steady doesn't know the kind of edit")),
        }
    }
}

/// An edit that can't be made, for this reason.
fn cannot(message: impl Into<String>) -> RequestError {
    RequestError {
        code: ErrorCode::InvalidSettingsEdit,
        message: message.into(),
        details: None,
    }
}

fn not_a_table(path: &[String]) -> RequestError {
    cannot(format!("`{}` is a value, not a table", dotted(path)))
}

/// The byte order mark that `text` starts with, if it does, and the rest. `toml_edit` doesn't
/// count the mark where it says where things are.
pub(super) fn split_mark(text: &str) -> (&str, &str) {
    text.split_at(if text.starts_with('\u{feff}') {
        '\u{feff}'.len_utf8()
    } else {
        0
    })
}

/// Where the file has the setting `key` of `scope`.
fn path_in(scope: &SettingsScope, key: &[String]) -> Result<Vec<String>, RequestError> {
    if key.is_empty() {
        return Err(cannot("the key is empty"));
    }
    let mut path = match scope {
        SettingsScope::Environment => Vec::new(),
        SettingsScope::Project { repo_path } if repo_path.starts_with('/') => {
            vec![PROJECTS.to_owned(), repo_path.clone()]
        }
        SettingsScope::Project { .. } => {
            return Err(cannot("the path of a Project's repository isn't absolute"));
        }
        SettingsScope::Profile { slug } => {
            check_not_blank(slug)?;
            profile(slug)
        }
        _ => return Err(cannot("this Steady doesn't know the scope of an edit")),
    };
    path.extend_from_slice(key);
    Ok(path)
}

fn profile(slug: &str) -> Vec<String> {
    vec![PROFILES.to_owned(), slug.to_owned()]
}

/// `value` as TOML has it, or `None` when it can't.
fn toml_value(value: &serde_json::Value) -> Option<Value> {
    use serde_json::Value as Json;

    Some(match value {
        Json::Null => return None,
        Json::Bool(value) => Value::from(*value),
        Json::Number(number) if number.is_f64() => Value::from(number.as_f64()?),
        Json::Number(number) => Value::from(number.as_i64()?),
        Json::String(text) => Value::from(text),
        Json::Array(values) => {
            let values = values.iter().map(toml_value);
            Value::Array(values.collect::<Option<Array>>()?)
        }
        Json::Object(entries) => {
            let entries = entries
                .iter()
                .map(|(name, value)| Some((Key::new(name), toml_value(value)?)));
            Value::InlineTable(entries.collect::<Option<InlineTable>>()?)
        }
    })
}

fn written(value: Value) -> String {
    value.decorated("", "").to_string()
}

fn check_not_blank(slug: &str) -> Result<(), RequestError> {
    if slug.trim().is_empty() {
        return Err(cannot("the slug of a Harness profile is blank"));
    }
    Ok(())
}

fn has_profile(text: &str, slug: &str) -> Result<bool, RequestError> {
    let document = parse(text)?;
    Ok(find(document.as_item(), &profile(slug)).is_some())
}

/// Refuses a `slug` that no Harness profile in `text` has.
fn check_slug(text: &str, slug: &str) -> Result<(), RequestError> {
    if has_profile(text, slug)? {
        return Ok(());
    }
    Err(RequestError {
        code: ErrorCode::UnknownProfile,
        message: format!("the file has no Harness profile `{slug}`"),
        details: None,
    })
}

/// Refuses a `slug` that a new Harness profile can't have.
fn check_new_slug(text: &str, slug: &str) -> Result<(), RequestError> {
    check_not_blank(slug)?;
    if !has_profile(text, slug)? {
        return Ok(());
    }
    Err(RequestError {
        code: ErrorCode::ProfileExists,
        message: format!("the file already has a Harness profile `{slug}`"),
        details: None,
    })
}

/// `text` with an empty table for the Harness profile `slug`, which isn't there yet.
fn add_profile(text: &str, slug: &str, newline: &str) -> Result<String, RequestError> {
    let path = profile(slug);
    let document = parse(text)?;
    match document.get(PROFILES) {
        Some(profiles) if !profiles.is_table_like() => Err(not_a_table(&path[..1])),
        // No header can add to a table in braces.
        Some(profiles) if profiles.is_inline_table() => set(text, &path, "{}", newline),
        _ => Ok(add_header(text, &path, newline)),
    }
}

/// `text` with every occurrence of key `from` inside top-level `table` renamed to `to`.
fn replace_table_key(
    text: &str,
    table: &str,
    from: &str,
    to: &str,
) -> Result<String, RequestError> {
    let new_name = Key::new(to).display_repr().into_owned();
    let mut new = text.to_owned();
    // Table headers and dotted keys all name it; each iteration replaces one parsed key span.
    loop {
        let document = parse(&new)?;
        let span = document
            .get(table)
            .and_then(Item::as_table_like)
            .and_then(|entries| entries.get_key_value(from))
            .map(|(name, _)| name.span().expect("a name that was parsed has a place"));
        let Some(span) = span else {
            break;
        };
        new = replaced(&new, span, &new_name);
    }
    Ok(new)
}

/// `text` with the Harness profile `from` called `to`, which isn't there yet.
fn rename_profile(text: &str, from: &str, to: &str, newline: &str) -> Result<String, RequestError> {
    let mut new = replace_table_key(text, PROFILES, from, to)?;

    // Without this setting, the slug says which Harness it runs.
    let mut harness = profile(to);
    harness.push("harness".to_owned());
    if find(parse(&new)?.as_item(), &harness).is_none() {
        new = set(&new, &harness, &written(Value::from(from)), newline)?;
    }

    let mut scopes = vec![Vec::new()];
    if let Some(projects) = parse(&new)?.get(PROJECTS).and_then(Item::as_table_like) {
        let repo_paths = projects.iter().filter(|(name, _)| name.starts_with('/'));
        scopes.extend(repo_paths.map(|(name, _)| vec![PROJECTS.to_owned(), name.to_owned()]));
    }
    for scope in scopes {
        for names in PROFILE_REFERENCES {
            let mut path = scope.clone();
            path.extend(names.iter().map(|&name| name.to_owned()));
            let slug = find(parse(&new)?.as_item(), &path).and_then(Item::as_str) == Some(from);
            if slug {
                new = set(&new, &path, &written(Value::from(to)), newline)?;
            }
        }
    }
    Ok(new)
}

/// What is at `path` in `item`.
fn find<'a>(item: &'a Item, path: &[String]) -> Option<&'a Item> {
    path.iter()
        .try_fold(item, |item, name| item.as_table_like()?.get(name))
}

fn parse(text: &str) -> Result<Document<&str>, RequestError> {
    Document::parse(text).map_err(|error| {
        let line = |at: usize| text[..at].matches('\n').count() + 1;
        let line = error.span().map(|span| line(span.start));
        SettingsError::new(line, error.message()).into()
    })
}

/// `text` with `value` at `path`.
fn set(text: &str, path: &[String], value: &str, newline: &str) -> Result<String, RequestError> {
    let document = parse(text)?;
    let mut item = document.as_item();
    // The innermost header or pair of braces around the setting, and how much of `path` it covers.
    let (mut outer, mut covered) = (item, 0);
    for (depth, name) in path.iter().enumerate() {
        let table = item
            .as_table_like()
            .ok_or_else(|| not_a_table(&path[..depth]))?;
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
                    let text = add_header(text, tables, newline);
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
fn remove(text: &str, path: &[String]) -> Result<String, RequestError> {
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
        let values = values_in(table);
        let before = values.iter().rfind(|it| it.start < value.start);
        let next = values.iter().find(|it| it.start > value.start);
        let gap = before.map_or(around.start + 1, |it| it.end)..value.start;
        let has_next = next.is_some();
        let until = next.map_or(around.end - 1, |it| it.start);
        let new = remove_in_braces(text, gap, &value, until, before.is_some(), has_next);
        // A table of dotted keys has more than one value.
        return remove(&new, path);
    }

    // Outside inline tables, a setting and a header each have their lines to themselves. Without
    // those lines, everything around them is exactly as it was.
    let mut spans = Vec::new();
    collect_spans(item, &mut spans);
    let mut rest = String::new();
    let mut kept_from = 0;
    spans.sort_by_key(|span| span.start);
    for span in spans {
        rest.push_str(&text[kept_from..start_of_line(text, span.start)]);
        kept_from = end_of_line(text, span.end);
    }
    Ok(rest + &text[kept_from..])
}

/// `text` without the setting whose value is at `value`, in an inline table. The `gap` in front of
/// the value has its key, and starts where the value before ends, or behind the brace. What comes
/// behind it, the next value or the closing brace, is at `until`.
///
/// One comma goes too, and every comment on another line stays.
fn remove_in_braces(
    text: &str,
    gap: Range<usize>,
    value: &Range<usize>,
    until: usize,
    has_before: bool,
    has_next: bool,
) -> String {
    let comma_before = find_comma(text, gap.start).filter(|_| has_before);
    let comma_behind = find_comma(text, value.end);
    let line = start_of_line(text, value.start)..end_of_line(text, value.end);

    // Where the setting has its lines to itself, they go, with the comment behind it. The commas
    // on them have to be the ones that go.
    if gap.start <= line.start && line.end <= until {
        let commas = [comma_before, comma_behind].into_iter().flatten();
        let left = commas.filter(|comma| !line.contains(comma)).count();
        let needed = usize::from(has_before);
        if left == needed || (left < needed && !has_next) {
            return replaced(text, line, "");
        }
    }

    let key = skip_blank(text, comma_before.map_or(gap.start, |comma| comma + 1));
    let indent = key - trailing_spaces(&text[..key]);
    match (comma_before, comma_behind) {
        (_, Some(comma)) if comma < line.end => {
            let end = comma + 1 + leading_spaces(&text[comma + 1..]);
            let ends_line = text[end..].starts_with(['\r', '\n']);
            replaced(text, if ends_line { indent } else { key }..end, "")
        }
        (Some(comma), _) => {
            let new = replaced(text, indent..value.end, "");
            replaced(&new, comma..comma + 1, "")
        }
        (None, Some(comma)) => {
            let end = comma + 1 + leading_spaces(&text[comma + 1..]);
            let new = replaced(text, comma..end, "");
            replaced(&new, indent..value.end, "")
        }
        (None, None) => replaced(text, indent..value.end, ""),
    }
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

/// Where the line that `at` is on starts.
fn start_of_line(text: &str, at: usize) -> usize {
    text[..at].rfind('\n').map_or(0, |end| end + 1)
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

/// `text` with a header for the table at `path` at its end.
fn add_header(text: &str, path: &[String], newline: &str) -> String {
    let above = if text.is_empty() { "" } else { newline };
    let header = format!("{above}[{}]", dotted(path));
    add_line(text, text.len(), &header, newline)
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

/// Where the comma behind the value that ends at `end` is, if it has one.
fn find_comma(text: &str, end: usize) -> Option<usize> {
    let at = skip_blank(text, end);
    text[at..].starts_with(',').then_some(at)
}

/// The first place from `at` on that is neither white space nor in a comment.
fn skip_blank(text: &str, at: usize) -> usize {
    let mut rest = text[at..].trim_start();
    while rest.starts_with('#') {
        rest = rest[end_of_line(rest, 0)..].trim_start();
    }
    text.len() - rest.len()
}

/// How many spaces and tabs `text` starts with.
fn leading_spaces(text: &str) -> usize {
    text.len() - text.trim_start_matches([' ', '\t']).len()
}

/// How many spaces and tabs `text` ends with.
fn trailing_spaces(text: &str) -> usize {
    text.len() - text.trim_end_matches([' ', '\t']).len()
}

/// Appends `relative_path` to the `exclude` list of the `root_index`-th entry in `projects.roots`.
/// Returns `Ok(None)` when that entry already lists `relative_path`.
fn append_root_exclude(
    text: &str,
    root_index: usize,
    relative_path: &str,
    newline: &str,
) -> Result<Option<String>, RequestError> {
    let document = parse(text)?;
    let missing = || {
        cannot(format!(
            "steady.toml has no Project root at index {root_index}"
        ))
    };
    let roots = document
        .get(PROJECTS)
        .and_then(Item::as_table_like)
        .and_then(|projects| projects.get("roots"));
    let quoted = written(Value::from(relative_path));
    match roots {
        Some(Item::ArrayOfTables(tables)) => {
            let table = tables.get(root_index).ok_or_else(missing)?;
            if let Some(exclude) = table.get("exclude") {
                return append_existing_exclude(
                    text,
                    exclude.as_array(),
                    relative_path,
                    &quoted,
                    newline,
                );
            }
            let line = format!("exclude = [{quoted}]");
            let last = values_in(table).last().map(|span| span.end);
            if let Some(last) = last {
                return Ok(Some(add_line(
                    text,
                    end_of_line(text, last),
                    &line,
                    newline,
                )));
            }
            let header = table.span().ok_or_else(missing)?;
            Ok(Some(add_line(
                text,
                below_header(text, header.end),
                &line,
                newline,
            )))
        }
        Some(Item::Value(Value::Array(roots))) => {
            let entry = roots.get(root_index).ok_or_else(missing)?;
            let inline = entry
                .as_inline_table()
                .ok_or_else(|| cannot("each entry in `projects.roots` has to be a table"))?;
            if let Some(exclude) = inline.get("exclude") {
                return append_existing_exclude(
                    text,
                    exclude.as_array(),
                    relative_path,
                    &quoted,
                    newline,
                );
            }
            let braces = inline.span().ok_or_else(missing)?;
            let last = values_in(inline).last().map(|span| span.end);
            let setting = format!("exclude = [{quoted}]");
            Ok(Some(add_in_braces(text, &braces, last, &setting)))
        }
        _ => Err(missing()),
    }
}

fn append_existing_exclude(
    text: &str,
    array: Option<&Array>,
    relative_path: &str,
    quoted: &str,
    newline: &str,
) -> Result<Option<String>, RequestError> {
    let array = array.ok_or_else(|| cannot("`projects.roots.exclude` has to be an array"))?;
    if array
        .iter()
        .any(|item| item.as_str() == Some(relative_path))
    {
        return Ok(None);
    }
    Ok(Some(append_to_array(text, array, quoted, newline)))
}

/// Inserts `quoted` as a new element at the end of `array` inside `text`, keeping single-line or
/// multi-line formatting, indentation, comments and trailing-comma style.
fn append_to_array(text: &str, array: &Array, quoted: &str, newline: &str) -> String {
    let span = array.span().expect("a parsed array has a place");
    let Some(last) = array.iter().last() else {
        if text[span.start + 1..span.end - 1].contains('\n') {
            let close_line_start = start_of_line(text, span.end - 1);
            let indent_len = leading_spaces(&text[close_line_start..]);
            let indent = &text[close_line_start..close_line_start + indent_len];
            return replaced(
                text,
                close_line_start..close_line_start,
                &format!("{indent}  {quoted},{newline}"),
            );
        }
        return replaced(text, span, &format!("[{quoted}]"));
    };
    let last_span = last.span().expect("a parsed element has a place");
    let last_start_line = start_of_line(text, last_span.start);
    let last_end_line = start_of_line(text, last_span.end);
    let close_line_start = start_of_line(text, span.end - 1);
    if !text[span.start..span.end].contains('\n') || last_end_line == close_line_start {
        return replaced(text, last_span.end..last_span.end, &format!(", {quoted}"));
    }
    let indent_len = leading_spaces(&text[last_start_line..]);
    let indent = &text[last_start_line..last_start_line + indent_len];
    if let Some(comma) = find_comma(text, last_span.end).filter(|&comma| comma < span.end - 1) {
        if start_of_line(text, comma) == close_line_start {
            return replaced(text, comma + 1..comma + 1, &format!(" {quoted}"));
        }
        let insert_at = end_of_line(text, comma);
        return replaced(
            text,
            insert_at..insert_at,
            &format!("{indent}{quoted},{newline}"),
        );
    }
    let insert_at = end_of_line(text, last_span.end);
    let with_comma = replaced(text, last_span.end..last_span.end, ",");
    replaced(
        &with_comma,
        insert_at + 1..insert_at + 1,
        &format!("{indent}{quoted}{newline}"),
    )
}
