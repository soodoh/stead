//! TOML values as JSON and back, for what goes by a JSON Schema: the Settings View and
//! `stead config`.

use serde_json::{Map, Value as Json};
use toml_edit::{InlineTable, Item, Value};

pub(crate) use super::edit::dotted;

/// A JSON value as TOML, which has no `null` and no integer over 64 bits.
pub(crate) fn from_json(value: &Json) -> Result<Value, String> {
    let out_of_range = || "number is out of range for TOML".to_owned();
    Ok(match value {
        Json::Null => return Err("TOML does not support null values".to_owned()),
        Json::Bool(it) => (*it).into(),
        Json::Number(number) => match number.as_i64() {
            Some(it) => it.into(),
            None if number.is_f64() => number.as_f64().ok_or_else(out_of_range)?.into(),
            None => return Err(out_of_range()),
        },
        Json::String(text) => text.as_str().into(),
        Json::Array(items) => {
            let items = items.iter().map(from_json);
            Value::from_iter(items.collect::<Result<Vec<_>, _>>()?)
        }
        Json::Object(entries) => {
            let mut table = InlineTable::new();
            for (key, value) in entries {
                table.insert(key, from_json(value)?);
            }
            Value::InlineTable(table)
        }
    })
}

/// What `item` comes to in JSON, without what JSON can't have.
pub(crate) fn item_to_json(item: &Item) -> Option<Json> {
    match item {
        Item::None => None,
        Item::Value(value) => to_json(value),
        Item::Table(table) => {
            let entries = table.iter();
            let entries = entries.filter_map(|(key, it)| Some((key.to_owned(), item_to_json(it)?)));
            Some(Json::Object(entries.collect()))
        }
        Item::ArrayOfTables(tables) => {
            let tables = tables.iter().map(|table| {
                let entries = table.iter();
                let entries = entries.map(|(key, it)| Some((key.to_owned(), item_to_json(it)?)));
                entries.collect::<Option<Map<_, _>>>().map(Json::Object)
            });
            tables.collect::<Option<_>>().map(Json::Array)
        }
    }
}

/// `value` in JSON, unless it is a number that JSON can't have.
pub(crate) fn to_json(value: &Value) -> Option<Json> {
    Some(match value {
        Value::String(it) => it.value().as_str().into(),
        Value::Integer(it) => (*it.value()).into(),
        Value::Float(it) => Json::Number(serde_json::Number::from_f64(*it.value())?),
        Value::Boolean(it) => (*it.value()).into(),
        Value::Datetime(it) => it.value().to_string().into(),
        Value::Array(items) => Json::Array(items.iter().map(to_json).collect::<Option<Vec<_>>>()?),
        Value::InlineTable(table) => {
            let entries = table.iter();
            let entries = entries.map(|(key, it)| Some((key.to_owned(), to_json(it)?)));
            Json::Object(entries.collect::<Option<_>>()?)
        }
    })
}

/// What `root` has at `path`.
pub(crate) fn lookup_json<'a>(root: &'a Json, path: &[String]) -> Option<&'a Json> {
    path.iter()
        .try_fold(root, |value, name| value.as_object()?.get(name))
}

/// The definition that `node` of the schema `root` refers to, if it does.
pub(crate) fn deref_once<'a>(root: &'a Json, node: &'a Json) -> Option<&'a Json> {
    let reference = node.get("$ref")?.as_str()?;
    root.pointer(reference.strip_prefix('#')?)
}
