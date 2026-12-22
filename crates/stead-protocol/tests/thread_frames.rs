//! Golden JSON for the Thread requests: `thread_create`, `thread_list`, `thread_send` and
//! `thread_interrupt`, with their responses and errors.

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::fmt::Debug;
use stead_protocol::request::{ErrorCode, RequestBody, ResponseBody};
use stead_protocol::thread::{Thread, ThreadState};
use stead_protocol::thread_log::{ItemId, ThreadId};

const THREAD_ID: &str = "01KCRT0000THREAD0000000001";
const ITEM_ID: &str = "01KCRT00000000TEM000000001";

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
        },
        json!({ "type": "thread_create", "cwd": "/home/dev/stead", "title": "Fix the build" }),
    );
    assert_golden(
        RequestBody::ThreadCreate {
            cwd: "/home/dev/stead".to_owned(),
            title: None,
        },
        json!({ "type": "thread_create", "cwd": "/home/dev/stead" }),
    );
}

#[test]
fn thread_send_carries_the_text_and_thread_interrupt_only_the_thread() {
    assert_golden(
        RequestBody::ThreadSend {
            thread_id: ThreadId::new(THREAD_ID),
            text: "Hello".to_owned(),
        },
        json!({ "type": "thread_send", "thread_id": THREAD_ID, "text": "Hello" }),
    );
    assert_golden(
        RequestBody::ThreadInterrupt {
            thread_id: ThreadId::new(THREAD_ID),
        },
        json!({ "type": "thread_interrupt", "thread_id": THREAD_ID }),
    );
    assert_golden(RequestBody::ThreadList, json!({ "type": "thread_list" }));
}

#[test]
fn only_thread_list_is_a_plain_request() {
    let thread_id = ThreadId::new(THREAD_ID);
    assert!(!RequestBody::ThreadList.mutates());
    for body in [
        RequestBody::ThreadCreate {
            cwd: "/".to_owned(),
            title: None,
        },
        RequestBody::ThreadSend {
            thread_id: thread_id.clone(),
            text: "Hello".to_owned(),
        },
        RequestBody::ThreadInterrupt { thread_id },
    ] {
        assert!(body.mutates(), "{body:?}");
    }
}

#[test]
fn the_responses_carry_threads_and_the_message_that_was_accepted() {
    let titled = Thread {
        id: ThreadId::new(THREAD_ID),
        cwd: "/home/dev/stead".to_owned(),
        title: Some("Fix the build".to_owned()),
        state: ThreadState::Working,
        profile: "claude".to_owned(),
    };
    let titled_golden = json!({
        "id": THREAD_ID,
        "cwd": "/home/dev/stead",
        "title": "Fix the build",
        "state": "working",
        "profile": "claude",
    });
    let untitled = Thread {
        title: None,
        state: ThreadState::Idle,
        ..titled.clone()
    };
    let untitled_golden = json!({
        "id": THREAD_ID,
        "cwd": "/home/dev/stead",
        "state": "idle",
        "profile": "claude",
    });
    assert_golden(
        ResponseBody::ThreadCreated {
            thread: untitled.clone(),
        },
        json!({ "type": "thread_created", "thread": untitled_golden }),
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
        },
        json!({ "type": "thread_sent", "item_id": ITEM_ID }),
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
        (ErrorCode::InvalidCwd, "invalid_cwd"),
        (ErrorCode::InvalidTitle, "invalid_title"),
        (ErrorCode::InvalidMessage, "invalid_message"),
        (ErrorCode::ThreadNotWorking, "thread_not_working"),
    ] {
        assert_golden(code, json!(name));
    }
}
