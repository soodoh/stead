//! The composer of a Thread's View against a fake Steady: vim's and emacs's keys, how it looks at
//! each size, the messages it recalls, and the Draft that it keeps at Steady.

mod common;

use common::app_driver::{AppDriver, SteadTui, assert_app_snapshots};
use common::fake_steady::FakeSteady;
use common::open_thread::{
    CWD, Log, THREAD, asked, assert_hides, assert_shows, control, create, is_response, is_snapshot,
    patch, send, tool, type_text, user,
};
use ratatui::crossterm::cursor::SetCursorStyle;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::{Value, json};
use stead_cli::app::Exit;
use stead_client::ClientEvent;
use stead_protocol::request::{ErrorCode, Outcome, RequestBody, RequestError, ResponseBody};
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
    let (title, hour) = if id == THREAD {
        ("Fix the build", "11")
    } else {
        ("Harden CI", "10")
    };
    let record = json!({
        "cwd": CWD,
        "title": title,
        "profile": "claude",
        "project_id": "stead",
        "draft": draft,
        "updated_at": format!("2026-12-24T{hour}:00:00.000Z"),
    });
    steady.upsert_index_record("thread", id, record);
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
    }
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
    });
    steady.respond(send("one"), refusal);
    accept_all(&steady);
    let mut driver = open(&steady);
    type_text(&mut driver, "one");
    driver.key(KeyCode::Enter);
    // The user goes on in another Thread meanwhile, and in this one on another Device.
    put_thread(&steady, THREAD, Some("two"));
    driver.key(alt('J'));
    let is_refusal = |event: &ClientEvent| {
        let ClientEvent::Response { outcome, .. } = event else {
            return false;
        };
        matches!(outcome, Outcome::Error(_))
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
