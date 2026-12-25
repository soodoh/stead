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

/// A form generated from a JSON Schema.
#[derive(Clone, Debug, PartialEq)]
pub struct SchemaForm {
    /// Whether the root schema is a fixed-shape object whose properties map to `fields`.
    /// When `false`, `fields` holds a single field at path `"$"` representing the whole payload.
    pub is_object: bool,
    /// Top-level fields in schema order.
    pub fields: Vec<Field>,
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
    /// Whether the schema accepts `null` for this field.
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

impl SchemaForm {
    /// Builds a form from a JSON Schema document.
    pub fn from_schema(schema: &Value) -> Self {
        if is_root_object_form(schema) {
            Self {
                is_object: true,
                fields: object_fields(schema, ""),
            }
        } else {
            Self {
                is_object: false,
                fields: vec![build_field("$", "$", schema, false)],
            }
        }
    }

    /// Finds a top-level or nested field by its path.
    pub fn field(&self, path: &str) -> Option<&Field> {
        find_field(&self.fields, path)
    }

    /// Validates `values` per field and builds the JSON payload, or returns errors keyed by
    /// field path.
    pub fn build_payload(&self, values: &FormValues) -> Result<Value, FormErrors> {
        let mut errors = FormErrors::new();
        let value = if self.is_object {
            Some(parse_object_fields(&self.fields, values, &mut errors))
        } else {
            parse_field(&self.fields[0], values, &mut errors)
        };
        if errors.is_empty() {
            Ok(value.unwrap_or(Value::Null))
        } else {
            Err(errors)
        }
    }
}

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

fn is_root_object_form(schema: &Value) -> bool {
    let Some(obj) = schema.as_object() else {
        return false;
    };
    if obj.get("type").and_then(Value::as_str) != Some("object") {
        return false;
    }
    if UNSUPPORTED_KEYWORDS
        .iter()
        .any(|key| obj.contains_key(*key))
        || obj.contains_key("anyOf")
        || obj.contains_key("oneOf")
        || obj.contains_key("enum")
        || obj.contains_key("const")
    {
        return false;
    }
    let additional = obj.get("additionalProperties");
    if additional.is_some_and(Value::is_object) {
        return false;
    }
    let has_properties = obj.get("properties").is_some_and(Value::is_object);
    has_properties || matches!(additional, None | Some(Value::Bool(false)))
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

    if UNSUPPORTED_KEYWORDS
        .iter()
        .any(|key| obj.contains_key(*key))
    {
        return (FieldKind::Json, false, description);
    }

    let union_branches = match (obj.get("anyOf"), obj.get("oneOf")) {
        (Some(any_of), None) => any_of.as_array(),
        (None, Some(one_of)) => one_of.as_array(),
        (Some(_), Some(_)) => return (FieldKind::Json, false, description),
        (None, None) => None,
    };
    if let Some(branches) = union_branches {
        if branches.is_empty() || obj.contains_key("properties") {
            return (FieldKind::Json, false, description);
        }
        let non_null: Vec<&Value> = branches.iter().filter(|b| !is_null_schema(b)).collect();
        let has_null = non_null.len() < branches.len();
        if non_null.is_empty() {
            return (FieldKind::Json, false, description);
        }
        if has_null && non_null.len() == 1 {
            let (kind, _, inner_desc) = classify_schema(non_null[0], path);
            return (kind, true, description.or(inner_desc));
        }
        if let Some(options) = extract_literal_union(&non_null) {
            return (FieldKind::Choice { options }, has_null, description);
        }
        return (FieldKind::Json, has_null, description);
    }

    if let Some(constant) = obj.get("const") {
        if is_primitive_literal(constant) {
            return (
                FieldKind::Choice {
                    options: vec![constant.clone()],
                },
                false,
                description,
            );
        }
        return (FieldKind::Json, false, description);
    }

    if let Some(variants) = obj.get("enum").and_then(Value::as_array) {
        let mut options = Vec::new();
        let mut has_null = false;
        for variant in variants {
            if variant.is_null() {
                has_null = true;
            } else if is_primitive_literal(variant) {
                push_unique(&mut options, variant.clone());
            } else {
                return (FieldKind::Json, false, description);
            }
        }
        if options.is_empty() {
            return (FieldKind::Json, false, description);
        }
        return (FieldKind::Choice { options }, has_null, description);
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
                [] => return (FieldKind::Json, false, description),
                _ => return (FieldKind::Json, has_null, description),
            }
        }
        _ => (None, false),
    };

    let kind = match type_name {
        Some("string") => FieldKind::String,
        Some("number") => FieldKind::Number,
        Some("integer") => FieldKind::Integer,
        Some("boolean") => FieldKind::Boolean,
        Some("array") => match obj.get("items").and_then(primitive_item_kind) {
            Some(item) => FieldKind::Array { item },
            None => FieldKind::Json,
        },
        Some("object") if is_fixed_object(obj) => FieldKind::Group {
            fields: object_fields(schema, path),
        },
        _ => FieldKind::Json,
    };
    (kind, nullable, description)
}

fn is_fixed_object(obj: &Map<String, Value>) -> bool {
    let has_properties = obj.get("properties").is_some_and(Value::is_object);
    let has_schema_additional = obj
        .get("additionalProperties")
        .is_some_and(Value::is_object);
    let has_pattern_props = obj.contains_key("patternProperties");
    has_properties && !has_schema_additional && !has_pattern_props
}

fn is_null_schema(schema: &Value) -> bool {
    let Some(obj) = schema.as_object() else {
        return false;
    };
    obj.get("type").and_then(Value::as_str) == Some("null")
        || obj.get("const").is_some_and(Value::is_null)
        || obj
            .get("enum")
            .and_then(Value::as_array)
            .is_some_and(|items| items.len() == 1 && items[0].is_null())
}

fn is_primitive_literal(value: &Value) -> bool {
    matches!(value, Value::String(_) | Value::Number(_) | Value::Bool(_))
}

fn push_unique(options: &mut Vec<Value>, value: Value) {
    if !options.contains(&value) {
        options.push(value);
    }
}

fn extract_literal_union(branches: &[&Value]) -> Option<Vec<Value>> {
    let mut options = Vec::new();
    for branch in branches {
        let obj = branch.as_object()?;
        if let Some(constant) = obj.get("const") {
            if !is_primitive_literal(constant) {
                return None;
            }
            push_unique(&mut options, constant.clone());
        } else if let Some(variants) = obj.get("enum").and_then(Value::as_array)
            && variants.len() == 1
            && is_primitive_literal(&variants[0])
        {
            push_unique(&mut options, variants[0].clone());
        } else {
            return None;
        }
    }
    (!options.is_empty()).then_some(options)
}

fn primitive_item_kind(schema: &Value) -> Option<ItemKind> {
    let obj = schema.as_object()?;
    const DISALLOWED: &[&str] = &[
        "enum", "const", "anyOf", "oneOf", "allOf", "not", "$ref", "if", "then", "else",
    ];
    if DISALLOWED.iter().any(|key| obj.contains_key(*key)) {
        return None;
    }
    match obj.get("type")?.as_str()? {
        "string" => Some(ItemKind::String),
        "number" => Some(ItemKind::Number),
        "integer" => Some(ItemKind::Integer),
        "boolean" => Some(ItemKind::Boolean),
        _ => None,
    }
}

fn is_empty_value(field: &Field, values: &FormValues) -> bool {
    if let FieldKind::Group { fields } = &field.kind {
        return fields.iter().all(|child| is_empty_value(child, values));
    }
    let raw = values.get(&field.path).map_or("", String::as_str);
    if let FieldKind::Choice { options } = &field.kind
        && !raw.is_empty()
        && options.iter().any(|opt| opt.as_str() == Some(raw))
    {
        return false;
    }
    match field.kind {
        FieldKind::String => raw.is_empty(),
        _ => raw.trim().is_empty(),
    }
}

fn parse_field(field: &Field, values: &FormValues, errors: &mut FormErrors) -> Option<Value> {
    if is_empty_value(field, values) {
        if field.optional {
            return None;
        }
        if field.nullable {
            return Some(Value::Null);
        }
        if matches!(field.kind, FieldKind::Array { .. }) {
            return Some(Value::Array(Vec::new()));
        }
        if let FieldKind::Group { fields } = &field.kind {
            return Some(parse_object_fields(fields, values, errors));
        }
        errors.insert(field.path.clone(), "required".to_owned());
        return None;
    }

    if let FieldKind::Group { fields } = &field.kind {
        return Some(parse_object_fields(fields, values, errors));
    }

    let raw = values.get(&field.path).map_or("", String::as_str);
    let parsed = match &field.kind {
        FieldKind::String => Ok(Value::String(raw.to_owned())),
        FieldKind::Number => parse_number(raw.trim()),
        FieldKind::Integer => parse_integer(raw.trim()),
        FieldKind::Boolean => parse_boolean(raw.trim()),
        FieldKind::Choice { options } => {
            if options.iter().any(|opt| opt.as_str() == Some(raw)) {
                Ok(Value::String(raw.to_owned()))
            } else {
                parse_choice(options, raw.trim())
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

fn parse_array(item: ItemKind, raw: &str) -> Result<Value, String> {
    let mut items = Vec::new();
    let mut errors = Vec::new();
    for (index, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let parsed = match item {
            ItemKind::String => Ok(Value::String(trimmed.to_owned())),
            ItemKind::Number => parse_number(trimmed),
            ItemKind::Integer => parse_integer(trimmed),
            ItemKind::Boolean => parse_boolean(trimmed),
        };
        match parsed {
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

fn parse_choice(options: &[Value], text: &str) -> Result<Value, String> {
    if let Ok(parsed) = serde_json::from_str::<Value>(text)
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
        .collect();
    Err(format!("must be one of: {}", allowed.join(", ")))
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
