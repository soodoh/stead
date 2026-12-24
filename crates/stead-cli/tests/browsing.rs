//! Browsing an open Thread's conversation in `stead`'s TUI: paging back through a long one, find,
//! copy, the read watermark and the Subagent View.

mod common;

use common::app_driver::{AppDriver, SteadTui};
use common::fake_steady::FakeSteady;
use common::open_thread::*;
use ratatui::crossterm::event::KeyCode;
use ratatui::layout::Size;
use ratatui::style::{Color, Modifier};
use serde_json::{Value, json};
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

/// The line under the composer.
fn status(driver: &AppDriver<SteadTui>) -> String {
    let screen = driver.screen();
    let rows: Vec<&str> = screen.lines().collect();
    rows[rows.len() - 2].trim_matches('"').trim().to_owned()
}

/// The text of the cells that are highlighted as matches, one string for each stretch.
fn highlighted(driver: &AppDriver<SteadTui>) -> Vec<String> {
    let buffer = driver.buffer();
    let mut found: Vec<String> = Vec::new();
    let mut before = false;
    for cell in buffer.content() {
        let is_match = cell.modifier.contains(Modifier::REVERSED) && cell.fg == Color::Yellow;
        if is_match {
            match found.last_mut() {
                Some(last) if before => last.push_str(cell.symbol()),
                _ => found.push(cell.symbol().to_owned()),
            }
        }
        before = is_match;
    }
    found
}

#[test]
fn slash_finds_in_the_thread_with_smart_case_and_steps_through_the_matches() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let bodies = vec![
        user("m1", "Fix the Build"),
        user("m2", "the build is red"),
        user("m3", "something else"),
        user("m4", "build it again"),
        started(),
        set_turn("m1"),
        set_turn("m2"),
        set_turn("m3"),
        set_turn("m4"),
        completed("end"),
    ];
    let mut driver = open_on(&steady, &mut log, bodies);

    press(&mut driver, "/buil");
    // It takes a key that would otherwise move the cursor.
    press(&mut driver, "d");
    assert_eq!(status(&driver), "/build█  3 matches");
    assert_eq!(highlighted(&driver), ["Build", "build", "build"]);
    driver.key(KeyCode::Enter);
    assert_eq!(status(&driver), "/build  1 of 3 · n N step · Esc close");
    let newest = find(&driver, "█").y;
    press(&mut driver, "n");
    assert_eq!(status(&driver), "/build  2 of 3 · n N step · Esc close");
    // The cursor goes up to it, past the message without a match.
    assert!(find(&driver, "█").y < newest);
    // Past the oldest it goes round.
    press(&mut driver, "nn");
    assert_eq!(status(&driver), "/build  1 of 3 · n N step · Esc close");
    press(&mut driver, "N");
    assert_eq!(status(&driver), "/build  3 of 3 · n N step · Esc close");
    driver.key(KeyCode::Esc);
    assert!(status(&driver).starts_with("connected · idle"));
    assert_eq!(highlighted(&driver), [] as [&str; 0]);

    // With a capital, only its own case matches.
    press(&mut driver, "/Buil");
    assert_eq!(status(&driver), "/Buil█  1 match");
    driver.key(KeyCode::Backspace);
    press(&mut driver, "lds");
    assert_eq!(status(&driver), "/Builds█  no matches");
    driver.key(KeyCode::Esc);
    assert!(status(&driver).starts_with("connected · idle"));
}

#[test]
fn find_opens_whatever_hides_a_match() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let output = (0..100)
        .map(|at| match at {
            3 => "needle in the output".to_owned(),
            at => format!("line {at}"),
        })
        .collect::<Vec<_>>()
        .join("\n");
    let inside = |mut body: Value| {
        body["item"]["scope"] = "s".into();
        body
    };
    let bodies = vec![
        user("u", "Go"),
        set_turn("u"),
        started(),
        text("r", "reasoning", "A needle in a thought."),
        tool("c", "cargo test", "completed"),
        append_output("c", &output),
        helper("s", "Look around", "completed"),
        inside(text("s1", "assistant_message", "The needle is in the hay.")),
        inside(tool("s2", "ls hay", "completed")),
        text("a", "assistant_message", "Found it."),
        completed("end"),
    ];
    let mut driver = open_on(&steady, &mut log, bodies);
    assert_hides(&driver, "needle");

    press(&mut driver, "/needle");
    assert_eq!(status(&driver), "/needle█  3 matches");
    driver.key(KeyCode::Enter);
    // The newest is in the Subagent, whose row has it too.
    assert_shows(&driver, "The needle is in the hay.");
    assert_eq!(highlighted(&driver), ["needle", "needle"]);
    press(&mut driver, "n");
    assert_shows(&driver, "needle in the output");
    press(&mut driver, "n");
    assert_shows(&driver, "A needle in a thought.");
    assert_eq!(status(&driver), "/needle  3 of 3 · n N step · Esc close");
    // What was opened stays open.
    driver.key(KeyCode::Esc);
    assert_shows(&driver, "$ cargo test");
    assert_shows(&driver, "… 60 earlier lines");
}

#[test]
fn find_shows_what_the_settings_hide() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let bodies = vec![
        user("u", "Go"),
        set_turn("u"),
        started(),
        text("r", "reasoning", "A needle in a thought."),
        tool("c", "grep needle", "completed"),
        text("a", "assistant_message", "Found it."),
    ];
    let mut driver = open_on(&steady, &mut log, bodies);
    driver.save_config("conversation = { thinking = 'hide', tools = 'hide' }");
    assert_hides(&driver, "needle");

    press(&mut driver, "/needle");
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "$ grep needle");
    press(&mut driver, "n");
    assert_shows(&driver, "A needle in a thought.");
}

#[test]
fn find_pages_back_for_matches_that_are_not_loaded() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let mut bodies = messages(TAIL + 300);
    bodies[9] = user("m010", "needle one");
    bodies[449] = user("m450", "needle two");
    let mut driver = open_on(&steady, &mut log, bodies);

    press(&mut driver, "/needle");
    // There may be more in what isn't loaded.
    assert_eq!(status(&driver), "/needle█  1+ matches");
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "needle two");
    assert_eq!(status(&driver), "/needle  1 of 1+ · n N step · Esc close");
    press(&mut driver, "n");
    assert_shows(&driver, "loading earlier items");
    // The first page has no match, so it goes on to the next.
    driver.wait_for(is_page);
    driver.wait_for(is_page);
    assert_shows(&driver, "needle one");
    assert_eq!(status(&driver), "/needle  2 of 2 · n N step · Esc close");
    assert_eq!(pages_asked(&steady).len(), 2);
}

/// The start of a Subagent with this id, which calls itself `description`.
fn helper(id: &str, description: &str, status: &str) -> Value {
    let kind = json!({
        "type": "subagent_started",
        "subagent_id": id,
        "description": description,
        "harness_ids": ["agent-7"],
        "status": status,
    });
    create(&format!("start-{id}"), kind)
}

/// Two finished Turns, each with a call.
fn two_turns() -> Vec<Value> {
    let turn = |number: u32, command: &str| {
        let id = |name: &str| format!("{name}{number}");
        vec![
            user(&id("u"), &format!("Turn number {number}")),
            set_turn(&id("u")),
            create(&id("s"), json!({ "type": "turn_started" })),
            tool(&id("c"), command, "completed"),
            text(&id("a"), "assistant_message", &id("Done ")),
            completed(&id("end")),
        ]
    };
    [turn(1, "make first"), turn(2, "make second")].concat()
}

#[test]
fn capital_o_opens_every_finished_turn_or_folds_them_all() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let mut driver = open_on(&steady, &mut log, two_turns());
    assert_hides(&driver, "Ran 1 command");

    press(&mut driver, "O");
    let shown = driver.screen();
    assert_eq!(shown.matches("Ran 1 command ›").count(), 2, "{shown}");
    // With one of them folded, it opens that one again.
    press(&mut driver, "gg");
    press(&mut driver, "j");
    driver.key(KeyCode::Enter);
    assert_eq!(driver.screen().matches("Ran 1 command").count(), 1);
    press(&mut driver, "O");
    assert_eq!(driver.screen().matches("Ran 1 command").count(), 2);
    press(&mut driver, "O");
    assert_hides(&driver, "Ran 1 command");
    assert_eq!(driver.screen().matches("Worked").count(), 2);
}

#[test]
fn o_peeks_at_what_a_subagent_did_last() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let inside = |mut body: Value| {
        body["item"]["scope"] = "s".into();
        body
    };
    let report = "Line one\nLine two\nLine three\nLine four";
    let bodies = vec![
        user("u", "Go"),
        set_turn("u"),
        started(),
        helper("s", "Look around", "in_progress"),
        inside(tool("s1", "ls first", "completed")),
        inside(tool("s2", "ls second", "failed")),
        inside(text("s3", "reasoning", "Where else?")),
        inside(text("s4", "assistant_message", report)),
    ];
    let mut driver = open_on(&steady, &mut log, bodies);
    driver.save_config("conversation.output_lines = 6");
    assert_hides(&driver, "ls second");

    press(&mut driver, "o");
    let screen = driver.screen();
    let rows = screen.lines().filter_map(|row| {
        let row = row.trim_matches('"').trim_start_matches(['┃', '█']);
        // Under the gutter of the Subagent.
        Some(row.strip_prefix("  │ ")?.trim_end())
    });
    let rows: Vec<&str> = rows.collect();
    assert_eq!(
        rows,
        [
            "… 1 earlier line",
            "✗ $ ls second",
            "Where else?",
            "Line one",
            "Line two",
            "Line three",
            "Line four",
        ]
    );
    // It follows along.
    log.stream(&mut driver, [inside(tool("s5", "ls third", "in_progress"))]);
    assert_shows(&driver, "│ ● $ ls third");
    press(&mut driver, "o");
    assert_hides(&driver, "Line one");
    // `z` folds it too.
    press(&mut driver, "oz");
    assert_hides(&driver, "Line one");
}
