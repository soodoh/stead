//! `fold` turns Thread log entries into the items a View shows. Worked examples first, then
//! the properties every client relies on: a snapshot plus the entries after it gives the
//! same items as every entry one at a time, a tail window with the items before it gives the
//! whole log's, and every entry survives the wire unchanged.

use proptest::prelude::*;
use serde_json::{Value, json};
use stead_protocol::Timestamp;
use stead_protocol::thread::{BackgroundWork, BackgroundWorkId, BackgroundWorkKind};
use stead_protocol::thread_log::{
    ApprovalAnswer, ApprovalDecision, ApprovalOption, ApprovalOptionId, ApprovalOptionKind,
    Attachment, CheckpointRef, ChoiceId, ContentRef, DeviceId, Entry, EntryBody, HandoffReason,
    HarnessAnchor, HarnessRequestId, HarnessSubagentId, ImageDimensions, InterruptReason, Item,
    ItemId, ItemKind, ItemStatus, Items, MessageSender, NoticeLevel, Origin, Patch, ProfileSlug,
    ProfileSwitch, PromptAnswer, PromptId, QuestionAnswer, QuestionChoice, QuestionPrompt,
    Resolution, RewindId, SteadReason, SteadReasonKind, StoredAttachment, SubagentId, ThreadId,
    ThreadRelation, Todo, TodoStatus, ToolAttachment, ToolCallId, ToolKind, TurnCause, TurnId,
    TurnOutcome, fold,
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
        attachments: Vec::new(),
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
fn a_tool_call_gains_the_files_it_returned() {
    let screenshot = ToolAttachment::Content(StoredAttachment {
        content_ref: ContentRef::new("blob-1"),
        name: "image.png".to_owned(),
        media_type: "image/png".to_owned(),
        size: 348_160,
        dimensions: None,
    });
    let left_out = ToolAttachment::LeftOut {
        media_type: "image/png".to_owned(),
        size: 11_534_336,
    };
    let add = |attachments: &[ToolAttachment]| Patch::AddAttachments {
        attachments: attachments.to_vec(),
    };
    let items = fold_bodies(vec![
        create(item("call", tool_call("", ItemStatus::InProgress))),
        create(item("say", assistant("Hi"))),
        patch("call", add(std::slice::from_ref(&screenshot))),
        patch("call", add(std::slice::from_ref(&left_out))),
        patch("say", add(std::slice::from_ref(&screenshot))),
    ]);
    let mut call = tool_call("", ItemStatus::InProgress);
    if let ItemKind::ToolCall { attachments, .. } = &mut call {
        *attachments = vec![screenshot, left_out];
    }
    assert_eq!(
        items.as_slice(),
        [item("call", call), item("say", assistant("Hi"))]
    );
}

fn approval_request() -> ItemKind {
    ItemKind::ApprovalRequest {
        request_id: HarnessRequestId::new("req-1"),
        call_id: Some(ToolCallId::new("toolu_1")),
        tool_name: "Bash".to_owned(),
        tool_kind: ToolKind::Command,
        input: json!({ "command": "cargo publish" }),
        title: "cargo publish".to_owned(),
        can_always_allow: false,
        reason: None,
        options: vec![ApprovalOption {
            id: ApprovalOptionId::new("allow"),
            kind: ApprovalOptionKind::AllowOnce,
            label: "Allow once".to_owned(),
        }],
    }
}

fn question() -> ItemKind {
    ItemKind::Question {
        request_id: HarnessRequestId::new("req-2"),
        prompts: vec![QuestionPrompt {
            id: PromptId::new("1"),
            header: None,
            text: "Which database?".to_owned(),
            choices: vec![QuestionChoice {
                id: ChoiceId::new("sqlite"),
                label: "SQLite".to_owned(),
                description: None,
                preview: None,
            }],
            multi_select: false,
            free_text: false,
            required: true,
            default: None,
            min_choices: None,
            max_choices: None,
        }],
        blocking: true,
    }
}

fn plan(text: &str) -> ItemKind {
    ItemKind::Plan {
        text: text.to_owned(),
    }
}

fn todos(todos: &[(&str, TodoStatus)]) -> Vec<Todo> {
    let todo = |&(text, status): &(&str, TodoStatus)| Todo {
        text: text.to_owned(),
        status,
    };
    todos.iter().map(todo).collect()
}

fn subagent(id: &str, status: ItemStatus) -> ItemKind {
    ItemKind::SubagentStarted {
        subagent_id: SubagentId::new(id),
        description: format!("Work of {id}"),
        harness_ids: vec![HarnessSubagentId::new(format!("toolu_{id}"))],
        model: None,
        prompt: None,
        status,
    }
}

/// Every kind added in M2, once.
fn every_m2_kind() -> Vec<ItemKind> {
    vec![
        ItemKind::ForkOrigin {
            parent_thread_id: ThreadId::new("parent"),
            parent_item_id: ItemId::new("there"),
        },
        approval_request(),
        question(),
        plan("1. Fix it"),
        ItemKind::TodoList {
            todos: todos(&[("Fix it", TodoStatus::Pending)]),
        },
        ItemKind::TurnDiff {
            start_ref: CheckpointRef::new("refs/stead/checkpoints/t/1/start"),
            end_ref: CheckpointRef::new("refs/stead/checkpoints/t/1/end"),
        },
        ItemKind::ContextUsage {
            used_tokens: 10,
            window_tokens: Some(100),
        },
        subagent("reviewer", ItemStatus::InProgress),
        ItemKind::Handoff {
            from_session_index: Some(0),
            to_session_index: 1,
            reason: HandoffReason::Recovery,
            digest_tokens: 900,
        },
        ItemKind::Rewind {
            rewind_id: RewindId::new("rewind-1"),
            target_item_id: ItemId::new("say"),
        },
        ItemKind::FreshSession,
        ItemKind::ProfileChanged {
            from_profile: ProfileSlug::new("claude"),
            to_profile: ProfileSlug::new("pi"),
            switch: ProfileSwitch::Handoff,
        },
        ItemKind::ExternalCatchUp,
        ItemKind::ThreadLink {
            thread_id: ThreadId::new("child"),
            relation: ThreadRelation::Delegated,
        },
        ItemKind::Notice {
            level: NoticeLevel::Info,
            text: "Harness 2.0 is untested".to_owned(),
        },
    ]
}

#[test]
fn every_m2_kind_folds_into_an_item() {
    let expected: Vec<Item> = every_m2_kind()
        .into_iter()
        .enumerate()
        .map(|(at, kind)| item(&format!("item-{at}"), kind))
        .collect();
    let items = fold_bodies(expected.iter().cloned().map(create).collect());
    assert_eq!(items.as_slice(), expected);
}

#[test]
fn an_approval_request_and_a_question_keep_their_answer_and_who_gave_it() {
    let approved = Resolution {
        answer: serde_json::to_value(ApprovalAnswer {
            decision: ApprovalDecision::AllowOnce,
            option_id: Some(ApprovalOptionId::new("allow")),
            message: None,
        })
        .unwrap(),
        device_id: Some(DeviceId::new("phone")),
        thread_id: None,
    };
    let answered = Resolution {
        answer: serde_json::to_value(QuestionAnswer::Answered {
            answers: vec![PromptAnswer {
                prompt_id: PromptId::new("1"),
                choices: vec![ChoiceId::new("sqlite")],
                other: None,
            }],
        })
        .unwrap(),
        device_id: None,
        thread_id: Some(ThreadId::new("parent")),
    };
    let resolve = |resolution: &Resolution| Patch::Resolve {
        resolution: resolution.clone(),
    };
    let items = fold_bodies(vec![
        create(item("approve", approval_request())),
        create(item("ask", question())),
        patch("ask", resolve(&answered)),
        patch("approve", resolve(&approved)),
    ]);
    let mut approve = item("approve", approval_request());
    approve.resolution = Some(approved);
    let mut ask = item("ask", question());
    ask.resolution = Some(answered);
    assert_eq!(items.as_slice(), [approve, ask]);
}

#[test]
fn a_plan_a_todo_list_and_context_usage_are_rewritten_in_place() {
    let usage = |used_tokens| ItemKind::ContextUsage {
        used_tokens,
        window_tokens: Some(200),
    };
    let half_done = todos(&[
        ("Read the error", TodoStatus::Completed),
        ("Fix it", TodoStatus::InProgress),
    ]);
    let items = fold_bodies(vec![
        create(item("plan", plan("1. Guess"))),
        create(item(
            "todo",
            ItemKind::TodoList {
                todos: todos(&[("Read the error", TodoStatus::InProgress)]),
            },
        )),
        create(item("usage", usage(10))),
        create(item("say", assistant("Hi"))),
        patch(
            "plan",
            Patch::SetPlan {
                text: "1. Read the error".to_owned(),
            },
        ),
        patch(
            "todo",
            Patch::SetTodos {
                todos: half_done.clone(),
            },
        ),
        patch(
            "usage",
            Patch::SetContextUsage {
                used_tokens: 150,
                window_tokens: Some(1_000),
            },
        ),
    ]);
    assert_eq!(
        items.as_slice(),
        [
            item("plan", plan("1. Read the error")),
            item("todo", ItemKind::TodoList { todos: half_done }),
            item(
                "usage",
                ItemKind::ContextUsage {
                    used_tokens: 150,
                    window_tokens: Some(1_000),
                }
            ),
            item("say", assistant("Hi")),
        ]
    );
}

#[test]
fn subagents_nest_to_any_depth_and_finish_on_their_own() {
    const DEPTH: usize = 20;
    let id = |depth: usize| SubagentId::new(format!("agent-{depth}"));
    // Each Subagent starts the next one, and each says something.
    let mut bodies = Vec::new();
    for depth in 0..DEPTH {
        let scope = depth.checked_sub(1).map(id);
        let mut started = item(
            &format!("start-{depth}"),
            subagent(id(depth).as_str(), ItemStatus::InProgress),
        );
        started.scope = scope;
        let mut said = item(&format!("say-{depth}"), assistant("Hi"));
        said.scope = Some(id(depth));
        bodies.extend([create(started), create(said)]);
    }
    bodies.push(patch(
        "start-7",
        Patch::SetStatus {
            status: ItemStatus::Failed,
        },
    ));
    let items = fold_bodies(bodies);

    // From the deepest message, each scope leads to the item that started it, up to the Thread.
    let mut path = Vec::new();
    let mut scope = items
        .get(&ItemId::new(format!("say-{}", DEPTH - 1)))
        .unwrap()
        .scope
        .clone();
    while let Some(current) = scope {
        let (start, status) = items
            .as_slice()
            .iter()
            .find_map(|item| match &item.kind {
                ItemKind::SubagentStarted {
                    subagent_id,
                    status,
                    ..
                } if *subagent_id == current => Some((item, *status)),
                _ => None,
            })
            .unwrap();
        path.push((start.id.as_str().to_owned(), status));
        scope = start.scope.clone();
    }
    let expected: Vec<_> = (0..DEPTH)
        .rev()
        .map(|depth| {
            let status = if depth == 7 {
                ItemStatus::Failed
            } else {
                ItemStatus::InProgress
            };
            (format!("start-{depth}"), status)
        })
        .collect();
    assert_eq!(path, expected);
}

#[test]
fn a_rewind_marks_what_it_left_behind_and_deletes_nothing() {
    let rewind = |id: &str, target: &str| ItemKind::Rewind {
        rewind_id: RewindId::new(id),
        target_item_id: ItemId::new(target),
    };
    let mark = |item: &str, id: &str| {
        patch(
            item,
            Patch::MarkRewound {
                rewind_id: RewindId::new(id),
            },
        )
    };
    let items = fold_bodies(vec![
        create(item("kept", assistant("kept"))),
        create(item("wrong", assistant("wrong turn"))),
        create(item("call", tool_call("", ItemStatus::Completed))),
        create(item("marker", rewind("rewind-1", "kept"))),
        mark("wrong", "rewind-1"),
        mark("call", "rewind-1"),
        create(item("again", assistant("second try"))),
    ]);
    let rewound = |id: &str, kind: ItemKind| Item {
        rewound_by: Some(RewindId::new("rewind-1")),
        ..item(id, kind)
    };
    assert_eq!(
        items.as_slice(),
        [
            item("kept", assistant("kept")),
            rewound("wrong", assistant("wrong turn")),
            rewound("call", tool_call("", ItemStatus::Completed)),
            item("marker", rewind("rewind-1", "kept")),
            item("again", assistant("second try")),
        ]
    );
}

#[test]
fn only_a_user_message_can_be_withdrawn() {
    let message = |withdrawn| ItemKind::UserMessage {
        text: "Stop that".to_owned(),
        attachments: Vec::new(),
        withdrawn,
        sender: None,
    };
    let items = fold_bodies(vec![
        create(item("message", message(false))),
        create(item("reply", assistant("Done"))),
        patch("message", Patch::Withdraw),
        patch("reply", Patch::Withdraw),
    ]);
    assert_eq!(
        items.as_slice(),
        [
            item("message", message(true)),
            item("reply", assistant("Done"))
        ]
    );
}

#[test]
fn anchor_turn_resolution_and_rewind_patch_any_item() {
    let resolution = Resolution {
        answer: json!({ "decision": "allow_once" }),
        device_id: Some(DeviceId::new("phone")),
        thread_id: None,
    };
    let items = fold_bodies(vec![
        create(item(
            "turn",
            ItemKind::TurnStarted {
                cause: TurnCause::Message,
            },
        )),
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
    let mut expected = item(
        "turn",
        ItemKind::TurnStarted {
            cause: TurnCause::Message,
        },
    );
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
        create(item("plan", plan("1. Fix it"))),
        patch("plan", append_text("text")),
        patch(
            "say",
            Patch::SetPlan {
                text: "plan".to_owned(),
            },
        ),
        patch("plan", Patch::SetTodos { todos: vec![] }),
        patch(
            "plan",
            Patch::SetContextUsage {
                used_tokens: 1,
                window_tokens: Some(2),
            },
        ),
    ]);
    assert_eq!(
        items.as_slice(),
        [
            item("call", tool_call("out", ItemStatus::Pending)),
            item("say", assistant("Hi")),
            item("plan", plan("1. Fix it")),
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
    let mut recipe = item(
        "recipe",
        ItemKind::Unknown {
            name: "recipe".to_owned(),
            raw: json!({ "type": "recipe" }),
        },
    );
    recipe.scope = Some(SubagentId::new("helper"));
    recipe.session_index = 2;
    recipe.origin = Origin::External;
    recipe.anchor = Some(HarnessAnchor::new("uuid-1"));
    let items = fold_bodies(vec![
        create(recipe.clone()),
        create(item("say", assistant("Hi"))),
        patch(
            "recipe",
            Patch::Unknown {
                name: "check_step".to_owned(),
                raw: json!({ "type": "check_step", "step": 0 }),
            },
        ),
    ]);
    let mut placeholder = item(
        "recipe#3",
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
        [recipe, item("say", assistant("Hi")), placeholder]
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

/// Kinds whose fields don't matter to `fold`, and the ones its patches change.
fn m2_item_kind() -> impl Strategy<Value = ItemKind> {
    prop_oneof![
        prop::sample::select(every_m2_kind()),
        text().prop_map(|text| ItemKind::Plan { text }),
        generated_todos().prop_map(|todos| ItemKind::TodoList { todos }),
        (tokens(), prop::option::of(tokens())).prop_map(|(used_tokens, window_tokens)| {
            ItemKind::ContextUsage {
                used_tokens,
                window_tokens,
            }
        }),
        (text(), status()).prop_map(|(id, status)| subagent(&id, status)),
    ]
}

fn generated_todos() -> impl Strategy<Value = Vec<Todo>> {
    let status = prop::sample::select(
        &[
            TodoStatus::Pending,
            TodoStatus::InProgress,
            TodoStatus::Completed,
        ][..],
    );
    prop::collection::vec(
        (text(), status).prop_map(|(text, status)| Todo { text, status }),
        0..3,
    )
}

/// Token counts, up to the largest integer a TypeScript client reads exactly.
fn tokens() -> impl Strategy<Value = u64> {
    0..1_u64 << 53
}

fn item_kind() -> impl Strategy<Value = ItemKind> {
    prop_oneof![
        6 => m1_item_kind(),
        4 => m2_item_kind(),
        1 => prop::sample::select(&["recipe", "riddle"][..]).prop_flat_map(|name| {
            raw_json("type", name.to_owned()).prop_map(move |raw| ItemKind::Unknown {
                name: name.to_owned(),
                raw,
            })
        }),
    ]
}

fn m1_item_kind() -> impl Strategy<Value = ItemKind> {
    prop_oneof![
        prop_oneof![
            Just(TurnCause::Message),
            Just(TurnCause::Harness),
            text().prop_map(|description| TurnCause::BackgroundWork {
                finished: vec![BackgroundWork {
                    id: BackgroundWorkId::new("bg-1"),
                    kind: BackgroundWorkKind::Command,
                    description,
                    started_at: None,
                }],
            }),
        ]
        .prop_map(|cause| ItemKind::TurnStarted { cause }),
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
                    stored_attachment().prop_map(Attachment::Content),
                ],
                0..3,
            ),
            prop::option::of(sender()),
        )
            .prop_map(|(text, attachments, sender)| ItemKind::UserMessage {
                text,
                attachments,
                withdrawn: false,
                sender,
            }),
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
            tool_attachments(),
            status(),
        )
            .prop_map(|(command, tool_kind, output, attachments, status)| {
                ItemKind::ToolCall {
                    call_id: ToolCallId::new("call"),
                    tool_name: "Bash".to_owned(),
                    tool_kind,
                    input: json!({ "command": command }),
                    title: command,
                    output,
                    attachments,
                    status,
                }
            }),
    ]
}

fn tool_attachments() -> impl Strategy<Value = Vec<ToolAttachment>> {
    let attachment = prop_oneof![
        stored_attachment().prop_map(ToolAttachment::Content),
        (text(), 0..99_u64)
            .prop_map(|(media_type, size)| ToolAttachment::LeftOut { media_type, size }),
    ];
    prop::collection::vec(attachment, 0..3)
}

fn stored_attachment() -> impl Strategy<Value = StoredAttachment> {
    let dimensions = (1..9_u32, 1..9_u32);
    let dimensions = dimensions.prop_map(|(width, height)| ImageDimensions { width, height });
    (text(), text(), 0..99_u64, prop::option::of(dimensions)).prop_map(
        |(id, name, size, dimensions)| StoredAttachment {
            content_ref: ContentRef::new(id),
            name,
            media_type: "image/png".to_owned(),
            size,
            dimensions,
        },
    )
}

fn sender() -> impl Strategy<Value = MessageSender> {
    let kind = prop_oneof![
        Just(SteadReasonKind::InterruptedTurn),
        Just(SteadReasonKind::LostBackgroundWork),
        Just(SteadReasonKind::Unknown("moon_phase".to_owned())),
    ];
    let threads = prop::collection::vec(text().prop_map(ThreadId::new), 0..3);
    let reason = (kind, threads).prop_map(|(kind, threads)| SteadReason { kind, threads });
    prop::collection::vec(reason, 0..3).prop_map(|reasons| MessageSender::Stead { reasons })
}

fn status() -> impl Strategy<Value = ItemStatus> {
    prop::sample::select(
        &[
            ItemStatus::Pending,
            ItemStatus::InProgress,
            ItemStatus::Completed,
            ItemStatus::Failed,
            ItemStatus::Stopped,
        ][..],
    )
}

fn origin() -> impl Strategy<Value = Origin> {
    prop::sample::select(&[Origin::Live, Origin::External, Origin::Migrated][..])
}

fn resolution() -> impl Strategy<Value = Resolution> {
    let id = || prop::option::of(text());
    (text(), id(), id()).prop_map(|(answer, device, thread)| Resolution {
        answer: json!(answer),
        device_id: device.map(DeviceId::new),
        thread_id: thread.map(ThreadId::new),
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
        tool_attachments().prop_map(|attachments| Patch::AddAttachments { attachments }),
        status().prop_map(|status| Patch::SetStatus { status }),
        text().prop_map(|text| Patch::SetPlan { text }),
        generated_todos().prop_map(|todos| Patch::SetTodos { todos }),
        (tokens(), prop::option::of(tokens())).prop_map(|(used_tokens, window_tokens)| {
            Patch::SetContextUsage {
                used_tokens,
                window_tokens,
            }
        }),
        text().prop_map(|anchor| Patch::SetAnchor {
            anchor: HarnessAnchor::new(anchor)
        }),
        text().prop_map(|id| Patch::SetTurn {
            turn_id: TurnId::new(id)
        }),
        Just(Patch::Withdraw),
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

    /// Every item but one: an unknown patch to an item before the window adds no placeholder.
    #[test]
    fn a_tail_window_and_the_items_before_it_make_the_whole_log(
        log in log(),
        split in any::<prop::sample::Index>(),
        tail in 1..4_usize,
    ) {
        let whole = log.iter().fold(Items::new(), fold);

        let split = split.index(log.len() + 1);
        let snapshot = log[..split].iter().fold(Items::new(), fold);
        let before_the_tail = snapshot.len().saturating_sub(tail);
        let window: Items = snapshot.into_iter().skip(before_the_tail).collect();
        let window = log[split..].iter().fold(window, fold);

        let oldest = window.as_slice().first().map(|item| &item.id);
        let older = whole.as_slice().iter().take_while(|item| Some(&item.id) != oldest);
        let joined: Items = older.cloned().chain(window.clone()).collect();

        let missed = |item: &Item| item.id.as_str().contains('#') && joined.get(&item.id).is_none();
        let expected: Items = whole.into_iter().filter(|item| !missed(item)).collect();
        prop_assert_eq!(joined, expected);
    }

    #[test]
    fn every_entry_survives_the_wire(log in log()) {
        for entry in log {
            let wire = serde_json::to_string(&entry).unwrap();
            prop_assert_eq!(serde_json::from_str::<Entry>(&wire).unwrap(), entry);
        }
    }
}
