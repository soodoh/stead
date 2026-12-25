//! Generates form fields from a JSON Schema and validates form values back into a JSON payload.
//!
//! This module is pure: JSON Schemas come from workflow `payload` definitions (produced by
//! `s.toJSONSchema()`), and form values are keyed by field path (for example `issue`,
//! `server.port`, or `$` for a non-object root schema).

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value};

/// Form inputs keyed by field path.
pub type FormValues = BTreeMap<String, String>;

/// Per-field validation errors keyed by field path.
pub type FormErrors = BTreeMap<String, String>;

/// Keywords that cannot be represented by the structured form fields and force a
/// [`FieldKind::Json`] fallback.
const UNSUPPORTED_KEYWORDS: &[&str] = &[
    "allOf",
    "not",
    "if",
    "then",
    "else",
    "$ref",
    "prefixItems",
    "patternProperties",
];

/// A form generated from a JSON Schema.
#[derive(Clone, Debug, PartialEq)]
pub enum SchemaForm {
    /// A fixed-shape object schema whose properties map to fields.
    Object {
        /// Top-level fields in schema order.
        fields: Vec<Field>,
    },
    /// A non-object root schema represented as a single field at path `"$"`.
    Value {
        /// The root field.
        field: Box<Field>,
    },
}

/// One field in a [`SchemaForm`].
#[derive(Clone, Debug, PartialEq)]
pub struct Field {
    /// Property name, or `"$"` for a non-object root schema.
    pub name: String,
    /// Dot-separated path from the root payload, or `"$"` for a non-object root schema.
    pub path: String,
    /// Help text from the schema's `description`.
    pub description: Option<String>,
    /// Whether leaving the field empty omits it from its parent object.
    pub optional: bool,
    /// Whether the schema accepts `null` for this field (empty yields `null` when not optional).
    pub nullable: bool,
    /// Input kind for this field.
    pub kind: FieldKind,
}

/// How a [`Field`] is represented and parsed.
#[derive(Clone, Debug, PartialEq)]
pub enum FieldKind {
    /// Free-form text.
    String,
    /// A finite JSON number.
    Number,
    /// An exact integer.
    Integer,
    /// `true` or `false`.
    Boolean,
    /// A choice from literal values.
    Choice {
        /// Allowed literal values, in schema order.
        options: Vec<Value>,
    },
    /// An array of primitives, entered one item per line.
    ///
    /// When empty, an optional array is omitted, a nullable array yields `null`, and a required
    /// non-nullable array yields `[]`.
    Array {
        /// Element kind.
        item: ItemKind,
    },
    /// A nested object, presented as an indented group of child fields.
    Group {
        /// Child fields in schema order.
        fields: Vec<Field>,
    },
    /// Raw JSON fallback for schemas not covered by the other kinds.
    Json,
}

/// Primitive element kind for [`FieldKind::Array`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ItemKind {
    /// String items.
    String,
    /// Finite JSON number items.
    Number,
    /// Exact integer items.
    Integer,
    /// Boolean items.
    Boolean,
}

impl ItemKind {
    fn from_type_name(name: &str) -> Option<Self> {
        match name {
            "string" => Some(Self::String),
            "number" => Some(Self::Number),
            "integer" => Some(Self::Integer),
            "boolean" => Some(Self::Boolean),
            _ => None,
        }
    }

    fn into_field_kind(self) -> FieldKind {
        match self {
            Self::String => FieldKind::String,
            Self::Number => FieldKind::Number,
            Self::Integer => FieldKind::Integer,
            Self::Boolean => FieldKind::Boolean,
        }
    }

    fn parse(self, text: &str) -> Result<Value, String> {
        match self {
            Self::String => Ok(Value::String(text.to_owned())),
            Self::Number => parse_number(text),
            Self::Integer => parse_integer(text),
            Self::Boolean => parse_boolean(text),
        }
    }
}

impl SchemaForm {
    /// Builds a form from a JSON Schema document.
    pub fn from_schema(schema: &Value) -> Self {
        if schema.as_object().is_some_and(is_fixed_object) {
            Self::Object {
                fields: object_fields(schema, ""),
            }
        } else {
            Self::Value {
                field: Box::new(build_field("$", "$", schema, false)),
            }
        }
    }

    /// Top-level fields in schema order.
    pub fn fields(&self) -> &[Field] {
        match self {
            Self::Object { fields } => fields,
            Self::Value { field } => std::slice::from_ref(field.as_ref()),
        }
    }

    /// Finds a top-level or nested field by its path.
    pub fn field(&self, path: &str) -> Option<&Field> {
        find_field(self.fields(), path)
    }

    /// Validates `values` per field and builds the JSON payload, or returns errors keyed by
    /// field path.
    pub fn build_payload(&self, values: &FormValues) -> Result<Value, FormErrors> {
        let mut errors = FormErrors::new();
        let value = match self {
            Self::Object { fields } => Some(parse_object_fields(fields, values, &mut errors)),
            Self::Value { field } => parse_field(field, values, &mut errors),
        };
        if errors.is_empty() {
            Ok(value.unwrap_or(Value::Null))
        } else {
            Err(errors)
        }
    }
}

fn find_field<'a>(fields: &'a [Field], path: &str) -> Option<&'a Field> {
    for field in fields {
        if field.path == path {
            return Some(field);
        }
        if let FieldKind::Group { fields: children } = &field.kind
            && let Some(found) = find_field(children, path)
        {
            return Some(found);
        }
    }
    None
}

fn has_unsupported_keywords(obj: &Map<String, Value>) -> bool {
    UNSUPPORTED_KEYWORDS
        .iter()
        .any(|key| obj.contains_key(*key))
}

fn is_fixed_object(obj: &Map<String, Value>) -> bool {
    obj.get("type").and_then(Value::as_str) == Some("object") && is_fixed_object_body(obj)
}

fn is_fixed_object_body(obj: &Map<String, Value>) -> bool {
    if has_unsupported_keywords(obj)
        || obj.contains_key("anyOf")
        || obj.contains_key("oneOf")
        || obj.contains_key("enum")
        || obj.contains_key("const")
    {
        return false;
    }
    let additional = obj.get("additionalProperties");
    if !matches!(additional, None | Some(Value::Bool(false))) {
        return false;
    }
    let props = obj.get("properties").and_then(Value::as_object);
    let has_shape = props.is_some() || additional == Some(&Value::Bool(false));
    if !has_shape {
        return false;
    }
    let missing_required = obj
        .get("required")
        .and_then(Value::as_array)
        .is_some_and(|req| {
            req.iter().any(|name| {
                name.as_str()
                    .is_none_or(|key| !props.is_some_and(|map| map.contains_key(key)))
            })
        });
    !missing_required
}

fn object_fields(schema: &Value, parent: &str) -> Vec<Field> {
    let Some(obj) = schema.as_object() else {
        return Vec::new();
    };
    let Some(props) = obj.get("properties").and_then(Value::as_object) else {
        return Vec::new();
    };
    let required: BTreeSet<&str> = obj
        .get("required")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    props
        .iter()
        .map(|(name, prop_schema)| {
            let path = if parent.is_empty() {
                name.clone()
            } else {
                format!("{parent}.{name}")
            };
            build_field(name, &path, prop_schema, !required.contains(name.as_str()))
        })
        .collect()
}

fn build_field(name: &str, path: &str, schema: &Value, optional: bool) -> Field {
    let (kind, nullable, description) = classify_schema(schema, path);
    Field {
        name: name.to_owned(),
        path: path.to_owned(),
        description,
        optional,
        nullable,
        kind,
    }
}

fn classify_schema(schema: &Value, path: &str) -> (FieldKind, bool, Option<String>) {
    let Some(obj) = schema.as_object() else {
        return (FieldKind::Json, false, None);
    };
    let description = obj
        .get("description")
        .and_then(Value::as_str)
        .map(str::to_owned);

    if has_unsupported_keywords(obj) {
        return (FieldKind::Json, false, description);
    }

    match union_branches(obj) {
        UnionBranches::Invalid => return (FieldKind::Json, false, description),
        UnionBranches::Valid(branches) => {
            if branches.is_empty() || obj.contains_key("properties") {
                return (FieldKind::Json, false, description);
            }
            let direct_non_null: Vec<&Value> =
                branches.iter().filter(|b| !is_null_schema(b)).collect();
            if direct_non_null.len() == 1 {
                return classify_single_branch(
                    direct_non_null[0],
                    path,
                    direct_non_null.len() < branches.len(),
                    description,
                );
            }
            if branches.len() == 1 {
                return classify_single_branch(&branches[0], path, false, description);
            }
            let flat = flatten_union_branches(branches);
            let non_null: Vec<&Value> = flat
                .iter()
                .copied()
                .filter(|b| !is_null_schema(b))
                .collect();
            let has_null = flat.iter().copied().any(allows_null);
            if non_null.is_empty() {
                return (FieldKind::Json, has_null, description);
            }
            if non_null.len() == 1 {
                return classify_single_branch(non_null[0], path, has_null, description);
            }
            if let Some(options) = extract_literal_union(&non_null) {
                return (choice_or_json(options, has_null), has_null, description);
            }
            return (FieldKind::Json, has_null, description);
        }
        UnionBranches::None => {}
    }

    if let Some(constant) = obj.get("const") {
        if constant.is_null() {
            return (FieldKind::Json, true, description);
        }
        if is_primitive_literal(constant) {
            return (
                choice_or_json(vec![constant.clone()], false),
                false,
                description,
            );
        }
        return (FieldKind::Json, false, description);
    }

    if let Some(variants) = obj.get("enum").and_then(Value::as_array) {
        let mut options = Vec::new();
        let has_null = variants.iter().any(Value::is_null);
        for variant in variants {
            if variant.is_null() {
                continue;
            }
            if is_primitive_literal(variant) {
                push_unique(&mut options, variant.clone());
            } else {
                return (FieldKind::Json, has_null, description);
            }
        }
        return (choice_or_json(options, has_null), has_null, description);
    }

    let (type_name, nullable) = match obj.get("type") {
        Some(Value::String(t)) => (Some(t.as_str()), false),
        Some(Value::Array(types)) => {
            let mut non_null = Vec::new();
            let mut has_null = false;
            for entry in types {
                match entry.as_str() {
                    Some("null") => has_null = true,
                    Some(other) => non_null.push(other),
                    None => return (FieldKind::Json, false, description),
                }
            }
            match non_null.as_slice() {
                [single] => (Some(*single), has_null),
                _ => return (FieldKind::Json, has_null, description),
            }
        }
        _ => (None, false),
    };

    if let Some(name) = type_name
        && let Some(item) = ItemKind::from_type_name(name)
    {
        return (item.into_field_kind(), nullable, description);
    }

    match type_name {
        Some("null") => (FieldKind::Json, true, description),
        Some("array") => match obj.get("items").and_then(primitive_item_kind) {
            Some(item) => (FieldKind::Array { item }, nullable, description),
            None => (FieldKind::Json, nullable, description),
        },
        Some("object") if is_fixed_object_body(obj) => (
            FieldKind::Group {
                fields: object_fields(schema, path),
            },
            nullable,
            description,
        ),
        _ => (FieldKind::Json, nullable, description),
    }
}

enum UnionBranches<'a> {
    None,
    Valid(&'a [Value]),
    Invalid,
}

#[derive(Clone, Copy)]
enum NullMatch {
    All,
    Any,
}

impl NullMatch {
    fn matches<T>(self, items: &[T], predicate: impl FnMut(&T) -> bool) -> bool {
        match self {
            Self::All => !items.is_empty() && items.iter().all(predicate),
            Self::Any => items.iter().any(predicate),
        }
    }
}

fn classify_single_branch(
    branch: &Value,
    path: &str,
    outer_nullable: bool,
    outer_description: Option<String>,
) -> (FieldKind, bool, Option<String>) {
    let (kind, inner_nullable, inner_desc) = classify_schema(branch, path);
    let nullable = inner_nullable || outer_nullable;
    let kind = match kind {
        FieldKind::Choice { options } => choice_or_json(options, nullable),
        other => other,
    };
    (kind, nullable, outer_description.or(inner_desc))
}

fn union_branches(obj: &Map<String, Value>) -> UnionBranches<'_> {
    match (obj.get("anyOf"), obj.get("oneOf")) {
        (Some(any_of), None) => any_of.as_array().map_or(UnionBranches::Invalid, |arr| {
            UnionBranches::Valid(arr.as_slice())
        }),
        (None, Some(one_of)) => one_of.as_array().map_or(UnionBranches::Invalid, |arr| {
            UnionBranches::Valid(arr.as_slice())
        }),
        (Some(_), Some(_)) => UnionBranches::Invalid,
        (None, None) => UnionBranches::None,
    }
}

fn flatten_union_branches(branches: &[Value]) -> Vec<&Value> {
    let mut flat = Vec::new();
    for branch in branches {
        if let Some(obj) = branch.as_object()
            && !has_unsupported_keywords(obj)
            && !obj.contains_key("properties")
            && !obj.contains_key("type")
            && !obj.contains_key("const")
            && !obj.contains_key("enum")
            && let UnionBranches::Valid(inner) = union_branches(obj)
            && !inner.is_empty()
        {
            flat.extend(flatten_union_branches(inner));
        } else {
            flat.push(branch);
        }
    }
    flat
}

fn is_null_schema(schema: &Value) -> bool {
    matches_null(schema, NullMatch::All)
}

fn allows_null(schema: &Value) -> bool {
    matches_null(schema, NullMatch::Any)
}

fn matches_null(schema: &Value, mode: NullMatch) -> bool {
    let Some(obj) = schema.as_object() else {
        return false;
    };
    let branches = union_branches(obj);
    if has_unsupported_keywords(obj) || matches!(branches, UnionBranches::Invalid) {
        return false;
    }
    if matches!(mode, NullMatch::All) && obj.contains_key("properties") {
        return false;
    }
    if obj.get("type").and_then(Value::as_str) == Some("null")
        || obj
            .get("type")
            .and_then(Value::as_array)
            .is_some_and(|types| {
                types.iter().all(Value::is_string)
                    && mode.matches(types, |entry| entry.as_str() == Some("null"))
            })
        || obj.get("const").is_some_and(Value::is_null)
        || obj
            .get("enum")
            .and_then(Value::as_array)
            .is_some_and(|items| mode.matches(items, Value::is_null))
    {
        return true;
    }
    if obj.contains_key("properties") {
        return false;
    }
    match branches {
        UnionBranches::Valid(branches) => {
            mode.matches(branches, |branch| matches_null(branch, mode))
        }
        UnionBranches::None | UnionBranches::Invalid => false,
    }
}

fn is_primitive_literal(value: &Value) -> bool {
    matches!(value, Value::String(_) | Value::Number(_) | Value::Bool(_))
}

fn push_unique(options: &mut Vec<Value>, value: Value) {
    if !options.contains(&value) {
        options.push(value);
    }
}

fn choice_or_json(options: Vec<Value>, nullable: bool) -> FieldKind {
    if options.is_empty() || has_choice_collision(&options, nullable) {
        FieldKind::Json
    } else {
        FieldKind::Choice { options }
    }
}

/// Detects string literals that cannot be represented unambiguously in plain string form inputs:
/// empty strings collide with the empty-field sentinel, and strings equal to a non-string
/// literal's JSON text (such as `"1"` and `1`, or `"null"` on a nullable choice) collide with
/// that literal.
fn has_choice_collision(options: &[Value], nullable: bool) -> bool {
    let non_string_texts: BTreeSet<String> = options
        .iter()
        .filter(|opt| !opt.is_string())
        .map(Value::to_string)
        .chain(nullable.then(|| "null".to_owned()))
        .collect();
    options
        .iter()
        .filter_map(Value::as_str)
        .any(|text| text.is_empty() || non_string_texts.contains(text))
}

fn extract_literal_union(branches: &[&Value]) -> Option<Vec<Value>> {
    let mut options = Vec::new();
    for branch in branches {
        let obj = branch.as_object()?;
        if has_unsupported_keywords(obj) || obj.contains_key("anyOf") || obj.contains_key("oneOf") {
            return None;
        }
        if let Some(constant) = obj.get("const") {
            if !is_primitive_literal(constant) {
                return None;
            }
            push_unique(&mut options, constant.clone());
        } else {
            let variants = obj.get("enum").and_then(Value::as_array)?;
            if variants.is_empty() {
                return None;
            }
            for variant in variants {
                if variant.is_null() {
                    continue;
                }
                if !is_primitive_literal(variant) {
                    return None;
                }
                push_unique(&mut options, variant.clone());
            }
        }
    }
    (!options.is_empty()).then_some(options)
}

fn primitive_item_kind(schema: &Value) -> Option<ItemKind> {
    let obj = schema.as_object()?;
    if has_unsupported_keywords(obj)
        || ["enum", "const", "anyOf", "oneOf"]
            .iter()
            .any(|key| obj.contains_key(*key))
    {
        return None;
    }
    ItemKind::from_type_name(obj.get("type")?.as_str()?)
}

fn matches_string_option(options: &[Value], raw: &str) -> bool {
    !raw.is_empty() && options.iter().any(|opt| opt.as_str() == Some(raw))
}

fn is_empty_leaf(kind: &FieldKind, raw: &str) -> bool {
    match kind {
        FieldKind::String => raw.is_empty(),
        FieldKind::Choice { options } if matches_string_option(options, raw) => false,
        _ => raw.trim().is_empty(),
    }
}

fn is_empty_value(field: &Field, values: &FormValues) -> bool {
    if let FieldKind::Group { fields } = &field.kind {
        return fields.iter().all(|child| is_empty_value(child, values));
    }
    let raw = values.get(&field.path).map_or("", String::as_str);
    is_empty_leaf(&field.kind, raw)
}

fn parse_object_fields(fields: &[Field], values: &FormValues, errors: &mut FormErrors) -> Value {
    let mut map = Map::new();
    for field in fields {
        if let Some(value) = parse_field(field, values, errors) {
            map.insert(field.name.clone(), value);
        }
    }
    Value::Object(map)
}

fn parse_field(field: &Field, values: &FormValues, errors: &mut FormErrors) -> Option<Value> {
    if let FieldKind::Group { fields } = &field.kind {
        if is_empty_value(field, values) {
            if field.optional {
                return None;
            }
            if field.nullable {
                return Some(Value::Null);
            }
        }
        return Some(parse_object_fields(fields, values, errors));
    }

    let raw = values.get(&field.path).map_or("", String::as_str);
    if is_empty_leaf(&field.kind, raw) {
        if field.optional {
            return None;
        }
        if field.nullable {
            return Some(Value::Null);
        }
        if matches!(field.kind, FieldKind::Array { .. }) {
            return Some(Value::Array(Vec::new()));
        }
        errors.insert(field.path.clone(), "required".to_owned());
        return None;
    }

    let parsed = match &field.kind {
        FieldKind::String => ItemKind::String.parse(raw),
        FieldKind::Number => ItemKind::Number.parse(raw.trim()),
        FieldKind::Integer => ItemKind::Integer.parse(raw.trim()),
        FieldKind::Boolean => ItemKind::Boolean.parse(raw.trim()),
        FieldKind::Choice { options } => {
            if matches_string_option(options, raw) {
                Ok(Value::String(raw.to_owned()))
            } else {
                parse_choice(options, field.nullable, raw.trim())
            }
        }
        FieldKind::Array { item } => parse_array(*item, raw),
        FieldKind::Group { .. } => unreachable!("handled above"),
        FieldKind::Json => {
            serde_json::from_str::<Value>(raw.trim()).map_err(|err| format!("invalid JSON: {err}"))
        }
    };
    match parsed {
        Ok(value) => Some(value),
        Err(message) => {
            errors.insert(field.path.clone(), message);
            None
        }
    }
}

fn parse_choice(options: &[Value], nullable: bool, text: &str) -> Result<Value, String> {
    if nullable && text == "null" {
        return Ok(Value::Null);
    }
    if let Ok(parsed) = serde_json::from_str::<Value>(text)
        && !parsed.is_string()
        && options.contains(&parsed)
    {
        return Ok(parsed);
    }
    let allowed: Vec<String> = options
        .iter()
        .map(|opt| match opt {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        })
        .chain(nullable.then(|| "null".to_owned()))
        .collect();
    Err(format!("must be one of: {}", allowed.join(", ")))
}

fn parse_array(item: ItemKind, raw: &str) -> Result<Value, String> {
    let mut items = Vec::new();
    let mut errors = Vec::new();
    for (index, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match item.parse(trimmed) {
            Ok(value) => items.push(value),
            Err(message) => errors.push(format!("line {}: {message}", index + 1)),
        }
    }
    if errors.is_empty() {
        Ok(Value::Array(items))
    } else {
        Err(errors.join("; "))
    }
}

fn parse_number(text: &str) -> Result<Value, String> {
    match serde_json::from_str::<Value>(text) {
        Ok(value @ Value::Number(_)) => Ok(value),
        _ => Err("must be a number".to_owned()),
    }
}

fn parse_integer(text: &str) -> Result<Value, String> {
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Number(number)) if number.is_i64() || number.is_u64() => {
            Ok(Value::Number(number))
        }
        _ => Err("must be an integer".to_owned()),
    }
}

fn parse_boolean(text: &str) -> Result<Value, String> {
    match text {
        "true" => Ok(Value::Bool(true)),
        "false" => Ok(Value::Bool(false)),
        _ => Err("must be true or false".to_owned()),
    }
}
