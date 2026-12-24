//! Browsing an open Thread's conversation in `stead`'s TUI: paging back through a long one, find,
//! copy, the read watermark and the Subagent View.

mod common;

use common::app_driver::{AppDriver, SteadTui};
use common::fake_steady::FakeSteady;
use common::open_thread::*;
use ratatui::crossterm::event::{KeyCode, KeyModifiers};
use serde_json::{Value, json};
use stead_client::ClientEvent;
use stead_protocol::request::{Outcome, RequestBody, ResponseBody};
use stead_protocol::stream::Stream;
use stead_protocol::thread_log::{ItemId, SubagentId, ThreadId};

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
