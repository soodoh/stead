//! From the text of a `steady.toml` to the settings that apply.

use std::collections::BTreeSet;
use std::ops::Range;

use serde_ignored::Path;
use toml_edit::de::Error;
use toml_edit::{Document, Item, Key, Table, TableLike};

use super::registry::{KeyPath, PROFILES, PROJECTS, Registry, Scope, parse};
use super::{Settings, SettingsError, Values, Warning};

impl Registry {
    /// Loads the text of a `steady.toml`, for a Steady whose Projects have their repositories at
    /// `projects`.
    pub fn load(&self, text: &str, projects: &BTreeSet<String>) -> Result<Settings, SettingsError> {
        let mut loader = Loader {
            registry: self,
            text,
            warnings: Vec::new(),
        };
        let mut environment = Document::parse(text)
            .map_err(|error| loader.refuse(error.span(), error.message()))?
            .into_table();
        let profiles = match environment.remove(PROFILES) {
            Some(item) => loader.table(PROFILES, &item)?,
            None => Table::new(),
        };
        let mut overrides = loader.take_overrides(&mut environment)?;

        loader.rename(&mut environment, "");
        loader.inspect(&environment, None)?;
        for (repo_path, table) in &mut overrides {
            if !projects.contains(repo_path) {
                let repo_path = repo_path.clone();
                loader
                    .warnings
                    .push(Warning::UnmatchedProject { repo_path });
            }
            let prefix = under(PROJECTS, repo_path);
            loader.rename(table, &prefix);
            loader.inspect(table, Some(&prefix))?;
        }

        let values = loader.values(&environment, None)?;
        let projects = overrides
            .iter()
            .map(|(repo_path, table)| {
                let project = (under(PROJECTS, repo_path), table);
                Ok((
                    repo_path.clone(),
                    loader.values(&environment, Some(project))?,
                ))
            })
            .collect::<Result<_, _>>()?;
        let profiles = profiles
            .iter()
            .map(|(slug, item)| {
                let prefix = under(PROFILES, slug);
                let table = loader.table(prefix.trim_end_matches('.'), item)?;
                let profile = loader.parse(&prefix, |unknown| parse(table, unknown))?;
                Ok((slug.to_owned(), profile))
            })
            .collect::<Result<_, _>>()?;
        Ok(Settings {
            environment: values,
            projects,
            profiles,
            warnings: loader.warnings,
        })
    }
}

/// What the keys under `name` in `table` start with.
fn under(table: &str, name: &str) -> String {
    format!("{table}.{}.", Key::new(name))
}

/// Loads one file.
struct Loader<'a> {
    registry: &'a Registry,
    text: &'a str,
    warnings: Vec<Warning>,
}

impl Loader<'_> {
    fn refuse(&self, span: Option<Range<usize>>, message: &str) -> SettingsError {
        let line = span.map(|span| self.text[..span.start].matches('\n').count() + 1);
        SettingsError::new(line, message)
    }

    /// The table that `item` is, at `key`. It can be written in any way that TOML has.
    fn table(&self, key: &str, item: &Item) -> Result<Table, SettingsError> {
        let Some(from) = item.as_table_like() else {
            return Err(self.refuse(item.span(), &format!("`{key}` has to be a table")));
        };
        let mut table = Table::new();
        for (name, item) in from.iter() {
            table.insert(name, item.clone());
        }
        Ok(table)
    }

    /// Takes the Projects' overrides out of the Environment's settings, by their paths. The other
    /// keys in `projects` stay there.
    fn take_overrides(
        &self,
        environment: &mut Table,
    ) -> Result<Vec<(String, Table)>, SettingsError> {
        let Some(item) = environment.get(PROJECTS) else {
            return Ok(Vec::new());
        };
        let (overrides, others) = self
            .table(PROJECTS, item)?
            .into_iter()
            .partition::<Vec<_>, _>(|(name, _)| name.starts_with('/'));
        environment.insert(PROJECTS, Item::Table(others.into_iter().collect()));
        overrides
            .into_iter()
            .map(|(repo_path, item)| {
                let key = under(PROJECTS, &repo_path);
                let table = self.table(key.trim_end_matches('.'), &item)?;
                Ok((repo_path, table))
            })
            .collect()
    }

    /// Gives the keys in `layer` that have an old name their new one.
    fn rename(&mut self, layer: &mut Table, prefix: &str) {
        for &(old, new) in &self.registry.renames {
            let Some(item) = remove(layer, old) else {
                continue;
            };
            let key = format!("{prefix}{old}");
            let warning = if find(layer, new.table, new.key).is_some() {
                let new = format!("{prefix}{new}");
                Warning::ReplacedKey { key, new }
            } else {
                insert(layer, new, item);
                let new = format!("{prefix}{new}");
                Warning::RenamedKey { key, new }
            };
            self.warnings.push(warning);
        }
    }

    /// Warns of the keys in `layer` that do nothing there. It is the Environment's settings, or
    /// one Project's overrides, whose keys start with `project`.
    fn inspect(&mut self, layer: &Table, project: Option<&str>) -> Result<(), SettingsError> {
        let prefix = project.unwrap_or_default();
        let tables = self.registry.tables();
        for (name, item) in layer {
            if !tables.contains(name) {
                self.inspect_key(None, name, prefix, project.is_some());
                continue;
            }
            for (key, _) in &self.table(&format!("{prefix}{name}"), item)? {
                let prefix = format!("{prefix}{name}.");
                self.inspect_key(Some(name), key, &prefix, project.is_some());
            }
        }
        Ok(())
    }

    fn inspect_key(&mut self, table: Option<&str>, key: &str, prefix: &str, in_project: bool) {
        let scope = self.registry.scope(table, key);
        let key = format!("{prefix}{}", Key::new(key));
        self.warnings.push(match scope {
            None => Warning::UnknownKey { key },
            Some(Scope::Environment) if in_project => Warning::EnvironmentOnly { key },
            Some(Scope::ProjectOnly) if !in_project => Warning::ProjectOnly { key },
            Some(_) => return,
        });
    }

    /// Reads every section: from the `environment`'s settings, or for a `project` from its
    /// overrides and then those. A project comes with what its keys start with.
    fn values(
        &mut self,
        environment: &Table,
        project: Option<(String, &Table)>,
    ) -> Result<Values, SettingsError> {
        let registry = self.registry;
        let mut values = Values::new();
        for entry in &registry.entries {
            let mut section = Table::new();
            let mut inherited = BTreeSet::new();
            for (key, scope) in &entry.keys {
                let overriding = project
                    .as_ref()
                    .filter(|_| *scope != Scope::Environment)
                    .and_then(|(_, table)| find(table, entry.table, key));
                let item = match overriding {
                    Some(item) => item,
                    None if *scope == Scope::ProjectOnly => continue,
                    None => match find(environment, entry.table, key) {
                        Some(item) => item,
                        None => continue,
                    },
                };
                if project.is_some() && overriding.is_none() {
                    inherited.insert(key.as_str());
                }
                section.insert(key, item.clone());
            }
            let mut prefix = project
                .as_ref()
                .map_or_else(String::new, |(prefix, _)| prefix.clone());
            if let Some(table) = entry.table {
                prefix.push_str(table);
                prefix.push('.');
            }
            let value = self.parse(&prefix, |unknown| {
                (entry.parse)(section, &mut |path| {
                    // It was warned of already, among the Environment's settings.
                    if !names(&path)
                        .first()
                        .is_some_and(|key| inherited.contains(key.as_str()))
                    {
                        unknown(path);
                    }
                })
            })?;
            values.insert(entry.type_id, value);
        }
        Ok(values)
    }

    /// Runs `parse`, which calls back with the path of each key it doesn't know, after `prefix`.
    fn parse<T>(
        &mut self,
        prefix: &str,
        parse: impl FnOnce(&mut dyn FnMut(Path<'_>)) -> Result<T, Error>,
    ) -> Result<T, SettingsError> {
        let warnings = &mut self.warnings;
        parse(&mut |path| {
            let key = format!("{prefix}{}", names(&path).join("."));
            warnings.push(Warning::UnknownKey { key });
        })
        .map_err(|error| self.refuse(error.span(), error.message()))
    }
}

/// The names on the way to `path`, as TOML writes them.
fn names(path: &Path<'_>) -> Vec<String> {
    let (parent, name) = match path {
        Path::Root => return Vec::new(),
        Path::Seq { parent, index } => (parent, index.to_string()),
        Path::Map { parent, key } => (parent, Key::new(key.as_str()).to_string()),
        Path::Some { parent }
        | Path::NewtypeStruct { parent }
        | Path::NewtypeVariant { parent } => return names(parent),
    };
    let mut names = names(parent);
    names.push(name);
    names
}

/// The value of `key` in the `table` of `layer`, or in `layer` itself.
fn find<'a>(layer: &'a Table, table: Option<&str>, key: &str) -> Option<&'a Item> {
    match table {
        Some(table) => layer.get(table)?.as_table_like()?.get(key),
        None => layer.get(key),
    }
}

/// Takes the value at `path` out of `layer`, and its table with it when that is then empty.
fn remove(layer: &mut Table, path: KeyPath) -> Option<Item> {
    let Some(name) = path.table else {
        return layer.remove(path.key);
    };
    let table = layer.get_mut(name)?.as_table_like_mut()?;
    let item = table.remove(path.key)?;
    if table.is_empty() {
        layer.remove(name);
    }
    Some(item)
}

/// Puts `item` at `path` in `layer`. It does nothing when something else is where its table
/// would be, which is a mistake that [`Loader::inspect`] finds.
fn insert(layer: &mut Table, path: KeyPath, item: Item) {
    let table: Option<&mut dyn TableLike> = match path.table {
        Some(table) => layer
            .entry(table)
            .or_insert_with(|| Item::Table(Table::new()))
            .as_table_like_mut(),
        None => Some(layer),
    };
    if let Some(table) = table {
        table.insert(path.key, item);
    }
}
