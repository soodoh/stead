//! From the text of a `steady.toml` to the settings that apply.

use std::any::TypeId;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::ops::Range;

use serde_ignored::Path;
use stead_harness::catalogue;
use toml_edit::de::Error;
use toml_edit::{Document, Item, Key, Table, TableLike};

use super::registry::{KeyPath, PROFILES, PROJECTS, Registry, Scope, parse};
use super::sections::{DefaultModel, Profile, Threads};
use super::{Settings, SettingsError, Values, Warning};
use crate::model_options::{Defaults, LeftOut};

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
        let mut environment = Layer {
            key: None,
            table: environment,
        };

        loader.rename(&mut environment)?;
        loader.inspect(&environment)?;
        for (repo_path, layer) in &mut overrides {
            if !projects.contains(repo_path) {
                let repo_path = repo_path.clone();
                loader
                    .warnings
                    .push(Warning::UnmatchedProject { repo_path });
            }
            loader.rename(layer)?;
            loader.inspect(layer)?;
        }

        let values = loader.values(&environment, None)?;
        let mut default_models = vec![(None, default_model(&values))];
        let projects = overrides
            .into_iter()
            .map(|(repo_path, layer)| {
                let values = loader.values(&environment, Some(&layer))?;
                // One that it inherits is warned of already.
                if layer.get(Some("threads"), "default_model").is_some() {
                    default_models.push((layer.key.clone(), default_model(&values)));
                }
                Ok((repo_path, values))
            })
            .collect::<Result<_, _>>()?;
        let profiles: BTreeMap<String, Profile> = profiles
            .iter()
            .map(|(slug, item)| {
                let key = dotted(PROFILES, slug);
                let table = loader.table(&key, item)?;
                let profile = loader.parse(&format!("{key}."), |unknown| parse(table, unknown))?;
                Ok((slug.to_owned(), profile))
            })
            .collect::<Result<_, _>>()?;
        for (scope, default) in &default_models {
            if let Some(default) = default {
                loader.check_options(scope.as_deref(), default, &profiles);
            }
        }
        Ok(Settings {
            environment: values,
            projects,
            profiles,
            warnings: loader.warnings,
        })
    }
}

/// The `threads.default_model` in these values, if the registry has one.
fn default_model(values: &Values) -> Option<DefaultModel> {
    let threads: &Threads = values.get(&TypeId::of::<Threads>())?.downcast_ref()?;
    threads.default_model.clone()
}

/// The key of `name` in `table`, as TOML writes it.
fn dotted(table: &str, name: &str) -> String {
    format!("{table}.{}", Key::new(name))
}

/// The settings that one scope has in the file.
struct Layer {
    /// The key of a Project's overrides, or `None` for the Environment's settings.
    key: Option<String>,
    table: Table,
}

impl Layer {
    /// What the file calls `path` in this layer.
    fn name(&self, path: impl fmt::Display) -> String {
        match &self.key {
            Some(key) => format!("{key}.{path}"),
            None => path.to_string(),
        }
    }

    /// The value of `key` in `table`, or in the layer itself.
    fn get(&self, table: Option<&str>, key: &str) -> Option<&Item> {
        match table {
            Some(table) => self.table.get(table)?.as_table_like()?.get(key),
            None => self.table.get(key),
        }
    }

    /// Takes the value at `path` out, and its table with it when that is then empty.
    fn remove(&mut self, path: KeyPath) -> Option<Item> {
        let Some(name) = path.table else {
            return self.table.remove(path.key);
        };
        let table = self.table.get_mut(name)?.as_table_like_mut()?;
        let item = table.remove(path.key)?;
        if table.is_empty() {
            self.table.remove(name);
        }
        Some(item)
    }

    /// Puts `item` at `path`. It does nothing when something else is where its table would be,
    /// which is a mistake that [`Loader::inspect`] finds.
    fn insert(&mut self, path: KeyPath, item: Item) {
        let table: Option<&mut dyn TableLike> = match path.table {
            Some(table) => self
                .table
                .entry(table)
                .or_insert_with(|| Item::Table(Table::new()))
                .as_table_like_mut(),
            None => Some(&mut self.table),
        };
        if let Some(table) = table {
            table.insert(path.key, item);
        }
    }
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

    /// Takes the Projects' overrides out of the Environment's settings, by the paths of their
    /// repositories. The other keys in `projects` stay there.
    fn take_overrides(
        &self,
        environment: &mut Table,
    ) -> Result<BTreeMap<String, Layer>, SettingsError> {
        let Some(item) = environment.get(PROJECTS) else {
            return Ok(BTreeMap::new());
        };
        let (overrides, others) = self
            .table(PROJECTS, item)?
            .into_iter()
            .partition::<Vec<_>, _>(|(name, _)| name.starts_with('/'));
        environment.insert(PROJECTS, Item::Table(others.into_iter().collect()));
        overrides
            .into_iter()
            .map(|(repo_path, item)| {
                let key = dotted(PROJECTS, &repo_path);
                let table = self.table(&key, &item)?;
                let key = Some(key);
                Ok((repo_path, Layer { key, table }))
            })
            .collect()
    }

    /// Gives the keys in `layer` that have an old name their new one.
    fn rename(&mut self, layer: &mut Layer) -> Result<(), SettingsError> {
        for &(old, new) in &self.registry.renames {
            let Some(item) = layer.remove(old) else {
                continue;
            };
            let key = layer.name(old);
            let new_key = layer.name(new);
            self.warnings
                .push(if layer.get(new.table, new.key).is_some() {
                    self.check(new.table, new.key, &item)?;
                    Warning::ReplacedKey { key, new: new_key }
                } else {
                    layer.insert(new, item);
                    Warning::RenamedKey { key, new: new_key }
                });
        }
        Ok(())
    }

    /// Warns of the keys in `layer` that do nothing there.
    fn inspect(&mut self, layer: &Layer) -> Result<(), SettingsError> {
        let tables = self.registry.tables();
        for (name, item) in &layer.table {
            if !tables.contains(name) {
                self.inspect_key(layer, None, name, item)?;
                continue;
            }
            for (key, item) in &self.table(&layer.name(name), item)? {
                self.inspect_key(layer, Some(name), key, item)?;
            }
        }
        Ok(())
    }

    fn inspect_key(
        &mut self,
        layer: &Layer,
        table: Option<&str>,
        key: &str,
        item: &Item,
    ) -> Result<(), SettingsError> {
        let name = layer.name(match table {
            Some(table) => dotted(table, key),
            None => Key::new(key).to_string(),
        });
        let in_project = layer.key.is_some();
        let warning = match self.registry.scope(table, key) {
            None => Warning::UnknownKey { key: name },
            Some(Scope::Environment) if in_project => Warning::EnvironmentOnly { key: name },
            Some(Scope::ProjectOnly) if !in_project => Warning::ProjectOnly { key: name },
            Some(_) => return Ok(()),
        };
        self.check(table, key, item)?;
        self.warnings.push(warning);
        Ok(())
    }

    /// Warns of the options in the `threads.default_model` of a `scope` that its profile's Harness
    /// can't have.
    fn check_options(
        &mut self,
        scope: Option<&str>,
        default: &DefaultModel,
        profiles: &BTreeMap<String, Profile>,
    ) {
        let slug = &default.profile;
        let named = profiles.get(slug).and_then(|it| it.harness.as_deref());
        // A Thread can't run under a profile whose Harness Stead doesn't know.
        let Some(harness) = catalogue::harness(named.unwrap_or(slug)) else {
            return;
        };
        for LeftOut { key, reason } in Defaults::of(default, harness, |_| true).left_out {
            self.warnings
                .push(Warning::unusable_option(scope, &key, reason));
        }
    }

    /// Refuses the file when `item`, which is ignored, is not a value that the setting `key` in
    /// `table` can have. There may be no such setting.
    fn check(&self, table: Option<&str>, key: &str, item: &Item) -> Result<(), SettingsError> {
        let Some(entry) = self.registry.entry(table, key) else {
            return Ok(());
        };
        let mut section = Table::new();
        section.insert(key, item.clone());
        match (entry.parse)(section, &mut |_| {}) {
            Ok(_) => Ok(()),
            Err(error) => Err(self.refuse(error.span(), error.message())),
        }
    }

    /// Reads every section: from the `environment`, or for a `project` from its overrides and
    /// then the `environment`.
    fn values(
        &mut self,
        environment: &Layer,
        project: Option<&Layer>,
    ) -> Result<Values, SettingsError> {
        let registry = self.registry;
        let mut values = Values::new();
        for entry in &registry.entries {
            let mut section = Table::new();
            let mut inherited = BTreeSet::new();
            for (key, scope) in &entry.keys {
                let overriding = project
                    .filter(|_| *scope != Scope::Environment)
                    .and_then(|project| project.get(entry.table, key));
                let item = match overriding {
                    Some(item) => item,
                    None if *scope == Scope::ProjectOnly => continue,
                    None => match environment.get(entry.table, key) {
                        Some(item) => item,
                        None => continue,
                    },
                };
                if project.is_some() && overriding.is_none() {
                    inherited.insert(key.as_str());
                }
                section.insert(key, item.clone());
            }
            let prefix = project.unwrap_or(environment).name(match entry.table {
                Some(table) => format!("{table}."),
                None => String::new(),
            });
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
