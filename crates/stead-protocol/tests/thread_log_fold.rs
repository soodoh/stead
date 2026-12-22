//! `fold` turns Thread log entries into the items a View shows. Worked examples first, then
//! the properties every client relies on: a snapshot plus the entries after it gives the
//! same items as every entry one at a time, and every entry survives the wire unchanged.

use proptest::prelude::*;
use serde_json::{Value, json};
use stead_protocol::Timestamp;
use stead_protocol::thread_log::{
    Attachment, ContentRef, DeviceId, Entry, EntryBody, HarnessAnchor, InterruptReason, Item,
    ItemId, ItemKind, ItemStatus, Items, Origin, Patch, Resolution, RewindId, SubagentId,
    ToolCallId, ToolKind, TurnId, TurnOutcome, fold,
};

fn item(id: &str, kind: ItemKind) -> Item {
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

fn assistant(text: &str) -> ItemKind {
    ItemKind::AssistantMessage {
        text: text.to_owned(),
    }
}

fn tool_call(output: &str, status: ItemStatus) -> ItemKind {
    ItemKind::ToolCall {
        call_id: ToolCallId::new("toolu_1"),
        tool_name: "Bash".to_owned(),
        tool_kind: ToolKind::Command,
        input: json!({ "command": "cargo test" }),
        title: "cargo test".to_owned(),
        output: output.to_owned(),
        status,
    }
}

/// Numbers `bodies` from seq 1, outside any Turn, and folds them onto no items.
fn fold_bodies(bodies: Vec<EntryBody>) -> Items {
    entries(bodies).iter().fold(Items::new(), fold)
}

fn entries(bodies: Vec<EntryBody>) -> Vec<Entry> {
    bodies
        .into_iter()
        .zip(1..)
        .map(|(body, seq)| Entry {
            seq,
            timestamp: Timestamp::from_unix_millis(1_797_586_200_000).unwrap(),
            turn_id: None,
            body,
        })
        .collect()
}

fn create(item: Item) -> EntryBody {
    EntryBody::Create { item }
}

fn patch(id: &str, patch: Patch) -> EntryBody {
    EntryBody::Patch {
        item_id: ItemId::new(id),
        patch,
    }
}

fn append_text(text: &str) -> Patch {
    Patch::AppendText {
        text: text.to_owned(),
    }
}

#[test]
fn streamed_text_appends_to_an_assistant_message_and_reasoning() {
    let items = fold_bodies(vec![
        create(item(
            "think",
            ItemKind::Reasoning {
                text: String::new(),
            },
        )),
        create(item("say", assistant("I'll"))),
        patch("think", append_text("The test")),
        patch("say", append_text(" run")),
        patch("think", append_text(" expects 3.")),
        patch("say", append_text(" the tests.")),
    ]);
    assert_eq!(
        items.as_slice(),
        [
            item(
                "think",
                ItemKind::Reasoning {
                    text: "The test expects 3.".to_owned()
                }
            ),
            item("say", assistant("I'll run the tests.")),
        ]
    );
}

#[test]
fn a_tool_call_streams_output_and_changes_status() {
    let items = fold_bodies(vec![
        create(item("call", tool_call("", ItemStatus::Pending))),
        patch(
            "call",
            Patch::SetStatus {
                status: ItemStatus::InProgress,
            },
        ),
        patch(
            "call",
            Patch::AppendOutput {
                output: "running 3 tests\n".to_owned(),
            },
        ),
        patch(
            "call",
            Patch::AppendOutput {
                output: "test result: ok\n".to_owned(),
            },
        ),
        patch(
            "call",
            Patch::SetStatus {
                status: ItemStatus::Completed,
            },
        ),
    ]);
    assert_eq!(
        items.as_slice(),
        [item(
            "call",
            tool_call("running 3 tests\ntest result: ok\n", ItemStatus::Completed)
        )]
    );
}

#[test]
fn anchor_turn_resolution_and_rewind_patch_any_item() {
    let resolution = Resolution {
        answer: json!({ "decision": "allow_once" }),
        device_id: Some(DeviceId::new("phone")),
    };
    let items = fold_bodies(vec![
        create(item("turn", ItemKind::TurnStarted)),
        patch(
            "turn",
            Patch::SetAnchor {
                anchor: HarnessAnchor::new("uuid-1"),
            },
        ),
        patch(
            "turn",
            Patch::SetTurn {
                turn_id: TurnId::new("turn-1"),
            },
        ),
        patch(
            "turn",
            Patch::Resolve {
                resolution: resolution.clone(),
            },
        ),
        patch(
            "turn",
            Patch::MarkRewound {
                rewind_id: RewindId::new("rewind-1"),
            },
        ),
    ]);
    let mut expected = item("turn", ItemKind::TurnStarted);
    expected.anchor = Some(HarnessAnchor::new("uuid-1"));
    expected.turn_id = Some(TurnId::new("turn-1"));
    expected.resolution = Some(resolution);
    expected.rewound_by = Some(RewindId::new("rewind-1"));
    assert_eq!(items.as_slice(), [expected]);
}

#[test]
fn a_patch_for_an_item_outside_the_items_is_ignored() {
    let items = fold_bodies(vec![
        create(item("say", assistant("Hi"))),
        patch("older", append_text("lost")),
        patch(
            "older",
            Patch::Unknown {
                name: "check_step".to_owned(),
                raw: json!({ "type": "check_step" }),
            },
        ),
    ]);
    assert_eq!(items.as_slice(), [item("say", assistant("Hi"))]);
}

#[test]
fn a_patch_that_does_not_fit_the_kind_is_ignored() {
    let items = fold_bodies(vec![
        create(item("call", tool_call("out", ItemStatus::Pending))),
        create(item("say", assistant("Hi"))),
        patch("call", append_text("text")),
        patch(
            "say",
            Patch::AppendOutput {
                output: "output".to_owned(),
            },
        ),
        patch(
            "say",
            Patch::SetStatus {
                status: ItemStatus::Failed,
            },
        ),
    ]);
    assert_eq!(
        items.as_slice(),
        [
            item("call", tool_call("out", ItemStatus::Pending)),
            item("say", assistant("Hi")),
        ]
    );
}

#[test]
fn creating_an_existing_item_replaces_it_in_place() {
    let items = fold_bodies(vec![
        create(item("a", assistant("first"))),
        create(item("b", assistant("second"))),
        create(item("a", assistant("replaced"))),
    ]);
    assert_eq!(
        items.as_slice(),
        [
            item("a", assistant("replaced")),
            item("b", assistant("second"))
        ]
    );
}

#[test]
fn an_unknown_patch_becomes_an_unknown_item_after_the_others() {
    let mut planned = item(
        "plan",
        ItemKind::Unknown {
            name: "plan".to_owned(),
            raw: json!({ "type": "plan" }),
        },
    );
    planned.scope = Some(SubagentId::new("helper"));
    planned.session_index = 2;
    planned.origin = Origin::External;
    planned.anchor = Some(HarnessAnchor::new("uuid-1"));
    let items = fold_bodies(vec![
        create(planned.clone()),
        create(item("say", assistant("Hi"))),
        patch(
            "plan",
            Patch::Unknown {
                name: "check_step".to_owned(),
                raw: json!({ "type": "check_step", "step": 0 }),
            },
        ),
    ]);
    let mut placeholder = item(
        "plan#3",
        ItemKind::Unknown {
            name: "check_step".to_owned(),
            raw: json!({ "type": "check_step", "step": 0 }),
        },
    );
    placeholder.scope = Some(SubagentId::new("helper"));
    placeholder.session_index = 2;
    placeholder.origin = Origin::External;
    assert_eq!(
        items.as_slice(),
        [planned, item("say", assistant("Hi")), placeholder]
    );
}

#[test]
fn an_item_takes_the_turn_of_the_entry_that_created_it() {
    let turn = |id: &str| Some(TurnId::new(id));
    let mut created = item("say", assistant("Hi"));
    created.turn_id = turn("ignored");
    let log = [
        Entry {
            seq: 1,
            timestamp: Timestamp::from_unix_millis(0).unwrap(),
            turn_id: turn("turn-1"),
            body: create(created),
        },
        Entry {
            seq: 2,
            timestamp: Timestamp::from_unix_millis(0).unwrap(),
            turn_id: turn("turn-2"),
            body: patch(
                "say",
                Patch::Unknown {
                    name: "react".to_owned(),
                    raw: json!({ "type": "react" }),
                },
            ),
        },
    ];
    let items = log.iter().fold(Items::new(), fold);
    let turns: Vec<_> = items.as_slice().iter().map(|item| &item.turn_id).collect();
    assert_eq!(turns, [&turn("turn-1"), &turn("turn-2")]);
}

#[test]
fn items_are_found_by_id() {
    let items = fold_bodies(vec![
        create(item("a", assistant("first"))),
        create(item("b", assistant("second"))),
    ]);
    assert_eq!(
        items.get(&ItemId::new("b")),
        Some(&item("b", assistant("second")))
    );
    assert_eq!(items.get(&ItemId::new("c")), None);
    assert_eq!(items.len(), 2);
}

// Properties over generated Thread logs. Ids come from a small pool, so creates collide and
// patches hit existing items, missing items and items of every kind.

const IDS: &[&str] = &["a", "b", "c", "d"];

fn id() -> impl Strategy<Value = ItemId> {
    prop::sample::select(IDS).prop_map(ItemId::new)
}

fn text() -> impl Strategy<Value = String> {
    "[a-z \n]{0,6}"
}

fn raw_json(tag: &'static str, name: String) -> impl Strategy<Value = Value> {
    any::<i32>().prop_map(move |n| json!({ tag: name.clone(), "n": n }))
}

fn item_kind() -> impl Strategy<Value = ItemKind> {
    prop_oneof![
        Just(ItemKind::TurnStarted),
        prop_oneof![
            Just(TurnOutcome::Completed),
            Just(TurnOutcome::Failed),
            prop_oneof![
                Just(InterruptReason::User),
                Just(InterruptReason::SteadyRestart),
                Just(InterruptReason::HolderLost),
            ]
            .prop_map(|reason| TurnOutcome::Interrupted { reason }),
        ]
        .prop_map(|outcome| ItemKind::TurnFinished { outcome }),
        (
            text(),
            prop::collection::vec(
                prop_oneof![
                    text().prop_map(|path| Attachment::Path { path }),
                    text().prop_map(|id| Attachment::Content {
                        content_ref: ContentRef::new(id)
                    }),
                ],
                0..3,
            ),
        )
            .prop_map(|(text, attachments)| ItemKind::UserMessage { text, attachments }),
        text().prop_map(|text| ItemKind::AssistantMessage { text }),
        text().prop_map(|text| ItemKind::Reasoning { text }),
        (
            text(),
            prop::sample::select(
                &[
                    ToolKind::Command,
                    ToolKind::Edit,
                    ToolKind::Read,
                    ToolKind::Search,
                    ToolKind::Mcp,
                    ToolKind::Other,
                ][..]
            ),
            text(),
            status(),
        )
            .prop_map(|(command, tool_kind, output, status)| ItemKind::ToolCall {
                call_id: ToolCallId::new("call"),
                tool_name: "Bash".to_owned(),
                tool_kind,
                input: json!({ "command": command }),
                title: command,
                output,
                status,
            }),
        prop::sample::select(&["plan", "notice"][..]).prop_flat_map(|name| raw_json(
            "type",
            name.to_owned()
        )
        .prop_map(move |raw| ItemKind::Unknown {
            name: name.to_owned(),
            raw
        })),
    ]
}

fn status() -> impl Strategy<Value = ItemStatus> {
    prop::sample::select(
        &[
            ItemStatus::Pending,
            ItemStatus::InProgress,
            ItemStatus::Completed,
            ItemStatus::Failed,
        ][..],
    )
}

fn origin() -> impl Strategy<Value = Origin> {
    prop::sample::select(
        &[
            Origin::Live,
            Origin::DuringTakeover,
            Origin::External,
            Origin::Migrated,
        ][..],
    )
}

fn resolution() -> impl Strategy<Value = Resolution> {
    (text(), prop::option::of(text())).prop_map(|(answer, device)| Resolution {
        answer: json!(answer),
        device_id: device.map(DeviceId::new),
    })
}

fn generated_item() -> impl Strategy<Value = Item> {
    (
        id(),
        prop::option::of(text().prop_map(TurnId::new)),
        prop::option::of(text().prop_map(SubagentId::new)),
        0..3_u32,
        prop::option::of(text().prop_map(HarnessAnchor::new)),
        origin(),
        prop::option::of(text().prop_map(RewindId::new)),
        prop::option::of(resolution()),
        item_kind(),
    )
        .prop_map(
            |(id, turn_id, scope, session_index, anchor, origin, rewound_by, resolution, kind)| {
                Item {
                    id,
                    turn_id,
                    scope,
                    session_index,
                    anchor,
                    origin,
                    rewound_by,
                    resolution,
                    kind,
                }
            },
        )
}

fn generated_patch() -> impl Strategy<Value = Patch> {
    prop_oneof![
        text().prop_map(|text| Patch::AppendText { text }),
        text().prop_map(|output| Patch::AppendOutput { output }),
        status().prop_map(|status| Patch::SetStatus { status }),
        text().prop_map(|anchor| Patch::SetAnchor {
            anchor: HarnessAnchor::new(anchor)
        }),
        text().prop_map(|id| Patch::SetTurn {
            turn_id: TurnId::new(id)
        }),
        resolution().prop_map(|resolution| Patch::Resolve { resolution }),
        text().prop_map(|id| Patch::MarkRewound {
            rewind_id: RewindId::new(id)
        }),
        raw_json("type", "check_step".to_owned()).prop_map(|raw| Patch::Unknown {
            name: "check_step".to_owned(),
            raw
        }),
    ]
}

fn body() -> impl Strategy<Value = EntryBody> {
    prop_oneof![
        generated_item().prop_map(|item| EntryBody::Create { item }),
        (id(), generated_patch()).prop_map(|(item_id, patch)| EntryBody::Patch { item_id, patch }),
    ]
}

fn log() -> impl Strategy<Value = Vec<Entry>> {
    prop::collection::vec(
        (
            body(),
            prop::option::of(text().prop_map(TurnId::new)),
            0..=253_402_300_799_999_i64,
        ),
        0..40,
    )
    .prop_map(|entries| {
        entries
            .into_iter()
            .zip(1..)
            .map(|((body, turn_id, millis), seq)| Entry {
                seq,
                timestamp: Timestamp::from_unix_millis(millis).unwrap(),
                turn_id,
                body,
            })
            .collect()
    })
}

proptest! {
    #[test]
    fn a_snapshot_then_the_rest_gives_the_same_items(log in log(), split in any::<prop::sample::Index>()) {
        let one_at_a_time = log.iter().fold(Items::new(), fold);

        let split = split.index(log.len() + 1);
        let before = log[..split].iter().fold(Items::new(), fold);
        let snapshot: Items =
            serde_json::from_str(&serde_json::to_string(&before).unwrap()).unwrap();
        let resumed = log[split..].iter().fold(snapshot, fold);

        prop_assert_eq!(resumed, one_at_a_time);
    }

    #[test]
    fn every_entry_survives_the_wire(log in log()) {
        for entry in log {
            let wire = serde_json::to_string(&entry).unwrap();
            prop_assert_eq!(serde_json::from_str::<Entry>(&wire).unwrap(), entry);
        }
    }
}
