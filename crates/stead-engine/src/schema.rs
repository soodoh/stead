//! Checks a value against a JSON Schema and returns every mismatch with its JSON path.
//!
//! This is the one validator behind the `s` builder's `check()` in the `stead` module and
//! [`validate`], which Steady checks agent output and Workflow payloads with, so they can't
//! disagree.
//!
//! It knows the keywords `s` exports (`type`, `const`, `enum`, `anyOf`, `properties`, `required`,
//! `additionalProperties` and `items`) and ignores annotations. Any other keyword is a
//! [`SchemaError`], because skipping it would accept values the schema forbids.

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

const TYPE_NAMES: &[&str] = &["null", "boolean", "number", "string", "array", "object"];
const ANNOTATIONS: &[&str] = &["$schema", "title", "description", "default", "examples"];

/// One way a value doesn't fit a schema.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mismatch {
    /// JSON path of the value at fault, such as `$`, `$.items[0].id` or `$["a b"]`.
    pub path: String,
    /// What is wrong there.
    pub message: String,
}

impl fmt::Display for Mismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.path, self.message)
    }
}

/// A schema that [`validate`] can't check values against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaError {
    /// JSON pointer to the part of the schema at fault, such as `#/properties/id`.
    pub location: String,
    /// What is wrong there.
    pub reason: String,
}

impl fmt::Display for SchemaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "unusable JSON Schema at {}: {}",
            self.location, self.reason
        )
    }
}

impl std::error::Error for SchemaError {}

/// Returns every mismatch between `value` and `schema`, so an empty list means the value fits.
///
/// Where a value fits no branch of an `anyOf`, the mismatches are those of the one branch of the
/// value's type. Several objects are told apart by a property that each fixes to literals, such
/// as `status`. When more than one branch is still possible, each one's mismatches are listed as
/// `option N`.
///
/// # Errors
///
/// Returns a [`SchemaError`] when any part of `schema`, reached by `value` or not, is malformed
/// or uses a keyword this validator doesn't know.
pub fn validate(schema: &Value, value: &Value) -> Result<Vec<Mismatch>, SchemaError> {
    check_usable(schema, "#")?;
    Ok(mismatches(schema, value, "$"))
}

fn check_usable(schema: &Value, location: &str) -> Result<(), SchemaError> {
    let unusable = |reason: String| {
        Err(SchemaError {
            location: location.to_owned(),
            reason,
        })
    };
    let object = match schema {
        Value::Bool(_) => return Ok(()),
        Value::Object(object) => object,
        _ => return unusable("a schema must be an object or a boolean".to_owned()),
    };
    for (keyword, argument) in object {
        let location = format!("{location}/{keyword}");
        let well_formed = match keyword.as_str() {
            "type" => match argument {
                Value::Array(names) => !names.is_empty() && names.iter().all(is_type_name),
                name => is_type_name(name),
            },
            "const" => true,
            "enum" => argument.is_array(),
            "required" => argument
                .as_array()
                .is_some_and(|names| names.iter().all(Value::is_string)),
            "additionalProperties" | "items" => {
                check_usable(argument, &location)?;
                true
            }
            "properties" => match argument.as_object() {
                Some(properties) => {
                    for (name, property) in properties {
                        let name = name.replace('~', "~0").replace('/', "~1");
                        check_usable(property, &format!("{location}/{name}"))?;
                    }
                    true
                }
                None => false,
            },
            "anyOf" => match argument.as_array() {
                Some(branches) => {
                    for (index, branch) in branches.iter().enumerate() {
                        check_usable(branch, &format!("{location}/{index}"))?;
                    }
                    !branches.is_empty()
                }
                None => false,
            },
            other if ANNOTATIONS.contains(&other) => true,
            other => return unusable(format!("unsupported keyword `{other}`")),
        };
        if !well_formed {
            return unusable(format!("malformed `{keyword}`"));
        }
    }
    Ok(())
}

fn is_type_name(name: &Value) -> bool {
    name.as_str().is_some_and(|name| TYPE_NAMES.contains(&name))
}

fn mismatches(schema: &Value, value: &Value, path: &str) -> Vec<Mismatch> {
    let mut found = Vec::new();
    collect(schema, value, path, &mut found);
    found
}

fn mismatch(path: &str, message: impl Into<String>) -> Mismatch {
    Mismatch {
        path: path.to_owned(),
        message: message.into(),
    }
}

/// A value that isn't `expected`. `wrong_type` names the value's type when the type itself is
/// what's wrong.
fn unexpected(path: &str, expected: String, wrong_type: Option<&Value>) -> Mismatch {
    match wrong_type {
        Some(value) => mismatch(path, format!("expected {expected}, got {}", kind(value))),
        None => mismatch(path, format!("expected {expected}")),
    }
}

fn collect(schema: &Value, value: &Value, path: &str, found: &mut Vec<Mismatch>) {
    let Some(object) = schema.as_object() else {
        if schema == &Value::Bool(false) {
            found.push(mismatch(path, "no value is allowed here"));
        }
        return;
    };
    if !type_allows(object, value) {
        found.push(unexpected(path, expectation(schema), Some(value)));
        return;
    }
    if let Some(literals) = literals(object)
        && !literals.iter().any(|literal| json_eq(literal, value))
    {
        let right_kind = literals.iter().any(|literal| kind(literal) == kind(value));
        let wrong_type = (!right_kind).then_some(value);
        found.push(unexpected(path, expectation(schema), wrong_type));
        return;
    }
    if let Some(branches) = any_of(object) {
        collect_union(branches, value, path, found);
    }
    match value {
        Value::Object(members) => collect_members(object, members, path, found),
        Value::Array(items) => {
            if let Some(item_schema) = object.get("items") {
                for (index, item) in items.iter().enumerate() {
                    collect(item_schema, item, &format!("{path}[{index}]"), found);
                }
            }
        }
        _ => {}
    }
}

fn collect_members(
    schema: &Map<String, Value>,
    members: &Map<String, Value>,
    path: &str,
    found: &mut Vec<Mismatch>,
) {
    let properties = schema.get("properties").and_then(Value::as_object);
    let declared = |name: &str| properties.and_then(|properties| properties.get(name));
    let required: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let missing = |name: &str| mismatch(&member_path(path, name), "required property is missing");

    for (name, property) in properties.into_iter().flatten() {
        match members.get(name) {
            Some(member) => collect(property, member, &member_path(path, name), found),
            None if required.contains(&name.as_str()) => found.push(missing(name)),
            None => {}
        }
    }
    for name in &required {
        if declared(name).is_none() && !members.contains_key(*name) {
            found.push(missing(name));
        }
    }
    let Some(additional) = schema.get("additionalProperties") else {
        return;
    };
    for (name, member) in members {
        if declared(name).is_some() {
            continue;
        }
        let path = member_path(path, name);
        if additional == &Value::Bool(false) {
            found.push(mismatch(&path, "unexpected property"));
        } else {
            collect(additional, member, &path, found);
        }
    }
}

fn collect_union(branches: &[Value], value: &Value, path: &str, found: &mut Vec<Mismatch>) {
    // The branches the value's type allows, numbered from 1, with what each one rejects.
    let mut possible = Vec::new();
    for (index, branch) in branches.iter().enumerate() {
        if admits_kind(branch, value) {
            let rejected = mismatches(branch, value, path);
            if rejected.is_empty() {
                return;
            }
            possible.push((index + 1, branch, rejected));
        }
    }

    if possible.iter().all(|(_, branch, _)| is_literal(branch)) {
        let expected = alternatives(branches.iter());
        let wrong_type = possible.is_empty().then_some(value);
        found.push(unexpected(path, expected, wrong_type));
        return;
    }

    // Each discriminator narrows the branches, unless the value matches none of its literals.
    let branches: Vec<&Value> = possible.iter().map(|(_, branch, _)| *branch).collect();
    for name in discriminators(&branches) {
        let Some(member) = value.get(name) else {
            continue;
        };
        let matches = |branch: &Value| {
            property(branch, name).is_some_and(|tag| mismatches(tag, member, "$").is_empty())
        };
        if possible.iter().any(|(_, branch, _)| matches(branch)) {
            possible.retain(|(_, branch, _)| matches(branch));
        }
    }
    if let [(_, _, rejected)] = possible.as_mut_slice() {
        found.append(rejected);
        return;
    }
    found.push(mismatch(path, "matches none of the allowed schemas"));
    for (number, _, rejected) in possible {
        found.extend(rejected.into_iter().map(|one| Mismatch {
            message: format!("option {number}: {}", one.message),
            path: one.path,
        }));
    }
}

/// Whether `schema` could accept a value of this JSON type.
fn admits_kind(schema: &Value, value: &Value) -> bool {
    let Some(object) = schema.as_object() else {
        return schema != &Value::Bool(false);
    };
    type_allows(object, value)
        && literals(object)
            .is_none_or(|literals| literals.iter().any(|literal| kind(literal) == kind(value)))
        && any_of(object)
            .is_none_or(|branches| branches.iter().any(|branch| admits_kind(branch, value)))
}

/// The properties that every branch fixes to literals, such as `status: s.literal("done")` in one
/// and `status: s.literal("failed")` in another.
fn discriminators<'a>(branches: &[&'a Value]) -> Vec<&'a str> {
    let Some(first) = branches
        .first()
        .and_then(|branch| branch.get("properties"))
        .and_then(Value::as_object)
    else {
        return Vec::new();
    };
    first
        .keys()
        .map(String::as_str)
        .filter(|name| {
            branches.iter().all(|branch| {
                property(branch, name)
                    .and_then(Value::as_object)
                    .and_then(literals)
                    .is_some()
            })
        })
        .collect()
}

fn property<'a>(schema: &'a Value, name: &str) -> Option<&'a Value> {
    schema.get("properties")?.get(name)
}

/// Whether `schema` accepts only fixed values.
fn is_literal(schema: &Value) -> bool {
    schema.as_object().is_some_and(|object| {
        literals(object).is_some()
            || object.get("type").and_then(Value::as_str) == Some("null")
            || any_of(object).is_some_and(|branches| branches.iter().all(is_literal))
    })
}

fn literals(schema: &Map<String, Value>) -> Option<&[Value]> {
    match schema.get("const") {
        Some(constant) => Some(std::slice::from_ref(constant)),
        None => schema
            .get("enum")
            .and_then(Value::as_array)
            .map(Vec::as_slice),
    }
}

fn any_of(schema: &Map<String, Value>) -> Option<&[Value]> {
    schema
        .get("anyOf")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
}

fn type_allows(schema: &Map<String, Value>, value: &Value) -> bool {
    match schema.get("type") {
        Some(Value::Array(names)) => names.iter().any(|name| name.as_str() == Some(kind(value))),
        Some(name) => name.as_str() == Some(kind(value)),
        None => true,
    }
}

/// What `schema` accepts, in words.
fn expectation(schema: &Value) -> String {
    alternatives(std::iter::once(schema))
}

fn alternatives<'a>(schemas: impl Iterator<Item = &'a Value>) -> String {
    fn add(schema: &Value, names: &mut Vec<String>) {
        let mut push = |name: String| {
            if !names.contains(&name) {
                names.push(name);
            }
        };
        let object = schema.as_object();
        if let Some(literals) = object.and_then(literals) {
            literals.iter().for_each(|one| push(one.to_string()));
        } else if let Some(branches) = object.and_then(any_of) {
            branches.iter().for_each(|branch| add(branch, names));
        } else {
            match object.and_then(|object| object.get("type")) {
                Some(Value::String(name)) => push(name.clone()),
                Some(Value::Array(types)) => types
                    .iter()
                    .filter_map(Value::as_str)
                    .for_each(|name| push(name.to_owned())),
                _ => push("any value".to_owned()),
            }
        }
    }

    let mut names = Vec::new();
    schemas.for_each(|schema| add(schema, &mut names));
    names.join(" or ")
}

fn kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// JSON Schema equality for literals, where `1` and `1.0` are the same number.
fn json_eq(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Number(a), Value::Number(b)) if a.is_f64() || b.is_f64() => {
            a.as_f64() == b.as_f64()
        }
        _ => left == right,
    }
}

fn member_path(parent: &str, name: &str) -> String {
    let is_identifier = name
        .chars()
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if is_identifier {
        format!("{parent}.{name}")
    } else {
        format!("{parent}[{}]", Value::from(name))
    }
}
