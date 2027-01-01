//! The composer of a Thread's View against a fake Steady: vim's and emacs's keys, how it looks at
//! each size, the messages it recalls, and the Draft that it keeps at Steady.

mod common;

use common::app_driver::{AppDriver, SteadTui, assert_app_snapshots};
use common::fake_steady::{ENVIRONMENT_ID, FakeSteady};
use common::open_thread::{
    CWD, Log, THREAD, asked, assert_hides, assert_shows, click_on, completed, control, create,
    find, is_response, is_snapshot, patch, send, set_turn, started, text, tool, type_text, user,
};
use ratatui::crossterm::cursor::SetCursorStyle;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Size;
use ratatui::style::{Color, Modifier};
use serde_json::{Value, json};
use stead_cli::app::Exit;
use stead_cli::config::{ClientState, ProjectKey, View};
use stead_client::ClientEvent;
use stead_protocol::environment_index::{IndexChange, IndexRecord};
use stead_protocol::request::{
    ErrorCode, FileSearchMatch, Outcome, RequestBody, RequestError, ResponseBody,
};
use stead_protocol::stream::{Cursor, Epoch};
use stead_protocol::thread_log::{ItemId, ThreadId};

type Driver = AppDriver<SteadTui>;

/// The Thread beside [`THREAD`], which was used less recently.
const OTHER: &str = "01KCRT00000000000000000002";

fn alt(key: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(key), KeyModifiers::ALT)
}

fn press(driver: &mut Driver, keys: impl IntoIterator<Item = KeyCode>) {
    for key in keys {
        driver.key(key);
    }
}

/// Puts a Thread in the index, with this text as its Draft.
fn put_thread(steady: &FakeSteady, id: &str, draft: Option<&str>) {
    steady.upsert_index_record("thread", id, thread_record(id, draft));
}

fn thread_record(id: &str, draft: Option<&str>) -> Value {
    let (title, hour) = if id == THREAD {
        ("Fix the build", "11")
    } else {
        ("Harden CI", "10")
    };
    json!({
        "cwd": CWD,
        "title": title,
        "profile": "claude",
        "project_id": "stead",
        "draft": draft,
        "updated_at": format!("2026-12-24T{hour}:00:00.000Z"),
    })
}

/// A Steady with both Threads, which saves Drafts and takes messages.
fn a_steady() -> FakeSteady {
    let steady = FakeSteady::new();
    let project = json!({ "path": CWD, "title": "stead" });
    steady.upsert_index_record("project", "stead", project);
    for id in [THREAD, OTHER] {
        put_thread(&steady, id, None);
        steady.append_thread_log(&ThreadId::new(id), []);
    }
    steady
}

fn accept_all(steady: &FakeSteady) {
    steady.respond_with(|body, _| {
        Some(Outcome::Result(match body {
            RequestBody::ThreadSetDraft { .. } => ResponseBody::ThreadDraftSet,
            RequestBody::ThreadSend { .. } => ResponseBody::ThreadSent {
                item_id: ItemId::new("sent"),
                queued: true,
            },
            _ => return None,
        }))
    });
}

/// `stead` on the first Thread.
fn open(steady: &FakeSteady) -> Driver {
    let mut driver = AppDriver::new(SteadTui::new(CWD), steady.client());
    driver.wait_for(is_snapshot);
    driver.tick_at(0);
    driver
}

fn is_index_change(event: &ClientEvent) -> bool {
    matches!(event, ClientEvent::EnvironmentIndexChange { .. })
}

fn set_draft(id: &str, text: &str) -> RequestBody {
    RequestBody::ThreadSetDraft {
        thread_id: ThreadId::new(id),
        text: (!text.is_empty()).then(|| text.to_owned()),
        attachments: None,
    }
}

/// Has the driver connect again.
fn connect_again(driver: &mut Driver) {
    driver.client_event(ClientEvent::Disconnected);
    let environment_id = ENVIRONMENT_ID.parse().unwrap();
    driver.client_event(ClientEvent::Connected { environment_id });
}

/// Gives the driver a change of the first Thread's Draft before anything else that is on its way.
fn change_here(driver: &mut Driver, draft: &str) {
    driver.client_event(ClientEvent::EnvironmentIndexChange {
        subscription_id: 1,
        cursor: Cursor {
            epoch: Epoch("01KCRT0000EP0CH00000000001".parse().unwrap()),
            seq: 2,
        },
        change: IndexChange::Upsert {
            record: IndexRecord {
                kind: "thread".to_owned(),
                key: THREAD.to_owned(),
                value: thread_record(THREAD, Some(draft)),
            },
        },
    });
}

/// Gives the driver a whole new index, in which the first Thread has this Draft.
fn start_index_over(driver: &mut Driver, draft: &str) {
    let project = json!({ "path": CWD, "title": "stead" });
    let records = [
        ("project", "stead", project),
        ("thread", THREAD, thread_record(THREAD, Some(draft))),
        ("thread", OTHER, thread_record(OTHER, None)),
    ];
    let records = records.map(|(kind, key, value)| IndexRecord {
        kind: kind.to_owned(),
        key: key.to_owned(),
        value,
    });
    driver.client_event(ClientEvent::EnvironmentIndexSnapshot {
        // The first thing that `stead` subscribes to.
        subscription_id: 1,
        cursor: Cursor {
            epoch: Epoch("01KCRT0000EP0CH00000000001".parse().unwrap()),
            seq: 1,
        },
        records: records.into_iter().collect(),
    });
}

/// Asserts that these are the messages and Drafts that Steady got since the start.
#[track_caller]
fn assert_asked(steady: &FakeSteady, expected: &[RequestBody]) {
    let written = || {
        let mut asked = asked(steady);
        asked.retain(|body| {
            matches!(
                body,
                RequestBody::ThreadSend { .. } | RequestBody::ThreadSetDraft { .. }
            )
        });
        asked
    };
    common::wait_for(|| (written().len() >= expected.len()).then_some(()));
    assert_eq!(written(), expected);
}

/// The first row of the composer.
fn first_row(driver: &Driver) -> String {
    let screen = driver.screen();
    let mut rows = screen.lines().rev();
    let row = rows.find_map(|row| row.split_once("› "));
    let row = row.expect("the composer shows").1;
    row.trim_end_matches('"').trim_end().to_owned()
}

#[test]
fn a_message_is_written_with_vims_keys_and_sent_as_typed() {
    let steady = a_steady();
    accept_all(&steady);
    let mut driver = open(&steady);
    type_text(&mut driver, "# Plan");
    driver.key(control('j'));
    type_text(&mut driver, "- **bold** and `code`");
    driver.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
    type_text(&mut driver, "[ ] a box");
    driver.key(control('j'));
    type_text(&mut driver, "last");
    assert_app_snapshots!(driver, "markdown");
    let shape = |driver: &Driver| driver.cursor().unwrap().1;
    assert_eq!(shape(&driver), SetCursorStyle::DefaultUserShape);

    driver.key(KeyCode::Esc);
    assert_eq!(shape(&driver), SetCursorStyle::SteadyBlock);
    // `C-v` is for pasting, and `Tab` for nothing.
    driver.key(control('v'));
    driver.key(KeyCode::Tab);
    type_text(&mut driver, "bcwthe end");
    driver.key(KeyCode::Esc);
    type_text(&mut driver, "u");
    assert_shows(&driver, "- [ ] last");
    driver.key(control('r'));
    driver.key(KeyCode::Enter);
    let text = "# Plan\n- **bold** and `code`\n- [ ] a box\n- [ ] the end";
    assert_asked(&steady, &[send(text)]);
    // The next message starts in INSERT.
    type_text(&mut driver, "x");
    assert_eq!(first_row(&driver), "x");
}

#[test]
fn esc_goes_to_normal_and_then_to_the_conversation() {
    let steady = a_steady();
    let mut driver = open(&steady);
    type_text(&mut driver, "one two");
    driver.key(KeyCode::Esc);
    // With an operator waiting, it only cancels that.
    type_text(&mut driver, "0d");
    driver.key(KeyCode::Esc);
    type_text(&mut driver, "x");
    assert_eq!(first_row(&driver), "ne two");
    // So does any other key that is bound.
    type_text(&mut driver, "d");
    driver.key(KeyCode::F(1));
    driver.key(KeyCode::Esc);
    type_text(&mut driver, "w");
    assert_eq!(first_row(&driver), "ne two");
    driver.key(KeyCode::Esc);
    assert!(driver.cursor().is_none());
    type_text(&mut driver, "x");
    assert_eq!(first_row(&driver), "ne two");
    // It comes back in INSERT, where the cursor was.
    type_text(&mut driver, "i-");
    assert_eq!(first_row(&driver), "ne -two");
}

#[test]
fn emacss_keys_work_once_the_preset_is_chosen() {
    let steady = a_steady();
    accept_all(&steady);
    let mut driver = open(&steady);
    type_text(&mut driver, "one two");
    driver.save_config("keys.preset = 'emacs'");
    driver.key(control('a'));
    driver.key(alt('d'));
    driver.key(control('e'));
    driver.key(control('y'));
    // It has no modes for Esc to change.
    driver.key(KeyCode::Esc);
    type_text(&mut driver, "!");
    driver.key(KeyCode::Enter);
    assert_asked(&steady, &[send(" twoone!")]);
    // The next Thread's has them too.
    driver.key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::CONTROL));
    type_text(&mut driver, "jone");
    driver.key(control('a'));
    driver.key(control('k'));
    assert_eq!(first_row(&driver), "");
}

#[test]
fn a_long_text_scrolls_in_a_third_of_the_screen() {
    let steady = a_steady();
    let mut driver = open(&steady);
    let lines: Vec<String> = (1..=30).map(|line| format!("line {line}")).collect();
    driver.paste(&lines.join("\n"));
    assert_shows(&driver, "line 30");
    driver.key(KeyCode::Esc);
    type_text(&mut driver, &"k".repeat(15));
    assert_app_snapshots!(driver, "scrolled");
}

#[test]
fn up_recalls_what_the_user_sent_this_thread() {
    let steady = a_steady();
    accept_all(&steady);
    let mut log = Log::new(&steady);
    let mut to_subagent = user("m4", "to the Subagent");
    to_subagent["item"]["scope"] = json!("sub");
    let of_stead = create(
        "m5",
        json!({
            "type": "user_message",
            "text": "from Stead",
            "attachments": [],
            "sender": { "type": "stead", "reasons": [] },
        }),
    );
    let subagent = json!({
        "type": "subagent_started",
        "subagent_id": "sub",
        "description": "Helper",
        "harness_ids": [],
        "status": "completed",
    });
    let relayed = "Pass this message on to the Subagent \"Helper\":\n\nhello";
    log.append([
        user("m1", "first"),
        user("m2", "second"),
        user("m3", "taken back"),
        patch("m3", json!({ "type": "withdraw" })),
        create("s1", subagent),
        to_subagent,
        of_stead,
        user("m6", relayed),
    ]);
    let mut driver = open(&steady);
    type_text(&mut driver, "third");
    // It can be recalled before it is in the conversation, which one that is queued isn't.
    driver.key(KeyCode::Enter);
    type_text(&mut driver, "mine");
    let mut up = |key: KeyCode| {
        driver.key(key);
        first_row(&driver)
    };
    assert_eq!(up(KeyCode::Up), "third");
    assert_eq!(up(KeyCode::Up), "second");
    assert_eq!(up(KeyCode::Up), "first");
    assert_eq!(up(KeyCode::Up), "first");
    assert_eq!(up(KeyCode::Down), "second");
    assert_eq!(up(KeyCode::Down), "third");
    assert_eq!(up(KeyCode::Down), "mine");

    // Once it is, it is there once.
    log.stream(&mut driver, [user("m7", "third")]);
    press(&mut driver, [KeyCode::Up, KeyCode::Up]);
    assert_eq!(first_row(&driver), "second");

    // Another Thread has its own.
    driver.key(alt('J'));
    driver.wait_for(is_snapshot);
    driver.key(KeyCode::Up);
    assert_eq!(first_row(&driver), "");
}

#[test]
fn a_message_that_steady_refuses_comes_back_and_is_no_sent_one() {
    let steady = a_steady();
    let refusal = Outcome::Error(RequestError {
        code: ErrorCode::UnknownThread,
        message: "no".to_owned(),
        details: None,
    });
    steady.respond(send("one"), refusal);
    accept_all(&steady);
    let mut driver = open(&steady);
    type_text(&mut driver, "one");
    driver.key(KeyCode::Enter);
    // The user goes on in another Thread meanwhile, and in this one on another Device.
    driver.key(alt('J'));
    change_here(&mut driver, "two");
    let is_refusal = |event: &ClientEvent| {
        let ClientEvent::Response { outcome, .. } = event else {
            return false;
        };
        matches!(outcome, Outcome::Error(error) if error.code == ErrorCode::UnknownThread)
    };
    driver.wait_for(is_refusal);
    // It is a Draft again, and saved as one.
    assert_asked(&steady, &[send("one"), set_draft(THREAD, "one\ntwo")]);
    driver.key(alt('K'));
    assert_eq!(first_row(&driver), "one");
    press(&mut driver, [KeyCode::Up, KeyCode::Up, KeyCode::Up]);
    assert_eq!(first_row(&driver), "one");
    assert_shows(&driver, "  two");
}

#[test]
fn up_loads_older_messages_as_they_are_asked_for() {
    let steady = a_steady();
    let mut log = Log::new(&steady);
    let calls =
        |from: usize| (from..from + 250).map(|at| tool(&format!("t{at}"), "ls", "completed"));
    log.append([user("m1", "long ago")]);
    log.append(calls(0));
    log.append([user("m2", "later")]);
    log.append(calls(250));
    let mut driver = open(&steady);
    let is_page = |event: &ClientEvent| matches!(event, ClientEvent::ThreadLogPage { .. });
    driver.key(KeyCode::Up);
    assert_eq!(first_row(&driver), "");
    driver.wait_for(is_page);
    assert_eq!(first_row(&driver), "later");
    // It goes on over a page without any.
    driver.key(KeyCode::Up);
    driver.wait_for(is_page);
    assert_eq!(first_row(&driver), "long ago");
    driver.key(KeyCode::Down);
    assert_eq!(first_row(&driver), "later");
}

#[test]
fn the_draft_is_saved_after_a_pause_and_when_the_focus_leaves() {
    let steady = a_steady();
    accept_all(&steady);
    let mut driver = open(&steady);
    type_text(&mut driver, "one");
    driver.tick_at(300);
    type_text(&mut driver, " two");
    driver.tick_at(700);
    let mut expected = Vec::new();
    // Not yet: what is asked for comes in order, and the first is of both words.
    driver.tick_at(800);
    expected.push(set_draft(THREAD, "one two"));
    assert_asked(&steady, &expected);
    // Nothing changed, so nothing is saved.
    driver.tick_at(2000);

    // Leaving the composer saves at once, and NORMAL is still in it.
    type_text(&mut driver, " three");
    driver.key(KeyCode::Esc);
    type_text(&mut driver, "x");
    driver.key(KeyCode::Esc);
    expected.push(set_draft(THREAD, "one two thre"));
    assert_asked(&steady, &expected);
    // So does leaving the terminal, or for another Thread.
    type_text(&mut driver, "A!");
    driver.key(KeyCode::Esc);
    type_text(&mut driver, "i?");
    driver.focus(false);
    expected.push(set_draft(THREAD, "one two thr?e"));
    assert_asked(&steady, &expected);
    driver.focus(true);
    driver.key(KeyCode::Backspace);
    driver.key(alt('J'));
    expected.push(set_draft(THREAD, "one two thre"));
    assert_asked(&steady, &expected);
    // And quitting.
    type_text(&mut driver, "bye");
    driver.key(control(' '));
    type_text(&mut driver, "d");
    assert_eq!(driver.app().exit, Some(Exit::Quit));
    expected.push(set_draft(OTHER, "bye"));
    assert_asked(&steady, &expected);
}

#[test]
fn the_draft_is_there_when_the_thread_opens_and_gone_once_it_is_sent() {
    let steady = a_steady();
    accept_all(&steady);
    put_thread(&steady, THREAD, Some("- one\n- two"));
    let mut driver = open(&steady);
    assert_app_snapshots!(driver, "draft");
    type_text(&mut driver, "!");
    driver.key(KeyCode::Enter);
    assert_eq!(first_row(&driver), "");
    // The sidebar doesn't wait for Steady to say so.
    assert_hides(&driver, "Draft");
    let mut expected = vec![set_draft(THREAD, ""), send("- one\n- two!")];
    assert_asked(&steady, &expected);

    // Until Steady has the message, `C-c` would stop the Turn it starts.
    let is_sent = |event: &ClientEvent| {
        let ClientEvent::Response { outcome, .. } = event else {
            return false;
        };
        matches!(outcome, Outcome::Result(ResponseBody::ThreadSent { .. }))
    };
    driver.wait_for(is_sent);
    // Clearing the composer clears it too, and can be undone.
    type_text(&mut driver, "three");
    driver.tick_at(1000);
    driver.key(control('c'));
    driver.key(control('c'));
    assert_eq!(first_row(&driver), "");
    expected.extend([set_draft(THREAD, "three"), set_draft(THREAD, "")]);
    assert_asked(&steady, &expected);
    type_text(&mut driver, "u");
    assert_eq!(first_row(&driver), "three");
}

#[test]
fn a_draft_changed_elsewhere_shows_unless_it_was_changed_here_too() {
    let steady = a_steady();
    accept_all(&steady);
    put_thread(&steady, OTHER, Some("old"));
    let mut driver = open(&steady);
    let change = |driver: &mut Driver, id: &str, draft: &str| {
        put_thread(&steady, id, Some(draft).filter(|it| !it.is_empty()));
        driver.wait_for(is_index_change);
    };
    change(&mut driver, THREAD, "from the laptop");
    assert_eq!(first_row(&driver), "from the laptop");
    // It was sent there.
    change(&mut driver, THREAD, "");
    assert_eq!(first_row(&driver), "");
    // Moving the cursor changes nothing here.
    type_text(&mut driver, "from here");
    driver.tick_at(1000);
    assert_asked(&steady, &[set_draft(THREAD, "from here")]);
    driver.wait_for(is_response);
    change(&mut driver, THREAD, "from here");
    driver.key(KeyCode::Left);
    change(&mut driver, THREAD, "from the laptop");
    assert_eq!(first_row(&driver), "from the laptop");
    // What was typed here wins, and is saved over the other.
    type_text(&mut driver, "!");
    change(&mut driver, THREAD, "from the phone");
    assert_eq!(first_row(&driver), "from the laptop!");
    driver.tick_at(2000);
    let expected = [
        set_draft(THREAD, "from here"),
        set_draft(THREAD, "from the laptop!"),
    ];
    assert_asked(&steady, &expected);

    // The same goes for a Thread that was left.
    driver.key(alt('J'));
    driver.wait_for(is_snapshot);
    assert_eq!(first_row(&driver), "old");
    driver.key(alt('K'));
    driver.wait_for(is_snapshot);
    change(&mut driver, OTHER, "new");
    driver.key(alt('J'));
    driver.wait_for(is_snapshot);
    assert_eq!(first_row(&driver), "new");
}

#[test]
fn the_records_of_what_was_saved_from_here_change_nothing() {
    let steady = a_steady();
    accept_all(&steady);
    let mut driver = open(&steady);
    type_text(&mut driver, "one");
    driver.tick_at(1000);
    type_text(&mut driver, " two");
    driver.tick_at(2000);
    // Steady answers before it sends the records.
    driver.wait_for(is_response);
    driver.wait_for(is_response);
    put_thread(&steady, THREAD, Some("one"));
    driver.wait_for(is_index_change);
    assert_eq!(first_row(&driver), "one two");
    put_thread(&steady, THREAD, Some("one two"));
    driver.wait_for(is_index_change);
    assert_eq!(first_row(&driver), "one two");
    // One from another Device after them does.
    put_thread(&steady, THREAD, Some("one"));
    driver.wait_for(is_index_change);
    assert_eq!(first_row(&driver), "one");
    driver.tick_at(3000);
    let expected = [set_draft(THREAD, "one"), set_draft(THREAD, "one two")];
    assert_asked(&steady, &expected);
}

#[test]
fn a_draft_that_steady_refuses_stays_and_is_tried_again_once_it_changes() {
    let steady = a_steady();
    let refusal = Outcome::Error(RequestError {
        code: ErrorCode::InvalidMessage,
        message: "the disk is full".to_owned(),
        details: None,
    });
    steady.respond(set_draft(THREAD, "one"), refusal);
    accept_all(&steady);
    let mut driver = open(&steady);
    type_text(&mut driver, "one");
    driver.tick_at(1000);
    driver.wait_for(is_response);
    assert_shows(&driver, "The Draft isn't saved: the disk is full");
    // Its record changes in something else.
    put_thread(&steady, THREAD, None);
    driver.wait_for(is_index_change);
    assert_eq!(first_row(&driver), "one");
    driver.tick_at(2000);
    type_text(&mut driver, "!");
    driver.tick_at(3000);
    let expected = [set_draft(THREAD, "one"), set_draft(THREAD, "one!")];
    assert_asked(&steady, &expected);
}

#[test]
fn a_save_that_changes_nothing_at_steady_keeps_no_other_device_out() {
    let steady = a_steady();
    let refuse = |text: &str| {
        let refusal = Outcome::Error(RequestError {
            code: ErrorCode::InvalidMessage,
            message: "too long".to_owned(),
            details: None,
        });
        steady.respond(set_draft(THREAD, text), refusal);
    };
    refuse("a");
    refuse("bc");
    accept_all(&steady);
    let mut driver = open(&steady);
    let change = |driver: &mut Driver, draft: &str| {
        put_thread(&steady, THREAD, Some(draft).filter(|it| !it.is_empty()));
        driver.wait_for(is_index_change);
    };
    // The first is refused, so clearing it leaves the record as it is, and no change comes of it.
    type_text(&mut driver, "a");
    driver.tick_at(1000);
    driver.key(KeyCode::Backspace);
    let mut expected = vec![set_draft(THREAD, "a"), set_draft(THREAD, "")];
    assert_asked(&steady, &expected);
    driver.wait_for(is_response);
    driver.wait_for(is_response);
    change(&mut driver, "from the laptop");
    assert_eq!(first_row(&driver), "from the laptop");
    change(&mut driver, "");

    // The same between two saves of one text, whose only change comes after all the answers.
    type_text(&mut driver, "b");
    driver.tick_at(2000);
    type_text(&mut driver, "c");
    driver.tick_at(3000);
    driver.key(KeyCode::Backspace);
    driver.tick_at(4000);
    expected.extend(["b", "bc", "b"].map(|text| set_draft(THREAD, text)));
    assert_asked(&steady, &expected);
    for _ in 0..3 {
        driver.wait_for(is_response);
    }
    change(&mut driver, "b");
    assert_eq!(first_row(&driver), "b");
    change(&mut driver, "from the phone");
    assert_eq!(first_row(&driver), "from the phone");
}

#[test]
fn a_refused_save_does_not_hide_that_the_next_one_changed_nothing() {
    let steady = a_steady();
    let refusal = Outcome::Error(RequestError {
        code: ErrorCode::InvalidMessage,
        message: "too long".to_owned(),
        details: None,
    });
    steady.respond(set_draft(THREAD, "bc"), refusal);
    accept_all(&steady);
    let mut driver = open(&steady);
    type_text(&mut driver, "b");
    driver.tick_at(1000);
    type_text(&mut driver, "c");
    driver.tick_at(2000);
    driver.key(KeyCode::Backspace);
    driver.tick_at(3000);
    // Another Device had saved the same text, so none of the three changes anything.
    change_here(&mut driver, "b");
    for _ in 0..3 {
        driver.wait_for(is_response);
    }
    change_here(&mut driver, "from the phone");
    assert_eq!(first_row(&driver), "from the phone");
}

#[test]
fn a_draft_changed_elsewhere_while_disconnected_shows_unless_it_was_changed_here_too() {
    for (here, shown) in [("", "from the laptop"), ("!", "mine!")] {
        // The answer to the save can get lost with the connection. It comes again after it, but
        // the change that Steady had made for it doesn't.
        for is_answered in [true, false] {
            let steady = a_steady();
            accept_all(&steady);
            let mut driver = open(&steady);
            type_text(&mut driver, "mine");
            driver.tick_at(1000);
            if is_answered {
                driver.wait_for(is_response);
            }
            driver.client_event(ClientEvent::Disconnected);
            type_text(&mut driver, here);
            connect_again(&mut driver);
            start_index_over(&mut driver, "from the laptop");
            if !is_answered {
                driver.wait_for(is_response);
                assert_eq!(first_row(&driver), format!("mine{here}"));
                driver.draw_changes(|_| {});
                // Its record would be here by now.
                driver.tick_at(1500);
                let mut is_drawn = false;
                driver.draw_changes(|_| is_drawn = true);
                assert_eq!(is_drawn, here.is_empty());
            }
            assert_eq!(first_row(&driver), shown, "{here:?} {is_answered}");
            driver.tick_at(3000);
            let mut expected = vec![set_draft(THREAD, "mine")];
            expected.extend((!here.is_empty()).then(|| set_draft(THREAD, shown)));
            assert_asked(&steady, &expected);
            // Nothing keeps the next change out.
            if here.is_empty() {
                put_thread(&steady, THREAD, Some("from the phone"));
                driver.wait_for(is_index_change);
                assert_eq!(first_row(&driver), "from the phone");
            }
        }
    }
}

#[test]
fn a_draft_that_got_lost_with_the_connection_stays_while_it_is_saved_again() {
    let steady = a_steady();
    accept_all(&steady);
    let mut driver = open(&steady);
    type_text(&mut driver, "mine");
    driver.tick_at(1000);
    // Steady never got it, as its record shows.
    connect_again(&mut driver);
    start_index_over(&mut driver, "");
    driver.wait_for(is_response);
    assert_eq!(first_row(&driver), "mine");
    put_thread(&steady, THREAD, Some("mine"));
    driver.wait_for(is_index_change);
    assert_eq!(first_row(&driver), "mine");
    put_thread(&steady, THREAD, Some("from the laptop"));
    driver.wait_for(is_index_change);
    assert_eq!(first_row(&driver), "from the laptop");
    driver.tick_at(2000);
    assert_asked(&steady, &[set_draft(THREAD, "mine")]);
}

#[test]
fn a_draft_saved_before_the_connection_was_lost_gives_way_to_the_record_there_is() {
    let steady = a_steady();
    accept_all(&steady);
    let mut driver = open(&steady);
    type_text(&mut driver, "mine");
    driver.tick_at(1000);
    driver.tick_at(1300);
    connect_again(&mut driver);
    // Steady had saved it, and another Device has cleared it since.
    start_index_over(&mut driver, "");
    driver.wait_for(is_response);
    // The record of it may still come.
    driver.tick_at(1700);
    assert_eq!(first_row(&driver), "mine");
    driver.tick_at(1800);
    assert_eq!(first_row(&driver), "");
    driver.tick_at(3000);
    assert_asked(&steady, &[set_draft(THREAD, "mine")]);
    driver.key(KeyCode::Esc);
    type_text(&mut driver, "u");
    assert_eq!(first_row(&driver), "mine");
}

#[test]
fn a_draft_written_while_disconnected_stays_once_it_is_saved() {
    let steady = a_steady();
    accept_all(&steady);
    let mut driver = open(&steady);
    type_text(&mut driver, "mine");
    driver.tick_at(1000);
    driver.wait_for(is_response);
    driver.client_event(ClientEvent::Disconnected);
    type_text(&mut driver, "!");
    driver.tick_at(2000);
    // It is saved before the index comes.
    connect_again(&mut driver);
    start_index_over(&mut driver, "from the laptop");
    driver.wait_for(is_response);
    assert_eq!(first_row(&driver), "mine!");
    type_text(&mut driver, "?");
    put_thread(&steady, THREAD, Some("mine!"));
    driver.wait_for(is_index_change);
    assert_eq!(first_row(&driver), "mine!?");
    driver.tick_at(3000);
    let expected = ["mine", "mine!", "mine!?"].map(|text| set_draft(THREAD, text));
    assert_asked(&steady, &expected);
}

#[test]
fn a_save_that_may_have_been_done_before_keeps_no_other_device_out() {
    // What Steady is asked for before the connection is lost, whether the first is refused, and the
    // record that comes after it, if it starts its index over.
    let cases: [(&[&str], bool, Option<&str>); 3] = [
        // It saved the text, and another Device cleared it again.
        (&["mine"], false, Some("")),
        // The same after two of them, the first of which is like the record.
        (&["", "mine"], false, Some("")),
        // Nothing changed, since the first was refused. The missed changes come one by one.
        (&["mine", ""], true, None),
    ];
    for (saves, is_refused, record) in cases {
        let steady = a_steady();
        if is_refused {
            let refusal = Outcome::Error(RequestError {
                code: ErrorCode::InvalidMessage,
                message: "too long".to_owned(),
                details: None,
            });
            steady.respond(set_draft(THREAD, saves[0]), refusal);
        }
        accept_all(&steady);
        let first = if saves[0].is_empty() { "old" } else { "" };
        put_thread(&steady, THREAD, Some(first));
        let mut driver = open(&steady);
        for (at, text) in saves.iter().enumerate() {
            driver.key(KeyCode::Esc);
            type_text(&mut driver, "cc");
            type_text(&mut driver, text);
            driver.tick_at(1000 * (i64::try_from(at).unwrap() + 1));
        }
        let expected: Vec<_> = saves.iter().map(|text| set_draft(THREAD, text)).collect();
        assert_asked(&steady, &expected);
        if is_refused {
            driver.wait_for(is_response);
        }
        connect_again(&mut driver);
        match record {
            Some(record) => start_index_over(&mut driver, record),
            None => change_here(&mut driver, "from the laptop"),
        }
        let answers = saves.len() - usize::from(is_refused);
        for _ in 0..answers {
            driver.wait_for(is_response);
        }
        change_here(&mut driver, "from the phone");
        assert_eq!(first_row(&driver), *saves.last().unwrap(), "{saves:?}");
        driver.tick_at(1000 * i64::try_from(saves.len()).unwrap() + 500);
        assert_eq!(first_row(&driver), "from the phone", "{saves:?}");
        driver.tick_at(9000);
        assert_asked(&steady, &expected);
    }

    // The next save may change nothing either: the text is cleared here as well.
    let steady = a_steady();
    accept_all(&steady);
    let mut driver = open(&steady);
    type_text(&mut driver, "a");
    driver.tick_at(1000);
    connect_again(&mut driver);
    start_index_over(&mut driver, "");
    driver.wait_for(is_response);
    driver.key(KeyCode::Backspace);
    driver.wait_for(is_response);
    change_here(&mut driver, "from the phone");
    assert_eq!(first_row(&driver), "");
    driver.tick_at(1500);
    assert_eq!(first_row(&driver), "from the phone");
    assert_asked(&steady, &[set_draft(THREAD, "a"), set_draft(THREAD, "")]);
}

#[test]
fn a_remote_change_does_not_drain_unanswered_or_later_saves() {
    for answered_first in [false, true] {
        let steady = a_steady();
        accept_all(&steady);
        put_thread(&steady, THREAD, Some("old"));
        let mut driver = open(&steady);
        type_text(&mut driver, "!");
        driver.tick_at(1000);
        driver.key(KeyCode::Esc);
        type_text(&mut driver, "cc");
        let expected = [set_draft(THREAD, "old!"), set_draft(THREAD, "")];
        assert_asked(&steady, &expected);
        if answered_first {
            driver.wait_for(is_response);
            driver.wait_for(is_response);
        }
        // Another Device cleared the Draft before our first save's record arrived.
        change_here(&mut driver, "");
        if !answered_first {
            driver.wait_for(is_response);
            driver.wait_for(is_response);
        }
        // The record of our first save must not resurrect the deleted text.
        change_here(&mut driver, "old!");
        assert_eq!(first_row(&driver), "", "answered_first={answered_first}");
        change_here(&mut driver, "");
        assert_eq!(first_row(&driver), "", "answered_first={answered_first}");
        change_here(&mut driver, "from the laptop");
        assert_eq!(
            first_row(&driver),
            "from the laptop",
            "answered_first={answered_first}"
        );
        driver.tick_at(3000);
        assert_asked(&steady, &expected);
    }
}

#[test]
fn a_remote_change_matching_a_save_does_not_misattribute_later_answers() {
    // Third save refused after another Device saved "b" ahead of all three answers.
    let steady = a_steady();
    let mut seen_b = 0usize;
    steady.respond_with(move |body, _| {
        let RequestBody::ThreadSetDraft { text, .. } = body else {
            return None;
        };
        if text.as_deref() == Some("b") {
            seen_b += 1;
            if seen_b == 2 {
                return Some(Outcome::Error(RequestError {
                    code: ErrorCode::InvalidMessage,
                    message: "too long".to_owned(),
                    details: None,
                }));
            }
        }
        Some(Outcome::Result(ResponseBody::ThreadDraftSet))
    });
    let mut driver = open(&steady);
    type_text(&mut driver, "b");
    driver.tick_at(1000);
    type_text(&mut driver, "c");
    driver.tick_at(2000);
    driver.key(KeyCode::Backspace);
    driver.tick_at(3000);
    let expected = ["b", "bc", "b"].map(|text| set_draft(THREAD, text));
    assert_asked(&steady, &expected);
    change_here(&mut driver, "b");
    for _ in 0..3 {
        driver.wait_for(is_response);
    }
    change_here(&mut driver, "bc");
    // The refused third save must not remain stuck in `saving.asked`.
    type_text(&mut driver, "c");
    driver.tick_at(4000);
    assert_asked(&steady, &expected);
    change_here(&mut driver, "from the phone");
    assert_eq!(first_row(&driver), "from the phone");

    // Disconnect before the third save is answered, with a Snapshot that only has the second.
    let steady = a_steady();
    accept_all(&steady);
    let mut driver = open(&steady);
    type_text(&mut driver, "b");
    driver.tick_at(1000);
    type_text(&mut driver, "c");
    driver.tick_at(2000);
    driver.key(KeyCode::Backspace);
    driver.tick_at(3000);
    assert_asked(&steady, &expected);
    change_here(&mut driver, "b");
    driver.wait_for(is_response);
    driver.wait_for(is_response);
    connect_again(&mut driver);
    start_index_over(&mut driver, "bc");
    assert_eq!(first_row(&driver), "b");
    driver.wait_for(is_response);
    change_here(&mut driver, "b");
    assert_eq!(first_row(&driver), "b");
    change_here(&mut driver, "from the phone");
    assert_eq!(first_row(&driver), "from the phone");
    driver.tick_at(5000);
    assert_asked(&steady, &expected);
}

#[test]
fn a_retried_save_followed_by_a_clear_does_not_resurrect_stale_text() {
    for cleared_before_disconnect in [true, false] {
        let steady = a_steady();
        accept_all(&steady);
        let mut driver = open(&steady);
        type_text(&mut driver, "a");
        driver.tick_at(1000);
        if cleared_before_disconnect {
            driver.key(KeyCode::Backspace);
            assert_asked(&steady, &[set_draft(THREAD, "a"), set_draft(THREAD, "")]);
        } else {
            assert_asked(&steady, &[set_draft(THREAD, "a")]);
        }
        connect_again(&mut driver);
        start_index_over(&mut driver, "");
        driver.wait_for(is_response);
        if !cleared_before_disconnect {
            driver.key(KeyCode::Backspace);
        }
        driver.wait_for(is_response);
        // Steady applied both fresh: the first record must not refill the cleared composer.
        change_here(&mut driver, "a");
        assert_eq!(
            first_row(&driver),
            "",
            "cleared_before_disconnect={cleared_before_disconnect}"
        );
        change_here(&mut driver, "");
        assert_eq!(
            first_row(&driver),
            "",
            "cleared_before_disconnect={cleared_before_disconnect}"
        );
        change_here(&mut driver, "from the laptop");
        assert_eq!(
            first_row(&driver),
            "from the laptop",
            "cleared_before_disconnect={cleared_before_disconnect}"
        );
        driver.tick_at(3000);
        assert_asked(&steady, &[set_draft(THREAD, "a"), set_draft(THREAD, "")]);
    }
}

#[test]
fn a_retried_save_waits_for_its_record_before_taking_an_earlier_remote_change() {
    let steady = a_steady();
    accept_all(&steady);
    let mut driver = open(&steady);
    type_text(&mut driver, "my");
    driver.key(KeyCode::Esc);
    type_text(&mut driver, "a mine");
    driver.tick_at(1000);
    assert_asked(&steady, &[set_draft(THREAD, "my mine")]);
    connect_again(&mut driver);
    // Steady handled our retried save after another Device's change, so its response arrives
    // before the remote change and our own change.
    driver.wait_for(is_response);
    change_here(&mut driver, "from the laptop");
    assert_eq!(first_row(&driver), "my mine");
    change_here(&mut driver, "my mine");
    assert_eq!(first_row(&driver), "my mine");
    // Undo was not polluted by a transient replacement with the remote text.
    driver.key(KeyCode::Esc);
    type_text(&mut driver, "u");
    assert_eq!(first_row(&driver), "my");
    driver.key(control('r'));
    assert_eq!(first_row(&driver), "my mine");
    driver.tick_at(2000);
    assert_eq!(first_row(&driver), "my mine");
    change_here(&mut driver, "from the phone");
    assert_eq!(first_row(&driver), "from the phone");
    driver.tick_at(4000);
    assert_asked(&steady, &[set_draft(THREAD, "my mine")]);
}

#[test]
fn an_uncertain_save_does_not_expire_while_disconnected_and_resets_its_wait_on_reconnect() {
    for stale in ["", "remote"] {
        for change_arrives in [true, false] {
            let steady = a_steady();
            accept_all(&steady);
            let mut driver = open(&steady);
            type_text(&mut driver, "hello");
            driver.tick_at(1000);
            assert_asked(&steady, &[set_draft(THREAD, "hello")]);
            // First disconnect leaves the save uncertain once its answer arrives.
            connect_again(&mut driver);
            driver.wait_for(is_response);
            if !stale.is_empty() {
                change_here(&mut driver, stale);
                assert_eq!(
                    first_row(&driver),
                    "hello",
                    "stale={stale:?} change_arrives={change_arrives}"
                );
            }
            // Almost the whole RECORD_AFTER window passes before the connection drops again.
            driver.tick_at(1400);
            assert_eq!(first_row(&driver), "hello");
            driver.client_event(ClientEvent::Disconnected);
            // Staying disconnected past RECORD_AFTER must not overwrite the composer with the
            // stale index record.
            driver.tick_at(2000);
            assert_eq!(
                first_row(&driver),
                "hello",
                "stale={stale:?} change_arrives={change_arrives}"
            );
            driver.tick_at(2500);
            assert_eq!(
                first_row(&driver),
                "hello",
                "stale={stale:?} change_arrives={change_arrives}"
            );
            let environment_id = ENVIRONMENT_ID.parse().unwrap();
            driver.client_event(ClientEvent::Connected { environment_id });
            // Reconnecting gets a full RECORD_AFTER window rather than the 100 ms left from before.
            driver.tick_at(2900);
            assert_eq!(
                first_row(&driver),
                "hello",
                "stale={stale:?} change_arrives={change_arrives}"
            );
            if change_arrives {
                change_here(&mut driver, "hello");
                driver.tick_at(3500);
                assert_eq!(
                    first_row(&driver),
                    "hello",
                    "stale={stale:?} change_arrives={change_arrives}"
                );
            } else {
                driver.tick_at(3000);
                assert_eq!(
                    first_row(&driver),
                    stale,
                    "stale={stale:?} change_arrives={change_arrives}"
                );
            }
            change_here(&mut driver, "from the laptop");
            assert_eq!(
                first_row(&driver),
                "from the laptop",
                "stale={stale:?} change_arrives={change_arrives}"
            );
            assert_asked(&steady, &[set_draft(THREAD, "hello")]);
        }
    }
}

#[test]
fn a_remote_change_behind_an_uncertain_prefix_does_not_drain_it_or_deadlock() {
    for cleared_before_disconnect in [true, false] {
        for prefix_applied_fresh in [true, false] {
            let steady = a_steady();
            accept_all(&steady);
            put_thread(&steady, THREAD, Some("old"));
            let mut driver = open(&steady);
            type_text(&mut driver, "!");
            driver.tick_at(1000);
            if cleared_before_disconnect {
                driver.key(KeyCode::Esc);
                type_text(&mut driver, "cc");
                assert_asked(&steady, &[set_draft(THREAD, "old!"), set_draft(THREAD, "")]);
                connect_again(&mut driver);
                driver.wait_for(is_response);
                driver.wait_for(is_response);
            } else {
                assert_asked(&steady, &[set_draft(THREAD, "old!")]);
                connect_again(&mut driver);
                driver.wait_for(is_response);
                driver.key(KeyCode::Esc);
                type_text(&mut driver, "cc");
                assert_asked(&steady, &[set_draft(THREAD, "old!"), set_draft(THREAD, "")]);
                driver.wait_for(is_response);
            }
            // Advance past or near RECORD_AFTER before the matching change arrives to verify that
            // matching behind the uncertain prefix resets the wait timer.
            let before_remote = if cleared_before_disconnect {
                1400
            } else {
                1600
            };
            driver.tick_at(before_remote);
            assert_eq!(first_row(&driver), "");
            // Another Device cleared to "" before our queued records arrived (or our "" arrived
            // after a deduped "old!").
            change_here(&mut driver, "");
            assert_eq!(first_row(&driver), "");
            driver.tick_at(before_remote + 200);
            assert_eq!(first_row(&driver), "");
            if prefix_applied_fresh {
                // Our freshly committed "old!" and "" must still match in order without
                // resurrecting "old!".
                change_here(&mut driver, "old!");
                assert_eq!(
                    first_row(&driver),
                    "",
                    "cleared_before_disconnect={cleared_before_disconnect}"
                );
                change_here(&mut driver, "");
                assert_eq!(
                    first_row(&driver),
                    "",
                    "cleared_before_disconnect={cleared_before_disconnect}"
                );
                change_here(&mut driver, "from the laptop");
                assert_eq!(
                    first_row(&driver),
                    "from the laptop",
                    "cleared_before_disconnect={cleared_before_disconnect}"
                );
            } else {
                // When the uncertain prefix was deduped so no more own changes arrive, the saves
                // still settle together after RECORD_AFTER and let remote changes through.
                change_here(&mut driver, "from the laptop");
                assert_eq!(
                    first_row(&driver),
                    "",
                    "cleared_before_disconnect={cleared_before_disconnect}"
                );
                driver.tick_at(before_remote + 499);
                assert_eq!(
                    first_row(&driver),
                    "",
                    "cleared_before_disconnect={cleared_before_disconnect}"
                );
                driver.tick_at(before_remote + 500);
                assert_eq!(
                    first_row(&driver),
                    "from the laptop",
                    "cleared_before_disconnect={cleared_before_disconnect}"
                );
            }
            driver.tick_at(4000);
            assert_asked(&steady, &[set_draft(THREAD, "old!"), set_draft(THREAD, "")]);
        }
    }
}

#[test]
fn a_draft_cleared_elsewhere_is_gone_while_an_empty_message_is_recalled() {
    let steady = a_steady();
    accept_all(&steady);
    // Such as one that was only an image.
    Log::new(&steady).append([user("m1", "")]);
    put_thread(&steady, THREAD, Some("mine"));
    let mut driver = open(&steady);
    driver.key(KeyCode::Up);
    assert_eq!(first_row(&driver), "");
    put_thread(&steady, THREAD, None);
    driver.wait_for(is_index_change);
    driver.key(KeyCode::Down);
    assert_eq!(first_row(&driver), "");
    driver.tick_at(1000);
    driver.focus(false);
    assert_asked(&steady, &[]);
}

#[test]
fn a_recalled_message_does_not_take_the_place_of_the_draft() {
    let steady = a_steady();
    accept_all(&steady);
    Log::new(&steady).append([user("m1", "sent before")]);
    let mut driver = open(&steady);
    type_text(&mut driver, "mine");
    driver.key(KeyCode::Up);
    assert_eq!(first_row(&driver), "sent before");
    driver.tick_at(1000);
    let mut expected = vec![set_draft(THREAD, "mine")];
    assert_asked(&steady, &expected);
    // Once it is changed, it is one.
    type_text(&mut driver, "!");
    driver.tick_at(2000);
    expected.push(set_draft(THREAD, "sent before!"));
    assert_asked(&steady, &expected);
}

#[test]
fn a_draft_written_without_a_connection_is_saved_with_the_next_one() {
    let steady = a_steady();
    accept_all(&steady);
    let mut driver = open(&steady);
    driver.client_event(ClientEvent::Disconnected);
    type_text(&mut driver, "offline");
    driver.tick_at(1000);
    driver.key(alt('J'));
    type_text(&mut driver, "too");
    driver.tick_at(2000);
    steady.disconnect_clients();
    driver.wait_for(|event| matches!(event, ClientEvent::Connected { .. }));
    let expected = [set_draft(THREAD, "offline"), set_draft(OTHER, "too")];
    assert_asked(&steady, &expected);
}

#[test]
fn text_without_a_thread_joins_the_draft_of_the_next() {
    let steady = a_steady();
    accept_all(&steady);
    put_thread(&steady, OTHER, Some("theirs"));
    let mut driver = open(&steady);
    type_text(&mut driver, "mine");
    steady.delete_index_record("thread", THREAD);
    driver.wait_for(is_index_change);
    assert_shows(&driver, "The Thread was deleted");
    driver.key(alt('J'));
    assert_eq!(first_row(&driver), "theirs");
    assert_shows(&driver, "  mine");
    driver.tick_at(1000);
    assert_asked(&steady, &[set_draft(OTHER, "theirs\nmine")]);
}

#[test]
fn what_is_written_to_a_subagent_is_no_draft_and_recalls_nothing() {
    let steady = a_steady();
    accept_all(&steady);
    let mut log = Log::new(&steady);
    let subagent = json!({
        "type": "subagent_started",
        "subagent_id": "sub",
        "description": "Helper",
        "harness_ids": [],
        "status": "completed",
    });
    let entries: [Value; 2] = [user("m1", "to the Thread"), create("s1", subagent)];
    log.append(entries);
    let mut driver = open(&steady);
    type_text(&mut driver, "for the Thread");
    press(&mut driver, [KeyCode::Esc, KeyCode::Esc, KeyCode::Enter]);
    assert_shows(&driver, "via parent");
    type_text(&mut driver, "i");
    driver.key(KeyCode::Up);
    assert_eq!(first_row(&driver), "");
    type_text(&mut driver, "for the Subagent");
    driver.tick_at(1000);
    press(&mut driver, [KeyCode::Esc, KeyCode::Esc]);
    type_text(&mut driver, "h");
    assert_eq!(first_row(&driver), "for the Thread");
    driver.tick_at(2000);
    driver.focus(false);
    assert_asked(&steady, &[set_draft(THREAD, "for the Thread")]);
}

fn thread_record_with(
    profile: &str,
    harness: &str,
    capabilities: &[&str],
    commands: Value,
    suggested_reply: Option<&str>,
) -> Value {
    json!({
        "cwd": CWD,
        "title": "Fix the build",
        "profile": profile,
        "harness": harness,
        "project_id": "stead",
        "capabilities": capabilities,
        "commands": commands,
        "suggested_reply": suggested_reply,
        "updated_at": "2026-12-24T11:00:00.000Z",
    })
}

fn sample_commands() -> Value {
    json!([
        { "name": "clear", "kind": "command", "description": "Harness clear should lose" },
        { "name": "compact", "kind": "command", "description": "Summarise the conversation to free up context" },
        { "name": "goal", "kind": "command", "description": "Keep working across Turns until a condition is met" },
        { "name": "theme", "kind": "command", "description": "Change TUI theme" },
        { "name": "vim", "kind": "command", "description": "Toggle vim keys" },
        { "name": "login", "kind": "command", "description": "Sign in interactively" },
        { "name": "help", "kind": "command", "description": "Harness help" },
        { "name": "resume", "kind": "command", "description": "Resume another session" },
        { "name": "tdd", "kind": "skill", "description": "Test-driven development workflow" },
        { "name": "review", "kind": "command", "description": "Review a pull request" },
    ])
}

fn cell_style_of(driver: &mut Driver, needle: &str) -> (Color, Color, Modifier) {
    let buffer = driver.buffer();
    for y in 0..buffer.area.height {
        let line: String = (0..buffer.area.width)
            .map(|x| buffer[(x, y)].symbol())
            .collect();
        if let Some(byte) = line.find(needle) {
            let x = u16::try_from(line[..byte].chars().count()).unwrap();
            let cell = &buffer[(x, y)];
            return (cell.fg, cell.bg, cell.modifier);
        }
    }
    panic!("no {needle:?} in:\n{}", driver.screen());
}

fn open_with_record(steady: &FakeSteady, record: Value) -> Driver {
    let project = json!({ "path": CWD, "title": "stead" });
    steady.upsert_index_record("project", "stead", project);
    steady.upsert_index_record("thread", THREAD, record);
    steady.append_thread_log(&ThreadId::new(THREAD), []);
    open(steady)
}

#[test]
fn slash_popover_lists_stead_commands_first_wins_clashes_and_hides_tui_only() {
    let steady = FakeSteady::new();
    accept_all(&steady);
    let record = thread_record_with("claude", "claude", &[], sample_commands(), None);
    let mut driver = open_with_record(&steady, record);
    type_text(&mut driver, "/");

    driver.resize(Size::new(120, 40));
    assert_shows(&driver, "Commands and skills");
    assert_shows(&driver, "1/7");
    assert_shows(&driver, "Change the model for this Thread");
    assert_shows(&driver, "Start a Fresh session");
    assert_shows(&driver, "Stead");
    assert_shows(&driver, "Claude");
    assert_shows(&driver, "Claude skill");
    assert_shows(&driver, "compact");
    assert_shows(&driver, "goal");
    assert_hides(&driver, "Harness clear should lose");
    for hidden in [
        "Change TUI theme",
        "Toggle vim keys",
        "Sign in interactively",
        "Harness help",
        "Resume another session",
    ] {
        assert_hides(&driver, hidden);
    }

    // Source column shows at 120x40 (84 cells inside) and hides under 60 cells inside.
    assert_app_snapshots!(&mut driver, "popover_commands");
    driver.resize(Size::new(80, 24));
    assert_hides(&driver, "Claude skill");
    driver.resize(Size::new(60, 20));
    assert_hides(&driver, "Claude skill");

    // Filtering highlights matched characters in bold yellow.
    driver.resize(Size::new(120, 40));
    type_text(&mut driver, "co");
    assert_shows(&driver, "1/1");
    let (fg, _, modifier) = cell_style_of(&mut driver, "compact");
    assert_eq!(fg, Color::Yellow);
    assert!(modifier.contains(Modifier::BOLD), "{modifier:?}");
}

#[test]
fn popover_keys_navigate_accept_close_and_respect_normal_and_shift_tab() {
    let steady = FakeSteady::new();
    accept_all(&steady);
    let record = thread_record_with("claude", "claude", &[], sample_commands(), None);
    let mut driver = open_with_record(&steady, record);
    type_text(&mut driver, "/");
    assert_shows(&driver, "1/7");
    driver.key(KeyCode::Down);
    assert_shows(&driver, "2/7");
    driver.key(KeyCode::Up);
    assert_shows(&driver, "1/7");
    driver.key(KeyCode::Up);
    assert_shows(&driver, "7/7");
    driver.key(KeyCode::Down);
    assert_shows(&driver, "1/7");
    // C-n and C-p also move inside the popover in vim INSERT mode.
    driver.key(control('n'));
    assert_shows(&driver, "2/7");
    driver.key(control('p'));
    assert_shows(&driver, "1/7");

    // Shift-Tab still falls through to CycleMode instead of accepting the highlighted item.
    driver.key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
    assert_shows(&driver, "Commands and skills");
    assert_eq!(first_row(&driver), "/");
    steady.wait_for_request(|body| matches!(body, RequestBody::ThreadSetOptions { .. }));

    // Esc closes the popover and stays in INSERT; leaving and retyping reopens it.
    driver.key(KeyCode::Esc);
    assert_hides(&driver, "Commands and skills");
    type_text(&mut driver, "c");
    assert_eq!(first_row(&driver), "/c");
    assert_hides(&driver, "Commands and skills");
    // Replacing `/` with `$` at position 0 opens the skills popover instead of staying dismissed.
    driver.key(KeyCode::Left);
    driver.key(KeyCode::Backspace);
    type_text(&mut driver, "$");
    assert_shows(&driver, "Skills");
    assert_shows(&driver, "1/1");
    driver.key(KeyCode::Backspace);
    type_text(&mut driver, "/");
    driver.key(KeyCode::Right);
    assert_shows(&driver, "Commands and skills");

    // Tab accepts without sending; Enter also accepts without sending.
    driver.key(KeyCode::Tab);
    assert_hides(&driver, "Commands and skills");
    assert_shows(&driver, " \u{f120} clear ");
    assert_asked(&steady, &[]);

    // First `u` undoes the atomic Tab accept back to `/c`; `C-u` in INSERT clears the line.
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Char('u'));
    assert_eq!(first_row(&driver), "/c");
    type_text(&mut driver, "A");
    driver.key(control('u'));
    assert_eq!(first_row(&driver), "");
    type_text(&mut driver, "/go");
    assert_shows(&driver, "goal");
    driver.key(KeyCode::Enter);
    assert_hides(&driver, "Commands and skills");
    assert_shows(&driver, " \u{f120} goal ");
    assert_asked(&steady, &[]);

    // Never shows in NORMAL.
    driver.key(KeyCode::Esc);
    type_text(&mut driver, "A");
    driver.key(control('u'));
    type_text(&mut driver, "/");
    assert_shows(&driver, "Commands and skills");
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Esc);
    assert_hides(&driver, "Commands and skills");

    // C-n and C-p move inside the popover in emacs mode.
    driver.save_config("[keys]\npreset = 'emacs'\n");
    driver.key(control('u'));
    type_text(&mut driver, "/");
    assert_shows(&driver, "1/7");
    driver.key(control('n'));
    assert_shows(&driver, "2/7");
    driver.key(control('p'));
    assert_shows(&driver, "1/7");
}

#[test]
fn dollar_popover_filters_skills_and_rewrites_on_send_without_duplicate_recall() {
    let steady = FakeSteady::new();
    accept_all(&steady);
    let record = thread_record_with("claude", "claude", &[], sample_commands(), None);
    let mut driver = open_with_record(&steady, record);
    type_text(&mut driver, "$");
    assert_shows(&driver, "Skills");
    assert_shows(&driver, "1/1");
    assert_shows(&driver, "tdd");
    assert_hides(&driver, "compact");
    assert_app_snapshots!(&mut driver, "popover_skills");

    driver.key(KeyCode::Tab);
    type_text(&mut driver, "fix it");
    driver.key(KeyCode::Enter);
    driver.wait_for(is_response);
    let sent = asked(&steady);
    assert_eq!(
        sent,
        [RequestBody::ThreadSend {
            thread_id: ThreadId::new(THREAD),
            text: "/tdd fix it".to_owned(),
            follow_up: None,
            attachments: Vec::new(),
        }]
    );

    // Log echoes the rewritten text; Up recalls it once and Down returns directly to empty draft.
    Log::new(&steady).stream(&mut driver, [user("m1", "/tdd fix it")]);
    driver.key(KeyCode::Up);
    assert_shows(&driver, " \u{f0eb} tdd ");
    assert_shows(&driver, "fix it");
    driver.key(KeyCode::Down);
    assert_eq!(first_row(&driver), "");

    // `/compact` and `/goal` pass through; `/clear` sends ThreadFreshSession; `/model` and
    // `/fork` do not send ThreadSend to the Harness.
    let steady_pi = FakeSteady::new();
    steady_pi.respond_with(|body, _| {
        Some(Outcome::Result(match body {
            RequestBody::ThreadSetDraft { .. } => ResponseBody::ThreadDraftSet,
            RequestBody::ThreadSend { .. } => ResponseBody::ThreadSent {
                item_id: ItemId::new("sent"),
                queued: false,
            },
            RequestBody::ThreadFreshSession { .. } => ResponseBody::ThreadFreshSessionStarted,
            _ => return None,
        }))
    });
    let pi_record = thread_record_with("pi", "pi", &[], sample_commands(), None);
    let mut pi_driver = open_with_record(&steady_pi, pi_record);
    type_text(&mut pi_driver, "$tdd go");
    pi_driver.key(KeyCode::Enter);
    pi_driver.wait_for(is_response);
    type_text(&mut pi_driver, "/compact now");
    pi_driver.key(KeyCode::Enter);
    pi_driver.wait_for(is_response);
    type_text(&mut pi_driver, "/clear");
    // First Enter accepts the popover item without sending; second Enter sends.
    pi_driver.key(KeyCode::Enter);
    assert_asked(
        &steady_pi,
        &[
            RequestBody::ThreadSend {
                thread_id: ThreadId::new(THREAD),
                text: "/skill:tdd go".to_owned(),
                follow_up: None,
                attachments: Vec::new(),
            },
            RequestBody::ThreadSend {
                thread_id: ThreadId::new(THREAD),
                text: "/compact now".to_owned(),
                follow_up: None,
                attachments: Vec::new(),
            },
        ],
    );
    pi_driver.key(KeyCode::Enter);
    pi_driver.wait_for(is_response);
    type_text(&mut pi_driver, "/model ");
    pi_driver.key(KeyCode::Enter);
    assert_shows(&pi_driver, "Thread options");
    pi_driver.key(KeyCode::Esc);
    type_text(&mut pi_driver, "/fork ");
    pi_driver.key(KeyCode::Enter);
    assert_shows(&pi_driver, "There is no completed reply to fork from yet");
    let non_metadata: Vec<_> = asked(&steady_pi)
        .into_iter()
        .filter(|body| {
            !matches!(
                body,
                RequestBody::HarnessList | RequestBody::ModelList { .. }
            )
        })
        .collect();
    assert_eq!(
        non_metadata,
        [
            RequestBody::ThreadSend {
                thread_id: ThreadId::new(THREAD),
                text: "/skill:tdd go".to_owned(),
                follow_up: None,
                attachments: Vec::new(),
            },
            RequestBody::ThreadSend {
                thread_id: ThreadId::new(THREAD),
                text: "/compact now".to_owned(),
                follow_up: None,
                attachments: Vec::new(),
            },
            RequestBody::ThreadFreshSession {
                thread_id: ThreadId::new(THREAD),
                on_background_work: None,
            },
        ]
    );
}

#[test]
fn at_popover_searches_files_truncates_start_and_inserts_chip() {
    let steady = FakeSteady::new();
    let long_path = "crates/stead-cli/src/render/very/deep/nested/popover_widget.rs";
    let short_path = "crates/stead-cli/src/app.rs";
    steady.respond_with(move |body, _| {
        Some(Outcome::Result(match body {
            RequestBody::ThreadSetDraft { .. } => ResponseBody::ThreadDraftSet,
            RequestBody::FileSearch { query, .. } => {
                let all = [long_path, short_path];
                let matches = all
                    .into_iter()
                    .filter(|path| path.contains(query.as_str()))
                    .map(|path| FileSearchMatch {
                        path: path.to_owned(),
                        score: 100,
                    })
                    .collect();
                ResponseBody::FileSearchResults {
                    matches,
                    truncated: false,
                }
            }
            RequestBody::ThreadSend { .. } => ResponseBody::ThreadSent {
                item_id: ItemId::new("sent"),
                queued: false,
            },
            _ => return None,
        }))
    });
    let record = thread_record_with("claude", "claude", &[], json!([]), None);
    let mut driver = open_with_record(&steady, record);
    type_text(&mut driver, "@");
    driver.wait_for(is_response);
    assert_shows(&driver, "Files");
    assert_shows(&driver, "1/2");
    assert_shows(&driver, "popover_widget.rs");
    assert_shows(&driver, "app.rs");
    assert_app_snapshots!(&mut driver, "popover_files");

    driver.resize(Size::new(60, 20));
    assert_shows(&driver, "…");
    assert_shows(&driver, "popover_widget.rs");

    assert_eq!(
        asked(&steady),
        [RequestBody::FileSearch {
            project_id: Some(stead_protocol::project::ProjectId::new("stead")),
            cwd: Some(CWD.to_owned()),
            query: String::new(),
            limit: None,
        }]
    );

    driver.key(KeyCode::Tab);
    assert_hides(&driver, "Files");
    assert_shows(&driver, " \u{f15b} popover_widget.rs ");
}

#[test]
fn known_chips_render_in_composer_and_sent_message_while_unknown_and_code_stay_plain() {
    let steady = FakeSteady::new();
    steady.respond_with(|body, _| {
        Some(Outcome::Result(match body {
            RequestBody::ThreadSetDraft { .. } => ResponseBody::ThreadDraftSet,
            RequestBody::FileSearch { .. } => ResponseBody::FileSearchResults {
                matches: vec![FileSearchMatch {
                    path: "src/app.rs".to_owned(),
                    score: 100,
                }],
                truncated: false,
            },
            RequestBody::ThreadSend { .. } => ResponseBody::ThreadSent {
                item_id: ItemId::new("sent"),
                queued: false,
            },
            _ => return None,
        }))
    });
    let record = thread_record_with("claude", "claude", &[], sample_commands(), None);
    let mut driver = open_with_record(&steady, record);

    // Open @, wait for search results, then accept src/app.rs as a chip.
    type_text(&mut driver, "/compact $tdd @");
    driver.wait_for(is_response);
    driver.key(KeyCode::Tab);
    type_text(&mut driver, "/nope $HOME `$tdd`");
    // Composer shows chips for known command, skill, and file, and plain text for unknown/code.
    assert_shows(&driver, " \u{f120} compact ");
    assert_shows(&driver, " \u{f0eb} tdd ");
    assert_shows(&driver, " \u{f15b} app.rs ");
    assert_shows(&driver, "/nope $HOME `$tdd`");

    // Log echoes the sent message; sent bubble shows chips for known names and plain for unknown/code.
    driver.key(KeyCode::Enter);
    driver.wait_for(is_response);
    Log::new(&steady).stream(
        &mut driver,
        [user("m1", "/compact /tdd @src/app.rs /nope $HOME `$tdd`")],
    );
    assert_app_snapshots!(&mut driver, "chips_and_bubble");
}

#[test]
fn suggested_reply_shows_only_with_capability_accepts_and_dismisses_on_device() {
    let steady = FakeSteady::new();
    accept_all(&steady);
    // Without `suggested_replies` capability, nothing shows.
    let without_cap = thread_record_with(
        "claude",
        "claude",
        &[],
        json!([]),
        Some("Run the test suite"),
    );
    let mut driver = open_with_record(&steady, without_cap);
    assert_hides(&driver, "Run the test suite");
    driver.key(KeyCode::Tab);
    assert_eq!(first_row(&driver), "");

    // With capability, it shows dimmed italic with Tab hint.
    let with_cap = thread_record_with(
        "claude",
        "claude",
        &["suggested_replies"],
        json!([]),
        Some("Run the test suite"),
    );
    steady.upsert_index_record("thread", THREAD, with_cap);
    driver.wait_for(is_index_change);
    assert_shows(&driver, "Run the test suite");
    assert_shows(&driver, "Tab");
    let (_, _, modifier) = cell_style_of(&mut driver, "Run the test suite");
    assert!(modifier.contains(Modifier::DIM), "{modifier:?}");
    assert!(modifier.contains(Modifier::ITALIC), "{modifier:?}");
    assert_app_snapshots!(&mut driver, "suggested_reply");

    // Tab accepts without sending.
    driver.key(KeyCode::Tab);
    assert_eq!(first_row(&driver), "Run the test suite");
    assert_asked(&steady, &[]);

    // Clearing lets the suggestion reappear; Right also accepts without sending.
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Char('u'));
    assert_shows(&driver, "Run the test suite");
    assert_shows(&driver, "Tab");
    driver.key(KeyCode::Right);
    assert_eq!(first_row(&driver), "Run the test suite");
    assert_asked(&steady, &[]);

    // Esc dismisses it on this Device and persists to client-state.json.
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Char('u'));
    driver.key(KeyCode::Esc);
    assert_hides(&driver, "Run the test suite");
    assert_eq!(
        driver
            .app()
            .remembered()
            .dismissed_suggestions
            .get(&ThreadId::new(THREAD))
            .map(String::as_str),
        Some("Run the test suite")
    );

    // A fresh client started with the saved ClientState still hides the dismissed reply.
    let state = ClientState {
        last_project: Some(ProjectKey::One {
            environment_id: ENVIRONMENT_ID.parse().unwrap(),
            project_id: "stead".to_owned(),
        }),
        last_views: std::collections::BTreeMap::from([(
            ProjectKey::One {
                environment_id: ENVIRONMENT_ID.parse().unwrap(),
                project_id: "stead".to_owned(),
            },
            View::Thread {
                environment_id: ENVIRONMENT_ID.parse().unwrap(),
                thread_id: ThreadId::new(THREAD),
            },
        )]),
        ..driver.app().remembered()
    };
    let mut restarted = AppDriver::new(SteadTui::on_device(CWD, state), steady.client());
    restarted.wait_for(is_snapshot);
    assert_hides(&restarted, "Run the test suite");

    // A new suggestion text appears again.
    let next_suggestion = thread_record_with(
        "claude",
        "claude",
        &["suggested_replies"],
        json!([]),
        Some("Open a pull request"),
    );
    steady.upsert_index_record("thread", THREAD, next_suggestion);
    restarted.wait_for(is_index_change);
    assert_shows(&restarted, "Open a pull request");

    // Deleting the Thread clears dismissed_suggestions even without saved thread_panes.
    steady.delete_index_record("thread", THREAD);
    restarted.wait_for(is_index_change);
    assert!(
        !restarted
            .app()
            .remembered()
            .dismissed_suggestions
            .contains_key(&ThreadId::new(THREAD))
    );
}

#[test]
fn sending_while_working_steers_or_queues_via_steady() {
    let steady = FakeSteady::new();
    let queued = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let queued_reply = std::sync::Arc::clone(&queued);
    steady.respond_with(move |body, _| {
        Some(Outcome::Result(match body {
            RequestBody::ThreadSetDraft { .. } => ResponseBody::ThreadDraftSet,
            RequestBody::ThreadSend { .. } => ResponseBody::ThreadSent {
                item_id: ItemId::new("sent"),
                queued: queued_reply.load(std::sync::atomic::Ordering::SeqCst),
            },
            _ => return None,
        }))
    });
    let mut log = Log::new(&steady);
    log.append([user("m1", "start"), started()]);
    let record = thread_record_with("claude", "claude", &[], json!([]), None);
    let mut driver = open_with_record(&steady, record);
    assert_shows(&driver, "working");

    // First send steers (`queued: false`).
    type_text(&mut driver, "steer me");
    driver.key(KeyCode::Enter);
    driver.wait_for(is_response);
    assert_hides(&driver, "Queued until the Turn ends");

    // Second send queues (`queued: true`).
    queued.store(true, std::sync::atomic::Ordering::SeqCst);
    type_text(&mut driver, "queue me");
    driver.key(KeyCode::Enter);
    driver.wait_for(is_response);
    assert_shows(&driver, "Queued until the Turn ends");

    assert_eq!(
        asked(&steady),
        [
            RequestBody::ThreadSend {
                thread_id: ThreadId::new(THREAD),
                text: "steer me".to_owned(),
                follow_up: None,
                attachments: Vec::new(),
            },
            RequestBody::ThreadSend {
                thread_id: ThreadId::new(THREAD),
                text: "queue me".to_owned(),
                follow_up: None,
                attachments: Vec::new(),
            },
        ]
    );
}

#[test]
fn normal_mode_recall_snaps_cursor_to_chip_start_and_x_deletes_whole_chip() {
    let steady = FakeSteady::new();
    accept_all(&steady);
    Log::new(&steady).append([user("m1", "/tdd")]);
    let record = thread_record_with("claude", "claude", &[], sample_commands(), None);
    let mut driver = open_with_record(&steady, record);

    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Char('k'));
    assert_shows(&driver, " \u{f0eb} tdd ");
    let buffer = driver.buffer();
    let composer_y = buffer.area.height - 5;
    let line: String = (0..buffer.area.width)
        .map(|x| buffer[(x, composer_y)].symbol())
        .collect();
    let byte = line
        .find(" \u{f0eb} tdd ")
        .unwrap_or_else(|| panic!("no chip in composer row: {line:?}"));
    let x = u16::try_from(line[..byte].chars().count()).unwrap();
    let modifier = buffer[(x, composer_y)].modifier;
    assert!(modifier.contains(Modifier::REVERSED), "{modifier:?}");

    driver.key(KeyCode::Char('x'));
    assert_eq!(first_row(&driver), "");
}

#[test]
fn popover_rows_accept_on_click_and_border_or_loading_consume_clicks() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    log.append([
        text("a0", "assistant_message", "a\n\nb\n\nc\n\nd\n\ne\n\nf"),
        user("m1", "Plan it"),
        started(),
        set_turn("m1"),
        text("p1", "plan", "# Fix the build\n\n1. Read\n2. Plan"),
    ]);
    steady.respond_with(|body, _| match body {
        RequestBody::ThreadSetDraft { .. } => Some(Outcome::Result(ResponseBody::ThreadDraftSet)),
        RequestBody::ThreadSend { .. } => Some(Outcome::Result(ResponseBody::ThreadSent {
            item_id: ItemId::new("sent"),
            queued: false,
        })),
        // Leave FileSearch unanswered so the loading state stays visible.
        RequestBody::FileSearch { .. } => None,
        _ => None,
    });
    let record = thread_record_with("claude", "claude", &[], sample_commands(), None);
    let mut driver = open_with_record(&steady, record);
    log.stream(&mut driver, [completed("f1")]);
    driver.resize(Size::new(80, 24));
    assert_shows(&driver, "Implement");
    let plan_button = find(&driver, "Implement");

    // Clicking the popover border/title consumes the click; clicking the occluded plan button
    // accepts the popover row sitting over it (`fork`) instead of triggering Hit::ImplementPlan.
    type_text(&mut driver, "/");
    assert_shows(&driver, "Commands and skills");
    assert_hides(&driver, "Implement");
    click_on(&mut driver, "Commands and skills");
    assert_shows(&driver, "Commands and skills");
    driver.mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: plan_button.x,
        row: plan_button.y,
        modifiers: KeyModifiers::NONE,
    });
    assert_hides(&driver, "Commands and skills");
    assert_shows(&driver, " \u{f120} fork ");
    assert_asked(&steady, &[]);

    // Clicking a visible item row accepts that row without sending or triggering ImplementPlan.
    driver.key(control('u'));
    type_text(&mut driver, "/");
    assert_shows(&driver, "compact");
    click_on(&mut driver, "compact");
    assert_hides(&driver, "Commands and skills");
    assert_shows(&driver, " \u{f120} compact ");
    assert_asked(&steady, &[]);

    // Clicking the `@` loading row consumes the click without leaking through.
    driver.key(control('u'));
    type_text(&mut driver, "@");
    assert_shows(&driver, "Searching…");
    click_on(&mut driver, "Searching…");
    assert_shows(&driver, "Searching…");
    assert!(
        asked(&steady)
            .iter()
            .all(|body| !matches!(body, RequestBody::ThreadSend { .. }))
    );
}

#[test]
fn harness_skill_clashing_with_stead_command_loses_in_dollar_and_chips() {
    let steady = FakeSteady::new();
    accept_all(&steady);
    let commands = json!([
        { "name": "clear", "kind": "skill", "description": "Harness clear skill" },
        { "name": "fork", "kind": "skill", "description": "Harness fork skill" },
        { "name": "tdd", "kind": "skill", "description": "TDD skill" },
    ]);
    let record = thread_record_with("claude", "claude", &[], commands, None);
    let mut driver = open_with_record(&steady, record);

    type_text(&mut driver, "$");
    assert_shows(&driver, "Skills");
    assert_shows(&driver, "1/1");
    assert_shows(&driver, "tdd");
    assert_hides(&driver, "Harness clear skill");
    assert_hides(&driver, "Harness fork skill");

    driver.key(control('u'));
    type_text(&mut driver, "$clear hi");
    assert_shows(&driver, "$clear hi");
    assert_hides(&driver, "\u{f0eb} clear");
    driver.key(KeyCode::Enter);
    driver.wait_for(is_response);
    assert_eq!(
        asked(&steady),
        [RequestBody::ThreadSend {
            thread_id: ThreadId::new(THREAD),
            text: "$clear hi".to_owned(),
            follow_up: None,
            attachments: Vec::new(),
        }]
    );
}

#[test]
fn at_popover_highlights_wide_cross_directory_query() {
    let steady = FakeSteady::new();
    let long_path = "crates/stead-cli/src/render/very/deep/nested/popover_widget.rs";
    steady.respond_with(move |body, _| match body {
        RequestBody::ThreadSetDraft { .. } => Some(Outcome::Result(ResponseBody::ThreadDraftSet)),
        RequestBody::FileSearch { query, .. } if query == "src/pop" => {
            Some(Outcome::Result(ResponseBody::FileSearchResults {
                matches: vec![FileSearchMatch {
                    path: long_path.to_owned(),
                    score: 100,
                }],
                truncated: false,
            }))
        }
        _ => None,
    });
    let record = thread_record_with("claude", "claude", &[], json!([]), None);
    let mut driver = open_with_record(&steady, record);
    driver.resize(Size::new(120, 40));

    type_text(&mut driver, "@src/pop");
    driver.wait_for(|event| {
        matches!(
            event,
            ClientEvent::Response {
                outcome: Outcome::Result(ResponseBody::FileSearchResults { matches, .. }),
                ..
            } if !matches.is_empty()
        )
    });
    assert_shows(&driver, "popover_widget.rs");
    let (rc_fg, _, rc_mod) = cell_style_of(&mut driver, "rc/");
    assert_eq!(rc_fg, Color::Yellow);
    assert!(rc_mod.contains(Modifier::BOLD), "{rc_mod:?}");
    let (op_fg, _, op_mod) = cell_style_of(&mut driver, "opover");
    assert_eq!(op_fg, Color::Yellow);
    assert!(op_mod.contains(Modifier::BOLD), "{op_mod:?}");
}

#[test]
fn refused_thread_send_and_subagent_send_restore_chips() {
    let steady = FakeSteady::new();
    let subagent = json!({
        "type": "subagent_started",
        "subagent_id": "sub",
        "description": "Helper",
        "harness_ids": [],
        "status": "completed",
    });
    Log::new(&steady).append([user("m1", "start"), create("s1", subagent)]);
    steady.respond_with(|body, _| match body {
        RequestBody::ThreadSetDraft { .. } => Some(Outcome::Result(ResponseBody::ThreadDraftSet)),
        RequestBody::FileSearch { .. } => Some(Outcome::Result(ResponseBody::FileSearchResults {
            matches: vec![FileSearchMatch {
                path: "src/app.rs".to_owned(),
                score: 100,
            }],
            truncated: false,
        })),
        RequestBody::ThreadSend { .. } => Some(Outcome::Error(RequestError {
            code: ErrorCode::InvalidMessage,
            message: "refused".to_owned(),
            details: None,
        })),
        _ => None,
    });
    let record = thread_record_with("claude", "claude", &[], sample_commands(), None);
    let mut driver = open_with_record(&steady, record);

    let is_error = |event: &ClientEvent| {
        matches!(
            event,
            ClientEvent::Response {
                outcome: Outcome::Error(_),
                ..
            }
        ) && !common::is_view_response(event)
    };
    let is_files = |event: &ClientEvent| {
        matches!(
            event,
            ClientEvent::Response {
                outcome: Outcome::Result(ResponseBody::FileSearchResults { .. }),
                ..
            }
        )
    };

    // Parent Thread send refusal restores command, skill, and file chips.
    type_text(&mut driver, "/compact $tdd @");
    driver.wait_for(is_files);
    driver.key(KeyCode::Tab);
    driver.key(KeyCode::Enter);
    driver.wait_for(is_error);
    assert_shows(&driver, "refused");
    assert_shows(&driver, " \u{f120} compact ");
    assert_shows(&driver, " \u{f0eb} tdd ");
    assert_shows(&driver, " \u{f15b} app.rs ");

    // Open the Subagent View and send a message containing `@src/app.rs`; refusal restores its
    // file chip.
    press(&mut driver, [KeyCode::Esc, KeyCode::Esc, KeyCode::Enter]);
    assert_shows(&driver, "via parent");
    type_text(&mut driver, "icheck @");
    driver.wait_for(is_files);
    driver.key(KeyCode::Tab);
    driver.key(KeyCode::Enter);
    driver.wait_for(is_error);
    assert_shows(&driver, "refused");
    assert_shows(&driver, " \u{f15b} app.rs ");
}

#[test]
fn cross_subagent_view_refusals_and_remote_draft_restore_chips() {
    let steady = FakeSteady::new();
    let sub1 = json!({
        "type": "subagent_started",
        "subagent_id": "sub1",
        "description": "First",
        "harness_ids": [],
        "status": "completed",
    });
    let sub2 = json!({
        "type": "subagent_started",
        "subagent_id": "sub2",
        "description": "Second",
        "harness_ids": [],
        "status": "completed",
    });
    Log::new(&steady).append([user("m1", "start"), create("s1", sub1), create("s2", sub2)]);
    steady.respond_with(|body, _| match body {
        RequestBody::ThreadSetDraft { .. } => Some(Outcome::Result(ResponseBody::ThreadDraftSet)),
        RequestBody::FileSearch { .. } => Some(Outcome::Result(ResponseBody::FileSearchResults {
            matches: vec![FileSearchMatch {
                path: "src/app.rs".to_owned(),
                score: 100,
            }],
            truncated: false,
        })),
        RequestBody::ThreadSend { .. } | RequestBody::ThreadFreshSession { .. } => {
            Some(Outcome::Error(RequestError {
                code: ErrorCode::InvalidMessage,
                message: "refused".to_owned(),
                details: None,
            }))
        }
        _ => None,
    });
    let record = thread_record_with("claude", "claude", &[], sample_commands(), None);
    let mut driver = open_with_record(&steady, record);

    let is_error = |event: &ClientEvent| {
        matches!(
            event,
            ClientEvent::Response {
                outcome: Outcome::Error(_),
                ..
            }
        ) && !common::is_view_response(event)
    };
    let is_files = |event: &ClientEvent| {
        matches!(
            event,
            ClientEvent::Response {
                outcome: Outcome::Result(ResponseBody::FileSearchResults { .. }),
                ..
            }
        )
    };

    // 1. Parent ThreadSend refusal arrives while a Subagent View is open.
    // Put the skill last with no trailing space (rewritten to `/tdd` on send) so the restored
    // trailing token touches the cursor AND is absent from Subagent's file-only `KnownChips`
    // (catching both skipped recognition and `in_subagent = true` / Subagent `popover.known`).
    type_text(&mut driver, "/compact @");
    driver.wait_for(is_files);
    driver.key(KeyCode::Tab);
    type_text(&mut driver, "$tdd");
    driver.key(KeyCode::Tab);
    driver.key(KeyCode::Backspace);
    driver.key(KeyCode::Enter);
    // Open Subagent s2 before the error response is delivered.
    press(&mut driver, [KeyCode::Esc, KeyCode::Esc, KeyCode::Enter]);
    assert_shows(&driver, "Second");
    driver.wait_for(is_error);
    // Return to parent Thread: restored tokens (including trailing `/tdd`) are chips.
    type_text(&mut driver, "h");
    assert_shows(&driver, " \u{f120} compact ");
    assert_shows(&driver, " \u{f15b} app.rs ");
    assert_shows(&driver, " \u{f0eb} tdd ");
    assert_hides(&driver, "/compact");
    assert_hides(&driver, "$tdd");
    assert_hides(&driver, "/tdd");
    assert_hides(&driver, "@src/app.rs");

    // 2. Parent `/clear` (ThreadFreshSession) refusal arrives while a Subagent View is open.
    // Focus composer (re-enters INSERT), clear it, accept & send `/clear`, then open Subagent s2.
    type_text(&mut driver, "i");
    press(&mut driver, [KeyCode::Esc]);
    type_text(&mut driver, "cc/clear");
    driver.key(KeyCode::Tab);
    driver.key(KeyCode::Enter);
    press(&mut driver, [KeyCode::Esc, KeyCode::Esc, KeyCode::Enter]);
    assert_shows(&driver, "Second");
    driver.wait_for(is_error);
    type_text(&mut driver, "h");
    assert_shows(&driver, " \u{f120} clear ");
    assert_hides(&driver, "/clear");

    // 3. Remote Draft containing commands and skills arrives while a Subagent View is open.
    type_text(&mut driver, "i");
    press(&mut driver, [KeyCode::Esc]);
    type_text(&mut driver, "dd");
    // Open Subagent s2 with parent composer empty.
    press(&mut driver, [KeyCode::Esc, KeyCode::Enter]);
    assert_shows(&driver, "Second");
    let mut with_draft = thread_record_with("claude", "claude", &[], sample_commands(), None);
    with_draft["draft"] = json!("/compact $tdd");
    steady.upsert_index_record("thread", THREAD, with_draft);
    driver.wait_for(is_index_change);
    // Leave Subagent s2: parent composer shows both command and trailing skill chips.
    type_text(&mut driver, "h");
    assert_shows(&driver, " \u{f120} compact ");
    assert_shows(&driver, " \u{f0eb} tdd ");
    assert_hides(&driver, "/compact");
    assert_hides(&driver, "$tdd");

    // 4. Subagent s1 send refusal arrives while sibling Subagent s2 is open, and another refusal
    //    arrives while parent Thread is shown (with `/compact $tdd` plain and no trailing space
    //    after `@src/app.rs`, proving both `in_subagent = true` and trailing-file recognition).
    type_text(&mut driver, "k");
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "First");
    type_text(&mut driver, "i/compact $tdd @");
    driver.wait_for(is_files);
    driver.key(KeyCode::Tab);
    driver.key(KeyCode::Backspace);
    driver.key(KeyCode::Enter);
    // Leave s1 and open sibling s2 before s1's error response is delivered.
    press(&mut driver, [KeyCode::Esc, KeyCode::Esc]);
    type_text(&mut driver, "hj");
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "Second");
    driver.wait_for(is_error);
    // Switch from sibling s2 back to s1: trailing `@src/app.rs` is a file chip while `/compact`
    // and `$tdd` stay plain text.
    type_text(&mut driver, "hk");
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "First");
    assert_shows(&driver, " \u{f15b} app.rs ");
    assert_hides(&driver, "@src/app.rs");
    assert_shows(&driver, "/compact");
    assert_shows(&driver, "$tdd");
    assert_hides(&driver, " \u{f120} compact ");
    assert_hides(&driver, " \u{f0eb} tdd ");

    // Send again from s1, leave to parent Thread before refusal, then reopen s1.
    type_text(&mut driver, "i");
    driver.key(KeyCode::Enter);
    press(&mut driver, [KeyCode::Esc, KeyCode::Esc]);
    type_text(&mut driver, "h");
    driver.wait_for(is_error);
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "First");
    assert_shows(&driver, " \u{f15b} app.rs ");
    assert_hides(&driver, "@src/app.rs");
    assert_shows(&driver, "/compact");
    assert_shows(&driver, "$tdd");
    assert_hides(&driver, " \u{f120} compact ");
    assert_hides(&driver, " \u{f0eb} tdd ");
}
