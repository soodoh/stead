//! Browsing an open Thread's conversation in `stead`'s TUI: paging back through a long one, find,
//! copy, the read watermark and the Subagent View.

mod common;

use common::app_driver::{AppDriver, SIZES, SteadTui, assert_app_snapshots};
use common::fake_steady::FakeSteady;
use common::open_thread::*;
use ratatui::crossterm::event::KeyCode;
use ratatui::layout::Size;
use ratatui::style::{Color, Modifier};
use serde_json::{Value, json};
use stead_client::ClientEvent;
use stead_protocol::request::{ErrorCode, RequestBody};
use stead_protocol::stream::Stream;
use stead_protocol::thread_log::{SubagentId, ThreadId};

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
    driver.key(KeyCode::Esc);
    driver
}

/// The user's messages `message 001` and on, which the agent has read.
fn messages(count: usize) -> Vec<Value> {
    let numbers = 1..=count;
    numbers
        .map(|number| {
            read(user(
                &format!("m{number:03}"),
                &format!("message {number:03}"),
            ))
        })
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
    assert_app_snapshots!(driver, "paging_loading");
    steady.wait_for_request(|body| matches!(body, RequestBody::ThreadLogPage { .. }));
    assert_eq!(pages_asked(&steady), [("m051".to_owned(), 200)]);
    driver.wait_for(is_page);
    // What was on the screen stays there, and what came before is above it.
    assert_hides(&driver, "loading earlier items");
    assert_shows(&driver, "message 051");
    assert_hides(&driver, "message 001");
    assert_app_snapshots!(driver, "paged");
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
    // Nothing of it shows.
    assert_app_snapshots!(driver, "marked_read");

    log.stream(&mut driver, [read(user("m4", "message 004"))]);
    // Not at once: it may be gone before anyone saw it.
    driver.tick();
    log.stream(&mut driver, [read(user("m5", "message 005"))]);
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
    log.stream(&mut driver, [read(user("m61", "message 061"))]);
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
    log.stream(&mut driver, [read(user("m62", "message 062"))]);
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
    assert_app_snapshots!(driver, "copied");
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
        read(user("m1", "Fix the Build")),
        read(user("m2", "the build is red")),
        read(user("m3", "something else")),
        read(user("m4", "build it again")),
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
    assert_app_snapshots!(driver, "find_typing");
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

    // It goes away with the focus.
    press(&mut driver, "/build");
    driver.key(KeyCode::Enter);
    press(&mut driver, "i");
    assert!(status(&driver).starts_with("connected · idle"));
    assert_eq!(highlighted(&driver), [] as [&str; 0]);
}

#[test]
fn a_long_find_query_shows_its_end_the_caret_and_the_count() {
    const QUERY: &str = "still asks for the old name of the feature, which was renamed last week";
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let mut driver = open_on(&steady, &mut log, vec![user("m1", QUERY)]);
    driver.resize(SIZES[2]);

    press(&mut driver, "/");
    driver.paste(QUERY);
    assert_eq!(
        status(&driver),
        "/…ame of the feature, which was renamed last week█  1 match"
    );
    driver.key(KeyCode::Enter);
    assert_eq!(
        status(&driver),
        "/… name of the feature, which was renamed last week  1 of 1"
    );

    // What says that Steady can't be reached takes some of the room.
    driver.client_event(ClientEvent::Disconnected);
    assert_eq!(
        status(&driver),
        "reconnecting · /…ature, which was renamed last week  1 of 1"
    );
    press(&mut driver, "/");
    driver.paste(QUERY);
    assert_eq!(
        status(&driver),
        "reconnecting · /…ure, which was renamed last week█  1 match"
    );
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
    // The newest is in the Subagent. Its row repeats it, which isn't a match of its own.
    assert_shows(&driver, "The needle is in the hay.");
    assert_eq!(highlighted(&driver), ["needle"]);
    assert_app_snapshots!(driver, "find_opened");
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
    bodies[9] = read(user("m010", "needle one"));
    bodies[449] = read(user("m450", "needle two"));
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
    assert_app_snapshots!(driver, "peek");
    // It follows along.
    log.stream(&mut driver, [inside(tool("s5", "ls third", "in_progress"))]);
    assert_shows(&driver, "│ ⠋ $ ls third");
    press(&mut driver, "o");
    assert_hides(&driver, "Line one");
    // `z` folds it too.
    press(&mut driver, "oz");
    assert_hides(&driver, "Line one");
}

/// A Turn that runs a Subagent, which has started one of its own and asks to run a command.
fn a_review(status: &str) -> Vec<Value> {
    let by = |scope: &str, mut body: Value| {
        body["item"]["scope"] = scope.into();
        body
    };
    let approval = create(
        "ask",
        json!({
            "type": "approval_request", "request_id": "r", "tool_name": "Bash",
            "tool_kind": "command", "input": { "command": "git push" }, "title": "git push",
            "can_always_allow": false,
        }),
    );
    vec![
        user("u", "Review it"),
        set_turn("u"),
        started(),
        text("plan", "assistant_message", "I will have it reviewed."),
        helper("s", "Review the change", status),
        by("s", text("s1", "assistant_message", "Reading the change.")),
        by("s", helper("n", "Check the tests", "completed")),
        by("n", tool("n1", "cargo test", "completed")),
        by("s", approval),
    ]
}

#[test]
fn enter_opens_the_subagent_view_and_h_leaves_it() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let mut driver = open_on(&steady, &mut log, a_review("in_progress"));
    // What it asks for shows in the Thread too, after it.
    press(&mut driver, "kk");
    assert_eq!(find(&driver, "█").y, find(&driver, "Review the change").y);

    driver.key(KeyCode::Enter);
    assert_shows(&driver, "stead / Fix the build / Review the change");
    assert_shows(&driver, "Reading the change.");
    assert_shows(&driver, "Check the tests");
    assert_shows(&driver, "git push");
    assert_shows(&driver, "── via parent ──");
    assert_hides(&driver, "I will have it reviewed.");
    assert!(status(&driver).starts_with("connected · running"));
    assert!(status(&driver).ends_with("  h back"), "{}", status(&driver));
    // It streams there too.
    let more = by_helper(text("s2", "assistant_message", "It looks right."));
    log.stream(&mut driver, [more]);
    assert_shows(&driver, "It looks right.");
    assert_app_snapshots!(driver, "subagent_view");

    // On into the one that it started.
    press(&mut driver, "gg");
    press(&mut driver, "j");
    driver.key(KeyCode::Enter);
    // The one that it is in gives way to the Thread.
    assert_shows(&driver, "stead / Fix the build / Check the tests");
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "$ cargo test");
    assert_hides(&driver, "Reading the change.");
    assert!(status(&driver).starts_with("connected · done"));
    press(&mut driver, "h");
    assert_shows(&driver, "Reading the change.");
    assert_eq!(find(&driver, "█").y, find(&driver, "Check the tests").y);
    press(&mut driver, "h");
    assert_shows(&driver, "I will have it reviewed.");
    assert_hides(&driver, "via parent");
    assert_eq!(find(&driver, "█").y, find(&driver, "Review the change").y);
    // There is nothing to leave.
    press(&mut driver, "h");
    assert_shows(&driver, "I will have it reviewed.");

    click_on(&mut driver, "Review the change");
    assert_shows(&driver, "── via parent ──");
}

/// `body` as something that the Subagent does.
fn by_helper(mut body: Value) -> Value {
    body["item"]["scope"] = "s".into();
    body
}

#[test]
fn the_composer_of_the_subagent_view_writes_to_it_via_the_parent() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let mut driver = open_on(&steady, &mut log, a_review("completed"));
    press(&mut driver, "i");
    type_text(&mut driver, "for the Thread");
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Esc);
    press(&mut driver, "kk");
    driver.key(KeyCode::Enter);
    // Its composer is its own.
    assert_hides(&driver, "for the Thread");
    press(&mut driver, "i");
    type_text(&mut driver, "Look at the docs too");
    driver.key(KeyCode::Enter);
    let relayed = send(
        "Pass this message on to the Subagent \"Review the change\" (agent-7):\n\nLook at the docs \
         too",
    );
    steady.wait_for_request(|body| *body == relayed);
    assert_shows(&driver, "Sent to the Thread, to pass on");
    assert_hides(&driver, "Look at the docs too");
    // What is written there stays there.
    driver.wait_for(is_response);
    type_text(&mut driver, "And the tests");
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Esc);
    press(&mut driver, "h");
    assert_shows(&driver, "for the Thread");
    assert_hides(&driver, "And the tests");
    // The cursor is back on the Subagent.
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "And the tests");
}

#[test]
fn a_message_via_the_parent_that_steady_refuses_comes_back() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    refuse(&steady, ErrorCode::InvalidMessage, "no", |body| {
        matches!(body, RequestBody::ThreadSend { .. })
    });
    let mut driver = open_on(&steady, &mut log, a_review("completed"));
    press(&mut driver, "kk");
    driver.key(KeyCode::Enter);
    press(&mut driver, "i");
    type_text(&mut driver, "Again, please");
    driver.key(KeyCode::Enter);
    driver.wait_for(is_response);
    assert_shows(&driver, "› Again, please");
}

/// The TUI with the Thread open, whose Harness's live capabilities are these.
fn open_with(steady: &FakeSteady, log: &mut Log<'_>, capabilities: &[&str]) -> AppDriver<SteadTui> {
    log.append(a_review("in_progress"));
    let thread = json!({ "cwd": CWD, "title": "Fix the build", "capabilities": capabilities });
    steady.upsert_index_record("thread", THREAD, thread);
    answer(steady, Vec::new());
    let mut driver = AppDriver::new(SteadTui::new(CWD), steady.client());
    driver.wait_for(is_snapshot);
    driver.key(TOGGLE_SIDEBAR);
    driver.tick();
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Esc);
    press(&mut driver, "kk");
    driver.key(KeyCode::Enter);
    driver
}

#[test]
fn the_subagent_view_offers_what_the_live_capabilities_include() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let capabilities = ["stop_subagent", "background_subagent", "steer_subagent"];
    let mut driver = open_with(&steady, &mut log, &capabilities);
    assert!(status(&driver).ends_with("x stop · b background · s steer · h back"));
    assert_shows(&driver, "── steer ──");
    assert_app_snapshots!(driver, "subagent_view_controls");

    press(&mut driver, "xb");
    press(&mut driver, "s");
    type_text(&mut driver, "Faster");
    driver.key(KeyCode::Enter);
    let thread_id = ThreadId::new(THREAD);
    let subagent_id = SubagentId::new("s");
    let asked_of_it = [
        RequestBody::SubagentStop {
            thread_id: thread_id.clone(),
            subagent_id: subagent_id.clone(),
        },
        RequestBody::SubagentBackground {
            thread_id: thread_id.clone(),
            subagent_id: subagent_id.clone(),
        },
        RequestBody::SubagentSteer {
            thread_id,
            subagent_id,
            text: "Faster".to_owned(),
        },
    ];
    for expected in &asked_of_it {
        steady.wait_for_request(|body| body == expected);
    }

    // Once it has ended there is nothing to stop.
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Esc);
    log.stream(&mut driver, [set_status("start-s", "completed")]);
    assert!(status(&driver).ends_with("  h back"), "{}", status(&driver));
    assert_shows(&driver, "── via parent ──");
    press(&mut driver, "x");
    assert_shows(&driver, "This Subagent can't be stopped");
}

#[test]
fn the_subagent_view_offers_only_what_is_included() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let mut driver = open_with(&steady, &mut log, &["stop_subagent"]);
    assert!(status(&driver).ends_with("x stop · h back"));
    assert_shows(&driver, "── via parent ──");
    press(&mut driver, "bs");
    assert!(!asked(&steady).iter().any(|body| matches!(
        body,
        RequestBody::SubagentBackground { .. } | RequestBody::SubagentSteer { .. }
    )));
}

#[test]
fn the_subagent_view_searches_and_reads_only_its_own_items() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let mut driver = open_on(&steady, &mut log, a_review("completed"));
    press(&mut driver, "kk");
    driver.key(KeyCode::Enter);
    press(&mut driver, "/test");
    // The one that it started, and its call.
    assert_eq!(status(&driver), "/test█  2 matches");
    driver.key(KeyCode::Esc);
    // The Thread's head isn't what shows.
    wait_to_read(&mut driver);
    press(&mut driver, "h");
    wait_to_read(&mut driver);
    assert_eq!(marked_up_to(&steady, 9), [9]);
}

#[test]
fn an_empty_search_loads_nothing() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let mut driver = open_on(&steady, &mut log, messages(TAIL + 1));
    press(&mut driver, "/");
    driver.key(KeyCode::Up);
    driver.key(KeyCode::Enter);
    press(&mut driver, "n");
    assert_eq!(pages_asked(&steady), []);
    // With nothing to look for, there is no search.
    assert!(
        status(&driver).starts_with("connected"),
        "{}",
        status(&driver)
    );
}

#[test]
fn a_changed_query_starts_from_the_newest_match_again() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let bodies = vec![
        read(user("m1", "red one")),
        read(user("m2", "red two")),
        read(user("m3", "red rum")),
    ];
    let mut driver = open_on(&steady, &mut log, bodies);
    press(&mut driver, "/re");
    driver.key(KeyCode::Up);
    driver.key(KeyCode::Up);
    assert!(status(&driver).contains("2 of 3"), "{}", status(&driver));
    press(&mut driver, "d");
    assert_eq!(status(&driver), "/red█  3 matches");
    driver.key(KeyCode::Enter);
    assert!(status(&driver).contains("1 of 3"), "{}", status(&driver));
}

#[test]
fn a_match_far_along_a_line_of_output_shows() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let output = format!("{} needle", "hay ".repeat(60));
    let bodies = vec![
        tool("c", "cat barn", "completed"),
        append_output("c", &output),
    ];
    let mut driver = open_on(&steady, &mut log, bodies);
    press(&mut driver, "/needle");
    driver.key(KeyCode::Enter);
    assert_eq!(highlighted(&driver), ["needle"]);
}

#[test]
fn older_items_load_until_every_subagent_that_shows_has_its_start() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let mut bodies = vec![
        user("u", "Go"),
        set_turn("u"),
        started(),
        helper("s", "Look around", "in_progress"),
    ];
    bodies.extend((0..TAIL + 10).map(|at| {
        let mut body = tool(&format!("c{at}"), "ls", "completed");
        body["item"]["scope"] = "s".into();
        body
    }));
    let mut driver = open_on(&steady, &mut log, bodies);
    // Nothing of the Thread's own is in the window, and the Turn still runs.
    assert_shows(&driver, "working");
    driver.wait_for(is_page);
    assert_shows(&driver, "⠋ Look around");
    assert_hides(&driver, "Ran 1 command");
    assert_eq!(pages_asked(&steady).len(), 1);
}

#[test]
fn a_turn_that_ended_while_the_user_read_back_stays_open_when_older_items_load() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let mut bodies = vec![user("u", "Go"), set_turn("u"), started()];
    bodies.extend((0..TAIL + 10).map(|at| {
        let title = format!("echo {at:03}");
        tool(&format!("c{at}"), &title, "failed")
    }));
    let mut driver = open_on(&steady, &mut log, bodies);
    driver.key(KeyCode::PageUp);
    log.stream(
        &mut driver,
        [text("a", "assistant_message", "Done"), completed("end")],
    );
    press(&mut driver, "gg");
    driver.wait_for(is_page);
    assert_hides(&driver, "Worked");
    assert_shows(&driver, "$ echo 010");
}

#[test]
fn peek_shows_that_a_subagent_started_another() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let mut bodies = a_review("in_progress");
    bodies.truncate(7);
    let mut driver = open_on(&steady, &mut log, bodies);
    press(&mut driver, "k");
    press(&mut driver, "o");
    assert_shows(&driver, "│ ✓ Check the tests");
    assert_hides(&driver, "Nothing yet");
}

/// Looks for `query`, which is in the conversation `count` times, and goes to the newest.
#[track_caller]
fn find_on_screen(driver: &mut AppDriver<SteadTui>, query: &str, count: usize) {
    driver.key(KeyCode::Esc);
    press(driver, "/");
    press(driver, query);
    driver.key(KeyCode::Enter);
    let told = match count {
        0 => format!("/{query}  no matches"),
        count => format!("/{query}  1 of {count} ·"),
    };
    let shown = status(driver);
    assert!(shown.starts_with(&told), "{shown}\n{}", driver.screen());
}

#[test]
fn find_looks_through_the_text_as_it_shows() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let reply =
        "Run the **release** build with `cargo`.\nThen read [the docs](https://a.dev/hidden).";
    let bodies = vec![
        text("a", "assistant_message", reply),
        text("p", "plan", "- Ship the *first* cut"),
        tool("c", "make check", "completed"),
        append_output("c", "\u{1b}[31merror\u{1b}[0m: missing\n\tindented"),
        read(user("u", "say \u{1b}[1mbold\u{1b}[0m words")),
    ];
    let mut driver = open_on(&steady, &mut log, bodies);

    // Across emphasis, code and a line break of the source.
    for (query, shown) in [
        ("release build", "release build"),
        ("with cargo", "with cargo"),
        ("cargo. Then", "cargo. Then"),
        ("first cut", "first cut"),
        ("bold words", "bold words"),
        ("error: missing", "error: missing"),
    ] {
        find_on_screen(&mut driver, query, 1);
        assert_eq!(highlighted(&driver), [shown], "{query}");
    }
    // What doesn't show doesn't count.
    find_on_screen(&mut driver, "hidden", 0);
    find_on_screen(&mut driver, "**", 0);
    find_on_screen(&mut driver, "31m", 0);
}

#[test]
fn find_looks_through_all_of_an_answered_question() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let question = json!({
        "type": "question",
        "request_id": "q",
        "prompts": [{
            "id": "1",
            "header": "Storage",
            "text": "Which one?",
            "choices": [
                { "id": "a", "label": "Files", "description": "one for each Thread" },
                { "id": "b", "label": "Rows" },
            ],
            "multi_select": false,
            "free_text": true,
            "required": true,
        }],
    });
    let answer = json!({
        "answer": {
            "type": "answered",
            "answers": [{ "prompt_id": "1", "choices": ["b"], "other": "with an index" }],
        },
    });
    let bodies = vec![
        create("q", question),
        patch("q", json!({ "type": "resolve", "resolution": answer })),
    ];
    let mut driver = open_on(&steady, &mut log, bodies);
    assert_hides(&driver, "one for each");

    for query in ["with an index", "Storage", "one for each"] {
        find_on_screen(&mut driver, query, 1);
        assert_eq!(highlighted(&driver), [query], "{query}");
    }
}

#[test]
fn a_match_that_wraps_is_brought_on_the_screen_and_highlighted() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let filler = |from: usize| {
        let lines = (from..from + 30).map(|line| format!("line {line}"));
        lines.collect::<Vec<_>>().join("\n\n")
    };
    // At 119 columns `read` ends a row, and `watermark` starts the next one.
    let wrapping = format!("{}read watermark", "aaaa ".repeat(22));
    let reply = format!(
        "{}\n\n{wrapping}\n\n{}\n\nThe read watermark again.\n\n{}",
        filler(100),
        filler(200),
        filler(300),
    );
    let mut driver = open_on(
        &steady,
        &mut log,
        vec![text("a", "assistant_message", &reply)],
    );

    find_on_screen(&mut driver, "read watermark", 2);
    assert_eq!(highlighted(&driver), ["read watermark"]);
    press(&mut driver, "n");
    assert!(status(&driver).starts_with("/read watermark  2 of 2"));
    assert_eq!(highlighted(&driver), ["read", "watermark"]);
    let ends_a_row = |row: &str| row.trim_matches('"').trim_end().ends_with("aaaa read");
    assert!(
        driver.screen().lines().any(ends_a_row),
        "{}",
        driver.screen()
    );
}

#[test]
fn a_match_has_every_space_that_a_line_wraps_at() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let code = format!("{}read    watermark", "aaaa ".repeat(22));
    let mut driver = open_on(
        &steady,
        &mut log,
        vec![text(
            "a",
            "assistant_message",
            &format!("```text\n{code}\n```"),
        )],
    );

    find_on_screen(&mut driver, "read    watermark", 1);
    assert_eq!(highlighted(&driver), ["read", "watermark"]);
    // Those spaces show nowhere, so find has nothing to go to there.
    find_on_screen(&mut driver, "    ", 0);
}

#[test]
fn a_match_that_wraps_in_a_cell_of_a_table_is_found() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let cell = format!("{}read watermark", "aaaa ".repeat(21));
    let table = format!("| Name | What it does |\n|-|-|\n| head | {cell} |");
    let mut driver = open_on(
        &steady,
        &mut log,
        vec![text("a", "assistant_message", &table)],
    );

    find_on_screen(&mut driver, "read watermark", 1);
    assert_eq!(highlighted(&driver), ["read", "watermark"]);
}

#[test]
fn the_keys_of_a_subagent_show_only_while_the_conversation_has_the_focus() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let mut driver = open_with(&steady, &mut log, &["stop_subagent", "steer_subagent"]);
    assert!(status(&driver).ends_with("x stop · s steer · h back"));
    press(&mut driver, "s");
    assert!(!status(&driver).contains("stop"), "{}", status(&driver));
    // The Thread's Turn is what `C-c` interrupts.
    assert!(
        status(&driver).ends_with("interrupt"),
        "{}",
        status(&driver)
    );
}

#[test]
fn a_snapshot_that_closes_the_subagent_view_takes_the_focus_off_the_composer() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let mut driver = open_on(&steady, &mut log, a_review("in_progress"));
    press(&mut driver, "kk");
    driver.key(KeyCode::Enter);
    press(&mut driver, "i");
    type_text(&mut driver, "for the Subagent");

    // A Steady on another database sends a new snapshot, without the Subagent.
    let thread = ThreadId::new(THREAD);
    steady.remove_thread_log(&thread);
    Log::new(&steady).append(messages(2));
    steady.disconnect_clients();
    driver.wait_for(is_snapshot);
    assert_shows(&driver, "The Subagent View closed");
    // What is typed on goes nowhere, not to the Thread.
    driver.key(KeyCode::Enter);
    type_text(&mut driver, "xyz");
    assert_hides(&driver, "› xyz");
}
