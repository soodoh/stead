//! Golden tests for `pages::schema_form`: JSON Schema shapes matching `#120`'s `s` builder in,
//! form fields out; form values in, payloads or per-field errors keyed by field path out.
//!
//! `#280` (the `s` builder in `stead-engine`) is not in this branch yet, so schemas here are
//! literal JSON Schema documents matching the shapes `#120` and `#280` specify.

use serde_json::{Value, json};
use stead_cli::app::pages::schema_form::{Field, FieldKind, FormValues, ItemKind, SchemaForm};

fn values(entries: &[(&str, &str)]) -> FormValues {
    entries
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

fn with_override(base: &[(&str, &str)], key: &str, value: &str) -> FormValues {
    let mut map = values(base);
    map.insert(key.to_owned(), value.to_owned());
    map
}

fn field(
    name: &str,
    description: Option<&str>,
    optional: bool,
    nullable: bool,
    kind: FieldKind,
) -> Field {
    Field {
        name: name.to_owned(),
        path: name.to_owned(),
        description: description.map(str::to_owned),
        optional,
        nullable,
        kind,
    }
}

#[test]
fn primitive_fields_with_descriptions_optional_and_nullable() {
    let schema = json!({
        "type": "object",
        "properties": {
            "issue": {
                "type": "string",
                "description": "Issue URL to process"
            },
            "weight": {
                "type": "number"
            },
            "retries": {
                "type": "integer",
                "description": "Max retries"
            },
            "dryRun": {
                "type": "boolean"
            },
            "note": {
                "anyOf": [{ "type": "string" }, { "type": "null" }],
                "description": "Optional reason"
            },
            "limit": {
                "type": ["integer", "null"]
            }
        },
        "required": ["issue", "weight", "retries", "dryRun", "limit"],
        "additionalProperties": false
    });

    let form = SchemaForm::from_schema(&schema);
    assert_eq!(
        form,
        SchemaForm::Object {
            fields: vec![
                field(
                    "issue",
                    Some("Issue URL to process"),
                    false,
                    false,
                    FieldKind::String
                ),
                field("weight", None, false, false, FieldKind::Number),
                field(
                    "retries",
                    Some("Max retries"),
                    false,
                    false,
                    FieldKind::Integer
                ),
                field("dryRun", None, false, false, FieldKind::Boolean),
                field(
                    "note",
                    Some("Optional reason"),
                    true,
                    true,
                    FieldKind::String
                ),
                field("limit", None, false, true, FieldKind::Integer),
            ],
        }
    );

    let payload = form
        .build_payload(&values(&[
            ("issue", "https://github.com/soodoh/stead/issues/328"),
            ("weight", "1.5"),
            ("retries", "3"),
            ("dryRun", "true"),
            ("note", ""),
            ("limit", ""),
        ]))
        .expect("valid primitive payload");
    assert_eq!(
        payload,
        json!({
            "issue": "https://github.com/soodoh/stead/issues/328",
            "weight": 1.5,
            "retries": 3,
            "dryRun": true,
            "limit": Value::Null
        })
    );
}

#[test]
fn literal_unions_become_choice_lists() {
    let schema = json!({
        "type": "object",
        "properties": {
            "mode": {
                "anyOf": [
                    { "const": "fast" },
                    { "const": "safe" },
                    { "const": "fast" }
                ],
                "description": "Execution mode"
            },
            "tier": {
                "oneOf": [
                    { "const": 1 },
                    { "const": 2 },
                    { "type": "null" }
                ]
            },
            "flavor": {
                "anyOf": [
                    { "anyOf": [{ "const": "alpha" }, { "const": "beta" }] },
                    { "type": "null" }
                ]
            },
            "status": {
                "enum": ["open", "closed", null]
            },
            "flag": {
                "const": true
            },
            "nestedChoice": {
                "anyOf": [
                    { "anyOf": [{ "const": "a" }, { "const": "b" }] },
                    { "const": "c" }
                ]
            },
            "nestedNullableChoice": {
                "anyOf": [
                    { "const": "a" },
                    { "anyOf": [{ "const": "b" }, { "type": "null" }] }
                ]
            },
            "enumAndConstChoice": {
                "anyOf": [{ "enum": ["a", "b"] }, { "const": "c" }]
            },
            "nullableEnumAndConstChoice": {
                "anyOf": [{ "enum": ["a", null] }, { "const": "b" }]
            },
            "quotedChoice": {
                "anyOf": [{ "const": "\"fast\"" }, { "const": "fast" }]
            },
            "nullArrayBranch": {
                "anyOf": [{ "type": "string" }, { "type": ["null"] }]
            }
        },
        "required": [
            "mode",
            "tier",
            "status",
            "flag",
            "nestedChoice",
            "nestedNullableChoice",
            "enumAndConstChoice",
            "nullableEnumAndConstChoice",
            "quotedChoice",
            "nullArrayBranch"
        ]
    });

    let form = SchemaForm::from_schema(&schema);
    assert_eq!(
        form,
        SchemaForm::Object {
            fields: vec![
                field(
                    "mode",
                    Some("Execution mode"),
                    false,
                    false,
                    FieldKind::Choice {
                        options: vec![json!("fast"), json!("safe")],
                    },
                ),
                field(
                    "tier",
                    None,
                    false,
                    true,
                    FieldKind::Choice {
                        options: vec![json!(1), json!(2)],
                    },
                ),
                field(
                    "flavor",
                    None,
                    true,
                    true,
                    FieldKind::Choice {
                        options: vec![json!("alpha"), json!("beta")],
                    },
                ),
                field(
                    "status",
                    None,
                    false,
                    true,
                    FieldKind::Choice {
                        options: vec![json!("open"), json!("closed")],
                    },
                ),
                field(
                    "flag",
                    None,
                    false,
                    false,
                    FieldKind::Choice {
                        options: vec![json!(true)],
                    },
                ),
                field(
                    "nestedChoice",
                    None,
                    false,
                    false,
                    FieldKind::Choice {
                        options: vec![json!("a"), json!("b"), json!("c")],
                    },
                ),
                field(
                    "nestedNullableChoice",
                    None,
                    false,
                    true,
                    FieldKind::Choice {
                        options: vec![json!("a"), json!("b")],
                    },
                ),
                field(
                    "enumAndConstChoice",
                    None,
                    false,
                    false,
                    FieldKind::Choice {
                        options: vec![json!("a"), json!("b"), json!("c")],
                    },
                ),
                field(
                    "nullableEnumAndConstChoice",
                    None,
                    false,
                    true,
                    FieldKind::Choice {
                        options: vec![json!("a"), json!("b")],
                    },
                ),
                field(
                    "quotedChoice",
                    None,
                    false,
                    false,
                    FieldKind::Choice {
                        options: vec![json!("\"fast\""), json!("fast")],
                    },
                ),
                field("nullArrayBranch", None, false, true, FieldKind::String),
            ],
        }
    );

    // Empty nullable choice yields null, and literal "null" on a nullable choice also yields null.
    let payload = form
        .build_payload(&values(&[
            ("mode", "safe"),
            ("tier", "null"),
            ("flavor", ""),
            ("status", ""),
            ("flag", "true"),
            ("nestedChoice", "b"),
            ("nestedNullableChoice", ""),
            ("enumAndConstChoice", "c"),
            ("nullableEnumAndConstChoice", ""),
            ("quotedChoice", "\"fast\""),
            ("nullArrayBranch", ""),
        ]))
        .expect("valid choices");
    assert_eq!(
        payload,
        json!({
            "mode": "safe",
            "tier": Value::Null,
            "status": Value::Null,
            "flag": true,
            "nestedChoice": "b",
            "nestedNullableChoice": Value::Null,
            "enumAndConstChoice": "c",
            "nullableEnumAndConstChoice": Value::Null,
            "quotedChoice": "\"fast\"",
            "nullArrayBranch": Value::Null
        })
    );

    // Quoted strings do not parse back as unquoted string choice options.
    let errors = form
        .build_payload(&values(&[
            ("mode", "\"fast\""),
            ("tier", "1"),
            ("status", "open"),
            ("flag", "true"),
            ("nestedChoice", "a"),
            ("nestedNullableChoice", "a"),
            ("enumAndConstChoice", "a"),
            ("nullableEnumAndConstChoice", "a"),
            ("quotedChoice", " \"fast\" "),
            ("nullArrayBranch", "ok"),
        ]))
        .expect_err("quoted string choices must be rejected");
    assert_eq!(
        errors,
        values(&[
            ("mode", "must be one of: fast, safe"),
            ("quotedChoice", "must be one of: \"fast\", fast"),
        ])
    );
}

#[test]
fn arrays_of_primitives_parse_one_item_per_line() {
    let schema = json!({
        "type": "object",
        "properties": {
            "tags": {
                "type": "array",
                "items": { "type": "string" },
                "description": "One tag per line"
            },
            "weights": {
                "type": "array",
                "items": { "type": "number" }
            },
            "ports": {
                "type": "array",
                "items": { "type": "integer" }
            },
            "flags": {
                "anyOf": [
                    { "type": "array", "items": { "type": "boolean" } },
                    { "type": "null" }
                ]
            },
            "extra": {
                "type": "array",
                "items": { "type": "string" }
            }
        },
        "required": ["tags", "weights", "ports", "flags"]
    });

    let form = SchemaForm::from_schema(&schema);
    assert_eq!(
        form,
        SchemaForm::Object {
            fields: vec![
                field(
                    "tags",
                    Some("One tag per line"),
                    false,
                    false,
                    FieldKind::Array {
                        item: ItemKind::String,
                    },
                ),
                field(
                    "weights",
                    None,
                    false,
                    false,
                    FieldKind::Array {
                        item: ItemKind::Number,
                    },
                ),
                field(
                    "ports",
                    None,
                    false,
                    false,
                    FieldKind::Array {
                        item: ItemKind::Integer,
                    },
                ),
                field(
                    "flags",
                    None,
                    false,
                    true,
                    FieldKind::Array {
                        item: ItemKind::Boolean,
                    },
                ),
                field(
                    "extra",
                    None,
                    true,
                    false,
                    FieldKind::Array {
                        item: ItemKind::String,
                    },
                ),
            ],
        }
    );

    let payload = form
        .build_payload(&values(&[
            ("tags", "alpha\n\n beta \n"),
            ("weights", "1\n2.5"),
            ("ports", ""),
            ("flags", ""),
            ("extra", "  \n  "),
        ]))
        .expect("valid arrays");
    assert_eq!(
        payload,
        json!({
            "tags": ["alpha", "beta"],
            "weights": [1, 2.5],
            "ports": [],
            "flags": Value::Null
        })
    );

    let errors = form
        .build_payload(&values(&[
            ("tags", "ok"),
            ("weights", "1\nnope"),
            ("ports", "80\n3.5\n443\nabc"),
            ("flags", "true\nyes"),
        ]))
        .expect_err("invalid array items");
    assert_eq!(
        errors,
        values(&[
            ("weights", "line 2: must be a number"),
            (
                "ports",
                "line 2: must be an integer; line 4: must be an integer"
            ),
            ("flags", "line 2: must be true or false"),
        ])
    );
}

#[test]
fn nested_objects_become_groups_with_dot_paths() {
    let schema = json!({
        "type": "object",
        "properties": {
            "server": {
                "type": "object",
                "description": "HTTP target",
                "properties": {
                    "host": { "type": "string" },
                    "tls": {
                        "type": "object",
                        "properties": {
                            "enabled": { "type": "boolean" }
                        },
                        "required": ["enabled"]
                    }
                },
                "required": ["host"]
            },
            "proxy": {
                "anyOf": [
                    {
                        "type": "object",
                        "properties": {
                            "url": { "type": "string" },
                            "port": { "type": "integer" }
                        },
                        "required": ["url", "port"]
                    },
                    { "type": "null" }
                ]
            },
            "meta": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        },
        "required": ["server", "proxy", "meta"]
    });

    let form = SchemaForm::from_schema(&schema);
    assert_eq!(
        form,
        SchemaForm::Object {
            fields: vec![
                field(
                    "server",
                    Some("HTTP target"),
                    false,
                    false,
                    FieldKind::Group {
                        fields: vec![
                            Field {
                                name: "host".to_owned(),
                                path: "server.host".to_owned(),
                                description: None,
                                optional: false,
                                nullable: false,
                                kind: FieldKind::String,
                            },
                            Field {
                                name: "tls".to_owned(),
                                path: "server.tls".to_owned(),
                                description: None,
                                optional: true,
                                nullable: false,
                                kind: FieldKind::Group {
                                    fields: vec![Field {
                                        name: "enabled".to_owned(),
                                        path: "server.tls.enabled".to_owned(),
                                        description: None,
                                        optional: false,
                                        nullable: false,
                                        kind: FieldKind::Boolean,
                                    }],
                                },
                            },
                        ],
                    },
                ),
                field(
                    "proxy",
                    None,
                    false,
                    true,
                    FieldKind::Group {
                        fields: vec![
                            Field {
                                name: "url".to_owned(),
                                path: "proxy.url".to_owned(),
                                description: None,
                                optional: false,
                                nullable: false,
                                kind: FieldKind::String,
                            },
                            Field {
                                name: "port".to_owned(),
                                path: "proxy.port".to_owned(),
                                description: None,
                                optional: false,
                                nullable: false,
                                kind: FieldKind::Integer,
                            },
                        ],
                    },
                ),
                field(
                    "meta",
                    None,
                    false,
                    false,
                    FieldKind::Group { fields: vec![] },
                ),
            ],
        }
    );

    assert_eq!(
        form.field("server.tls.enabled").map(|f| &f.kind),
        Some(&FieldKind::Boolean)
    );
    assert_eq!(form.field("server.missing"), None);

    let payload = form
        .build_payload(&values(&[("server.host", "localhost")]))
        .expect("valid nested payload");
    assert_eq!(
        payload,
        json!({
            "server": { "host": "localhost" },
            "proxy": Value::Null,
            "meta": {}
        })
    );

    let errors = form
        .build_payload(&values(&[
            ("server.host", "localhost"),
            ("proxy.url", "http://127.0.0.1"),
            ("proxy.port", "not-a-port"),
        ]))
        .expect_err("invalid nested child");
    assert_eq!(errors, values(&[("proxy.port", "must be an integer")]));

    let errors = form
        .build_payload(&values(&[
            ("server.host", " "),
            ("proxy.url", "http://127.0.0.1"),
        ]))
        .expect_err("missing nested required child");
    assert_eq!(errors, values(&[("proxy.port", "required")]));
}

#[test]
fn unsupported_schemas_fall_back_to_json_fields() {
    let schema = json!({
        "type": "object",
        "properties": {
            "env": {
                "type": "object",
                "additionalProperties": { "type": "string" },
                "description": "Record of env vars"
            },
            "openRecord": {
                "type": "object",
                "additionalProperties": true
            },
            "extensible": {
                "type": "object",
                "properties": { "a": { "type": "string" } },
                "additionalProperties": true
            },
            "missingRequired": {
                "type": "object",
                "properties": { "a": { "type": "string" } },
                "required": ["a", "b"]
            },
            "untypedObject": {
                "type": "object"
            },
            "action": {
                "anyOf": [
                    {
                        "type": "object",
                        "properties": { "kind": { "const": "retry" } },
                        "required": ["kind"]
                    },
                    {
                        "type": "object",
                        "properties": { "kind": { "const": "stop" } },
                        "required": ["kind"]
                    }
                ]
            },
            "mixed": {
                "anyOf": [{ "type": "string" }, { "type": "number" }]
            },
            "collidingChoice": {
                "anyOf": [{ "const": "1" }, { "const": 1 }]
            },
            "collidingNullChoice": {
                "anyOf": [{ "const": "null" }, { "const": "ok" }, { "type": "null" }]
            },
            "wrappedNullableNullLiteral": {
                "anyOf": [{ "const": "null" }, { "type": "null" }]
            },
            "wrappedNullableNullUnion": {
                "anyOf": [
                    { "anyOf": [{ "const": "null" }, { "const": "ok" }] },
                    { "type": "null" }
                ]
            },
            "wrappedNullableNullEnum": {
                "oneOf": [{ "enum": ["null", "ok"] }, { "type": "null" }]
            },
            "emptyConst": {
                "const": ""
            },
            "emptyUnionChoice": {
                "anyOf": [{ "const": "" }, { "const": "," }]
            },
            "emptyEnumChoice": {
                "enum": ["", ","]
            },
            "nullableObjectEnum": {
                "enum": [{ "a": 1 }, null]
            },
            "leadingNullObjectEnum": {
                "enum": [null, { "a": 1 }]
            },
            "nestedNullableUnion": {
                "anyOf": [{ "type": "string" }, { "type": ["number", "null"] }]
            },
            "nestedNullableAnyOfUnion": {
                "anyOf": [
                    { "type": "string" },
                    { "anyOf": [{ "type": "number" }, { "type": "null" }] }
                ]
            },
            "nullableEnumInUnion": {
                "anyOf": [{ "type": "string" }, { "enum": ["a", null] }]
            },
            "unionWithUnsupportedLiteral": {
                "anyOf": [
                    { "const": "a", "allOf": [{ "type": "string" }] },
                    { "const": "b" }
                ]
            },
            "items": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": { "id": { "type": "string" } }
                }
            },
            "nullableTags": {
                "type": "array",
                "items": { "type": ["string", "null"] }
            },
            "enumItems": {
                "type": "array",
                "items": { "type": "string", "enum": ["a", "b"] }
            },
            "anything": {},
            "nothing": { "type": "null" },
            "combined": {
                "allOf": [{ "type": "string" }]
            },
            "nullableRecord": {
                "anyOf": [
                    { "type": "object", "additionalProperties": { "type": "number" } },
                    { "type": "null" }
                ]
            }
        },
        "required": [
            "env",
            "openRecord",
            "extensible",
            "missingRequired",
            "untypedObject",
            "action",
            "mixed",
            "collidingChoice",
            "collidingNullChoice",
            "wrappedNullableNullLiteral",
            "wrappedNullableNullUnion",
            "wrappedNullableNullEnum",
            "emptyConst",
            "emptyUnionChoice",
            "emptyEnumChoice",
            "nullableObjectEnum",
            "leadingNullObjectEnum",
            "nestedNullableUnion",
            "nestedNullableAnyOfUnion",
            "nullableEnumInUnion",
            "unionWithUnsupportedLiteral",
            "items",
            "nullableTags",
            "enumItems",
            "anything",
            "nothing",
            "combined",
            "nullableRecord"
        ]
    });

    let form = SchemaForm::from_schema(&schema);
    assert_eq!(
        form,
        SchemaForm::Object {
            fields: vec![
                field(
                    "env",
                    Some("Record of env vars"),
                    false,
                    false,
                    FieldKind::Json
                ),
                field("openRecord", None, false, false, FieldKind::Json),
                field("extensible", None, false, false, FieldKind::Json),
                field("missingRequired", None, false, false, FieldKind::Json),
                field("untypedObject", None, false, false, FieldKind::Json),
                field("action", None, false, false, FieldKind::Json),
                field("mixed", None, false, false, FieldKind::Json),
                field("collidingChoice", None, false, false, FieldKind::Json),
                field("collidingNullChoice", None, false, true, FieldKind::Json),
                field(
                    "wrappedNullableNullLiteral",
                    None,
                    false,
                    true,
                    FieldKind::Json
                ),
                field(
                    "wrappedNullableNullUnion",
                    None,
                    false,
                    true,
                    FieldKind::Json
                ),
                field(
                    "wrappedNullableNullEnum",
                    None,
                    false,
                    true,
                    FieldKind::Json
                ),
                field("emptyConst", None, false, false, FieldKind::Json),
                field("emptyUnionChoice", None, false, false, FieldKind::Json),
                field("emptyEnumChoice", None, false, false, FieldKind::Json),
                field("nullableObjectEnum", None, false, true, FieldKind::Json),
                field("leadingNullObjectEnum", None, false, true, FieldKind::Json),
                field("nestedNullableUnion", None, false, true, FieldKind::Json),
                field(
                    "nestedNullableAnyOfUnion",
                    None,
                    false,
                    true,
                    FieldKind::Json
                ),
                field("nullableEnumInUnion", None, false, true, FieldKind::Json),
                field(
                    "unionWithUnsupportedLiteral",
                    None,
                    false,
                    false,
                    FieldKind::Json
                ),
                field("items", None, false, false, FieldKind::Json),
                field("nullableTags", None, false, false, FieldKind::Json),
                field("enumItems", None, false, false, FieldKind::Json),
                field("anything", None, false, false, FieldKind::Json),
                field("nothing", None, false, true, FieldKind::Json),
                field("combined", None, false, false, FieldKind::Json),
                field("nullableRecord", None, false, true, FieldKind::Json),
            ],
        }
    );

    // Pure null and nullable fallback fields both emit null when left empty.
    let valid_inputs = [
        ("env", r#"{"RUST_LOG":"info"}"#),
        ("openRecord", r#"{"a":1}"#),
        ("extensible", r#"{"a":"x","extra":2}"#),
        ("missingRequired", r#"{"a":"x","b":true}"#),
        ("untypedObject", r#"{"any":1}"#),
        ("action", r#"{"kind":"retry"}"#),
        ("mixed", "42"),
        ("collidingChoice", "1"),
        ("collidingNullChoice", r#""null""#),
        ("wrappedNullableNullLiteral", ""),
        ("wrappedNullableNullUnion", r#""null""#),
        ("wrappedNullableNullEnum", ""),
        ("emptyConst", r#""""#),
        ("emptyUnionChoice", r#""""#),
        ("emptyEnumChoice", r#"",""#),
        ("nullableObjectEnum", ""),
        ("leadingNullObjectEnum", ""),
        ("nestedNullableUnion", ""),
        ("nestedNullableAnyOfUnion", ""),
        ("nullableEnumInUnion", ""),
        ("unionWithUnsupportedLiteral", r#""a""#),
        ("items", r#"[{"id":"1"}]"#),
        ("nullableTags", r#"["x", null]"#),
        ("enumItems", r#"["a"]"#),
        ("anything", "true"),
        ("nothing", ""),
        ("combined", r#""ok""#),
        ("nullableRecord", ""),
    ];
    let payload = form
        .build_payload(&values(&valid_inputs))
        .expect("valid json fallbacks");
    assert_eq!(
        payload,
        json!({
            "env": { "RUST_LOG": "info" },
            "openRecord": { "a": 1 },
            "extensible": { "a": "x", "extra": 2 },
            "missingRequired": { "a": "x", "b": true },
            "untypedObject": { "any": 1 },
            "action": { "kind": "retry" },
            "mixed": 42,
            "collidingChoice": 1,
            "collidingNullChoice": "null",
            "wrappedNullableNullLiteral": null,
            "wrappedNullableNullUnion": "null",
            "wrappedNullableNullEnum": null,
            "emptyConst": "",
            "emptyUnionChoice": "",
            "emptyEnumChoice": ",",
            "nullableObjectEnum": null,
            "leadingNullObjectEnum": null,
            "nestedNullableUnion": null,
            "nestedNullableAnyOfUnion": null,
            "nullableEnumInUnion": null,
            "unionWithUnsupportedLiteral": "a",
            "items": [{ "id": "1" }],
            "nullableTags": ["x", null],
            "enumItems": ["a"],
            "anything": true,
            "nothing": null,
            "combined": "ok",
            "nullableRecord": null
        })
    );

    let errors = form
        .build_payload(&with_override(&valid_inputs, "env", "{broken"))
        .expect_err("invalid json field");
    assert_eq!(errors.len(), 1);
    assert!(errors["env"].starts_with("invalid JSON:"), "{errors:?}");
}

#[test]
fn non_object_root_schemas_become_a_single_root_field() {
    let record_root = json!({
        "type": "object",
        "additionalProperties": { "type": "number" },
        "description": "Metric map"
    });
    let form = SchemaForm::from_schema(&record_root);
    assert_eq!(
        form,
        SchemaForm::Value {
            field: Box::new(field(
                "$",
                Some("Metric map"),
                false,
                false,
                FieldKind::Json
            )),
        }
    );
    assert_eq!(
        form.build_payload(&values(&[("$", r#"{"a":1,"b":2.5}"#)]))
            .expect("valid root record"),
        json!({ "a": 1, "b": 2.5 })
    );
    assert_eq!(
        form.build_payload(&values(&[])).expect_err("empty root"),
        values(&[("$", "required")])
    );

    let nullable_union_root = json!({
        "anyOf": [
            { "type": "object", "properties": { "a": { "type": "string" } } },
            { "type": "object", "properties": { "b": { "type": "number" } } },
            { "type": "null" }
        ]
    });
    let form = SchemaForm::from_schema(&nullable_union_root);
    assert_eq!(
        form,
        SchemaForm::Value {
            field: Box::new(field("$", None, false, true, FieldKind::Json)),
        }
    );
    assert_eq!(form.build_payload(&values(&[])), Ok(Value::Null));

    // Bare untyped object falls back to a JSON field consistently at root and nested levels.
    let untyped_root = SchemaForm::from_schema(&json!({ "type": "object" }));
    assert_eq!(
        untyped_root,
        SchemaForm::Value {
            field: Box::new(field("$", None, false, false, FieldKind::Json)),
        }
    );

    // Closed empty object schema stays an object form with no fields.
    let empty_obj = SchemaForm::from_schema(&json!({
        "type": "object",
        "properties": {},
        "additionalProperties": false
    }));
    assert_eq!(empty_obj, SchemaForm::Object { fields: vec![] });
    assert_eq!(empty_obj.build_payload(&values(&[])), Ok(json!({})));
}

#[test]
fn invalid_values_report_all_field_errors_and_edge_cases() {
    let schema = json!({
        "type": "object",
        "properties": {
            "title": { "type": "string" },
            "ratio": { "type": "number" },
            "count": { "type": "integer" },
            "confirm": { "type": "boolean" },
            "mode": {
                "anyOf": [{ "const": "fast" }, { "const": "safe" }]
            },
            "raw": { "type": "object", "additionalProperties": { "type": "string" } },
            "note": {
                "anyOf": [
                    { "type": "string", "description": "Inner help" },
                    { "type": "null" }
                ]
            },
            "inner": {
                "type": "object",
                "properties": {
                    "code": { "type": "integer" }
                },
                "required": ["code"]
            }
        },
        "required": ["title", "ratio", "count", "confirm", "mode", "raw", "inner"]
    });

    let form = SchemaForm::from_schema(&schema);
    assert_eq!(
        form.field("note").and_then(|f| f.description.as_deref()),
        Some("Inner help")
    );

    assert_eq!(
        form.build_payload(&values(&[])).expect_err("all required"),
        values(&[
            ("title", "required"),
            ("ratio", "required"),
            ("count", "required"),
            ("confirm", "required"),
            ("mode", "required"),
            ("raw", "required"),
            ("inner.code", "required"),
        ])
    );

    let base = [
        ("title", "ok"),
        ("ratio", "1.5"),
        ("count", "1"),
        ("confirm", "true"),
        ("mode", "fast"),
        ("raw", "{}"),
        ("inner.code", "2"),
    ];
    for (key, bad_values, expected) in [
        (
            "ratio",
            &["NaN", "Infinity", "1_000", "\"42\"", "abc"][..],
            "must be a number",
        ),
        (
            "count",
            &["3.14", "1.0", "1e2", "abc"][..],
            "must be an integer",
        ),
        (
            "confirm",
            &["yes", "1", "TRUE"][..],
            "must be true or false",
        ),
    ] {
        for bad in bad_values {
            let errors = form
                .build_payload(&with_override(&base, key, bad))
                .expect_err(bad);
            assert_eq!(errors, values(&[(key, expected)]));
        }
    }

    let errors = form
        .build_payload(&values(&[
            ("title", "ok"),
            ("ratio", "1.5"),
            ("count", "1"),
            ("confirm", "false"),
            ("mode", "turbo"),
            ("raw", "{}"),
            ("inner.code", "nope"),
        ]))
        .expect_err("bad choice and nested int");
    assert_eq!(
        errors,
        values(&[
            ("mode", "must be one of: fast, safe"),
            ("inner.code", "must be an integer"),
        ])
    );

    let payload = form
        .build_payload(&values(&[
            ("title", "ok"),
            ("ratio", "-0.5"),
            ("count", "0"),
            ("confirm", "false"),
            ("mode", "safe"),
            ("raw", r#"{"k":"v"}"#),
            ("note", " "),
            ("inner.code", "7"),
            ("unknown", "ignored"),
        ]))
        .expect("valid payload with whitespace string and unknown key");
    assert_eq!(
        payload,
        json!({
            "title": "ok",
            "ratio": -0.5,
            "count": 0,
            "confirm": false,
            "mode": "safe",
            "raw": { "k": "v" },
            "note": " ",
            "inner": { "code": 7 }
        })
    );
}

#[test]
fn wrapped_nullable_and_single_branch_unions_preserve_kind_and_descriptions() {
    let schema = json!({
        "type": "object",
        "properties": {
            "nullableChoice": {
                "anyOf": [
                    {
                        "anyOf": [{ "const": "fast" }, { "const": "safe" }],
                        "description": "Execution mode"
                    },
                    { "type": "null" }
                ]
            },
            "outerDescWins": {
                "anyOf": [
                    {
                        "anyOf": [{ "const": "fast" }, { "const": "safe" }],
                        "description": "Inner mode"
                    },
                    { "type": "null" }
                ],
                "description": "Outer mode"
            },
            "doubleNullable": {
                "anyOf": [
                    {
                        "anyOf": [{ "type": "string" }, { "type": "null" }],
                        "description": "Optional note"
                    },
                    { "type": "null" }
                ]
            },
            "nullableMixed": {
                "anyOf": [
                    {
                        "anyOf": [{ "type": "string" }, { "type": "number" }],
                        "description": "Mixed"
                    },
                    { "type": "null" }
                ]
            },
            "nullableObjectUnion": {
                "oneOf": [
                    {
                        "oneOf": [
                            {
                                "type": "object",
                                "properties": { "a": { "type": "string" } },
                                "required": ["a"]
                            },
                            {
                                "type": "object",
                                "properties": { "b": { "type": "number" } },
                                "required": ["b"]
                            }
                        ],
                        "description": "Action payload"
                    },
                    { "type": "null" }
                ]
            },
            "nullableCollidingChoice": {
                "anyOf": [
                    {
                        "anyOf": [{ "const": "null" }, { "const": "ok" }],
                        "description": "Status token"
                    },
                    { "type": "null" }
                ]
            },
            "nullableSingleNested": {
                "anyOf": [
                    {
                        "anyOf": [{ "type": "string" }],
                        "description": "Help"
                    },
                    { "type": "null" }
                ]
            },
            "singleString": {
                "anyOf": [{ "type": "string" }]
            },
            "singleNumber": {
                "oneOf": [{ "type": "number", "description": "Score" }]
            },
            "singleInteger": {
                "anyOf": [{ "type": "integer" }]
            },
            "singleBoolean": {
                "oneOf": [{ "type": "boolean" }]
            },
            "singleArray": {
                "anyOf": [
                    {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Labels"
                    }
                ]
            },
            "singleObject": {
                "oneOf": [
                    {
                        "type": "object",
                        "properties": {
                            "host": { "type": "string" }
                        },
                        "required": ["host"],
                        "description": "Target"
                    }
                ]
            },
            "singleConst": {
                "anyOf": [{ "const": "a", "description": "Only option" }]
            },
            "singleEnum": {
                "anyOf": [{ "enum": ["a", "b"], "description": "Mode" }]
            },
            "singleNull": {
                "anyOf": [{ "type": "null", "description": "Always null" }]
            },
            "describedNestedLiteral": {
                "anyOf": [
                    { "anyOf": [{ "const": "a" }], "description": "Alpha" },
                    { "const": "b" }
                ]
            },
            "describedNestedNullableLiteral": {
                "oneOf": [
                    { "anyOf": [{ "const": "a" }], "description": "Alpha" },
                    { "const": "b" },
                    { "type": "null" }
                ]
            }
        },
        "required": [
            "nullableChoice",
            "outerDescWins",
            "doubleNullable",
            "nullableMixed",
            "nullableObjectUnion",
            "nullableCollidingChoice",
            "nullableSingleNested",
            "singleString",
            "singleNumber",
            "singleInteger",
            "singleBoolean",
            "singleArray",
            "singleObject",
            "singleConst",
            "singleEnum",
            "singleNull",
            "describedNestedLiteral",
            "describedNestedNullableLiteral"
        ]
    });

    let form = SchemaForm::from_schema(&schema);
    assert_eq!(
        form,
        SchemaForm::Object {
            fields: vec![
                field(
                    "nullableChoice",
                    Some("Execution mode"),
                    false,
                    true,
                    FieldKind::Choice {
                        options: vec![json!("fast"), json!("safe")],
                    },
                ),
                field(
                    "outerDescWins",
                    Some("Outer mode"),
                    false,
                    true,
                    FieldKind::Choice {
                        options: vec![json!("fast"), json!("safe")],
                    },
                ),
                field(
                    "doubleNullable",
                    Some("Optional note"),
                    false,
                    true,
                    FieldKind::String,
                ),
                field("nullableMixed", Some("Mixed"), false, true, FieldKind::Json),
                field(
                    "nullableObjectUnion",
                    Some("Action payload"),
                    false,
                    true,
                    FieldKind::Json,
                ),
                field(
                    "nullableCollidingChoice",
                    Some("Status token"),
                    false,
                    true,
                    FieldKind::Json,
                ),
                field(
                    "nullableSingleNested",
                    Some("Help"),
                    false,
                    true,
                    FieldKind::String,
                ),
                field("singleString", None, false, false, FieldKind::String),
                field(
                    "singleNumber",
                    Some("Score"),
                    false,
                    false,
                    FieldKind::Number,
                ),
                field("singleInteger", None, false, false, FieldKind::Integer),
                field("singleBoolean", None, false, false, FieldKind::Boolean),
                field(
                    "singleArray",
                    Some("Labels"),
                    false,
                    false,
                    FieldKind::Array {
                        item: ItemKind::String,
                    },
                ),
                field(
                    "singleObject",
                    Some("Target"),
                    false,
                    false,
                    FieldKind::Group {
                        fields: vec![Field {
                            name: "host".to_owned(),
                            path: "singleObject.host".to_owned(),
                            description: None,
                            optional: false,
                            nullable: false,
                            kind: FieldKind::String,
                        }],
                    },
                ),
                field(
                    "singleConst",
                    Some("Only option"),
                    false,
                    false,
                    FieldKind::Choice {
                        options: vec![json!("a")],
                    },
                ),
                field(
                    "singleEnum",
                    Some("Mode"),
                    false,
                    false,
                    FieldKind::Choice {
                        options: vec![json!("a"), json!("b")],
                    },
                ),
                field(
                    "singleNull",
                    Some("Always null"),
                    false,
                    true,
                    FieldKind::Json,
                ),
                field(
                    "describedNestedLiteral",
                    None,
                    false,
                    false,
                    FieldKind::Choice {
                        options: vec![json!("a"), json!("b")],
                    },
                ),
                field(
                    "describedNestedNullableLiteral",
                    None,
                    false,
                    true,
                    FieldKind::Choice {
                        options: vec![json!("a"), json!("b")],
                    },
                ),
            ],
        }
    );

    let valid_inputs = [
        ("nullableChoice", ""),
        ("outerDescWins", "fast"),
        ("doubleNullable", ""),
        ("nullableMixed", ""),
        ("nullableObjectUnion", ""),
        ("nullableCollidingChoice", r#""null""#),
        ("nullableSingleNested", "hello"),
        ("singleString", "text"),
        ("singleNumber", "2.5"),
        ("singleInteger", "7"),
        ("singleBoolean", "true"),
        ("singleArray", "one\ntwo"),
        ("singleObject.host", "localhost"),
        ("singleConst", "a"),
        ("singleEnum", "b"),
        ("singleNull", ""),
        ("describedNestedLiteral", "a"),
        ("describedNestedNullableLiteral", ""),
    ];
    let payload = form
        .build_payload(&values(&valid_inputs))
        .expect("valid wrapped and single-branch union payload");
    assert_eq!(
        payload,
        json!({
            "nullableChoice": Value::Null,
            "outerDescWins": "fast",
            "doubleNullable": Value::Null,
            "nullableMixed": Value::Null,
            "nullableObjectUnion": Value::Null,
            "nullableCollidingChoice": "null",
            "nullableSingleNested": "hello",
            "singleString": "text",
            "singleNumber": 2.5,
            "singleInteger": 7,
            "singleBoolean": true,
            "singleArray": ["one", "two"],
            "singleObject": { "host": "localhost" },
            "singleConst": "a",
            "singleEnum": "b",
            "singleNull": Value::Null,
            "describedNestedLiteral": "a",
            "describedNestedNullableLiteral": Value::Null
        })
    );

    let errors = form
        .build_payload(&with_override(&valid_inputs, "singleInteger", "nope"))
        .expect_err("invalid single-branch integer");
    assert_eq!(errors, values(&[("singleInteger", "must be an integer")]));
}
