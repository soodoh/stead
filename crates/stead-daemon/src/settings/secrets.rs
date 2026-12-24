//! Steady's secret store, and the credentials in `steady.toml` that belong in it.
//!
//! The store is one JSON object, of the secrets by their names, in a file that only its owner may
//! read. Steady keeps secrets of its own there too, under [reserved](RESERVED_SECRET_PREFIX)
//! names, which only code in Steady can get at.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{File, Permissions};
use std::io::{self, ErrorKind, Read};
use std::ops::Range;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use serde_json::Value;
use stead_protocol::settings::RESERVED_SECRET_PREFIX;
use toml_edit::{Document, Item, TableLike};

use super::Registry;
use super::atomic::{self, Access};
use super::sections::{SecretReference, SecretValue};

/// The secret store. Its clones share it.
#[derive(Clone)]
pub struct SecretStore(Arc<Store>);

struct Store {
    path: PathBuf,
    /// Locked while the file is read, changed and written.
    changing: Mutex<()>,
}

/// The secrets, by their names.
type Secrets = BTreeMap<String, String>;

impl SecretStore {
    /// The store in the file at `path`, which there may not be yet. Steady makes one of these.
    pub fn new(path: PathBuf) -> Self {
        Self(Arc::new(Store {
            path,
            changing: Mutex::new(()),
        }))
    }

    /// The names of the secrets, without Steady's own.
    pub fn names(&self) -> io::Result<Vec<String>> {
        let names = self.read()?.into_keys();
        Ok(names.filter(|name| !is_reserved(name)).collect())
    }

    /// The secret `name`, if there is one. It can be one of Steady's own.
    pub fn get(&self, name: &str) -> io::Result<Option<String>> {
        Ok(self.read()?.remove(name))
    }

    /// Makes `value` the secret `name`. It can be one of Steady's own.
    pub fn set(&self, name: &str, value: &str) -> io::Result<()> {
        self.add(&Secrets::from([(name.to_owned(), value.to_owned())]))
    }

    /// Adds `secrets`, in place of any with the same names.
    pub(super) fn add(&self, secrets: &Secrets) -> io::Result<()> {
        self.change(|stored| {
            stored.extend(secrets.clone());
        })
    }

    /// Removes the secret `name`, and returns whether there was one.
    pub fn remove(&self, name: &str) -> io::Result<bool> {
        self.change(|stored| stored.remove(name).is_some())
    }

    /// What `value` stands for: the text itself, the variable of Steady's environment, or the
    /// secret in this store.
    pub fn resolve(&self, value: &SecretValue) -> Result<String, UnresolvedSecret> {
        match value {
            SecretValue::Plain(text) => Ok(text.clone()),
            SecretValue::Reference(SecretReference::Env(variable)) => std::env::var(variable)
                .map_err(|_| UnresolvedSecret::UnknownVariable(variable.clone())),
            SecretValue::Reference(SecretReference::Secret(name)) if is_reserved(name) => {
                Err(UnresolvedSecret::Reserved(name.clone()))
            }
            SecretValue::Reference(SecretReference::Secret(name)) => self
                .get(name)
                .map_err(|error| UnresolvedSecret::Unreadable(error.to_string()))?
                .ok_or_else(|| UnresolvedSecret::UnknownSecret(name.clone())),
        }
    }

    /// Every secret, Steady's own among them.
    pub(super) fn read(&self) -> io::Result<Secrets> {
        let mut file = match File::open(&self.0.path) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Secrets::new()),
            Err(error) => return Err(error),
        };
        // Such as in a copy that was put back.
        if file.metadata()?.permissions().mode() & 0o077 != 0 {
            file.set_permissions(Permissions::from_mode(0o600))?;
        }
        let mut text = String::new();
        file.read_to_string(&mut text)?;
        serde_json::from_str(&text).map_err(|error| {
            // The error itself could quote a secret.
            let message = format!("line {} isn't what Steady writes there", error.line());
            io::Error::new(ErrorKind::InvalidData, message)
        })
    }

    fn change<T>(&self, change: impl FnOnce(&mut Secrets) -> T) -> io::Result<T> {
        let changing = self.0.changing.lock();
        let _changing = changing.unwrap_or_else(PoisonError::into_inner);
        let old = self.read()?;
        let mut new = old.clone();
        let result = change(&mut new);
        if new != old {
            let mut text = serde_json::to_string_pretty(&new)?;
            text.push('\n');
            atomic::replace(&self.0.path, text.as_bytes(), Access::Private)?;
        }
        Ok(result)
    }
}

/// Whether `name` is for Steady's own secrets.
pub(super) fn is_reserved(name: &str) -> bool {
    name.starts_with(RESERVED_SECRET_PREFIX)
}

/// Why a [`SecretValue`] stands for nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UnresolvedSecret {
    /// Steady's environment doesn't have the variable, or it isn't text.
    UnknownVariable(String),
    /// The store has no such secret.
    UnknownSecret(String),
    /// The name is for Steady's own secrets, which settings can't have.
    Reserved(String),
    /// The store can't be read, for this reason.
    Unreadable(String),
}

impl fmt::Display for UnresolvedSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownVariable(name) => {
                write!(f, "Steady's environment has no variable `{name}`")
            }
            Self::UnknownSecret(name) => write!(f, "the secret store has no secret `{name}`"),
            Self::Reserved(name) => write!(f, "the secret `{name}` is Steady's own"),
            Self::Unreadable(reason) => write!(f, "the secret store can't be read: {reason}"),
        }
    }
}

impl std::error::Error for UnresolvedSecret {}

/// A `steady.toml` whose credentials have to go into the secret store.
pub struct MovedSecrets {
    /// The file's text, with a reference in place of each.
    pub text: String,
    /// The credentials, by the names that the references have.
    pub secrets: BTreeMap<String, String>,
}

impl Registry {
    /// Finds the credentials that `text`, a good `steady.toml`, has itself in settings that the
    /// schema marks with `x-sensitive`. Nothing else in the text changes. Without any, it returns
    /// `None`.
    ///
    /// Each is named for its setting, such as `profiles.work.api_key`. When `stored` has another
    /// secret with that name, a number behind it keeps them apart.
    pub fn move_secrets(
        &self,
        text: &str,
        stored: &BTreeMap<String, String>,
    ) -> Option<MovedSecrets> {
        // `toml_edit` doesn't count the mark where it says where things are.
        let (mark, text) = super::edit::split_mark(text);
        let document = Document::parse(text).ok()?;
        let mut found = Vec::new();
        let mut finder = Finder {
            root: self.schema(),
            path: Vec::new(),
            found: &mut found,
        };
        finder.in_table(self.schema(), document.as_table());
        if found.is_empty() {
            return None;
        }

        found.sort_by_key(|literal| literal.span.start);
        // More than one alternative in the schema can lead to the same setting.
        found.dedup_by_key(|literal| literal.span.start);
        let mut secrets = Secrets::new();
        let mut new = mark.to_owned();
        let mut kept_from = 0;
        for Literal {
            setting,
            value,
            span,
        } in found
        {
            let name = (1..)
                .map(|number| match number {
                    1 => setting.clone(),
                    _ => format!("{setting}-{number}"),
                })
                .find(|name| {
                    let taken = secrets.get(name).or_else(|| stored.get(name));
                    taken.is_none_or(|taken| *taken == value)
                })
                .expect("there is always another number");
            let reference = toml_edit::Value::from(name.as_str());
            new.push_str(&text[kept_from..span.start]);
            new.push_str(&format!("{{ secret = {reference} }}"));
            kept_from = span.end;
            secrets.insert(name, value);
        }
        new.push_str(&text[kept_from..]);
        Some(MovedSecrets { text: new, secrets })
    }
}

/// A credential in the file itself.
struct Literal {
    /// The setting, with dots between its names.
    setting: String,
    value: String,
    /// Where it is, with its quotes.
    span: Range<usize>,
}

/// Goes through a file and its schema side by side. It doesn't look inside arrays, where no
/// setting is sensitive.
struct Finder<'a> {
    /// The whole schema, which has the definitions that parts of it refer to.
    root: &'a Value,
    /// The names on the way to where it is.
    path: Vec<String>,
    found: &'a mut Vec<Literal>,
}

impl Finder<'_> {
    /// Looks through `table`, which `schema` describes.
    fn in_table(&mut self, schema: &Value, table: &dyn TableLike) {
        for schema in alternatives(self.root, schema) {
            for (name, item) in table.iter() {
                let property = schema
                    .get("properties")
                    .and_then(|properties| properties.get(name))
                    .or_else(|| schema.get("additionalProperties"));
                if let Some(property) = property {
                    self.path.push(name.to_owned());
                    self.in_item(property, item);
                    self.path.pop();
                }
            }
        }
    }

    fn in_item(&mut self, schema: &Value, item: &Item) {
        let Some(table) = item.as_table_like() else {
            if is_sensitive(schema) {
                self.add(item);
            }
            return;
        };
        if !is_sensitive(schema) {
            self.in_table(schema, table);
            return;
        }
        // A table of secrets, or else a reference to one.
        if alternatives(self.root, schema)
            .iter()
            .any(|schema| schema.get("additionalProperties").is_some())
        {
            for (name, item) in table.iter() {
                self.path.push(name.to_owned());
                self.add(item);
                self.path.pop();
            }
        }
    }

    /// Adds `item` if it is a text. An empty one gives nothing away.
    fn add(&mut self, item: &Item) {
        if let (Some(value), Some(span)) = (item.as_str(), item.span())
            && !value.is_empty()
        {
            self.found.push(Literal {
                setting: self.path.join("."),
                value: value.to_owned(),
                span,
            });
        }
    }
}

fn is_sensitive(schema: &Value) -> bool {
    schema.get("x-sensitive") == Some(&Value::Bool(true))
}

/// The schemas that `schema` stands for: itself, what it refers to in `root`, or each that it
/// gives the choice of.
fn alternatives<'a>(root: &'a Value, schema: &'a Value) -> Vec<&'a Value> {
    let definition = schema
        .get("$ref")
        .and_then(Value::as_str)
        .and_then(|reference| root.pointer(reference.strip_prefix('#')?));
    let choices = schema.get("anyOf").and_then(Value::as_array);
    let mut all = vec![schema];
    for schema in definition.into_iter().chain(choices.into_iter().flatten()) {
        all.extend(alternatives(root, schema));
    }
    all
}
