//! Pure golden tests for `activity` focus fallback and debouncing, plus fake-Steady tests for
//! live `view_activity` and `view_close` reporting across Views, focus, input and reconnects.

mod common;

use std::time::Duration;

use common::app_driver::{AppDriver, SteadTui, after_now};
use common::fake_steady::FakeSteady;
use common::open_thread::{create, started, text, user};
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use serde_json::{Value, json};
use stead_cli::activity::{ActivityTracker, ActivityUpdate, DEBOUNCE, FocusTracker, ViewReport};
use stead_cli::config::ClientState;
use stead_client::ClientEvent;
use stead_protocol::Timestamp;
use stead_protocol::open_items::OpenItemsRecord;
use stead_protocol::project::ProjectId;
use stead_protocol::request::{Outcome, Page, RequestBody, ResponseBody, ViewedObject};
use stead_protocol::terminal::{
    TerminalId, TerminalKind, TerminalOnExit, TerminalRecord, TerminalSize, TerminalState,
};
use stead_protocol::thread_log::{Entry, SubagentId, ThreadId};

type Driver = AppDriver<SteadTui>;

fn entries(bodies: impl IntoIterator<Item = Value>) -> Vec<Entry> {
    bodies
        .into_iter()
        .enumerate()
        .map(|(i, body)| {
            let is_message = body["item"]["type"] == "user_message";
            serde_json::from_value(json!({
                "seq": i as u64 + 1,
                "timestamp": "2026-12-24T11:00:00.000Z",
                "turn_id": (!is_message).then_some("turn-1"),
                "body": body,
            }))
            .unwrap()
        })
        .collect()
}

fn ts(millis: i64) -> Timestamp {
    Timestamp::from_unix_millis(1_766_577_600_000 + millis).unwrap()
}

fn thread(id: &str) -> ViewedObject {
    ViewedObject::Thread {
        thread_id: ThreadId::new(id),
    }
}

fn project(id: &str) -> ViewedObject {
    ViewedObject::Project {
        project_id: ProjectId::new(id),
    }
}

fn view(object: ViewedObject, focused: bool, last_input_ms: i64) -> ViewReport {
    ViewReport {
        object,
        focused,
        last_input: ts(last_input_ms),
    }
}

fn activity_requests(steady: &FakeSteady) -> Vec<RequestBody> {
    steady
        .requests()
        .into_iter()
        .map(|req| req.body)
        .filter(|body| {
            matches!(
                body,
                RequestBody::ViewActivity { .. } | RequestBody::ViewClose { .. }
            )
        })
        .collect()
}

fn a_steady() -> FakeSteady {
    let steady = FakeSteady::new();
    steady.respond_with(|body, _| match body {
        RequestBody::ViewActivity { .. } => Some(Outcome::Result(ResponseBody::ViewActivityNoted)),
        RequestBody::ViewClose { .. } => Some(Outcome::Result(ResponseBody::ViewClosed)),
        _ => None,
    });
    steady.upsert_index_record(
        "project",
        "stead",
        json!({ "path": "/work/stead", "title": "stead" }),
    );
    steady.upsert_index_record(
        "thread",
        "fix",
        json!({
            "cwd": "/work/stead",
            "title": "Fix the build",
            "profile": "claude",
            "state": "idle",
            "project_id": "stead",
            "updated_at": "2026-12-24T11:00:00.000Z",
        }),
    );
    steady
}

fn start(steady: &FakeSteady) -> Driver {
    let mut driver = AppDriver::new(
        SteadTui::on_device("/work/stead", ClientState::default()),
        steady.tui_client(),
    );
    driver.tick();
    driver.wait_for(|event| matches!(event, ClientEvent::EnvironmentIndexSnapshot { .. }));
    driver
}

#[test]
fn focus_tracker_defaults_to_focused_until_a_focus_report_arrives() {
    let mut focus = FocusTracker::new();
    assert!(!focus.seen_focus_report());
    assert!(focus.is_focused());

    focus.focus_lost();
    assert!(focus.seen_focus_report());
    assert!(!focus.is_focused());

    focus.focus_gained();
    assert!(focus.seen_focus_report());
    assert!(focus.is_focused());
}

#[test]
fn activity_tracker_debounces_per_view_closes_immediately_and_resets_on_reconnect() {
    let mut tracker = ActivityTracker::new();
    let t1 = thread("t1");
    let page = ViewedObject::Page { page: Page::Usage };

    // First report for each View goes out immediately (in ViewedObject ordering).
    assert_eq!(
        tracker.sync(
            &[view(t1.clone(), true, 0), view(page.clone(), false, 0)],
            ts(0)
        ),
        vec![
            ActivityUpdate::Report(view(page.clone(), false, 0)),
            ActivityUpdate::Report(view(t1.clone(), true, 0)),
        ]
    );

    // Unchanged state sends nothing.
    assert_eq!(
        tracker.sync(
            &[view(t1.clone(), true, 0), view(page.clone(), false, 0)],
            ts(200)
        ),
        vec![]
    );

    // Rapid changes within 1s are deferred, keeping the latest values to flush at 1s.
    assert_eq!(
        tracker.sync(
            &[view(t1.clone(), true, 200), view(page.clone(), true, 200)],
            ts(200)
        ),
        vec![]
    );
    assert_eq!(
        tracker.sync(
            &[view(t1.clone(), false, 500), view(page.clone(), true, 500)],
            ts(500)
        ),
        vec![]
    );
    assert_eq!(
        tracker.next_flush_delay(
            &[view(t1.clone(), false, 500), view(page.clone(), true, 500)],
            ts(500)
        ),
        Some(Duration::from_millis(500))
    );
    assert_eq!(
        tracker.sync(
            &[view(t1.clone(), false, 500), view(page.clone(), true, 500)],
            ts(999)
        ),
        vec![]
    );
    assert_eq!(
        tracker.sync(
            &[view(t1.clone(), false, 500), view(page.clone(), true, 500)],
            ts(DEBOUNCE.as_millis() as i64)
        ),
        vec![
            ActivityUpdate::Report(view(page.clone(), true, 500)),
            ActivityUpdate::Report(view(t1.clone(), false, 500)),
        ]
    );

    // Duplicate entries for one object collapse with OR(focused) and MAX(last_input); omitting
    // `page` closes it immediately.
    let aggregated = [
        view(t1.clone(), false, 2_100),
        view(t1.clone(), true, 2_050),
    ];
    assert_eq!(
        tracker.sync(&aggregated, ts(2_100)),
        vec![
            ActivityUpdate::Close(page),
            ActivityUpdate::Report(view(t1.clone(), true, 2_100)),
        ]
    );

    // Closing the remaining View emits Close immediately without waiting for debounce.
    assert_eq!(
        tracker.sync(&[], ts(2_150)),
        vec![ActivityUpdate::Close(t1.clone())]
    );

    // Reopening sends immediately; reconnect clears sent state so Views re-report immediately.
    assert_eq!(
        tracker.sync(&[view(t1.clone(), true, 2_200)], ts(2_200)),
        vec![ActivityUpdate::Report(view(t1.clone(), true, 2_200))]
    );
    tracker.on_reconnect();
    assert_eq!(
        tracker.sync(&[view(t1.clone(), true, 2_200)], ts(2_250)),
        vec![ActivityUpdate::Report(view(t1.clone(), true, 2_200))]
    );

    // A clock jump backwards does not stall updates.
    assert_eq!(
        tracker.sync(&[view(t1.clone(), false, 2_250)], ts(1_000)),
        vec![ActivityUpdate::Report(view(t1, false, 2_250))]
    );
}

#[test]
fn app_reports_thread_project_focus_debounced_input_and_reconnect_activity() {
    let steady = a_steady();
    steady.append_thread_log(
        &ThreadId::new("fix"),
        entries([user("m1", "Hello"), started()]),
    );
    let mut driver = start(&steady);
    assert!(!driver.seen_focus_report());

    // Initial startup reports Project and focused Thread immediately.
    steady.wait_for_request(|body| {
        *body
            == RequestBody::ViewActivity {
                object: project("stead"),
                focused: false,
                last_input: after_now(0),
            }
    });
    steady.wait_for_request(|body| {
        *body
            == RequestBody::ViewActivity {
                object: thread("fix"),
                focused: true,
                last_input: after_now(0),
            }
    });

    // Losing outer terminal focus marks seen_focus_report and defers within the 1s debounce window.
    driver.tick_at(300);
    driver.focus(false);
    assert!(driver.seen_focus_report());
    driver.tick_at(900);
    assert!(
        !activity_requests(&steady).iter().any(|body| matches!(
            body,
            RequestBody::ViewActivity {
                object,
                focused: false,
                ..
            } if *object == thread("fix")
        )),
        "expected focus-out to stay debounced before 1s: {:?}",
        activity_requests(&steady)
    );

    // Once 1s passes, the focus-out report flushes.
    driver.tick_at(1_000);
    steady.wait_for_request(|body| {
        *body
            == RequestBody::ViewActivity {
                object: thread("fix"),
                focused: false,
                last_input: after_now(0),
            }
    });

    // Typing after the window sends updated last_input at the next flush.
    driver.tick_at(1_500);
    driver.key(KeyCode::Char('a'));
    driver.tick_at(1_900);
    driver.key(KeyCode::Char('b'));
    driver.tick_at(2_000);
    steady.wait_for_request(|body| {
        *body
            == RequestBody::ViewActivity {
                object: thread("fix"),
                focused: false,
                last_input: after_now(1_900),
            }
    });

    // Switching to Needs you closes the Thread View and opens NeedsYou.
    driver.focus(true);
    driver.tick_at(2_500);
    common::open_thread::click_on(&mut driver, "◆ Needs you");
    steady.wait_for_request(|body| {
        *body
            == RequestBody::ViewClose {
                object: thread("fix"),
            }
    });
    steady.wait_for_request(|body| {
        *body
            == RequestBody::ViewActivity {
                object: ViewedObject::NeedsYou,
                focused: true,
                last_input: after_now(2_500),
            }
    });

    // Reconnecting re-reports open Views immediately.
    let before_reconnect = activity_requests(&steady).len();
    steady.disconnect_clients();
    driver.wait_for(|event| matches!(event, ClientEvent::Connected { .. }));
    let expected = RequestBody::ViewActivity {
        object: ViewedObject::NeedsYou,
        focused: true,
        last_input: after_now(2_500),
    };
    common::wait_for(|| {
        let after = activity_requests(&steady);
        after[before_reconnect..].contains(&expected).then_some(())
    })
    .unwrap();
}

#[test]
fn app_reports_subagent_and_terminal_views() {
    let steady = a_steady();
    let subagent_id = SubagentId::new("sub-1");
    let thread_id = ThreadId::new("fix");
    let terminal_id = TerminalId::new("trm-1");
    let start_item = create(
        "sub-start",
        json!({
            "type": "subagent_started",
            "subagent_id": "sub-1",
            "description": "Inspect code",
            "harness_ids": [],
            "status": "in_progress"
        }),
    );
    steady.append_thread_log(
        &thread_id,
        entries([
            user("m1", "Go"),
            started(),
            start_item,
            text("r1", "assistant_message", "Working"),
        ]),
    );
    steady.upsert_index_record(
        "terminal",
        "trm-1",
        json!({
            "kind": "shell",
            "state": "running",
            "cwd": "/work/stead",
            "attachable": true,
            "bell_count": 0,
            "output_count": 0
        }),
    );
    steady.seed_terminal(&terminal_id, TerminalSize::new(80, 24).unwrap(), b"$ ");
    let mut driver = start(&steady);
    driver.wait_for(|event| matches!(event, ClientEvent::ThreadLogSnapshot { .. }));

    driver.open_full_screen_terminal(&terminal_id, "Shell");
    steady.wait_for_request(|body| {
        *body
            == RequestBody::ViewActivity {
                object: ViewedObject::Terminal {
                    terminal_id: terminal_id.clone(),
                },
                focused: true,
                last_input: after_now(0),
            }
    });
    // Closing the full-screen terminal closes its View.
    driver.key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL));
    driver.key(KeyCode::Char('x'));
    steady.wait_for_request(|body| {
        *body
            == RequestBody::ViewClose {
                object: ViewedObject::Terminal {
                    terminal_id: terminal_id.clone(),
                },
            }
    });

    // Opening the Subagent View reports Subagent while keeping Thread open (unfocused).
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Char('k'));
    driver.key(KeyCode::Enter);
    steady.wait_for_request(|body| {
        *body
            == RequestBody::ViewActivity {
                object: ViewedObject::Subagent {
                    thread_id: thread_id.clone(),
                    subagent_id: subagent_id.clone(),
                },
                focused: true,
                last_input: after_now(0),
            }
    });
    // Parent Thread stays open, and flips to unfocused once the 1s debounce window elapses.
    driver.tick_at(1_000);
    steady.wait_for_request(|body| {
        *body
            == RequestBody::ViewActivity {
                object: thread("fix"),
                focused: false,
                last_input: after_now(0),
            }
    });
}

#[test]
fn app_keeps_thread_focused_when_sidebar_or_diff_panel_has_keys() {
    let steady = a_steady();
    let terminal_id = TerminalId::new("trm-pane");
    steady.append_thread_log(
        &ThreadId::new("fix"),
        entries([user("m1", "Hello"), started()]),
    );
    let term_record = TerminalRecord {
        id: terminal_id.clone(),
        project_id: Some(ProjectId::new("stead")),
        thread_id: Some(ThreadId::new("fix")),
        kind: TerminalKind::Shell,
        ephemeral: false,
        on_exit: TerminalOnExit::Keep,
        title: None,
        cwd: "/work/stead".to_owned(),
        foreground_program: None,
        size: TerminalSize::new(80, 24).unwrap(),
        state: TerminalState::Running,
        attachable: true,
        bell_count: 0,
        output_count: 0,
    };
    steady.upsert_index_record(
        "terminal",
        "trm-pane",
        serde_json::to_value(term_record).unwrap(),
    );
    let mut open_items = OpenItemsRecord::empty(ProjectId::new("stead"));
    open_items.layouts.insert(
        ThreadId::new("fix"),
        serde_json::from_value(json!({
            "version": 1,
            "revision": 1,
            "conversation_pane": { "terminal": "trm-pane", "visible": true },
            "tabs": []
        }))
        .unwrap(),
    );
    steady.upsert_index_record(
        "open_items",
        "stead",
        serde_json::to_value(open_items).unwrap(),
    );
    steady.seed_terminal(
        &terminal_id,
        TerminalSize::new(80, 24).unwrap(),
        b"shell prompt$ ",
    );
    let mut driver = start(&steady);
    driver.wait_for(|event| matches!(event, ClientEvent::ThreadLogSnapshot { .. }));
    driver.wait_for(|event| matches!(event, ClientEvent::TerminalAttached { .. }));

    // Initially focused on the conversation composer.
    steady.wait_for_request(|body| {
        *body
            == RequestBody::ViewActivity {
                object: thread("fix"),
                focused: true,
                last_input: after_now(0),
            }
    });

    // Open the diff panel (gives Focus::Panel the keys); focused_pane() stays Pane::Conversation.
    common::open_thread::click_on(&mut driver, "diff");
    steady.wait_for_request(|body| matches!(body, RequestBody::ThreadDiff { .. }));
    driver.tick_at(1_100);
    assert!(
        !activity_requests(&steady).iter().any(|body| matches!(
            body,
            RequestBody::ViewActivity {
                object,
                focused: false,
                ..
            } if *object == thread("fix")
        )),
        "expected diff panel focus to keep Thread focused: {:?}",
        activity_requests(&steady)
    );

    // Move focus to the sidebar (Ctrl-w w from diff panel); Thread remains focused.
    driver.key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
    driver.key(KeyCode::Char('w'));
    driver.tick_at(2_200);
    assert!(
        !activity_requests(&steady).iter().any(|body| matches!(
            body,
            RequestBody::ViewActivity {
                object,
                focused: false,
                ..
            } if *object == thread("fix")
        )),
        "expected sidebar focus to keep Thread focused while conversation Pane was last: {:?}",
        activity_requests(&steady)
    );

    // Focusing the conversation's Terminal Pane reports Thread unfocused and Terminal focused.
    common::open_thread::click_on(&mut driver, "shell prompt");
    driver.tick_at(3_300);
    steady.wait_for_request(|body| {
        matches!(
            body,
            RequestBody::ViewActivity {
                object,
                focused: false,
                ..
            } if *object == thread("fix")
        )
    });
    steady.wait_for_request(|body| {
        matches!(
            body,
            RequestBody::ViewActivity {
                object: ViewedObject::Terminal { terminal_id: id },
                focused: true,
                ..
            } if *id == terminal_id
        )
    });

    // Moving to the sidebar while the Terminal Pane was focused last keeps Thread unfocused.
    driver.mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 5,
        row: 12,
        modifiers: KeyModifiers::NONE,
    });
    driver.tick_at(4_400);
    let last_thread_focused = activity_requests(&steady)
        .into_iter()
        .filter_map(|body| match body {
            RequestBody::ViewActivity {
                object, focused, ..
            } if object == thread("fix") => Some(focused),
            _ => None,
        })
        .next_back();
    assert_eq!(last_thread_focused, Some(false));
}
