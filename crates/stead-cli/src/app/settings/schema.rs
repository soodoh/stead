//! Goes through the JSON Schema of a settings file, and finds the settings in it.
//!
//! Both `steady.toml`'s schema and `config.toml`'s go through here. [`inline`] first puts every
//! definition where it is referred to, so that any part of the result can be read on its own.

use serde_json::{Map, Value as Json, json};
// The one that highlights code, so that a few patterns need no crate of their own.
use syntect::parsing::Regex;

use crate::config::value::{deref_once, dotted};

/// How deep a schema is followed. Neither file's comes near it.
const DEEPEST: usize = 24;

/// A setting, or an entry that the user added to one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Setting {
    /// Its names, from the outermost table to the setting itself.
    pub(super) path: Vec<String>,
    pub(super) kind: Kind,
    /// Its own schema, [inlined](inline).
    pub(super) schema: Json,
    pub(super) default: Option<Json>,
    /// Whether its value is a secret, or each value in its table.
    pub(super) is_sensitive: bool,
    /// Whether a Project can override it.
    pub(super) is_overridable: bool,
}

/// What a [`Setting`] is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// One value.
    Value,
    /// A credential, or where to find it.
    Secret,
    /// A table whose names are the user's own. Its entries come after it.
    Table,
    /// A table that is there or not as a whole: an entry of a [`Table`](Self::Table), or one that is
    /// optional. What it has comes after it.
    Entry,
    /// A list of tables. They come after it.
    List,
    /// The table at this place in a [`List`](Self::List).
    Item(usize),
}

impl Setting {
    /// What it is called, as TOML writes it.
    pub(super) fn name(&self) -> String {
        let name = dotted(&self.path);
        match self.kind {
            Kind::Item(at) => format!("{name}[{}]", at + 1),
            _ => name,
        }
    }

    pub(super) fn description(&self) -> String {
        description(&self.schema)
    }

    /// Whether it is on or off.
    pub(super) fn is_boolean(&self) -> bool {
        self.kind == Kind::Value && is_type(&self.schema, "boolean")
    }
}

/// What `schema` says of itself. The lines that it is written in mean nothing.
pub(super) fn description(schema: &Json) -> String {
    let text = schema["description"].as_str().unwrap_or_default();
    text.replace('\n', " ")
}

/// `node` of the schema `root`, with every definition where it is referred to. What stands beside
/// a reference goes over what the definition says.
pub(super) fn inline(root: &Json, node: &Json) -> Json {
    inline_to(root, node, DEEPEST)
}

fn inline_to(root: &Json, node: &Json, depth: usize) -> Json {
    let Some(fields) = node.as_object().filter(|_| depth > 0) else {
        return node.clone();
    };
    let mut merged = Map::new();
    if let Some(target) = deref_once(root, node)
        && let Json::Object(target) = inline_to(root, target, depth - 1)
    {
        merged = target;
    }
    for (name, value) in fields.iter().filter(|(name, _)| *name != "$ref") {
        let value = match (name.as_str(), value) {
            ("items" | "additionalProperties", node) => inline_to(root, node, depth - 1),
            ("anyOf" | "oneOf", Json::Array(nodes)) => {
                let nodes = nodes.iter().map(|node| inline_to(root, node, depth - 1));
                Json::Array(nodes.collect())
            }
            ("properties", Json::Object(nodes)) => {
                let nodes = nodes.iter();
                let nodes = nodes.map(|(name, it)| (name.clone(), inline_to(root, it, depth - 1)));
                Json::Object(nodes.collect())
            }
            _ => value.clone(),
        };
        merged.insert(name.clone(), value);
    }
    Json::Object(merged)
}

/// The alternatives that `schema` is made of, without `null`: itself, if it has none.
fn alternatives(schema: &Json) -> Vec<&Json> {
    let branches = ["anyOf", "oneOf"].iter().find_map(|it| schema.get(it));
    match branches.and_then(Json::as_array) {
        Some(branches) => {
            let branches = branches.iter().filter(|it| !is_type(it, "null"));
            branches.flat_map(alternatives).collect()
        }
        None => vec![schema],
    }
}

/// Whether a value of `schema` has this type. Being `null`, which means unset, doesn't count.
pub(super) fn is_type(schema: &Json, name: &str) -> bool {
    match &schema["type"] {
        Json::String(it) => it == name,
        Json::Array(all) => {
            let mut types = all.iter().filter(|it| *it != "null");
            types.next().is_some_and(|it| it == name) && types.next().is_none()
        }
        _ => {
            let alternatives = alternatives(schema);
            !alternatives.contains(&schema)
                && !alternatives.is_empty()
                && alternatives.iter().all(|it| is_type(it, name))
        }
    }
}

/// The table that `schema` describes, if it is one and nothing else.
pub(super) fn table(schema: &Json) -> Option<&Json> {
    match alternatives(schema)[..] {
        [table] if is_type(table, "object") => Some(table),
        _ => None,
    }
}

/// The table that `schema` describes in its long form, if a text is short for it. The text is then
/// the table's first setting.
pub(super) fn long_form(schema: &Json) -> Option<&Json> {
    match alternatives(schema)[..] {
        [text, table] if is_type(text, "string") && is_type(table, "object") => Some(table),
        _ => None,
    }
}

/// The settings that a table has.
pub(super) fn properties(table: &Json) -> impl Iterator<Item = (&String, &Json)> {
    table["properties"].as_object().into_iter().flatten()
}

/// Whether `table` has a setting of this name, rather than an entry that the user named so.
pub(super) fn has_property(table: &Json, name: &str) -> bool {
    table["properties"].get(name).is_some()
}

/// What an entry of `table` is, if its names are the user's own.
pub(super) fn entry(table: &Json) -> Option<&Json> {
    table
        .get("additionalProperties")
        .filter(|it| it.is_object())
}

/// Whether `schema` is a credential: the value itself, or where to find it.
pub(super) fn is_secret(schema: &Json) -> bool {
    let alternatives = alternatives(schema);
    let is_reference = |it: &&Json| properties(it).any(|(name, _)| name == "secret");
    alternatives.iter().any(|it| is_type(it, "string")) && alternatives.iter().any(is_reference)
}

/// The values that `schema` allows, each with what it means, if it lists them.
pub(super) fn choices(schema: &Json) -> Option<Vec<(Json, String)>> {
    let described = |value: &Json, schema: &Json| (value.clone(), description(schema));
    let mut choices = Vec::new();
    for it in alternatives(schema) {
        if let Some(value) = it.get("const") {
            choices.push(described(value, it));
        } else {
            let values = it["enum"].as_array()?.iter();
            let values = values.filter(|it| !it.is_null());
            choices.extend(values.map(|value| (value.clone(), String::new())));
        }
    }
    (!choices.is_empty()).then_some(choices)
}

/// Finds the settings of the table that `schema` describes, in its order. `value` is what the table
/// has now, for the entries that the user added.
pub(super) fn settings(schema: &Json, value: Option<&Json>) -> Vec<Setting> {
    let mut found = Vec::new();
    let mut walk = Walk {
        path: Vec::new(),
        found: &mut found,
    };
    walk.table(schema, value, default_of(schema).as_ref(), false);
    found
}

struct Walk<'a> {
    path: Vec<String>,
    found: &'a mut Vec<Setting>,
}

impl Walk<'_> {
    /// Goes through what `table` has.
    fn table(
        &mut self,
        table: &Json,
        value: Option<&Json>,
        default: Option<&Json>,
        is_sensitive: bool,
    ) {
        if let Some(schema) = entry(table) {
            // The one for the entries themselves, unless this is the file.
            if !self.path.is_empty() {
                self.add(Kind::Table, table, default, is_sensitive);
            }
            let entries = value.and_then(Json::as_object).into_iter().flatten();
            for (name, value) in entries.filter(|(name, _)| !has_property(table, name)) {
                self.path.push(name.clone());
                let default = default.and_then(|it| it.get(name));
                self.entry(schema, value, default, is_sensitive);
                self.path.pop();
            }
        }
        for (name, schema) in properties(table) {
            self.path.push(name.clone());
            let default = default_of(schema).or_else(|| default?.get(name).cloned());
            let default = default.filter(|it| !it.is_null());
            let value = value.and_then(|it| it.get(name));
            self.setting(schema, value, default.as_ref(), is_sensitive);
            self.path.pop();
        }
    }

    fn entry(&mut self, schema: &Json, value: &Json, default: Option<&Json>, is_sensitive: bool) {
        if !is_secret(schema)
            && let Some(table) = table(schema)
        {
            self.add(Kind::Entry, schema, default, is_sensitive);
            self.table(table, Some(value), default, is_sensitive);
        } else {
            self.setting(schema, Some(value), default, is_sensitive);
        }
    }

    fn setting(
        &mut self,
        schema: &Json,
        value: Option<&Json>,
        default: Option<&Json>,
        is_sensitive: bool,
    ) {
        let is_sensitive = is_sensitive || schema["x-sensitive"] == json!(true);
        if is_secret(schema) {
            return self.add(Kind::Secret, schema, default, is_sensitive);
        }
        // A Project overrides such a setting whole, so it is edited whole too.
        let is_whole = schema.get("x-project").is_some();
        if let Some(table) = table(schema).filter(|_| !is_whole) {
            // Without the ones it needs, the file would be refused, so it comes and goes whole.
            if table.get("required").is_some() {
                self.add(Kind::Entry, schema, default, is_sensitive);
                if value.is_none() {
                    return;
                }
            }
            // What describes the setting says more than what describes its type.
            let mut table = table.clone();
            table["description"] = schema["description"].clone();
            return self.table(&table, value, default, is_sensitive);
        }
        let item = &schema["items"];
        if is_type(schema, "array") && table(item).is_some() {
            self.add(Kind::List, schema, default, is_sensitive);
            let items = value.or(default).and_then(Json::as_array);
            for at in 0..items.map_or(0, Vec::len) {
                self.add(Kind::Item(at), item, None, is_sensitive);
            }
            return;
        }
        self.add(Kind::Value, schema, default, is_sensitive);
    }

    fn add(&mut self, kind: Kind, schema: &Json, default: Option<&Json>, is_sensitive: bool) {
        self.found.push(Setting {
            path: self.path.clone(),
            kind,
            schema: schema.clone(),
            default: default.cloned(),
            is_sensitive,
            is_overridable: schema["x-project"] == json!("overridable"),
        });
    }
}

/// The default that `schema` itself names.
fn default_of(schema: &Json) -> Option<Json> {
    schema.get("default").filter(|it| !it.is_null()).cloned()
}

/// What is wrong with `value`, as far as `schema` says. Whether the value has the right type is
/// known by then.
pub(super) fn check(schema: &Json, value: &Json) -> Result<(), String> {
    let mut alternatives = alternatives(schema);
    // Which one of several was meant isn't known, and the file's own check comes after this one.
    let (Some(schema), true) = (alternatives.pop(), alternatives.is_empty()) else {
        return Ok(());
    };
    if let Some(value) = value.as_f64() {
        let least = schema["minimum"].as_f64().filter(|least| value < *least);
        if let Some(least) = least {
            return Err(format!("must be at least {least}"));
        }
        let most = schema["maximum"].as_f64().filter(|most| value > *most);
        if let Some(most) = most {
            return Err(format!("must be at most {most}"));
        }
    }
    if let (Some(text), Some(pattern)) = (value.as_str(), schema["pattern"].as_str())
        && Regex::try_compile(pattern).is_none()
        && !Regex::new(pattern.to_owned()).is_match(text)
    {
        return Err("doesn't have the right form".to_owned());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::{Value as Json, json};

    use super::{Kind, inline, settings};

    /// Each setting of `schema`, by its name, with its kind.
    fn found(schema: &Json, value: &Json) -> Vec<(String, Kind)> {
        let schema = inline(schema, schema);
        let settings = settings(&schema, Some(value)).into_iter();
        settings.map(|it| (it.name(), it.kind)).collect()
    }

    fn steady() -> Json {
        let golden = include_str!("../../../../stead-daemon/tests/golden/settings/schema.json");
        serde_json::from_str(golden).unwrap()
    }

    #[test]
    fn a_setting_that_a_project_overrides_whole_is_one_setting() {
        let all = found(&steady(), &json!({}));
        let threads = all.iter().filter(|(name, _)| name.starts_with("threads."));
        let names: Vec<&str> = threads.map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            names,
            [
                "threads.follow_up",
                "threads.default_model",
                "threads.default_access",
                "threads.default_workspace",
                "threads.continue_after_interruption",
            ]
        );
    }

    #[test]
    fn the_users_own_entries_come_after_their_table_with_what_is_in_them() {
        let value = json!({
            "usage": { "sources": { "my.site": {
                "url": "https://example.com",
                "headers": { "Authorization": { "secret": "site" } },
            } } },
            "projects": { "roots": [{ "path": "/work" }, { "path": "/play" }] },
        });
        let all = found(&steady(), &value);
        let of = |start: &str| -> Vec<(String, Kind)> {
            let all = all.iter().filter(|(name, _)| name.starts_with(start));
            all.cloned().collect()
        };
        let expected = [
            ("usage.sources", Kind::Table),
            ("usage.sources.\"my.site\"", Kind::Entry),
            ("usage.sources.\"my.site\".url", Kind::Value),
            ("usage.sources.\"my.site\".headers", Kind::Table),
            (
                "usage.sources.\"my.site\".headers.Authorization",
                Kind::Secret,
            ),
            ("usage.sources.\"my.site\".interval", Kind::Value),
        ];
        assert_eq!(
            of("usage."),
            expected.map(|(name, it)| (name.to_owned(), it))
        );
        let expected = [
            ("projects.roots", Kind::List),
            ("projects.roots[1]", Kind::Item(0)),
            ("projects.roots[2]", Kind::Item(1)),
        ];
        let roots = of("projects.roots");
        assert_eq!(roots, expected.map(|(name, it)| (name.to_owned(), it)));
    }
}
