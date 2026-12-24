//! The registry of settings, and the JSON Schema it puts together from them.

use std::any::{Any, TypeId, type_name};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;

use schemars::{JsonSchema, SchemaGenerator};
use serde::de::DeserializeOwned;
use serde_ignored::Path;
use serde_json::{Map, Value, json};
use toml_edit::de::{Deserializer, Error};
use toml_edit::{DocumentMut, Table};

use super::sections::Profile;

/// The table of the Projects' overrides, by the paths of their repositories.
pub(super) const PROJECTS: &str = "projects";
/// The table of the Harness profiles, by their slugs.
pub(super) const PROFILES: &str = "profiles";

/// The settings of one feature: keys that are together in `steady.toml`.
///
/// It is a struct with a field for each key, and [`Default`] gives the settings without the file,
/// so derive [`serde::Deserialize`] with `#[serde(default)]`. Deserializing refuses what a key
/// can't be. The doc comments are the descriptions in the JSON Schema, which the Settings View
/// and editors show.
///
/// A key is the Environment's alone, unless its field says otherwise:
///
/// - `#[schemars(extend("x-project" = "overridable"))]`: a Project can override it;
/// - `#[schemars(extend("x-project" = "only"))]`: only a Project has it;
/// - `#[schemars(extend("x-sensitive" = true))]`: its value, or each value in its table, is a
///   secret. It has to be a [`SecretValue`](super::sections::SecretValue). Steady moves one that is
///   in the file itself into the [secret store](super::secrets), but doesn't look inside arrays.
///
/// A Project overrides whole keys: a key whose value is a table is replaced, not merged.
///
/// Several sections can share a table, each with keys of its own.
pub trait Section: Default + DeserializeOwned + JsonSchema + Send + Sync + 'static {
    /// The table that the keys are in, or `None` when they are at the top of the file.
    const TABLE: Option<&'static str>;
}

/// Who can have a setting, from its `x-project` hint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Scope {
    /// Only the Environment.
    Environment,
    /// The Environment, and a Project instead of it.
    Overridable,
    /// Only a Project.
    ProjectOnly,
}

impl Scope {
    fn of(property: &Value) -> Self {
        match property.get("x-project").map(|hint| hint.as_str()) {
            None => Self::Environment,
            Some(Some("overridable")) => Self::Overridable,
            Some(Some("only")) => Self::ProjectOnly,
            Some(_) => panic!("`x-project` is neither \"overridable\" nor \"only\": {property}"),
        }
    }
}

/// A registered [`Section`].
pub(super) struct Entry {
    pub(super) type_id: TypeId,
    pub(super) table: Option<&'static str>,
    pub(super) keys: BTreeMap<String, Scope>,
    pub(super) parse: Parse,
}

/// Reads a section from a table of its keys, and calls back with the path of each key further in
/// that it doesn't know.
type Parse = fn(Table, &mut dyn FnMut(Path<'_>)) -> Result<Arc<dyn Any + Send + Sync>, Error>;

pub(super) fn parse<T: DeserializeOwned>(
    table: Table,
    unknown: &mut dyn FnMut(Path<'_>),
) -> Result<T, Error> {
    serde_ignored::deserialize(Deserializer::from(DocumentMut::from(table)), unknown)
}

/// Where a key is, in the Environment's settings or in a Project's.
#[derive(Clone, Copy)]
pub(super) struct KeyPath {
    pub(super) table: Option<&'static str>,
    pub(super) key: &'static str,
}

impl KeyPath {
    /// The names on the way to it, and its own.
    pub(super) fn names(self) -> Vec<String> {
        let names = self.table.into_iter().chain([self.key]);
        names.map(str::to_owned).collect()
    }
}

impl From<&'static str> for KeyPath {
    fn from(dotted: &'static str) -> Self {
        let (table, key) = match dotted.split_once('.') {
            Some((table, key)) => (Some(table), key),
            None => (None, dotted),
        };
        Self { table, key }
    }
}

impl fmt::Display for KeyPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(table) = self.table {
            write!(f, "{table}.")?;
        }
        f.write_str(self.key)
    }
}

/// Every setting that `steady.toml` can have.
pub struct Registry {
    pub(super) entries: Vec<Entry>,
    /// Each old name, with the new one.
    pub(super) renames: Vec<(KeyPath, KeyPath)>,
    schema: Value,
}

impl Registry {
    /// A registry with no sections yet. It always has the Harness profiles.
    pub fn builder() -> Builder {
        Builder {
            entries: Vec::new(),
            renames: Vec::new(),
            generator: SchemaGenerator::default(),
            environment: Map::new(),
            project: Map::new(),
        }
    }

    /// The JSON Schema of `steady.toml`. [`Section`] says what its `x-` keywords mean.
    pub fn schema(&self) -> &Value {
        &self.schema
    }

    /// The names of the tables that sections are in.
    pub(super) fn tables(&self) -> BTreeSet<&'static str> {
        self.entries
            .iter()
            .filter_map(|entry| entry.table)
            .collect()
    }

    /// The section with the setting `key` in `table`, if there is one.
    pub(super) fn entry(&self, table: Option<&str>, key: &str) -> Option<&Entry> {
        let mut entries = self.entries.iter();
        entries.find(|entry| entry.table == table && entry.keys.contains_key(key))
    }

    /// Who can have the setting `key` in `table`, if there is one.
    pub(super) fn scope(&self, table: Option<&str>, key: &str) -> Option<Scope> {
        self.entry(table, key)?.keys.get(key).copied()
    }
}

/// Puts a [`Registry`] together. What is wrong with the code of a section panics here.
pub struct Builder {
    entries: Vec<Entry>,
    renames: Vec<(KeyPath, KeyPath)>,
    generator: SchemaGenerator,
    /// The schemas of the keys and tables that the Environment has.
    environment: Map<String, Value>,
    /// The schemas of the keys and tables that a Project has.
    project: Map<String, Value>,
}

impl Builder {
    /// Adds a feature's settings.
    ///
    /// # Panics
    ///
    /// When `S` isn't a struct, or has a key that another section has.
    #[must_use]
    pub fn section<S: Section>(mut self) -> Self {
        let name = type_name::<S>();
        let schema = S::json_schema(&mut self.generator).to_value();
        let Some(properties) = schema["properties"].as_object() else {
            panic!("the section {name} isn't a struct with a field for each key");
        };
        let mut keys = BTreeMap::new();
        for (key, property) in properties {
            let scope = Scope::of(property);
            if scope != Scope::ProjectOnly {
                let level = level(&mut self.environment, S::TABLE, &schema);
                let taken = level.insert(key.clone(), property.clone());
                assert!(taken.is_none(), "{name}'s key `{key}` is already taken");
            }
            if scope != Scope::Environment {
                let mut property = property.clone();
                // Without an override, a Project has the Environment's value.
                if let Some(property) = property.as_object_mut() {
                    property.remove("default");
                }
                let level = level(&mut self.project, S::TABLE, &schema);
                let taken = level.insert(key.clone(), property);
                assert!(taken.is_none(), "{name}'s key `{key}` is already taken");
            }
            keys.insert(key.clone(), scope);
        }
        self.entries.push(Entry {
            type_id: TypeId::of::<S>(),
            table: S::TABLE,
            keys,
            parse: |table, unknown| Ok(Arc::new(parse::<S>(table, unknown)?)),
        });
        self
    }

    /// Reads the key `old` as `new`, with a warning, while files still have its old name. Both
    /// are written as in `archive.after_days`. It holds for the Environment and for Projects.
    #[must_use]
    pub fn renamed(mut self, old: &'static str, new: &'static str) -> Self {
        self.renames.push((old.into(), new.into()));
        self
    }

    /// The finished registry.
    pub fn build(mut self) -> Registry {
        let profile = Profile::json_schema(&mut self.generator).to_value();
        let mut properties = self.environment;
        let projects = properties
            .entry(PROJECTS)
            .or_insert_with(|| json!({ "type": "object" }));
        projects["description"] = json!(
            "Where Projects are found, and the settings that a Project overrides, under the \
             absolute path of its repository."
        );
        projects["additionalProperties"] = json!({
            "description": "One Project's own settings.",
            "type": "object",
            "properties": self.project,
        });
        properties.insert(
            PROFILES.to_owned(),
            json!({
                "description": "The Harness profiles, by their slugs.",
                "type": "object",
                "additionalProperties": profile,
            }),
        );
        let schema = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "title": "Steady's steady.toml",
            "type": "object",
            "properties": properties,
            "$defs": self.generator.take_definitions(true),
        });
        Registry {
            entries: self.entries,
            renames: self.renames,
            schema,
        }
    }
}

/// Where the schemas of the keys in `table` go: `root`, or the properties of the table in it,
/// which is made if it's missing. `section` describes the table.
fn level<'a>(
    root: &'a mut Map<String, Value>,
    table: Option<&str>,
    section: &Value,
) -> &'a mut Map<String, Value> {
    let Some(table) = table else {
        return root;
    };
    let table = root.entry(table).or_insert_with(|| {
        json!({
            "description": section["description"],
            "type": "object",
            "properties": {},
        })
    });
    table["properties"]
        .as_object_mut()
        .expect("no key has the name of a table")
}
