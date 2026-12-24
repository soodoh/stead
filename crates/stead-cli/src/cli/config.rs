//! `stead config …`: read, change, edit, and inspect the schema of Steady (`steady.toml`) or
//! Device (`config.toml`) settings.

use std::io::Write;

use clap::builder::NonEmptyStringValueParser;
use clap::{Args, Subcommand};
use serde_json::{Map, Value as Json, json};
use stead_protocol::request::{ErrorCode, Outcome, RequestBody, ResponseBody};
use stead_protocol::settings::{SettingsEdit, SettingsRevision, SettingsScope};
use toml_edit::{Document, Item, Value as TomlValue};

use super::link::{Failure, Link, unexpected_response, write_line};
use super::{Cli, ExitStatus, thread};
use crate::config::{self, ClientFiles, ConfigFile, Edit, EditError, Revision};
use crate::editor::{
    CasTarget, EditOutcome, EditorError, EditorOptions, SubmitResult, edit_with_editor,
};

const SECRET_STORE_CAVEAT: &str =
    "(If the edit included a credential literal, it may already be in the secret store.)";

/// Arguments for `stead config`.
#[derive(Clone, Debug, PartialEq, Eq, Args)]
pub struct ConfigArgs {
    /// Target this Device's `config.toml` instead of Steady's `steady.toml`.
    #[arg(long, global = true)]
    pub device: bool,

    /// What to do with settings.
    #[command(subcommand)]
    pub action: ConfigAction,
}

/// Subcommands of `stead config`.
#[derive(Clone, Debug, PartialEq, Eq, Subcommand)]
pub enum ConfigAction {
    /// Read a setting's value.
    Get {
        /// Dotted TOML key (quote segments with spaces or dots, for example `keys.global."prefix N"`).
        key: String,
        /// Read a Project's override (falling back to the Environment's value).
        #[arg(long, value_name = "PATH", value_parser = NonEmptyStringValueParser::new())]
        project: Option<String>,
    },
    /// Set a setting's value.
    Set {
        /// Dotted TOML key (quote segments with spaces or dots).
        key: String,
        /// Value as JSON, TOML, or a plain string (null is refused).
        value: String,
        /// Set a Project override instead of the Environment's value.
        #[arg(long, value_name = "PATH", value_parser = NonEmptyStringValueParser::new())]
        project: Option<String>,
    },
    /// Edit the settings file in `$EDITOR` with compare-and-swap.
    Edit,
    /// Print the JSON Schema suitable for taplo.
    Schema,
}

/// Runs `stead config --device …` directly against this Device's `config.toml`.
pub(super) fn run_device(
    args: &ConfigArgs,
    cli: &Cli,
    stdout: &mut impl Write,
) -> Result<ExitStatus, Failure> {
    match &args.action {
        ConfigAction::Schema => {
            let schema = config::schema().to_value();
            print_pretty_json(stdout, &schema)?;
            Ok(ExitStatus::Ok)
        }
        ConfigAction::Get { key, project } => {
            reject_device_project(project.as_deref())?;
            let segments = parse_key(key)?;
            let files = ClientFiles::from_env()
                .map_err(|error| Failure::request(format!("can't locate config.toml: {error}")))?;
            let file = ConfigFile::open(files.config);
            if let Some(error) = file.error() {
                return Err(Failure::request(format!("config.toml is invalid: {error}")));
            }
            let effective = serde_json::to_value(&file.current().config)
                .map_err(|error| Failure::request(format!("can't encode config: {error}")))?;
            let schema = config::schema().to_value();
            let lookup = schema_lookup(&schema, &segments, false);
            let value = match lookup_json(&effective, &segments) {
                Some(Json::Null) => return report_unset(cli, stdout, key),
                Some(value) => value.clone(),
                None => {
                    let (_, raw) = file.read_text().map_err(|error| {
                        Failure::request(format!("can't read config.toml: {error}"))
                    })?;
                    let doc = Document::parse(&raw).map_err(|error| {
                        Failure::request(format!("config.toml is invalid: {error}"))
                    })?;
                    match lookup_toml_json(doc.as_item(), &segments) {
                        Some(value) => value,
                        None => return missing_or_default(cli, stdout, key, lookup.as_ref()),
                    }
                }
            };
            print_value(stdout, cli.json, &value)?;
            Ok(ExitStatus::Ok)
        }
        ConfigAction::Set {
            key,
            value,
            project,
        } => {
            reject_device_project(project.as_deref())?;
            let segments = parse_key(key)?;
            let schema = config::schema().to_value();
            let Some(_info) = schema_lookup(&schema, &segments, false) else {
                return Err(Failure::request(format!("unknown setting `{key}`")));
            };
            let json_value = parse_value(value)?;
            let toml_value = json_to_toml_value(&json_value)?;
            let files = ClientFiles::from_env()
                .map_err(|error| Failure::request(format!("can't locate config.toml: {error}")))?;
            let mut file = ConfigFile::open(files.config);
            file.edit(file.revision(), &[Edit::set(segments, toml_value)])
                .map_err(|error| Failure::request(error.to_string()))?;
            report_set(
                cli,
                stdout,
                key,
                &json_value,
                SetTarget::Device,
                &schema,
                None,
            )?;
            Ok(ExitStatus::Ok)
        }
        ConfigAction::Edit => {
            let files = ClientFiles::from_env()
                .map_err(|error| Failure::request(format!("can't locate config.toml: {error}")))?;
            let mut file = ConfigFile::open(files.config);
            let mut target = DeviceConfigTarget { file: &mut file };
            let outcome = edit_with_editor(&mut target, &EditorOptions::toml("config"))
                .map_err(|error| Failure::request(error.to_string()))?;
            match outcome {
                EditOutcome::Saved(_) => report_edit(cli, stdout, true, None, "config.toml")?,
                EditOutcome::Unchanged => report_edit(cli, stdout, false, None, "config.toml")?,
            }
            Ok(ExitStatus::Ok)
        }
    }
}

/// Runs `stead config …` against Steady's `steady.toml` over `link`.
pub(super) fn run_env(
    args: &ConfigArgs,
    cli: &Cli,
    link: &mut Link<'_>,
    stdout: &mut impl Write,
) -> Result<ExitStatus, Failure> {
    match &args.action {
        ConfigAction::Schema => {
            let schema = fetch_schema(link)?;
            print_pretty_json(stdout, &schema)?;
            Ok(ExitStatus::Ok)
        }
        ConfigAction::Get { key, project } => {
            let segments = parse_key(key)?;
            let schema = fetch_schema(link)?;
            let (_, text) = fetch_text(link)?;
            let doc = Document::parse(&text)
                .map_err(|error| Failure::request(format!("steady.toml is invalid: {error}")))?;
            let project_path = project.as_deref().map(thread::absolute).transpose()?;
            let (lookup, raw_value) = if let Some(repo_path) = &project_path {
                let info = require_schema_key(&schema, &segments, key, true)?;
                let mut project_path_segments = vec!["projects".to_owned(), repo_path.clone()];
                project_path_segments.extend(segments.iter().cloned());
                let overridden = lookup_toml_json(doc.as_item(), &project_path_segments);
                let value = match overridden {
                    Some(value) => Some(value),
                    None if info.project_only => None,
                    None => lookup_toml_json(doc.as_item(), &segments),
                };
                (Some(info), value)
            } else {
                let info = schema_lookup(&schema, &segments, false);
                let value = lookup_toml_json(doc.as_item(), &segments);
                (info, value)
            };

            let value = match raw_value {
                Some(value) => value,
                None => return missing_or_default(cli, stdout, key, lookup.as_ref()),
            };
            let value = match &lookup {
                Some(info) => redact_value(&schema, &info.node, &value, info.sensitive),
                None => value,
            };
            print_value(stdout, cli.json, &value)?;
            Ok(ExitStatus::Ok)
        }
        ConfigAction::Set {
            key,
            value,
            project,
        } => {
            let segments = parse_key(key)?;
            let schema = fetch_schema(link)?;
            let project_path = project.as_deref().map(thread::absolute).transpose()?;
            let info = require_schema_key(&schema, &segments, key, project_path.is_some())?;
            let json_value = parse_value(value)?;
            let scope = match &project_path {
                Some(repo_path) => SettingsScope::Project {
                    repo_path: repo_path.clone(),
                },
                None => SettingsScope::Environment,
            };
            let (base, _) = fetch_text(link)?;
            let body = RequestBody::SettingsEdit {
                base,
                edits: vec![SettingsEdit::Set {
                    scope,
                    key: segments,
                    value: json_value.clone(),
                }],
            };
            let outcome = link.request_outcome(body, |_| {})?;
            let revision = match outcome {
                Outcome::Result(ResponseBody::SettingsWritten { revision }) => revision,
                Outcome::Result(_) => return Err(unexpected_response()),
                Outcome::Error(error) => {
                    let message = match error.code {
                        ErrorCode::SettingsConflict | ErrorCode::SettingsFileFailed => {
                            format!("{} {SECRET_STORE_CAVEAT}", error.message)
                        }
                        _ => error.message,
                    };
                    return Err(Failure::request(message));
                }
            };
            report_set(
                cli,
                stdout,
                key,
                &json_value,
                SetTarget::Env {
                    project: project_path.as_deref(),
                    revision: &revision,
                },
                &schema,
                Some(&info),
            )?;
            Ok(ExitStatus::Ok)
        }
        ConfigAction::Edit => {
            let mut target = EnvSettingsTarget { link };
            let outcome = edit_with_editor(&mut target, &EditorOptions::toml("steady"))
                .map_err(|error| Failure::request(error.to_string()))?;
            match outcome {
                EditOutcome::Saved(revision) => {
                    report_edit(cli, stdout, true, Some(&revision), "steady.toml")?
                }
                EditOutcome::Unchanged => report_edit(cli, stdout, false, None, "steady.toml")?,
            }
            Ok(ExitStatus::Ok)
        }
    }
}

struct DeviceConfigTarget<'a> {
    file: &'a mut ConfigFile,
}

impl CasTarget for DeviceConfigTarget<'_> {
    type Revision = Revision;

    fn load(&mut self) -> Result<(Self::Revision, String), EditorError> {
        self.file
            .read_text()
            .map_err(|error| EditorError::Target(format!("can't read config.toml: {error}")))
    }

    fn replace(
        &mut self,
        base: &Self::Revision,
        text: &str,
    ) -> Result<SubmitResult<Self::Revision>, EditorError> {
        match self.file.replace(*base, text) {
            Ok(()) => Ok(SubmitResult::Saved(self.file.revision())),
            Err(EditError::Conflict) => Ok(SubmitResult::Conflict {
                message: "config.toml changed while you were editing it".to_owned(),
            }),
            Err(EditError::Refused(error)) => Ok(SubmitResult::Invalid {
                message: error.summary(),
            }),
            Err(EditError::NotATable(path)) => Ok(SubmitResult::Invalid {
                message: format!("`{path}` is a value, not a table"),
            }),
            Err(EditError::Io(error)) => Err(EditorError::Target(format!(
                "can't write config.toml: {error}"
            ))),
        }
    }
}

struct EnvSettingsTarget<'a, 'c> {
    link: &'a mut Link<'c>,
}

impl CasTarget for EnvSettingsTarget<'_, '_> {
    type Revision = SettingsRevision;

    fn load(&mut self) -> Result<(Self::Revision, String), EditorError> {
        fetch_text(self.link).map_err(|failure| {
            EditorError::Target(
                failure
                    .message
                    .unwrap_or_else(|| "can't read steady.toml".to_owned()),
            )
        })
    }

    fn replace(
        &mut self,
        base: &Self::Revision,
        text: &str,
    ) -> Result<SubmitResult<Self::Revision>, EditorError> {
        let body = RequestBody::SettingsReplace {
            base: base.clone(),
            text: text.to_owned(),
        };
        let outcome = self.link.request_outcome(body, |_| {}).map_err(|failure| {
            EditorError::Target(
                failure
                    .message
                    .unwrap_or_else(|| "can't update steady.toml".to_owned()),
            )
        })?;
        match outcome {
            Outcome::Result(ResponseBody::SettingsWritten { revision }) => {
                Ok(SubmitResult::Saved(revision))
            }
            Outcome::Result(_) => Err(EditorError::Target(
                unexpected_response().message.unwrap_or_default(),
            )),
            Outcome::Error(error) => match error.code {
                ErrorCode::SettingsConflict => Ok(SubmitResult::Conflict {
                    message: format!("{} {SECRET_STORE_CAVEAT}", error.message),
                }),
                ErrorCode::InvalidSettings => Ok(SubmitResult::Invalid {
                    message: error.message,
                }),
                ErrorCode::SettingsFileFailed => Err(EditorError::Target(format!(
                    "{} {SECRET_STORE_CAVEAT}",
                    error.message
                ))),
                _ => Err(EditorError::Target(error.message)),
            },
        }
    }
}

fn fetch_schema(link: &mut Link<'_>) -> Result<Json, Failure> {
    let ResponseBody::SettingsSchema { schema } = link.call(RequestBody::SettingsSchema, |_| {})?
    else {
        return Err(unexpected_response());
    };
    Ok(schema)
}

fn fetch_text(link: &mut Link<'_>) -> Result<(SettingsRevision, String), Failure> {
    let ResponseBody::SettingsText { revision, text } =
        link.call(RequestBody::SettingsText, |_| {})?
    else {
        return Err(unexpected_response());
    };
    Ok((revision, text))
}

fn reject_device_project(project: Option<&str>) -> Result<(), Failure> {
    if project.is_some() {
        return Err(Failure::request(
            "--project cannot be combined with --device",
        ));
    }
    Ok(())
}

fn parse_key(raw: &str) -> Result<Vec<String>, Failure> {
    let keys = toml_edit::Key::parse(raw)
        .map_err(|error| Failure::request(format!("invalid key `{raw}`: {error}")))?;
    if keys.is_empty() {
        return Err(Failure::request("the key cannot be empty"));
    }
    Ok(keys.into_iter().map(|key| key.get().to_owned()).collect())
}

fn parse_value(raw: &str) -> Result<Json, Failure> {
    if let Ok(value) = serde_json::from_str::<Json>(raw) {
        if value.is_null() {
            return Err(Failure::request("TOML does not support null values"));
        }
        return Ok(value);
    }
    if let Ok(doc) = Document::parse(format!("v = {raw}"))
        && let Some(item) = doc.get("v")
        && let Some(value) = toml_item_to_json(item)
    {
        return Ok(value);
    }
    Ok(Json::String(raw.to_owned()))
}

fn json_to_toml_value(value: &Json) -> Result<TomlValue, Failure> {
    match value {
        Json::Null => Err(Failure::request("TOML does not support null values")),
        Json::Bool(b) => Ok(TomlValue::from(*b)),
        Json::Number(number) => {
            if let Some(i) = number.as_i64() {
                Ok(TomlValue::from(i))
            } else if number.is_f64() {
                let f = number
                    .as_f64()
                    .ok_or_else(|| Failure::request("number is out of range for TOML"))?;
                Ok(TomlValue::from(f))
            } else {
                Err(Failure::request("number is out of range for TOML"))
            }
        }
        Json::String(text) => Ok(TomlValue::from(text.as_str())),
        Json::Array(items) => {
            let mut array = toml_edit::Array::new();
            for item in items {
                array.push(json_to_toml_value(item)?);
            }
            Ok(TomlValue::Array(array))
        }
        Json::Object(entries) => {
            let mut table = toml_edit::InlineTable::new();
            for (key, value) in entries {
                table.insert(key, json_to_toml_value(value)?);
            }
            Ok(TomlValue::InlineTable(table))
        }
    }
}

fn toml_item_to_json(item: &Item) -> Option<Json> {
    match item {
        Item::None => None,
        Item::Value(value) => toml_value_to_json(value),
        Item::Table(table) => {
            let mut map = Map::new();
            for (key, item) in table {
                if let Some(value) = toml_item_to_json(item) {
                    map.insert(key.to_owned(), value);
                }
            }
            Some(Json::Object(map))
        }
        Item::ArrayOfTables(tables) => {
            let items: Option<Vec<Json>> = tables
                .iter()
                .map(|table| {
                    let mut map = Map::new();
                    for (key, item) in table {
                        map.insert(key.to_owned(), toml_item_to_json(item)?);
                    }
                    Some(Json::Object(map))
                })
                .collect();
            items.map(Json::Array)
        }
    }
}

fn toml_value_to_json(value: &TomlValue) -> Option<Json> {
    match value {
        TomlValue::String(s) => Some(Json::String(s.value().clone())),
        TomlValue::Integer(i) => Some(Json::Number((*i.value()).into())),
        TomlValue::Float(f) => serde_json::Number::from_f64(*f.value()).map(Json::Number),
        TomlValue::Boolean(b) => Some(Json::Bool(*b.value())),
        TomlValue::Datetime(d) => Some(Json::String(d.value().to_string())),
        TomlValue::Array(array) => {
            let items: Option<Vec<Json>> = array.iter().map(toml_value_to_json).collect();
            items.map(Json::Array)
        }
        TomlValue::InlineTable(table) => {
            let mut map = Map::new();
            for (key, value) in table {
                map.insert(key.to_owned(), toml_value_to_json(value)?);
            }
            Some(Json::Object(map))
        }
    }
}

fn lookup_json<'a>(root: &'a Json, segments: &[String]) -> Option<&'a Json> {
    let mut current = root;
    for segment in segments {
        current = current.as_object()?.get(segment)?;
    }
    Some(current)
}

fn lookup_toml_json(root: &Item, segments: &[String]) -> Option<Json> {
    let mut current = root;
    for segment in segments {
        current = current.as_table_like()?.get(segment)?;
    }
    toml_item_to_json(current)
}

struct SchemaKeyInfo {
    node: Json,
    default: Option<Json>,
    sensitive: bool,
    project_only: bool,
}

fn require_schema_key(
    schema: &Json,
    segments: &[String],
    key: &str,
    project_scope: bool,
) -> Result<SchemaKeyInfo, Failure> {
    if let Some(info) = schema_lookup(schema, segments, project_scope) {
        return Ok(info);
    }
    if project_scope && schema_lookup(schema, segments, false).is_some() {
        return Err(Failure::request(format!(
            "`{key}` is not a Project setting"
        )));
    }
    Err(Failure::request(format!("unknown setting `{key}`")))
}

fn missing_or_default(
    cli: &Cli,
    stdout: &mut impl Write,
    key: &str,
    lookup: Option<&SchemaKeyInfo>,
) -> Result<ExitStatus, Failure> {
    match lookup.and_then(|info| info.default.clone()) {
        Some(default) => {
            print_value(stdout, cli.json, &default)?;
            Ok(ExitStatus::Ok)
        }
        None if lookup.is_some() => report_unset(cli, stdout, key),
        None => Err(Failure::request(format!("unknown setting `{key}`"))),
    }
}

fn is_secret_reference(map: &Map<String, Json>) -> bool {
    map.len() == 1
        && (map.get("secret").is_some_and(Json::is_string)
            || map.get("env").is_some_and(Json::is_string))
}

fn redact_value(root: &Json, node: &Json, value: &Json, inherited_sensitive: bool) -> Json {
    let node = resolve_ref(root, node);
    let sensitive =
        inherited_sensitive || node.get("x-sensitive").and_then(Json::as_bool) == Some(true);
    match value {
        Json::String(_) if sensitive => Json::String("<redacted>".to_owned()),
        Json::Object(map) => {
            if sensitive && is_secret_reference(map) {
                return value.clone();
            }
            let mut out = Map::new();
            for (k, v) in map {
                let child = node
                    .get("properties")
                    .and_then(|p| p.get(k))
                    .or_else(|| node.get("additionalProperties").filter(|a| a.is_object()))
                    .unwrap_or(node);
                out.insert(k.clone(), redact_value(root, child, v, sensitive));
            }
            Json::Object(out)
        }
        other => other.clone(),
    }
}

fn schema_lookup(root: &Json, segments: &[String], project_scope: bool) -> Option<SchemaKeyInfo> {
    let start = if project_scope {
        root.get("properties")?
            .get("projects")?
            .get("additionalProperties")?
    } else {
        root
    };
    schema_walk(root, start, segments, false, false, None, 0)
}

fn resolve_ref<'a>(root: &'a Json, mut node: &'a Json) -> &'a Json {
    for _ in 0..16 {
        let Some(reference) = node.get("$ref").and_then(Json::as_str) else {
            return node;
        };
        let Some(name) = reference.strip_prefix("#/$defs/") else {
            return node;
        };
        let Some(target) = root.get("$defs").and_then(|defs| defs.get(name)) else {
            return node;
        };
        node = target;
    }
    node
}

fn schema_walk(
    root: &Json,
    node: &Json,
    segments: &[String],
    mut sensitive: bool,
    mut project_only: bool,
    inherited_default: Option<&Json>,
    depth: usize,
) -> Option<SchemaKeyInfo> {
    if depth > 32 {
        return None;
    }
    let node = resolve_ref(root, node);
    if node.get("x-sensitive").and_then(Json::as_bool) == Some(true) {
        sensitive = true;
    }
    if node.get("x-project").and_then(Json::as_str) == Some("only") {
        project_only = true;
    }
    let default = node.get("default").or(inherited_default);
    let Some((first, rest)) = segments.split_first() else {
        return Some(SchemaKeyInfo {
            node: node.clone(),
            default: default.cloned(),
            sensitive,
            project_only,
        });
    };
    let next_default = default.and_then(|value| value.as_object()?.get(first));

    if let Some(child) = node.get("properties").and_then(|p| p.get(first)) {
        return schema_walk(
            root,
            child,
            rest,
            sensitive,
            project_only,
            next_default,
            depth + 1,
        );
    }
    if let Some(additional) = node.get("additionalProperties") {
        if additional.is_object() {
            return schema_walk(
                root,
                additional,
                rest,
                sensitive,
                project_only,
                next_default,
                depth + 1,
            );
        }
        if additional.as_bool() == Some(true) {
            return Some(SchemaKeyInfo {
                node: additional.clone(),
                default: next_default.and_then(|d| lookup_json(d, rest)).cloned(),
                sensitive,
                project_only,
            });
        }
    }
    for combiner in ["anyOf", "oneOf", "allOf"] {
        if let Some(branches) = node.get(combiner).and_then(Json::as_array) {
            for branch in branches {
                if let Some(info) = schema_walk(
                    root,
                    branch,
                    segments,
                    sensitive,
                    project_only,
                    default,
                    depth + 1,
                ) {
                    return Some(info);
                }
            }
        }
    }
    None
}

fn report_unset(cli: &Cli, stdout: &mut impl Write, key: &str) -> Result<ExitStatus, Failure> {
    if cli.json {
        write_line(stdout, "null")?;
        Ok(ExitStatus::NegativeAnswer)
    } else {
        Err(Failure {
            status: ExitStatus::NegativeAnswer,
            message: (!cli.quiet).then(|| format!("stead: `{key}` is not set")),
        })
    }
}

enum SetTarget<'a> {
    Device,
    Env {
        project: Option<&'a str>,
        revision: &'a SettingsRevision,
    },
}

fn report_set(
    cli: &Cli,
    stdout: &mut impl Write,
    key: &str,
    value: &Json,
    target: SetTarget<'_>,
    schema: &Json,
    info: Option<&SchemaKeyInfo>,
) -> Result<(), Failure> {
    let shown = match info {
        Some(info) => redact_value(schema, &info.node, value, info.sensitive),
        None => value.clone(),
    };
    let hidden_scalar = info.is_some_and(|i| i.sensitive) && value.is_string();
    if cli.json {
        let mut obj = Map::new();
        obj.insert("key".to_owned(), Json::String(key.to_owned()));
        obj.insert("value".to_owned(), shown);
        if let SetTarget::Env { project, revision } = target {
            if let Some(project) = project {
                obj.insert("project".to_owned(), Json::String(project.to_owned()));
            }
            obj.insert("revision".to_owned(), Json::String(revision.to_string()));
        }
        write_line(stdout, &Json::Object(obj).to_string())
    } else if cli.quiet {
        Ok(())
    } else if hidden_scalar {
        write_line(stdout, &format!("set {key}"))
    } else {
        write_line(stdout, &format!("set {key} = {}", format_plain(&shown)))
    }
}

fn report_edit(
    cli: &Cli,
    stdout: &mut impl Write,
    saved: bool,
    revision: Option<&SettingsRevision>,
    file_name: &str,
) -> Result<(), Failure> {
    if cli.json {
        let payload = match revision {
            Some(revision) => json!({ "saved": saved, "revision": revision }),
            None => json!({ "saved": saved }),
        };
        write_line(stdout, &payload.to_string())
    } else if cli.quiet {
        Ok(())
    } else if saved {
        write_line(stdout, &format!("saved {file_name}"))
    } else {
        write_line(stdout, "unchanged")
    }
}

fn print_pretty_json(stdout: &mut impl Write, value: &Json) -> Result<(), Failure> {
    let text = serde_json::to_string_pretty(value)
        .map_err(|error| Failure::request(format!("can't encode JSON: {error}")))?;
    write_line(stdout, &text)
}

fn print_value(stdout: &mut impl Write, as_json: bool, value: &Json) -> Result<(), Failure> {
    if as_json {
        write_line(stdout, &value.to_string())
    } else {
        write_line(stdout, &format_plain(value))
    }
}

fn format_plain(value: &Json) -> String {
    match value {
        Json::String(text) => text.clone(),
        other => other.to_string(),
    }
}
