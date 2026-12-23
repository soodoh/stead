//! Golden JSON for every Thread log entry kind. The files in `golden/thread_log/` are the
//! wire format: each one must decode to the value written here, and that value must encode
//! back to the file token for token, in the same field order. Change a file only when the
//! wire changes on purpose.

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::json;
use std::fmt::Debug;
use std::path::PathBuf;
use stead_protocol::Timestamp;
use stead_protocol::thread_log::{
    Attachment, ContentRef, DeviceId, Entry, EntryBody, HarnessAnchor, InterruptReason, Item,
    ItemId, ItemKind, ItemStatus, Items, Origin, Patch, Resolution, RewindId, SubagentId,
    ToolCallId, ToolKind, TurnId, TurnOutcome,
};

fn golden_text(name: &str) -> String {
    let path: PathBuf = [
        env!("CARGO_MANIFEST_DIR"),
        "tests/golden/thread_log",
        &format!("{name}.json"),
    ]
    .iter()
    .collect();
    std::fs::read_to_string(&path).unwrap_or_else(|err| panic!("{}: {err}", path.display()))
}

/// `text` without the whitespace between JSON tokens, keeping field order and every byte
/// inside strings. Biome formats the golden files; the encoding must match token for token.
fn compact(text: &str) -> String {
    let (mut out, mut in_string, mut escaped) = (String::new(), false, false);
    for ch in text.chars() {
        if in_string {
            in_string = escaped || ch != '"';
            escaped = !escaped && ch == '\\';
        } else if ch.is_ascii_whitespace() {
            continue;
        } else {
            in_string = ch == '"';
        }
        out.push(ch);
    }
    out
}

/// The golden file decodes to `expected`.
fn decodes_to<T: DeserializeOwned + PartialEq + Debug>(name: &str, expected: &T) {
    let decoded: T = serde_json::from_str(&golden_text(name))
        .unwrap_or_else(|err| panic!("{name}.json doesn't decode: {err}"));
    assert_eq!(&decoded, expected, "{name}.json decoded differently");
}

/// `value` encodes to the golden file's tokens, in the same order.
fn encodes_to<T: Serialize>(name: &str, value: &T) {
    assert_eq!(
        serde_json::to_string(value).unwrap(),
        compact(&golden_text(name)),
        "{name}.json differs from the encoding"
    );
}

/// The golden file and `expected` are the same entry, in both directions.
fn golden(name: &str, expected: Entry) {
    decodes_to(name, &expected);
    encodes_to(name, &expected);
}

fn at(text: &str) -> Timestamp {
    text.parse().unwrap()
}

fn turn() -> Option<TurnId> {
    Some(TurnId::new("01KCRT0000TURN000000000001"))
}

fn live_item(id: &str, kind: ItemKind) -> Item {
    Item {
        id: ItemId::new(id),
        turn_id: None,
        scope: None,
        session_index: 0,
        anchor: None,
        origin: Origin::Live,
        rewound_by: None,
        resolution: None,
        kind,
    }
}

fn create(seq: u64, timestamp: &str, item: Item) -> Entry {
    Entry {
        seq,
        timestamp: at(timestamp),
        turn_id: turn(),
        body: EntryBody::Create { item },
    }
}

fn patch(seq: u64, item_id: &str, patch: Patch) -> Entry {
    Entry {
        seq,
        timestamp: at("2026-12-18T09:30:03.000Z"),
        turn_id: turn(),
        body: EntryBody::Patch {
            item_id: ItemId::new(item_id),
            patch,
        },
    }
}

#[test]
fn turn_started() {
    golden(
        "create_turn_started",
        create(
            1,
            "2026-12-18T09:30:00.000Z",
            live_item("01KCRT0000ITEM000000000001", ItemKind::TurnStarted),
        ),
    );
}

#[test]
fn turn_finished_with_each_outcome() {
    for (name, outcome) in [
        ("completed", TurnOutcome::Completed),
        ("failed", TurnOutcome::Failed),
        (
            "interrupted_user",
            TurnOutcome::Interrupted {
                reason: InterruptReason::User,
            },
        ),
        (
            "interrupted_steady_restart",
            TurnOutcome::Interrupted {
                reason: InterruptReason::SteadyRestart,
            },
        ),
        (
            "interrupted_holder_lost",
            TurnOutcome::Interrupted {
                reason: InterruptReason::HolderLost,
            },
        ),
    ] {
        golden(
            &format!("create_turn_finished_{name}"),
            create(
                9,
                "2026-12-18T09:31:12.345Z",
                live_item(
                    "01KCRT0000ITEM000000000009",
                    ItemKind::TurnFinished { outcome },
                ),
            ),
        );
    }
}

#[test]
fn user_message() {
    let mut item = live_item(
        "01KCRT0000ITEM000000000002",
        ItemKind::UserMessage {
            text: "Fix the failing test in src/lib.rs.".to_owned(),
            attachments: vec![
                Attachment::Path {
                    path: "/home/dev/Projects/stead/screenshot.png".to_owned(),
                },
                Attachment::Content {
                    content_ref: ContentRef::new("01KCRT0000BLOB000000000001"),
                },
            ],
        },
    );
    item.anchor = Some(HarnessAnchor::new("6f1c2b8e-3d4a-4f5b-9c6d-7e8f9a0b1c2d"));
    golden(
        "create_user_message",
        create(2, "2026-12-18T09:30:00.120Z", item),
    );
}

#[test]
fn assistant_message() {
    golden(
        "create_assistant_message",
        create(
            3,
            "2026-12-18T09:30:01.000Z",
            live_item(
                "01KCRT0000ITEM000000000003",
                ItemKind::AssistantMessage {
                    text: "I'll run".to_owned(),
                },
            ),
        ),
    );
}

#[test]
fn reasoning_in_a_subagent_during_takeover() {
    let mut item = live_item(
        "01KCRT0000ITEM000000000004",
        ItemKind::Reasoning {
            text: "The test expects".to_owned(),
        },
    );
    item.scope = Some(SubagentId::new("01KCRT0000SUBA000000000001"));
    item.session_index = 1;
    item.origin = Origin::DuringTakeover;
    golden(
        "create_reasoning",
        create(4, "2026-12-18T09:30:00.800Z", item),
    );
}

#[test]
fn tool_call() {
    let mut item = live_item(
        "01KCRT0000ITEM000000000005",
        ItemKind::ToolCall {
            call_id: ToolCallId::new("toolu_01ABCDEF"),
            tool_name: "Bash".to_owned(),
            tool_kind: ToolKind::Command,
            input: json!({ "command": "cargo test", "timeout": 120_000 }),
            title: "cargo test".to_owned(),
            output: String::new(),
            status: ItemStatus::Pending,
        },
    );
    item.session_index = 2;
    item.origin = Origin::External;
    golden(
        "create_tool_call",
        create(5, "2026-12-18T09:30:02.000Z", item),
    );
}

#[test]
fn append_text() {
    golden(
        "patch_append_text",
        patch(
            6,
            "01KCRT0000ITEM000000000003",
            Patch::AppendText {
                text: " the tests.".to_owned(),
            },
        ),
    );
}

#[test]
fn append_output() {
    golden(
        "patch_append_output",
        patch(
            7,
            "01KCRT0000ITEM000000000005",
            Patch::AppendOutput {
                output: "running 3 tests\n".to_owned(),
            },
        ),
    );
}

#[test]
fn set_status() {
    golden(
        "patch_set_status",
        patch(
            8,
            "01KCRT0000ITEM000000000005",
            Patch::SetStatus {
                status: ItemStatus::InProgress,
            },
        ),
    );
}

#[test]
fn set_anchor() {
    golden(
        "patch_set_anchor",
        patch(
            10,
            "01KCRT0000ITEM000000000003",
            Patch::SetAnchor {
                anchor: HarnessAnchor::new("a1b2c3d4-e5f6-4a7b-8c9d-0e1f2a3b4c5d"),
            },
        ),
    );
}

#[test]
fn set_turn() {
    golden(
        "patch_set_turn",
        patch(
            15,
            "01KCRT0000ITEM000000000003",
            Patch::SetTurn {
                turn_id: TurnId::new("01KCRT0000TURN000000000001"),
            },
        ),
    );
}

#[test]
fn mark_rewound() {
    golden(
        "patch_mark_rewound",
        patch(
            11,
            "01KCRT0000ITEM000000000003",
            Patch::MarkRewound {
                rewind_id: RewindId::new("01KCRT0000RWND000000000001"),
            },
        ),
    );
}

#[test]
fn resolve_outside_a_turn() {
    let mut entry = patch(
        12,
        "01KCRT0000ITEM000000000012",
        Patch::Resolve {
            resolution: Resolution {
                answer: json!({ "decision": "allow_once" }),
                device_id: Some(DeviceId::new("01KCRT0000DEVC000000000001")),
            },
        },
    );
    entry.turn_id = None;
    golden("patch_resolve", entry);
}

#[test]
fn an_unknown_item_kind_keeps_its_name_and_raw_json() {
    let decoded = create(
        13,
        "2026-12-18T09:30:04.000Z",
        live_item(
            "01KCRT0000ITEM000000000013",
            ItemKind::Unknown {
                name: "plan".to_owned(),
                raw: json!({ "type": "plan", "steps": ["Read the test", "Fix the bug"] }),
            },
        ),
    );
    decodes_to("unknown_item_kind", &decoded);
    golden("unknown_item_kind.reencoded", decoded);
}

#[test]
fn an_unknown_patch_keeps_its_name_and_raw_json() {
    let decoded = patch(
        14,
        "01KCRT0000ITEM000000000013",
        Patch::Unknown {
            name: "check_step".to_owned(),
            raw: json!({ "type": "check_step", "step": 0 }),
        },
    );
    let decoded = Entry {
        timestamp: at("2026-12-18T09:30:05.000Z"),
        ..decoded
    };
    decodes_to("unknown_patch", &decoded);
    golden("unknown_patch.reencoded", decoded);
}

#[test]
fn a_snapshot_is_an_array_of_items() {
    let mut rewound = live_item(
        "01KCRT0000ITEM000000000003",
        ItemKind::AssistantMessage {
            text: "I'll run the tests.".to_owned(),
        },
    );
    rewound.turn_id = turn();
    rewound.anchor = Some(HarnessAnchor::new("a1b2c3d4-e5f6-4a7b-8c9d-0e1f2a3b4c5d"));
    rewound.origin = Origin::Migrated;
    rewound.rewound_by = Some(RewindId::new("01KCRT0000RWND000000000001"));
    let mut answered = live_item(
        "01KCRT0000ITEM000000000012",
        ItemKind::Unknown {
            name: "question".to_owned(),
            raw: json!({ "type": "question", "prompt": "Run the migration?" }),
        },
    );
    answered.resolution = Some(Resolution {
        answer: json!("yes"),
        device_id: None,
    });
    let snapshot: Items = [rewound, answered].into_iter().collect();
    decodes_to("snapshot_items", &snapshot);
    encodes_to("snapshot_items", &snapshot);
}

#[test]
fn a_known_kind_with_malformed_fields_is_an_error() {
    let entry = json!({
        "seq": 1,
        "timestamp": "2026-12-18T09:30:00.000Z",
        "body": {
            "type": "create",
            "item": { "id": "a", "session_index": 0, "origin": "live", "type": "reasoning" }
        }
    });
    assert!(serde_json::from_value::<Entry>(entry).is_err());
}
