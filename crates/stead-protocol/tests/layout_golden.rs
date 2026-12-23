//! Golden JSON for the layout document. The files in `golden/layout/` are the stored and sent
//! format: each one decodes, and encodes back to the file token for token, in the same field
//! order. `schema.json` there is the document's JSON Schema. Change a file only when the
//! format changes on purpose.

use serde_json::{Value, json};
use stead_protocol::layout::{
    ConversationPane, LayoutDecodeError, LayoutNode, LayoutVersion, PaneNode, SplitChild,
    SplitDirection, SplitNode, Tab, TabId, TabKind, TerminalId, ThreadLayout, Weight,
};

fn golden_text(name: &str) -> String {
    let path = format!(
        "{}/tests/golden/layout/{name}.json",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read_to_string(&path).unwrap_or_else(|err| panic!("{path}: {err}"))
}

/// The file's document. Checks that it encodes back to the file, whose strings hold no
/// whitespace.
fn golden(name: &str) -> ThreadLayout {
    let text = golden_text(name);
    let layout: ThreadLayout = serde_json::from_str(&text).unwrap();
    let compact: String = text.split_ascii_whitespace().collect();
    assert_eq!(serde_json::to_string(&layout).unwrap(), compact, "{name}");
    layout
}

fn pane(terminal: &str) -> LayoutNode {
    LayoutNode::Pane(PaneNode {
        pane: TerminalId::new(terminal),
        extra: Default::default(),
    })
}

fn split(split: SplitDirection, children: Vec<(f64, LayoutNode)>) -> LayoutNode {
    LayoutNode::Split(SplitNode {
        split,
        children: children
            .into_iter()
            .map(|(weight, node)| SplitChild {
                weight: Weight::new(weight).unwrap(),
                node,
                extra: Default::default(),
            })
            .collect(),
        extra: Default::default(),
    })
}

#[test]
fn a_document_holds_the_conversation_pane_and_split_tabs() {
    let expected = ThreadLayout {
        version: LayoutVersion,
        revision: 12,
        conversation_pane: Some(ConversationPane {
            terminal: TerminalId::new("trm_01"),
            visible: false,
            extra: Default::default(),
        }),
        tabs: vec![
            Tab {
                id: TabId::new("tab_01"),
                kind: TabKind::Terminal {
                    name: None,
                    root: split(
                        SplitDirection::Beside,
                        vec![
                            (1.0, pane("trm_02")),
                            (
                                1.0,
                                split(
                                    SplitDirection::Below,
                                    vec![(2.0, pane("trm_03")), (1.0, pane("trm_04"))],
                                ),
                            ),
                        ],
                    ),
                    extra: Default::default(),
                },
            },
            Tab {
                id: TabId::new("tab_02"),
                kind: TabKind::Terminal {
                    name: None,
                    root: pane("trm_05"),
                    extra: Default::default(),
                },
            },
        ],
        extra: Default::default(),
    };
    assert_eq!(golden("example"), expected);
    assert_eq!(expected.validate(|_| true), Ok(()));
}

#[test]
fn a_new_layout_has_no_panes_or_tabs() {
    assert_eq!(golden("empty"), ThreadLayout::new());
    assert_eq!(ThreadLayout::new().validate(|_| true), Ok(()));
}

#[test]
fn unknown_fields_survive_a_round_trip_at_every_level() {
    let layout = golden("unknown_fields");
    assert_eq!(
        layout.extra,
        *json!({ "preset": null }).as_object().unwrap()
    );
    assert_eq!(layout.validate(|_| true), Ok(()));
}

#[test]
fn a_tab_of_an_unknown_kind_keeps_its_kind_name_and_all_its_json() {
    let layout = golden("unknown_tabs");
    let unknown = |id: &str, kind: &str, extra: Value| Tab {
        id: TabId::new(id),
        kind: TabKind::Unknown {
            kind: kind.to_owned(),
            extra: extra.as_object().unwrap().clone(),
        },
    };
    let expected = [
        unknown(
            "tab_01",
            "browser",
            json!({
                "name": 7,
                "root": { "pane": "trm_01" },
                "tabs": [{ "scroll": 0.1, "url": "http://localhost:3000/" }, null],
                "zoom": 1.0,
            }),
        ),
        Tab {
            id: TabId::new("tab_02"),
            kind: TabKind::Terminal {
                name: None,
                root: pane("trm_01"),
                extra: Default::default(),
            },
        },
        // The name isn't special: a Tab can be of a kind called `unknown`.
        unknown("tab_03", "unknown", json!({})),
    ];
    assert_eq!(layout.tabs, expected);
    // The browser Tab's `root` isn't a Pane, so `trm_01` is only in the terminal Tab.
    assert_eq!(layout.terminals(), [&TerminalId::new("trm_01")]);
    assert_eq!(layout.validate(|_| true), Ok(()));
}

#[test]
fn another_version_is_rejected_before_its_shape_is_read() {
    let later = json!({ "version": 2, "tabs": { "by": "someone else" } });
    assert_eq!(
        ThreadLayout::try_from(later.clone()),
        Err(LayoutDecodeError::UnsupportedVersion(2))
    );
    let err = serde_json::from_value::<ThreadLayout>(later).unwrap_err();
    assert_eq!(
        err.to_string(),
        "layout version 2 isn't supported, only version 1"
    );
}

/// The example document with the value at `pointer` replaced.
fn example_with(pointer: &str, value: Value) -> Value {
    let mut document: Value = serde_json::from_str(&golden_text("example")).unwrap();
    *document.pointer_mut(pointer).unwrap() = value;
    document
}

#[test]
fn a_document_of_the_wrong_shape_is_malformed() {
    let cases = [
        ("/version", json!("1"), "invalid type: string"),
        ("/revision", json!(-1), "invalid value: integer `-1`"),
        (
            "/conversation_pane",
            json!({ "visible": true, "split": "below", "children": [] }),
            "missing field `terminal`",
        ),
        (
            "/tabs/0",
            json!({ "kind": "browser" }),
            "missing field `id`",
        ),
        (
            "/tabs/0",
            json!({ "id": 1, "kind": "browser" }),
            "invalid type: integer `1`",
        ),
        ("/tabs/0", json!({ "id": "tab_01" }), "missing field `kind`"),
        (
            "/tabs/0",
            json!({ "id": "tab_01", "kind": null }),
            "invalid type: null",
        ),
        (
            "/tabs/0",
            json!({ "id": "tab_01", "kind": "terminal", "name": null }),
            "missing field `root`",
        ),
        (
            "/tabs/0/root/children/0/node",
            json!({ "browser": "http://localhost:3000/" }),
            "needs either a `pane` or a `split`",
        ),
        (
            "/tabs/0/root",
            json!({}),
            "needs either a `pane` or a `split`",
        ),
        (
            "/tabs/0/root",
            json!({ "pane": "trm_02", "split": "below", "children": [] }),
            "needs either a `pane` or a `split`",
        ),
        (
            "/tabs/0/root/split",
            json!("above"),
            "unknown variant `above`",
        ),
        (
            "/tabs/0/root/children/0/weight",
            json!("1"),
            "invalid type: string",
        ),
    ];
    for (pointer, value, reason) in cases {
        match ThreadLayout::try_from(example_with(pointer, value.clone())) {
            Err(LayoutDecodeError::Malformed(text)) => {
                assert!(text.contains(reason), "{pointer} = {value}: {text}");
            }
            other => panic!("{pointer} = {value}: {other:?}"),
        }
    }
}

/// Run with `UPDATE_SCHEMA=1` to write the file again.
#[test]
fn the_json_schema_is_the_golden_one() {
    let schema = schemars::schema_for!(ThreadLayout).to_value();
    if std::env::var_os("UPDATE_SCHEMA").is_some() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/golden/layout/schema.json"
        );
        std::fs::write(path, serde_json::to_string_pretty(&schema).unwrap()).unwrap();
    }
    let golden: Value = serde_json::from_str(&golden_text("schema")).unwrap();
    assert_eq!(schema, golden);
}
