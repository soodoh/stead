//! Fork, Rewind, "Edit from here" and Fresh session of a Thread's View against a fake Steady, and
//! the git status and pull request card that the View shows.

mod common;

use common::app_driver::{AppDriver, SteadTui, assert_app_snapshots};
use common::fake_steady::{ENVIRONMENT_ID, FakeSteady, a_thread};
use common::open_thread::{
    CWD, THREAD, asked, assert_hides, assert_shows, click_on, completed, control, create,
    is_snapshot, notice, patch, set_turn, started, text, type_text, user,
};
use ratatui::crossterm::event::KeyCode;
use serde_json::{Value, json};
use stead_client::ClientEvent;
use stead_protocol::environment_index::IndexRecord;
use stead_protocol::request::{
    ErrorCode, Outcome, RequestBody, RequestError, ResponseBody, RewindMode,
};
use stead_protocol::stream::{Cursor, Epoch};
use stead_protocol::thread::ThreadState;
use stead_protocol::thread_log::{ContentRef, Entry, ItemId, RewindId, ThreadId};

type Driver = AppDriver<SteadTui>;

const FORK: &str = "01KCRT00000000000000000002";
const PULL_REQUEST: &str = "https://github.com/soodoh/stead/pull/42";
const SHARED: &str = "cannot rewind files while another live Thread shares this workspace";

/// A log being written, in which each entry says which Turn it is in.
struct Log<'a> {
    steady: &'a FakeSteady,
    seq: u64,
}

impl Log<'_> {
    fn append(&mut self, turn: Option<&str>, bodies: impl IntoIterator<Item = Value>) {
        let entries: Vec<Entry> = bodies
            .into_iter()
            .map(|body| {
                self.seq += 1;
                serde_json::from_value(json!({
                    "seq": self.seq,
                    "timestamp": "2026-12-22T10:00:00.000Z",
                    "turn_id": turn,
                    "body": body,
                }))
                .unwrap()
            })
            .collect();
        self.steady
            .append_thread_log(&ThreadId::new(THREAD), entries);
    }

    /// A Turn that takes `message` and replies to it.
    fn turn(&mut self, number: u8, message: Value, reply: &str) {
        let turn = format!("01KCRT000000000000000TVRN{number}");
        let id = message["item"]["id"].as_str().unwrap().to_owned();
        self.append(None, [message]);
        self.append(Some(&turn), [set_turn(&id)]);
        let mut begun = started();
        begun["item"]["id"] = format!("started{number}").into();
        self.append(
            Some(&turn),
            [
                begun,
                text(&format!("a{number}"), "assistant_message", reply),
                completed(&format!("done{number}")),
            ],
        );
    }
}

/// A message with a stored file and one that Steady doesn't store.
fn message_with_files(id: &str, message: &str) -> Value {
    create(
        id,
        json!({
            "type": "user_message",
            "text": message,
            "attachments": [
                {
                    "type": "content",
                    "content_ref": "shot-ref",
                    "name": "shot.png",
                    "media_type": "image/png",
                    "size": 10,
                },
                { "type": "path", "path": "/tmp/notes.txt" },
            ],
        }),
    )
}

/// A Steady with the Thread, whose log has two finished Turns.
fn a_steady() -> FakeSteady {
    let steady = FakeSteady::new();
    let project = json!({ "path": CWD, "title": "stead" });
    steady.upsert_index_record("project", "stead", project);
    let thread = json!({
        "cwd": CWD,
        "title": "Fix the build",
        "profile": "claude",
        "project_id": "stead",
        "updated_at": "2026-12-24T11:00:00.000Z",
    });
    steady.upsert_index_record("thread", THREAD, thread);
    let mut log = Log {
        steady: &steady,
        seq: 0,
    };
    log.append(None, []);
    log.turn(1, user("u1", "Fix the build"), "The build is fixed.");
    log.turn(
        2,
        message_with_files("u2", "Now add tests"),
        "Tests are added.",
    );
    steady
}

fn accept_all(steady: &FakeSteady) {
    let origin = create(
        "origin",
        json!({ "type": "fork_origin", "parent_thread_id": THREAD, "parent_item_id": "a1" }),
    );
    let origin = serde_json::from_value(json!({
        "seq": 1,
        "timestamp": "2026-12-22T10:00:00.000Z",
        "turn_id": null,
        "body": origin,
    }));
    steady.append_thread_log(&ThreadId::new(FORK), [origin.unwrap()]);
    steady.respond_with(|body, _| {
        Some(Outcome::Result(match body {
            RequestBody::ThreadSetDraft { .. } => ResponseBody::ThreadDraftSet,
            RequestBody::ThreadSend { .. } => ResponseBody::ThreadSent {
                item_id: ItemId::new("sent"),
                queued: true,
            },
            RequestBody::ThreadFork { .. } => ResponseBody::ThreadForked {
                thread: Box::new(a_thread(FORK, CWD, Some("The fork"), ThreadState::Idle)),
            },
            RequestBody::ThreadRewind { .. } | RequestBody::ThreadRewindBefore { .. } => {
                ResponseBody::ThreadRewound {
                    rewind_id: RewindId::new("rewind"),
                }
            }
            RequestBody::ThreadFreshSession { .. } => ResponseBody::ThreadFreshSessionStarted,
            _ => return None,
        }))
    });
}

fn refuse(steady: &FakeSteady, code: ErrorCode, message: &'static str) {
    steady.respond_with(move |body, _| {
        let refused = match body {
            RequestBody::ThreadFork { .. } | RequestBody::ThreadFreshSession { .. } => true,
            RequestBody::ThreadRewind { mode, .. } => *mode == RewindMode::FilesToo,
            RequestBody::ThreadSetDraft { .. } => {
                return Some(Outcome::Result(ResponseBody::ThreadDraftSet));
            }
            _ => false,
        };
        refused.then(|| {
            Outcome::Error(RequestError {
                code,
                message: message.to_owned(),
                details: None,
            })
        })
    });
}

fn open(steady: &FakeSteady) -> Driver {
    let mut driver = AppDriver::new(SteadTui::new(CWD), steady.client());
    driver.wait_for(is_snapshot);
    driver.tick_at(0);
    driver
}

fn thread_id() -> ThreadId {
    ThreadId::new(THREAD)
}

fn fork_at(item: &str) -> RequestBody {
    RequestBody::ThreadFork {
        thread_id: thread_id(),
        item_id: ItemId::new(item),
        title: None,
    }
}

fn rewind_to(item: &str, mode: RewindMode) -> RequestBody {
    RequestBody::ThreadRewind {
        thread_id: thread_id(),
        target_item_id: ItemId::new(item),
        mode,
    }
}

fn rewind_before(item: &str, mode: RewindMode) -> RequestBody {
    RequestBody::ThreadRewindBefore {
        thread_id: thread_id(),
        item_id: ItemId::new(item),
        mode,
    }
}

fn fresh_session() -> RequestBody {
    RequestBody::ThreadFreshSession {
        thread_id: thread_id(),
        on_background_work: None,
    }
}

/// What Steady was asked to do to a Thread's log.
fn lifecycle(steady: &FakeSteady) -> Vec<RequestBody> {
    let mut asked = asked(steady);
    asked.retain(|body| {
        matches!(
            body,
            RequestBody::ThreadFork { .. }
                | RequestBody::ThreadRewind { .. }
                | RequestBody::ThreadRewindBefore { .. }
                | RequestBody::ThreadFreshSession { .. }
        )
    });
    asked
}

/// Waits for Steady's answer to a request that asks something of the Thread's log.
fn answered(driver: &mut Driver) {
    driver.wait_for(|event| {
        matches!(
            event,
            ClientEvent::Response {
                outcome: Outcome::Error(_)
                    | Outcome::Result(
                        ResponseBody::ThreadForked { .. }
                            | ResponseBody::ThreadRewound { .. }
                            | ResponseBody::ThreadFreshSessionStarted
                    ),
                ..
            }
        ) && !common::is_view_response(event)
    });
}

#[test]
fn f_forks_from_the_item_under_the_cursor_and_opens_the_fork() {
    let steady = a_steady();
    accept_all(&steady);
    let mut driver = open(&steady);
    click_on(&mut driver, "The build is fixed.");
    driver.key(KeyCode::Char('f'));
    answered(&mut driver);
    assert_eq!(lifecycle(&steady), [fork_at("a1")]);
    driver.wait_for(is_snapshot);
    assert_shows(&driver, "Forked from Fix the build");
    assert_app_snapshots!(driver, "forked");
}

#[test]
fn slash_fork_forks_from_the_last_completed_reply() {
    let steady = a_steady();
    accept_all(&steady);
    let mut driver = open(&steady);
    // Wherever the cursor is.
    click_on(&mut driver, "The build is fixed.");
    driver.key(KeyCode::Char('i'));
    type_text(&mut driver, "/fork");
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Enter);
    answered(&mut driver);
    assert_eq!(lifecycle(&steady), [fork_at("a2")]);
}

#[test]
fn slash_fork_stays_in_the_composer_when_it_is_refused() {
    let steady = a_steady();
    refuse(&steady, ErrorCode::WorktreeFailed, "the Worktree is gone");
    let mut driver = open(&steady);
    type_text(&mut driver, "/fork");
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Enter);
    answered(&mut driver);
    assert_shows(&driver, "the Worktree is gone");
    assert_shows(&driver, "fork");
}

#[test]
fn r_asks_what_to_rewind_and_keeps_the_item_under_the_cursor() {
    let steady = a_steady();
    accept_all(&steady);
    let mut driver = open(&steady);
    click_on(&mut driver, "The build is fixed.");
    driver.key(KeyCode::Char('r'));
    assert_shows(&driver, "Conversation only");
    assert_shows(&driver, "Files too");
    assert_eq!(lifecycle(&steady), []);
    assert_app_snapshots!(driver, "rewind");
    driver.key(KeyCode::Enter);
    answered(&mut driver);
    assert_eq!(
        lifecycle(&steady),
        [rewind_to("a1", RewindMode::ConversationOnly)]
    );
    assert_hides(&driver, "Files too");
}

#[test]
fn a_shared_worktree_refusal_is_shown_and_the_conversation_can_still_be_rewound() {
    let steady = a_steady();
    refuse(&steady, ErrorCode::WorkspaceShared, SHARED);
    let mut driver = open(&steady);
    click_on(&mut driver, "The build is fixed.");
    driver.key(KeyCode::Char('r'));
    driver.key(KeyCode::Char('j'));
    driver.key(KeyCode::Enter);
    answered(&mut driver);
    assert_eq!(lifecycle(&steady), [rewind_to("a1", RewindMode::FilesToo)]);
    assert_shows(&driver, "another live Thread shares");
    assert_shows(&driver, "Conversation only");
    assert_app_snapshots!(driver, "rewind_refused");
    driver.key(KeyCode::Esc);
    assert_hides(&driver, "Conversation only");
}

#[test]
fn the_command_palette_rewinds_to_an_item_that_is_picked_first() {
    let steady = a_steady();
    accept_all(&steady);
    let mut driver = open(&steady);
    let rewind = |driver: &mut Driver| {
        click_on(driver, "Command Palette");
        type_text(driver, ">rewind");
        driver.key(KeyCode::Enter);
    };
    // From the composer, no item is picked yet.
    rewind(&mut driver);
    assert_hides(&driver, "Files too");
    assert_shows(&driver, "press r");
    click_on(&mut driver, "The build is fixed.");
    rewind(&mut driver);
    assert_shows(&driver, "Files too");
}

#[test]
fn slash_clear_requests_a_fresh_session() {
    let steady = a_steady();
    accept_all(&steady);
    let mut driver = open(&steady);
    type_text(&mut driver, "/clear");
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Enter);
    answered(&mut driver);
    assert_eq!(lifecycle(&steady), [fresh_session()]);
    let mut log = Log {
        steady: &steady,
        seq: 10,
    };
    log.append(None, [create("fresh", json!({ "type": "fresh_session" }))]);
    driver.wait_for(|event| matches!(event, ClientEvent::ThreadLogEntry { .. }));
    assert_shows(&driver, "Fresh session");
    assert_app_snapshots!(driver, "fresh_session");
}

#[test]
fn edit_from_here_rewinds_to_before_the_message_and_puts_it_back() {
    let steady = a_steady();
    accept_all(&steady);
    let mut driver = open(&steady);
    click_on(&mut driver, "Now add tests");
    driver.key(KeyCode::Char('e'));
    assert_shows(&driver, "Conversation only");
    assert_shows(&driver, "Files too");
    assert_hides(&driver, "Replaces");
    assert_app_snapshots!(driver, "edit_from_here_asks");
    driver.key(KeyCode::Enter);
    answered(&mut driver);
    assert_eq!(
        lifecycle(&steady),
        [rewind_before("u2", RewindMode::ConversationOnly)]
    );
    assert_shows(&driver, "attached: shot.png ━");
    assert_shows(&driver, "1 attachment not put back");
    assert_app_snapshots!(driver, "edit_from_here");
    // The Draft keeps the files.
    let saved = RequestBody::ThreadSetDraft {
        thread_id: thread_id(),
        text: Some("Now add tests".to_owned()),
        attachments: Some(vec![ContentRef::new("shot-ref")]),
    };
    driver.tick_at(1_000);
    steady.wait_for_request(|body| *body == saved);
    driver.key(KeyCode::Enter);
    let sent = RequestBody::ThreadSend {
        thread_id: thread_id(),
        text: "Now add tests".to_owned(),
        follow_up: None,
        attachments: vec![ContentRef::new("shot-ref")],
    };
    steady.wait_for_request(|body| *body == sent);
    driver.wait_for_response();
    assert_hides(&driver, "shot.png ━");
}

#[test]
fn edit_from_here_can_rewind_the_files_too() {
    let steady = a_steady();
    accept_all(&steady);
    let mut driver = open(&steady);
    click_on(&mut driver, "Now add tests");
    driver.key(KeyCode::Char('e'));
    click_on(&mut driver, "Files too");
    answered(&mut driver);
    assert_eq!(
        lifecycle(&steady),
        [rewind_before("u2", RewindMode::FilesToo)]
    );
}

#[test]
fn edit_from_here_asks_before_it_replaces_what_is_in_the_composer() {
    let steady = a_steady();
    accept_all(&steady);
    let mut driver = open(&steady);
    type_text(&mut driver, "half a thought");
    click_on(&mut driver, "Now add tests");
    driver.key(KeyCode::Char('e'));
    assert_shows(&driver, "Replaces what is in the composer");
    driver.key(KeyCode::Esc);
    assert_shows(&driver, "half a thought");
    assert_eq!(lifecycle(&steady), []);
    driver.key(KeyCode::Char('e'));
    driver.key(KeyCode::Enter);
    answered(&mut driver);
    assert_hides(&driver, "half a thought");
}

#[test]
fn what_is_written_while_the_rewind_is_on_its_way_stays() {
    let steady = a_steady();
    accept_all(&steady);
    let mut driver = open(&steady);
    click_on(&mut driver, "Now add tests");
    driver.key(KeyCode::Char('e'));
    driver.key(KeyCode::Enter);
    driver.key(KeyCode::Char('i'));
    type_text(&mut driver, "meanwhile");
    answered(&mut driver);
    assert_shows(&driver, "› Now add tests");
    assert_shows(&driver, "meanwhile");
}

/// The record of the Thread with this Draft.
fn drafted(text: Option<&str>, files: &[&str]) -> Value {
    let files: Vec<_> = files
        .iter()
        .map(|name| {
            json!({
                "content_ref": format!("{name}-ref"),
                "name": name,
                "media_type": "image/png",
                "size": 10,
            })
        })
        .collect();
    json!({
        "cwd": CWD,
        "title": "Fix the build",
        "profile": "claude",
        "project_id": "stead",
        "draft": text,
        "draft_attachments": files,
        "updated_at": "2026-12-24T11:00:00.000Z",
    })
}

fn set_draft(text: Option<&str>, files: Option<&[&str]>) -> RequestBody {
    RequestBody::ThreadSetDraft {
        thread_id: thread_id(),
        text: text.map(str::to_owned),
        attachments: files.map(|files| files.iter().copied().map(ContentRef::new).collect()),
    }
}

#[test]
fn the_files_of_a_draft_show_and_are_dropped_after_its_text() {
    let steady = a_steady();
    accept_all(&steady);
    steady.upsert_index_record("thread", THREAD, drafted(Some("look"), &["a.png"]));
    let mut driver = open(&steady);
    assert_shows(&driver, "a.png ━");
    // Another Device adds one.
    let both = drafted(Some("look"), &["a.png", "b.png"]);
    steady.upsert_index_record("thread", THREAD, both);
    driver.wait_for(|event| matches!(event, ClientEvent::EnvironmentIndexChange { .. }));
    assert_shows(&driver, "a.png, b.png ━");
    // The first press leaves INSERT, the next clears the text, and the one after that the files.
    driver.key(control('c'));
    driver.key(control('c'));
    assert_shows(&driver, "a.png, b.png ━");
    driver.tick_at(1_000);
    let kept = set_draft(None, Some(&["a.png-ref", "b.png-ref"]));
    steady.wait_for_request(|body| *body == kept);
    driver.key(control('c'));
    assert_hides(&driver, "a.png");
    driver.tick_at(2_000);
    let dropped = set_draft(None, Some(&[]));
    steady.wait_for_request(|body| *body == dropped);
}

#[test]
fn the_files_of_a_refused_message_go_back_into_the_composer() {
    let steady = a_steady();
    steady.upsert_index_record("thread", THREAD, drafted(Some("look"), &["a.png"]));
    steady.respond_with(|body, _| {
        let refused = matches!(body, RequestBody::ThreadSend { .. });
        refused.then(|| {
            Outcome::Error(RequestError {
                code: ErrorCode::UnknownAttachment,
                message: "that file is gone".to_owned(),
                details: None,
            })
        })
    });
    accept_all(&steady);
    let mut driver = open(&steady);
    driver.key(KeyCode::Enter);
    driver.wait_for(|event| {
        matches!(
            event,
            ClientEvent::Response {
                outcome: Outcome::Error(_),
                ..
            }
        ) && !common::is_view_response(event)
    });
    assert_shows(&driver, "that file is gone");
    assert_shows(&driver, "a.png ━");
    assert_shows(&driver, "› look");
}

#[test]
fn slash_fork_counts_a_reply_that_a_rewind_kept_without_the_end_of_its_turn() {
    let steady = a_steady();
    accept_all(&steady);
    let mut log = Log {
        steady: &steady,
        seq: 10,
    };
    let rewound = json!({ "type": "mark_rewound", "rewind_id": "r" });
    log.append(None, [patch("done2", rewound)]);
    let mut driver = open(&steady);
    type_text(&mut driver, "/fork");
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Enter);
    answered(&mut driver);
    assert_eq!(lifecycle(&steady), [fork_at("a2")]);
}

#[test]
fn what_another_device_did_to_the_files_holds_after_connecting_again() {
    let steady = a_steady();
    accept_all(&steady);
    let mut driver = open(&steady);
    click_on(&mut driver, "Now add tests");
    driver.key(KeyCode::Char('e'));
    driver.key(KeyCode::Enter);
    answered(&mut driver);
    assert_shows(&driver, "shot.png ━");
    // Steady saves it, and the connection is lost before the record of that comes.
    driver.tick_at(1_000);
    driver.wait_for(|event| {
        matches!(
            event,
            ClientEvent::Response {
                outcome: Outcome::Result(ResponseBody::ThreadDraftSet),
                ..
            }
        )
    });
    driver.client_event(ClientEvent::Disconnected);
    let environment_id = ENVIRONMENT_ID.parse().unwrap();
    driver.client_event(ClientEvent::Connected { environment_id });
    // Meanwhile another Device has taken the file out.
    let record = |kind: &str, key: &str, value| IndexRecord {
        kind: kind.to_owned(),
        key: key.to_owned(),
        value,
    };
    let records = [
        record("project", "stead", json!({ "path": CWD })),
        record("thread", THREAD, drafted(Some("Now add tests"), &[])),
    ];
    driver.client_event(ClientEvent::EnvironmentIndexSnapshot {
        subscription_id: 1,
        cursor: Cursor {
            epoch: Epoch("01KCRT0000EP0CH00000000001".parse().unwrap()),
            seq: 100,
        },
        records: records.into_iter().collect(),
    });
    assert_hides(&driver, "shot.png ━");
}

#[test]
fn edit_from_here_is_for_the_owners_messages() {
    let steady = a_steady();
    accept_all(&steady);
    let mut driver = open(&steady);
    click_on(&mut driver, "The build is fixed.");
    driver.key(KeyCode::Char('e'));
    assert_shows(&driver, "your own messages");
    assert_hides(&driver, "Files too");
}

#[test]
fn edit_from_here_works_on_the_first_message() {
    let steady = a_steady();
    accept_all(&steady);
    let mut driver = open(&steady);
    click_on(&mut driver, "Fix the build │");
    driver.key(KeyCode::Char('e'));
    driver.key(KeyCode::Enter);
    answered(&mut driver);
    assert_eq!(
        lifecycle(&steady),
        [rewind_before("u1", RewindMode::ConversationOnly)]
    );
    assert_shows(&driver, "› Fix the build");
}

/// Loads pages of older items until Steady has answered a Fork.
fn fork_through_older_items(driver: &mut Driver) {
    type_text(driver, "/fork");
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Enter);
    answered(driver);
}

#[test]
fn slash_fork_looks_for_a_completed_reply_in_older_items() {
    let steady = a_steady();
    accept_all(&steady);
    let mut log = Log {
        steady: &steady,
        seq: 10,
    };
    // A Turn that runs still, and fills all that a Thread opens with.
    let turn = "01KCRT000000000000000TVRN3";
    log.append(None, [user("u3", "Keep going")]);
    let mut begun = started();
    begun["item"]["id"] = "started3".into();
    log.append(Some(turn), [set_turn("u3"), begun]);
    let notices = (0..250).map(|at| notice(&format!("n{at}"), "info", "step"));
    log.append(Some(turn), notices);
    let mut driver = open(&steady);
    assert_hides(&driver, "Tests are added.");
    fork_through_older_items(&mut driver);
    assert_eq!(lifecycle(&steady), [fork_at("a2")]);
}

#[test]
fn slash_fork_says_there_is_no_reply_once_all_items_are_loaded() {
    let steady = a_steady();
    accept_all(&steady);
    let mut log = Log {
        steady: &steady,
        seq: 10,
    };
    let rewound = |id| patch(id, json!({ "type": "mark_rewound", "rewind_id": "r" }));
    log.append(None, [rewound("a1"), rewound("a2")]);
    let notices = (0..250).map(|at| notice(&format!("n{at}"), "info", "step"));
    log.append(None, notices);
    let mut driver = open(&steady);
    type_text(&mut driver, "/fork");
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "Loading earlier replies");
    driver.wait_for(|event| matches!(event, ClientEvent::ThreadLogPage { .. }));
    assert_shows(&driver, "no completed reply");
    assert_shows(&driver, "fork");
    assert_eq!(lifecycle(&steady), []);
}

/// Puts the Thread's git status and its pull request in the index.
fn with_pull_request(steady: &FakeSteady) {
    let status = json!({
        "branch": "t3/issue-238",
        "dirty_count": 3,
        "ahead": 2,
        "behind": 1,
        "pull_request": { "number": 42, "state": "open" },
    });
    steady.upsert_index_record("git_status", THREAD, status);
    let links = json!({
        "pull_requests": [{
            "url": PULL_REQUEST,
            "repository": "soodoh/stead",
            "number": 42,
            "owned": true,
            "title": "Fork and Rewind",
            "state": "open",
            "failing_checks": ["lint", "test"],
            "review_decision": "changes_requested",
            "mergeability": "conflicting",
        }],
    });
    steady.upsert_index_record("thread_links", THREAD, links);
}

#[test]
fn the_header_and_the_card_show_the_git_status_and_the_pull_request() {
    let steady = a_steady();
    with_pull_request(&steady);
    accept_all(&steady);
    let mut driver = open(&steady);
    assert_shows(&driver, "t3/issue-238 ●3 ↑2 ↓1 #42");
    assert_shows(&driver, "Pull request #42");
    assert_shows(&driver, "Fork and Rewind");
    assert_shows(&driver, "2 checks fail: lint, test");
    assert_shows(&driver, "Changes requested");
    assert_shows(&driver, "Conflicts");
    let links = driver.links();
    for shown in ["#42", "Fork and Rewind", PULL_REQUEST] {
        assert!(
            links.contains(&(shown.to_owned(), PULL_REQUEST.to_owned())),
            "{shown} in {links:?}"
        );
    }
    assert_app_snapshots!(driver, "pull_request");
}

#[test]
fn enter_on_the_pull_request_card_opens_its_address() {
    let steady = a_steady();
    with_pull_request(&steady);
    accept_all(&steady);
    let mut driver = open(&steady);
    click_on(&mut driver, "2 checks fail");
    driver.key(KeyCode::Enter);
    assert_eq!(driver.opened(), [PULL_REQUEST]);
    // And from the last reply, it is one step down.
    driver.key(KeyCode::Char('G'));
    driver.key(KeyCode::Char('j'));
    driver.key(KeyCode::Char('j'));
    driver.key(KeyCode::Enter);
    assert_eq!(driver.opened(), [PULL_REQUEST, PULL_REQUEST]);
}

#[test]
fn further_pull_requests_take_a_line_each_and_the_badge_names_the_owned_one() {
    let steady = a_steady();
    with_pull_request(&steady);
    let other = "https://github.com/soodoh/lib/pull/42";
    let links = json!({
        "pull_requests": [
            {
                "url": other,
                "repository": "soodoh/lib",
                "number": 42,
                "owned": false,
                "title": "The library's",
                "state": "merged",
            },
            {
                "url": PULL_REQUEST,
                "repository": "soodoh/stead",
                "number": 42,
                "owned": true,
                "title": "Fork and Rewind",
                "state": "open",
            },
        ],
    });
    steady.upsert_index_record("thread_links", THREAD, links);
    accept_all(&steady);
    let mut driver = open(&steady);
    assert_shows(&driver, "#42 The library's · merged");
    assert_shows(&driver, "Pull request #42");
    assert_hides(&driver, "soodoh/lib ");
    let badge = driver.links().into_iter().find(|(shown, _)| shown == "#42");
    assert_eq!(badge, Some(("#42".to_owned(), PULL_REQUEST.to_owned())));
    click_on(&mut driver, "The library's");
    driver.key(KeyCode::Char('f'));
    assert_shows(&driver, "a pull request's card");
    driver.key(KeyCode::Enter);
    assert_eq!(driver.opened(), [other]);
}

#[test]
fn a_detached_head_without_an_upstream_shows_as_such() {
    let steady = a_steady();
    steady.upsert_index_record("git_status", THREAD, json!({ "dirty_count": 0 }));
    accept_all(&steady);
    let driver = open(&steady);
    assert_shows(&driver, "detached");
    assert_hides(&driver, "↑");
    assert_hides(&driver, "●3");
    assert_hides(&driver, "Pull request #");
}

fn focus_sidebar(driver: &mut Driver) {
    // Esc -> NORMAL, Esc -> Conversation, C-w w -> Sidebar.
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Esc);
    driver.key(ratatui::crossterm::event::KeyEvent::new(
        KeyCode::Char('w'),
        ratatui::crossterm::event::KeyModifiers::CONTROL,
    ));
    driver.key(KeyCode::Char('w'));
}

fn alt(key: char) -> ratatui::crossterm::event::KeyEvent {
    ratatui::crossterm::event::KeyEvent::new(
        KeyCode::Char(key),
        ratatui::crossterm::event::KeyModifiers::ALT,
    )
}

fn answer_thread_actions(steady: &FakeSteady) {
    steady.respond_with(|body, _| {
        Some(Outcome::Result(match body {
            RequestBody::ViewActivity { .. } => ResponseBody::ViewActivityNoted,
            RequestBody::ViewClose { .. } => ResponseBody::ViewClosed,
            RequestBody::ThreadSetDraft { .. } => ResponseBody::ThreadDraftSet,
            RequestBody::ThreadPin { .. } => ResponseBody::ThreadPinned,
            RequestBody::ThreadUnpin { .. } => ResponseBody::ThreadUnpinned,
            RequestBody::ThreadRename { .. } => ResponseBody::ThreadRenamed,
            RequestBody::ThreadRegenerateTitle { .. } => {
                ResponseBody::ThreadTitleRegenerateRequested
            }
            RequestBody::ThreadArchive { .. } => ResponseBody::ThreadArchived,
            RequestBody::ThreadUnarchive { .. } => ResponseBody::ThreadUnarchived,
            RequestBody::ThreadDelete { .. } => ResponseBody::ThreadDeleted,
            _ => return None,
        }))
    });
}

fn wait_result(driver: &mut Driver, expected: ResponseBody) {
    driver.wait_for(|event| {
        matches!(event, ClientEvent::Response { outcome: Outcome::Result(body), .. } if *body == expected)
    });
}

#[test]
fn sidebar_thread_actions_pin_rename_regenerate_archive_and_copy_id() {
    let steady = a_steady();
    answer_thread_actions(&steady);
    let mut driver = open(&steady);

    focus_sidebar(&mut driver);
    // The open Thread row is already selected when the sidebar gains focus.

    // Pin.
    driver.key(KeyCode::Char('p'));
    steady.wait_for_request(|body| {
        *body
            == RequestBody::ThreadPin {
                thread_id: thread_id(),
            }
    });
    wait_result(&mut driver, ResponseBody::ThreadPinned);
    assert_shows(&driver, "Pinned the Thread");

    // Simulate Steady publishing pinned: true, then unpin.
    steady.upsert_index_record(
        "thread",
        THREAD,
        json!({
            "cwd": CWD,
            "title": "Fix the build",
            "profile": "claude",
            "project_id": "stead",
            "pinned": true,
            "updated_at": "2026-12-24T11:00:00.000Z",
        }),
    );
    driver.wait_for(|event| matches!(event, ClientEvent::EnvironmentIndexChange { .. }));
    driver.key(KeyCode::Char('p'));
    steady.wait_for_request(|body| {
        *body
            == RequestBody::ThreadUnpin {
                thread_id: thread_id(),
            }
    });
    wait_result(&mut driver, ResponseBody::ThreadUnpinned);
    assert_shows(&driver, "Unpinned the Thread");

    // Rename.
    driver.key(KeyCode::Char('r'));
    assert_shows(&driver, "Rename the Thread");
    driver.key(KeyCode::Char('!'));
    driver.key(KeyCode::Enter);
    steady.wait_for_request(|body| {
        *body
            == RequestBody::ThreadRename {
                thread_id: thread_id(),
                title: Some("Fix the build!".to_owned()),
            }
    });
    wait_result(&mut driver, ResponseBody::ThreadRenamed);
    assert_shows(&driver, "Renamed the Thread");

    // Regenerate title.
    driver.key(KeyCode::Char('R'));
    steady.wait_for_request(|body| {
        *body
            == RequestBody::ThreadRegenerateTitle {
                thread_id: thread_id(),
            }
    });
    wait_result(&mut driver, ResponseBody::ThreadTitleRegenerateRequested);
    assert_shows(&driver, "Regenerating the Thread title");

    // Copy id from sidebar.
    driver.key(KeyCode::Char('Y'));
    assert_eq!(driver.copied(), [THREAD]);
    assert_shows(&driver, "Copied the Thread id");
}

#[test]
fn close_thread_dialog_warns_and_delete_always_confirms_with_worktree_prompt() {
    let steady = a_steady();
    let wt_cwd = "/work/stead-wt-1";
    steady.upsert_index_record(
        "thread",
        THREAD,
        json!({
            "cwd": wt_cwd,
            "title": "Fix the build",
            "profile": "claude",
            "project_id": "stead",
            "state": "working",
            "background_work": {
                "type": "reported",
                "entries": [
                    { "id": "bg1", "kind": "command", "description": "cargo watch" },
                    { "id": "bg2", "kind": "subagent", "description": "research" },
                ],
            },
            "updated_at": "2026-12-24T11:00:00.000Z",
        }),
    );
    steady.upsert_index_record(
        "terminal",
        "trm_1",
        json!({
            "kind": "shell",
            "state": { "type": "running" },
            "cwd": wt_cwd,
            "foreground_program": { "name": "vim", "is_shell": false },
            "attachable": true,
        }),
    );
    steady.upsert_index_record(
        "open_items",
        "stead",
        json!({
            "layouts": {
                THREAD: {
                    "version": 1,
                    "revision": 1,
                    "conversation_pane": { "terminal": "trm_1", "visible": true },
                    "tabs": [],
                }
            }
        }),
    );
    answer_thread_actions(&steady);
    // Append an unfinished Turn so sidebar, status bar, and dialogs agree a Turn is running.
    let mut log = Log {
        steady: &steady,
        seq: 10,
    };
    let mut begun = started();
    begun["item"]["id"] = "started3".into();
    log.append(None, [user("u3", "Run checks")]);
    log.append(Some("01KCRT000000000000000TVRN3"), [set_turn("u3"), begun]);
    let mut driver = open(&steady);
    driver.save_config("confirm_destructive = false\n");

    // A-x on the conversation Pane opens the close dialog with Archive preselected over Delete
    // and warns about the Turn, the Background work and the Terminal program.
    driver.key(alt('x'));
    assert_shows(&driver, "Close the Thread?");
    assert_shows(&driver, "› Archive");
    assert_shows(&driver, "  Delete");
    assert_shows(&driver, "A Turn is running.");
    assert_shows(&driver, "Background work that will stop:");
    assert_shows(&driver, "Command   cargo watch");
    assert_shows(&driver, "Subagent  research");
    assert_shows(&driver, "1 Terminal program is running.");
    assert_shows(&driver, "Working");
    assert_app_snapshots!(driver, "close_thread_dialog");

    // Moving to Delete and pressing Enter always opens the second confirmation even when
    // confirm_destructive = false, and prompts whether to remove the unused Worktree.
    driver.key(KeyCode::Char('j'));
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "Delete the Thread permanently?");
    assert_shows(&driver, "[ ] Remove unused Worktree");
    assert_app_snapshots!(driver, "delete_thread_confirm");

    // Toggle Worktree removal on and confirm deletion.
    driver.key(KeyCode::Char(' '));
    assert_shows(&driver, "[x] Remove unused Worktree");
    driver.key(KeyCode::Enter);
    steady.wait_for_request(|body| {
        *body
            == RequestBody::ThreadDelete {
                thread_id: thread_id(),
                remove_worktree: true,
            }
    });
}

#[test]
fn confirm_destructive_controls_plain_archive_confirmation() {
    let steady = a_steady();
    steady.upsert_index_record(
        "thread",
        THREAD,
        json!({
            "cwd": CWD,
            "title": "Fix the build",
            "profile": "claude",
            "project_id": "stead",
            "state": "working",
            "updated_at": "2026-12-24T11:00:00.000Z",
        }),
    );
    answer_thread_actions(&steady);
    // Append an unfinished Turn so the open Thread's log agrees with `state: "working"`.
    let mut log = Log {
        steady: &steady,
        seq: 10,
    };
    let mut begun = started();
    begun["item"]["id"] = "started3".into();
    log.append(None, [user("u3", "Run checks")]);
    log.append(Some("01KCRT000000000000000TVRN3"), [set_turn("u3"), begun]);
    let mut driver = open(&steady);

    focus_sidebar(&mut driver);
    // With confirm_destructive = true (default), `a` asks before archiving a running Thread.
    driver.key(KeyCode::Char('a'));
    assert_shows(&driver, "Archive the Thread?");
    assert_shows(&driver, "A Turn is running.");
    driver.key(KeyCode::Esc);

    // With confirm_destructive = false, `a` archives directly without plain confirmation.
    driver.save_config("confirm_destructive = false\n");
    driver.key(KeyCode::Char('a'));
    steady.wait_for_request(|body| {
        *body
            == RequestBody::ThreadArchive {
                thread_id: thread_id(),
            }
    });
}

#[test]
fn shared_worktree_is_not_offered_for_removal_on_delete() {
    let steady = a_steady();
    let wt_cwd = "/work/stead-shared-wt";
    steady.upsert_index_record(
        "thread",
        THREAD,
        json!({
            "cwd": wt_cwd,
            "title": "First in wt",
            "profile": "claude",
            "project_id": "stead",
            "updated_at": "2026-12-24T11:00:00.000Z",
        }),
    );
    steady.upsert_index_record(
        "thread",
        "second",
        json!({
            "cwd": wt_cwd,
            "title": "Second in wt",
            "profile": "claude",
            "project_id": "stead",
            "updated_at": "2026-12-24T10:00:00.000Z",
        }),
    );
    answer_thread_actions(&steady);
    let mut driver = open(&steady);
    driver.key(alt('x'));
    driver.key(KeyCode::Char('d'));
    assert_shows(&driver, "Delete the Thread permanently?");
    assert_hides(&driver, "Remove unused Worktree");
    driver.key(KeyCode::Enter);
    steady.wait_for_request(|body| {
        *body
            == RequestBody::ThreadDelete {
                thread_id: thread_id(),
                remove_worktree: false,
            }
    });
}

#[test]
fn archiving_last_active_thread_navigates_to_all_projects() {
    let steady = a_steady();
    steady.upsert_index_record(
        "project",
        "blog",
        json!({ "path": "/work/blog", "title": "blog" }),
    );
    steady.upsert_index_record(
        "thread",
        "other",
        json!({
            "cwd": "/work/blog",
            "title": "Write post",
            "profile": "claude",
            "project_id": "blog",
            "updated_at": "2026-12-24T10:00:00.000Z",
        }),
    );
    answer_thread_actions(&steady);
    let mut driver = open(&steady);
    assert_shows(&driver, "stead ▾");

    focus_sidebar(&mut driver);
    driver.key(KeyCode::Char('D'));
    assert_shows(&driver, "Close the Thread?");
    driver.key(KeyCode::Enter);
    steady.wait_for_request(|body| {
        *body
            == RequestBody::ThreadArchive {
                thread_id: thread_id(),
            }
    });
    driver.wait_for(|event| {
        matches!(
            event,
            ClientEvent::Response {
                outcome: Outcome::Result(ResponseBody::ThreadArchived),
                ..
            }
        )
    });
    assert_shows(&driver, "All Projects ▾");
    assert_shows(&driver, "Write post");
    assert_eq!(
        driver.app().remembered().last_project,
        Some(stead_cli::config::ProjectKey::All)
    );
}

#[test]
fn new_thread_chips_workspace_switch_profile_and_model_list() {
    use stead_protocol::harness::{HarnessBinary, HarnessInfo, HarnessProfileInfo, ModelInfo};
    use stead_protocol::thread::{ThreadOptions, WorkspaceStrategy};

    let steady = FakeSteady::new();
    steady.upsert_index_record("project", "stead", json!({ "path": CWD, "title": "stead" }));
    steady.upsert_index_record(
        "thread",
        "existing-wt",
        json!({
            "cwd": "/work/stead-feat",
            "title": "Existing worktree thread",
            "profile": "claude",
            "project_id": "stead",
            "updated_at": "2026-12-24T10:00:00.000Z",
        }),
    );
    steady.append_thread_log(&ThreadId::new("existing-wt"), []);
    let draft_1 = "01KCRT000000000000000000D1";
    let draft_2 = "01KCRT000000000000000000D2";
    let draft_3 = "01KCRT000000000000000000D3";
    steady.append_thread_log(&ThreadId::new(draft_1), []);
    steady.append_thread_log(&ThreadId::new(draft_2), []);
    steady.append_thread_log(&ThreadId::new(draft_3), []);
    let create_count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = create_count.clone();
    let current_profile = std::sync::Arc::new(std::sync::Mutex::new("claude".to_owned()));
    let profile_cell = current_profile.clone();
    steady.respond_with(move |body, _| match body {
        RequestBody::ViewActivity { .. } => Some(Outcome::Result(ResponseBody::ViewActivityNoted)),
        RequestBody::ViewClose { .. } => Some(Outcome::Result(ResponseBody::ViewClosed)),
        RequestBody::ThreadCreate {
            cwd,
            options,
            workspace,
            ..
        } => {
            let n = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let id = match n {
                0 => draft_1,
                1 => draft_2,
                _ => draft_3,
            };
            let thread_cwd = match workspace.as_deref() {
                Some(WorkspaceStrategy::ExistingWorktree { path }) => path.as_str(),
                _ => cwd.as_str(),
            };
            let mut thread = a_thread(id, thread_cwd, None, ThreadState::Idle);
            if let Some(opts) = options {
                if let Some(profile) = &opts.profile {
                    thread.profile = profile.clone();
                }
                thread.model = opts.model.clone();
                thread.effort = opts.effort.clone();
            }
            *profile_cell.lock().unwrap() = thread.profile.clone();
            Some(Outcome::Result(ResponseBody::ThreadCreated {
                thread: Box::new(thread),
            }))
        }
        RequestBody::ThreadSetOptions {
            thread_id, options, ..
        } => {
            let mut profile = profile_cell.lock().unwrap();
            if let Some(next) = &options.profile {
                *profile = next.clone();
            }
            let mut thread = a_thread(thread_id.as_str(), CWD, None, ThreadState::Idle);
            thread.profile = profile.clone();
            thread.model = options.model.clone().filter(|m| !m.is_empty());
            Some(Outcome::Result(ResponseBody::ThreadOptionsSet {
                thread: Box::new(thread),
            }))
        }
        RequestBody::ThreadDelete { .. } => Some(Outcome::Result(ResponseBody::ThreadDeleted)),
        RequestBody::ThreadSetDraft { .. } => Some(Outcome::Result(ResponseBody::ThreadDraftSet)),
        RequestBody::HarnessList => Some(Outcome::Result(ResponseBody::HarnessList {
            harnesses: vec![HarnessInfo {
                id: "claude".to_owned(),
                name: "Claude Code".to_owned(),
                binary: HarnessBinary::Found {
                    path: "/usr/bin/claude".to_owned(),
                    version: Some("1.0.0".to_owned()),
                    tested: true,
                },
                tested_versions: None,
                signs_in: true,
                profiles: vec![
                    HarnessProfileInfo {
                        slug: "claude".to_owned(),
                        name: None,
                        configured: false,
                        enabled: true,
                        binary: HarnessBinary::Found {
                            path: "/usr/bin/claude".to_owned(),
                            version: Some("1.0.0".to_owned()),
                            tested: true,
                        },
                        instructions: None,
                        continuation_key: Some("claude:/home/me/.claude".to_owned()),
                        billing_account: Some("claude:/home/me/.claude".to_owned()),
                    },
                    HarnessProfileInfo {
                        slug: "claude-work".to_owned(),
                        name: Some("Work".to_owned()),
                        configured: true,
                        enabled: true,
                        binary: HarnessBinary::Found {
                            path: "/usr/bin/claude".to_owned(),
                            version: Some("1.0.0".to_owned()),
                            tested: true,
                        },
                        instructions: None,
                        continuation_key: Some("claude:/work/.claude".to_owned()),
                        billing_account: Some("work".to_owned()),
                    },
                ],
            }],
        })),
        RequestBody::ModelList { profile, .. } => Some(Outcome::Result(ResponseBody::ModelList {
            profile: profile.clone(),
            models: vec![
                ModelInfo {
                    id: "claude-opus-4".to_owned(),
                    name: "Claude Opus 4".to_owned(),
                    description: None,
                    effort_levels: Some(vec!["low".to_owned(), "high".to_owned()]),
                    default_effort: Some("high".to_owned()),
                    hidden: false,
                    favorite: true,
                    custom: false,
                },
                ModelInfo {
                    id: "secret-hidden-model".to_owned(),
                    name: "Hidden Model".to_owned(),
                    description: None,
                    effort_levels: None,
                    default_effort: None,
                    hidden: true,
                    favorite: false,
                    custom: false,
                },
            ],
            default_model: Some("claude-opus-4".to_owned()),
            read_at: None,
            error: None,
        })),
        _ => None,
    });

    let mut driver = open(&steady);
    driver.key(alt('n'));
    driver.wait_for(|e| matches!(e, ClientEvent::ThreadLogSnapshot { .. }));
    assert_shows(&driver, "What should we work on in stead?");
    assert_shows(&driver, "env: local");
    assert_shows(&driver, "workspace: checkout");
    assert_shows(&driver, "profile: claude");
    assert_shows(&driver, "model: default");
    assert_app_snapshots!(driver, "new_thread_chips");

    // Open profile chip via keyboard: first Tab focuses the env chip without skipping it, then
    // j -> workspace, j -> profile, Enter opens.
    driver.key(KeyCode::Tab);
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "local");
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Char('j'));
    driver.key(KeyCode::Char('j'));
    driver.key(KeyCode::Enter);
    steady.wait_for_request(|body| matches!(body, RequestBody::HarnessList));
    driver.wait_for(|e| {
        matches!(
            e,
            ClientEvent::Response {
                outcome: Outcome::Result(ResponseBody::HarnessList { .. }),
                ..
            }
        )
    });
    assert_shows(&driver, "claude-work");
    click_on(&mut driver, "claude-work");
    steady.wait_for_request(|body| {
        matches!(
            body,
            RequestBody::ThreadSetOptions {
                options: ThreadOptions {
                    profile: Some(p),
                    ..
                },
                ..
            } if p == "claude-work"
        )
    });
    driver.wait_for(|e| {
        matches!(
            e,
            ClientEvent::Response {
                outcome: Outcome::Result(ResponseBody::ThreadOptionsSet { .. }),
                ..
            }
        )
    });
    // Real Steady writes a ProfileChanged item while keeping record.empty == true.
    let profile_changed: Entry = serde_json::from_value(json!({
        "seq": 1,
        "timestamp": "2026-12-22T10:00:00.000Z",
        "turn_id": null,
        "body": create(
            "prof1",
            json!({
                "type": "profile_changed",
                "from_profile": "claude",
                "to_profile": "claude-work",
                "switch": "native",
            }),
        ),
    }))
    .unwrap();
    steady.append_thread_log(&ThreadId::new(draft_1), [profile_changed]);
    driver.wait_for(|e| matches!(e, ClientEvent::ThreadLogEntry { .. }));
    assert_shows(&driver, "What should we work on in stead?");
    assert_shows(&driver, "env: local");
    assert_shows(&driver, "workspace: checkout");
    assert_shows(&driver, "profile: claude-work");
    assert_shows(&driver, "model: default");

    // Open model chip -> model_list fetched, hidden model excluded, listed model visible.
    click_on(&mut driver, "model: default");
    steady.wait_for_request(|body| matches!(body, RequestBody::ModelList { .. }));
    driver.wait_for(|e| {
        matches!(
            e,
            ClientEvent::Response {
                outcome: Outcome::Result(ResponseBody::ModelList { .. }),
                ..
            }
        )
    });
    assert_shows(&driver, "Claude Opus 4");
    assert_hides(&driver, "Hidden Model");
    assert_hides(&driver, "secret-hidden-model");

    // Typing an unlisted model id allows choosing it directly.
    type_text(&mut driver, "my-custom-model");
    assert_shows(&driver, "Use \"my-custom-model\"");
    driver.key(KeyCode::Enter);
    steady.wait_for_request(|body| {
        matches!(
            body,
            RequestBody::ThreadSetOptions {
                options: ThreadOptions {
                    model: Some(m),
                    ..
                },
                ..
            } if m == "my-custom-model"
        )
    });
    driver.wait_for(|e| {
        matches!(
            e,
            ClientEvent::Response {
                outcome: Outcome::Result(ResponseBody::ThreadOptionsSet { .. }),
                ..
            }
        )
    });
    assert_shows(&driver, "model: my-custom-model");

    // Open workspace chip -> choose New worktree from base ref `main`.
    click_on(&mut driver, "workspace: checkout");
    assert_shows(&driver, "Checkout");
    assert_shows(&driver, "New worktree…");
    assert_shows(&driver, "Worktree (stead-feat)");
    click_on(&mut driver, "New worktree…");
    assert_shows(&driver, "New worktree base ref");
    type_text(&mut driver, "main");
    driver.key(KeyCode::Enter);
    steady.wait_for_request(|body| {
        matches!(
            body,
            RequestBody::ThreadCreate {
                workspace: Some(ws),
                options: Some(opts),
                ..
            } if **ws == WorkspaceStrategy::NewWorktree {
                base: Some("main".to_owned()),
                branch: None,
            } && opts.profile.as_deref() == Some("claude-work")
              && opts.model.as_deref() == Some("my-custom-model")
        )
    });
    driver.wait_for(|e| {
        matches!(
            e,
            ClientEvent::Response {
                outcome: Outcome::Result(ResponseBody::ThreadCreated { .. }),
                ..
            }
        )
    });
    steady.wait_for_request(|body| {
        *body
            == RequestBody::ThreadDelete {
                thread_id: ThreadId::new(draft_1),
                remove_worktree: false,
            }
    });
    driver.wait_for(|e| matches!(e, ClientEvent::ThreadLogSnapshot { .. }));
    assert_shows(&driver, "workspace: new worktree (main)");
    assert_shows(&driver, "profile: claude-work");

    // Switch again to existing worktree `stead-feat`: deleting the NewWorktree Draft removes
    // its Steady-created Worktree so it is not orphaned on disk.
    click_on(&mut driver, "workspace: new worktree (main)");
    click_on(&mut driver, "Worktree (stead-feat)");
    steady.wait_for_request(|body| {
        matches!(
            body,
            RequestBody::ThreadCreate {
                workspace: Some(ws),
                ..
            } if **ws == WorkspaceStrategy::ExistingWorktree {
                path: "/work/stead-feat".to_owned(),
            }
        )
    });
    driver.wait_for(|e| {
        matches!(
            e,
            ClientEvent::Response {
                outcome: Outcome::Result(ResponseBody::ThreadCreated { .. }),
                ..
            }
        )
    });
    steady.wait_for_request(|body| {
        *body
            == RequestBody::ThreadDelete {
                thread_id: ThreadId::new(draft_2),
                remove_worktree: true,
            }
    });
    driver.wait_for(|e| matches!(e, ClientEvent::ThreadLogSnapshot { .. }));
    assert_shows(&driver, "workspace: worktree (stead-feat)");
}

#[test]
fn new_thread_in_all_projects_invokes_registered_picker_hook() {
    use stead_cli::config::ProjectKey;
    let steady = a_steady();
    answer_thread_actions(&steady);
    let state = stead_cli::config::ClientState {
        last_project: Some(ProjectKey::All),
        ..Default::default()
    };
    let mut driver = AppDriver::new(SteadTui::on_device("/elsewhere", state), steady.client());
    driver.wait_for(is_snapshot);
    driver.tick_at(0);
    assert_shows(&driver, "All Projects ▾");

    static HOOK_CALLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    HOOK_CALLED.store(false, std::sync::atomic::Ordering::SeqCst);
    driver.set_new_thread_picker(|_| {
        HOOK_CALLED.store(true, std::sync::atomic::Ordering::SeqCst);
        Vec::new()
    });
    driver.key(alt('n'));
    assert!(HOOK_CALLED.load(std::sync::atomic::Ordering::SeqCst));
}

#[test]
fn new_thread_in_all_projects_without_hook_falls_back_to_project_picker() {
    use stead_cli::config::ProjectKey;
    let steady = a_steady();
    let draft = "01KCRT000000000000000000D9";
    steady.append_thread_log(&ThreadId::new(draft), []);
    steady.respond_with(move |body, _| match body {
        RequestBody::ThreadCreate { cwd, .. } => {
            Some(Outcome::Result(ResponseBody::ThreadCreated {
                thread: Box::new(a_thread(draft, cwd, None, ThreadState::Idle)),
            }))
        }
        _ => None,
    });
    let state = stead_cli::config::ClientState {
        last_project: Some(ProjectKey::All),
        ..Default::default()
    };
    let mut driver = AppDriver::new(SteadTui::on_device("/elsewhere", state), steady.client());
    driver.wait_for(is_snapshot);
    driver.tick_at(0);
    assert_shows(&driver, "All Projects ▾");

    driver.key(alt('n'));
    assert_shows(&driver, "New thread");
    driver.key(KeyCode::Enter);
    steady.wait_for_request(
        |body| matches!(body, RequestBody::ThreadCreate { cwd, .. } if cwd == CWD),
    );
    driver.wait_for(|e| matches!(e, ClientEvent::ThreadLogSnapshot { .. }));
    assert_shows(&driver, "What should we work on in stead?");
}

#[test]
fn alt_x_in_sidebar_targets_selected_thread_and_background_work_warns() {
    let steady = a_steady();
    steady.upsert_index_record(
        "thread",
        "second",
        json!({
            "cwd": CWD,
            "title": "Background watcher",
            "profile": "claude",
            "project_id": "stead",
            "background_work": {
                "type": "reported",
                "entries": [
                    { "id": "m1", "kind": "monitor", "description": "ci watch" },
                    { "id": "o1", "kind": "other", "description": "sync" },
                ],
            },
            "updated_at": "2026-12-24T10:00:00.000Z",
        }),
    );
    answer_thread_actions(&steady);
    let mut driver = open(&steady);

    focus_sidebar(&mut driver);
    // Select the second Thread while `Fix the build` remains open.
    driver.key(KeyCode::Char('j'));
    driver.key(alt('x'));
    assert_shows(&driver, "Close the Thread?");
    assert_shows(&driver, "Background watcher");
    assert_shows(&driver, "Background work that will stop:");
    assert_shows(&driver, "Monitor   ci watch");
    assert_shows(&driver, "Other     sync");
    assert_hides(&driver, "background task");
    driver.key(KeyCode::Enter);
    steady.wait_for_request(|body| {
        *body
            == RequestBody::ThreadArchive {
                thread_id: ThreadId::new("second"),
            }
    });
}

#[test]
fn model_chip_re_requests_model_list_on_reopen_keeping_prior_choices() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use stead_protocol::harness::ModelInfo;

    let steady = FakeSteady::new();
    steady.upsert_index_record("project", "stead", json!({ "path": CWD, "title": "stead" }));
    let draft = "01KCRT000000000000000000M1";
    steady.append_thread_log(&ThreadId::new(draft), []);
    steady.upsert_index_record(
        "thread",
        draft,
        json!({
            "cwd": CWD,
            "profile": "claude",
            "project_id": "stead",
            "empty": true,
            "updated_at": "2026-12-24T11:00:00.000Z",
        }),
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = calls.clone();
    steady.respond_with(move |body, _| match body {
        RequestBody::ViewActivity { .. } => Some(Outcome::Result(ResponseBody::ViewActivityNoted)),
        RequestBody::ModelList { profile, .. } => {
            let n = calls_ref.fetch_add(1, Ordering::SeqCst);
            let models = if n == 0 {
                vec![ModelInfo {
                    id: "model-v1".to_owned(),
                    name: "Model V1".to_owned(),
                    description: None,
                    effort_levels: None,
                    default_effort: None,
                    hidden: false,
                    favorite: false,
                    custom: false,
                }]
            } else {
                vec![ModelInfo {
                    id: "model-v2".to_owned(),
                    name: "Model V2".to_owned(),
                    description: None,
                    effort_levels: None,
                    default_effort: None,
                    hidden: false,
                    favorite: false,
                    custom: false,
                }]
            };
            Some(Outcome::Result(ResponseBody::ModelList {
                profile: profile.clone(),
                models,
                default_model: None,
                read_at: None,
                error: None,
            }))
        }
        _ => None,
    });
    let mut driver = open(&steady);
    click_on(&mut driver, "model: default");
    driver.wait_for(|e| {
        matches!(
            e,
            ClientEvent::Response {
                outcome: Outcome::Result(ResponseBody::ModelList { .. }),
                ..
            }
        )
    });
    assert_shows(&driver, "Model V1");
    driver.key(KeyCode::Esc);

    click_on(&mut driver, "model: default");
    assert_shows(&driver, "Model V1");
    driver.wait_for(|e| {
        matches!(
            e,
            ClientEvent::Response {
                outcome: Outcome::Result(ResponseBody::ModelList { .. }),
                ..
            }
        )
    });
    assert_shows(&driver, "Model V2");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[test]
fn close_warnings_follow_open_thread_activity() {
    // (a) Index record says working while the open Thread's log is idle: sidebar, status bar,
    // and close dialog agree no Turn is running.
    let steady = a_steady();
    steady.upsert_index_record(
        "thread",
        THREAD,
        json!({
            "cwd": CWD,
            "title": "Fix the build",
            "profile": "claude",
            "project_id": "stead",
            "state": "working",
            "updated_at": "2026-12-24T11:00:00.000Z",
        }),
    );
    answer_thread_actions(&steady);
    let mut driver = open(&steady);
    driver.key(alt('x'));
    assert_shows(&driver, "Close the Thread?");
    assert_shows(&driver, "○ Idle");
    assert_hides(&driver, "A Turn is running.");
    driver.key(KeyCode::Esc);

    // (b) Index record says idle while ThreadSend is in flight: ViewState::activity is Working
    // and close_warnings warns about the starting Turn.
    let steady = a_steady();
    answer_thread_actions(&steady);
    let mut driver = open(&steady);
    type_text(&mut driver, "Run the suite");
    driver.key(KeyCode::Enter);
    steady.wait_for_request(|body| matches!(body, RequestBody::ThreadSend { .. }));
    driver.key(alt('x'));
    assert_shows(&driver, "Close the Thread?");
    assert_shows(&driver, "A Turn is running.");
}

#[test]
fn returning_to_draft_during_workspace_switch_keeps_open_draft() {
    let steady = a_steady();
    let draft_1 = "01KCRT000000000000000000S1";
    let draft_2 = "01KCRT000000000000000000S2";
    steady.append_thread_log(&ThreadId::new(draft_1), []);
    steady.append_thread_log(&ThreadId::new(draft_2), []);
    steady.upsert_index_record(
        "thread",
        draft_1,
        json!({
            "cwd": CWD,
            "profile": "claude",
            "project_id": "stead",
            "empty": true,
            "updated_at": "2026-12-24T12:00:00.000Z",
        }),
    );
    steady.respond_with(move |body, _| match body {
        RequestBody::ViewActivity { .. } => Some(Outcome::Result(ResponseBody::ViewActivityNoted)),
        RequestBody::ViewClose { .. } => Some(Outcome::Result(ResponseBody::ViewClosed)),
        RequestBody::ThreadCreate { cwd, .. } => {
            Some(Outcome::Result(ResponseBody::ThreadCreated {
                thread: Box::new(a_thread(draft_2, cwd, None, ThreadState::Idle)),
            }))
        }
        RequestBody::ThreadSetDraft { .. } => Some(Outcome::Result(ResponseBody::ThreadDraftSet)),
        RequestBody::ThreadDelete { .. } => Some(Outcome::Result(ResponseBody::ThreadDeleted)),
        _ => None,
    });
    let mut driver = open(&steady);
    click_on(&mut driver, "Draft · local");
    driver.wait_for(is_snapshot);
    // Start a NewWorktree switch from draft_1, leaving ThreadCreate unpumped in AppDriver.
    click_on(&mut driver, "workspace: checkout");
    click_on(&mut driver, "New worktree…");
    type_text(&mut driver, "main");
    driver.key(KeyCode::Enter);
    steady.wait_for_request(|body| matches!(body, RequestBody::ThreadCreate { .. }));

    // Leave draft_1 for `Fix the build`, then return to draft_1 and type text.
    click_on(&mut driver, "Fix the build");
    click_on(&mut driver, "Draft · local");
    type_text(&mut driver, "keep my text");

    // Now deliver ThreadCreated for draft_2; draft_1 is open again and must not be deleted.
    driver.wait_for(|e| {
        matches!(
            e,
            ClientEvent::Response {
                outcome: Outcome::Result(ResponseBody::ThreadCreated { .. }),
                ..
            }
        )
    });
    assert_shows(&driver, "The new Thread is in the sidebar");
    assert_shows(&driver, "keep my text");
    assert!(
        !asked(&steady).iter().any(|body| {
            matches!(
                body,
                RequestBody::ThreadDelete { thread_id, .. } if thread_id.as_str() == draft_1
            )
        }),
        "open Draft must not be deleted by a stale workspace switch"
    );
}

#[test]
fn worktree_detection_dedups_slashes_ignores_checkout_subdirs_and_detects_shared_subdirs() {
    let steady = FakeSteady::new();
    steady.upsert_index_record("project", "stead", json!({ "path": CWD, "title": "stead" }));
    let draft = "01KCRT000000000000000000W1";
    steady.append_thread_log(&ThreadId::new(draft), []);
    for (id, cwd, title, empty, minute) in [
        (draft, "/work/stead/crates/stead-cli", None, true, "15"),
        (
            "checkout-sub",
            "/work/stead/crates/stead-daemon",
            Some("Subdir checkout"),
            false,
            "14",
        ),
        ("wt-a", "/work/wt", Some("WT A"), false, "13"),
        ("wt-2", "/work/wt-2", Some("WT 2"), false, "12"),
        ("wt-a-slash", "/work/wt/", Some("WT A slash"), false, "11"),
        (
            "wt-parent",
            "/work/shared-wt",
            Some("WT parent"),
            false,
            "10",
        ),
        (
            "wt-child",
            "/work/shared-wt/crates/app",
            Some("WT child"),
            false,
            "09",
        ),
    ] {
        let mut record = json!({
            "cwd": cwd,
            "profile": "claude",
            "project_id": "stead",
            "empty": empty,
            "updated_at": format!("2026-12-24T11:{minute}:00.000Z"),
        });
        if let Some(title) = title {
            record["title"] = title.into();
        }
        steady.upsert_index_record("thread", id, record);
        steady.append_thread_log(&ThreadId::new(id), []);
    }
    answer_thread_actions(&steady);
    let mut driver = open(&steady);
    click_on(&mut driver, "Draft · local");
    driver.wait_for(is_snapshot);

    // Checkout subdirectory Draft shows `workspace: checkout`, not `worktree (stead-cli)`.
    assert_shows(&driver, "workspace: checkout");
    assert_hides(&driver, "worktree (stead-cli)");

    // Workspace picker dedups `/work/wt` and `/work/wt/` even with `/work/wt-2` between them,
    // and excludes checkout subdirectories.
    click_on(&mut driver, "workspace: checkout");
    assert_eq!(driver.screen().matches("Worktree (wt)").count(), 1);
    assert_shows(&driver, "Worktree (wt-2)");
    assert_hides(&driver, "stead-daemon");
    assert_hides(&driver, "stead-cli");

    // Choosing Checkout from a checkout subdirectory treats it as already using Checkout.
    click_on(&mut driver, "Checkout");
    assert_shows(&driver, "Already using that workspace");
    assert!(
        !asked(&steady)
            .iter()
            .any(|body| matches!(body, RequestBody::ThreadCreate { .. }))
    );

    // Deleting a checkout subdirectory Thread does not offer to remove a Worktree.
    focus_sidebar(&mut driver);
    driver.key(KeyCode::Char('j'));
    driver.key(KeyCode::Char('D'));
    driver.key(KeyCode::Char('d'));
    assert_shows(&driver, "Delete the Thread permanently?");
    assert_hides(&driver, "Remove unused Worktree");
    driver.key(KeyCode::Esc);

    // Deleting either the parent or child Thread of a shared Worktree omits the removal checkbox.
    for _ in 0..4 {
        driver.key(KeyCode::Char('j'));
    }
    driver.key(KeyCode::Char('D'));
    driver.key(KeyCode::Char('d'));
    assert_shows(&driver, "WT parent");
    assert_hides(&driver, "Remove unused Worktree");
    driver.key(KeyCode::Esc);

    driver.key(KeyCode::Char('j'));
    driver.key(KeyCode::Char('D'));
    driver.key(KeyCode::Char('d'));
    assert_shows(&driver, "WT child");
    assert_hides(&driver, "Remove unused Worktree");
}

#[test]
fn model_picker_shows_loading_and_empty_status_banners() {
    let steady = FakeSteady::new();
    steady.upsert_index_record("project", "stead", json!({ "path": CWD, "title": "stead" }));
    let draft = "01KCRT000000000000000000M2";
    steady.append_thread_log(&ThreadId::new(draft), []);
    steady.upsert_index_record(
        "thread",
        draft,
        json!({
            "cwd": CWD,
            "profile": "claude",
            "project_id": "stead",
            "empty": true,
            "updated_at": "2026-12-24T11:00:00.000Z",
        }),
    );
    steady.respond_with(|body, _| match body {
        RequestBody::ViewActivity { .. } => Some(Outcome::Result(ResponseBody::ViewActivityNoted)),
        RequestBody::ModelList { profile, .. } => Some(Outcome::Result(ResponseBody::ModelList {
            profile: profile.clone(),
            models: Vec::new(),
            default_model: None,
            read_at: None,
            error: None,
        })),
        _ => None,
    });
    let mut driver = open(&steady);
    click_on(&mut driver, "model: default");
    // While ModelList is in flight, the loading banner shows above Default.
    assert_shows(&driver, "Loading models…");
    assert_shows(&driver, "Default");

    driver.wait_for(|e| {
        matches!(
            e,
            ClientEvent::Response {
                outcome: Outcome::Result(ResponseBody::ModelList { .. }),
                ..
            }
        )
    });
    assert_shows(&driver, "No models listed; type a model id");
    assert_shows(&driver, "Default");
}

#[test]
fn command_palette_executes_thread_lifecycle_actions() {
    let steady = a_steady();
    answer_thread_actions(&steady);
    let mut driver = open(&steady);

    let run_palette = |driver: &mut Driver, query: &str| {
        click_on(driver, "Command Palette");
        type_text(driver, query);
        driver.key(KeyCode::Enter);
    };

    run_palette(&mut driver, ">Pin Thread");
    steady.wait_for_request(|body| {
        *body
            == RequestBody::ThreadPin {
                thread_id: thread_id(),
            }
    });
    wait_result(&mut driver, ResponseBody::ThreadPinned);
    assert_shows(&driver, "Pinned the Thread");

    steady.upsert_index_record(
        "thread",
        THREAD,
        json!({
            "cwd": CWD,
            "title": "Fix the build",
            "profile": "claude",
            "project_id": "stead",
            "pinned": true,
            "updated_at": "2026-12-24T11:00:00.000Z",
        }),
    );
    driver.wait_for(|event| matches!(event, ClientEvent::EnvironmentIndexChange { .. }));

    run_palette(&mut driver, ">Unpin Thread");
    steady.wait_for_request(|body| {
        *body
            == RequestBody::ThreadUnpin {
                thread_id: thread_id(),
            }
    });
    wait_result(&mut driver, ResponseBody::ThreadUnpinned);
    assert_shows(&driver, "Unpinned the Thread");

    run_palette(&mut driver, ">Regenerate title");
    steady.wait_for_request(|body| {
        *body
            == RequestBody::ThreadRegenerateTitle {
                thread_id: thread_id(),
            }
    });
    wait_result(&mut driver, ResponseBody::ThreadTitleRegenerateRequested);
    assert_shows(&driver, "Regenerating the Thread title");

    run_palette(&mut driver, ">Copy Thread id");
    assert_eq!(driver.copied(), [THREAD]);
    assert_shows(&driver, "Copied the Thread id");

    run_palette(&mut driver, ">Delete Thread");
    assert_shows(&driver, "Delete the Thread permanently?");
}

#[test]
fn empty_draft_shows_notices_alongside_setup_chips_and_keeps_hit_testing_in_sync() {
    use ratatui::layout::Size;

    let steady = FakeSteady::new();
    steady.upsert_index_record("project", "stead", json!({ "path": CWD, "title": "stead" }));
    let draft = "01KCRT000000000000000000N1";
    let make_entry = |seq: u64, body: Value| -> Entry {
        serde_json::from_value(json!({
            "seq": seq,
            "timestamp": "2026-12-22T10:00:00.000Z",
            "turn_id": null,
            "body": body,
        }))
        .unwrap()
    };
    steady.append_thread_log(
        &ThreadId::new(draft),
        [make_entry(
            1,
            notice(
                "n1",
                "warning",
                "Option `fast` in threads.default_model.options isn't offered by this Harness.",
            ),
        )],
    );
    steady.upsert_index_record(
        "thread",
        draft,
        json!({
            "cwd": CWD,
            "profile": "claude",
            "project_id": "stead",
            "empty": true,
            "updated_at": "2026-12-24T11:00:00.000Z",
        }),
    );
    answer_thread_actions(&steady);
    let mut driver = open(&steady);

    // Initial warning notice (e.g. unusable threads.default_model.options) shows with all 4 chips.
    assert_shows(&driver, "What should we work on in stead?");
    assert_shows(&driver, "env: local");
    assert_shows(&driver, "workspace: checkout");
    assert_shows(&driver, "profile: claude");
    assert_shows(&driver, "model: default");
    assert_shows(
        &driver,
        "! Option `fast` in threads.default_model.options isn't offered by this Harness.",
    );

    // Streaming additional Info (dropped speed on billing-account switch) and Error (Worktree
    // setup failure) notices keeps all four chips visible alongside every notice.
    steady.append_thread_log(
        &ThreadId::new(draft),
        [
            make_entry(
                2,
                notice(
                    "n2",
                    "info",
                    "The Harness profile `work` bills another account, so speed was dropped.",
                ),
            ),
            make_entry(
                3,
                notice(
                    "n3",
                    "error",
                    "The Worktree's setup command failed: exit status 1",
                ),
            ),
        ],
    );
    driver.wait_for(|e| matches!(e, ClientEvent::ThreadLogEntry { cursor, .. } if cursor.seq == 3));
    assert_shows(&driver, "env: local");
    assert_shows(&driver, "workspace: checkout");
    assert_shows(&driver, "profile: claude");
    assert_shows(&driver, "model: default");
    assert_shows(&driver, "! Option `fast`");
    assert_shows(
        &driver,
        "i The Harness profile `work` bills another account",
    );
    assert_shows(
        &driver,
        "✗ The Worktree's setup command failed: exit status 1",
    );

    // Clicking a setup chip still hits the right chip rectangle after notices shift the layout.
    click_on(&mut driver, "workspace: checkout");
    assert_shows(&driver, "New worktree…");
    driver.key(KeyCode::Esc);

    // Tight height drops the static hint first and keeps heading, all 4 chips, and the newest
    // notice visible and clickable without overflowing (extra 2 rows account for the statusline).
    driver.resize(Size::new(60, 13));
    assert_shows(&driver, "What should we work on in stead?");
    assert_shows(&driver, "env: local");
    assert_shows(&driver, "workspace: checkout");
    assert_shows(&driver, "profile: claude");
    assert_shows(&driver, "model: default");
    assert_shows(&driver, "✗ The Worktree's setup command failed");
    click_on(&mut driver, "workspace: checkout");
    assert_shows(&driver, "New worktree…");
    driver.key(KeyCode::Esc);
}

#[test]
fn stale_workspace_switch_after_old_draft_starts_preserves_followup_composer() {
    let steady = a_steady();
    let draft_1 = "01KCRT000000000000000000S3";
    let draft_2 = "01KCRT000000000000000000S4";
    steady.append_thread_log(&ThreadId::new(draft_1), []);
    steady.append_thread_log(&ThreadId::new(draft_2), []);
    steady.upsert_index_record(
        "thread",
        draft_1,
        json!({
            "cwd": CWD,
            "profile": "claude",
            "project_id": "stead",
            "empty": true,
            "updated_at": "2026-12-24T12:00:00.000Z",
        }),
    );
    steady.respond_with(move |body, _| match body {
        RequestBody::ViewActivity { .. } => Some(Outcome::Result(ResponseBody::ViewActivityNoted)),
        RequestBody::ViewClose { .. } => Some(Outcome::Result(ResponseBody::ViewClosed)),
        RequestBody::ThreadCreate { cwd, .. } => {
            Some(Outcome::Result(ResponseBody::ThreadCreated {
                thread: Box::new(a_thread(draft_2, cwd, None, ThreadState::Idle)),
            }))
        }
        RequestBody::ThreadSetDraft { .. } => Some(Outcome::Result(ResponseBody::ThreadDraftSet)),
        RequestBody::ThreadDelete { .. } => Some(Outcome::Result(ResponseBody::ThreadDeleted)),
        _ => None,
    });
    let mut driver = open(&steady);
    click_on(&mut driver, "Draft · local");
    driver.wait_for(is_snapshot);

    // Start a slow NewWorktree switch from draft_1, leaving ThreadCreated unpumped.
    click_on(&mut driver, "workspace: checkout");
    click_on(&mut driver, "New worktree…");
    type_text(&mut driver, "main");
    driver.key(KeyCode::Enter);
    steady.wait_for_request(|body| matches!(body, RequestBody::ThreadCreate { .. }));

    // Leave draft_1, return to draft_1, mark it started (empty: false) before ThreadCreated
    // arrives, type a follow-up draft, then switch away to `Fix the build`.
    click_on(&mut driver, "Fix the build");
    click_on(&mut driver, "Draft · local");
    driver.client_event(ClientEvent::EnvironmentIndexChange {
        subscription_id: 1,
        cursor: Cursor {
            epoch: Epoch("01KCRT0000EP0CH00000000001".parse().unwrap()),
            seq: 999,
        },
        change: stead_protocol::environment_index::IndexChange::Upsert {
            record: IndexRecord {
                kind: "thread".to_owned(),
                key: draft_1.to_owned(),
                value: json!({
                    "cwd": CWD,
                    "title": "Started draft",
                    "profile": "claude",
                    "project_id": "stead",
                    "empty": false,
                    "updated_at": "2026-12-24T12:01:00.000Z",
                }),
            },
        },
    });
    type_text(&mut driver, "follow-up on started thread");
    click_on(&mut driver, "Fix the build");

    // Deliver ThreadCreated(draft_2) while `Fix the build` is open.
    driver.wait_for(|e| {
        matches!(
            e,
            ClientEvent::Response {
                outcome: Outcome::Result(ResponseBody::ThreadCreated { .. }),
                ..
            }
        )
    });
    assert_shows(&driver, "The new Thread is in the sidebar");
    assert_hides(&driver, "Updated workspace");
    assert!(
        !asked(&steady).iter().any(|body| {
            matches!(
                body,
                RequestBody::ThreadDelete { thread_id, .. } if thread_id.as_str() == draft_1
            )
        }),
        "started Thread must not be deleted by a stale workspace switch"
    );

    // draft_1 kept its follow-up composer text, and draft_2 did not steal it.
    click_on(&mut driver, "Started draft");
    assert_shows(&driver, "follow-up on started thread");
    click_on(&mut driver, "Draft · local");
    assert_hides(&driver, "follow-up on started thread");
}

#[test]
fn empty_project_path_does_not_list_checkout_threads_as_worktrees() {
    let steady = FakeSteady::new();
    // Partial project record without `path` deserializes to path == "".
    steady.upsert_index_record("project", "partial", json!({ "title": "partial" }));
    let draft = "01KCRT000000000000000000P1";
    steady.append_thread_log(&ThreadId::new(draft), []);
    steady.upsert_index_record(
        "thread",
        draft,
        json!({
            "cwd": CWD,
            "profile": "claude",
            "project_id": "partial",
            "empty": true,
            "updated_at": "2026-12-24T12:00:00.000Z",
        }),
    );
    steady.upsert_index_record(
        "thread",
        "other-in-partial",
        json!({
            "cwd": CWD,
            "title": "Existing checkout thread",
            "profile": "claude",
            "project_id": "partial",
            "updated_at": "2026-12-24T11:00:00.000Z",
        }),
    );
    steady.append_thread_log(&ThreadId::new("other-in-partial"), []);
    answer_thread_actions(&steady);
    let mut driver = open(&steady);
    click_on(&mut driver, "Draft · local");
    driver.wait_for(is_snapshot);

    click_on(&mut driver, "workspace: checkout");
    assert_shows(&driver, "Checkout");
    assert_shows(&driver, "New worktree…");
    assert_hides(&driver, "Worktree (stead)");
}
