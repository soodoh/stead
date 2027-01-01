//! What the conversation in `stead`'s TUI folds, by `[conversation]`'s settings and by hand, over
//! the log in `fixtures/steered_turn.jsonl`: a short Turn, and one of 53 seconds that the user steers
//! after 38.

mod common;

use std::fs;
use std::ops::Range;
use std::path::Path;

use common::app_driver::{AppDriver, SIZES, SteadTui};
use common::fake_steady::FakeSteady;
use common::open_thread::*;
use ratatui::crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Size;
use ratatui::style::{Color, Modifier};
use serde_json::{Value, json};
use stead_client::ClientEvent;
use stead_protocol::thread_log::{Entry, ThreadId};

// How many entries there are up to some point in the log.
const THINKING: usize = 15;
const SECOND_TEST_RUN: usize = 33;
const SECOND_TEST_RUN_WITH_OUTPUT: usize = 34;
const REVIEW: usize = 47;
const ALL: usize = 60;

const FULL: &str = "conversation = { thinking = 'show', tools = 'list', finished = 'open' }";
const ZEN: &str = "conversation = { thinking = 'hide', tools = 'hide', output = 'hide', \
                   subagents = 'hide', messages = 'hide' }";

fn append(steady: &FakeSteady, entries: Range<usize>) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/steered_turn.jsonl");
    let log = fs::read_to_string(path).unwrap();
    let log: Vec<Entry> = log
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let entries = log[entries].to_vec();
    steady.append_thread_log(&ThreadId::new(THREAD), entries);
}

/// The TUI with the Thread open, without the sidebar, and these entries in its log.
fn open_after(steady: &FakeSteady, entries: usize) -> AppDriver<SteadTui> {
    append(steady, 0..entries);
    let mut driver = open(steady);
    driver.key(TOGGLE_SIDEBAR);
    driver.tick();
    driver
}

/// Appends entries, and feeds them to the app.
fn stream(steady: &FakeSteady, driver: &mut AppDriver<SteadTui>, entries: Range<usize>) {
    let last = entries.end as u64;
    append(steady, entries);
    driver.wait_for(
        |event| matches!(event, ClientEvent::ThreadLogEntry { cursor, .. } if cursor.seq == last),
    );
}

fn press(driver: &mut AppDriver<SteadTui>, keys: &str) {
    for key in keys.chars() {
        driver.key(KeyCode::Char(key));
    }
}

/// The rows of the conversation that show, without the ones that are blank.
fn rows(driver: &AppDriver<SteadTui>) -> Vec<String> {
    let screen = driver.screen();
    let rows: Vec<&str> = screen.lines().collect();
    let rows = rows[2..rows.len() - 6].iter();
    let rows = rows.map(|row| row.trim_matches('"').trim_end().to_owned());
    rows.filter(|row| !row.is_empty()).collect()
}

/// The row that the cursor is on, which is the first one of its block.
#[track_caller]
fn cursor(driver: &AppDriver<SteadTui>) -> String {
    let rows = rows(driver);
    let row = rows.iter().find(|row| row.starts_with('█'));
    let row = row.unwrap_or_else(|| panic!("no cursor in:\n{}", rows.join("\n")));
    row.trim_start_matches('█').trim().to_owned()
}

#[test]
fn finished_turns_show_by_each_preset() {
    let steady = FakeSteady::new();
    let mut driver = open_after(&steady, ALL);
    assert_pages!(driver, "default");
    driver.save_config(FULL);
    assert_pages!(driver, "full");
    driver.save_config(ZEN);
    assert_pages!(driver, "zen");
    // Only where the output of a running command goes is different.
    driver.save_config("conversation.output = 'panel'");
    let panel = driver.screens();
    driver.save_config("");
    assert_eq!(panel, driver.screens());
}

#[test]
fn a_running_turn_shows_by_each_preset() {
    let steady = FakeSteady::new();
    let mut driver = open_after(&steady, REVIEW);
    assert_pages!(driver, "running_default");
    driver.save_config("conversation.subagents = 'cards'");
    assert_pages!(driver, "running_cards");
    driver.save_config(FULL);
    assert_pages!(driver, "running_full");
    driver.save_config(ZEN);
    assert_pages!(driver, "running_zen");
}

#[test]
fn a_change_of_a_setting_shows_at_once_while_a_command_runs() {
    let steady = FakeSteady::new();
    let mut driver = open_after(&steady, SECOND_TEST_RUN);
    stream(
        &steady,
        &mut driver,
        SECOND_TEST_RUN..SECOND_TEST_RUN_WITH_OUTPUT,
    );
    let output = |driver: &AppDriver<SteadTui>| {
        let rows = rows(driver).into_iter();
        let output = rows.filter_map(|row| Some(row.strip_prefix("   │ ")?.to_owned()));
        output.collect::<Vec<_>>()
    };
    let last_five = [
        "… 3 earlier lines",
        "test case_4 ... ok",
        "test case_5 ... ok",
        "test case_6 ... ok",
        "test case_7 ... ok",
        "test case_8 ... ok",
    ];
    assert_eq!(output(&driver), last_five);
    driver.save_config("conversation.output_lines = 1");
    assert_eq!(output(&driver), ["… 7 earlier lines", "test case_8 ... ok"]);
    driver.save_config("conversation.output_lines = 0");
    assert!(output(&driver).is_empty());
    driver.save_config("conversation.output = 'hide'");
    assert!(output(&driver).is_empty());
    assert_shows(&driver, "⠋ $ cargo test archive");
    driver.save_config("conversation.tools = 'hide'");
    assert_hides(&driver, "cargo test");
    driver.save_config("");
    assert_eq!(output(&driver), last_five);
}

#[test]
fn a_thought_shows_its_last_lines_until_the_agent_goes_on() {
    let steady = FakeSteady::new();
    let mut driver = open_after(&steady, THINKING);
    let shown = rows(&driver);
    assert_eq!(
        shown[shown.len() - 5..],
        [
            // The agent has it since 11:51, and it is 12:00.
            "   Thinking · 9m 00s ›",
            "     The holder then writes its spool, which makes the directory again.",
            "     So I should wait for the holder to exit.",
            "     Let me read how it says that it has.",
            " ⠋ Working · 9m 00s",
        ]
    );
    assert!(
        driver.buffer()[find(&driver, "So I should")]
            .modifier
            .contains(Modifier::ITALIC | Modifier::DIM)
    );
    stream(&steady, &mut driver, THINKING..THINKING + 1);
    assert_shows(&driver, "Thought for 7s ›");
    assert_hides(&driver, "So I should");
}

#[test]
fn enter_and_a_click_open_one_level_and_z_folds_what_the_cursor_is_in() {
    let steady = FakeSteady::new();
    let mut driver = open_after(&steady, ALL);
    driver.resize(Size::new(100, 60));
    click_on(&mut driver, "Worked for 38s");
    assert_eq!(cursor(&driver), "Worked for 38s · 1 failed ⌄");
    let red = driver.buffer()[find(&driver, "· 1 failed")].fg;
    assert_eq!(red, Color::Red);
    assert_shows(
        &driver,
        "Read 2 files, searched once, ran 1 command · 1 failed ›",
    );
    assert_shows(&driver, "✗ $ cargo test archive");
    assert_hides(&driver, "waits_for_the_holder");

    // On to the run of calls, past the thought.
    press(&mut driver, "jj");
    driver.key(KeyCode::Enter);
    assert_eq!(
        cursor(&driver),
        "Read 2 files, searched once, ran 1 command · 1 failed ⌄"
    );
    assert_shows(&driver, "✓ Read crates/stead-daemon/src/holder.rs");
    press(&mut driver, "jjjj");
    assert_eq!(cursor(&driver), "✗ $ cargo test archive");
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "│ test waits_for_the_holder ... FAILED");
    // A click on what a block has inside only moves the cursor.
    click_on(&mut driver, "wait_for_exit");
    assert_eq!(cursor(&driver), "✓ Search wait_for_exit");
    assert_shows(&driver, "holder.rs:12");

    // Out again, level by level.
    press(&mut driver, "jz");
    assert_hides(&driver, "waits_for_the_holder");
    assert_eq!(cursor(&driver), "✗ $ cargo test archive");
    press(&mut driver, "z");
    assert_eq!(
        cursor(&driver),
        "Read 2 files, searched once, ran 1 command · 1 failed ›"
    );
    press(&mut driver, "z");
    assert_eq!(cursor(&driver), "Worked for 38s · 1 failed ›");
    assert_hides(&driver, "Read 2 files");
    press(&mut driver, "z");
    assert_eq!(cursor(&driver), "Worked for 38s · 1 failed ›");
}

#[test]
fn a_subagent_opens_to_what_it_did() {
    let steady = FakeSteady::new();
    let mut driver = open_after(&steady, REVIEW);
    driver.resize(Size::new(100, 60));
    assert_shows(&driver, "⠋ Review the change  Waiting for Check the tests");
    assert_shows(&driver, "  ⠋ Check the tests  $ cargo test archive");
    assert_shows(&driver, "claude-haiku-5-5 · 8m 21s");
    assert_hides(&driver, "Read 1 file ›");
    click_on(&mut driver, "Review the change");
    // It opens in its own View.
    assert_shows(&driver, "┃  Read 1 file ›");
    assert_shows(&driver, "⠋ Check the tests  $ cargo test archive");
    press(&mut driver, "h");

    // Its end was seen, so its time is exact.
    stream(&steady, &mut driver, REVIEW..53);
    assert_shows(&driver, "✓ Review the change  The change is right.");
    assert_shows(&driver, "claude-haiku-5-5 · 8s");
    assert_shows(&driver, "✓ Check the tests  They all pass.");
    assert_shows(&driver, "claude-haiku-5-5 · 4s");
}

#[test]
fn what_is_open_stays_open_until_the_user_leaves_the_thread() {
    let steady = FakeSteady::new();
    append(&steady, 0..SECOND_TEST_RUN);
    let other = a_thread("other", CWD, Some("Another one"));
    answer(
        &steady,
        vec![other, a_thread(THREAD, CWD, Some("Fix the test"))],
    );
    steady.append_thread_log(&ThreadId::new("other"), []);
    let mut driver = AppDriver::new(SteadTui::new(CWD), steady.client());
    driver.wait_for(is_snapshot);
    driver.resize(Size::new(120, 60));
    click_on(&mut driver, "$ cargo test archive");
    click_on(&mut driver, "⠋ $ cargo test archive");
    stream(&steady, &mut driver, SECOND_TEST_RUN..ALL);
    // The command that is open is in a run of calls in a finished Turn.
    assert_shows(&driver, "Worked for 38s · 1 failed ⌄");
    assert_shows(&driver, "Edited 1 file, ran 1 command ⌄");
    assert_shows(&driver, "│ test case_1 ... ok");
    assert_shows(&driver, "Worked for 15s · 1 Subagent · 53s in all ›");

    click_on(&mut driver, "Another one");
    driver.wait_for(is_snapshot);
    click_on(&mut driver, "Fix the test");
    driver.wait_for(is_snapshot);
    assert_shows(&driver, "Worked for 38s · 1 failed ›");
    assert_hides(&driver, "test case_1");
}

/// The start of a Subagent, which calls itself `Help`.
fn helper(id: &str) -> Value {
    let kind = json!({
        "type": "subagent_started",
        "subagent_id": "s",
        "description": "Help",
        "harness_ids": [],
        "status": "in_progress",
    });
    create(id, kind)
}

/// `body` as something that the Subagent does.
fn by_helper(mut body: Value) -> Value {
    body["item"]["scope"] = json!("s");
    body
}

fn read(id: &str, path: &str) -> Value {
    let input = json!({ "file_path": path });
    call(id, ("Read", "read"), path, input, "completed")
}

#[test]
fn a_run_of_calls_opens_without_the_ones_after_it() {
    let steady = FakeSteady::new();
    let mut driver = open_after(&steady, ALL);
    driver.resize(Size::new(100, 60));
    for config in [ZEN, "conversation.thinking = 'hide'"] {
        driver.save_config(config);
        click_on(&mut driver, "Worked for 38s");
        assert_shows(&driver, "Edited 1 file, ran 1 command ›");
        click_on(&mut driver, "Read 2 files");
        assert_shows(
            &driver,
            "Read 2 files, searched once, ran 1 command · 1 failed ⌄",
        );
        assert_shows(&driver, "Edited 1 file, ran 1 command ›");
        click_on(&mut driver, "Edited 1 file");
        click_on(&mut driver, "Read 2 files");
        assert_shows(
            &driver,
            "Read 2 files, searched once, ran 1 command · 1 failed ›",
        );
        assert_shows(&driver, "Edited 1 file, ran 1 command ⌄");
        click_on(&mut driver, "Worked for 38s");
    }

    // Nor in a Subagent.
    let steady = FakeSteady::new();
    Log::new(&steady).append([
        started(),
        helper("h1"),
        by_helper(read("t1", "a.rs")),
        by_helper(text("r1", "reasoning", "Hm.")),
        by_helper(text("a1", "assistant_message", "Then this")),
        by_helper(tool("t2", "ls", "completed")),
    ]);
    let mut driver = open(&steady);
    driver.save_config("conversation = { thinking = 'hide', messages = 'hide' }");
    click_on(&mut driver, "⠋ Help");
    click_on(&mut driver, "Read 1 file");
    assert_shows(&driver, "Read 1 file ⌄");
    assert_shows(&driver, "Ran 1 command ›");
}

#[test]
fn a_call_that_is_open_opens_the_run_it_joins_although_that_was_folded() {
    let lines: Vec<String> = (1..=20).map(|line| format!("line {line}.")).collect();
    for reads_back in [false, true] {
        let steady = FakeSteady::new();
        let mut log = Log::new(&steady);
        log.append([
            started(),
            read("t1", "a.rs"),
            tool("t2", "ls", "in_progress"),
            append_output("t2", "Cargo.toml"),
        ]);
        let mut driver = open(&steady);
        driver.resize(Size::new(60, 22));
        click_on(&mut driver, "Read 1 file ›");
        click_on(&mut driver, "Read 1 file ⌄");
        click_on(&mut driver, "⠋ $ ls");
        if reads_back {
            log.stream(
                &mut driver,
                [text("a1", "assistant_message", &lines.join("  \n"))],
            );
            driver.key(KeyCode::PageUp);
        }
        log.stream(&mut driver, [set_status("t2", "completed")]);
        if reads_back {
            assert_shows(&driver, "Read 1 file ›");
            driver.key(KeyCode::PageDown);
            driver.key(KeyCode::PageDown);
            assert_hides(&driver, "more below");
            driver.key(KeyCode::PageUp);
        }
        assert_shows(&driver, "Read 1 file, ran 1 command ⌄");
        assert_shows(&driver, "✓ $ ls");
        assert_shows(&driver, "│ Cargo.toml");
    }
}

#[test]
fn what_was_open_in_a_folded_block_does_not_keep_the_turn_open() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    log.append([
        started(),
        read("t1", "a.rs"),
        helper("h1"),
        by_helper(tool("t2", "ls", "completed")),
    ]);
    let mut driver = open(&steady);
    click_on(&mut driver, "Read 1 file ›");
    click_on(&mut driver, "✓ Read a.rs");
    click_on(&mut driver, "Read 1 file ⌄");
    // Find opens the Subagent in place, with what hides the call in it.
    press(&mut driver, "/ls");
    driver.key(KeyCode::Enter);
    driver.key(KeyCode::Esc);
    assert_shows(&driver, "Ran 1 command ⌄");
    // Folding the call, then its run, then the Subagent.
    press(&mut driver, "zzz");
    assert_hides(&driver, "⌄");
    log.stream(
        &mut driver,
        [text("a1", "assistant_message", "Done"), completed("f1")],
    );
    assert_shows(&driver, "Worked · 1 Subagent ›");
    // It opens by one level again.
    click_on(&mut driver, "Worked · 1 Subagent");
    assert_shows(&driver, "Read 1 file ›");
    assert_hides(&driver, "✓ Read a.rs");
}

#[test]
fn nothing_folds_while_the_user_reads_back() {
    let steady = FakeSteady::new();
    let mut driver = open_after(&steady, SECOND_TEST_RUN);
    stream(
        &steady,
        &mut driver,
        SECOND_TEST_RUN..SECOND_TEST_RUN_WITH_OUTPUT,
    );
    driver.resize(SIZES[2]);
    driver.mouse(wheel(MouseEventKind::ScrollUp));
    assert_shows(&driver, "more below");
    let before = rows(&driver);
    assert!(
        before.iter().any(|row| row.contains("⠋ $ cargo test")),
        "{before:#?}"
    );
    // The command ends, the user steers the Turn, and it ends too.
    stream(&steady, &mut driver, SECOND_TEST_RUN_WITH_OUTPUT..ALL);
    let after: Vec<String> = before.iter().map(|row| row.replace('⠋', "✓")).collect();
    assert_eq!(rows(&driver), after);
    // Neither does what the user sees on the way down.
    for _ in 0..3 {
        driver.mouse(wheel(MouseEventKind::ScrollDown));
        assert_shows(&driver, "more below");
        assert_hides(&driver, "Worked for 38s");
    }
    assert_shows(&driver, "test case_8 ... ok");

    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Esc);
    press(&mut driver, "G");
    assert_hides(&driver, "more below");
    assert_shows(&driver, "Worked for 15s · 1 Subagent · 53s in all ›");
    driver.key(KeyCode::PageUp);
    assert_shows(&driver, "Worked for 38s · 1 failed ›");
    assert_hides(&driver, "test case_8");
}

#[test]
fn what_opens_while_the_user_reads_back_does_not_fold_either() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let lines: Vec<String> = (1..=20).map(|line| format!("line {line}.")).collect();
    let helper = json!({
        "type": "subagent_started",
        "subagent_id": "s",
        "description": "Help",
        "harness_ids": [],
        "status": "in_progress",
    });
    let mut inside = tool("t1", "ls", "in_progress");
    inside["item"]["scope"] = json!("s");
    log.append([
        started(),
        create("h1", helper),
        inside,
        text("a1", "assistant_message", &lines.join("  \n")),
    ]);
    let mut driver = open(&steady);
    driver.resize(SIZES[2]);
    driver.key(KeyCode::PageUp);
    // Find opens the Subagent in place.
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Esc);
    press(&mut driver, "/ls");
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "⠋ $ ls");
    log.stream(&mut driver, [set_status("t1", "completed")]);
    assert_shows(&driver, "✓ $ ls");
    assert_hides(&driver, "Ran 1 command");
}

#[test]
fn a_request_that_is_answered_while_the_user_reads_back_keeps_its_rows() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let lines: Vec<String> = (1..=9).map(|line| format!("line {line}.")).collect();
    let request = json!({
        "type": "approval_request",
        "request_id": "q1",
        "tool_name": "Bash",
        "tool_kind": "command",
        "input": { "command": "one\ntwo\nthree" },
        "title": "",
        "can_always_allow": false,
    });
    let question = json!({
        "type": "question",
        "request_id": "q2",
        "prompts": [{
            "id": "1",
            "text": "Which one?",
            "choices": [{ "id": "a", "label": "This" }, { "id": "b", "label": "That" }],
            "multi_select": false,
            "free_text": false,
            "required": true,
        }],
    });
    log.append([
        started(),
        create("q1", request),
        create("q2", question),
        text("a1", "assistant_message", &lines.join("  \n")),
    ]);
    let mut driver = open(&steady);
    driver.resize(Size::new(60, 22));
    driver.key(KeyCode::PageUp);
    driver.key(KeyCode::PageUp);
    let two = find(&driver, "two");
    let that = find(&driver, "○ That");
    let resolve = |id, answer| {
        let resolution = json!({ "answer": answer });
        patch(id, json!({ "type": "resolve", "resolution": resolution }))
    };
    let picked = json!({
        "type": "answered",
        "answers": [{ "prompt_id": "1", "choices": ["b"] }],
    });
    log.stream(
        &mut driver,
        [
            resolve("q1", json!({ "decision": "allow_once" })),
            resolve("q2", picked),
        ],
    );
    assert_shows(&driver, "allowed once");
    assert_shows(&driver, "→ That");
    assert_eq!(find(&driver, "two"), two);
    assert_eq!(find(&driver, "○ That"), that);
    driver.key(KeyCode::PageDown);
    driver.key(KeyCode::PageUp);
    assert_hides(&driver, "two\n");
    assert_hides(&driver, "○ That");
}

#[test]
fn a_thought_that_a_stopped_subagent_left_does_not_go_on() {
    let steady = FakeSteady::new();
    let ulid = |n: u32| format!("01KD85M0000000000000{n:06}");
    let helper = json!({
        "type": "subagent_started",
        "subagent_id": "s",
        "description": "Help",
        "harness_ids": [],
        "status": "in_progress",
    });
    let mut thought = text(&ulid(2), "reasoning", "Hm.");
    thought["item"]["scope"] = json!("s");
    Log::new(&steady).append([
        started(),
        create(&ulid(1), helper),
        thought,
        set_status(&ulid(1), "failed"),
    ]);
    let mut driver = open(&steady);
    driver.tick();
    click_on(&mut driver, "✗ Help");
    assert_shows(&driver, "Thought ›");
}

#[test]
fn a_click_on_any_row_opens_what_is_folded() {
    let steady = FakeSteady::new();
    let mut driver = open_after(&steady, REVIEW);
    driver.save_config("conversation.subagents = 'cards'");
    driver.resize(Size::new(100, 60));
    click_on(&mut driver, "Waiting for Check the tests");
    assert_shows(&driver, "── via parent");
    press(&mut driver, "h");
    // The space after the text counts too.
    let row = find(&driver, "Worked for 12s ›").y;
    driver.mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 90,
        row,
        modifiers: KeyModifiers::NONE,
    });
    assert_shows(&driver, "Worked for 12s ⌄");
}

#[test]
fn what_opens_stays_on_its_row_of_the_screen() {
    let steady = FakeSteady::new();
    let mut driver = open_after(&steady, ALL);
    driver.resize(Size::new(80, 26));
    let line = "Worked for 38s";
    let before = find(&driver, line);
    click_on(&mut driver, line);
    assert_eq!(find(&driver, line), before);
    assert_shows(&driver, "more below");
    assert_shows(&driver, "Thought for 7s ›");
    // From where its first row is above the screen, it folds to the top.
    for _ in 0..3 {
        driver.mouse(wheel(MouseEventKind::ScrollDown));
    }
    assert_hides(&driver, line);
    click_on(&mut driver, "The directory goes");
    press(&mut driver, "z");
    assert_shows(&driver, "Worked for 38s · 1 failed ›");
    assert_hides(&driver, "The directory goes");
}

#[test]
fn the_cursor_moves_between_blocks_and_scrolls_long_ones_first() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let lines: Vec<String> = (1..=30).map(|line| format!("line {line}.")).collect();
    log.append([
        text("a1", "assistant_message", "The first"),
        text("a2", "assistant_message", &lines.join("  \n")),
        create(
            "n1",
            json!({ "type": "notice", "level": "info", "text": "The last" }),
        ),
    ]);
    let mut driver = open(&steady);
    driver.resize(SIZES[2]);
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Esc);
    assert_eq!(cursor(&driver), "i The last");
    press(&mut driver, "k");
    assert_shows(&driver, "█  line 30.");
    // What doesn't fit scrolls by three lines.
    press(&mut driver, "k");
    assert_shows(&driver, "line 27.");
    assert_hides(&driver, "line 28.");
    press(&mut driver, "kkkkkkkk");
    assert_eq!(cursor(&driver), "The first");
    press(&mut driver, "j");
    assert_eq!(cursor(&driver), "line 1.");
    press(&mut driver, "j");
    assert_eq!(cursor(&driver), "line 4.");
    press(&mut driver, "G");
    assert_eq!(cursor(&driver), "i The last");
    press(&mut driver, "gg");
    assert_eq!(cursor(&driver), "The first");
}
