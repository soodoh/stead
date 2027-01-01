//! Golden JSON for the Thread requests: `thread_create`, `thread_list`, `thread_send`,
//! `thread_interrupt`, `thread_set_options`, `thread_fresh_session`, `thread_mark_read`, the queue
//! and the Subagent controls, with their responses and errors.

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fmt::Debug;
use stead_protocol::ControlFrame;
use stead_protocol::Timestamp;
use stead_protocol::codec::MAX_FRAME_LEN;
use stead_protocol::project::ProjectId;
use stead_protocol::request::{
    DiffRange, DiffTurnLabel, DiffTurnLabelKind, ErrorCode, ErrorDetails, FollowUp,
    FreshSessionBackgroundWork, KeptWorktree, MAX_ATTACHMENT_LEN, MAX_ATTACHMENT_NAME_LEN,
    ProfileSwitchTiming, PrunedPullRef, PrunedWorktree, Request, RequestBody, RequestError,
    ResponseBody, RewindMode, WithdrawalOutcome, WorktreeKeepReason,
};
use stead_protocol::thread::{
    AccessLevel, BackgroundWork, BackgroundWorkId, BackgroundWorkKind, BackgroundWorkReport,
    ModelOption, ModelOptionChoice, ModelOptionValue, QueuedMessage, RunId, Thread, ThreadOptions,
    ThreadParent, ThreadQueue, ThreadState, UsageLimitResume, WorkspaceStrategy,
};
use stead_protocol::thread_log::{
    ApprovalOptionId, ChoiceId, ContentRef, HarnessRequestId, ImageDimensions, ItemId,
    PromptAnswer, PromptId, RewindId, StoredAttachment, SubagentId, ThreadId, TurnId,
};

const THREAD_ID: &str = "01KCRT0000THREAD0000000001";
const PROJECT_ID: &str = "01KCRT0000PROJECT000000001";
const ITEM_ID: &str = "01KCRT00000000TEM000000001";
const TURN_ID: &str = "01KCRT0000TURN000000000001";
const REWIND_ID: &str = "01KCRT0000RWND000000000001";
const SUBAGENT_ID: &str = "01KCRT0000SVBAGENT00000001";

/// Asserts that `value` is exactly `golden` on the wire, both ways.
fn assert_golden<T: Serialize + DeserializeOwned + PartialEq + Debug>(value: T, golden: Value) {
    assert_eq!(serde_json::to_value(&value).unwrap(), golden);
    assert_eq!(serde_json::from_value::<T>(golden).unwrap(), value);
}

#[test]
fn thread_create_names_a_cwd_and_an_optional_title() {
    assert_golden(
        RequestBody::ThreadCreate {
            cwd: "/home/dev/stead".to_owned(),
            title: Some("Fix the build".to_owned()),
            options: None,
            workspace: None,
        },
        json!({ "type": "thread_create", "cwd": "/home/dev/stead", "title": "Fix the build" }),
    );
    assert_golden(
        RequestBody::ThreadCreate {
            cwd: "/home/dev/stead".to_owned(),
            title: None,
            options: None,
            workspace: None,
        },
        json!({ "type": "thread_create", "cwd": "/home/dev/stead" }),
    );
}

#[test]
fn thread_options_leave_out_what_they_do_not_choose() {
    let options = ThreadOptions {
        profile: Some("work".to_owned()),
        model: Some("opus".to_owned()),
        effort: Some("high".to_owned()),
        model_options: BTreeMap::from([
            ("deep".to_owned(), None),
            ("fast".to_owned(), Some(ModelOptionValue::Switch(true))),
            (
                "style".to_owned(),
                Some(ModelOptionValue::Choice("true".to_owned())),
            ),
        ]),
        access_level: Some(AccessLevel::AutoAcceptEdits),
        plan_mode: Some(true),
    };
    let golden = json!({
        "profile": "work", "model": "opus", "effort": "high",
        "model_options": { "deep": null, "fast": true, "style": "true" },
        "access_level": "auto_accept_edits", "plan_mode": true,
    });
    assert_golden(
        RequestBody::ThreadCreate {
            cwd: "/".to_owned(),
            title: None,
            options: Some(Box::new(options.clone())),
            workspace: None,
        },
        json!({ "type": "thread_create", "cwd": "/", "options": golden }),
    );
    assert_golden(
        RequestBody::ThreadSetOptions {
            thread_id: ThreadId::new(THREAD_ID),
            options,
            on_background_work: None,
        },
        json!({ "type": "thread_set_options", "thread_id": THREAD_ID, "options": golden }),
    );
    assert_golden(
        RequestBody::ThreadSetOptions {
            thread_id: ThreadId::new(THREAD_ID),
            options: ThreadOptions {
                profile: Some("work".to_owned()),
                ..ThreadOptions::default()
            },
            on_background_work: Some(ProfileSwitchTiming::WhenFinished),
        },
        json!({
            "type": "thread_set_options", "thread_id": THREAD_ID,
            "options": { "profile": "work" },
            "on_background_work": "when_finished",
        }),
    );
    assert_golden(
        RequestBody::ThreadSetOptions {
            thread_id: ThreadId::new(THREAD_ID),
            options: ThreadOptions {
                access_level: Some(AccessLevel::Supervised),
                ..ThreadOptions::default()
            },
            on_background_work: None,
        },
        json!({
            "type": "thread_set_options", "thread_id": THREAD_ID,
            "options": { "access_level": "supervised" },
        }),
    );
    assert_golden(
        RequestBody::ThreadApplyProfileSettings {
            thread_id: ThreadId::new(THREAD_ID),
        },
        json!({ "type": "thread_apply_profile_settings", "thread_id": THREAD_ID }),
    );
    assert_golden(
        ResponseBody::ThreadProfileSettingsApplied,
        json!({ "type": "thread_profile_settings_applied" }),
    );
    assert_golden(
        RequestBody::ThreadCancelProfileSwitch {
            thread_id: ThreadId::new(THREAD_ID),
        },
        json!({ "type": "thread_cancel_profile_switch", "thread_id": THREAD_ID }),
    );
    assert_golden(
        ResponseBody::ThreadProfileSwitchCancelled,
        json!({ "type": "thread_profile_switch_cancelled" }),
    );
    assert_golden(
        RequestBody::ThreadFreshSession {
            thread_id: ThreadId::new(THREAD_ID),
            on_background_work: None,
        },
        json!({ "type": "thread_fresh_session", "thread_id": THREAD_ID }),
    );
    assert_golden(
        RequestBody::ThreadFreshSession {
            thread_id: ThreadId::new(THREAD_ID),
            on_background_work: Some(FreshSessionBackgroundWork::Keep),
        },
        json!({
            "type": "thread_fresh_session",
            "thread_id": THREAD_ID,
            "on_background_work": "keep",
        }),
    );
    assert_golden(
        ResponseBody::ThreadFreshSessionStarted,
        json!({ "type": "thread_fresh_session_started" }),
    );
    assert_golden(
        RequestError::background_work_running(
            "Background work is running",
            vec![BackgroundWork {
                id: BackgroundWorkId::new("bg-1"),
                kind: BackgroundWorkKind::Command,
                description: "cargo check".to_owned(),
                started_at: None,
            }],
        ),
        json!({
            "code": "background_work_running",
            "message": "Background work is running",
            "details": {
                "type": "background_work_running",
                "background_work": [
                    { "id": "bg-1", "kind": "command", "description": "cargo check" }
                ]
            }
        }),
    );
    assert_eq!(
        serde_json::from_value::<RequestError>(json!({
            "code": "background_work_running",
            "message": "Future detail",
            "details": { "type": "future_kind", "extra": 1 }
        }))
        .unwrap(),
        RequestError {
            code: ErrorCode::BackgroundWorkRunning,
            message: "Future detail".to_owned(),
            details: Some(ErrorDetails::Unknown),
        }
    );
}

#[test]
fn thread_create_can_choose_a_workspace() {
    for (workspace, golden) in [
        (WorkspaceStrategy::Checkout, json!({ "type": "checkout" })),
        (
            WorkspaceStrategy::NewWorktree {
                base: None,
                branch: None,
            },
            json!({ "type": "new_worktree" }),
        ),
        (
            WorkspaceStrategy::NewWorktree {
                base: Some("main".to_owned()),
                branch: Some("Fix the build".to_owned()),
            },
            json!({ "type": "new_worktree", "base": "main", "branch": "Fix the build" }),
        ),
        (
            WorkspaceStrategy::ExistingWorktree {
                path: "/data/worktrees/stead/stead-1a2b".to_owned(),
            },
            json!({ "type": "existing_worktree", "path": "/data/worktrees/stead/stead-1a2b" }),
        ),
    ] {
        assert_golden(
            RequestBody::ThreadCreate {
                cwd: "/code/stead".to_owned(),
                title: None,
                options: None,
                workspace: Some(Box::new(workspace)),
            },
            json!({ "type": "thread_create", "cwd": "/code/stead", "workspace": golden }),
        );
    }
}

#[test]
fn a_failed_worktree_setup_is_retried_or_passed_over() {
    let thread_id = ThreadId::new(THREAD_ID);
    for (request, name) in [
        (
            RequestBody::ThreadSetupRetry {
                thread_id: thread_id.clone(),
            },
            "thread_setup_retry",
        ),
        (
            RequestBody::ThreadSetupContinue { thread_id },
            "thread_setup_continue",
        ),
    ] {
        assert!(request.mutates(), "{name}");
        assert_golden(request, json!({ "type": name, "thread_id": THREAD_ID }));
    }
    assert_golden(
        ResponseBody::ThreadSetupRetried,
        json!({ "type": "thread_setup_retried" }),
    );
    assert_golden(
        ResponseBody::ThreadSetupContinued,
        json!({ "type": "thread_setup_continued" }),
    );
}

#[test]
fn a_thread_names_what_it_was_started_from() {
    let thread_id = ThreadId::new(THREAD_ID);
    for (parent, golden) in [
        (
            ThreadParent::Fork {
                thread_id: thread_id.clone(),
                item_id: ItemId::new(ITEM_ID),
            },
            json!({ "type": "fork", "thread_id": THREAD_ID, "item_id": ITEM_ID }),
        ),
        (
            ThreadParent::Delegated { thread_id },
            json!({ "type": "delegated", "thread_id": THREAD_ID }),
        ),
        (
            ThreadParent::Step {
                run_id: RunId::new("01KCRT00000000RVN000000001"),
                step: "review".to_owned(),
            },
            json!({ "type": "step", "run_id": "01KCRT00000000RVN000000001", "step": "review" }),
        ),
    ] {
        assert_golden(parent, golden);
    }
}

#[test]
fn thread_send_carries_the_text_and_thread_interrupt_only_the_thread() {
    assert_golden(
        RequestBody::ThreadSend {
            thread_id: ThreadId::new(THREAD_ID),
            text: "Hello".to_owned(),
            follow_up: None,
            attachments: Vec::new(),
        },
        json!({ "type": "thread_send", "thread_id": THREAD_ID, "text": "Hello" }),
    );
    for (follow_up, golden) in [(FollowUp::Steer, "steer"), (FollowUp::Queue, "queue")] {
        assert_golden(
            RequestBody::ThreadSend {
                thread_id: ThreadId::new(THREAD_ID),
                text: "Hello".to_owned(),
                follow_up: Some(follow_up),
                attachments: Vec::new(),
            },
            json!({
                "type": "thread_send",
                "thread_id": THREAD_ID,
                "text": "Hello",
                "follow_up": golden,
            }),
        );
    }
    assert_golden(
        RequestBody::ThreadInterrupt {
            thread_id: ThreadId::new(THREAD_ID),
        },
        json!({ "type": "thread_interrupt", "thread_id": THREAD_ID }),
    );
    assert_golden(RequestBody::ThreadList, json!({ "type": "thread_list" }));
}

#[test]
fn thread_send_and_related_constructors_match_full_literals_on_the_wire() {
    let thread_id = ThreadId::new(THREAD_ID);
    let plain = RequestBody::ThreadSend {
        thread_id: thread_id.clone(),
        text: "Hello".to_owned(),
        follow_up: None,
        attachments: Vec::new(),
    };
    let constructed = RequestBody::thread_send(thread_id.clone(), "Hello");
    assert_eq!(constructed, plain);
    assert_eq!(
        serde_json::to_value(&constructed).unwrap(),
        serde_json::to_value(&plain).unwrap()
    );

    for follow_up in [None, Some(FollowUp::Steer), Some(FollowUp::Queue)] {
        let full = RequestBody::ThreadSend {
            thread_id: thread_id.clone(),
            text: "Hello".to_owned(),
            follow_up,
            attachments: Vec::new(),
        };
        let constructed =
            RequestBody::thread_send_with_follow_up(thread_id.clone(), "Hello", follow_up);
        assert_eq!(constructed, full);
        assert_eq!(
            serde_json::to_value(&constructed).unwrap(),
            serde_json::to_value(&full).unwrap()
        );
    }

    let interrupt_full = RequestBody::ThreadInterruptAndSend {
        thread_id: thread_id.clone(),
        text: "Instead".to_owned(),
        attachments: Vec::new(),
    };
    let interrupt_constructed =
        RequestBody::thread_interrupt_and_send(thread_id.clone(), "Instead");
    assert_eq!(interrupt_constructed, interrupt_full);
    assert_eq!(
        serde_json::to_value(&interrupt_constructed).unwrap(),
        serde_json::to_value(&interrupt_full).unwrap()
    );

    for text in [None, Some("Draft".to_owned()), Some(String::new())] {
        let draft_full = RequestBody::ThreadSetDraft {
            thread_id: thread_id.clone(),
            text: text.clone(),
            attachments: None,
        };
        let draft_constructed = RequestBody::thread_set_draft(thread_id.clone(), text);
        assert_eq!(draft_constructed, draft_full);
        assert_eq!(
            serde_json::to_value(&draft_constructed).unwrap(),
            serde_json::to_value(&draft_full).unwrap()
        );
    }

    let queued_full = QueuedMessage {
        id: ItemId::new(ITEM_ID),
        text: "Later".to_owned(),
        attachments: Vec::new(),
    };
    let queued_constructed = QueuedMessage::new(ItemId::new(ITEM_ID), "Later");
    assert_eq!(queued_constructed, queued_full);
    assert_eq!(
        serde_json::to_value(&queued_constructed).unwrap(),
        serde_json::to_value(&queued_full).unwrap()
    );
}

fn screenshot() -> StoredAttachment {
    StoredAttachment {
        content_ref: ContentRef::new("01KCRT0000BLOB000000000001"),
        name: "screenshot.png".to_owned(),
        media_type: "image/png".to_owned(),
        size: 348_160,
        dimensions: Some(ImageDimensions {
            width: 1512,
            height: 982,
        }),
    }
}

fn screenshot_json() -> Value {
    json!({
        "content_ref": "01KCRT0000BLOB000000000001",
        "name": "screenshot.png",
        "media_type": "image/png",
        "size": 348_160,
        "dimensions": { "width": 1512, "height": 982 },
    })
}

#[test]
fn an_uploaded_file_is_described_and_then_named_by_its_reference() {
    let upload = RequestBody::AttachmentUpload {
        name: "notes.txt".to_owned(),
        bytes: b"hi\n".to_vec(),
    };
    assert!(upload.mutates());
    assert_golden(
        upload,
        json!({ "type": "attachment_upload", "name": "notes.txt", "bytes": "aGkK" }),
    );
    assert_golden(
        ResponseBody::AttachmentUploaded {
            attachment: screenshot(),
        },
        json!({ "type": "attachment_uploaded", "attachment": screenshot_json() }),
    );
    let content_ref = ContentRef::new("01KCRT0000BLOB000000000001");
    let path = RequestBody::AttachmentPath {
        content_ref: content_ref.clone(),
    };
    assert!(!path.mutates());
    assert_golden(
        path,
        json!({ "type": "attachment_path", "content_ref": "01KCRT0000BLOB000000000001" }),
    );
    assert_golden(
        ResponseBody::AttachmentPath {
            path: "/data/a.png".to_owned(),
        },
        json!({ "type": "attachment_path", "path": "/data/a.png" }),
    );

    let thread_id = ThreadId::new(THREAD_ID);
    let refs = json!(["01KCRT0000BLOB000000000001"]);
    for (body, golden) in [
        (
            RequestBody::ThreadSend {
                thread_id: thread_id.clone(),
                text: "[Image 1]".to_owned(),
                follow_up: None,
                attachments: vec![content_ref.clone()],
            },
            json!({ "type": "thread_send", "text": "[Image 1]" }),
        ),
        (
            RequestBody::ThreadInterruptAndSend {
                thread_id: thread_id.clone(),
                text: "[Image 1]".to_owned(),
                attachments: vec![content_ref.clone()],
            },
            json!({ "type": "thread_interrupt_and_send", "text": "[Image 1]" }),
        ),
        (
            RequestBody::ThreadSetDraft {
                thread_id: thread_id.clone(),
                text: Some("[Image 1]".to_owned()),
                attachments: Some(vec![content_ref.clone()]),
            },
            json!({ "type": "thread_set_draft", "text": "[Image 1]" }),
        ),
        (
            RequestBody::ThreadQueueEdit {
                thread_id,
                item_id: ItemId::new(ITEM_ID),
                text: "[Image 1]".to_owned(),
                attachments: Some(vec![content_ref]),
            },
            json!({ "type": "thread_queue_edit", "item_id": ITEM_ID, "text": "[Image 1]" }),
        ),
    ] {
        let mut golden = golden;
        golden["thread_id"] = json!(THREAD_ID);
        golden["attachments"] = refs.clone();
        assert_golden(body, golden);
    }
}

#[test]
fn the_largest_file_fits_in_one_frame() {
    let frame = ControlFrame::Request(Request {
        id: 1,
        client_request_id: None,
        body: RequestBody::AttachmentUpload {
            name: "\u{1}".repeat(MAX_ATTACHMENT_NAME_LEN),
            bytes: vec![0; MAX_ATTACHMENT_LEN],
        },
    });
    assert!(serde_json::to_string(&frame).unwrap().len() < MAX_FRAME_LEN);
}

#[test]
fn a_queued_message_is_named_by_the_item_it_becomes() {
    let (thread_id, item_id) = (ThreadId::new(THREAD_ID), ItemId::new(ITEM_ID));
    assert_golden(
        RequestBody::ThreadQueueMove {
            thread_id: thread_id.clone(),
            item_id: item_id.clone(),
            before: Some(ItemId::new("01KCRT0000ITEM000000000009")),
        },
        json!({
            "type": "thread_queue_move",
            "thread_id": THREAD_ID,
            "item_id": ITEM_ID,
            "before": "01KCRT0000ITEM000000000009",
        }),
    );
    assert_golden(
        RequestBody::ThreadMessageWithdraw { thread_id, item_id },
        json!({
            "type": "thread_message_withdraw",
            "thread_id": THREAD_ID,
            "item_id": ITEM_ID,
        }),
    );
    for (outcome, golden) in [
        (WithdrawalOutcome::Withdrawn, "withdrawn"),
        (WithdrawalOutcome::AlreadyRead, "already_read"),
    ] {
        assert_golden(
            ResponseBody::ThreadMessageWithdrawn { outcome },
            json!({ "type": "thread_message_withdrawn", "outcome": golden }),
        );
    }
    let queued = QueuedMessage {
        id: ItemId::new(ITEM_ID),
        text: "Then the docs".to_owned(),
        attachments: Vec::new(),
    };
    let with_file = QueuedMessage {
        attachments: vec![screenshot()],
        ..queued.clone()
    };
    assert_golden(
        with_file,
        json!({ "id": ITEM_ID, "text": "Then the docs", "attachments": [screenshot_json()] }),
    );
    let queue = |held| ThreadQueue {
        messages: vec![queued.clone()],
        held,
    };
    let messages = json!([{ "id": ITEM_ID, "text": "Then the docs" }]);
    assert_golden(queue(false), json!({ "messages": messages }));
    assert_golden(queue(true), json!({ "messages": messages, "held": true }));
}

#[test]
fn a_read_watermark_is_a_seq_and_a_subagent_control_names_the_subagent() {
    let thread_id = ThreadId::new(THREAD_ID);
    let subagent_id = SubagentId::new(SUBAGENT_ID);
    assert_golden(
        RequestBody::ThreadMarkRead {
            thread_id: thread_id.clone(),
            seq: 7,
        },
        json!({ "type": "thread_mark_read", "thread_id": THREAD_ID, "seq": 7 }),
    );
    assert_golden(
        RequestBody::SubagentStop {
            thread_id: thread_id.clone(),
            subagent_id: subagent_id.clone(),
        },
        json!({ "type": "subagent_stop", "thread_id": THREAD_ID, "subagent_id": SUBAGENT_ID }),
    );
    assert_golden(
        RequestBody::SubagentBackground {
            thread_id: thread_id.clone(),
            subagent_id: subagent_id.clone(),
        },
        json!({
            "type": "subagent_background", "thread_id": THREAD_ID, "subagent_id": SUBAGENT_ID,
        }),
    );
    assert_golden(
        RequestBody::SubagentSteer {
            thread_id,
            subagent_id,
            text: "Hello".to_owned(),
        },
        json!({
            "type": "subagent_steer", "thread_id": THREAD_ID, "subagent_id": SUBAGENT_ID,
            "text": "Hello",
        }),
    );
    for (response, name) in [
        (ResponseBody::ThreadMarkedRead, "thread_marked_read"),
        (
            ResponseBody::SubagentStopRequested,
            "subagent_stop_requested",
        ),
        (
            ResponseBody::SubagentBackgroundRequested,
            "subagent_background_requested",
        ),
        (
            ResponseBody::SubagentSteerRequested,
            "subagent_steer_requested",
        ),
    ] {
        assert_golden(response, json!({ "type": name }));
    }
}

#[test]
fn only_thread_list_is_a_plain_request() {
    let thread_id = ThreadId::new(THREAD_ID);
    assert!(!RequestBody::ThreadList.mutates());
    for body in [
        RequestBody::ThreadCreate {
            cwd: "/".to_owned(),
            title: None,
            options: None,
            workspace: None,
        },
        RequestBody::ThreadSend {
            thread_id: thread_id.clone(),
            text: "Hello".to_owned(),
            follow_up: None,
            attachments: Vec::new(),
        },
        RequestBody::ThreadInterrupt {
            thread_id: thread_id.clone(),
        },
        RequestBody::ThreadInterruptAndSend {
            thread_id: thread_id.clone(),
            text: "Hello".to_owned(),
            attachments: Vec::new(),
        },
        RequestBody::ThreadStop {
            thread_id: thread_id.clone(),
        },
        RequestBody::ThreadMessageWithdraw {
            thread_id: thread_id.clone(),
            item_id: ItemId::new(ITEM_ID),
        },
        RequestBody::ThreadQueueEdit {
            thread_id: thread_id.clone(),
            item_id: ItemId::new(ITEM_ID),
            text: "Hello".to_owned(),
            attachments: None,
        },
        RequestBody::ThreadQueueCancel {
            thread_id: thread_id.clone(),
            item_id: ItemId::new(ITEM_ID),
        },
        RequestBody::ThreadQueueMove {
            thread_id: thread_id.clone(),
            item_id: ItemId::new(ITEM_ID),
            before: None,
        },
        RequestBody::ThreadQueueSendNow {
            thread_id: thread_id.clone(),
            item_id: ItemId::new(ITEM_ID),
        },
        RequestBody::ThreadSetOptions {
            thread_id: thread_id.clone(),
            options: ThreadOptions::default(),
            on_background_work: None,
        },
        RequestBody::ThreadApplyProfileSettings {
            thread_id: thread_id.clone(),
        },
        RequestBody::ThreadCancelProfileSwitch {
            thread_id: thread_id.clone(),
        },
        RequestBody::ThreadFreshSession {
            thread_id: thread_id.clone(),
            on_background_work: None,
        },
        RequestBody::ThreadFork {
            thread_id: thread_id.clone(),
            item_id: ItemId::new(ITEM_ID),
            title: None,
        },
        RequestBody::ThreadRewind {
            thread_id: thread_id.clone(),
            target_item_id: ItemId::new(ITEM_ID),
            mode: RewindMode::ConversationOnly,
        },
        RequestBody::ThreadSetupRetry {
            thread_id: thread_id.clone(),
        },
        RequestBody::ThreadSetupContinue {
            thread_id: thread_id.clone(),
        },
        RequestBody::ThreadResumeNow {
            thread_id: thread_id.clone(),
        },
        RequestBody::ThreadResumeAtReset {
            thread_id: thread_id.clone(),
        },
        RequestBody::ThreadMarkRead {
            thread_id: thread_id.clone(),
            seq: 1,
        },
        RequestBody::SubagentStop {
            thread_id: thread_id.clone(),
            subagent_id: SubagentId::new(SUBAGENT_ID),
        },
        RequestBody::SubagentBackground {
            thread_id: thread_id.clone(),
            subagent_id: SubagentId::new(SUBAGENT_ID),
        },
        RequestBody::SubagentSteer {
            thread_id: thread_id.clone(),
            subagent_id: SubagentId::new(SUBAGENT_ID),
            text: "Hello".to_owned(),
        },
        RequestBody::ApprovalAnswer {
            thread_id: thread_id.clone(),
            request_id: HarnessRequestId::new("req-1"),
            option_id: ApprovalOptionId::new("allow"),
            message: None,
        },
        RequestBody::QuestionAnswer {
            thread_id: thread_id.clone(),
            request_id: HarnessRequestId::new("req-2"),
            answers: vec![],
        },
        RequestBody::QuestionDismiss {
            thread_id: thread_id.clone(),
            request_id: HarnessRequestId::new("req-2"),
        },
        RequestBody::BackgroundWorkStop {
            thread_id,
            work_id: BackgroundWorkId::new("bg-1"),
        },
    ] {
        assert!(body.mutates(), "{body:?}");
    }
}

#[test]
fn the_responses_carry_threads_and_the_message_that_was_accepted() {
    let titled = Thread {
        id: ThreadId::new(THREAD_ID),
        project_id: Some(ProjectId::new(PROJECT_ID)),
        cwd: "/home/dev/stead".to_owned(),
        title: Some("Fix the build".to_owned()),
        state: ThreadState::Working,
        profile: "claude".to_owned(),
        model: Some("opus".to_owned()),
        effort: Some("high".to_owned()),
        model_options: BTreeMap::from([("fast".to_owned(), ModelOptionValue::Switch(true))]),
        access_level: AccessLevel::Supervised,
        plan_mode: true,
        parent: Some(Box::new(ThreadParent::Delegated {
            thread_id: ThreadId::new("parent"),
        })),
    };
    let titled_golden = json!({
        "id": THREAD_ID,
        "project_id": PROJECT_ID,
        "cwd": "/home/dev/stead",
        "title": "Fix the build",
        "state": "working",
        "profile": "claude",
        "model": "opus",
        "effort": "high",
        "model_options": { "fast": true },
        "access_level": "supervised",
        "plan_mode": true,
        "parent": { "type": "delegated", "thread_id": "parent" },
    });
    let untitled = Thread {
        project_id: None,
        title: None,
        state: ThreadState::Idle,
        model: None,
        effort: None,
        model_options: BTreeMap::new(),
        access_level: AccessLevel::FullAccess,
        plan_mode: false,
        parent: None,
        ..titled.clone()
    };
    let untitled_golden = json!({
        "id": THREAD_ID,
        "cwd": "/home/dev/stead",
        "state": "idle",
        "profile": "claude",
        "access_level": "full_access",
        "plan_mode": false,
    });
    assert_golden(
        ResponseBody::ThreadCreated {
            thread: Box::new(untitled.clone()),
        },
        json!({ "type": "thread_created", "thread": untitled_golden }),
    );
    assert_golden(
        ResponseBody::ThreadOptionsSet {
            thread: Box::new(titled.clone()),
        },
        json!({ "type": "thread_options_set", "thread": titled_golden }),
    );
    assert_golden(
        ResponseBody::ThreadList {
            threads: vec![titled, untitled],
        },
        json!({ "type": "thread_list", "threads": [titled_golden, untitled_golden] }),
    );
    assert_golden(
        ResponseBody::ThreadSent {
            item_id: ItemId::new(ITEM_ID),
            queued: false,
        },
        json!({ "type": "thread_sent", "item_id": ITEM_ID }),
    );
    assert_golden(
        ResponseBody::ThreadSent {
            item_id: ItemId::new(ITEM_ID),
            queued: true,
        },
        json!({ "type": "thread_sent", "item_id": ITEM_ID, "queued": true }),
    );
    assert_golden(
        ResponseBody::ThreadInterruptRequested,
        json!({ "type": "thread_interrupt_requested" }),
    );
}

#[test]
fn a_refused_thread_request_says_why() {
    for (code, name) in [
        (ErrorCode::UnknownThread, "unknown_thread"),
        (ErrorCode::UnknownItem, "unknown_item"),
        (ErrorCode::InvalidItem, "invalid_item"),
        (ErrorCode::InvalidCwd, "invalid_cwd"),
        (ErrorCode::InvalidTitle, "invalid_title"),
        (ErrorCode::InvalidMessage, "invalid_message"),
        (ErrorCode::ThreadNotWorking, "thread_not_working"),
        (ErrorCode::ThreadWorking, "thread_working"),
        (ErrorCode::ProfileUnavailable, "profile_unavailable"),
        (ErrorCode::UnsupportedOption, "unsupported_option"),
        (ErrorCode::UnknownRequestId, "unknown_request_id"),
        (ErrorCode::AlreadyAnswered, "already_answered"),
        (ErrorCode::InvalidAnswer, "invalid_answer"),
        (ErrorCode::UnsupportedCapability, "unsupported_capability"),
        (ErrorCode::UnknownSubagent, "unknown_subagent"),
        (ErrorCode::UnknownBackgroundWork, "unknown_background_work"),
        (ErrorCode::InvalidWorkspace, "invalid_workspace"),
        (ErrorCode::WorktreeFailed, "worktree_failed"),
        (ErrorCode::SetupNotFailed, "setup_not_failed"),
        (ErrorCode::NotWaitingForReset, "not_waiting_for_reset"),
        (ErrorCode::NoResetTime, "no_reset_time"),
    ] {
        assert_golden(code, json!(name));
    }
}

#[test]
fn approvals_questions_background_work_and_m2_states_match_the_wire() {
    let thread_id = ThreadId::new(THREAD_ID);
    assert_golden(
        RequestBody::ApprovalAnswer {
            thread_id: thread_id.clone(),
            request_id: HarnessRequestId::new("req-1"),
            option_id: ApprovalOptionId::new("deny"),
            message: Some("Use mktemp instead".to_owned()),
        },
        json!({
            "type": "approval_answer",
            "thread_id": THREAD_ID,
            "request_id": "req-1",
            "option_id": "deny",
            "message": "Use mktemp instead",
        }),
    );
    assert_golden(
        RequestBody::QuestionAnswer {
            thread_id: thread_id.clone(),
            request_id: HarnessRequestId::new("req-2"),
            answers: vec![PromptAnswer {
                prompt_id: PromptId::new("1"),
                choices: vec![ChoiceId::new("sqlite")],
                other: None,
            }],
        },
        json!({
            "type": "question_answer",
            "thread_id": THREAD_ID,
            "request_id": "req-2",
            "answers": [{ "prompt_id": "1", "choices": ["sqlite"] }],
        }),
    );
    assert_golden(
        RequestBody::QuestionDismiss {
            thread_id: thread_id.clone(),
            request_id: HarnessRequestId::new("req-2"),
        },
        json!({
            "type": "question_dismiss",
            "thread_id": THREAD_ID,
            "request_id": "req-2",
        }),
    );
    assert_golden(
        RequestBody::BackgroundWorkStop {
            thread_id,
            work_id: BackgroundWorkId::new("bg-1"),
        },
        json!({
            "type": "background_work_stop",
            "thread_id": THREAD_ID,
            "work_id": "bg-1",
        }),
    );
    for (response, name) in [
        (ResponseBody::ApprovalAnswered, "approval_answered"),
        (ResponseBody::QuestionAnswered, "question_answered"),
        (ResponseBody::QuestionDismissed, "question_dismissed"),
        (
            ResponseBody::BackgroundWorkStopRequested,
            "background_work_stop_requested",
        ),
    ] {
        assert_golden(response, json!({ "type": name }));
    }
    for (state, name) in [
        (ThreadState::Idle, "idle"),
        (ThreadState::Working, "working"),
        (ThreadState::WaitingOnUser, "waiting_on_user"),
        (ThreadState::WaitingForReset, "waiting_for_reset"),
        (ThreadState::SetupFailed, "setup_failed"),
        (ThreadState::Interrupted, "interrupted"),
    ] {
        assert_golden(state, json!(name));
    }
    assert_golden(
        BackgroundWorkReport::NotReported,
        json!({ "type": "not_reported" }),
    );
    assert_golden(
        BackgroundWorkReport::Reported {
            entries: vec![BackgroundWork {
                id: BackgroundWorkId::new("bg-1"),
                kind: BackgroundWorkKind::Monitor,
                description: "watch tests".to_owned(),
                started_at: None,
            }],
        },
        json!({
            "type": "reported",
            "entries": [{ "id": "bg-1", "kind": "monitor", "description": "watch tests" }],
        }),
    );
}

#[test]
fn a_model_option_is_a_switch_or_a_choice_with_the_value_in_force_once_that_is_known() {
    let fast = ModelOption {
        id: "fast".to_owned(),
        name: "Fast mode".to_owned(),
        description: "Faster replies that cost more.".to_owned(),
        category: Some("speed".to_owned()),
        choices: Vec::new(),
        value: Some(ModelOptionValue::Switch(false)),
        held_back: Some("Rate limited.".to_owned()),
    };
    assert_golden(
        fast,
        json!({
            "id": "fast", "name": "Fast mode", "description": "Faster replies that cost more.",
            "category": "speed", "value": false, "held_back": "Rate limited.",
        }),
    );
    let style = ModelOption {
        id: "style".to_owned(),
        name: "Style".to_owned(),
        description: String::new(),
        category: None,
        choices: vec![ModelOptionChoice {
            value: "plain".to_owned(),
            name: "Plain".to_owned(),
        }],
        value: None,
        held_back: None,
    };
    assert_golden(
        style,
        json!({
            "id": "style", "name": "Style", "description": "",
            "choices": [{ "value": "plain", "name": "Plain" }],
        }),
    );
}

#[test]
fn thread_fork_and_thread_rewind_match_the_wire() {
    let thread_id = ThreadId::new(THREAD_ID);
    let item_id = ItemId::new(ITEM_ID);
    let rewind_id = RewindId::new(REWIND_ID);

    assert_golden(
        RequestBody::ThreadFork {
            thread_id: thread_id.clone(),
            item_id: item_id.clone(),
            title: None,
        },
        json!({
            "type": "thread_fork",
            "thread_id": THREAD_ID,
            "item_id": ITEM_ID,
        }),
    );
    assert_golden(
        RequestBody::ThreadFork {
            thread_id: thread_id.clone(),
            item_id: item_id.clone(),
            title: Some("Try another way".to_owned()),
        },
        json!({
            "type": "thread_fork",
            "thread_id": THREAD_ID,
            "item_id": ITEM_ID,
            "title": "Try another way",
        }),
    );
    assert_golden(
        RequestBody::ThreadRewind {
            thread_id: thread_id.clone(),
            target_item_id: item_id.clone(),
            mode: RewindMode::ConversationOnly,
        },
        json!({
            "type": "thread_rewind",
            "thread_id": THREAD_ID,
            "target_item_id": ITEM_ID,
            "mode": "conversation_only",
        }),
    );
    assert_golden(
        RequestBody::ThreadRewind {
            thread_id: thread_id.clone(),
            target_item_id: item_id.clone(),
            mode: RewindMode::FilesToo,
        },
        json!({
            "type": "thread_rewind",
            "thread_id": THREAD_ID,
            "target_item_id": ITEM_ID,
            "mode": "files_too",
        }),
    );
    assert_golden(
        RequestBody::ThreadRewindBefore {
            thread_id: thread_id.clone(),
            item_id: item_id.clone(),
            mode: RewindMode::FilesToo,
        },
        json!({
            "type": "thread_rewind_before",
            "thread_id": THREAD_ID,
            "item_id": ITEM_ID,
            "mode": "files_too",
        }),
    );
    assert_eq!(
        serde_json::from_value::<RequestBody>(json!({
            "type": "thread_rewind_before",
            "thread_id": THREAD_ID,
            "item_id": ITEM_ID,
        }))
        .unwrap(),
        RequestBody::ThreadRewindBefore {
            thread_id: thread_id.clone(),
            item_id: item_id.clone(),
            mode: RewindMode::ConversationOnly,
        }
    );
    // Omitting `mode` defaults to `conversation_only`.
    assert_eq!(
        serde_json::from_value::<RequestBody>(json!({
            "type": "thread_rewind",
            "thread_id": THREAD_ID,
            "target_item_id": ITEM_ID,
        }))
        .unwrap(),
        RequestBody::ThreadRewind {
            thread_id: thread_id.clone(),
            target_item_id: item_id.clone(),
            mode: RewindMode::ConversationOnly,
        }
    );
    let forked = Thread {
        id: ThreadId::new("01KCRT0000THREAD0000000002"),
        project_id: None,
        cwd: "/home/dev/stead".to_owned(),
        title: Some("Try another way".to_owned()),
        state: ThreadState::Idle,
        profile: "claude".to_owned(),
        model: Some("opus".to_owned()),
        effort: Some("high".to_owned()),
        model_options: BTreeMap::from([("fast".to_owned(), ModelOptionValue::Switch(true))]),
        access_level: AccessLevel::Supervised,
        plan_mode: true,
        parent: Some(Box::new(ThreadParent::Fork { thread_id, item_id })),
    };
    assert_golden(
        ResponseBody::ThreadForked {
            thread: Box::new(forked),
        },
        json!({
            "type": "thread_forked",
            "thread": {
                "id": "01KCRT0000THREAD0000000002",
                "cwd": "/home/dev/stead",
                "title": "Try another way",
                "state": "idle",
                "profile": "claude",
                "model": "opus",
                "effort": "high",
                "model_options": { "fast": true },
                "access_level": "supervised",
                "plan_mode": true,
                "parent": { "type": "fork", "thread_id": THREAD_ID, "item_id": ITEM_ID },
            }
        }),
    );
    assert_golden(
        ResponseBody::ThreadRewound { rewind_id },
        json!({ "type": "thread_rewound", "rewind_id": REWIND_ID }),
    );
}

#[test]
fn usage_limit_resume_requests_responses_and_state_match_the_wire() {
    let thread_id = ThreadId::new(THREAD_ID);
    let resume_at: Timestamp = "2026-12-28T15:00:00.000Z".parse().unwrap();

    assert_golden(
        RequestBody::ThreadResumeNow {
            thread_id: thread_id.clone(),
        },
        json!({ "type": "thread_resume_now", "thread_id": THREAD_ID }),
    );
    assert_golden(
        RequestBody::ThreadResumeAtReset { thread_id },
        json!({ "type": "thread_resume_at_reset", "thread_id": THREAD_ID }),
    );
    assert_golden(
        ResponseBody::ThreadResumed,
        json!({ "type": "thread_resumed" }),
    );
    assert_golden(
        ResponseBody::ThreadResumeScheduled { resume_at },
        json!({
            "type": "thread_resume_scheduled",
            "resume_at": "2026-12-28T15:00:00.000Z",
        }),
    );
    assert_golden(
        UsageLimitResume::Scheduled {
            resume_at,
            retry: 0,
        },
        json!({
            "type": "scheduled",
            "resume_at": "2026-12-28T15:00:00.000Z",
            "retry": 0,
        }),
    );
    assert_golden(
        UsageLimitResume::Scheduled {
            resume_at,
            retry: 2,
        },
        json!({
            "type": "scheduled",
            "resume_at": "2026-12-28T15:00:00.000Z",
            "retry": 2,
        }),
    );
    assert_golden(UsageLimitResume::Refused, json!({ "type": "refused" }));
}

#[test]
fn thread_diff_requests_responses_and_errors_match_the_wire() {
    let thread_id = ThreadId::new(THREAD_ID);
    let turn_id = TurnId::new(TURN_ID);

    let turn_diff = RequestBody::ThreadDiff {
        thread_id: thread_id.clone(),
        range: DiffRange::Turn {
            turn_id: turn_id.clone(),
        },
        ignore_whitespace: false,
    };
    assert!(!turn_diff.mutates());
    assert_golden(
        turn_diff,
        json!({
            "type": "thread_diff",
            "thread_id": THREAD_ID,
            "range": { "type": "turn", "turn_id": TURN_ID },
        }),
    );

    let whole_thread = RequestBody::ThreadDiff {
        thread_id: thread_id.clone(),
        range: DiffRange::Thread,
        ignore_whitespace: true,
    };
    assert!(!whole_thread.mutates());
    assert_golden(
        whole_thread,
        json!({
            "type": "thread_diff",
            "thread_id": THREAD_ID,
            "range": { "type": "thread" },
            "ignore_whitespace": true,
        }),
    );

    let uncommitted = RequestBody::ThreadDiff {
        thread_id: thread_id.clone(),
        range: DiffRange::Uncommitted,
        ignore_whitespace: false,
    };
    assert!(!uncommitted.mutates());
    assert_golden(
        uncommitted,
        json!({
            "type": "thread_diff",
            "thread_id": THREAD_ID,
            "range": { "type": "uncommitted" },
        }),
    );

    let branch_default = RequestBody::ThreadDiff {
        thread_id: thread_id.clone(),
        range: DiffRange::Branch { base: None },
        ignore_whitespace: false,
    };
    assert!(!branch_default.mutates());
    assert_golden(
        branch_default,
        json!({
            "type": "thread_diff",
            "thread_id": THREAD_ID,
            "range": { "type": "branch" },
        }),
    );

    let branch_explicit = RequestBody::ThreadDiff {
        thread_id,
        range: DiffRange::Branch {
            base: Some("origin/main".to_owned()),
        },
        ignore_whitespace: false,
    };
    assert_golden(
        branch_explicit,
        json!({
            "type": "thread_diff",
            "thread_id": THREAD_ID,
            "range": { "type": "branch", "base": "origin/main" },
        }),
    );

    assert_golden(
        ResponseBody::ThreadDiff {
            patch: String::new(),
            truncated: false,
            base_ref: None,
            labeled_turns: Vec::new(),
        },
        json!({
            "type": "thread_diff",
            "patch": "",
        }),
    );
    assert_golden(
        ResponseBody::ThreadDiff {
            patch: "diff --git a/a.txt b/a.txt\n".to_owned(),
            truncated: true,
            base_ref: Some("origin/main".to_owned()),
            labeled_turns: vec![
                DiffTurnLabel {
                    turn_id: turn_id.clone(),
                    kind: DiffTurnLabelKind::Pulled,
                },
                DiffTurnLabel {
                    turn_id: TurnId::new("01KCRT0000TURN000000000002"),
                    kind: DiffTurnLabelKind::Merged,
                },
                DiffTurnLabel {
                    turn_id: TurnId::new("01KCRT0000TURN000000000003"),
                    kind: DiffTurnLabelKind::PulledAndMerged,
                },
            ],
        },
        json!({
            "type": "thread_diff",
            "patch": "diff --git a/a.txt b/a.txt\n",
            "truncated": true,
            "base_ref": "origin/main",
            "labeled_turns": [
                { "turn_id": TURN_ID, "kind": "pulled" },
                { "turn_id": "01KCRT0000TURN000000000002", "kind": "merged" },
                { "turn_id": "01KCRT0000TURN000000000003", "kind": "pulled_and_merged" },
            ],
        }),
    );

    for (code, name) in [
        (ErrorCode::WorkspaceShared, "workspace_shared"),
        (ErrorCode::CheckpointUnavailable, "checkpoint_unavailable"),
        (ErrorCode::RewindFailed, "rewind_failed"),
        (ErrorCode::UnknownTurn, "unknown_turn"),
        (ErrorCode::DiffFailed, "diff_failed"),
    ] {
        assert_golden(code, json!(name));
    }
}

#[test]
fn thread_lifecycle_requests_and_responses_match_the_wire() {
    let thread_id = ThreadId::new(THREAD_ID);
    for (request, golden) in [
        (
            RequestBody::ThreadPin {
                thread_id: thread_id.clone(),
            },
            json!({ "type": "thread_pin", "thread_id": THREAD_ID }),
        ),
        (
            RequestBody::ThreadUnpin {
                thread_id: thread_id.clone(),
            },
            json!({ "type": "thread_unpin", "thread_id": THREAD_ID }),
        ),
        (
            RequestBody::ThreadArchive {
                thread_id: thread_id.clone(),
            },
            json!({ "type": "thread_archive", "thread_id": THREAD_ID }),
        ),
        (
            RequestBody::ThreadUnarchive {
                thread_id: thread_id.clone(),
            },
            json!({ "type": "thread_unarchive", "thread_id": THREAD_ID }),
        ),
        (
            RequestBody::ThreadDelete {
                thread_id: thread_id.clone(),
                remove_worktree: false,
            },
            json!({ "type": "thread_delete", "thread_id": THREAD_ID }),
        ),
        (
            RequestBody::ThreadDelete {
                thread_id: thread_id.clone(),
                remove_worktree: true,
            },
            json!({ "type": "thread_delete", "thread_id": THREAD_ID, "remove_worktree": true }),
        ),
        (
            RequestBody::ThreadSetDraft {
                thread_id: thread_id.clone(),
                text: Some("Next thought".to_owned()),
                attachments: None,
            },
            json!({ "type": "thread_set_draft", "thread_id": THREAD_ID, "text": "Next thought" }),
        ),
        (
            RequestBody::ThreadSetDraft {
                thread_id: thread_id.clone(),
                text: None,
                attachments: None,
            },
            json!({ "type": "thread_set_draft", "thread_id": THREAD_ID }),
        ),
        (
            RequestBody::ThreadRename {
                thread_id: thread_id.clone(),
                title: Some("Fix lifecycle".to_owned()),
            },
            json!({ "type": "thread_rename", "thread_id": THREAD_ID, "title": "Fix lifecycle" }),
        ),
        (
            RequestBody::ThreadRename {
                thread_id: thread_id.clone(),
                title: None,
            },
            json!({ "type": "thread_rename", "thread_id": THREAD_ID }),
        ),
        (
            RequestBody::ThreadRegenerateTitle { thread_id },
            json!({ "type": "thread_regenerate_title", "thread_id": THREAD_ID }),
        ),
    ] {
        assert!(request.mutates(), "{request:?}");
        assert_golden(request, golden);
    }
    for (response, name) in [
        (ResponseBody::ThreadPinned, "thread_pinned"),
        (ResponseBody::ThreadUnpinned, "thread_unpinned"),
        (ResponseBody::ThreadArchived, "thread_archived"),
        (ResponseBody::ThreadUnarchived, "thread_unarchived"),
        (ResponseBody::ThreadDeleted, "thread_deleted"),
        (ResponseBody::ThreadDraftSet, "thread_draft_set"),
        (ResponseBody::ThreadRenamed, "thread_renamed"),
        (
            ResponseBody::ThreadTitleRegenerateRequested,
            "thread_title_regenerate_requested",
        ),
    ] {
        assert_golden(response, json!({ "type": name }));
    }
    assert_golden(ErrorCode::NoMessages, json!("no_messages"));
}

#[test]
fn worktree_prune_request_and_response_match_the_wire() {
    let real = RequestBody::WorktreePrune { dry_run: false };
    assert!(real.mutates());
    assert_golden(real, json!({ "type": "worktree_prune" }));

    let dry = RequestBody::WorktreePrune { dry_run: true };
    assert!(dry.mutates());
    assert_golden(dry, json!({ "type": "worktree_prune", "dry_run": true }));

    assert_golden(
        ResponseBody::WorktreePruned {
            dry_run: false,
            removed: Vec::new(),
            kept: Vec::new(),
            pruned_pull_refs: Vec::new(),
        },
        json!({
            "type": "worktree_pruned",
            "removed": [],
            "kept": [],
            "pruned_pull_refs": [],
        }),
    );

    assert_golden(
        ResponseBody::WorktreePruned {
            dry_run: true,
            removed: vec![
                PrunedWorktree {
                    repo: "/code/stead".to_owned(),
                    path: "/data/worktrees/stead/stead-merged".to_owned(),
                    branch: Some("stead/merged".to_owned()),
                    branch_deleted: true,
                },
                PrunedWorktree {
                    repo: "/code/stead".to_owned(),
                    path: "/data/worktrees/stead/stead-archived".to_owned(),
                    branch: Some("stead/archived".to_owned()),
                    branch_deleted: false,
                },
            ],
            kept: vec![
                KeptWorktree {
                    repo: "/code/stead".to_owned(),
                    path: "/data/worktrees/stead/stead-dirty".to_owned(),
                    branch: Some("stead/dirty".to_owned()),
                    reason: WorktreeKeepReason::UncommittedChanges,
                    detail: "Worktree has uncommitted changes".to_owned(),
                },
                KeptWorktree {
                    repo: "/code/stead".to_owned(),
                    path: "/data/worktrees/stead/stead-bg".to_owned(),
                    branch: None,
                    reason: WorktreeKeepReason::BackgroundWork,
                    detail: "a Thread using the Worktree has Background work".to_owned(),
                },
            ],
            pruned_pull_refs: vec![PrunedPullRef {
                repo: "/code/stead".to_owned(),
                ref_name: "refs/stead/pulls/42".to_owned(),
                number: 42,
            }],
        },
        json!({
            "type": "worktree_pruned",
            "dry_run": true,
            "removed": [
                {
                    "repo": "/code/stead",
                    "path": "/data/worktrees/stead/stead-merged",
                    "branch": "stead/merged",
                    "branch_deleted": true,
                },
                {
                    "repo": "/code/stead",
                    "path": "/data/worktrees/stead/stead-archived",
                    "branch": "stead/archived",
                },
            ],
            "kept": [
                {
                    "repo": "/code/stead",
                    "path": "/data/worktrees/stead/stead-dirty",
                    "branch": "stead/dirty",
                    "reason": "uncommitted_changes",
                    "detail": "Worktree has uncommitted changes",
                },
                {
                    "repo": "/code/stead",
                    "path": "/data/worktrees/stead/stead-bg",
                    "reason": "background_work",
                    "detail": "a Thread using the Worktree has Background work",
                },
            ],
            "pruned_pull_refs": [
                {
                    "repo": "/code/stead",
                    "ref_name": "refs/stead/pulls/42",
                    "number": 42,
                },
            ],
        }),
    );

    for (reason, name) in [
        (WorktreeKeepReason::SetupInProgress, "setup_in_progress"),
        (WorktreeKeepReason::BackgroundWork, "background_work"),
        (WorktreeKeepReason::ThreadBusy, "thread_busy"),
        (
            WorktreeKeepReason::UncommittedChanges,
            "uncommitted_changes",
        ),
        (WorktreeKeepReason::UnpushedCommits, "unpushed_commits"),
        (WorktreeKeepReason::OpenPullRequest, "open_pull_request"),
        (WorktreeKeepReason::ActiveThreads, "active_threads"),
        (WorktreeKeepReason::ArchivedRecently, "archived_recently"),
        (WorktreeKeepReason::NoThreads, "no_threads"),
        (WorktreeKeepReason::InspectionFailed, "inspection_failed"),
        (WorktreeKeepReason::RemovalFailed, "removal_failed"),
    ] {
        assert_golden(reason, json!(name));
    }
}
