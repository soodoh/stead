//! Golden JSON for every Thread log entry kind. The files in `golden/thread_log/` are the
//! wire format: each one must decode to the value written here, and that value must encode
//! back to the file token for token, in the same field order. Change a file only when the
//! wire changes on purpose. Between them they show every field of `Item`, and every variant and
//! field of `ItemKind` and `Patch`.

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::fmt::Debug;
use std::path::{Path, PathBuf};
use stead_protocol::Timestamp;
use stead_protocol::thread::{BackgroundWork, BackgroundWorkId, BackgroundWorkKind};
use stead_protocol::thread_log::{
    ApprovalAnswer, ApprovalDecision, ApprovalOption, ApprovalOptionId, ApprovalOptionKind,
    Attachment, CheckpointRef, ChoiceId, ContentRef, DeviceId, Entry, EntryBody, HandoffReason,
    HarnessAnchor, HarnessRequestId, HarnessSubagentId, ImageDimensions, InterruptReason, Item,
    ItemId, ItemKind, ItemStatus, Items, MessageSender, NoticeLevel, Origin, Patch, ProfileSlug,
    ProfileSwitch, PromptAnswer, PromptDefault, PromptId, QuestionAnswer, QuestionChoice,
    QuestionPrompt, Resolution, RewindId, SteadReason, SteadReasonKind, StoredAttachment,
    SubagentId, ThreadId, ThreadRelation, Todo, TodoStatus, ToolAttachment, ToolCallId, ToolKind,
    TurnCause, TurnId, TurnOutcome,
};

fn golden_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/thread_log")
}

fn golden_text(name: &str) -> String {
    let path = golden_dir().join(format!("{name}.json"));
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
            live_item(
                "01KCRT0000ITEM000000000001",
                ItemKind::TurnStarted {
                    cause: TurnCause::Message,
                },
            ),
        ),
    );
    // An older entry without `cause` decodes as `TurnCause::Message`, and non-message causes
    // round-trip with their details.
    let old: Item = serde_json::from_value(json!({
        "id": "a", "session_index": 0, "origin": "live", "type": "turn_started",
    }))
    .unwrap();
    assert_eq!(
        old.kind,
        ItemKind::TurnStarted {
            cause: TurnCause::Message,
        }
    );
    for cause in [
        TurnCause::BackgroundWork { finished: vec![] },
        TurnCause::Harness,
    ] {
        let item = live_item(
            "01KCRT0000ITEM000000000001",
            ItemKind::TurnStarted { cause },
        );
        let wire = serde_json::to_string(&item).unwrap();
        assert_eq!(serde_json::from_str::<Item>(&wire).unwrap(), item);
    }
}

#[test]
fn turn_started_by_background_work() {
    golden_kind(
        "create_turn_started_with_cause",
        42,
        ItemKind::TurnStarted {
            cause: TurnCause::BackgroundWork {
                finished: vec![BackgroundWork {
                    id: BackgroundWorkId::new("bg-1"),
                    kind: BackgroundWorkKind::Command,
                    description: "npm test".to_owned(),
                    started_at: Some(at("2026-12-18T09:29:00.000Z")),
                }],
            },
        },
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
                Attachment::Content(StoredAttachment {
                    content_ref: ContentRef::new("01KCRT0000BLOB000000000001"),
                    name: "screenshot.png".to_owned(),
                    media_type: "image/png".to_owned(),
                    size: 348_160,
                    dimensions: Some(ImageDimensions {
                        width: 1512,
                        height: 982,
                    }),
                }),
                Attachment::Content(StoredAttachment {
                    content_ref: ContentRef::new("01KCRT0000BLOB000000000002"),
                    name: "report.pdf".to_owned(),
                    media_type: "application/pdf".to_owned(),
                    size: 51_200,
                    dimensions: None,
                }),
            ],
            withdrawn: false,
            sender: None,
        },
    );
    item.anchor = Some(HarnessAnchor::new("6f1c2b8e-3d4a-4f5b-9c6d-7e8f9a0b1c2d"));
    golden(
        "create_user_message",
        create(2, "2026-12-18T09:30:00.120Z", item),
    );
}

#[test]
fn a_withdrawn_user_message() {
    golden_kind_between_turns(
        "create_user_message_withdrawn",
        43,
        0,
        ItemKind::UserMessage {
            text: "Never mind.".to_owned(),
            attachments: Vec::new(),
            withdrawn: true,
            sender: None,
        },
    );
}

#[test]
fn a_message_from_stead_names_its_reasons_and_keeps_one_it_does_not_know() {
    let reason = |kind, threads: &[&str]| SteadReason {
        kind,
        threads: threads.iter().map(|id| ThreadId::new(*id)).collect(),
    };
    golden(
        "create_user_message_from_stead",
        create(
            2,
            "2026-12-18T09:30:00.120Z",
            live_item(
                "01KCRT0000ITEM000000000002",
                ItemKind::UserMessage {
                    text: "[Stead] This is an automatic message, not from the user.\n\n\
                           Continue where you left off."
                        .to_owned(),
                    attachments: Vec::new(),
                    withdrawn: false,
                    sender: Some(MessageSender::Stead {
                        reasons: vec![
                            reason(SteadReasonKind::InterruptedTurn, &[]),
                            reason(SteadReasonKind::LostBackgroundWork, &[]),
                            reason(
                                SteadReasonKind::Unknown("moon_phase".to_owned()),
                                &["01KCRT0000THREAD0000000002"],
                            ),
                        ],
                    }),
                },
            ),
        ),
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
fn reasoning_in_a_migrated_subagent() {
    let mut item = live_item(
        "01KCRT0000ITEM000000000004",
        ItemKind::Reasoning {
            text: "The test expects".to_owned(),
        },
    );
    item.scope = Some(SubagentId::new("01KCRT0000SUBA000000000001"));
    item.session_index = 1;
    item.origin = Origin::Migrated;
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
            attachments: Vec::new(),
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

/// What a screenshot tool returned, one of them too large to store.
fn tool_attachments() -> Vec<ToolAttachment> {
    vec![
        ToolAttachment::Content(StoredAttachment {
            content_ref: ContentRef::new("01KCRT0000BLOB000000000003"),
            name: "image.png".to_owned(),
            media_type: "image/png".to_owned(),
            size: 348_160,
            dimensions: Some(ImageDimensions {
                width: 1512,
                height: 982,
            }),
        }),
        ToolAttachment::LeftOut {
            media_type: "image/png".to_owned(),
            size: 11_534_336,
        },
    ]
}

/// A Fork's copy of a call has its files from the start.
#[test]
fn tool_call_with_attachments() {
    golden_kind(
        "create_tool_call_with_attachments",
        44,
        ItemKind::ToolCall {
            call_id: ToolCallId::new("toolu_01SHOT"),
            tool_name: "mcp__browser__screenshot".to_owned(),
            tool_kind: ToolKind::Mcp,
            input: json!({}),
            title: "mcp__browser__screenshot".to_owned(),
            output: String::new(),
            attachments: tool_attachments(),
            status: ItemStatus::Completed,
        },
    );
}

#[test]
fn add_attachments() {
    golden(
        "patch_add_attachments",
        patch(
            7,
            "01KCRT0000ITEM000000000005",
            Patch::AddAttachments {
                attachments: tool_attachments(),
            },
        ),
    );
}

/// The golden file creates an item of `kind`, inside the Turn.
fn golden_kind(name: &str, seq: u64, kind: ItemKind) {
    let item = live_item(&format!("01KCRT0000ITEM0000000000{seq}"), kind);
    golden(name, create(seq, "2026-12-18T09:32:00.000Z", item));
}

/// The golden file creates an item of `kind` between Turns, in the Harness session with this
/// index.
fn golden_kind_between_turns(name: &str, seq: u64, session_index: u32, kind: ItemKind) {
    let mut item = live_item(&format!("01KCRT0000ITEM0000000000{seq}"), kind);
    item.session_index = session_index;
    let mut entry = create(seq, "2026-12-18T09:32:00.000Z", item);
    entry.turn_id = None;
    golden(name, entry);
}

#[test]
fn approval_request() {
    golden_kind(
        "create_approval_request",
        20,
        ItemKind::ApprovalRequest {
            request_id: HarnessRequestId::new("req-7f3a"),
            call_id: Some(ToolCallId::new("toolu_01ABCDEF")),
            tool_name: "Bash".to_owned(),
            tool_kind: ToolKind::Command,
            input: json!({ "command": "cargo publish" }),
            title: "cargo publish".to_owned(),
            can_always_allow: true,
            reason: Some("Publishing pushes to crates.io".to_owned()),
            options: vec![
                ApprovalOption {
                    id: ApprovalOptionId::new("allow"),
                    kind: ApprovalOptionKind::AllowOnce,
                    label: "Allow once".to_owned(),
                },
                ApprovalOption {
                    id: ApprovalOptionId::new("allow_always"),
                    kind: ApprovalOptionKind::AllowAlways,
                    label: "Always allow".to_owned(),
                },
                ApprovalOption {
                    id: ApprovalOptionId::new("deny"),
                    kind: ApprovalOptionKind::DenyOnce,
                    label: "Deny".to_owned(),
                },
            ],
        },
    );
    // An older approval_request without `reason` or `options` still decodes.
    let old: Item = serde_json::from_value(json!({
        "id": "a", "session_index": 0, "origin": "live", "type": "approval_request",
        "request_id": "r", "tool_name": "Bash", "tool_kind": "command", "input": {},
        "title": "ls", "can_always_allow": false,
    }))
    .unwrap();
    assert!(matches!(
        old.kind,
        ItemKind::ApprovalRequest {
            reason: None,
            ref options,
            ..
        } if options.is_empty()
    ));
}

#[test]
fn question() {
    golden_kind(
        "create_question",
        21,
        ItemKind::Question {
            request_id: HarnessRequestId::new("req-7f3b"),
            prompts: vec![
                QuestionPrompt {
                    id: PromptId::new("1"),
                    header: Some("Database".to_owned()),
                    text: "Which databases should the tests use?".to_owned(),
                    choices: vec![
                        QuestionChoice {
                            id: ChoiceId::new("sqlite"),
                            label: "SQLite".to_owned(),
                            description: Some("In memory, so nothing to install".to_owned()),
                            preview: Some("```toml\nurl = \"sqlite::memory:\"\n```".to_owned()),
                        },
                        QuestionChoice {
                            id: ChoiceId::new("postgres"),
                            label: "Postgres".to_owned(),
                            description: None,
                            preview: None,
                        },
                    ],
                    multi_select: true,
                    free_text: false,
                    required: true,
                    default: Some(PromptDefault::Choices {
                        choices: vec![ChoiceId::new("sqlite")],
                    }),
                    min_choices: Some(1),
                    max_choices: Some(2),
                },
                QuestionPrompt {
                    id: PromptId::new("2"),
                    header: None,
                    text: "What should the crate be called?".to_owned(),
                    choices: vec![],
                    multi_select: false,
                    free_text: true,
                    required: false,
                    default: Some(PromptDefault::Text {
                        text: "stead-store".to_owned(),
                    }),
                    min_choices: None,
                    max_choices: None,
                },
            ],
            blocking: true,
        },
    );
}

#[test]
fn a_question_blocks_unless_it_says_otherwise() {
    let blocking = |more: serde_json::Value| {
        let mut item = json!({ "id": "a", "session_index": 0, "origin": "live",
            "type": "question", "request_id": "r", "prompts": [] });
        let more = more.as_object().unwrap().clone();
        item.as_object_mut().unwrap().extend(more);
        match serde_json::from_value::<Item>(item).unwrap().kind {
            ItemKind::Question { blocking, .. } => blocking,
            other => panic!("expected a question, got {other:?}"),
        }
    };
    assert!(blocking(json!({})));
    assert!(blocking(json!({ "blocking": true })));
    assert!(!blocking(json!({ "blocking": false })));
}

#[test]
fn plan() {
    golden_kind(
        "create_plan",
        22,
        ItemKind::Plan {
            text: "# Fix the build\n\n1. Read the error\n2. Fix it".to_owned(),
        },
    );
}

fn todo(text: &str, status: TodoStatus) -> Todo {
    Todo {
        text: text.to_owned(),
        status,
    }
}

#[test]
fn todo_list_with_each_status() {
    golden_kind(
        "create_todo_list",
        23,
        ItemKind::TodoList {
            todos: vec![
                todo("Read the error", TodoStatus::Completed),
                todo("Fix it", TodoStatus::InProgress),
                todo("Run the tests", TodoStatus::Pending),
            ],
        },
    );
}

#[test]
fn turn_diff() {
    let checkpoint = |end: &str| {
        CheckpointRef::new(format!(
            "refs/stead/checkpoints/01KCRT0000THREAD0000000001/01KCRT0000TURN000000000001/{end}"
        ))
    };
    golden_kind(
        "create_turn_diff",
        24,
        ItemKind::TurnDiff {
            start_ref: checkpoint("start"),
            end_ref: checkpoint("end"),
        },
    );
}

#[test]
fn context_usage() {
    golden_kind(
        "create_context_usage",
        25,
        ItemKind::ContextUsage {
            used_tokens: 48_210,
            window_tokens: Some(200_000),
        },
    );
    let without_window = live_item(
        "01KCRT0000ITEM000000000025",
        ItemKind::ContextUsage {
            used_tokens: 4_096,
            window_tokens: None,
        },
    );
    let wire = serde_json::to_value(&without_window).unwrap();
    assert!(wire.get("window_tokens").is_none());
    assert_eq!(
        serde_json::from_value::<Item>(wire).unwrap(),
        without_window
    );
}

#[test]
fn subagent_started_by_another_subagent() {
    let started = |model, prompt| {
        let kind = ItemKind::SubagentStarted {
            subagent_id: SubagentId::new("01KCRT0000SUBA000000000002"),
            description: "Review the diff".to_owned(),
            harness_ids: vec![
                HarnessSubagentId::new("toolu_01REVIEW"),
                HarnessSubagentId::new("task-42"),
            ],
            model,
            prompt,
            status: ItemStatus::InProgress,
        };
        let mut item = live_item("01KCRT0000ITEM000000000026", kind);
        item.scope = Some(SubagentId::new("01KCRT0000SUBA000000000001"));
        create(26, "2026-12-18T09:32:00.000Z", item)
    };
    golden("create_subagent_started", started(None, None));
    golden(
        "create_subagent_started_with_model",
        started(Some("claude-haiku-5-5".to_owned()), None),
    );
    golden(
        "create_subagent_started_with_prompt",
        started(None, Some("Check edge cases".to_owned())),
    );
}

#[test]
fn handoff() {
    golden_kind_between_turns(
        "create_handoff",
        27,
        1,
        ItemKind::Handoff {
            from_session_index: Some(0),
            to_session_index: 1,
            reason: HandoffReason::ProfileSwitch,
            digest_tokens: 3_120,
        },
    );
    // A Fork's Handoff comes from a Harness session of the parent Thread.
    golden_kind_between_turns(
        "create_handoff_fork",
        41,
        0,
        ItemKind::Handoff {
            from_session_index: None,
            to_session_index: 0,
            reason: HandoffReason::Fork,
            digest_tokens: 3_120,
        },
    );
}

#[test]
fn rewind() {
    golden_kind_between_turns(
        "create_rewind",
        28,
        0,
        ItemKind::Rewind {
            rewind_id: RewindId::new("01KCRT0000RWND000000000001"),
            target_item_id: ItemId::new("01KCRT0000ITEM000000000002"),
        },
    );
}

#[test]
fn profile_changed() {
    golden_kind_between_turns(
        "create_profile_changed",
        30,
        0,
        ItemKind::ProfileChanged {
            from_profile: ProfileSlug::new("claude"),
            to_profile: ProfileSlug::new("claude-work"),
            switch: ProfileSwitch::Native,
        },
    );
}

#[test]
fn dividers_with_no_fields_of_their_own() {
    golden_kind_between_turns("create_fresh_session", 29, 1, ItemKind::FreshSession);
    golden_kind_between_turns("create_external_catch_up", 33, 0, ItemKind::ExternalCatchUp);
}

#[test]
fn links_to_other_threads() {
    golden_kind_between_turns(
        "create_fork_origin",
        34,
        0,
        ItemKind::ForkOrigin {
            parent_thread_id: ThreadId::new("01KCRT0000THREAD0000000001"),
            parent_item_id: ItemId::new("01KCRT0000ITEM000000000003"),
        },
    );
    golden_kind(
        "create_thread_link",
        35,
        ItemKind::ThreadLink {
            thread_id: ThreadId::new("01KCRT0000THREAD0000000002"),
            relation: ThreadRelation::Delegated,
        },
    );
}

#[test]
fn notice() {
    golden_kind_between_turns(
        "create_notice",
        36,
        0,
        ItemKind::Notice {
            level: NoticeLevel::Warning,
            text: "Couldn't fetch origin/main, so the Worktree starts from the last known one."
                .to_owned(),
        },
    );
}

/// The values that no golden file above shows.
#[test]
fn every_other_value_has_its_wire_name() {
    fn named<T: Serialize>(values: impl IntoIterator<Item = (T, &'static str)>) {
        for (value, name) in values {
            assert_eq!(serde_json::to_value(value).unwrap(), json!(name));
        }
    }
    named([
        (HandoffReason::Rewind, "rewind"),
        (HandoffReason::Recovery, "recovery"),
    ]);
    named([(ProfileSwitch::Handoff, "handoff")]);
    named([(NoticeLevel::Info, "info"), (NoticeLevel::Error, "error")]);
    named([
        (ApprovalDecision::AllowAlways, "allow_always"),
        (ApprovalDecision::Deny, "deny"),
        (ApprovalDecision::Cancelled, "cancelled"),
    ]);
    named([(ItemStatus::Stopped, "stopped")]);
    named([
        (ApprovalOptionKind::AllowOnce, "allow_once"),
        (ApprovalOptionKind::AllowAlways, "allow_always"),
        (ApprovalOptionKind::DenyOnce, "deny_once"),
        (ApprovalOptionKind::DenyAlways, "deny_always"),
    ]);
    for (answer, name) in [
        (QuestionAnswer::Dismissed, "dismissed"),
        (QuestionAnswer::Cancelled, "cancelled"),
    ] {
        assert_eq!(
            serde_json::to_value(answer).unwrap(),
            json!({ "type": name })
        );
    }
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
fn withdraw() {
    golden(
        "patch_withdraw",
        patch(16, "01KCRT0000ITEM000000000002", Patch::Withdraw),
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
                answer: serde_json::to_value(ApprovalAnswer {
                    decision: ApprovalDecision::AllowOnce,
                    option_id: None,
                    message: None,
                })
                .unwrap(),
                device_id: Some(DeviceId::new("01KCRT0000DEVC000000000001")),
                thread_id: None,
            },
        },
    );
    entry.turn_id = None;
    golden("patch_resolve", entry);
}

#[test]
fn resolve_a_question() {
    let answer = QuestionAnswer::Answered {
        answers: vec![
            PromptAnswer {
                prompt_id: PromptId::new("1"),
                choices: vec![ChoiceId::new("sqlite"), ChoiceId::new("postgres")],
                other: None,
            },
            PromptAnswer {
                prompt_id: PromptId::new("2"),
                choices: vec![],
                other: Some("stead-log".to_owned()),
            },
        ],
    };
    golden(
        "patch_resolve_question",
        patch(
            40,
            "01KCRT0000ITEM000000000021",
            Patch::Resolve {
                resolution: Resolution {
                    answer: serde_json::to_value(answer).unwrap(),
                    device_id: Some(DeviceId::new("01KCRT0000DEVC000000000001")),
                    thread_id: None,
                },
            },
        ),
    );
}

/// The parent of a Delegated thread answers its question, and skips the second prompt.
#[test]
fn resolve_a_question_by_a_thread() {
    let answer = QuestionAnswer::Answered {
        answers: vec![
            PromptAnswer {
                prompt_id: PromptId::new("1"),
                choices: vec![ChoiceId::new("postgres")],
                other: None,
            },
            PromptAnswer {
                prompt_id: PromptId::new("2"),
                choices: vec![],
                other: None,
            },
        ],
    };
    golden(
        "patch_resolve_question_by_a_thread",
        patch(
            41,
            "01KCRT0000ITEM000000000021",
            Patch::Resolve {
                resolution: Resolution {
                    answer: serde_json::to_value(answer).unwrap(),
                    device_id: None,
                    thread_id: Some(ThreadId::new("01KCRT0000THREAD0000000009")),
                },
            },
        ),
    );
}

#[test]
fn set_plan() {
    golden(
        "patch_set_plan",
        patch(
            37,
            "01KCRT0000ITEM000000000022",
            Patch::SetPlan {
                text: "# Fix the build\n\n1. Fix it".to_owned(),
            },
        ),
    );
}

#[test]
fn set_todos() {
    golden(
        "patch_set_todos",
        patch(
            38,
            "01KCRT0000ITEM000000000023",
            Patch::SetTodos {
                todos: vec![
                    todo("Read the error", TodoStatus::Completed),
                    todo("Fix it", TodoStatus::Completed),
                ],
            },
        ),
    );
}

#[test]
fn set_context_usage() {
    golden(
        "patch_set_context_usage",
        patch(
            39,
            "01KCRT0000ITEM000000000025",
            Patch::SetContextUsage {
                used_tokens: 51_877,
                window_tokens: Some(200_000),
            },
        ),
    );
}

#[test]
fn an_unknown_item_kind_keeps_its_name_and_raw_json() {
    let decoded = create(
        13,
        "2026-12-18T09:30:04.000Z",
        live_item(
            "01KCRT0000ITEM000000000013",
            ItemKind::Unknown {
                name: "recipe".to_owned(),
                raw: json!({ "type": "recipe", "steps": ["Read the test", "Fix the bug"] }),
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
            name: "riddle".to_owned(),
            raw: json!({ "type": "riddle", "prompt": "What has keys but no locks?" }),
        },
    );
    answered.resolution = Some(Resolution {
        answer: json!("yes"),
        device_id: None,
        thread_id: None,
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

/// The names that `src/thread_log.rs` declares in the type `name`: the fields of a struct, or
/// each variant of an enum but `Unknown` by its tag, with each of the variant's fields as
/// `tag.field`. They are read from the source, so that a new one is among them with no list to
/// add it to. A tag is the variant in `snake_case` and a field's name is its identifier, so a
/// `#[serde(rename)]` would show up here as a name that no golden file has.
fn declared(name: &str) -> BTreeSet<String> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/thread_log.rs");
    let file = syn::parse_file(&std::fs::read_to_string(&path).unwrap())
        .unwrap_or_else(|err| panic!("{}: {err}", path.display()));
    let field_name = |field: &syn::Field| {
        let ident = field.ident.as_ref();
        ident
            .unwrap_or_else(|| panic!("{name} has a field without a name"))
            .to_string()
    };
    let snake_case = |variant: &syn::Ident| {
        let mut tag = String::new();
        for letter in variant.to_string().chars() {
            if letter.is_ascii_uppercase() && !tag.is_empty() {
                tag.push('_');
            }
            tag.push(letter.to_ascii_lowercase());
        }
        tag
    };
    for item in &file.items {
        match item {
            syn::Item::Struct(found) if found.ident == name => {
                return found.fields.iter().map(field_name).collect();
            }
            syn::Item::Enum(found) if found.ident == name => {
                let mut names = BTreeSet::new();
                for variant in found.variants.iter().filter(|v| v.ident != "Unknown") {
                    let tag = snake_case(&variant.ident);
                    for field in &variant.fields {
                        names.insert(format!("{tag}.{}", field_name(field)));
                    }
                    names.insert(tag);
                }
                return names;
            }
            _ => {}
        }
    }
    panic!("no type {name} in {}", path.display());
}

fn keys(object: &Value) -> impl Iterator<Item = &String> {
    object.as_object().expect("a JSON object").keys()
}

/// Removes from `missing` what `object` shows of a tagged enum: its tag, and each of its fields
/// as `tag.field`.
fn cover_tagged(missing: &mut BTreeSet<String>, object: &Value) {
    let tag = object["type"].as_str().expect("a type tag");
    missing.remove(tag);
    for key in keys(object) {
        missing.remove(&format!("{tag}.{key}"));
    }
}

/// The TypeScript client decodes these files and compares what it gets with them, so a field
/// that none of them has could be dropped there unnoticed.
#[test]
fn every_item_kind_and_patch_field_is_in_a_golden_file() {
    let mut fields = declared("Item");
    // Flattened: its fields are the ones `ItemKind` declares.
    fields.remove("kind");
    let mut kinds = declared("ItemKind");
    let mut patches = declared("Patch");

    for file in std::fs::read_dir(golden_dir()).unwrap() {
        let file = file.unwrap().file_name().into_string().unwrap();
        let name = file.strip_suffix(".json").expect("a JSON file");
        let golden: Value = serde_json::from_str(&golden_text(name)).unwrap();
        if name.starts_with("create_") {
            let item = &golden["body"]["item"];
            keys(item).for_each(|key| _ = fields.remove(key));
            cover_tagged(&mut kinds, item);
        } else if name.starts_with("patch_") {
            cover_tagged(&mut patches, &golden["body"]["patch"]);
        } else if name == "snapshot_items" {
            for item in golden.as_array().expect("an array of items") {
                keys(item).for_each(|key| _ = fields.remove(key));
            }
        }
    }

    assert!(
        fields.is_empty() && kinds.is_empty() && patches.is_empty(),
        "no golden file in tests/golden/thread_log/ has these fields of Item {fields:?}, these \
         kinds or fields of ItemKind {kinds:?}, or these patches or fields of Patch {patches:?}: \
         add them to a create_*.json or patch_*.json file and assert it with `golden`, or, for \
         a field of Item that only the fold sets, to snapshot_items.json"
    );
}
