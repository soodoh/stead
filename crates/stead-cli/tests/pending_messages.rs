//! The Pending messages above the composer, against a fake Steady: what each row says, and what the
//! owner can do with a message until the agent reads it.

mod common;

use common::app_driver::{AppDriver, SteadTui, assert_app_snapshots};
use common::fake_steady::FakeSteady;
use common::open_thread::{
    CWD, Log, THREAD, asked, assert_hides, assert_shows, click_on, completed, control, create,
    find, is_snapshot, patch, read, set_turn, started, text, type_text, user,
};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Size;
use serde_json::{Value, json};
use stead_cli::app::Exit;
use stead_client::ClientEvent;
use stead_protocol::request::{
    ErrorCode, FollowUp, Outcome, RequestBody, RequestError, ResponseBody, WithdrawalOutcome,
};
use stead_protocol::settings::SettingsRevision;
use stead_protocol::thread_log::{ItemId, ThreadId};

type Driver = AppDriver<SteadTui>;

/// What the live capabilities of Claude's and pi's sessions say of messages to a running Turn.
const TAKES_BACK: &[&str] = &["steer", "withdraw_steer", "reports_steer_read"];
/// The same of agy's.
const ONLY_STEERS: &[&str] = &["steer"];

fn put_thread(steady: &FakeSteady, capabilities: &[&str]) {
    let record = json!({
        "cwd": CWD,
        "title": "Fix the build",
        "profile": "claude",
        "project_id": "stead",
        "capabilities": capabilities,
        "updated_at": "2026-12-24T11:00:00.000Z",
    });
    steady.upsert_index_record("thread", THREAD, record);
}

/// Has the Thread's queue be these messages, each an id and a text.
fn put_queue(steady: &FakeSteady, messages: &[(&str, &str)]) {
    if messages.is_empty() {
        return steady.delete_index_record("thread_queue", THREAD);
    }
    steady.upsert_index_record("thread_queue", THREAD, queue(messages));
}

/// The same, held as after a Stop.
fn put_held_queue(steady: &FakeSteady, messages: &[(&str, &str)]) {
    let mut held = queue(messages);
    held["held"] = true.into();
    steady.upsert_index_record("thread_queue", THREAD, held);
}

fn queue(messages: &[(&str, &str)]) -> Value {
    let messages = messages.iter();
    let messages = messages.map(|(id, text)| json!({ "id": id, "text": text }));
    json!({ "messages": messages.collect::<Vec<_>>() })
}

/// `stead` on the Thread, in which a Turn runs that `m1` started.
fn open<'a>(steady: &'a FakeSteady, capabilities: &[&str]) -> (Driver, Log<'a>) {
    let project = json!({ "path": CWD, "title": "stead" });
    steady.upsert_index_record("project", "stead", project);
    put_thread(steady, capabilities);
    let mut log = Log::new(steady);
    log.append([user("m1", "Fix the build"), started(), set_turn("m1")]);
    let mut driver = AppDriver::new(SteadTui::new(CWD), steady.client());
    driver.wait_for(is_snapshot);
    driver.tick_at(0);
    (driver, log)
}

fn is_index_change(event: &ClientEvent) -> bool {
    matches!(event, ClientEvent::EnvironmentIndexChange { .. })
}

/// The rows of the Pending messages, from the top.
fn rows(driver: &Driver) -> Vec<String> {
    let screen = driver.screen();
    let states = ["↑ sent", "↑ already read", "◷ queued", "✎ editing", "… "];
    let lines = screen.lines().filter_map(|line| {
        let starts = states.iter().filter_map(|state| line.find(state));
        let row = &line[starts.min()?..];
        Some(row.trim_end_matches('"').trim_end().to_owned())
    });
    lines.collect()
}

#[test]
fn each_message_is_a_row_that_starts_with_its_state() {
    let steady = FakeSteady::new();
    put_queue(
        &steady,
        &[
            ("q1", "then run the tests"),
            ("q2", "then update the PR:\n- what raced\n- the fix"),
        ],
    );
    let (mut driver, mut log) = open(&steady, TAKES_BACK);
    log.stream(&mut driver, [user("s1", "use the old parser")]);
    assert_app_snapshots!(driver, "rows");
}

#[test]
fn a_message_moves_into_the_conversation_once_it_is_read() {
    let steady = FakeSteady::new();
    let (mut driver, mut log) = open(&steady, TAKES_BACK);
    log.stream(&mut driver, [user("s1", "use the old parser")]);
    assert_eq!(rows(&driver).len(), 1);
    assert!(rows(&driver)[0].starts_with("↑ sent, unread  use the old parser"));
    assert_hides(&driver, "│ use the old parser");
    log.stream(&mut driver, [set_turn("s1")]);
    assert!(rows(&driver).is_empty());
    assert_shows(&driver, "│ use the old parser │");
}

#[test]
fn a_harness_that_never_says_what_it_read_leaves_the_message_sent_until_the_turn_ends() {
    let steady = FakeSteady::new();
    let (mut driver, mut log) = open(&steady, ONLY_STEERS);
    log.stream(&mut driver, [user("s1", "use the old parser")]);
    assert!(rows(&driver)[0].starts_with("↑ sent          use the old parser"));
    log.stream(&mut driver, [completed("f1"), set_turn("s1")]);
    assert!(rows(&driver).is_empty());
    assert_shows(&driver, "│ use the old parser │");
}

#[test]
fn the_message_that_starts_a_turn_is_never_pending() {
    let steady = FakeSteady::new();
    let (mut driver, mut log) = open(&steady, TAKES_BACK);
    log.stream(&mut driver, [completed("f1"), user("m2", "and the docs")]);
    assert!(rows(&driver).is_empty());
    assert_shows(&driver, "│ and the docs │");
    // One that is sent before the Turn has started waits for it.
    log.stream(&mut driver, [user("m3", "in English")]);
    assert_eq!(rows(&driver).len(), 1);
    assert_hides(&driver, "│ in English");
}

/// `stead` on the Thread whose log so far is these entries.
fn open_log<'a>(steady: &'a FakeSteady, bodies: Vec<Value>) -> (Driver, Log<'a>) {
    let project = json!({ "path": CWD, "title": "stead" });
    steady.upsert_index_record("project", "stead", project);
    put_thread(steady, TAKES_BACK);
    let mut log = Log::new(steady);
    log.append(bodies);
    let mut driver = AppDriver::new(SteadTui::new(CWD), steady.client());
    driver.wait_for(is_snapshot);
    driver.tick_at(0);
    (driver, log)
}

/// A message from Stead for this reason, which the agent hasn't read.
fn from_stead(id: &str, reason: &str) -> Value {
    let mut message = user(
        id,
        "[Stead] This is an automatic message, not from the user.",
    );
    message["item"]["sender"] = json!({ "type": "stead", "reasons": [{ "type": reason }] });
    message
}

#[test]
fn a_note_from_stead_that_goes_along_with_a_message_does_not_make_it_pending() {
    let steady = FakeSteady::new();
    let (mut driver, mut log) = open(&steady, TAKES_BACK);
    let note = from_stead("n1", "lost_background_work");
    log.stream(
        &mut driver,
        [completed("f1"), note, user("m2", "and the docs")],
    );
    assert_eq!(rows(&driver), [""; 0]);
    assert_shows(&driver, "│ and the docs │");
    // The Turn that the message starts is due, so the next one waits for it.
    log.stream(&mut driver, [user("m3", "in English")]);
    assert_eq!(rows(&driver).len(), 1);
}

#[test]
fn a_message_from_stead_that_starts_a_turn_makes_the_next_one_pending() {
    let steady = FakeSteady::new();
    let (mut driver, mut log) = open(&steady, TAKES_BACK);
    let resume = from_stead("n1", "interrupted_turn");
    log.stream(
        &mut driver,
        [completed("f1"), resume, user("m2", "and the docs")],
    );
    assert_eq!(rows(&driver).len(), 1);
}

#[test]
fn a_log_that_begins_inside_a_turn_tells_when_that_has_ended() {
    // A steer that was read, and what the agent did, in a Turn whose start isn't loaded.
    let reply = text("a1", "assistant_message", "Done.");
    for first in [read(user("s1", "use the old parser")), reply] {
        let steady = FakeSteady::new();
        let (mut driver, mut log) = open_log(&steady, vec![first]);
        log.stream(&mut driver, [user("s2", "in Rust")]);
        assert_eq!(rows(&driver).len(), 1);
        log.stream(&mut driver, [set_turn("s2"), completed("f1")]);
        log.stream(&mut driver, [user("m2", "and the docs")]);
        assert_eq!(rows(&driver), [""; 0]);
        assert_shows(&driver, "│ and the docs │");
    }
}

#[test]
fn a_fork_that_ends_with_a_message_waits_for_nothing() {
    let steady = FakeSteady::new();
    let origin = json!({
        "type": "fork_origin",
        "parent_thread_id": "01KCRT00000000000000000002",
        "parent_item_id": "p1",
    });
    // Its Turn isn't copied with it.
    let copied = read(user("m1", "Fix the build"));
    let (mut driver, mut log) = open_log(&steady, vec![create("o1", origin), copied]);
    log.stream(&mut driver, [user("m2", "and the docs")]);
    assert_eq!(rows(&driver), [""; 0]);
    assert_shows(&driver, "│ and the docs │");
}

#[test]
fn a_message_stays_pending_while_the_turn_of_an_earlier_one_is_due() {
    let steady = FakeSteady::new();
    let (mut driver, mut log) = open(&steady, TAKES_BACK);
    log.stream(
        &mut driver,
        [user("s1", "one"), completed("f1"), user("m2", "two")],
    );
    assert_eq!(rows(&driver).len(), 2);
    // The next Turn takes only the first.
    let next = "01KCRT000000000000000TVRN2";
    let entry = |seq: u64, body: Value| {
        let entry = json!({
            "seq": seq,
            "timestamp": "2026-12-22T10:00:00.000Z",
            "turn_id": next,
            "body": body,
        });
        serde_json::from_value(entry).unwrap()
    };
    let taken = patch("s1", json!({ "type": "set_turn", "turn_id": next }));
    let start = create("started2", json!({ "type": "turn_started" }));
    steady.append_thread_log(&thread(), [entry(7, start), entry(8, taken)]);
    driver.wait_for(
        |event| matches!(event, ClientEvent::ThreadLogEntry { cursor, .. } if cursor.seq == 8),
    );
    assert_shows(&driver, "│ one │");
    assert_eq!(rows(&driver).len(), 1);
    assert!(rows(&driver)[0].contains("two"));
    // The same with the start of the first Turn not loaded.
    let steady = FakeSteady::new();
    let mut steer = user("s1", "one");
    steer["item"]["turn_id"] = next.into();
    put_thread(&steady, TAKES_BACK);
    let mut entries = vec![entry(1, steer)];
    entries.extend(
        [completed("f1"), user("m2", "two")]
            .into_iter()
            .zip([2, 3])
            .map(|(body, seq)| {
                let mut entry =
                    json!({ "seq": seq, "timestamp": "2026-12-22T10:00:00.000Z", "body": body });
                if seq == 2 {
                    entry["turn_id"] = common::open_thread::TURN.into();
                }
                serde_json::from_value(entry).unwrap()
            }),
    );
    entries.push(entry(
        4,
        create("started2", json!({ "type": "turn_started" })),
    ));
    steady.append_thread_log(&thread(), entries);
    let mut driver = AppDriver::new(SteadTui::new(CWD), steady.client());
    driver.wait_for(is_snapshot);
    assert_eq!(rows(&driver).len(), 1);
}

#[test]
fn a_message_that_leaves_the_queue_becomes_a_sent_one() {
    let steady = FakeSteady::new();
    put_queue(&steady, &[("q1", "then run the tests")]);
    let (mut driver, mut log) = open(&steady, TAKES_BACK);
    // The log may say so before the index does.
    log.stream(&mut driver, [user("q1", "then run the tests")]);
    assert_eq!(rows(&driver).len(), 1);
    assert!(rows(&driver)[0].starts_with("↑ sent, unread"));
    put_queue(&steady, &[]);
    driver.wait_for(is_index_change);
    assert_eq!(rows(&driver).len(), 1);
}

#[test]
fn there_are_at_most_six_rows_and_three_on_a_low_terminal() {
    let steady = FakeSteady::new();
    let ids: Vec<String> = (1..=9).map(|at| format!("q{at}")).collect();
    let messages: Vec<_> = ids.iter().map(|id| (id.as_str(), id.as_str())).collect();
    put_queue(&steady, &messages);
    let (mut driver, _log) = open(&steady, TAKES_BACK);
    let shown = rows(&driver);
    assert_eq!(shown.len(), 7);
    assert!(shown[0].contains("q1") && shown[5].contains("q6"));
    assert_eq!(shown[6], "… 3 more");
    driver.resize(Size::new(120, 30));
    assert_eq!(rows(&driver).len(), 7);
    driver.resize(Size::new(120, 29));
    let shown = rows(&driver);
    assert_eq!(shown.len(), 4);
    assert_eq!(shown[3], "… 6 more");
    assert_app_snapshots!(driver, "many");
}

#[test]
fn a_held_queue_says_what_it_waits_for() {
    let steady = FakeSteady::new();
    let mut held = queue(&[("q1", "then run the tests")]);
    held["held"] = true.into();
    steady.upsert_index_record("thread_queue", THREAD, held);
    let (mut driver, mut log) = open(&steady, TAKES_BACK);
    log.stream(&mut driver, [completed("f1")]);
    assert!(rows(&driver)[0].starts_with("◷ queued"));
    assert_shows(&driver, "held until you send a message");
    driver.resize(Size::new(60, 20));
    assert!(find(&driver, "held").x > 40);
}

const OTHER: &str = "01KCRT00000000000000000002";

fn alt(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::ALT)
}

const NEXT_OLDER: KeyCode = KeyCode::Up;
const NEXT_NEWER: KeyCode = KeyCode::Down;

/// Presses the vim preset's prefix key, and then this one.
fn prefix(driver: &mut Driver, key: char) {
    driver.key(control(' '));
    driver.key(KeyCode::Char(key));
}

fn thread() -> ThreadId {
    ThreadId::new(THREAD)
}

/// Has Steady do whatever it is asked. It answers a withdrawal with `outcome`, and its settings are
/// `settings`.
fn accept_all(steady: &FakeSteady, outcome: WithdrawalOutcome, settings: &'static str) {
    steady.respond_with(move |body, _| {
        Some(Outcome::Result(match body {
            RequestBody::ThreadSetDraft { .. } => ResponseBody::ThreadDraftSet,
            RequestBody::ThreadSend { .. }
            | RequestBody::ThreadInterruptAndSend { .. }
            | RequestBody::ThreadQueueSendNow { .. } => ResponseBody::ThreadSent {
                item_id: ItemId::new("sent"),
                queued: false,
            },
            RequestBody::ThreadInterrupt { .. } => ResponseBody::ThreadInterruptRequested,
            RequestBody::ThreadMessageWithdraw { .. } => {
                ResponseBody::ThreadMessageWithdrawn { outcome }
            }
            RequestBody::ThreadQueueEdit { .. } => ResponseBody::ThreadQueueEdited,
            RequestBody::ThreadQueueCancel { .. } => ResponseBody::ThreadQueueCancelled,
            RequestBody::ThreadQueueMove { .. } => ResponseBody::ThreadQueueMoved,
            RequestBody::SettingsText => ResponseBody::SettingsText {
                revision: SettingsRevision::new("r1"),
                text: settings.to_owned(),
            },
            _ => return None,
        }))
    });
}

fn accept(steady: &FakeSteady) {
    accept_all(steady, WithdrawalOutcome::Withdrawn, "");
}

fn refuse(steady: &FakeSteady, code: ErrorCode, is_it: fn(&RequestBody) -> bool) {
    let error = RequestError {
        code,
        message: "no".to_owned(),
        details: None,
    };
    steady.respond_with(move |body, _| is_it(body).then(|| Outcome::Error(error.clone())));
}

/// What was asked about messages, without the Drafts that were saved.
fn requests(steady: &FakeSteady) -> Vec<RequestBody> {
    let mut asked = asked(steady);
    asked.retain(|body| {
        !matches!(
            body,
            RequestBody::ThreadSetDraft { .. }
                | RequestBody::SettingsText
                | RequestBody::ThreadMarkRead { .. }
        )
    });
    asked
}

/// Asserts that these are the requests about messages after the first `skipped`, once they have come.
#[track_caller]
fn assert_requests(steady: &FakeSteady, skipped: usize, expected: &[RequestBody]) {
    let count = skipped + expected.len();
    common::wait_for(|| (requests(steady).len() >= count).then_some(()));
    assert_eq!(requests(steady)[skipped..], *expected);
}

fn edit(id: &str, text: &str) -> RequestBody {
    RequestBody::ThreadQueueEdit {
        thread_id: thread(),
        item_id: ItemId::new(id),
        text: text.to_owned(),
        attachments: None,
    }
}

fn cancel(id: &str) -> RequestBody {
    RequestBody::ThreadQueueCancel {
        thread_id: thread(),
        item_id: ItemId::new(id),
    }
}

fn move_before(id: &str, before: Option<&str>) -> RequestBody {
    RequestBody::ThreadQueueMove {
        thread_id: thread(),
        item_id: ItemId::new(id),
        before: before.map(ItemId::new),
    }
}

fn send_now(id: &str) -> RequestBody {
    RequestBody::ThreadQueueSendNow {
        thread_id: thread(),
        item_id: ItemId::new(id),
    }
}

fn withdraw(id: &str) -> RequestBody {
    RequestBody::ThreadMessageWithdraw {
        thread_id: thread(),
        item_id: ItemId::new(id),
    }
}

fn send(text: &str, follow_up: Option<FollowUp>) -> RequestBody {
    RequestBody::ThreadSend {
        thread_id: thread(),
        text: text.to_owned(),
        follow_up,
        attachments: Vec::new(),
    }
}

fn interrupt_and_send(text: &str) -> RequestBody {
    RequestBody::ThreadInterruptAndSend {
        thread_id: thread(),
        text: text.to_owned(),
        attachments: Vec::new(),
    }
}

/// Feeds the app what its Steady sends until this holds.
#[track_caller]
fn wait_until(driver: &mut Driver, holds: impl Fn(&Driver) -> bool) {
    while !holds(driver) {
        driver.wait_for(|_| true);
    }
}

/// Feeds the app what its Steady sends up to the answer that this matches.
fn wait_for_answer(driver: &mut Driver, is_it: fn(&ResponseBody) -> bool) {
    driver.wait_for(|event| {
        matches!(event, ClientEvent::Response { outcome: Outcome::Result(body), .. } if is_it(body))
    });
}

fn is_withdrawal(body: &ResponseBody) -> bool {
    matches!(body, ResponseBody::ThreadMessageWithdrawn { .. })
}

/// The first row of the composer.
fn written(driver: &Driver) -> String {
    let screen = driver.screen();
    let row = screen.lines().rev().find_map(|row| row.split_once("› "));
    let row = row.expect("the composer shows").1;
    row.trim_end_matches('"').trim_end().to_owned()
}

/// The states of the rows, from the top.
fn states(driver: &Driver) -> Vec<String> {
    let rows = rows(driver).into_iter();
    rows.map(|row| row.split("  ").next().unwrap().to_owned())
        .collect()
}

const TWO: &[(&str, &str)] = &[("q1", "run the tests"), ("q2", "update the PR")];

#[test]
fn a_up_edits_the_newest_and_then_older_ones_and_a_down_goes_back_to_the_draft() {
    let steady = FakeSteady::new();
    accept(&steady);
    put_queue(&steady, TWO);
    let (mut driver, _log) = open(&steady, TAKES_BACK);
    type_text(&mut driver, "a draft");
    driver.key(alt(NEXT_OLDER));
    assert_eq!(written(&driver), "update the PR");
    assert_eq!(states(&driver), ["◷ queued", "✎ editing"]);
    assert_shows(&driver, "editing · Enter saves, empty cancels");
    assert_app_snapshots!(driver, "editing");
    type_text(&mut driver, " now");

    // Going on to another one saves the first.
    driver.key(alt(NEXT_OLDER));
    assert_eq!(written(&driver), "run the tests");
    assert_eq!(states(&driver), ["✎ editing", "◷ queued"]);
    assert_requests(&steady, 0, &[edit("q2", "update the PR now")]);
    driver.key(alt(NEXT_OLDER));
    assert_shows(&driver, "the oldest Pending message that you can edit");
    assert_eq!(written(&driver), "run the tests");

    driver.key(alt(NEXT_NEWER));
    assert_eq!(written(&driver), "update the PR now");
    driver.key(alt(NEXT_NEWER));
    assert_eq!(written(&driver), "a draft");
    // What wasn't changed isn't saved.
    assert_eq!(requests(&steady).len(), 1);
}

#[test]
fn the_prefix_forms_do_the_same_as_the_alt_chords() {
    let steady = FakeSteady::new();
    accept(&steady);
    put_queue(&steady, TWO);
    let (mut driver, _log) = open(&steady, TAKES_BACK);
    prefix(&mut driver, 'u');
    assert_eq!(written(&driver), "update the PR");
    prefix(&mut driver, 'u');
    assert_eq!(written(&driver), "run the tests");
    prefix(&mut driver, 'U');
    assert_eq!(written(&driver), "update the PR");
    prefix(&mut driver, 'U');
    assert_eq!(written(&driver), "");
    prefix(&mut driver, 'q');
    steady.wait_for_request(|body| *body == send_now("q1"));
}

#[test]
fn enter_saves_an_edit_and_an_empty_one_cancels_the_message() {
    let steady = FakeSteady::new();
    accept(&steady);
    put_queue(&steady, TWO);
    let (mut driver, _log) = open(&steady, TAKES_BACK);
    driver.key(alt(NEXT_OLDER));
    type_text(&mut driver, "!");
    driver.key(KeyCode::Enter);
    assert_eq!(written(&driver), "");
    // It shows before Steady has answered, and stays once it has.
    assert!(rows(&driver)[1].contains("update the PR!"));
    wait_for_answer(&mut driver, |it| {
        matches!(it, ResponseBody::ThreadQueueEdited)
    });
    assert!(rows(&driver)[1].contains("update the PR!"));

    driver.key(alt(NEXT_OLDER));
    driver.key(control('u'));
    driver.key(KeyCode::Enter);
    assert_eq!(rows(&driver).len(), 1);
    wait_for_answer(&mut driver, |it| {
        matches!(it, ResponseBody::ThreadQueueCancelled)
    });
    assert_eq!(rows(&driver).len(), 1);
    assert_requests(&steady, 0, &[edit("q2", "update the PR!"), cancel("q2")]);
}

#[test]
fn an_edit_that_is_only_left_empty_changes_nothing() {
    let steady = FakeSteady::new();
    accept(&steady);
    put_queue(&steady, TWO);
    let (mut driver, _log) = open(&steady, TAKES_BACK);
    driver.key(alt(NEXT_OLDER));
    driver.key(control('u'));
    driver.key(alt(NEXT_NEWER));
    assert!(rows(&driver)[1].contains("update the PR"));
    assert_eq!(requests(&steady), []);
}

#[test]
fn a_sent_message_is_taken_back_to_edit_it_and_sent_again() {
    let steady = FakeSteady::new();
    accept(&steady);
    let (mut driver, mut log) = open(&steady, TAKES_BACK);
    log.stream(&mut driver, [user("s1", "use the old parser")]);
    driver.key(alt(NEXT_OLDER));
    type_text(&mut driver, ",");
    wait_for_answer(&mut driver, is_withdrawal);
    log.stream(&mut driver, [patch("s1", json!({ "type": "withdraw" }))]);
    // Only the edit has it now.
    assert_eq!(states(&driver), ["✎ editing"]);
    type_text(&mut driver, " please");
    driver.key(KeyCode::Enter);
    let again = send("use the old parser, please", Some(FollowUp::Steer));
    assert_requests(&steady, 0, &[withdraw("s1"), again]);
    assert!(rows(&driver).is_empty());
}

#[test]
fn an_edit_that_is_saved_before_the_answer_waits_for_it() {
    let steady = FakeSteady::new();
    accept(&steady);
    let (mut driver, mut log) = open(&steady, TAKES_BACK);
    log.stream(&mut driver, [user("s1", "use the old parser")]);
    driver.key(alt(NEXT_OLDER));
    type_text(&mut driver, "!");
    driver.key(KeyCode::Enter);
    assert_requests(&steady, 0, &[withdraw("s1")]);
    wait_for_answer(&mut driver, is_withdrawal);
    let again = send("use the old parser!", Some(FollowUp::Steer));
    steady.wait_for_request(|body| *body == again);
}

#[test]
fn a_message_that_was_read_first_says_so_and_the_edit_is_kept_as_the_draft() {
    let steady = FakeSteady::new();
    accept_all(&steady, WithdrawalOutcome::AlreadyRead, "");
    let (mut driver, mut log) = open(&steady, TAKES_BACK);
    type_text(&mut driver, "a draft");
    log.stream(&mut driver, [user("s1", "use the old parser")]);
    driver.key(alt(NEXT_OLDER));
    type_text(&mut driver, " of 2024");
    log.stream(&mut driver, [set_turn("s1")]);
    wait_until(&mut driver, |driver| states(driver) == ["↑ already read"]);
    assert_eq!(states(&driver), ["↑ already read"]);
    assert_shows(&driver, "your edit is in the Draft");
    // Writing goes on where it was.
    type_text(&mut driver, ".");
    assert_app_snapshots!(driver, "already_read");
    assert_eq!(written(&driver), "use the old parser of 2024.");
    assert_shows(&driver, "  a draft");
    driver.tick_at(6_000);
    assert!(rows(&driver).is_empty());
    let draft = "use the old parser of 2024.\na draft";
    steady.wait_for_request(|body| {
        matches!(body, RequestBody::ThreadSetDraft { text: Some(text), .. } if text == draft)
    });
}

#[test]
fn a_cancelled_message_that_was_read_first_says_so() {
    let steady = FakeSteady::new();
    accept_all(&steady, WithdrawalOutcome::AlreadyRead, "");
    let (mut driver, mut log) = open(&steady, TAKES_BACK);
    log.stream(&mut driver, [user("s1", "use the old parser")]);
    click_on(&mut driver, "use the old parser");
    driver.key(KeyCode::Char('d'));
    wait_for_answer(&mut driver, is_withdrawal);
    assert_eq!(states(&driver), ["↑ already read"]);
    assert_eq!(written(&driver), "");
}

#[test]
fn a_queued_message_that_goes_out_while_it_is_edited_is_taken_back() {
    let steady = FakeSteady::new();
    accept(&steady);
    put_queue(&steady, &[("q1", "run the tests")]);
    let (mut driver, mut log) = open(&steady, TAKES_BACK);
    driver.key(alt(NEXT_OLDER));
    type_text(&mut driver, "!");
    put_queue(&steady, &[]);
    driver.wait_for(is_index_change);
    assert_eq!(states(&driver), ["✎ editing"]);
    log.stream(&mut driver, [completed("f1"), user("q1", "run the tests")]);
    assert_requests(&steady, 0, &[withdraw("q1")]);
    assert_eq!(states(&driver), ["✎ editing"]);
    wait_for_answer(&mut driver, is_withdrawal);
    driver.key(KeyCode::Enter);
    let again = send("run the tests!", Some(FollowUp::Steer));
    steady.wait_for_request(|body| *body == again);
}

#[test]
fn an_edit_of_a_queued_message_that_the_agent_has_read_becomes_the_draft() {
    let steady = FakeSteady::new();
    accept(&steady);
    put_queue(&steady, &[("q1", "run the tests")]);
    let (mut driver, mut log) = open(&steady, TAKES_BACK);
    driver.key(alt(NEXT_OLDER));
    type_text(&mut driver, "!");
    // Its Turn comes with it, as in a log that is read later.
    log.stream(&mut driver, [read(user("q1", "run the tests"))]);
    assert_eq!(states(&driver), ["↑ already read"]);
    assert_eq!(requests(&steady), []);
    assert_eq!(written(&driver), "run the tests!");
}

#[test]
fn a_save_that_comes_too_late_for_the_queue_takes_the_message_back() {
    let steady = FakeSteady::new();
    refuse(&steady, ErrorCode::UnknownQueuedMessage, |body| {
        matches!(body, RequestBody::ThreadQueueEdit { .. })
    });
    accept(&steady);
    put_queue(&steady, &[("q1", "run the tests")]);
    let (mut driver, _log) = open(&steady, TAKES_BACK);
    driver.key(alt(NEXT_OLDER));
    type_text(&mut driver, "!");
    driver.key(KeyCode::Enter);

    wait_for_answer(&mut driver, is_withdrawal);
    let again = send("run the tests!", Some(FollowUp::Steer));
    let expected = [edit("q1", "run the tests!"), withdraw("q1"), again.clone()];
    steady.wait_for_request(|body| *body == again);
    assert_requests(&steady, 0, &expected);
}

#[test]
fn an_edit_that_steady_refuses_is_kept_as_the_draft() {
    let steady = FakeSteady::new();
    refuse(&steady, ErrorCode::QueueFull, |body| {
        matches!(body, RequestBody::ThreadQueueEdit { .. })
    });
    accept(&steady);
    put_queue(&steady, &[("q1", "run the tests")]);
    let (mut driver, _log) = open(&steady, TAKES_BACK);
    driver.key(alt(NEXT_OLDER));
    type_text(&mut driver, "!");
    driver.key(KeyCode::Enter);
    wait_until(&mut driver, |driver| written(driver) == "run the tests!");
    assert_eq!(written(&driver), "run the tests!");
    assert!(rows(&driver)[0].contains("run the tests "));
}

#[test]
fn a_harness_that_cannot_take_a_message_back_can_be_interrupted_for_it() {
    let steady = FakeSteady::new();
    accept(&steady);
    let (mut driver, mut log) = open(&steady, ONLY_STEERS);
    log.stream(&mut driver, [user("s1", "use the old parser")]);
    driver.key(alt(NEXT_OLDER));
    assert_shows(
        &driver,
        "This Harness can't take back a sent message; ! interrupts and sends it",
    );
    // It is selected, so that the key does that.
    for key in ['e', 'd'] {
        driver.key(KeyCode::Char(key));
        assert_shows(&driver, "This Harness can't take back a sent message");
    }
    assert_eq!(requests(&steady), []);
    driver.key(KeyCode::Char('!'));
    assert_requests(&steady, 0, &[interrupt_and_send("use the old parser")]);
}

#[test]
fn a_sent_message_that_can_be_taken_back_goes_out_after_an_interrupt() {
    let steady = FakeSteady::new();
    accept(&steady);
    let (mut driver, mut log) = open(&steady, TAKES_BACK);
    log.stream(&mut driver, [user("s1", "use the old parser")]);
    driver.key(KeyCode::Esc);
    type_text(&mut driver, "Q!");
    // Steady gives it to the agent again by itself.
    let interrupt = RequestBody::ThreadInterrupt {
        thread_id: thread(),
    };
    assert_requests(&steady, 0, &[interrupt]);
}

#[test]
fn a_enter_goes_against_what_the_settings_say() {
    let queue = "[threads]\nfollow_up = \"queue\"";
    for (settings, follow_up) in [("", FollowUp::Queue), (queue, FollowUp::Steer)] {
        let steady = FakeSteady::new();
        accept_all(&steady, WithdrawalOutcome::Withdrawn, settings);
        let (mut driver, _log) = open(&steady, TAKES_BACK);
        for (text, key) in [
            ("one", alt(KeyCode::Enter)),
            ("two", KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL)),
        ] {
            type_text(&mut driver, text);
            driver.key(key);
            assert_eq!(written(&driver), "");
            wait_for_answer(&mut driver, |it| {
                matches!(it, ResponseBody::SettingsText { .. })
            });
            let sent = send(text, Some(follow_up));
            steady.wait_for_request(|body| *body == sent);
        }
        // Enter leaves it to Steady.
        type_text(&mut driver, "three");
        driver.key(KeyCode::Enter);
        steady.wait_for_request(|body| *body == send("three", None));
    }
}

#[test]
fn a_enter_interrupts_a_harness_that_cannot_be_steered() {
    let steady = FakeSteady::new();
    accept(&steady);
    let (mut driver, _log) = open(&steady, &["interrupt"]);
    type_text(&mut driver, "stop that");
    driver.key(alt(KeyCode::Enter));
    assert_requests(&steady, 0, &[interrupt_and_send("stop that")]);
}

#[test]
fn a_refused_interrupt_and_send_puts_the_message_back() {
    let steady = FakeSteady::new();
    refuse(&steady, ErrorCode::InvalidMessage, |_| true);
    let (mut driver, _log) = open(&steady, &["interrupt"]);
    type_text(&mut driver, "stop that");
    driver.key(alt(KeyCode::Enter));
    assert_eq!(written(&driver), "");
    wait_until(&mut driver, |driver| written(driver) == "stop that");
    assert_eq!(written(&driver), "stop that");
}

#[test]
fn a_enter_queues_while_a_question_is_open() {
    let steady = FakeSteady::new();
    accept(&steady);
    // Even where it would interrupt otherwise.
    let (mut driver, mut log) = open(&steady, &["interrupt"]);
    let question = json!({
        "type": "question",
        "request_id": "r1",
        "prompts": [{
            "id": "p1",
            "text": "Which branch?",
            "choices": [],
            "multi_select": false,
            "free_text": true,
            "required": true,
        }],
    });
    log.stream(&mut driver, [create("ask", question)]);
    type_text(&mut driver, "and then the docs");
    driver.key(alt(KeyCode::Enter));
    let queued = send("and then the docs", Some(FollowUp::Queue));
    assert_requests(&steady, 0, &[queued]);
}

#[test]
fn a_enter_just_sends_while_nothing_runs() {
    let steady = FakeSteady::new();
    accept(&steady);
    let (mut driver, mut log) = open(&steady, TAKES_BACK);
    log.stream(&mut driver, [completed("f1")]);
    type_text(&mut driver, "go on");
    driver.key(alt(KeyCode::Enter));
    assert_requests(&steady, 0, &[send("go on", None)]);
}

#[test]
fn a_enter_on_an_empty_composer_sends_the_oldest_queued_message() {
    let steady = FakeSteady::new();
    accept(&steady);
    put_queue(&steady, TWO);
    let (mut driver, mut log) = open(&steady, TAKES_BACK);
    log.stream(&mut driver, [user("s1", "use the old parser")]);
    driver.key(alt(KeyCode::Enter));
    assert_requests(&steady, 0, &[send_now("q1")]);
    put_queue(&steady, &[]);
    driver.wait_for(is_index_change);
    driver.key(alt(KeyCode::Enter));
    assert_shows(&driver, "Nothing is queued");
}

#[test]
fn q_selects_a_row_whose_keys_edit_cancel_reorder_and_send_it() {
    let steady = FakeSteady::new();
    accept(&steady);
    put_queue(&steady, &[("q1", "one"), ("q2", "two"), ("q3", "three")]);
    let (mut driver, _log) = open(&steady, TAKES_BACK);
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Char('Q'));
    assert_shows(&driver, "e edit · d cancel · J/K move · ! send now");
    assert_app_snapshots!(driver, "selected");
    // The newest one comes first. Each press goes on from what the one before it did.
    type_text(&mut driver, "KKK");
    let order = |driver: &Driver| -> Vec<String> {
        let rows = rows(driver).into_iter();
        rows.map(|row| row.split_whitespace().last().unwrap().to_owned())
            .collect()
    };
    assert_eq!(order(&driver), ["three", "one", "two"]);
    type_text(&mut driver, "J");
    assert_eq!(order(&driver), ["one", "three", "two"]);
    type_text(&mut driver, "JJ");
    assert_eq!(order(&driver), ["one", "two", "three"]);
    let moves = [
        move_before("q3", Some("q2")),
        move_before("q3", Some("q1")),
        move_before("q3", Some("q2")),
        move_before("q3", None),
    ];
    assert_requests(&steady, 0, &moves);

    // Cancelling selects the next one, or the last that is left.
    type_text(&mut driver, "kd");
    assert_eq!(order(&driver), ["one", "three"]);
    type_text(&mut driver, "d");
    assert_eq!(order(&driver), ["one"]);
    assert_requests(&steady, 4, &[cancel("q2"), cancel("q3")]);
    type_text(&mut driver, "e");
    assert_eq!(written(&driver), "one");
    driver.key(KeyCode::Esc);
    type_text(&mut driver, "Q!");
    assert_shows(&driver, "Save the edit first");
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Enter);
    driver.key(KeyCode::Esc);
    type_text(&mut driver, "Q!");
    assert_requests(&steady, 6, &[send_now("q1")]);
}

#[test]
fn the_rows_follow_the_one_that_is_selected() {
    let steady = FakeSteady::new();
    let ids: Vec<String> = (1..=9).map(|at| format!("q{at}")).collect();
    let messages: Vec<_> = ids.iter().map(|id| (id.as_str(), id.as_str())).collect();
    put_queue(&steady, &messages);
    let (mut driver, _log) = open(&steady, TAKES_BACK);
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Char('Q'));
    let shown = rows(&driver);
    assert!(shown[0].contains("q4") && shown[5].contains("q9"));
    assert_eq!(shown[6], "… 3 more");
    type_text(&mut driver, "gg");
    assert!(rows(&driver)[0].contains("q1"));
    type_text(&mut driver, "Gj");
    // After the last one comes the composer.
    type_text(&mut driver, "hi");
    assert_eq!(written(&driver), "hi");
}

#[test]
fn a_click_selects_a_row_and_esc_goes_back_to_the_composer() {
    let steady = FakeSteady::new();
    accept(&steady);
    put_queue(&steady, TWO);
    let (mut driver, mut log) = open(&steady, TAKES_BACK);
    log.stream(&mut driver, [user("s1", "use the old parser")]);
    click_on(&mut driver, "use the old parser");
    type_text(&mut driver, "J");
    assert_shows(&driver, "Only queued messages can be reordered");
    type_text(&mut driver, "d");
    assert_requests(&steady, 0, &[withdraw("s1")]);
    click_on(&mut driver, "update the PR");
    driver.key(KeyCode::Esc);
    type_text(&mut driver, "d");
    assert_eq!(written(&driver), "d");
}

#[test]
fn a_message_that_a_stop_put_back_stays_selected_under_its_new_id() {
    let steady = FakeSteady::new();
    accept(&steady);
    put_queue(&steady, &[("q1", "run the tests")]);
    let (mut driver, mut log) = open(&steady, TAKES_BACK);
    log.stream(
        &mut driver,
        [user("s1", "one"), user("s2", "use the old parser")],
    );
    click_on(&mut driver, "use the old parser");
    let mut held = queue(&[
        ("n1", "one"),
        ("n2", "use the old parser"),
        ("q1", "run the tests"),
    ]);
    held["held"] = true.into();
    steady.upsert_index_record("thread_queue", THREAD, held);
    driver.wait_for(is_index_change);
    let withdrawn = |id| patch(id, json!({ "type": "withdraw" }));
    log.stream(&mut driver, [withdrawn("s1"), withdrawn("s2")]);
    driver.key(KeyCode::Char('d'));
    assert_requests(&steady, 0, &[cancel("n2")]);
}

#[test]
fn a_cancelled_message_is_not_recalled_any_more() {
    let steady = FakeSteady::new();
    accept(&steady);
    let (mut driver, _log) = open(&steady, TAKES_BACK);
    type_text(&mut driver, "never mind");
    driver.key(KeyCode::Enter);
    wait_for_answer(&mut driver, |it| {
        matches!(it, ResponseBody::ThreadSent { .. })
    });
    put_queue(&steady, &[("q1", "never mind")]);
    driver.wait_for(is_index_change);
    driver.key(KeyCode::Up);
    assert_eq!(written(&driver), "never mind");
    driver.key(KeyCode::Down);
    click_on(&mut driver, "never mind");
    driver.key(KeyCode::Char('d'));
    wait_for_answer(&mut driver, |it| {
        matches!(it, ResponseBody::ThreadQueueCancelled)
    });
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Up);
    assert_eq!(written(&driver), "Fix the build");
}

#[test]
fn a_message_that_was_taken_back_is_not_lost_when_the_thread_is_left_or_stead_quits() {
    let steady = FakeSteady::new();
    accept(&steady);
    let other = json!({ "cwd": CWD, "title": "Harden CI", "project_id": "stead" });
    steady.upsert_index_record("thread", OTHER, other);
    steady.append_thread_log(&ThreadId::new(OTHER), []);
    let (mut driver, mut log) = open(&steady, TAKES_BACK);
    log.stream(&mut driver, [user("s1", "use the old parser")]);
    driver.key(alt(NEXT_OLDER));
    type_text(&mut driver, "!");
    wait_for_answer(&mut driver, is_withdrawal);
    log.stream(&mut driver, [patch("s1", json!({ "type": "withdraw" }))]);
    click_on(&mut driver, "Harden CI");
    driver.wait_for(is_snapshot);
    assert_eq!(written(&driver), "");
    click_on(&mut driver, "Fix the build");
    driver.wait_for(is_snapshot);
    assert_eq!(written(&driver), "use the old parser!");

    // The same as the Thread is left for good.
    log.stream(&mut driver, [user("s2", "in Rust")]);
    driver.key(alt(NEXT_OLDER));
    type_text(&mut driver, "!");
    assert_eq!(written(&driver), "in Rust!");
    prefix(&mut driver, 'd');
    assert_eq!(driver.app().exit, Some(Exit::Quit));
    let draft = "in Rust!\nuse the old parser!";
    steady.wait_for_request(|body| {
        matches!(body, RequestBody::ThreadSetDraft { text: Some(text), .. } if text == draft)
    });
}

#[test]
fn a_message_that_was_taken_back_survives_an_edit_that_is_left_empty() {
    let steady = FakeSteady::new();
    accept(&steady);
    let (mut driver, mut log) = open(&steady, TAKES_BACK);
    log.stream(&mut driver, [user("s1", "use the old parser")]);
    driver.key(alt(NEXT_OLDER));
    driver.key(control('u'));
    wait_for_answer(&mut driver, is_withdrawal);
    prefix(&mut driver, 'd');
    assert_eq!(driver.app().exit, Some(Exit::Quit));
    steady.wait_for_request(|body| {
        matches!(body, RequestBody::ThreadSetDraft { text: Some(text), .. } if text == "use the old parser")
    });
}

#[test]
fn a_message_that_waits_for_the_settings_is_not_lost_when_stead_quits() {
    let steady = FakeSteady::new();
    accept(&steady);
    let (mut driver, _log) = open(&steady, TAKES_BACK);
    type_text(&mut driver, "and the docs");
    driver.key(alt(KeyCode::Enter));
    prefix(&mut driver, 'd');
    steady.wait_for_request(|body| {
        matches!(body, RequestBody::ThreadSetDraft { text: Some(text), .. } if text == "and the docs")
    });
}

#[test]
fn looking_through_sent_messages_changes_nothing() {
    let steady = FakeSteady::new();
    accept(&steady);
    let (mut driver, mut log) = open(&steady, TAKES_BACK);
    log.stream(&mut driver, [user("s1", "one"), user("s2", "two")]);
    type_text(&mut driver, "a draft");
    for text in ["two", "one"] {
        driver.key(alt(NEXT_OLDER));
        assert_eq!(written(&driver), text);
    }
    for text in ["two", "a draft"] {
        driver.key(alt(NEXT_NEWER));
        assert_eq!(written(&driver), text);
    }
    driver.key(alt(NEXT_OLDER));
    driver.key(KeyCode::Enter);
    assert_eq!(written(&driver), "a draft");
    // Only a change takes one back.
    driver.key(alt(NEXT_OLDER));
    type_text(&mut driver, "!");
    assert_requests(&steady, 0, &[withdraw("s2")]);
}

#[test]
fn an_edit_that_waits_for_the_answer_can_be_opened_again() {
    let steady = FakeSteady::new();
    accept(&steady);
    let (mut driver, mut log) = open(&steady, TAKES_BACK);
    log.stream(&mut driver, [user("s1", "use the old parser")]);
    driver.key(alt(NEXT_OLDER));
    type_text(&mut driver, " of");
    driver.key(KeyCode::Enter);
    assert!(rows(&driver)[0].starts_with("↑ sent, unread  use the old parser of"));
    driver.key(alt(NEXT_OLDER));
    assert_eq!(written(&driver), "use the old parser of");
    type_text(&mut driver, " 2024");
    wait_for_answer(&mut driver, is_withdrawal);
    driver.key(KeyCode::Enter);
    let again = send("use the old parser of 2024", Some(FollowUp::Steer));
    assert_requests(&steady, 0, &[withdraw("s1"), again]);
}

#[test]
fn a_saved_edit_that_waits_for_the_answer_is_not_lost_when_stead_quits() {
    let steady = FakeSteady::new();
    accept(&steady);
    let (mut driver, mut log) = open(&steady, TAKES_BACK);
    log.stream(&mut driver, [user("s1", "use the old parser")]);
    driver.key(alt(NEXT_OLDER));
    type_text(&mut driver, "!");
    driver.key(KeyCode::Enter);
    prefix(&mut driver, 'd');
    steady.wait_for_request(|body| {
        matches!(body, RequestBody::ThreadSetDraft { text: Some(text), .. } if text == "use the old parser!")
    });
}

#[test]
fn a_second_edit_replaces_a_first_one_that_came_too_late() {
    let steady = FakeSteady::new();
    refuse(&steady, ErrorCode::UnknownQueuedMessage, |body| {
        matches!(body, RequestBody::ThreadQueueEdit { .. })
    });
    accept(&steady);
    put_queue(&steady, &[("q1", "run the tests")]);
    let (mut driver, _log) = open(&steady, TAKES_BACK);
    driver.key(alt(NEXT_OLDER));
    type_text(&mut driver, "!");
    driver.key(KeyCode::Enter);
    driver.key(alt(NEXT_OLDER));
    type_text(&mut driver, "!");
    wait_for_answer(&mut driver, is_withdrawal);
    assert_eq!(states(&driver), ["✎ editing"]);
    driver.key(KeyCode::Enter);
    let again = send("run the tests!!", Some(FollowUp::Steer));
    let expected = [edit("q1", "run the tests!"), withdraw("q1"), again];
    assert_requests(&steady, 0, &expected);
}

#[test]
fn an_edit_follows_its_message_that_a_stop_put_back() {
    let steady = FakeSteady::new();
    accept(&steady);
    let (mut driver, mut log) = open(&steady, TAKES_BACK);
    log.stream(&mut driver, [user("s1", "use the old parser")]);
    driver.key(alt(NEXT_OLDER));
    log.stream(&mut driver, [patch("s1", json!({ "type": "withdraw" }))]);
    put_held_queue(&steady, &[("n1", "use the old parser")]);
    driver.wait_for(is_index_change);
    assert_eq!(states(&driver), ["✎ editing"]);
    type_text(&mut driver, "!");
    driver.key(KeyCode::Enter);
    assert_requests(&steady, 0, &[edit("n1", "use the old parser!")]);
}

#[test]
fn a_message_that_a_stop_put_back_first_is_not_sent_twice() {
    let steady = FakeSteady::new();
    accept(&steady);
    let (mut driver, mut log) = open(&steady, TAKES_BACK);
    log.stream(&mut driver, [user("s1", "use the old parser")]);
    // This is on its way, and comes before the answer does.
    put_held_queue(&steady, &[("n1", "use the old parser")]);
    driver.key(alt(NEXT_OLDER));
    type_text(&mut driver, "!");
    driver.key(KeyCode::Enter);
    wait_for_answer(&mut driver, is_withdrawal);
    let expected = [withdraw("s1"), edit("n1", "use the old parser!")];
    assert_requests(&steady, 0, &expected);
}

#[test]
fn the_selection_waits_for_a_message_between_the_queue_and_the_log() {
    let steady = FakeSteady::new();
    accept(&steady);
    put_queue(&steady, TWO);
    let (mut driver, mut log) = open(&steady, TAKES_BACK);
    click_on(&mut driver, "run the tests");
    put_queue(&steady, &TWO[1..]);
    driver.wait_for(is_index_change);
    // It isn't the other one that is cancelled.
    driver.key(KeyCode::Char('d'));
    log.stream(&mut driver, [user("q1", "run the tests")]);
    driver.key(KeyCode::Char('d'));
    assert_requests(&steady, 0, &[withdraw("q1")]);
}

#[test]
fn a_message_that_is_read_while_it_is_only_looked_at_leaves_the_draft_alone() {
    let steady = FakeSteady::new();
    accept(&steady);
    let (mut driver, mut log) = open(&steady, TAKES_BACK);
    type_text(&mut driver, "a draft");
    log.stream(&mut driver, [user("s1", "use the old parser")]);
    driver.key(alt(NEXT_OLDER));
    log.stream(&mut driver, [set_turn("s1")]);
    assert_eq!(states(&driver), ["↑ already read"]);
    assert_eq!(written(&driver), "a draft");
}

#[test]
fn an_edit_that_is_opened_again_is_kept_if_its_message_cannot_be_taken_back() {
    let steady = FakeSteady::new();
    refuse(&steady, ErrorCode::UnknownQueuedMessage, |body| {
        matches!(body, RequestBody::ThreadQueueEdit { .. })
    });
    refuse(&steady, ErrorCode::UnsupportedCapability, |body| {
        matches!(body, RequestBody::ThreadMessageWithdraw { .. })
    });
    accept(&steady);
    put_queue(&steady, &[("q1", "run the tests")]);
    let (mut driver, _log) = open(&steady, TAKES_BACK);
    driver.key(alt(NEXT_OLDER));
    type_text(&mut driver, "!");
    driver.key(KeyCode::Enter);
    driver.key(alt(NEXT_OLDER));
    wait_until(&mut driver, |driver| {
        driver.screen().contains("your edit is in the Draft")
    });
    assert_eq!(written(&driver), "run the tests!");
}

#[test]
fn a_late_answer_to_a_first_edit_does_not_undo_the_second() {
    let steady = FakeSteady::new();
    refuse(&steady, ErrorCode::UnknownQueuedMessage, |body| {
        matches!(body, RequestBody::ThreadQueueEdit { .. })
    });
    accept(&steady);
    put_queue(&steady, &[("q1", "run the tests")]);
    let (mut driver, mut log) = open(&steady, TAKES_BACK);
    // On its way before anything is saved.
    log.append([user("q1", "run the tests")]);
    driver.key(alt(NEXT_OLDER));
    type_text(&mut driver, "!");
    driver.key(KeyCode::Enter);
    driver.key(alt(NEXT_OLDER));
    type_text(&mut driver, "!");
    driver.wait_for(|event| matches!(event, ClientEvent::ThreadLogEntry { .. }));
    driver.key(KeyCode::Enter);
    wait_for_answer(&mut driver, is_withdrawal);
    let again = send("run the tests!!", Some(FollowUp::Steer));
    let expected = [edit("q1", "run the tests!"), withdraw("q1"), again];
    assert_requests(&steady, 0, &expected);
}

#[test]
fn the_selection_does_not_go_to_another_message_that_says_the_same() {
    let steady = FakeSteady::new();
    accept(&steady);
    put_queue(&steady, &[("q1", "continue"), ("q2", "continue")]);
    let (mut driver, mut log) = open(&steady, TAKES_BACK);
    driver.key(KeyCode::Esc);
    type_text(&mut driver, "Qk");
    put_queue(&steady, &[("q2", "continue")]);
    driver.wait_for(is_index_change);
    driver.key(KeyCode::Char('d'));
    log.stream(&mut driver, [user("q1", "continue")]);
    driver.key(KeyCode::Char('d'));
    assert_requests(&steady, 0, &[withdraw("q1")]);
}

#[test]
fn emacs_has_the_same_keys_for_the_messages() {
    let steady = FakeSteady::new();
    accept(&steady);
    put_queue(&steady, TWO);
    let (mut driver, _log) = open(&steady, TAKES_BACK);
    driver.save_config("keys.preset = 'emacs'");
    driver.key(alt(NEXT_OLDER));
    assert_eq!(written(&driver), "update the PR");
    // What was sent before doesn't take the message's place.
    driver.key(KeyCode::Up);
    assert_eq!(written(&driver), "update the PR");
    type_text(&mut driver, "!");
    driver.key(KeyCode::Enter);
    driver.key(control('z'));
    driver.key(KeyCode::Char('q'));
    assert_requests(&steady, 0, &[edit("q2", "update the PR!"), send_now("q1")]);
}

#[test]
fn another_preset_changes_the_keys_of_an_open_edit() {
    let steady = FakeSteady::new();
    accept(&steady);
    put_queue(&steady, TWO);
    let (mut driver, _log) = open(&steady, TAKES_BACK);
    driver.key(alt(NEXT_OLDER));
    driver.key(KeyCode::Esc);
    driver.save_config("keys.preset = 'emacs'");
    driver.key(KeyCode::End);
    type_text(&mut driver, " x");
    assert_eq!(written(&driver), "update the PR x");
    // Back in vim, Esc leaves INSERT again.
    driver.save_config("keys.preset = 'vim'");
    driver.key(KeyCode::Esc);
    type_text(&mut driver, "x");
    assert_eq!(written(&driver), "update the PR");
}

#[test]
fn a_enter_goes_to_the_end_of_the_conversation() {
    let steady = FakeSteady::new();
    accept(&steady);
    let (mut driver, mut log) = open(&steady, TAKES_BACK);
    let long = vec!["line"; 80].join("  \n");
    log.stream(&mut driver, [text("a1", "assistant_message", &long)]);
    driver.key(KeyCode::PageUp);
    assert_shows(&driver, "more below");
    type_text(&mut driver, "and the docs");
    driver.key(alt(KeyCode::Enter));
    assert_hides(&driver, "more below");
}

#[test]
fn a_new_message_that_says_the_same_is_not_taken_for_one_that_a_stop_put_back() {
    let steady = FakeSteady::new();
    steady.respond_with(|body, _| {
        matches!(body, RequestBody::ThreadSend { .. }).then(|| {
            Outcome::Result(ResponseBody::ThreadSent {
                item_id: ItemId::new("n1"),
                queued: true,
            })
        })
    });
    accept(&steady);
    let (mut driver, mut log) = open(&steady, TAKES_BACK);
    log.stream(&mut driver, [user("s1", "continue")]);
    type_text(&mut driver, "continue");
    driver.key(KeyCode::Enter);
    wait_for_answer(&mut driver, |it| {
        matches!(it, ResponseBody::ThreadSent { .. })
    });
    // Its record comes only after the other one was cancelled, and before that is answered.
    put_queue(&steady, &[("n1", "continue")]);
    click_on(&mut driver, "↑ sent");
    driver.key(KeyCode::Char('d'));
    wait_for_answer(&mut driver, is_withdrawal);
    assert_shows(&driver, "Cancelled the message");
    // Nothing else went out before this.
    driver.key(control('c'));
    steady.wait_for_request(|body| matches!(body, RequestBody::ThreadInterrupt { .. }));
    let interrupt = RequestBody::ThreadInterrupt {
        thread_id: thread(),
    };
    assert_requests(&steady, 1, &[withdraw("s1"), interrupt]);
}

#[test]
fn every_key_can_be_bound_to_something_else() {
    let steady = FakeSteady::new();
    accept(&steady);
    put_queue(&steady, TWO);
    let (mut driver, _log) = open(&steady, TAKES_BACK);
    driver.save_config(
        "[keys.global]\n'F2' = 'select_pending'\n'F3' = 'edit_pending'\n'F4' = 'edit_newer_pending'\n\
         'F5' = 'send_other_way'\n\
         [keys.pending]\n'x' = 'cancel_message'\n'd' = 'none'\n'c' = 'edit_message'\n\
         '-' = 'move_message_up'\n'+' = 'move_message_down'\n's' = 'send_message_now'",
    );
    driver.key(KeyCode::F(2));
    type_text(&mut driver, "-+dx");
    let expected = [
        move_before("q2", Some("q1")),
        move_before("q2", None),
        cancel("q2"),
    ];
    assert_requests(&steady, 0, &expected);
    driver.key(KeyCode::Char('c'));
    assert_eq!(written(&driver), "run the tests");
    driver.key(KeyCode::F(4));
    assert_eq!(written(&driver), "");
    driver.key(KeyCode::F(3));
    assert_eq!(written(&driver), "run the tests");
    driver.key(KeyCode::Enter);
    driver.key(KeyCode::F(2));
    driver.key(KeyCode::Char('s'));
    driver.key(KeyCode::F(5));
    assert_requests(&steady, 3, &[send_now("q1"), send_now("q1")]);
}
