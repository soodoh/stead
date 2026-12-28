use std::fs;

use serde_json::{Value, json};
use stead_engine::{Mismatch, WorkflowDefinition, load_folder, validate};
use tempfile::tempdir;

/// Loads `source` as the only workflow file, and returns its definition.
async fn load(source: &str) -> WorkflowDefinition {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("probe.ts"), source).unwrap();
    let loaded = load_folder(dir.path()).await.expect("folder should load");
    loaded
        .workflow("probe")
        .expect("probe workflow")
        .definition
        .clone()
}

/// Returns what `expression`, which may use `s`, evaluated to in a workflow file. It's read back
/// through the Workflow's `payload` JSON Schema.
async fn eval(expression: &str) -> Value {
    let definition = load(&format!(
        r#"
import {{ s, workflow }} from "stead";
const result = {expression};
export default workflow("probe", {{ payload: {{ toJSONSchema: () => ({{ result }}) }} }}, async () => {{}});
"#
    ))
    .await;
    definition.payload.expect("payload schema")["result"].clone()
}

#[tokio::test]
async fn a_workflow_takes_s_schemas_for_its_payload_and_return_value() {
    let definition = load(
        r#"
import { s, workflow } from "stead";
export default workflow(
    "probe",
    { payload: s.object({ issue: s.string() }), returns: s.literal("done") },
    async () => "done",
);
"#,
    )
    .await;
    assert_eq!(
        definition.payload,
        Some(json!({
            "type": "object",
            "properties": { "issue": { "type": "string" } },
            "required": ["issue"],
            "additionalProperties": false,
        }))
    );
    assert_eq!(definition.returns, Some(json!({ "const": "done" })));
}

/// The schema the golden mismatch cases share, written as an `s` expression.
const TASK: &str = r#"s.object({
    id: s.string(),
    steps: s.array(s.object({ name: s.string(), "exit code": s.number(), ok: s.boolean() })),
    note: s.optional(s.string()),
    owner: s.nullable(s.object({ login: s.string() })),
    labels: s.record(s.number()),
    result: s.union(
        s.object({ status: s.literal("done"), url: s.string() }),
        s.object({ status: s.literal("failed"), reason: s.string() }),
    ),
    priority: s.literal("low", "high"),
})"#;

/// Checks `value` against the `s` expression `schema` twice: in the workflow with `check()`, and
/// in Rust against the schema's `toJSONSchema()` export. Both must agree.
async fn mismatches(schema: &str, value: &Value) -> Vec<(String, String)> {
    let result = eval(&format!(
        "((schema) => ({{ exported: schema.toJSONSchema(), checked: schema.check({value}) }}))({schema})"
    ))
    .await;
    let checked: Vec<Mismatch> = serde_json::from_value(result["checked"].clone()).unwrap();
    let validated = validate(&result["exported"], value).expect("usable schema");
    assert_eq!(
        checked, validated,
        "`check()` and the Rust validator differ"
    );
    validated
        .into_iter()
        .map(|mismatch| (mismatch.path, mismatch.message))
        .collect()
}

fn expected(mismatches: &[(&str, &str)]) -> Vec<(String, String)> {
    mismatches
        .iter()
        .map(|(path, message)| ((*path).to_owned(), (*message).to_owned()))
        .collect()
}

#[tokio::test]
async fn a_value_that_fits_has_no_mismatches() {
    let value = json!({
        "id": "a",
        "steps": [{ "name": "build", "exit code": 0, "ok": true }],
        "owner": null,
        "labels": {},
        "result": { "status": "failed", "reason": "timeout" },
        "priority": "high",
    });
    assert_eq!(mismatches(TASK, &value).await, expected(&[]));
}

#[tokio::test]
async fn every_mismatch_comes_back_with_its_json_path() {
    let value = json!({
        "steps": [
            { "name": "build", "exit code": 0, "ok": true },
            { "name": 7, "exit code": "1", "extra": null },
            "lint",
        ],
        "note": null,
        "owner": { "login": 1 },
        "labels": { "bug": 1, "needs info": "2" },
        "result": { "status": "done", "reason": "?" },
        "priority": "medium",
        "surprise": true,
    });
    assert_eq!(
        mismatches(TASK, &value).await,
        expected(&[
            ("$.id", "required property is missing"),
            ("$.steps[1].name", "expected string, got number"),
            (r#"$.steps[1]["exit code"]"#, "expected number, got string"),
            ("$.steps[1].ok", "required property is missing"),
            ("$.steps[1].extra", "unexpected property"),
            ("$.steps[2]", "expected object, got string"),
            ("$.note", "expected string, got null"),
            ("$.owner.login", "expected string, got number"),
            (r#"$.labels["needs info"]"#, "expected number, got string"),
            ("$.result.url", "required property is missing"),
            ("$.result.reason", "unexpected property"),
            ("$.priority", r#"expected "low" or "high""#),
            ("$.surprise", "unexpected property"),
        ])
    );
}

#[tokio::test]
async fn primitive_literal_and_union_mismatches_say_what_was_expected() {
    for (schema, value, message) in [
        ("s.string()", json!(1), "expected string, got number"),
        ("s.number()", json!("1"), "expected number, got string"),
        ("s.boolean()", json!(null), "expected boolean, got null"),
        ("s.null()", json!(false), "expected null, got boolean"),
        ("s.literal(3)", json!(4), "expected 3"),
        (
            "s.literal(true)",
            json!("true"),
            "expected true, got string",
        ),
        (
            "s.array(s.string())",
            json!({}),
            "expected array, got object",
        ),
        (
            "s.record(s.string())",
            json!([]),
            "expected object, got array",
        ),
        (
            "s.nullable(s.string())",
            json!(1),
            "expected string or null, got number",
        ),
        (
            "s.union(s.string(), s.number())",
            json!([]),
            "expected string or number, got array",
        ),
        (
            r#"s.nullable(s.literal("a", "b"))"#,
            json!("c"),
            r#"expected "a" or "b" or null"#,
        ),
    ] {
        assert_eq!(
            mismatches(schema, &value).await,
            expected(&[("$", message)]),
            "{schema} against {value}"
        );
    }
}

#[tokio::test]
async fn literals_unions_and_unknown_accept_their_values() {
    for (schema, value) in [
        ("s.literal(1)", json!(1.0)),
        ("s.literal(null)", json!(null)),
        ("s.unknown()", json!({ "any": [1, "two", null] })),
        ("s.nullable(s.number())", json!(null)),
        ("s.union(s.string(), s.number())", json!(2)),
    ] {
        assert_eq!(
            mismatches(schema, &value).await,
            expected(&[]),
            "{schema} against {value}"
        );
    }
}

#[tokio::test]
async fn a_union_that_cannot_tell_its_branch_lists_each_one() {
    let schema = "s.union(s.object({ a: s.string() }), s.object({ b: s.number() }))";
    assert_eq!(
        mismatches(schema, &json!({ "a": 1 })).await,
        expected(&[
            ("$", "matches none of the allowed schemas"),
            ("$.a", "option 1: expected string, got number"),
            ("$.b", "option 2: required property is missing"),
            ("$.a", "option 2: unexpected property"),
        ])
    );
}

#[tokio::test]
async fn only_a_literal_every_branch_has_tells_a_union_which_one_was_meant() {
    // `on` is a literal in one branch only, so it rules neither out.
    let schema = r#"s.union(
        s.object({ kind: s.literal("a"), on: s.literal(true) }),
        s.object({ kind: s.string(), n: s.number() }),
    )"#;
    assert_eq!(
        mismatches(schema, &json!({ "kind": "a", "on": false })).await,
        expected(&[
            ("$", "matches none of the allowed schemas"),
            ("$.on", "option 1: expected true"),
            ("$.n", "option 2: required property is missing"),
            ("$.on", "option 2: unexpected property"),
        ])
    );

    // A literal every branch has still picks one when another literal is wrong in all of them.
    let schema = r#"s.union(
        s.object({ kind: s.literal("a"), v: s.literal(1) }),
        s.object({ kind: s.literal("b"), v: s.literal(1) }),
    )"#;
    assert_eq!(
        mismatches(schema, &json!({ "kind": "a", "v": 2 })).await,
        expected(&[("$.v", "expected 1")])
    );
}

#[tokio::test]
async fn s_exports_json_schema_for_every_constructor() {
    let schema = eval(
        r#"s.object({
            text: s.string(),
            count: s.number(),
            flag: s.boolean(),
            nothing: s.null(),
            anything: s.unknown(),
            one: s.literal("a"),
            some: s.literal("a", "b", "a"),
            list: s.array(s.string()),
            map: s.record(s.boolean()),
            either: s.union(s.string(), s.number()),
            maybe: s.nullable(s.string()),
            extra: s.optional(s.nullable(s.number())),
        }).toJSONSchema()"#,
    )
    .await;
    let exported = json!({
        "type": "object",
        "properties": {
            "text": { "type": "string" },
            "count": { "type": "number" },
            "flag": { "type": "boolean" },
            "nothing": { "type": "null" },
            "anything": {},
            "one": { "const": "a" },
            "some": { "enum": ["a", "b"] },
            "list": { "type": "array", "items": { "type": "string" } },
            "map": { "type": "object", "additionalProperties": { "type": "boolean" } },
            "either": { "anyOf": [{ "type": "string" }, { "type": "number" }] },
            "maybe": { "anyOf": [{ "type": "string" }, { "type": "null" }] },
            "extra": { "anyOf": [{ "type": "number" }, { "type": "null" }] },
        },
        "required": [
            "text", "count", "flag", "nothing", "anything", "one", "some", "list", "map",
            "either", "maybe",
        ],
        "additionalProperties": false,
    });
    // Compared as text, so that the properties keep their declared order.
    assert_eq!(schema.to_string(), exported.to_string());
}

#[tokio::test]
async fn check_reads_a_value_the_way_it_is_stored() {
    let result = eval(
        r#"[
            s.object({ a: s.optional(s.string()) }).check({ a: undefined }),
            s.optional(s.string()).check(undefined),
            s.unknown().check(undefined),
            s.string().check(undefined),
            s.number().check(NaN),
            s.string().check("\ud800"),
            s.record(s.number()).check({ "\ud800": 1 }),
            s.object({ "\udc00": s.literal("\ud800") }).check({ "\udc00": "\ud800" }),
            s.string().check("\\ud800 😀"),
            s.nullable(s.unknown()).check(undefined),
            s.union(s.string(), s.unknown()).check(undefined),
            s.record(s.number()).check({ "\\ud800": "1" }),
        ]"#,
    )
    .await;
    assert_eq!(
        result,
        json!([
            [],
            [],
            [],
            [{ "path": "$", "message": "expected a JSON value" }],
            [{ "path": "$", "message": "expected number, got null" }],
            [],
            [],
            [],
            [],
            [],
            [],
            [{ "path": r#"$["\\ud800"]"#, "message": "expected number, got string" }],
        ])
    );
}

#[tokio::test]
async fn s_refuses_what_json_schema_cannot_say() {
    for expression in [
        "s.array(s.optional(s.string()))",
        "s.record(s.optional(s.string()))",
        "s.union(s.string(), s.optional(s.number()))",
        "s.nullable(s.optional(s.string()))",
        "s.union()",
        "s.literal()",
        "s.literal(Infinity)",
        "s.literal({})",
        r#"s.object({ id: { type: "string" } })"#,
        "s.array(undefined)",
    ] {
        let error = eval(&format!(
            "(() => {{ try {{ {expression}; return null; }} catch (error) {{ return error.name; }} }})()"
        ))
        .await;
        assert_eq!(error, json!("TypeError"), "{expression}");
    }
}

#[test]
fn validate_checks_hand_written_schemas() {
    let schema = json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "title": "Issue",
        "type": "object",
        "properties": { "issue": { "type": ["string", "null"], "description": "URL" } },
        "required": ["issue", "repo"],
    });
    assert_eq!(
        validate(&schema, &json!({ "issue": null, "repo": 1, "more": 2 })),
        Ok(vec![])
    );
    let found: Vec<String> = validate(&schema, &json!({ "issue": 1 }))
        .unwrap()
        .iter()
        .map(Mismatch::to_string)
        .collect();
    assert_eq!(
        found,
        [
            "$.issue: expected string or null, got number",
            "$.repo: required property is missing",
        ]
    );
}

#[test]
fn validate_refuses_a_schema_it_cannot_fully_check() {
    for (schema, location, reason) in [
        (
            json!({ "type": "object", "properties": { "n": { "minimum": 1 } } }),
            "#/properties/n",
            "unsupported keyword `minimum`",
        ),
        (
            json!({ "anyOf": [{ "type": "string" }, { "$ref": "#" }] }),
            "#/anyOf/1",
            "unsupported keyword `$ref`",
        ),
        (
            json!({ "properties": { "a/b~c": 1 } }),
            "#/properties/a~1b~0c",
            "a schema must be an object or a boolean",
        ),
        (json!({ "type": "integr" }), "#", "malformed `type`"),
        (json!({ "anyOf": [] }), "#", "malformed `anyOf`"),
        (
            json!({ "items": [] }),
            "#/items",
            "a schema must be an object or a boolean",
        ),
    ] {
        let error = validate(&schema, &json!({})).expect_err("unusable schema");
        assert_eq!(
            (error.location.as_str(), error.reason.as_str()),
            (location, reason),
            "{schema}"
        );
    }
}
