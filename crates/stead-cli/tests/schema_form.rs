//! Golden tests for `pages::schema_form`: JSON Schemas from `#120`'s `s` builder in, form fields
//! out; form values in, payloads or per-field errors keyed by field path out.

use serde_json::{Value, json};
use stead_cli::app::pages::schema_form::{Field, FieldKind, FormValues, ItemKind, SchemaForm};

fn values(entries: &[(&str, &str)]) -> FormValues {
    entries
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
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
        SchemaForm {
            is_object: true,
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
            }
        },
        "required": ["mode", "tier", "status", "flag"]
    });

    let form = SchemaForm::from_schema(&schema);
    assert_eq!(
        form,
        SchemaForm {
            is_object: true,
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
            ],
        }
    );

    let payload = form
        .build_payload(&values(&[
            ("mode", "safe"),
            ("tier", "2"),
            ("flavor", ""),
            ("status", ""),
            ("flag", "true"),
        ]))
        .expect("valid choices");
    assert_eq!(
        payload,
        json!({
            "mode": "safe",
            "tier": 2,
            "status": Value::Null,
            "flag": true
        })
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
        SchemaForm {
            is_object: true,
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
        SchemaForm {
            is_object: true,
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

    // Optional nested group omitted when all descendants are empty; nullable nested group is null.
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

    // Partially filled nullable group validates all of its required children.
    let errors = form
        .build_payload(&values(&[
            ("server.host", "localhost"),
            ("proxy.url", "http://127.0.0.1"),
            ("proxy.port", "not-a-port"),
        ]))
        .expect_err("invalid nested child");
    assert_eq!(errors, values(&[("proxy.port", "must be an integer")]));

    // Empty child in an otherwise populated nested group reports the child's path.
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
            "action",
            "mixed",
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
        SchemaForm {
            is_object: true,
            fields: vec![
                field(
                    "env",
                    Some("Record of env vars"),
                    false,
                    false,
                    FieldKind::Json
                ),
                field("openRecord", None, false, false, FieldKind::Json),
                field("action", None, false, false, FieldKind::Json),
                field("mixed", None, false, false, FieldKind::Json),
                field("items", None, false, false, FieldKind::Json),
                field("nullableTags", None, false, false, FieldKind::Json),
                field("enumItems", None, false, false, FieldKind::Json),
                field("anything", None, false, false, FieldKind::Json),
                field("nothing", None, false, false, FieldKind::Json),
                field("combined", None, false, false, FieldKind::Json),
                field("nullableRecord", None, false, true, FieldKind::Json),
            ],
        }
    );

    let payload = form
        .build_payload(&values(&[
            ("env", r#"{"RUST_LOG":"info"}"#),
            ("openRecord", r#"{"a":1}"#),
            ("action", r#"{"kind":"retry"}"#),
            ("mixed", "42"),
            ("items", r#"[{"id":"1"}]"#),
            ("nullableTags", r#"["x", null]"#),
            ("enumItems", r#"["a"]"#),
            ("anything", "true"),
            ("nothing", "null"),
            ("combined", r#""ok""#),
            ("nullableRecord", ""),
        ]))
        .expect("valid json fallbacks");
    assert_eq!(
        payload,
        json!({
            "env": { "RUST_LOG": "info" },
            "openRecord": { "a": 1 },
            "action": { "kind": "retry" },
            "mixed": 42,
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
        .build_payload(&values(&[
            ("env", "{broken"),
            ("openRecord", "{}"),
            ("action", "{}"),
            ("mixed", "1"),
            ("items", "[]"),
            ("nullableTags", "[]"),
            ("enumItems", "[]"),
            ("anything", "null"),
            ("nothing", "null"),
            ("combined", r#""ok""#),
            ("nullableRecord", ""),
        ]))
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
        SchemaForm {
            is_object: false,
            fields: vec![field(
                "$",
                Some("Metric map"),
                false,
                false,
                FieldKind::Json
            )],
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
        SchemaForm {
            is_object: false,
            fields: vec![field("$", None, false, true, FieldKind::Json)],
        }
    );
    assert_eq!(form.build_payload(&values(&[])), Ok(Value::Null));

    // A plain empty object schema stays an object form with no fields.
    let empty_obj = SchemaForm::from_schema(&json!({ "type": "object" }));
    assert_eq!(
        empty_obj,
        SchemaForm {
            is_object: true,
            fields: vec![],
        }
    );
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

    // Every required field empty is reported at once.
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

    // Invalid formats across all primitive kinds and choices.
    for bad_number in ["NaN", "Infinity", "1_000", "\"42\"", "abc"] {
        let errors = form
            .build_payload(&values(&[
                ("title", "ok"),
                ("ratio", bad_number),
                ("count", "1"),
                ("confirm", "true"),
                ("mode", "fast"),
                ("raw", "{}"),
                ("inner.code", "2"),
            ]))
            .expect_err(bad_number);
        assert_eq!(errors, values(&[("ratio", "must be a number")]));
    }
    for bad_int in ["3.14", "1.0", "1e2", "abc"] {
        let errors = form
            .build_payload(&values(&[
                ("title", "ok"),
                ("ratio", "1.5"),
                ("count", bad_int),
                ("confirm", "true"),
                ("mode", "fast"),
                ("raw", "{}"),
                ("inner.code", "2"),
            ]))
            .expect_err(bad_int);
        assert_eq!(errors, values(&[("count", "must be an integer")]));
    }
    for bad_bool in ["yes", "1", "TRUE"] {
        let errors = form
            .build_payload(&values(&[
                ("title", "ok"),
                ("ratio", "1.5"),
                ("count", "1"),
                ("confirm", bad_bool),
                ("mode", "fast"),
                ("raw", "{}"),
                ("inner.code", "2"),
            ]))
            .expect_err(bad_bool);
        assert_eq!(errors, values(&[("confirm", "must be true or false")]));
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

    // Optional+nullable string preserves spaces when non-empty, and unknown form keys are ignored.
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
