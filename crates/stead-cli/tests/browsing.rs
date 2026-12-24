//! Browsing an open Thread's conversation in `stead`'s TUI: paging back through a long one, find,
//! copy, the read watermark and the Subagent View.

mod common;

use common::app_driver::{AppDriver, SteadTui};
use common::fake_steady::FakeSteady;
use common::open_thread::*;
use ratatui::crossterm::event::KeyCode;
use ratatui::layout::Size;
use serde_json::Value;
use stead_client::ClientEvent;
use stead_protocol::request::RequestBody;
use stead_protocol::stream::Stream;
use stead_protocol::thread_log::ThreadId;

/// How many items `stead` opens a Thread with.
const TAIL: usize = 200;

fn press(driver: &mut AppDriver<SteadTui>, keys: &str) {
    for key in keys.chars() {
        driver.key(KeyCode::Char(key));
    }
}

/// The TUI with the Thread open on these items, without the sidebar, and the conversation focused.
fn open_on(steady: &FakeSteady, log: &mut Log<'_>, bodies: Vec<Value>) -> AppDriver<SteadTui> {
    log.append(bodies);
    let mut driver = open(steady);
    driver.key(TOGGLE_SIDEBAR);
    driver.tick();
    driver.key(KeyCode::Esc);
    driver
}

/// The user's messages `message 001` and on.
fn messages(count: usize) -> Vec<Value> {
    let numbers = 1..=count;
    numbers
        .map(|number| user(&format!("m{number:03}"), &format!("message {number:03}")))
        .collect()
}

fn is_page(event: &ClientEvent) -> bool {
    matches!(event, ClientEvent::ThreadLogPage { .. })
}

/// The `thread_log_page` requests so far, as the item and the limit of each.
fn pages_asked(steady: &FakeSteady) -> Vec<(String, u32)> {
    let requests = asked(steady).into_iter();
    let pages = requests.filter_map(|body| match body {
        RequestBody::ThreadLogPage { before, limit, .. } => Some((before.to_string(), limit)),
        _ => None,
    });
    pages.collect()
}

#[test]
fn a_thread_opens_on_a_tail_window_and_loads_older_items_above_it() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let mut driver = open_on(&steady, &mut log, messages(TAIL + 50));

    let subscribed = steady.requests().into_iter().find_map(|request| {
        let RequestBody::Subscribe { stream, .. } = request.body else {
            return None;
        };
        let Stream::ThreadLog { tail, .. } = stream else {
            return None;
        };
        Some(tail)
    });
    assert_eq!(subscribed, Some(Some(200)));
    assert_shows(&driver, "message 250");
    // Reading what is there asks for nothing.
    press(&mut driver, "kkk");
    driver.key(KeyCode::PageUp);
    assert_eq!(pages_asked(&steady), []);

    press(&mut driver, "gg");
    assert_shows(&driver, "message 051");
    assert_shows(&driver, "loading earlier items");
    steady.wait_for_request(|body| matches!(body, RequestBody::ThreadLogPage { .. }));
    assert_eq!(pages_asked(&steady), [("m051".to_owned(), 200)]);
    driver.wait_for(is_page);
    // What was on the screen stays there, and what came before is above it.
    assert_hides(&driver, "loading earlier items");
    assert_shows(&driver, "message 051");
    assert_hides(&driver, "message 001");
    press(&mut driver, "gg");
    assert_shows(&driver, "message 001");
    // There is nothing before it, so nothing is asked for.
    press(&mut driver, "kkgg");
    assert_eq!(pages_asked(&steady).len(), 1);
}

#[test]
fn a_thread_that_fits_the_tail_window_asks_for_no_more() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let mut driver = open_on(&steady, &mut log, messages(3));
    press(&mut driver, "ggkk");
    driver.key(KeyCode::PageUp);
    assert_eq!(pages_asked(&steady), []);
    assert_hides(&driver, "loading earlier items");
}

#[test]
fn a_turn_that_began_before_the_tail_window_is_still_working() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let mut bodies = vec![user("u", "Go"), set_turn("u"), started()];
    bodies.extend((0..TAIL).map(|at| tool(&format!("c{at}"), "ls", "completed")));
    let mut driver = open_on(&steady, &mut log, bodies);
    assert_shows(&driver, "working");
    // How long it has taken isn't known without its start.
    log.stream(
        &mut driver,
        [text("a", "assistant_message", "Done"), completed("end")],
    );
    assert_shows(&driver, "idle");
    assert_shows(&driver, "Worked ›");
}

#[test]
fn a_turn_stays_open_when_older_items_of_it_load() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let mut bodies = vec![user("u", "Go"), set_turn("u"), started()];
    bodies.extend((0..TAIL + 10).map(|at| {
        let title = format!("echo {at:03}");
        tool(&format!("c{at}"), &title, "failed")
    }));
    bodies.extend([text("a", "assistant_message", "Done"), completed("end")]);
    let mut driver = open_on(&steady, &mut log, bodies);
    press(&mut driver, "gg");
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "Worked · ");
    assert_shows(&driver, "failed ⌄");
    press(&mut driver, "k");
    assert_shows(&driver, "█  Worked");
    driver.wait_for(is_page);
    // What was on the screen stays there, under the older calls, and the cursor stays on it
    // though the line it was on has moved up.
    assert_hides(&driver, "Worked");
    let screen = driver.screen();
    assert_eq!(screen.matches('█').count(), 1, "{screen}");
    assert!(screen.lines().nth(2).unwrap().contains('█'), "{screen}");
    press(&mut driver, "gg");
    assert_shows(&driver, "failed ⌄");
    assert_shows(&driver, "$ echo 000");
}

/// Lets more than the read watermark's delay pass.
fn wait_to_read(driver: &mut AppDriver<SteadTui>) {
    for _ in 0..10 {
        driver.tick();
    }
}

/// The seqs that the Thread has been marked as read up to, in order, waiting for the last one.
fn marked_up_to(steady: &FakeSteady, last: u64) -> Vec<u64> {
    let is_last = |body: &RequestBody| matches!(body, RequestBody::ThreadMarkRead { seq, .. } if *seq == last);
    steady.wait_for_request(is_last);
    let requests = asked(steady).into_iter();
    let marks = requests.filter_map(|body| match body {
        RequestBody::ThreadMarkRead { thread_id, seq } => {
            assert_eq!(thread_id, ThreadId::new(THREAD));
            Some(seq)
        }
        _ => None,
    });
    marks.collect()
}

#[test]
fn a_thread_whose_head_shows_is_marked_read_after_a_moment() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let mut driver = open_on(&steady, &mut log, messages(3));
    driver.tick();
    driver.tick();
    wait_to_read(&mut driver);
    // Once is enough for one head.
    wait_to_read(&mut driver);
    assert_eq!(marked_up_to(&steady, 3), [3]);

    log.stream(&mut driver, [user("m4", "message 004")]);
    // Not at once: it may be gone before anyone saw it.
    driver.tick();
    log.stream(&mut driver, [user("m5", "message 005")]);
    wait_to_read(&mut driver);
    assert_eq!(marked_up_to(&steady, 5), [3, 5]);
}

#[test]
fn a_thread_is_not_marked_read_while_its_head_cannot_be_seen() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let mut driver = open_on(&steady, &mut log, messages(60));
    wait_to_read(&mut driver);
    assert_eq!(marked_up_to(&steady, 60), [60]);

    // Scrolled up.
    driver.key(KeyCode::PageUp);
    log.stream(&mut driver, [user("m61", "message 061")]);
    wait_to_read(&mut driver);
    // Behind a popup.
    press(&mut driver, "G");
    driver.key(KeyCode::F(1));
    wait_to_read(&mut driver);
    driver.key(KeyCode::Esc);
    // Behind the sidebar, where there is room for one region.
    driver.resize(Size::new(60, 20));
    driver.key(TOGGLE_SIDEBAR);
    wait_to_read(&mut driver);
    log.stream(&mut driver, [user("m62", "message 062")]);
    driver.key(TOGGLE_SIDEBAR);
    wait_to_read(&mut driver);
    assert_eq!(marked_up_to(&steady, 62), [60, 62]);
}

#[test]
fn y_copies_the_item_under_the_cursor_and_capital_y_the_thread_id() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let answer = "Use **this**:\n\n```sh\nmake\n```";
    let bodies = vec![
        user("u", "How do I build?"),
        set_turn("u"),
        started(),
        text("r", "reasoning", "Look first."),
        tool("c", "cargo build", "completed"),
        append_output("c", "Finished\n"),
        text("a", "assistant_message", answer),
        completed("end"),
    ];
    let mut driver = open_on(&steady, &mut log, bodies);

    press(&mut driver, "y");
    assert_shows(&driver, "Copied");
    press(&mut driver, "ky");
    // The folded work, with everything in it.
    press(&mut driver, "kky");
    driver.key(KeyCode::Enter);
    press(&mut driver, "Y");
    assert_shows(&driver, "Copied the Thread id");

    assert_eq!(
        driver.copied(),
        [
            answer,
            "Look first.\n\ncargo build\nFinished",
            "How do I build?",
            THREAD,
        ]
    );
}
